//! Intel High Definition Audio, as VirtualBox's default sound card: the ICH6 controller
//! (8086:2668, BAR 0 memory, interrupt pin A) with one output codec. Linux drives it with
//! snd_hda_intel and the generic codec parser, Windows with its in-box HDAudio driver.
//!
//! The driver talks to the codec through two rings in guest RAM (CORB for commands, RIRB
//! for responses) or the immediate command registers. Samples move by DMA along buffer
//! descriptor lists, paced by the host clock: the boot processor's loop calls `run` at the
//! deadlines it returns, as it does for USB, and the samples of the stream the DAC listens
//! to go to an `AudioOut`.

mod codec;

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::devices::Interrupts;
use crate::devices::pci::{Bar, Function, PciDevice};
use crate::kick::Doorbell;
use crate::memory::Dma;
use codec::Codec;

/// The PCI slot VirtualBox and QEMU put their HDA controller in.
pub const SLOT: u8 = 5;

const REGISTERS: u64 = 0x4000;
const INPUT_STREAMS: usize = 4;
const STREAMS: usize = 8;
/// Four output, four input streams, 64-bit addressing.
const GCAP: u32 = 0x4401;

// Global control.
const GCTL_CRST: u32 = 0x01;
// Interrupt control and status.
const INT_GLOBAL: u32 = 1 << 31;
const INT_CONTROLLER: u32 = 1 << 30;
// CORB and RIRB.
const CORB_RUN: u8 = 0x02;
const CORB_RP_RESET: u16 = 0x8000;
const RIRB_WP_RESET: u16 = 0x8000;
const RIRB_INTERRUPT: u8 = 0x01;
const RIRB_DMA: u8 = 0x02;
const RIRB_RESPONSE: u8 = 0x01;
/// Both rings hold 256 entries, the only size offered.
const RING_SIZE: u8 = 0x42;
// Immediate command status.
const IMMEDIATE_BUSY: u16 = 0x01;
const IMMEDIATE_VALID: u16 = 0x02;
// Stream descriptor control and status.
const SD_RESET: u32 = 0x01;
const SD_RUN: u32 = 0x02;
const SD_IOC_ENABLE: u32 = 0x04;
const SD_COMPLETE: u8 = 0x04;
const SD_FIFO_READY: u8 = 0x20;

/// Where the samples of the codec's DAC go.
pub trait AudioOut: Send {
    /// Stereo frames at `rate` Hz.
    fn play(&mut self, frames: &[[i16; 2]], rate: u32);
}

/// One stream descriptor (SDn) and where its DMA stands.
#[derive(Default)]
struct Stream {
    control: u32,
    status: u8,
    position: u32,
    cyclic_length: u32,
    last_index: u16,
    format: u16,
    bdl: u64,
    /// The buffer descriptor being played, and the bytes of it done.
    entry: u16,
    entry_done: u32,
    /// When the stream started, and the frames moved since: the host clock paces DMA.
    started: Option<Instant>,
    frames: u64,
}

impl Stream {
    fn running(&self) -> bool {
        self.control & SD_RUN != 0
    }

    /// Sample rate and bytes per frame of SDnFMT; none for formats the codec does not offer.
    fn layout(&self) -> Option<(u32, usize)> {
        format_layout(self.format)
    }

    fn reset(&mut self) {
        *self = Self {
            control: self.control & SD_RESET,
            ..Self::default()
        };
    }
}

/// Rate and frame size of an HDA stream format: base 48 or 44.1 kHz times MULT over DIV,
/// 16-bit samples only.
fn format_layout(format: u16) -> Option<(u32, usize)> {
    let base = if format & 0x4000 != 0 { 44_100 } else { 48_000 };
    let multiply = u32::from((format >> 11) & 7) + 1;
    let divide = u32::from((format >> 8) & 7) + 1;
    let bits = (format >> 4) & 7;
    let channels = usize::from(format & 0xF) + 1;
    (bits == 1).then_some((base * multiply / divide, 2 * channels))
}

pub struct Hda {
    codec: Codec,
    global_control: u32,
    wake_enable: u16,
    state_change: u16,
    interrupt_control: u32,
    sync: u32,
    corb_base: u64,
    corb_write: u16,
    corb_read: u16,
    corb_reset: bool,
    corb_control: u8,
    corb_status: u8,
    rirb_base: u64,
    rirb_write: u16,
    response_count: u16,
    rirb_control: u8,
    rirb_status: u8,
    immediate_command: u32,
    immediate_response: u32,
    immediate_status: u16,
    position_buffer: u64,
    streams: [Stream; STREAMS],
    /// Interrupt causes already signalled: a new one raises another edge.
    causes: u32,
    clock: Instant,
    dma: Dma,
    interrupts: Interrupts,
    doorbell: Option<Doorbell>,
    line: u8,
    output: Option<Box<dyn AudioOut>>,
    samples: Vec<[i16; 2]>,
}

impl Hda {
    pub fn new(dma: Dma, interrupts: Interrupts, output: Option<Box<dyn AudioOut>>) -> Self {
        Self {
            codec: Codec::default(),
            global_control: 0,
            wake_enable: 0,
            state_change: 0,
            interrupt_control: 0,
            sync: 0,
            corb_base: 0,
            corb_write: 0,
            corb_read: 0,
            corb_reset: false,
            corb_control: 0,
            corb_status: 0,
            rirb_base: 0,
            rirb_write: 0,
            response_count: 1,
            rirb_control: 0,
            rirb_status: 0,
            immediate_command: 0,
            immediate_response: 0,
            immediate_status: 0,
            position_buffer: 0,
            streams: Default::default(),
            causes: 0,
            clock: Instant::now(),
            dma,
            interrupts,
            doorbell: None,
            line: 0,
            output,
            samples: Vec::new(),
        }
    }

    /// Rung when a stream starts, so the boot processor picks up the new deadline.
    pub fn with_doorbell(mut self, doorbell: Doorbell) -> Self {
        self.doorbell = Some(doorbell);
        self
    }

    /// The controller as PCI function 05.0.
    pub fn function(hda: Arc<Mutex<Hda>>) -> Function {
        let registers = Bar {
            size: REGISTERS,
            io: false,
            prefetchable: false,
            backing: None,
        };
        Function::new(SLOT, 0, 0x8086, 0x2668, 0x04_03_00, false)
            .with_bar(0, registers)
            .with_interrupt_pin(1)
            .with_device(Controller(hda))
    }

    /// Link reset: everything but the wake registers returns to its power-on value.
    fn reset(&mut self) {
        self.codec = Codec::default();
        self.interrupt_control = 0;
        self.sync = 0;
        self.corb_base = 0;
        self.corb_write = 0;
        self.corb_read = 0;
        self.corb_reset = false;
        self.corb_control = 0;
        self.corb_status = 0;
        self.rirb_base = 0;
        self.rirb_write = 0;
        self.response_count = 1;
        self.rirb_control = 0;
        self.rirb_status = 0;
        self.immediate_status = 0;
        self.position_buffer = 0;
        self.streams = Default::default();
        self.causes = 0;
    }

    /// INTSTS: a bit per stream needing attention, the controller bit, and the global one.
    fn interrupt_status(&self) -> u32 {
        let mut status = 0;
        for (index, stream) in self.streams.iter().enumerate() {
            let complete = stream.status & SD_COMPLETE != 0 && stream.control & SD_IOC_ENABLE != 0;
            // Completion, or FIFO and descriptor errors.
            if complete || stream.status & 0x18 != 0 {
                status |= 1 << index;
            }
        }
        if self.rirb_status & 0x05 != 0 || self.state_change & self.wake_enable != 0 {
            status |= INT_CONTROLLER;
        }
        if status != 0 {
            status |= INT_GLOBAL;
        }
        status
    }

    /// Raises an edge for each new enabled cause. The line is shared and edge-triggered here,
    /// so a cause appearing while others wait gets its own edge.
    fn update_interrupt(&mut self) {
        let control = self.interrupt_control;
        let causes = if control & INT_GLOBAL != 0 {
            self.interrupt_status() & control & !INT_GLOBAL
        } else {
            0
        };
        let new = causes & !self.causes != 0;
        self.causes = causes;
        if new && (1..16).contains(&self.line) {
            self.interrupts.raise(self.line);
        }
    }

    fn wall_clock(&self) -> u32 {
        // 24 MHz.
        (self.clock.elapsed().as_nanos() * 24 / 1000) as u32
    }

    fn command(&mut self, command: u32) -> Option<u32> {
        let codec = command >> 28;
        let nid = (command >> 20) as u8;
        (codec == 0).then(|| self.codec.command(nid, command & 0xF_FFFF))
    }

    /// Runs the commands between the CORB read and write pointers, responses into the RIRB.
    fn process_corb(&mut self) {
        if self.corb_control & CORB_RUN == 0 || self.rirb_control & RIRB_DMA == 0 {
            return;
        }
        let mut answered = false;
        while self.corb_read != self.corb_write {
            self.corb_read = (self.corb_read + 1) % 256;
            let mut entry = [0u8; 4];
            if !self.dma.read(self.corb_base + 4 * u64::from(self.corb_read), &mut entry) {
                continue;
            }
            let command = u32::from_le_bytes(entry);
            if let Some(response) = self.command(command) {
                self.rirb_write = (self.rirb_write + 1) % 256;
                let mut entry = [0u8; 8];
                entry[..4].copy_from_slice(&response.to_le_bytes());
                entry[4] = (command >> 28) as u8; // The codec that answered.
                self.dma.write(self.rirb_base + 8 * u64::from(self.rirb_write), &entry);
                answered = true;
            }
        }
        if answered && self.rirb_control & RIRB_INTERRUPT != 0 {
            self.rirb_status |= RIRB_RESPONSE;
            self.update_interrupt();
        }
    }

    /// Moves the samples due since the last call for every running stream, and returns when
    /// it should be called again.
    pub fn run(&mut self, now: Instant) -> Option<Instant> {
        let mut deadline: Option<Instant> = None;
        for index in INPUT_STREAMS..STREAMS {
            if let Some(next) = self.play(index, now) {
                deadline = Some(deadline.map_or(next, |current| current.min(next)));
            }
        }
        self.update_interrupt();
        deadline
    }

    /// One output stream: DMA from its buffer descriptors at the stream's rate.
    fn play(&mut self, index: usize, now: Instant) -> Option<Instant> {
        let stream = &mut self.streams[index];
        if !stream.running() || self.sync & 1 << index != 0 || stream.bdl == 0 {
            return None;
        }
        let (rate, frame) = stream.layout()?;
        let started = *stream.started.get_or_insert(now);
        let due = (now.duration_since(started).as_nanos() * u128::from(rate) / 1_000_000_000) as u64;
        let mut frames = due.saturating_sub(stream.frames);
        // Far behind (the machine was paused or stalled): pace again from now, no burst.
        if frames > u64::from(rate / 5) {
            stream.started = Some(now);
            stream.frames = 0;
            frames = 0;
        }
        let mut bytes = Vec::with_capacity(frames as usize * frame);
        let mut left = frames as usize * frame;
        let mut descriptor = [0u8; 16];
        while left > 0 {
            let at = stream.bdl + 16 * u64::from(stream.entry);
            if !self.dma.read(at, &mut descriptor) {
                break;
            }
            let address = u64::from_le_bytes(descriptor[0..8].try_into().expect("8 bytes"));
            let length = u32::from_le_bytes(descriptor[8..12].try_into().expect("4 bytes"));
            let interrupt = descriptor[12] & 1 != 0;
            let chunk = (length.saturating_sub(stream.entry_done) as usize).min(left);
            let start = bytes.len();
            bytes.resize(start + chunk, 0);
            self.dma.read(address + u64::from(stream.entry_done), &mut bytes[start..]);
            left -= chunk;
            stream.entry_done += chunk as u32;
            stream.position = match stream.cyclic_length {
                0 => 0,
                length => (stream.position + chunk as u32) % length,
            };
            if stream.entry_done >= length {
                stream.entry_done = 0;
                stream.entry = if stream.entry >= stream.last_index { 0 } else { stream.entry + 1 };
                if interrupt {
                    stream.status |= SD_COMPLETE;
                }
            }
        }
        stream.frames += frames;
        // Next call: when the current descriptor ends (its interrupt is due then), and at
        // least every 5 ms so the host gets a steady flow.
        let entry_left = self.entry_left(index).unwrap_or(0) / frame as u64;
        let stream = &self.streams[index];
        let end = started + Duration::from_nanos((stream.frames + entry_left.max(1)) * 1_000_000_000 / u64::from(rate));
        let position = stream.position;
        let tag = (stream.control >> 20) as u8 & 0xF;
        self.write_position(index, position);
        if tag != 0 && tag == self.codec.stream_tag() {
            self.output_samples(&bytes, frame, rate);
        }
        Some(end.min(now + Duration::from_millis(5)))
    }

    /// Bytes left in the stream's current buffer descriptor.
    fn entry_left(&self, index: usize) -> Option<u64> {
        let stream = &self.streams[index];
        let mut length = [0u8; 4];
        self.dma
            .read(stream.bdl + 16 * u64::from(stream.entry) + 8, &mut length)
            .then(|| u64::from(u32::from_le_bytes(length).saturating_sub(stream.entry_done)))
    }

    /// Converts 16-bit frames of any channel count to stereo at the DAC's gain.
    fn output_samples(&mut self, bytes: &[u8], frame: usize, rate: u32) {
        let Some(output) = &mut self.output else {
            return;
        };
        let gain = self.codec.gain();
        let sample = |frame: &[u8], channel: usize, gain: f32| {
            let value = i16::from_le_bytes([frame[2 * channel], frame[2 * channel + 1]]);
            (f32::from(value) * gain) as i16
        };
        self.samples.clear();
        self.samples.extend(bytes.chunks_exact(frame).map(|frame| {
            let right = if frame.len() >= 4 { 1 } else { 0 };
            [sample(frame, 0, gain[0]), sample(frame, right, gain[1])]
        }));
        if !self.samples.is_empty() {
            output.play(&self.samples, rate);
        }
    }

    /// The DMA position buffer: each stream's LPIB, 8 bytes apart, when the driver enabled it.
    fn write_position(&self, index: usize, position: u32) {
        if self.position_buffer & 1 != 0 {
            let at = (self.position_buffer & !0x7F) + 8 * index as u64;
            self.dma.write(at, &position.to_le_bytes());
        }
    }

    fn read(&self, offset: u64) -> u32 {
        match offset {
            0x00 => 0x0100_0000 | GCAP, // Version 1.0.
            0x04 => 0x001D_003C,        // Output and input payload capability.
            0x08 => self.global_control,
            0x0C => u32::from(self.wake_enable) | u32::from(self.state_change) << 16,
            0x20 => self.interrupt_control,
            0x24 => self.interrupt_status(),
            0x30 => self.wall_clock(),
            0x34 | 0x38 => self.sync,
            0x40 => self.corb_base as u32,
            0x44 => (self.corb_base >> 32) as u32,
            0x48 => {
                let read = if self.corb_reset { CORB_RP_RESET } else { self.corb_read };
                u32::from(self.corb_write) | u32::from(read) << 16
            }
            0x4C => {
                u32::from(self.corb_control)
                    | u32::from(self.corb_status) << 8
                    | u32::from(RING_SIZE) << 16
            }
            0x50 => self.rirb_base as u32,
            0x54 => (self.rirb_base >> 32) as u32,
            0x58 => u32::from(self.rirb_write) | u32::from(self.response_count) << 16,
            0x5C => {
                u32::from(self.rirb_control)
                    | u32::from(self.rirb_status) << 8
                    | u32::from(RING_SIZE) << 16
            }
            0x60 => self.immediate_command,
            0x64 => self.immediate_response,
            0x68 => u32::from(self.immediate_status),
            0x70 => self.position_buffer as u32,
            0x74 => (self.position_buffer >> 32) as u32,
            0x80..0x180 => self.stream_read(((offset - 0x80) / 0x20) as usize, offset & 0x1F),
            // Position aliases (SDnLPIBA).
            0x2080..0x2180 if offset & 0x1F == 4 => self.streams[((offset - 0x2080) / 0x20) as usize].position,
            _ => 0,
        }
    }

    fn stream_read(&self, index: usize, register: u64) -> u32 {
        let stream = &self.streams[index];
        match register {
            0x00 => {
                let ready = if stream.running() { SD_FIFO_READY } else { 0 };
                stream.control | u32::from(stream.status | ready) << 24
            }
            0x04 => stream.position,
            0x08 => stream.cyclic_length,
            0x0C => u32::from(stream.last_index) | 0x0004 << 16, // FIFO watermark 32 bytes.
            0x10 => {
                let fifo_size: u32 = if index < INPUT_STREAMS { 0x77 } else { 0xFF };
                fifo_size | u32::from(stream.format) << 16
            }
            0x18 => stream.bdl as u32,
            0x1C => (stream.bdl >> 32) as u32,
            _ => 0,
        }
    }

    /// A write of the bytes in `mask` of the register dword at `offset`.
    fn write(&mut self, offset: u64, value: u32, mask: u32) {
        let merge = |old: u32| old & !mask | value & mask;
        let cleared = value & mask; // Bits written as 1, for write-one-to-clear registers.
        match offset {
            0x08 => {
                let before = self.global_control;
                self.global_control = merge(before) & 0x103;
                if self.global_control & GCTL_CRST == 0 {
                    self.reset();
                } else if before & GCTL_CRST == 0 {
                    // Out of reset, the codec announces itself.
                    self.state_change |= 1;
                }
            }
            0x0C => {
                self.wake_enable = merge(u32::from(self.wake_enable)) as u16 & 0x7FFF;
                self.state_change &= !((cleared >> 16) as u16);
            }
            0x20 => self.interrupt_control = merge(self.interrupt_control),
            0x34 | 0x38 => self.sync = merge(self.sync) & 0xFF,
            0x40 => self.corb_base = self.corb_base & !0xFFFF_FFFF | u64::from(merge(self.corb_base as u32) & !0x7F),
            0x44 => self.corb_base = self.corb_base as u32 as u64 | u64::from(merge((self.corb_base >> 32) as u32)) << 32,
            0x48 => {
                if mask & 0xFF != 0 {
                    self.corb_write = (value & 0xFF) as u16;
                }
                if mask & 0xFFFF_0000 != 0 {
                    let read = (value >> 16) as u16;
                    self.corb_reset = read & CORB_RP_RESET != 0;
                    if self.corb_reset {
                        self.corb_read = 0;
                    }
                }
                self.process_corb();
            }
            0x4C => {
                if mask & 0xFF != 0 {
                    self.corb_control = value as u8 & 0x03;
                }
                if mask & 0xFF00 != 0 {
                    self.corb_status &= !((value >> 8) as u8);
                }
                self.process_corb();
            }
            0x50 => self.rirb_base = self.rirb_base & !0xFFFF_FFFF | u64::from(merge(self.rirb_base as u32) & !0x7F),
            0x54 => self.rirb_base = self.rirb_base as u32 as u64 | u64::from(merge((self.rirb_base >> 32) as u32)) << 32,
            0x58 => {
                if mask & 0xFFFF != 0 && value as u16 & RIRB_WP_RESET != 0 {
                    self.rirb_write = 0;
                }
                if mask & 0xFFFF_0000 != 0 {
                    self.response_count = (value >> 16) as u16 & 0xFF;
                }
            }
            0x5C => {
                if mask & 0xFF != 0 {
                    self.rirb_control = value as u8 & 0x07;
                }
                if mask & 0xFF00 != 0 {
                    self.rirb_status &= !((value >> 8) as u8);
                }
                self.process_corb();
            }
            0x60 => self.immediate_command = merge(self.immediate_command),
            0x68 => {
                let written = (value & mask) as u16;
                self.immediate_status &= !(written & IMMEDIATE_VALID);
                if written & IMMEDIATE_BUSY != 0
                    && let Some(response) = self.command(self.immediate_command)
                {
                    self.immediate_response = response;
                    self.immediate_status |= IMMEDIATE_VALID;
                }
            }
            0x70 => {
                self.position_buffer = self.position_buffer & !0xFFFF_FFFF | u64::from(merge(self.position_buffer as u32));
            }
            0x74 => {
                self.position_buffer =
                    self.position_buffer as u32 as u64 | u64::from(merge((self.position_buffer >> 32) as u32)) << 32;
            }
            0x80..0x180 => self.stream_write(((offset - 0x80) / 0x20) as usize, offset & 0x1F, value, mask),
            _ => {}
        }
        self.update_interrupt();
    }

    fn stream_write(&mut self, index: usize, register: u64, value: u32, mask: u32) {
        let merge = |old: u32| old & !mask | value & mask;
        let stream = &mut self.streams[index];
        match register {
            0x00 => {
                if mask & 0xFF_FFFF != 0 {
                    let before = stream.control;
                    stream.control = merge(before) & 0xFF_FFFF;
                    if stream.control & SD_RESET != 0 {
                        stream.reset();
                    } else if stream.running() != (before & SD_RUN != 0) {
                        // Paced again from when it (re)starts.
                        stream.started = None;
                        stream.frames = 0;
                        if let Some(doorbell) = &self.doorbell {
                            doorbell.ring();
                        }
                    }
                }
                if mask & 0xFF00_0000 != 0 {
                    stream.status &= !((value >> 24) as u8);
                }
            }
            0x08 => stream.cyclic_length = merge(stream.cyclic_length),
            0x0C => stream.last_index = merge(u32::from(stream.last_index)) as u16 & 0xFF,
            0x10 => stream.format = (merge(u32::from(stream.format) << 16) >> 16) as u16,
            0x18 => stream.bdl = stream.bdl & !0xFFFF_FFFF | u64::from(merge(stream.bdl as u32) & !0x7F),
            0x1C => stream.bdl = stream.bdl as u32 as u64 | u64::from(merge((stream.bdl >> 32) as u32)) << 32,
            _ => {}
        }
    }
}

/// The controller behind its PCI function.
struct Controller(Arc<Mutex<Hda>>);

impl Controller {
    fn lock(&self) -> MutexGuard<'_, Hda> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

impl PciDevice for Controller {
    fn bar_read(&mut self, _bar: usize, offset: u64, data: &mut [u8]) {
        let hda = self.lock();
        // Byte by byte from the dwords they sit in: drivers read 8, 16 and 32 bits anywhere.
        for (index, byte) in data.iter_mut().enumerate() {
            let at = offset + index as u64;
            *byte = (hda.read(at & !3) >> (8 * (at & 3))) as u8;
        }
    }

    fn bar_write(&mut self, _bar: usize, offset: u64, data: &[u8]) {
        let mut hda = self.lock();
        // Grouped by dword, with a mask of the bytes written: a byte write to a status
        // register must leave its neighbours alone.
        let mut index = 0;
        while index < data.len() {
            let at = offset + index as u64;
            let (dword, shift) = (at & !3, at & 3);
            let (mut value, mut mask) = (0u32, 0u32);
            let mut byte = shift;
            while byte < 4 && index < data.len() {
                value |= u32::from(data[index]) << (8 * byte);
                mask |= 0xFF << (8 * byte);
                byte += 1;
                index += 1;
            }
            hda.write(dword, value, mask);
        }
    }

    fn config_write(&mut self, offset: u8, value: u8) {
        if offset == 0x3C {
            self.lock().line = value;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{GuestMemory, HostPages, Region};

    struct Recorder(Arc<Mutex<Vec<[i16; 2]>>>);

    impl AudioOut for Recorder {
        fn play(&mut self, frames: &[[i16; 2]], _rate: u32) {
            self.0.lock().unwrap().extend_from_slice(frames);
        }
    }

    /// A controller over 64 KB of RAM, which must outlive it.
    fn controller() -> (Hda, GuestMemory) {
        let pic = Arc::new(Mutex::new(crate::devices::Pic::new()));
        let ioapic = Arc::new(Mutex::new(crate::devices::IoApic::new(|_| {})));
        let mut memory = GuestMemory::default();
        memory.add(Region { start: 0, pages: HostPages::new(0x10000).expect("memory"), writable: true });
        (Hda::new(memory.dma(), Interrupts::new(pic, ioapic), None), memory)
    }

    fn write32(hda: &mut Hda, offset: u64, value: u32) {
        hda.write(offset, value, u32::MAX);
    }

    #[test]
    fn formats() {
        assert_eq!(format_layout(0x0011), Some((48_000, 4)));
        assert_eq!(format_layout(0x4011), Some((44_100, 4)));
        assert_eq!(format_layout(0x0031), None); // 24-bit.
    }

    #[test]
    fn codec_answers_through_the_rings() {
        let (mut hda, _memory) = controller();
        let dma = hda.dma.clone();
        write32(&mut hda, 0x08, GCTL_CRST);
        assert_eq!(hda.read(0x0C) >> 16, 1); // Codec 0 present.
        write32(&mut hda, 0x40, 0x1000);
        write32(&mut hda, 0x50, 0x2000);
        // CORB entry 1: codec 0, root node, GET_PARAMETER vendor id.
        dma.write(0x1004, &0x000F_0000u32.to_le_bytes());
        write32(&mut hda, 0x5C, u32::from(RIRB_DMA | RIRB_INTERRUPT));
        write32(&mut hda, 0x4C, u32::from(CORB_RUN));
        write32(&mut hda, 0x48, 1);
        let mut response = [0u8; 4];
        dma.read(0x2008, &mut response);
        assert_eq!(u32::from_le_bytes(response), 0x1AF4_0010);
        assert_eq!(hda.read(0x58) & 0xFF, 1);
        assert_eq!(hda.read(0x48) >> 16, 1);
        assert_ne!(hda.read(0x5C) >> 8 & 1, 0);
    }

    #[test]
    fn immediate_commands() {
        let (mut hda, _memory) = controller();
        write32(&mut hda, 0x08, GCTL_CRST);
        write32(&mut hda, 0x60, 0x001F_0004); // AFG: subordinate nodes.
        write32(&mut hda, 0x68, 1);
        assert_eq!(hda.read(0x64), 0x0002_0002);
        assert_eq!(hda.read(0x68) & 3, 2);
    }

    #[test]
    fn plays_a_stream_on_time_with_its_interrupt() {
        let (mut hda, _memory) = controller();
        let played = Arc::new(Mutex::new(Vec::new()));
        hda.output = Some(Box::new(Recorder(played.clone())));
        let dma = hda.dma.clone();
        write32(&mut hda, 0x08, GCTL_CRST);
        hda.codec.command(2, 0x70610); // DAC on stream 1.
        hda.codec.command(3, 0x70740); // Pin output on.
        // Two descriptors of 480 bytes (10 ms at 48 kHz stereo), interrupt on both.
        for (entry, address) in [(0u64, 0x4000u64), (1, 0x5000)] {
            let mut descriptor = [0u8; 16];
            descriptor[0..8].copy_from_slice(&address.to_le_bytes());
            descriptor[8..12].copy_from_slice(&1920u32.to_le_bytes());
            descriptor[12] = 1;
            dma.write(0x3000 + 16 * entry, &descriptor);
        }
        dma.write(0x4000, &[0x10, 0x00, 0x20, 0x00]);
        let sd = 0x80 + 0x20 * 4; // First output stream.
        write32(&mut hda, sd + 0x08, 3840);
        write32(&mut hda, sd + 0x0C, 1);
        write32(&mut hda, sd + 0x10, 0x0011 << 16);
        write32(&mut hda, sd + 0x18, 0x3000);
        write32(&mut hda, 0x20, INT_GLOBAL | 1 << 4);
        write32(&mut hda, sd, 1 << 20 | SD_RUN | SD_IOC_ENABLE);
        let start = Instant::now();
        assert!(hda.run(start).is_some());
        let deadline = hda.run(start + Duration::from_millis(5)).unwrap();
        assert_eq!(hda.read(sd + 4), 960); // 5 ms.
        assert_eq!(deadline, start + Duration::from_millis(10));
        hda.run(start + Duration::from_millis(10));
        assert_eq!(hda.read(sd + 4), 1920);
        assert_ne!(hda.read(0x24) & 1 << 4, 0);
        assert_eq!(played.lock().unwrap()[0], [0x10, 0x20]);
        assert_eq!(played.lock().unwrap().len(), 480);
        // The driver clears the status byte alone.
        hda.write(sd, 0x04 << 24, 0xFF00_0000);
        assert_eq!(hda.read(0x24), 0);
        assert_ne!(hda.read(sd) & SD_RUN, 0);
    }
}
