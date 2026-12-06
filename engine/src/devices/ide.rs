//! The PIIX3 IDE controller in legacy mode: two channels (0x1F0 with IRQ 14, 0x170 with
//! IRQ 15), each with a master and a slave drive. Hard disks speak ATA; CD/DVD drives speak
//! ATAPI, SCSI commands sent in 12-byte packets.
//!
//! Data moves by PIO through the data port, one sector (ATA) or one chunk (ATAPI) at a
//! time, with an interrupt when each is ready; or by bus master DMA (BAR 4 of the PCI
//! function): the guest lists its buffers in a table, and the whole request is copied at
//! once, which systems use whenever they can.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::bus::Device;
use crate::devices::Interrupts;
use crate::devices::pci::{Bar, Function, PciDevice};
use crate::memory::Dma;
use crate::storage::Backend;

use super::ata::{self, Drive, MAX_MULTIPLE, Reply, SECTOR};
pub use super::ata::Media;

pub const PRIMARY: (u16, u16, u8) = (0x1F0, 0x3F6, 14);
pub const SECONDARY: (u16, u16, u8) = (0x170, 0x376, 15);

// Status register.
const BUSY: u8 = 0x80;
const READY: u8 = 0x40;
const SEEK_DONE: u8 = 0x10;
const DATA_REQUEST: u8 = 0x08;
const ERROR: u8 = 0x01;
// Error register.
const ABORTED: u8 = 0x04;
// Device control register.
const INTERRUPTS_OFF: u8 = 0x02;
const SOFT_RESET: u8 = 0x04;
// Device register.
const LBA_MODE: u8 = 0x40;

/// What the data port is doing.
enum Transfer {
    None,
    /// Sectors to read after the buffer empties.
    Read {
        lba: u64,
        remaining: u64,
        block: u64,
    },
    /// Sectors being written: the buffer fills, then goes to `lba`.
    Write {
        lba: u64,
        remaining: u64,
        block: u64,
    },
    /// The 12 bytes of an ATAPI packet coming in.
    Packet,
    /// Sectors to move by DMA once the bus master starts.
    Dma { write: bool, lba: u64, count: u64 },
    /// ATAPI data to move by DMA once the bus master starts.
    DmaIn { data: Vec<u8> },
    /// ATAPI data going out: what is left to send, the CD blocks not read yet, and the
    /// chunk size the host allows.
    AtapiIn {
        data: Vec<u8>,
        lba: u64,
        blocks: u64,
        limit: usize,
    },
}

pub struct Channel {
    drives: [Option<Drive>; 2],
    selected: usize,
    /// Task file: the current value and the previous one (48-bit commands use both).
    features: u8,
    count: [u8; 2],
    lba_low: [u8; 2],
    lba_mid: [u8; 2],
    lba_high: [u8; 2],
    device: u8,
    control: u8,
    status: u8,
    error: u8,
    buffer: Vec<u8>,
    position: usize,
    transfer: Transfer,
    irq: u8,
    interrupts: Option<Interrupts>,
    dma: Option<Dma>,
    bus_master: BusMaster,
    /// The ATAPI packet asked for DMA.
    atapi_dma: bool,
}

/// One channel's bus master registers: command (bit 0 start, bit 3 to memory), status
/// (bit 0 active, 1 error, 2 interrupt, 5-6 drives can DMA) and the buffer table's address.
#[derive(Default)]
struct BusMaster {
    command: u8,
    status: u8,
    table: u32,
}

const BM_START: u8 = 0x01;
const BM_ACTIVE: u8 = 0x01;
const BM_ERROR: u8 = 0x02;
const BM_INTERRUPT: u8 = 0x04;

impl Channel {
    fn new(irq: u8, interrupts: Option<Interrupts>) -> Self {
        Self {
            drives: [None, None],
            selected: 0,
            features: 0,
            count: [0; 2],
            lba_low: [0; 2],
            lba_mid: [0; 2],
            lba_high: [0; 2],
            device: 0xA0,
            control: 0,
            status: 0,
            error: 0,
            buffer: Vec::new(),
            position: 0,
            transfer: Transfer::None,
            irq,
            interrupts,
            dma: None,
            bus_master: BusMaster {
                status: 0x60,
                ..BusMaster::default()
            },
            atapi_dma: false,
        }
    }

    /// Copies `data` into the guest buffers the bus master's table lists.
    fn scatter(&self, data: &[u8]) -> bool {
        let Some(dma) = &self.dma else { return false };
        let mut done = 0;
        let mut entry = u64::from(self.bus_master.table);
        while done < data.len() {
            let (Some(address), Some(size)) = (dma.read_u32(entry), dma.read_u32(entry + 4)) else {
                return false;
            };
            let length = match size & 0xFFFF {
                0 => 0x1_0000,
                length => length as usize,
            }
            .min(data.len() - done);
            if !dma.write(u64::from(address & !1), &data[done..done + length]) {
                return false;
            }
            done += length;
            if size & 0x8000_0000 != 0 {
                break;
            }
            entry += 8;
        }
        true
    }

    /// Collects `length` bytes from the guest buffers the table lists.
    fn gather(&self, length: usize) -> Option<Vec<u8>> {
        let dma = self.dma.as_ref()?;
        let mut data = vec![0u8; length];
        let mut done = 0;
        let mut entry = u64::from(self.bus_master.table);
        while done < length {
            let (address, size) = (dma.read_u32(entry)?, dma.read_u32(entry + 4)?);
            let part = match size & 0xFFFF {
                0 => 0x1_0000,
                part => part as usize,
            }
            .min(length - done);
            if !dma.read(u64::from(address & !1), &mut data[done..done + part]) {
                return None;
            }
            done += part;
            if size & 0x8000_0000 != 0 {
                break;
            }
            entry += 8;
        }
        (done == length).then_some(data)
    }

    /// Runs the waiting DMA transfer if the bus master is started.
    fn try_dma(&mut self) {
        if self.bus_master.command & BM_START == 0 {
            return;
        }
        let succeeded = match std::mem::replace(&mut self.transfer, Transfer::None) {
            Transfer::Dma { write, lba, count } => {
                let bytes = count as usize * SECTOR;
                let offset = lba * SECTOR as u64;
                if write {
                    match self.gather(bytes) {
                        Some(data) => self.drive().is_some_and(|drive| match &mut drive.media {
                            Media::Disk(disk) => disk.write_at(offset, &data).is_ok(),
                            Media::Cdrom(_) => false,
                        }),
                        None => false,
                    }
                } else {
                    let mut data = vec![0u8; bytes];
                    let read = self.drive().is_some_and(|drive| match &mut drive.media {
                        Media::Disk(disk) => disk.read_at(offset, &mut data).is_ok(),
                        Media::Cdrom(_) => false,
                    });
                    read && self.scatter(&data)
                }
            }
            Transfer::DmaIn { data } => self.scatter(&data),
            other => {
                // Nothing for DMA yet: the drive starts it when its command comes.
                self.transfer = other;
                return;
            }
        };
        self.bus_master.status &= !BM_ACTIVE;
        self.bus_master.status |= BM_INTERRUPT;
        let atapi = self.drives[self.selected].as_ref().is_some_and(Drive::atapi);
        if !succeeded {
            self.bus_master.status |= BM_ERROR;
            return self.abort();
        }
        if atapi {
            self.atapi_dma = false;
            self.atapi_done();
        } else {
            self.done();
        }
    }

    fn bus_master_read(&self, register: u64) -> u8 {
        match register {
            0 => self.bus_master.command,
            2 => self.bus_master.status,
            4..=7 => (self.bus_master.table >> (8 * (register - 4))) as u8,
            _ => 0,
        }
    }

    fn bus_master_write(&mut self, register: u64, value: u8) {
        match register {
            0 => {
                let starting = value & BM_START != 0 && self.bus_master.command & BM_START == 0;
                self.bus_master.command = value & 0x09;
                if starting {
                    self.bus_master.status |= BM_ACTIVE;
                    self.try_dma();
                } else if value & BM_START == 0 {
                    self.bus_master.status &= !BM_ACTIVE;
                }
            }
            2 => {
                let cleared = value & (BM_ERROR | BM_INTERRUPT);
                self.bus_master.status = (self.bus_master.status & !cleared & !0x60) | (value & 0x60);
            }
            4..=7 => {
                let shift = 8 * (register - 4);
                let table = self.bus_master.table & !(0xFF << shift) | u32::from(value) << shift;
                self.bus_master.table = table & !3;
            }
            _ => {}
        }
    }

    fn drive(&mut self) -> Option<&mut Drive> {
        self.drives[self.selected].as_mut()
    }

    fn interrupt(&self) {
        if self.control & INTERRUPTS_OFF == 0
            && let Some(interrupts) = &self.interrupts
        {
            interrupts.raise(self.irq);
        }
    }

    /// The signature a drive leaves in the task file after a reset: how drivers tell ATA
    /// disks from ATAPI drives.
    fn signature(&mut self) {
        let atapi = self.drives[self.selected]
            .as_ref()
            .is_some_and(Drive::atapi);
        self.count[0] = 1;
        self.lba_low[0] = 1;
        (self.lba_mid[0], self.lba_high[0]) = if atapi { (0x14, 0xEB) } else { (0, 0) };
        self.device &= 0xF0;
        self.error = 1; // Diagnostics passed.
        self.status = match &self.drives[self.selected] {
            Some(drive) if drive.atapi() => 0,
            Some(_) => READY | SEEK_DONE,
            None => 0,
        };
        self.transfer = Transfer::None;
        self.buffer.clear();
    }

    fn reset(&mut self) {
        self.selected = 0;
        self.signature();
    }

    fn set_register(register: &mut [u8; 2], value: u8) {
        register[1] = register[0];
        register[0] = value;
    }

    fn lba28(&self) -> u64 {
        if self.device & LBA_MODE == 0 {
            // Cylinder, head, sector with the geometry IDENTIFY reports.
            let cylinder = u64::from(self.lba_mid[0]) | u64::from(self.lba_high[0]) << 8;
            let head = u64::from(self.device & 0x0F);
            let sector = u64::from(self.lba_low[0]).max(1);
            return (cylinder * 16 + head) * 63 + sector - 1;
        }
        u64::from(self.device & 0x0F) << 24
            | u64::from(self.lba_high[0]) << 16
            | u64::from(self.lba_mid[0]) << 8
            | u64::from(self.lba_low[0])
    }

    fn lba48(&self) -> u64 {
        u64::from(self.lba_high[1]) << 40
            | u64::from(self.lba_mid[1]) << 32
            | u64::from(self.lba_low[1]) << 24
            | u64::from(self.lba_high[0]) << 16
            | u64::from(self.lba_mid[0]) << 8
            | u64::from(self.lba_low[0])
    }

    fn count28(&self) -> u64 {
        if self.count[0] == 0 {
            256
        } else {
            u64::from(self.count[0])
        }
    }

    fn count48(&self) -> u64 {
        let count = u64::from(self.count[1]) << 8 | u64::from(self.count[0]);
        if count == 0 { 65536 } else { count }
    }

    fn abort(&mut self) {
        self.status = READY | SEEK_DONE | ERROR;
        self.error = ABORTED;
        self.transfer = Transfer::None;
        self.interrupt();
    }

    fn done(&mut self) {
        self.status = READY | SEEK_DONE;
        self.error = 0;
        self.transfer = Transfer::None;
        self.interrupt();
    }

    /// Data for the guest to read, then `next` once it has.
    fn send(&mut self, data: Vec<u8>, next: Transfer) {
        self.buffer = data;
        self.position = 0;
        self.transfer = next;
        self.status = READY | SEEK_DONE | DATA_REQUEST;
        self.interrupt();
    }

    fn command(&mut self, command: u8) {
        let Some(drive) = self.drives[self.selected].as_ref() else {
            return;
        };
        let atapi = drive.atapi();
        match command {
            // IDENTIFY on an ATAPI drive fails with its signature: "I am ATAPI".
            0xEC if atapi => {
                self.signature();
                self.abort();
            }
            0xEC => {
                let data = ata::identify_bytes(&ata::identify_disk(drive));
                self.send(data, Transfer::None);
            }
            0xA1 if atapi => {
                let data = ata::identify_bytes(&ata::identify_cdrom());
                self.send(data, Transfer::None);
            }
            0xA0 if atapi => {
                self.atapi_dma = self.features & 0x01 != 0;
                if self.atapi_dma && self.dma.is_none() {
                    return self.abort();
                }
                self.buffer = vec![0; 12];
                self.position = 0;
                self.transfer = Transfer::Packet;
                self.count[0] = 0x01; // Command/data: a command is expected.
                self.status = READY | DATA_REQUEST;
            }
            0x08 if atapi => {
                // DEVICE RESET.
                self.signature();
            }
            0x90 => {
                // EXECUTE DEVICE DIAGNOSTIC.
                self.signature();
                self.interrupt();
            }
            // SET FEATURES (transfer mode): OVMF skips a drive that refuses it.
            0xEF if atapi => self.done(),
            _ if atapi => self.abort(),
            0xC8 | 0xC9 | 0x25 | 0xCA | 0xCB | 0x35 if self.dma.is_some() => {
                let extended = matches!(command, 0x25 | 0x35);
                let (lba, count) = if extended {
                    (self.lba48(), self.count48())
                } else {
                    (self.lba28(), self.count28())
                };
                if lba + count > drive.sectors() {
                    return self.abort();
                }
                let write = matches!(command, 0xCA | 0xCB | 0x35);
                self.transfer = Transfer::Dma { write, lba, count };
                self.status = READY | SEEK_DONE | DATA_REQUEST;
                self.try_dma();
            }
            0x20 | 0x21 | 0x24 | 0xC4 | 0x29 => {
                let extended = matches!(command, 0x24 | 0x29);
                let (lba, count) = if extended {
                    (self.lba48(), self.count48())
                } else {
                    (self.lba28(), self.count28())
                };
                let multiple = matches!(command, 0xC4 | 0x29);
                let block = if multiple {
                    u64::from(drive.multiple.max(1))
                } else {
                    1
                };
                self.read_sectors(lba, count, block);
            }
            0x30 | 0x31 | 0x34 | 0xC5 | 0x39 => {
                let extended = matches!(command, 0x34 | 0x39);
                let (lba, count) = if extended {
                    (self.lba48(), self.count48())
                } else {
                    (self.lba28(), self.count28())
                };
                let multiple = matches!(command, 0xC5 | 0x39);
                let block = if multiple {
                    u64::from(drive.multiple.max(1))
                } else {
                    1
                };
                if lba + count > drive.sectors() {
                    return self.abort();
                }
                let first = block.min(count);
                self.buffer = vec![0; first as usize * SECTOR];
                self.position = 0;
                self.transfer = Transfer::Write {
                    lba,
                    remaining: count,
                    block,
                };
                // The first block is asked for without an interrupt.
                self.status = READY | SEEK_DONE | DATA_REQUEST;
            }
            0xC6 => {
                // SET MULTIPLE MODE.
                let count = self.count[0];
                match self.drive() {
                    Some(drive) if count <= MAX_MULTIPLE && count.is_power_of_two() => {
                        drive.multiple = count;
                        self.done();
                    }
                    _ => self.abort(),
                }
            }
            0x40..=0x42 => {
                // READ VERIFY: nothing to check on an image.
                self.done();
            }
            0xE7 | 0xEA => {
                let flushed = self.drive().is_some_and(|drive| match &mut drive.media {
                    Media::Disk(disk) => disk.flush().is_ok(),
                    Media::Cdrom(_) => true,
                });
                if flushed { self.done() } else { self.abort() }
            }
            // SET FEATURES, INITIALIZE DEVICE PARAMETERS, RECALIBRATE, power management.
            0xEF | 0x91 | 0x10..=0x1F | 0xE0..=0xE3 | 0xE6 => self.done(),
            0xE5 => {
                // CHECK POWER MODE: active.
                self.count[0] = 0xFF;
                self.done();
            }
            0xF8 => {
                // READ NATIVE MAX ADDRESS.
                let last = drive.sectors().saturating_sub(1).min(0x0FFF_FFFF);
                self.lba_low[0] = last as u8;
                self.lba_mid[0] = (last >> 8) as u8;
                self.lba_high[0] = (last >> 16) as u8;
                self.device = self.device & 0xF0 | (last >> 24) as u8 & 0x0F;
                self.done();
            }
            0x27 => {
                // READ NATIVE MAX ADDRESS EXT: TempleOS sizes 48-bit disks with it.
                let last = drive.sectors().saturating_sub(1);
                for (register, shift) in [(&mut self.lba_low, 0), (&mut self.lba_mid, 8), (&mut self.lba_high, 16)] {
                    *register = [(last >> shift) as u8, (last >> (shift + 24)) as u8];
                }
                self.done();
            }
            _ => self.abort(),
        }
    }

    fn read_sectors(&mut self, lba: u64, count: u64, block: u64) {
        let Some(drive) = self.drives[self.selected].as_mut() else {
            return;
        };
        if lba + count > drive.sectors() {
            return self.abort();
        }
        let now = block.min(count);
        let mut data = vec![0; now as usize * SECTOR];
        let read = match &mut drive.media {
            Media::Disk(disk) => disk.read_at(lba * SECTOR as u64, &mut data),
            Media::Cdrom(_) => return self.abort(),
        };
        if read.is_err() {
            return self.abort();
        }
        let rest = count - now;
        let next = if rest > 0 {
            Transfer::Read {
                lba: lba + now,
                remaining: rest,
                block,
            }
        } else {
            Transfer::None
        };
        self.send(data, next);
    }

    /// The buffer is fully read or written: what comes next.
    fn buffer_done(&mut self) {
        match std::mem::replace(&mut self.transfer, Transfer::None) {
            Transfer::None => self.status = READY | SEEK_DONE,
            // DMA does not use the data port: it stays waiting for the bus master.
            transfer @ (Transfer::Dma { .. } | Transfer::DmaIn { .. }) => self.transfer = transfer,
            Transfer::Read {
                lba,
                remaining,
                block,
            } => self.read_sectors(lba, remaining, block),
            Transfer::Write {
                lba,
                remaining,
                block,
            } => {
                let data = std::mem::take(&mut self.buffer);
                let written = self.drive().is_some_and(|drive| match &mut drive.media {
                    Media::Disk(disk) => disk.write_at(lba * SECTOR as u64, &data).is_ok(),
                    Media::Cdrom(_) => false,
                });
                if !written {
                    return self.abort();
                }
                let done = (data.len() / SECTOR) as u64;
                let rest = remaining - done;
                if rest == 0 {
                    return self.done();
                }
                self.buffer = vec![0; block.min(rest) as usize * SECTOR];
                self.position = 0;
                self.transfer = Transfer::Write {
                    lba: lba + done,
                    remaining: rest,
                    block,
                };
                self.status = READY | SEEK_DONE | DATA_REQUEST;
                self.interrupt();
            }
            Transfer::Packet => {
                let packet = std::mem::take(&mut self.buffer);
                self.packet(&packet);
            }
            Transfer::AtapiIn {
                data,
                lba,
                blocks,
                limit,
            } => self.atapi_send(data, lba, blocks, limit),
        }
    }

    fn data_read(&mut self, size: u8) -> u32 {
        if self.status & DATA_REQUEST == 0 {
            return u32::MAX;
        }
        let mut value = 0u32;
        for byte in 0..usize::from(size) {
            let data = self.buffer.get(self.position).copied().unwrap_or(0);
            value |= u32::from(data) << (8 * byte);
            self.position += 1;
        }
        if self.position >= self.buffer.len() {
            self.buffer_done();
        }
        value
    }

    fn data_write(&mut self, size: u8, value: u32) {
        if self.status & DATA_REQUEST == 0 {
            return;
        }
        for byte in 0..usize::from(size) {
            if let Some(slot) = self.buffer.get_mut(self.position) {
                *slot = (value >> (8 * byte)) as u8;
            }
            self.position += 1;
        }
        if self.position >= self.buffer.len() {
            self.buffer_done();
        }
    }

    // --- ATAPI ---

    fn byte_limit(&self) -> usize {
        let limit = usize::from(self.lba_mid[0]) | usize::from(self.lba_high[0]) << 8;
        // 0 and 0xFFFF both mean "as much as fits"; chunks stay even.
        if limit == 0 || limit == 0xFFFF {
            0xFFFE
        } else {
            limit & !1
        }
    }

    /// The next chunk of an ATAPI data-in command, or its completion.
    fn atapi_send(&mut self, mut data: Vec<u8>, mut lba: u64, mut blocks: u64, limit: usize) {
        if self.atapi_dma {
            // All of it at once, when the bus master runs.
            if blocks > 0 {
                let Some(Ok(more)) = self.drive().map(|drive| drive.read_cd(lba, blocks)) else {
                    self.atapi_dma = false;
                    return self.check_condition(0x03, 0x11, 0x00);
                };
                data.extend(more);
            }
            if data.is_empty() {
                self.atapi_dma = false;
                return self.atapi_done();
            }
            self.count[0] = 0x02;
            self.transfer = Transfer::DmaIn { data };
            self.status = READY | SEEK_DONE | DATA_REQUEST;
            return self.try_dma();
        }
        // Top up with CD blocks while the chunk is not full.
        while data.len() < limit && blocks > 0 {
            let take = blocks.min(32);
            let Some(Ok(more)) = self.drive().map(|drive| drive.read_cd(lba, take)) else {
                return self.check_condition(0x03, 0x11, 0x00); // Medium error: unrecovered read.
            };
            data.extend(more);
            lba += take;
            blocks -= take;
        }
        if data.is_empty() {
            return self.atapi_done();
        }
        let size = data.len().min(limit);
        let rest = data.split_off(size);
        self.lba_mid[0] = size as u8;
        self.lba_high[0] = (size >> 8) as u8;
        self.count[0] = 0x02; // Data going to the host.
        let next = if rest.is_empty() && blocks == 0 {
            Transfer::AtapiIn {
                data: Vec::new(),
                lba,
                blocks: 0,
                limit,
            }
        } else {
            Transfer::AtapiIn {
                data: rest,
                lba,
                blocks,
                limit,
            }
        };
        self.send(data, next);
    }

    fn atapi_done(&mut self) {
        if let Some(drive) = self.drive() {
            drive.sense = (0, 0, 0);
        }
        self.count[0] = 0x03; // Command complete, status phase.
        self.done();
    }

    fn check_condition(&mut self, key: u8, code: u8, qualifier: u8) {
        if let Some(drive) = self.drive() {
            drive.sense = (key, code, qualifier);
        }
        self.count[0] = 0x03;
        self.status = READY | SEEK_DONE | ERROR;
        self.error = key << 4;
        self.transfer = Transfer::None;
        self.interrupt();
    }

    fn packet(&mut self, packet: &[u8]) {
        let Some(drive) = self.drives[self.selected].as_ref() else {
            return;
        };
        let Ok(packet) = <&[u8; 12]>::try_from(packet) else {
            return self.check_condition(0x05, 0x20, 0x00);
        };
        let limit = self.byte_limit();
        match ata::packet(drive, packet) {
            Reply::Done => self.atapi_done(),
            Reply::Data(data) => self.atapi_send(data, 0, 0, limit),
            Reply::Read { lba, blocks } => self.atapi_send(Vec::new(), lba, blocks, limit),
            Reply::Fail(key, code, qualifier) => self.check_condition(key, code, qualifier),
        }
    }
}

/// Both channels. Port offsets: 0-7 the task file, the control port separate.
pub struct Ide {
    channels: [Channel; 2],
}

impl Ide {
    pub fn new(interrupts: Option<Interrupts>) -> Self {
        Self {
            channels: [
                Channel::new(PRIMARY.2, interrupts.clone()),
                Channel::new(SECONDARY.2, interrupts),
            ],
        }
    }

    /// Lets the drives move data by bus master DMA.
    pub fn with_dma(mut self, dma: Dma) -> Self {
        for channel in &mut self.channels {
            channel.dma = Some(dma.clone());
        }
        self
    }

    /// The controller as PCI function 01.1, its bus master registers in BAR 4.
    pub fn function(ide: Arc<Mutex<Ide>>) -> Function {
        let bar = Bar {
            size: 16,
            io: true,
            prefetchable: false,
            backing: None,
        };
        Function::piix3_ide().with_bar(4, bar).with_device(BusMasterRegisters(ide))
    }

    /// Puts `media` on `channel` (0 primary, 1 secondary) as `unit` (0 master, 1 slave).
    pub fn attach(&mut self, channel: usize, unit: usize, media: Media) {
        let target = &mut self.channels[channel];
        target.drives[unit] = Some(Drive::new(media));
        target.reset();
    }

    /// Puts a disc in (or takes it out of) the CD/DVD drive at `channel`, `unit`. The guest
    /// learns it from the next command, as with a real tray: "medium may have changed".
    pub fn change_disc(&mut self, channel: usize, unit: usize, disc: Option<Box<dyn Backend>>) -> bool {
        self.channels[channel].drives[unit]
            .as_mut()
            .is_some_and(|drive| drive.change_disc(disc))
    }

    fn channel(&mut self, port: u16) -> Option<(&mut Channel, Option<u16>)> {
        let (index, base, control) = match port {
            0x1F0..=0x1F7 => (0, PRIMARY.0, None),
            0x3F6 => (0, PRIMARY.0, Some(0)),
            0x170..=0x177 => (1, SECONDARY.0, None),
            0x376 => (1, SECONDARY.0, Some(0)),
            _ => return None,
        };
        let register = if control.is_some() {
            None
        } else {
            Some(port - base)
        };
        Some((&mut self.channels[index], register))
    }
}

impl Device for Ide {
    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        let Some((channel, register)) = self.channel(port) else {
            return u32::MAX;
        };
        // No drive at all on the channel: every register reads 0, as on QEMU. A floating
        // 0xFF looks busy, which OVMF waits out for 35 seconds per drive.
        if channel.drives.iter().all(Option::is_none) {
            return 0;
        }
        let selected_absent = channel.drives[channel.selected].is_none();
        let hob = channel.control & 0x80 != 0;
        let pick = |register: &[u8; 2]| u32::from(register[usize::from(hob)]);
        match register {
            None | Some(7) if selected_absent => 0,
            // Alternate status: the status without acknowledging anything.
            None => u32::from(channel.status),
            Some(0) => channel.data_read(size),
            Some(1) => u32::from(channel.error),
            Some(2) => pick(&channel.count),
            Some(3) => pick(&channel.lba_low),
            Some(4) => pick(&channel.lba_mid),
            Some(5) => pick(&channel.lba_high),
            Some(6) => u32::from(channel.device),
            Some(7) => u32::from(channel.status),
            _ => u32::MAX,
        }
    }

    fn io_write(&mut self, port: u16, size: u8, value: u32) {
        let Some((channel, register)) = self.channel(port) else {
            return;
        };
        let byte = value as u8;
        match register {
            None => {
                let resetting = byte & SOFT_RESET != 0;
                if channel.control & SOFT_RESET != 0 && !resetting {
                    // Reset released: both drives come back with their signatures.
                    channel.reset();
                } else if resetting {
                    channel.status = BUSY;
                }
                channel.control = byte;
            }
            Some(0) => channel.data_write(size, value),
            Some(1) => channel.features = byte,
            Some(2) => Channel::set_register(&mut channel.count, byte),
            Some(3) => Channel::set_register(&mut channel.lba_low, byte),
            Some(4) => Channel::set_register(&mut channel.lba_mid, byte),
            Some(5) => Channel::set_register(&mut channel.lba_high, byte),
            Some(6) => {
                channel.device = byte | 0xA0;
                channel.selected = usize::from(byte & 0x10 != 0);
            }
            Some(7) => channel.command(byte),
            _ => {}
        }
    }
}

/// The bus master registers behind the IDE function's BAR 4: 8 bytes per channel.
struct BusMasterRegisters(Arc<Mutex<Ide>>);

impl BusMasterRegisters {
    fn lock(&self) -> MutexGuard<'_, Ide> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

impl PciDevice for BusMasterRegisters {
    fn bar_read(&mut self, _: usize, offset: u64, data: &mut [u8]) {
        let ide = self.lock();
        for (index, byte) in data.iter_mut().enumerate() {
            let at = offset + index as u64;
            *byte = ide.channels[((at >> 3) & 1) as usize].bus_master_read(at & 7);
        }
    }

    fn bar_write(&mut self, _: usize, offset: u64, data: &[u8]) {
        let mut ide = self.lock();
        for (index, byte) in data.iter().enumerate() {
            let at = offset + index as u64;
            ide.channels[((at >> 3) & 1) as usize].bus_master_write(at & 7, *byte);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::ata::CD_BLOCK;
    use crate::storage::MemoryImage;

    fn disk(sectors: usize) -> Media {
        let data = (0..sectors * SECTOR)
            .map(|index| (index / SECTOR) as u8)
            .collect();
        Media::Disk(Box::new(MemoryImage {
            data,
            read_only: false,
        }))
    }

    fn cdrom(blocks: usize) -> Media {
        let data = (0..blocks * CD_BLOCK)
            .map(|index| (index / CD_BLOCK) as u8)
            .collect();
        Media::Cdrom(Some(Box::new(MemoryImage {
            data,
            read_only: true,
        })))
    }

    fn read_words(ide: &mut Ide, base: u16, count: usize) -> Vec<u8> {
        (0..count)
            .flat_map(|_| (ide.io_read(base, 2) as u16).to_le_bytes())
            .collect()
    }

    #[test]
    fn identify_disk_and_signatures() {
        let mut ide = Ide::new(None);
        ide.attach(0, 0, disk(2048));
        ide.attach(1, 0, cdrom(4));
        assert_eq!(ide.io_read(0x1F7, 1) as u8, READY | SEEK_DONE);
        assert_eq!((ide.io_read(0x174, 1), ide.io_read(0x175, 1)), (0x14, 0xEB));
        ide.io_write(0x1F7, 1, 0xEC);
        let data = read_words(&mut ide, 0x1F0, 256);
        assert_eq!(&data[54..62], b"IVTRAU L"); // "VIRTUAL ", byte-swapped.
        assert_eq!(u32::from_le_bytes(data[120..124].try_into().unwrap()), 2048);
        assert_eq!(ide.io_read(0x1F7, 1) as u8 & DATA_REQUEST, 0);
    }

    #[test]
    fn missing_drives_read_zero() {
        let mut ide = Ide::new(None);
        assert_eq!(ide.io_read(0x1F7, 1), 0);
        ide.attach(0, 0, disk(16));
        ide.io_write(0x1F6, 1, 0xB0); // Slave: absent.
        assert_eq!(ide.io_read(0x1F7, 1), 0);
    }

    #[test]
    fn reads_and_writes_sectors_in_lba28() {
        let mut ide = Ide::new(None);
        ide.attach(0, 0, disk(64));
        for (port, value) in [
            (0x1F2, 2),
            (0x1F3, 5),
            (0x1F4, 0),
            (0x1F5, 0),
            (0x1F6, 0xE0),
            (0x1F7, 0x20),
        ] {
            ide.io_write(port, 1, value);
        }
        let data = read_words(&mut ide, 0x1F0, 512);
        assert!(data[..512].iter().all(|&byte| byte == 5));
        assert!(data[512..].iter().all(|&byte| byte == 6));
        assert_eq!(ide.io_read(0x1F7, 1) as u8, READY | SEEK_DONE);
        // Write sector 9 with 0xAB, then read it back.
        for (port, value) in [(0x1F2, 1), (0x1F3, 9), (0x1F7, 0x30)] {
            ide.io_write(port, 1, value);
        }
        for _ in 0..256 {
            ide.io_write(0x1F0, 2, 0xABAB);
        }
        for (port, value) in [(0x1F2, 1), (0x1F3, 9), (0x1F7, 0x20)] {
            ide.io_write(port, 1, value);
        }
        assert!(
            read_words(&mut ide, 0x1F0, 256)
                .iter()
                .all(|&byte| byte == 0xAB)
        );
    }

    #[test]
    fn lba48_reads() {
        let mut ide = Ide::new(None);
        ide.attach(0, 0, disk(64));
        // Previous values first (high bytes), then current ones.
        for (port, value) in [
            (0x1F2, 0),
            (0x1F3, 0),
            (0x1F4, 0),
            (0x1F5, 0),
            (0x1F2, 1),
            (0x1F3, 40),
            (0x1F4, 0),
            (0x1F5, 0),
        ] {
            ide.io_write(port, 1, value);
        }
        ide.io_write(0x1F6, 1, 0x40);
        ide.io_write(0x1F7, 1, 0x24);
        assert!(
            read_words(&mut ide, 0x1F0, 256)
                .iter()
                .all(|&byte| byte == 40)
        );
    }

    fn packet(ide: &mut Ide, bytes: [u8; 12], limit: u16) {
        ide.io_write(0x174, 1, u32::from(limit as u8));
        ide.io_write(0x175, 1, u32::from(limit >> 8));
        ide.io_write(0x177, 1, 0xA0);
        assert_eq!(ide.io_read(0x172, 1), 0x01);
        for pair in bytes.chunks(2) {
            ide.io_write(0x170, 2, u32::from(u16::from_le_bytes([pair[0], pair[1]])));
        }
    }

    #[test]
    fn atapi_reads_in_chunks() {
        let mut ide = Ide::new(None);
        ide.attach(1, 0, cdrom(8));
        // READ(10) of blocks 2 and 3, at most 2048 bytes a chunk.
        packet(&mut ide, [0x28, 0, 0, 0, 0, 2, 0, 0, 2, 0, 0, 0], 2048);
        for block in [2u8, 3] {
            assert_eq!(ide.io_read(0x172, 1), 0x02);
            assert_eq!(ide.io_read(0x174, 1) | ide.io_read(0x175, 1) << 8, 2048);
            assert!(
                read_words(&mut ide, 0x170, 1024)
                    .iter()
                    .all(|&byte| byte == block)
            );
        }
        assert_eq!(ide.io_read(0x172, 1), 0x03);
        assert_eq!(ide.io_read(0x177, 1) as u8, READY | SEEK_DONE);
    }

    #[test]
    fn atapi_capacity_and_missing_disc() {
        let mut ide = Ide::new(None);
        ide.attach(1, 0, cdrom(8));
        packet(&mut ide, [0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0xFFFF);
        let data = read_words(&mut ide, 0x170, 4);
        assert_eq!(data, [0, 0, 0, 7, 0, 0, 8, 0]);
        ide.attach(1, 1, Media::Cdrom(None));
        ide.io_write(0x176, 1, 0xB0);
        packet(&mut ide, [0x00; 12], 0);
        assert_eq!(ide.io_read(0x177, 1) as u8 & ERROR, ERROR);
        assert_eq!(ide.io_read(0x171, 1), 0x20); // Not ready.
    }
}
