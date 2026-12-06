//! A bochs-display graphics card (PCI 1234:1111): a linear framebuffer (BAR 0) and the
//! Bochs VBE "DISPI" registers (BAR 2, at 0x500) that set its resolution. No legacy VGA:
//! its video BIOS draws text into the framebuffer itself, and modern systems drive it as a
//! plain framebuffer.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use crate::devices::pci::{Bar, Function, PciDevice};
use crate::devices::vga;
use crate::error::Result;
use crate::memory::HostPages;

/// Room for two 2560x1440 frames: drivers draw into one while showing the other.
pub const VIDEO_MEMORY: usize = 64 << 20;
const REGISTERS_SIZE: u64 = 0x1000;
const DISPI: u64 = 0x500;
const QEMU_EXTENSION: u64 = 0x600;

const INDEX_ID: usize = 0;
const INDEX_XRES: usize = 1;
const INDEX_YRES: usize = 2;
const INDEX_BPP: usize = 3;
pub(crate) const INDEX_ENABLE: usize = 4;
pub(crate) const INDEX_BANK: usize = 5;
const INDEX_VIRT_WIDTH: usize = 6;
const INDEX_X_OFFSET: usize = 8;
const INDEX_Y_OFFSET: usize = 9;
const INDEX_VIDEO_MEMORY_64K: usize = 10;

const ID0: u16 = 0xB0C0;
const ID5: u16 = 0xB0C5;
pub(crate) const ENABLED: u16 = 0x01;
const GET_CAPS: u16 = 0x02;
const DAC_8_BIT: u16 = 0x20;
const NO_CLEAR: u16 = 0x80;
const MAX_WIDTH: u16 = 2560;
const MAX_HEIGHT: u16 = 1600;
const EDID_SIZE: u64 = 0x400;
/// The resolution a machine starts in when none is chosen.
pub const DEFAULT_RESOLUTION: (u32, u32) = (1024, 768);

/// Video memory, written by the guest through the hypervisor and read by the window.
struct VideoMemory(HostPages);

// SAFETY: plain memory. The window reads it while the guest may write it: a frame can tear,
// as on real hardware, and nothing else depends on its content.
unsafe impl Sync for VideoMemory {}

/// What the screen shows: where the visible picture starts in video memory, and its shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// Bytes from one line to the next.
    pub stride: u32,
    pub bits_per_pixel: u32,
    pub offset: u32,
}

/// The window's handle on the card: the current mode and a copy of the picture.
#[derive(Clone)]
pub struct Screen {
    memory: Arc<VideoMemory>,
    registers: Arc<Mutex<[u16; 11]>>,
    /// The legacy VGA registers, on a standard VGA card: they describe the picture while
    /// VBE is off, and hold the palette of 8-bit modes.
    vga: Option<Arc<Mutex<vga::Registers>>>,
}

impl Screen {
    /// The mode in use, if the card is on.
    /// The DISPI registers and, per megabyte of video memory, how many bytes are not zero:
    /// where the guest really draws, for diagnosis.
    pub fn diagnose(&self) -> ([u16; 11], Vec<(usize, usize)>) {
        let registers = *self.registers.lock().unwrap_or_else(|poison| poison.into_inner());
        let base = self.memory.0.as_ptr();
        let used = (0..VIDEO_MEMORY >> 20)
            .filter_map(|megabyte| {
                // SAFETY: inside video memory.
                let slice = unsafe { std::slice::from_raw_parts(base.add(megabyte << 20), 1 << 20) };
                let count = slice.iter().filter(|byte| **byte != 0).count();
                (count > 0).then_some((megabyte, count))
            })
            .collect();
        (registers, used)
    }

    pub fn mode(&self) -> Option<Mode> {
        let registers = *self
            .registers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        mode(&registers)
    }

    pub(crate) fn with_vga(mut self, vga: Arc<Mutex<vga::Registers>>) -> Self {
        self.vga = Some(vga);
        self
    }

    pub(crate) fn video_memory(&self) -> *mut u8 {
        self.memory.0.as_ptr()
    }

    pub(crate) fn dispi(&self) -> [u16; 11] {
        *self.registers.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn vga_registers(&self) -> Option<vga::Registers> {
        let vga = self.vga.as_ref()?;
        Some(vga.lock().unwrap_or_else(|poison| poison.into_inner()).clone())
    }

    /// Copies the visible picture as BGRA bytes, `width * height * 4`, into `out`.
    /// Returns the mode copied, or none while the card is off or in a depth not shown yet.
    pub fn copy_frame(&self, out: &mut Vec<u8>) -> Option<Mode> {
        let Some(mode) = self.mode() else {
            return self.copy_vga_frame(out);
        };
        if mode.bits_per_pixel != 32 {
            return self.convert_frame(mode, out);
        }
        let row = mode.width as usize * 4;
        let end = mode.offset as usize + mode.stride as usize * (mode.height as usize - 1) + row;
        if end > VIDEO_MEMORY {
            return None;
        }
        out.resize(row * mode.height as usize, 0);
        let base = self.memory.0.as_ptr();
        for line in 0..mode.height as usize {
            let source = mode.offset as usize + line * mode.stride as usize;
            // SAFETY: inside video memory, checked above; the copy may race guest writes,
            // which only tears the picture.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    base.add(source),
                    out.as_mut_ptr().add(line * row),
                    row,
                );
            }
        }
        // The fourth byte is unused by guests: make the picture opaque.
        for pixel in out.as_chunks_mut::<4>().0 {
            pixel[3] = 0xFF;
        }
        Some(mode)
    }
}

impl Screen {
    /// The legacy VGA picture (text, planar and 256-colour modes), on a standard VGA card.
    fn copy_vga_frame(&self, out: &mut Vec<u8>) -> Option<Mode> {
        let registers = self.vga_registers()?;
        let mut planes = vec![0u8; vga::PLANES_SIZE];
        // SAFETY: the planes are the start of video memory; the copy may race guest writes,
        // which only tears the picture.
        unsafe { std::ptr::copy_nonoverlapping(self.memory.0.as_ptr(), planes.as_mut_ptr(), planes.len()) };
        let blink = (BLINK_START.get_or_init(Instant::now).elapsed().as_millis() / 266).is_multiple_of(2);
        let (width, height) = registers.render(&planes, blink, out)?;
        Some(Mode { width, height, stride: width * 4, bits_per_pixel: 32, offset: 0 })
    }

    /// A VBE mode of 8, 15, 16 or 24 bits per pixel as 32-bit BGRA; 8-bit ones need the
    /// VGA palette.
    fn convert_frame(&self, mode: Mode, out: &mut Vec<u8>) -> Option<Mode> {
        let bytes = mode.bits_per_pixel.div_ceil(8) as usize;
        let (width, height) = (mode.width as usize, mode.height as usize);
        let end = mode.offset as usize + mode.stride as usize * (height - 1) + width * bytes;
        if end > VIDEO_MEMORY {
            return None;
        }
        let palette: Vec<[u8; 4]> = match mode.bits_per_pixel {
            8 => {
                let registers = self.vga_registers()?;
                let wide = self.dispi()[INDEX_ENABLE] & DAC_8_BIT != 0;
                (0..=255).map(|index| registers.dac_colour(index, wide)).collect()
            }
            _ => Vec::new(),
        };
        let mut line = vec![0u8; width * bytes];
        out.clear();
        out.reserve(width * height * 4);
        for y in 0..height {
            // SAFETY: inside video memory, checked above; the copy may race guest writes.
            unsafe {
                let source = self.memory.0.as_ptr().add(mode.offset as usize + y * mode.stride as usize);
                std::ptr::copy_nonoverlapping(source, line.as_mut_ptr(), line.len());
            }
            for pixel in line.chunks_exact(bytes) {
                let scale = |value: u16, bits: u32| (u32::from(value) * 255 / ((1 << bits) - 1)) as u8;
                out.extend(match mode.bits_per_pixel {
                    8 => palette[usize::from(pixel[0])],
                    15 | 16 => {
                        let value = u16::from_le_bytes([pixel[0], pixel[1]]);
                        let green_bits = if mode.bits_per_pixel == 16 { 6 } else { 5 };
                        let green = value >> 5 & ((1 << green_bits) - 1);
                        let red = value >> (5 + green_bits) & 0x1F;
                        [scale(value & 0x1F, 5), scale(green, green_bits), scale(red, 5), 0xFF]
                    }
                    _ => [pixel[0], pixel[1], pixel[2], 0xFF],
                });
            }
        }
        Some(Mode { width: mode.width, height: mode.height, stride: mode.width * 4, bits_per_pixel: 32, offset: 0 })
    }
}

/// When text blinking started counting: the cursor and blinking characters flip every 266 ms.
static BLINK_START: OnceLock<Instant> = OnceLock::new();

fn mode(registers: &[u16; 11]) -> Option<Mode> {
    if registers[INDEX_ENABLE] & ENABLED == 0 {
        return None;
    }
    let width = u32::from(registers[INDEX_XRES]);
    let height = u32::from(registers[INDEX_YRES]);
    let bits_per_pixel = u32::from(registers[INDEX_BPP]);
    if width == 0 || height == 0 || bits_per_pixel == 0 {
        return None;
    }
    let virtual_width = u32::from(registers[INDEX_VIRT_WIDTH]).max(width);
    let bytes = bits_per_pixel.div_ceil(8);
    let stride = virtual_width * bytes;
    let offset = u32::from(registers[INDEX_Y_OFFSET]) * stride
        + u32::from(registers[INDEX_X_OFFSET]) * bytes;
    Some(Mode {
        width,
        height,
        stride,
        bits_per_pixel,
        offset,
    })
}

pub struct BochsDisplay {
    screen: Screen,
    edid: [u8; 128],
    /// What the video BIOS reads before it first sets a mode: a 640x400 monitor, the size of
    /// its 80x25 text, so firmware and boot menus fill the window instead of sitting in the
    /// corner of a larger screen. Systems read `edid` afterwards.
    boot_edid: Option<[u8; 128]>,
}

/// An EDID 1.3 block for a monitor whose preferred (native) mode is `width` x `height` at
/// 60 Hz. The video BIOS starts in it, and systems pick it as their default resolution.
pub fn edid(width: u32, height: u32) -> [u8; 128] {
    let mut edid = [0u8; 128];
    edid[0..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
    // Manufacturer "GVM": three letters of five bits, A = 1.
    let letters = b"GVM".map(|c| u16::from(c - b'A' + 1));
    let id = letters[0] << 10 | letters[1] << 5 | letters[2];
    edid[8..10].copy_from_slice(&id.to_be_bytes());
    edid[10..12].copy_from_slice(&1u16.to_le_bytes()); // Product.
    edid[16] = 1; // Week and year of manufacture: 2026.
    edid[17] = (2026 - 1990) as u8;
    edid[18] = 1; // EDID 1.3.
    edid[19] = 3;
    edid[20] = 0x80; // Digital input.
    edid[21] = 53; // 53 x 30 cm, a 24-inch screen.
    edid[22] = 30;
    edid[23] = 120; // Gamma 2.2.
    edid[24] = 0x0A; // RGB colour, preferred timing is native.
    // sRGB chromaticity.
    edid[25..35].copy_from_slice(&[0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]);
    edid[35] = 0x21; // Established timings: 640x480 and 800x600 at 60 Hz.
    edid[36] = 0x08; // 1024x768 at 60 Hz.
    edid[38..54].fill(0x01); // No standard timings.
    edid[54..72].copy_from_slice(&detailed_timing(width, height));
    // Monitor name.
    edid[72..77].copy_from_slice(&[0, 0, 0, 0xFC, 0]);
    edid[77..90].copy_from_slice(b"VirtualMach\n ");
    // Range limits: 50-75 Hz vertical, 30-160 kHz horizontal, 330 MHz.
    edid[90..108].copy_from_slice(&[0, 0, 0, 0xFD, 0, 24, 255, 30, 255, 255, 0, 0x0A, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20]);
    edid[108..126].copy_from_slice(&[0, 0, 0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let sum = edid[..127].iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    edid[127] = 0u8.wrapping_sub(sum);
    edid
}

/// A detailed timing descriptor at 60 Hz with reduced blanking.
/// The refresh rate the guest's monitor offers: the host monitor's, so a 240 Hz screen gets
/// 240 Hz guests. 60 until the window says otherwise.
static REFRESH_HZ: AtomicU32 = AtomicU32::new(60);

/// Sets the refresh rate the monitor's EDID announces, for machines built afterwards.
pub fn set_refresh_rate(hz: u32) {
    REFRESH_HZ.store(hz.clamp(30, 500), Ordering::Relaxed);
}

/// The EDID's pixel clock field: 16 bits of 10 kHz.
const MAX_PIXEL_CLOCK: u64 = 655_350_000;

fn detailed_timing(width: u32, height: u32) -> [u8; 18] {
    let (h_blank, h_offset, h_pulse) = (160u32, 48u32, 32u32);
    let (v_blank, v_offset, v_pulse) = (35u32, 3u32, 5u32);
    let pixels = u64::from(width + h_blank) * u64::from(height + v_blank);
    // Large modes at high rates exceed what the field holds: the fastest that fits.
    let hz = u64::from(REFRESH_HZ.load(Ordering::Relaxed)).min(MAX_PIXEL_CLOCK / pixels).max(1);
    let clock = (pixels * hz / 10_000) as u32; // In 10 kHz.
    let (width_mm, height_mm) = (530u32, 300u32);
    [
        clock as u8,
        (clock >> 8) as u8,
        width as u8,
        h_blank as u8,
        ((width >> 8) << 4 | h_blank >> 8) as u8,
        height as u8,
        v_blank as u8,
        ((height >> 8) << 4 | v_blank >> 8) as u8,
        h_offset as u8,
        h_pulse as u8,
        ((v_offset & 0xF) << 4 | v_pulse & 0xF) as u8,
        ((h_offset >> 8) << 6 | (h_pulse >> 8) << 4 | (v_offset >> 4) << 2 | v_pulse >> 4) as u8,
        width_mm as u8,
        height_mm as u8,
        ((width_mm >> 8) << 4 | height_mm >> 8) as u8,
        0,
        0,
        0x1E, // Digital separate sync, both polarities positive.
    ]
}

impl BochsDisplay {
    /// The card as a PCI function in `slot`, with its video BIOS if given and a monitor whose
    /// native resolution is `resolution`; and the window's handle on it.
    pub fn function(
        slot: u8,
        video_bios: Option<Vec<u8>>,
        resolution: (u32, u32),
    ) -> Result<(Function, Screen)> {
        let (device, screen) = Self::new(video_bios.is_some(), resolution)?;
        // Class 0x0380: a display controller that is not VGA compatible.
        let function = Function::new(slot, 0, 0x1234, 0x1111, 0x03_80_00, false);
        Ok((Self::add_bars(function, &screen, video_bios).with_device(device), screen))
    }

    /// The card's registers and video memory, without a PCI identity: bochs-display has its
    /// own, virtio-vga shares its function with a virtio GPU.
    pub(crate) fn new(video_bios: bool, resolution: (u32, u32)) -> Result<(Self, Screen)> {
        let resolution = (
            resolution.0.clamp(640, u32::from(MAX_WIDTH)),
            resolution.1.clamp(480, u32::from(MAX_HEIGHT)),
        );
        let memory = Arc::new(VideoMemory(HostPages::new(VIDEO_MEMORY)?));
        let mut registers = [0u16; 11];
        registers[INDEX_ID] = ID5;
        registers[INDEX_VIDEO_MEMORY_64K] = (VIDEO_MEMORY >> 16) as u16;
        let screen = Screen {
            memory,
            registers: Arc::new(Mutex::new(registers)),
            vga: None,
        };
        let device = BochsDisplay {
            screen: screen.clone(),
            edid: edid(resolution.0, resolution.1),
            boot_edid: video_bios.then(|| edid(640, 400)),
        };
        Ok((device, screen))
    }

    /// The framebuffer (BAR 0), registers (BAR 2) and video BIOS of the card on `function`.
    pub(crate) fn add_bars(function: Function, screen: &Screen, video_bios: Option<Vec<u8>>) -> Function {
        let framebuffer = Bar {
            size: VIDEO_MEMORY as u64,
            io: false,
            prefetchable: true,
            backing: Some((screen.memory.0.as_ptr() as usize, VIDEO_MEMORY as u64)),
        };
        let registers_bar = Bar {
            size: REGISTERS_SIZE,
            io: false,
            prefetchable: false,
            backing: None,
        };
        let function = function.with_bar(0, framebuffer).with_bar(2, registers_bar);
        match video_bios {
            Some(rom) => function.with_rom(rom),
            None => function,
        }
    }

    pub(crate) fn register(&self, index: usize) -> u16 {
        let registers = self
            .screen
            .registers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let capabilities = registers[INDEX_ENABLE] & GET_CAPS != 0;
        match index {
            INDEX_XRES if capabilities => MAX_WIDTH,
            INDEX_YRES if capabilities => MAX_HEIGHT,
            INDEX_BPP if capabilities => 32,
            _ => registers.get(index).copied().unwrap_or(0),
        }
    }

    pub(crate) fn set_register(&mut self, index: usize, value: u16) {
        let mut registers = self
            .screen
            .registers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match index {
            // Video BIOSes write an interface version and read it back to find the card.
            INDEX_ID if (ID0..=ID5).contains(&value) => registers[index] = value,
            INDEX_ID | INDEX_VIDEO_MEMORY_64K => {}
            INDEX_ENABLE => {
                if value & ENABLED != 0 {
                    self.boot_edid = None;
                }
                let turning_on = value & ENABLED != 0 && registers[INDEX_ENABLE] & ENABLED == 0;
                if turning_on && value & NO_CLEAR == 0 {
                    // SAFETY: the whole video memory, owned by the screen.
                    unsafe {
                        std::ptr::write_bytes(self.screen.memory.0.as_ptr(), 0, VIDEO_MEMORY)
                    };
                }
                if turning_on {
                    // A new mode starts with its virtual size equal to the visible one.
                    registers[INDEX_VIRT_WIDTH] = registers[INDEX_XRES];
                    registers[INDEX_X_OFFSET] = 0;
                    registers[INDEX_Y_OFFSET] = 0;
                }
                registers[INDEX_ENABLE] = value;
            }
            INDEX_XRES => registers[index] = value.min(MAX_WIDTH),
            INDEX_YRES => registers[index] = value.min(MAX_HEIGHT),
            INDEX_BPP => {
                registers[index] = if matches!(value, 8 | 15 | 16 | 24 | 32) {
                    value
                } else {
                    32
                }
            }
            _ => {
                if let Some(register) = registers.get_mut(index) {
                    *register = value;
                }
            }
        }
    }

    fn registers_read(&self, offset: u64) -> u32 {
        match offset {
            DISPI..QEMU_EXTENSION => u32::from(self.register(((offset - DISPI) / 2) as usize)),
            // QEMU's extension registers: their size, then the framebuffer's byte order.
            QEMU_EXTENSION => 8,
            0x604 => 0x1E1E_1E1E,
            _ => 0,
        }
    }
}

impl PciDevice for BochsDisplay {
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        match bar {
            0 if offset as usize + data.len() <= VIDEO_MEMORY => {
                // SAFETY: inside video memory.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.screen.memory.0.as_ptr().add(offset as usize),
                        data.as_mut_ptr(),
                        data.len(),
                    );
                }
            }
            2 if offset < EDID_SIZE => {
                let edid = self.boot_edid.as_ref().unwrap_or(&self.edid);
                for (index, byte) in data.iter_mut().enumerate() {
                    *byte = edid.get(offset as usize + index).copied().unwrap_or(0);
                }
            }
            2 => {
                let value = self.registers_read(offset & !1).to_le_bytes();
                let shift = (offset & 1) as usize;
                for (index, byte) in data.iter_mut().enumerate() {
                    *byte = value.get(shift + index).copied().unwrap_or(0);
                }
            }
            _ => data.fill(0xFF),
        }
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        match bar {
            0 if offset as usize + data.len() <= VIDEO_MEMORY => {
                // SAFETY: inside video memory.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        self.screen.memory.0.as_ptr().add(offset as usize),
                        data.len(),
                    );
                }
            }
            2 if (DISPI..QEMU_EXTENSION).contains(&offset) && data.len() >= 2 => {
                let value = u16::from_le_bytes([data[0], data[1]]);
                self.set_register(((offset - DISPI) / 2) as usize, value);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_register(display: &mut BochsDisplay, index: u64, value: u16) {
        display.bar_write(2, DISPI + 2 * index, &value.to_le_bytes());
    }

    fn read_register(display: &mut BochsDisplay, index: u64) -> u16 {
        let mut data = [0u8; 2];
        display.bar_read(2, DISPI + 2 * index, &mut data);
        u16::from_le_bytes(data)
    }

    fn card() -> (BochsDisplay, Screen) {
        let (_, screen) = BochsDisplay::function(2, None, DEFAULT_RESOLUTION).unwrap();
        (
            BochsDisplay {
                screen: screen.clone(),
                edid: edid(1024, 768),
                boot_edid: None,
            },
            screen,
        )
    }

    #[test]
    fn edid_announces_the_chosen_resolution() {
        let block = edid(1920, 1080);
        assert_eq!(&block[0..8], &[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
        assert_eq!(block.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)), 0);
        let timing = &block[54..72];
        let width = u32::from(timing[2]) | u32::from(timing[4] >> 4) << 8;
        let height = u32::from(timing[5]) | u32::from(timing[7] >> 4) << 8;
        assert_eq!((width, height), (1920, 1080));
        // The card hands it out at the start of its register BAR.
        let (mut display, _) = card();
        let mut header = [0u8; 2];
        display.bar_read(2, 1, &mut header);
        assert_eq!(header, [0xFF, 0xFF]);
    }

    #[test]
    fn identifies_and_reports_capabilities() {
        let (mut display, _) = card();
        assert_eq!(read_register(&mut display, 0), ID5);
        write_register(&mut display, 4, GET_CAPS);
        assert_eq!(read_register(&mut display, 1), MAX_WIDTH);
        assert_eq!(read_register(&mut display, 3), 32);
    }

    #[test]
    fn mode_set_and_frame_copy() {
        let (mut display, screen) = card();
        assert_eq!(screen.mode(), None);
        write_register(&mut display, 1, 640);
        write_register(&mut display, 2, 480);
        write_register(&mut display, 3, 32);
        write_register(&mut display, 4, ENABLED | 0x40);
        let mode = screen.mode().unwrap();
        assert_eq!((mode.width, mode.height, mode.stride), (640, 480, 2560));
        // A blue pixel at (1, 0), written through the framebuffer BAR.
        display.bar_write(0, 4, &[0xFF, 0x00, 0x00, 0x00]);
        let mut frame = Vec::new();
        screen.copy_frame(&mut frame).unwrap();
        assert_eq!(frame.len(), 640 * 480 * 4);
        assert_eq!(&frame[4..8], &[0xFF, 0x00, 0x00, 0xFF]);
    }
}
