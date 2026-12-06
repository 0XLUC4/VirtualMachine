//! A standard VGA card, as QEMU's `-vga std` (PCI 1234:1111, VGA class): the legacy VGA
//! registers (ports 0x3B0-0x3DF) and memory window (0xA0000-0xBFFFF) that BIOS text mode,
//! DOS and hobby systems drive, plus bochs-display's VBE registers (also at ports 0x1CE-0x1D0)
//! and linear framebuffer for higher resolutions. Its video BIOS is SeaVGABIOS's
//! `vgabios-stdvga.bin`.
//!
//! VGA memory is the start of video memory, its four planes interleaved as in QEMU: plane
//! `p` of offset `o` is byte `o * 4 + p`. Chain-4 (mode 13h) and VBE banked accesses then
//! address it linearly, so in those modes the window is mapped onto it as memory, without
//! exits; planar and text accesses go through the device, one exit each.

use std::ops::{Range, RangeInclusive};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::bus::Device;
use crate::devices::display::{self, BochsDisplay, Screen, VIDEO_MEMORY};
use crate::devices::pci::{Function, MapRequest, MapRequests, PciDevice};
use crate::error::Result;

pub const WINDOW: Range<u64> = 0xA0000..0xC0000;
pub const PORTS: RangeInclusive<u16> = 0x3B0..=0x3DF;
/// The VBE registers: index at 0x1CE, data at 0x1CF (and 0x1D0, as QEMU).
pub const DISPI_PORTS: RangeInclusive<u16> = 0x1CE..=0x1D0;
/// Four planes of 64 KB.
pub(crate) const PLANES_SIZE: usize = 256 << 10;
/// The VGA registers at offset 0x400 of BAR 2, as ports 0x3C0-0x3DF.
const BAR_PORTS: Range<u64> = 0x400..0x420;
const BANK_SIZE: usize = 0x10000;

const SEQ_CLOCKING: usize = 1;
const SEQ_MAP_MASK: usize = 2;
const SEQ_CHARACTER_MAP: usize = 3;
const SEQ_MEMORY_MODE: usize = 4;
const CHAIN_4: u8 = 0x08;
/// Sequential addressing: odd/even (text) mode off.
const SEQUENTIAL: u8 = 0x04;
const SCREEN_OFF: u8 = 0x20;
const NINE_DOT_OFF: u8 = 0x01;

const GR_SET_RESET: usize = 0;
const GR_ENABLE_SET_RESET: usize = 1;
const GR_COLOR_COMPARE: usize = 2;
const GR_ROTATE: usize = 3;
const GR_READ_MAP: usize = 4;
const GR_MODE: usize = 5;
const GR_MISC: usize = 6;
const GR_COLOR_DONT_CARE: usize = 7;
const GR_BIT_MASK: usize = 8;
const READ_MODE_1: u8 = 0x08;
const MODE_256_COLORS: u8 = 0x40;
/// Shift register interleave: CGA's 2 bits per pixel.
const MODE_CGA_COLORS: u8 = 0x20;
const GRAPHICS_MODE: u8 = 0x01;

const AR_MODE: usize = 0x10;
const AR_PLANE_ENABLE: usize = 0x12;
const AR_COLOR_SELECT: usize = 0x14;
/// Palette address source: the attribute controller shows the picture.
const AR_SHOWING: u8 = 0x20;
const AR_LINE_GRAPHICS: u8 = 0x04;
const AR_BLINK: u8 = 0x08;
const AR_PALETTE_BITS_54: u8 = 0x80;

const CR_HORIZONTAL_END: usize = 0x01;
const CR_OVERFLOW: usize = 0x07;
const CR_MAX_SCAN_LINE: usize = 0x09;
const CR_CURSOR_START: usize = 0x0A;
const CR_CURSOR_END: usize = 0x0B;
const CR_START_HIGH: usize = 0x0C;
const CR_START_LOW: usize = 0x0D;
const CR_CURSOR_HIGH: usize = 0x0E;
const CR_CURSOR_LOW: usize = 0x0F;
const CR_VERTICAL_RETRACE_END: usize = 0x11;
const CR_VERTICAL_END: usize = 0x12;
const CR_OFFSET: usize = 0x13;
const CR_MODE: usize = 0x17;
const CR_PROTECT: u8 = 0x80;

/// Writable bits of each register, as QEMU's.
const SEQ_MASK: [u8; 8] = [0x03, 0x3D, 0x0F, 0x3F, 0x0E, 0x00, 0x00, 0xFF];
const GR_MASK: [u8; 16] = [0x0F, 0x0F, 0x0F, 0x1F, 0x03, 0x7B, 0x0F, 0x0F, 0xFF, 0, 0, 0, 0, 0, 0, 0];

/// One byte per plane for each of the four low bits: how set/reset and write mode 2 spread
/// a colour over the planes.
fn expand(planes: u8) -> u32 {
    (0..4).fold(0, |value, plane| value | (u32::from(planes >> plane & 1) * (0xFF << (plane * 8))))
}

/// A 6-bit DAC value as 8 bits.
fn widen(value: u8) -> u8 {
    let value = value & 0x3F;
    value << 2 | value >> 4
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The legacy VGA state: what the guest programmed, read by the device and by the window.
#[derive(Clone)]
pub(crate) struct Registers {
    misc: u8,
    feature: u8,
    status: u8,
    sequencer_index: u8,
    sequencer: [u8; 8],
    graphics_index: u8,
    graphics: [u8; 16],
    crtc_index: u8,
    crtc: [u8; 32],
    attribute_index: u8,
    attribute: [u8; 21],
    /// The attribute port takes data next, rather than an index.
    attribute_data: bool,
    pel_mask: u8,
    dac_read_index: u8,
    dac_write_index: u8,
    dac_component: usize,
    /// What reading port 0x3C7 tells: 3 after a read index was set, 0 after a write index.
    dac_state: u8,
    dac_cache: [u8; 3],
    /// 256 colours of three 6-bit components (8-bit when VBE asks for an 8-bit DAC).
    pub(crate) palette: [u8; 768],
    /// The four planes as last read: write modes combine with them.
    latch: u32,
}

impl Default for Registers {
    fn default() -> Self {
        Self {
            misc: 0,
            feature: 0,
            status: 0,
            sequencer_index: 0,
            sequencer: [0; 8],
            graphics_index: 0,
            graphics: [0; 16],
            crtc_index: 0,
            crtc: [0; 32],
            attribute_index: 0,
            attribute: [0; 21],
            attribute_data: false,
            pel_mask: 0xFF,
            dac_read_index: 0,
            dac_write_index: 0,
            dac_component: 0,
            dac_state: 0,
            dac_cache: [0; 3],
            palette: [0; 768],
            latch: 0,
        }
    }
}

impl Registers {
    /// Ports 0x3Bx answer in monochrome mode, 0x3Dx in colour mode; 0x3Cx in both.
    fn decodes(&self, port: u16) -> bool {
        let colour = self.misc & 1 != 0;
        match port {
            0x3B0..=0x3BF => !colour,
            0x3D0..=0x3DF => colour,
            _ => true,
        }
    }

    fn read_port(&mut self, port: u16) -> u8 {
        if !self.decodes(port) {
            return 0xFF;
        }
        match port {
            0x3C0 => self.attribute_index,
            0x3C1 => self.attribute.get(usize::from(self.attribute_index & 0x1F)).copied().unwrap_or(0),
            0x3C2 => 0,
            0x3C4 => self.sequencer_index,
            0x3C5 => self.sequencer[usize::from(self.sequencer_index & 7)],
            0x3C6 => self.pel_mask,
            0x3C7 => self.dac_state,
            0x3C8 => self.dac_write_index,
            0x3C9 => {
                let value = self.palette[usize::from(self.dac_read_index) * 3 + self.dac_component];
                self.dac_component += 1;
                if self.dac_component == 3 {
                    self.dac_component = 0;
                    self.dac_read_index = self.dac_read_index.wrapping_add(1);
                }
                value
            }
            0x3CA => self.feature,
            0x3CC => self.misc,
            0x3CE => self.graphics_index,
            0x3CF => self.graphics[usize::from(self.graphics_index & 0x0F)],
            0x3B4 | 0x3D4 => self.crtc_index,
            0x3B5 | 0x3D5 => self.crtc.get(usize::from(self.crtc_index)).copied().unwrap_or(0),
            0x3BA | 0x3DA => {
                // Reading the status resets the attribute flip-flop. Retrace and display
                // enable flip at each read, so guests waiting for either go on at once.
                self.attribute_data = false;
                self.status ^= 0x09;
                self.status
            }
            _ => 0xFF,
        }
    }

    fn write_port(&mut self, port: u16, value: u8) {
        if !self.decodes(port) {
            return;
        }
        match port {
            0x3C0 | 0x3C1 => {
                if self.attribute_data {
                    let index = usize::from(self.attribute_index & 0x1F);
                    let mask = match index {
                        0x00..=0x0F => 0x3F,
                        0x10 => !0x10,
                        0x11 => 0xFF,
                        0x12 => 0x3F,
                        0x13 | 0x14 => 0x0F,
                        _ => 0,
                    };
                    if let Some(register) = self.attribute.get_mut(index) {
                        *register = value & mask;
                    }
                } else {
                    self.attribute_index = value & 0x3F;
                }
                self.attribute_data = !self.attribute_data;
            }
            0x3C2 => self.misc = value,
            0x3C4 => self.sequencer_index = value,
            0x3C5 => {
                let index = usize::from(self.sequencer_index & 7);
                self.sequencer[index] = value & SEQ_MASK[index];
            }
            0x3C6 => self.pel_mask = value,
            0x3C7 => {
                self.dac_read_index = value;
                self.dac_component = 0;
                self.dac_state = 3;
            }
            0x3C8 => {
                self.dac_write_index = value;
                self.dac_component = 0;
                self.dac_state = 0;
            }
            0x3C9 => {
                self.dac_cache[self.dac_component] = value;
                self.dac_component += 1;
                if self.dac_component == 3 {
                    let at = usize::from(self.dac_write_index) * 3;
                    self.palette[at..at + 3].copy_from_slice(&self.dac_cache);
                    self.dac_component = 0;
                    self.dac_write_index = self.dac_write_index.wrapping_add(1);
                }
            }
            0x3CE => self.graphics_index = value,
            0x3CF => {
                let index = usize::from(self.graphics_index & 0x0F);
                self.graphics[index] = value & GR_MASK[index];
            }
            0x3B4 | 0x3D4 => self.crtc_index = value,
            0x3B5 | 0x3D5 => {
                let index = usize::from(self.crtc_index);
                let protected = self.crtc[CR_VERTICAL_RETRACE_END] & CR_PROTECT != 0;
                match index {
                    // Write protection leaves only the line compare bit of the overflow.
                    CR_OVERFLOW if protected => {
                        self.crtc[index] = self.crtc[index] & !0x10 | value & 0x10;
                    }
                    0..=7 if protected => {}
                    _ => {
                        if let Some(register) = self.crtc.get_mut(index) {
                            *register = value;
                        }
                    }
                }
            }
            0x3BA | 0x3DA => self.feature = value,
            _ => {}
        }
    }

    /// Where `address` (from the window's start) lands in the planes, by the window the
    /// guest chose: none when outside it.
    fn window_offset(&self, address: usize) -> Option<usize> {
        match (self.graphics[GR_MISC] >> 2) & 3 {
            0 => Some(address),
            1 => (address < 0x10000).then_some(address),
            2 => address.checked_sub(0x10000).filter(|offset| *offset < 0x8000),
            _ => address.checked_sub(0x18000).filter(|offset| *offset < 0x8000),
        }
    }

    fn read_memory(&mut self, vram: &[u8], address: usize) -> u8 {
        let Some(address) = self.window_offset(address) else {
            return 0xFF;
        };
        let memory_mode = self.sequencer[SEQ_MEMORY_MODE];
        if memory_mode & CHAIN_4 != 0 {
            return vram[address];
        }
        if memory_mode & SEQUENTIAL == 0 {
            // Odd/even: even addresses are plane 0 (characters), odd ones plane 1 (attributes).
            let plane = usize::from(self.graphics[GR_READ_MAP] & 2) | address & 1;
            return vram[(address & !1) << 1 | plane];
        }
        let at = address * 4;
        self.latch = u32::from_le_bytes([vram[at], vram[at + 1], vram[at + 2], vram[at + 3]]);
        if self.graphics[GR_MODE] & READ_MODE_1 == 0 {
            return (self.latch >> ((self.graphics[GR_READ_MAP] & 3) * 8)) as u8;
        }
        // Read mode 1: a bit per pixel, set where the pixel matches the compare colour.
        let differ = (self.latch ^ expand(self.graphics[GR_COLOR_COMPARE]))
            & expand(self.graphics[GR_COLOR_DONT_CARE]);
        let differ = differ | differ >> 16;
        !((differ | differ >> 8) as u8)
    }

    fn write_memory(&mut self, vram: &mut [u8], address: usize, value: u8) {
        let Some(address) = self.window_offset(address) else {
            return;
        };
        let memory_mode = self.sequencer[SEQ_MEMORY_MODE];
        let map_mask = self.sequencer[SEQ_MAP_MASK];
        if memory_mode & CHAIN_4 != 0 {
            if map_mask & 1 << (address & 3) != 0 {
                vram[address] = value;
            }
            return;
        }
        if memory_mode & SEQUENTIAL == 0 {
            let plane = usize::from(self.graphics[GR_READ_MAP] & 2) | address & 1;
            if map_mask & 1 << plane != 0 {
                vram[(address & !1) << 1 | plane] = value;
            }
            return;
        }
        let gr = &self.graphics;
        let rotate = |value: u8| value.rotate_right(u32::from(gr[GR_ROTATE] & 7));
        let mut bit_mask = gr[GR_BIT_MASK];
        let planes = match gr[GR_MODE] & 3 {
            0 => {
                let set_reset = expand(gr[GR_ENABLE_SET_RESET]);
                let spread = u32::from(rotate(value)) * 0x0101_0101;
                spread & !set_reset | expand(gr[GR_SET_RESET]) & set_reset
            }
            1 => self.latch,
            2 => expand(value),
            _ => {
                bit_mask &= rotate(value);
                expand(gr[GR_SET_RESET])
            }
        };
        let planes = if gr[GR_MODE] & 3 == 1 {
            planes
        } else {
            let planes = match gr[GR_ROTATE] >> 3 & 3 {
                1 => planes & self.latch,
                2 => planes | self.latch,
                3 => planes ^ self.latch,
                _ => planes,
            };
            let bit_mask = u32::from(bit_mask) * 0x0101_0101;
            planes & bit_mask | self.latch & !bit_mask
        };
        let write = expand(map_mask);
        let at = address * 4;
        let old = u32::from_le_bytes([vram[at], vram[at + 1], vram[at + 2], vram[at + 3]]);
        vram[at..at + 4].copy_from_slice(&(old & !write | planes & write).to_le_bytes());
    }

    /// The 16 colours of text and planar modes, as BGRA, through the attribute palette.
    fn colours16(&self) -> [[u8; 4]; 16] {
        let select = self.attribute[AR_COLOR_SELECT];
        std::array::from_fn(|index| {
            let entry = self.attribute[index];
            let colour = if self.attribute[AR_MODE] & AR_PALETTE_BITS_54 != 0 {
                (select & 0x0F) << 4 | entry & 0x0F
            } else {
                (select & 0x0C) << 4 | entry & 0x3F
            };
            self.dac_colour(colour, false)
        })
    }

    /// DAC entry `index` as BGRA; `wide` for an 8-bit DAC.
    pub(crate) fn dac_colour(&self, index: u8, wide: bool) -> [u8; 4] {
        let at = usize::from(index) * 3;
        let [r, g, b] = [self.palette[at], self.palette[at + 1], self.palette[at + 2]];
        if wide { [b, g, r, 0xFF] } else { [widen(b), widen(g), widen(r), 0xFF] }
    }

    /// Draws what the CRT controller shows from `planes` (the first 256 KB of video memory)
    /// as BGRA pixels into `out`; returns its size, or none before a mode is set. `blink` is
    /// the phase of the cursor and of blinking characters.
    pub(crate) fn render(&self, planes: &[u8], blink: bool, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        let cr = &self.crtc;
        let columns = usize::from(cr[CR_HORIZONTAL_END]) + 1;
        let scanlines = (usize::from(cr[CR_VERTICAL_END])
            | usize::from(cr[CR_OVERFLOW] & 0x02) << 7
            | usize::from(cr[CR_OVERFLOW] & 0x40) << 3)
            + 1;
        // Until the video BIOS sets a mode, the registers describe no picture.
        if columns < 16 || scanlines < 100 || planes.len() < PLANES_SIZE {
            return None;
        }
        let start = usize::from(cr[CR_START_HIGH]) << 8 | usize::from(cr[CR_START_LOW]);
        // Bytes from one line to the next in each plane.
        let pitch = usize::from(cr[CR_OFFSET]) * 2;
        let blank = self.attribute_index & AR_SHOWING == 0 || self.sequencer[SEQ_CLOCKING] & SCREEN_OFF != 0;
        let byte = |offset: usize| planes[offset & (PLANES_SIZE - 1)];
        if self.graphics[GR_MISC] & GRAPHICS_MODE == 0 {
            return self.render_text(planes, blink, (columns, scanlines), out, blank);
        }
        // Scan doubling shows each line twice; a row of `row_lines` lines shows one line
        // of memory, except in CGA modes, which take the row's odd lines 8 KB further in the
        // guest's window (and, Hercules style, every other pair 16 KB further). In word mode
        // (odd/even memory) 8 KB of the window are 4 KB of a plane.
        let lines = scanlines >> (cr[CR_MAX_SCAN_LINE] >> 7);
        let row_lines = usize::from(cr[CR_MAX_SCAN_LINE] & 0x1F) + 1;
        let mode = cr[CR_MODE];
        let banked = mode & 0x03 != 0x03;
        let height = if banked { lines } else { lines / row_lines };
        let line = |y: usize| {
            if !banked {
                return start + y * pitch;
            }
            let (row, scan) = (y / row_lines, y % row_lines);
            let bank = if mode & 0x40 != 0 { 13 } else { 12 };
            let mut offset = start + row * pitch;
            if mode & 0x01 == 0 {
                offset = offset & !(1 << bank) | (scan & 1) << bank;
            }
            if mode & 0x02 == 0 {
                offset = offset & !(2 << bank) | (scan & 2) << bank;
            }
            offset
        };
        if self.graphics[GR_MODE] & MODE_256_COLORS != 0 {
            // Two dots per pixel: a 640-dot line holds 320 pixels, a byte each, in plane
            // order (chain-4 and unchained "mode X" alike).
            return paint(out, blank, (columns * 4, height), |x, y| {
                self.dac_colour(byte(line(y) * 4 + x), false)
            });
        }
        let colours = self.colours16();
        let enabled = self.attribute[AR_PLANE_ENABLE] & 0x0F;
        if self.graphics[GR_MODE] & MODE_CGA_COLORS != 0 {
            // CGA's 4 colours (modes 4 and 5): two bits per pixel, the even byte (plane 0,
            // with plane 2 above it) then the odd one (plane 1, with plane 3).
            return paint(out, blank, (columns * 8, height), |x, y| {
                let at = (line(y) + x / 8) * 4 + usize::from(x % 8 >= 4);
                let shift = 6 - 2 * (x % 4);
                let colour = (byte(at) >> shift & 3) | (byte(at + 2) >> shift & 3) << 2;
                colours[usize::from(colour & enabled)]
            });
        }
        paint(out, blank, (columns * 8, height), |x, y| {
            let at = (line(y) + x / 8) * 4;
            let bit = 7 - x % 8;
            let colour = (0..4).fold(0, |colour, plane| colour | (byte(at + plane) >> bit & 1) << plane);
            colours[usize::from(colour & enabled)]
        })
    }

    fn render_text(
        &self,
        planes: &[u8],
        blink: bool,
        (columns, scanlines): (usize, usize),
        out: &mut Vec<u8>,
        blank: bool,
    ) -> Option<(u32, u32)> {
        let cr = &self.crtc;
        let byte = |offset: usize| planes[offset & (PLANES_SIZE - 1)];
        let char_width = if self.sequencer[SEQ_CLOCKING] & NINE_DOT_OFF != 0 { 8 } else { 9 };
        let char_height = usize::from(cr[CR_MAX_SCAN_LINE] & 0x1F) + 1;
        let rows = scanlines / (char_height << (cr[CR_MAX_SCAN_LINE] >> 7));
        let start = usize::from(cr[CR_START_HIGH]) << 8 | usize::from(cr[CR_START_LOW]);
        let pitch = usize::from(cr[CR_OFFSET]) * 2;
        let cursor = (usize::from(cr[CR_CURSOR_HIGH]) << 8 | usize::from(cr[CR_CURSOR_LOW])).wrapping_sub(start);
        let cursor_lines = usize::from(cr[CR_CURSOR_START] & 0x1F)..=usize::from(cr[CR_CURSOR_END] & 0x1F);
        let cursor_shown = cr[CR_CURSOR_START] & 0x20 == 0 && blink;
        // Character maps B (attribute bit 3 clear) and A, in plane 2.
        let map = self.sequencer[SEQ_CHARACTER_MAP];
        let fonts = [
            usize::from(map >> 4 & 1 | map << 1 & 6) * 8192 * 4 + 2,
            usize::from(map >> 5 & 1 | map >> 1 & 6) * 8192 * 4 + 2,
        ];
        let mode = self.attribute[AR_MODE];
        let colours = self.colours16();
        paint(out, blank, (columns * char_width, rows * char_height), |x, y| {
            let (column, row) = (x / char_width, y / char_height);
            let (dot, line) = (x % char_width, y % char_height);
            let cell = (start + row * pitch + column) * 4;
            let (character, attribute) = (byte(cell), byte(cell + 1));
            let (mut foreground, mut background) = (attribute & 0x0F, attribute >> 4);
            if mode & AR_BLINK != 0 {
                background &= 7;
                if attribute & 0x80 != 0 && !blink {
                    foreground = background;
                }
            }
            let glyph = byte(fonts[usize::from(attribute >> 3 & 1)] + (usize::from(character) * 32 + line) * 4);
            let lit = match dot {
                0..8 => glyph >> (7 - dot) & 1 != 0,
                // The ninth dot repeats the eighth for line drawing characters only.
                _ => mode & AR_LINE_GRAPHICS != 0 && (0xC0..=0xDF).contains(&character) && glyph & 1 != 0,
            };
            let at_cursor = cursor_shown && row * columns + column == cursor && cursor_lines.contains(&line);
            colours[usize::from(if lit || at_cursor { foreground } else { background })]
        })
    }
}

/// Fills `out` with `width` x `height` BGRA pixels from `pixel`, or black when `blank`.
fn paint(
    out: &mut Vec<u8>,
    blank: bool,
    (width, height): (usize, usize),
    mut pixel: impl FnMut(usize, usize) -> [u8; 4],
) -> Option<(u32, u32)> {
    out.clear();
    out.reserve(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            out.extend(if blank { [0, 0, 0, 0xFF] } else { pixel(x, y) });
        }
    }
    Some((width as u32, height as u32))
}

/// The card's device: VGA registers and window, VBE registers, the bochs-display side.
pub struct StdVga {
    display: BochsDisplay,
    screen: Screen,
    registers: Arc<Mutex<Registers>>,
    dispi_index: u16,
    maps: MapRequests,
    /// The part of video memory mapped at the window now, as (host address, size).
    alias: Option<(usize, u64)>,
}

impl StdVga {
    /// The card as PCI function 0 of `slot`, with its video BIOS if given and a monitor whose
    /// native resolution is `resolution`; the device to put on the bus at `PORTS`,
    /// `DISPI_PORTS` and `WINDOW`; and the window's handle. `maps` maps the window onto video
    /// memory in linear modes.
    pub fn function(
        slot: u8,
        video_bios: Option<Vec<u8>>,
        resolution: (u32, u32),
        maps: MapRequests,
    ) -> Result<(Function, Arc<Mutex<StdVga>>, Screen)> {
        // Its BIOS has a real text mode: no small boot monitor needed, unlike bochs-display's.
        let (display, screen) = BochsDisplay::new(false, resolution)?;
        let registers = Arc::new(Mutex::new(Registers::default()));
        let screen = screen.with_vga(registers.clone());
        let vga = Arc::new(Mutex::new(StdVga {
            display,
            screen: screen.clone(),
            registers,
            dispi_index: 0,
            maps,
            alias: None,
        }));
        let function = Function::new(slot, 0, 0x1234, 0x1111, 0x03_00_00, false);
        let function = BochsDisplay::add_bars(function, &screen, video_bios).with_device(Bars(vga.clone()));
        Ok((function, vga, screen))
    }

    /// Video memory, which the guest also reaches through the framebuffer BAR.
    fn video_memory(&mut self) -> &mut [u8] {
        // SAFETY: the card's whole video memory, alive as long as its screen. The guest and
        // the window access it at the same time, which only tears the picture.
        unsafe { std::slice::from_raw_parts_mut(self.screen.video_memory(), VIDEO_MEMORY) }
    }

    /// Where the window starts in video memory while VBE shows a mode: the bank.
    fn vbe_bank(&self) -> Option<usize> {
        let dispi = self.screen.dispi();
        let bank = usize::from(dispi[display::INDEX_BANK]) * BANK_SIZE;
        (dispi[display::INDEX_ENABLE] & display::ENABLED != 0 && bank + BANK_SIZE <= VIDEO_MEMORY).then_some(bank)
    }

    fn read_window(&mut self, address: usize) -> u8 {
        if let Some(bank) = self.vbe_bank() {
            return match address < BANK_SIZE {
                true => self.video_memory()[bank + address],
                false => 0xFF,
            };
        }
        let registers = self.registers.clone();
        lock(&registers).read_memory(self.video_memory(), address)
    }

    fn write_window(&mut self, address: usize, value: u8) {
        if let Some(bank) = self.vbe_bank() {
            if address < BANK_SIZE {
                self.video_memory()[bank + address] = value;
            }
            return;
        }
        let registers = self.registers.clone();
        lock(&registers).write_memory(self.video_memory(), address, value);
    }

    fn write_port(&mut self, port: u16, value: u8) {
        lock(&self.registers).write_port(port, value);
        self.update_alias();
    }

    fn read_port(&mut self, port: u16) -> u8 {
        lock(&self.registers).read_port(port)
    }

    fn write_dispi(&mut self, value: u16) {
        self.display.set_register(usize::from(self.dispi_index), value);
        self.update_alias();
    }

    /// Maps the window onto video memory when the guest addresses it linearly (VBE banks,
    /// chain-4 with all planes written), so those writes cost no exit; unmaps it otherwise.
    fn update_alias(&mut self) {
        let base = self.screen.video_memory() as usize;
        let wanted = match self.vbe_bank() {
            Some(bank) => Some((base + bank, BANK_SIZE as u64)),
            None => {
                let registers = lock(&self.registers);
                let linear = registers.sequencer[SEQ_MEMORY_MODE] & CHAIN_4 != 0
                    && registers.sequencer[SEQ_MAP_MASK] & 0x0F == 0x0F;
                match (registers.graphics[GR_MISC] >> 2) & 3 {
                    0 if linear => Some((base, 0x20000)),
                    1 if linear => Some((base, 0x10000)),
                    _ => None,
                }
            }
        };
        if wanted == self.alias {
            return;
        }
        let mut maps = lock(&self.maps);
        if let Some((host, size)) = self.alias {
            maps.push(MapRequest { host, size, from: Some(WINDOW.start), to: None });
        }
        if let Some((host, size)) = wanted {
            maps.push(MapRequest { host, size, from: None, to: Some(WINDOW.start) });
        }
        self.alias = wanted;
    }
}

impl Device for StdVga {
    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        if DISPI_PORTS.contains(&port) {
            return match port {
                0x1CE => u32::from(self.dispi_index),
                _ => u32::from(self.display.register(usize::from(self.dispi_index))),
            };
        }
        (0..u16::from(size)).fold(0, |value, index| value | u32::from(self.read_port(port + index)) << (index * 8))
    }

    fn io_write(&mut self, port: u16, size: u8, value: u32) {
        if DISPI_PORTS.contains(&port) {
            match port {
                0x1CE => self.dispi_index = value as u16,
                _ => self.write_dispi(value as u16),
            }
            return;
        }
        // `out dx, ax` to an index port writes the index, then the data port after it.
        for index in 0..u16::from(size) {
            self.write_port(port + index, (value >> (index * 8)) as u8);
        }
    }

    fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = self.read_window((address - WINDOW.start) as usize + index);
        }
    }

    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        for (index, byte) in data.iter().enumerate() {
            self.write_window((address - WINDOW.start) as usize + index, *byte);
        }
    }
}

/// The card's BARs: bochs-display's, plus the VGA registers in BAR 2 for drivers that
/// prefer memory to ports.
struct Bars(Arc<Mutex<StdVga>>);

impl PciDevice for Bars {
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        let mut vga = lock(&self.0);
        if bar == 2 && BAR_PORTS.contains(&offset) {
            for (index, byte) in data.iter_mut().enumerate() {
                *byte = vga.read_port(0x3C0 + (offset - BAR_PORTS.start) as u16 + index as u16);
            }
        } else {
            vga.display.bar_read(bar, offset, data);
        }
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        let mut vga = lock(&self.0);
        if bar == 2 && BAR_PORTS.contains(&offset) {
            for (index, byte) in data.iter().enumerate() {
                vga.write_port(0x3C0 + (offset - BAR_PORTS.start) as u16 + index as u16, *byte);
            }
        } else {
            vga.display.bar_write(bar, offset, data);
            vga.update_alias();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(registers: &mut Registers, index_port: u16, index: u8, value: u8) {
        registers.write_port(index_port, index);
        registers.write_port(index_port + 1, value);
    }

    /// Mode 12h's memory setup: planar, A0000, all planes.
    fn planar() -> Registers {
        let mut registers = Registers::default();
        set(&mut registers, 0x3C4, SEQ_MEMORY_MODE as u8, 0x06);
        set(&mut registers, 0x3C4, SEQ_MAP_MASK as u8, 0x0F);
        set(&mut registers, 0x3CE, GR_MISC as u8, 0x05);
        set(&mut registers, 0x3CE, GR_BIT_MASK as u8, 0xFF);
        registers
    }

    #[test]
    fn planar_writes_follow_map_mask_bit_mask_and_set_reset() {
        let mut registers = planar();
        let mut vram = vec![0u8; PLANES_SIZE];
        // Plane 2 alone.
        set(&mut registers, 0x3C4, SEQ_MAP_MASK as u8, 0x04);
        registers.write_memory(&mut vram, 1, 0xA5);
        assert_eq!(&vram[4..8], &[0, 0, 0xA5, 0]);
        // Write mode 2, colour 0b1001 on the left four pixels only, all planes.
        set(&mut registers, 0x3C4, SEQ_MAP_MASK as u8, 0x0F);
        set(&mut registers, 0x3CE, GR_MODE as u8, 0x02);
        set(&mut registers, 0x3CE, GR_BIT_MASK as u8, 0xF0);
        registers.read_memory(&vram, 1);
        registers.write_memory(&mut vram, 1, 0x09);
        assert_eq!(&vram[4..8], &[0xF0, 0x00, 0x05, 0xF0]);
        // Read mode 1: which pixels have colour 9.
        set(&mut registers, 0x3CE, GR_MODE as u8, READ_MODE_1);
        set(&mut registers, 0x3CE, GR_COLOR_COMPARE as u8, 0x09);
        set(&mut registers, 0x3CE, GR_COLOR_DONT_CARE as u8, 0x0F);
        assert_eq!(registers.read_memory(&vram, 1), 0xF0);
    }

    #[test]
    fn latches_copy_all_planes_in_write_mode_1() {
        let mut registers = planar();
        let mut vram = vec![0u8; PLANES_SIZE];
        vram[0..4].copy_from_slice(&[1, 2, 3, 4]);
        registers.read_memory(&vram, 0);
        set(&mut registers, 0x3CE, GR_MODE as u8, 0x01);
        registers.write_memory(&mut vram, 7, 0);
        assert_eq!(&vram[28..32], &[1, 2, 3, 4]);
    }

    #[test]
    fn text_and_chain_4_addressing() {
        let mut registers = Registers::default();
        let mut vram = vec![0u8; PLANES_SIZE];
        // Text mode: B8000, odd/even.
        set(&mut registers, 0x3C4, SEQ_MEMORY_MODE as u8, 0x02);
        set(&mut registers, 0x3C4, SEQ_MAP_MASK as u8, 0x03);
        set(&mut registers, 0x3CE, GR_MISC as u8, 0x0E);
        registers.write_memory(&mut vram, 0x18002, b'A');
        registers.write_memory(&mut vram, 0x18003, 0x1F);
        assert_eq!(&vram[4..6], &[b'A', 0x1F]);
        assert_eq!(registers.read_memory(&vram, 0x18003), 0x1F);
        // Outside the B8000 window: nothing.
        registers.write_memory(&mut vram, 0x10000, 1);
        assert_eq!(registers.read_memory(&vram, 0x10000), 0xFF);
        // Mode 13h: linear bytes.
        set(&mut registers, 0x3C4, SEQ_MEMORY_MODE as u8, 0x0E);
        set(&mut registers, 0x3C4, SEQ_MAP_MASK as u8, 0x0F);
        set(&mut registers, 0x3CE, GR_MISC as u8, 0x05);
        registers.write_memory(&mut vram, 321, 7);
        assert_eq!(vram[321], 7);
    }

    #[test]
    fn dac_and_attribute_flip_flop() {
        let mut registers = Registers { misc: 1, ..Registers::default() };
        registers.write_port(0x3C8, 5);
        for component in [0x3F, 0x20, 0x00] {
            registers.write_port(0x3C9, component);
        }
        registers.write_port(0x3C7, 5);
        assert_eq!([0x3C9; 3].map(|port| registers.read_port(port)), [0x3F, 0x20, 0x00]);
        assert_eq!(registers.dac_colour(5, false), [0, 0x82, 0xFF, 0xFF]);
        registers.read_port(0x3DA);
        registers.write_port(0x3C0, 0x02);
        registers.write_port(0x3C0, 0x05);
        assert_eq!(registers.attribute[2], 0x05);
        // Port 0x3DA brings the flip-flop back to the index.
        registers.write_port(0x3C0, 0x03);
        registers.read_port(0x3DA);
        registers.write_port(0x3C0, AR_SHOWING | 0x04);
        assert_eq!(registers.attribute_index, AR_SHOWING | 0x04);
    }

    #[test]
    fn renders_a_text_cell_from_the_font_in_plane_2() {
        let mut registers = Registers { misc: 1, attribute_index: AR_SHOWING, ..Registers::default() };
        for (index, value) in [(1u8, 79u8), (0x07, 0x1F), (0x09, 0x0F), (0x12, 0x8F), (0x13, 40), (0x0A, 0x20)] {
            set(&mut registers, 0x3D4, index, value);
        }
        set(&mut registers, 0x3C4, SEQ_CLOCKING as u8, NINE_DOT_OFF);
        for index in 0..16 {
            registers.attribute[index] = index as u8;
        }
        // White is DAC 15.
        registers.palette[45..48].copy_from_slice(&[0x3F; 3]);
        let mut vram = vec![0u8; PLANES_SIZE];
        vram[0] = b'X';
        vram[1] = 0x0F;
        // The glyph's first line: its leftmost dot only.
        vram[usize::from(b'X') * 32 * 4 + 2] = 0x80;
        let mut out = Vec::new();
        assert_eq!(registers.render(&vram, true, &mut out), Some((640, 400)));
        assert_eq!(&out[0..8], &[0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0xFF]);
    }
}
