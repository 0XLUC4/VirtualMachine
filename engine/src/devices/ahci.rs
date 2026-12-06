//! An Intel ICH9 AHCI SATA controller (8086:2922): six ports, each with a SATA disk or an
//! ATAPI DVD drive. Registers live in ABAR (BAR 5, memory); commands, their FISes and
//! scatter/gather tables in guest RAM. A command runs whole when the guest sets its bit in
//! PxCI, so a request costs a couple of exits instead of IDE's register dance.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::devices::Interrupts;
use crate::devices::ata::{self, Drive, Media, Reply, SECTOR};
use crate::devices::pci::{Bar, Function, PciDevice};
use crate::memory::Dma;
use crate::storage::Backend;

/// The PCI slot VirtualMachine gives the controller.
pub const SLOT: u8 = 4;
pub const PORTS: usize = 6;
const ABAR_SIZE: u64 = 0x1000;

/// The port of the drive IDE would call (`channel`, `unit`), so both controllers take the
/// same drive list: the primary master on port 0, the secondary master on port 2.
pub fn port(channel: usize, unit: usize) -> usize {
    channel * 2 + unit
}
const ABAR: usize = 5;

// Generic host control.
const CAP: u64 = 0x00;
const GHC: u64 = 0x04;
const IS: u64 = 0x08;
const PI: u64 = 0x0C;
const VS: u64 = 0x10;
const PORT_BASE: u64 = 0x100;
const PORT_SIZE: u64 = 0x80;
/// 64-bit addressing, AHCI only (no legacy IDE mode), Gen 1 speed, 32 command slots.
const CAPABILITIES: u32 = 1 << 31 | 1 << 20 | 1 << 18 | 31 << 8 | (PORTS as u32 - 1);
const GHC_RESET: u32 = 1 << 0;
const GHC_INTERRUPTS: u32 = 1 << 1;
const GHC_AHCI: u32 = 1 << 31;

// Port registers.
const PX_CLB: u64 = 0x00;
const PX_CLBU: u64 = 0x04;
const PX_FB: u64 = 0x08;
const PX_FBU: u64 = 0x0C;
const PX_IS: u64 = 0x10;
const PX_IE: u64 = 0x14;
const PX_CMD: u64 = 0x18;
const PX_TFD: u64 = 0x20;
const PX_SIG: u64 = 0x24;
const PX_SSTS: u64 = 0x28;
const PX_SCTL: u64 = 0x2C;
const PX_SERR: u64 = 0x30;
const PX_SACT: u64 = 0x34;
const PX_CI: u64 = 0x38;

const CMD_START: u32 = 1 << 0;
const CMD_SPIN_UP: u32 = 1 << 1;
const CMD_POWER_ON: u32 = 1 << 2;
const CMD_CLO: u32 = 1 << 3;
const CMD_FIS_RX: u32 = 1 << 4;
const CMD_FIS_RUNNING: u32 = 1 << 14;
const CMD_LIST_RUNNING: u32 = 1 << 15;
/// What software sets in PxCMD: ST, FRE, the ATAPI and power bits; the rest is status.
const CMD_WRITABLE: u32 = CMD_START | CMD_FIS_RX | 0x0F00_0000;

// Port interrupt causes.
const IS_D2H: u32 = 1 << 0;
const IS_PIO_SETUP: u32 = 1 << 1;
const IS_TASK_FILE_ERROR: u32 = 1 << 30;

// FIS types and where the received ones go.
const FIS_H2D: u8 = 0x27;
const FIS_D2H: u8 = 0x34;
const FIS_PIO_SETUP: u8 = 0x5F;
const RX_PIO_SETUP: u64 = 0x20;
const RX_D2H: u64 = 0x40;

// Task file.
const READY: u8 = 0x40;
const SEEK_DONE: u8 = 0x10;
const DATA_REQUEST: u8 = 0x08;
const ERROR: u8 = 0x01;
const ABORTED: u8 = 0x04;

const DISK_SIGNATURE: u32 = 0x0000_0101;
const ATAPI_SIGNATURE: u32 = 0xEB14_0101;
/// Link up at Gen 1 speed, interface active.
const LINK_UP: u32 = 0x113;

#[derive(Default)]
struct Port {
    drive: Option<Drive>,
    clb: u64,
    fb: u64,
    is: u32,
    ie: u32,
    cmd: u32,
    /// Status in the low byte, error in the next, as PxTFD shows them.
    tfd: u32,
    sig: u32,
    ssts: u32,
    sctl: u32,
    serr: u32,
    sact: u32,
    ci: u32,
    /// The D2H FIS with the signature went out since the last reset.
    signature_sent: bool,
}

/// What a finished command reports.
struct Completion {
    bytes: usize,
    /// PIO data-in: a PIO Setup FIS carries the ending status, as drivers expect.
    pio_in: bool,
    count: u16,
}

impl Completion {
    fn none() -> Self {
        Self { bytes: 0, pio_in: false, count: 0 }
    }
}

/// A failed command: the error register and, when the guest must learn the drive's kind
/// again, its signature.
struct Failure {
    error: u8,
    signature: bool,
}

const ABORT: Failure = Failure { error: ABORTED, signature: false };

/// The command being run: its slot's header and table.
struct Command {
    header: u64,
    table: u64,
    entries: u64,
    fis: [u8; 20],
}

impl Command {
    fn lba48(&self) -> u64 {
        let fis = &self.fis;
        u64::from_le_bytes([fis[4], fis[5], fis[6], fis[8], fis[9], fis[10], 0, 0])
    }

    fn lba28(&self) -> u64 {
        let fis = &self.fis;
        u64::from_le_bytes([fis[4], fis[5], fis[6], fis[7] & 0x0F, 0, 0, 0, 0])
    }

    fn count48(&self) -> u64 {
        match u16::from_le_bytes([self.fis[12], self.fis[13]]) {
            0 => 65536,
            count => u64::from(count),
        }
    }

    fn count28(&self) -> u64 {
        match self.fis[12] {
            0 => 256,
            count => u64::from(count),
        }
    }
}

pub struct Ahci {
    ports: [Port; PORTS],
    ghc: u32,
    dma: Dma,
    interrupts: Option<Interrupts>,
    /// The interrupt line firmware routed the INTA pin to.
    line: u8,
}

impl Ahci {
    pub fn new(dma: Dma, interrupts: Option<Interrupts>) -> Self {
        let mut ahci = Self {
            ports: Default::default(),
            ghc: GHC_AHCI,
            dma,
            interrupts,
            line: 0,
        };
        ahci.reset();
        ahci
    }

    /// The controller as PCI function `SLOT`.0, its registers in BAR 5.
    pub fn function(ahci: Arc<Mutex<Ahci>>) -> Function {
        let abar = Bar {
            size: ABAR_SIZE,
            io: false,
            prefetchable: false,
            backing: None,
        };
        Function::new(SLOT, 0, 0x8086, 0x2922, 0x01_06_01, false)
            .with_bar(ABAR, abar)
            .with_interrupt_pin(1)
            .with_device(Registers(ahci))
    }

    /// Plugs `media` into `port`.
    pub fn attach(&mut self, port: usize, media: Media) {
        self.ports[port].drive = Some(Drive::new(media));
        self.reset_port(port);
    }

    /// Puts a disc in (or takes it out of) the DVD drive on `port`. False when there is none.
    pub fn change_disc(&mut self, port: usize, disc: Option<Box<dyn Backend>>) -> bool {
        self.ports
            .get_mut(port)
            .and_then(|port| port.drive.as_mut())
            .is_some_and(|drive| drive.change_disc(disc))
    }

    /// HBA reset: every port back to its power-on state, interrupts off.
    fn reset(&mut self) {
        self.ghc = GHC_AHCI;
        for index in 0..PORTS {
            let port = &mut self.ports[index];
            (port.is, port.ie, port.sctl) = (0, 0, 0);
            port.cmd = CMD_SPIN_UP | CMD_POWER_ON;
            self.reset_port(index);
        }
    }

    /// COMRESET: the drive comes back with its signature.
    fn reset_port(&mut self, index: usize) {
        let port = &mut self.ports[index];
        (port.serr, port.sact, port.ci) = (0, 0, 0);
        port.signature_sent = false;
        match &port.drive {
            Some(drive) => {
                port.sig = if drive.atapi() { ATAPI_SIGNATURE } else { DISK_SIGNATURE };
                port.ssts = LINK_UP;
                port.tfd = 0x100 | u32::from(READY | SEEK_DONE);
            }
            None => {
                port.sig = u32::MAX;
                port.ssts = 0;
                port.tfd = 0x7F;
            }
        }
        self.send_signature(index);
    }

    /// The first D2H FIS after a reset, once the port receives FISes: it carries the
    /// signature, and some drivers wait for it.
    fn send_signature(&mut self, index: usize) {
        let port = &self.ports[index];
        if port.signature_sent || port.drive.is_none() || port.cmd & CMD_FIS_RX == 0 {
            return;
        }
        let status = port.tfd as u8;
        self.ports[index].signature_sent = true;
        self.d2h(index, status, 1, 0, true);
        self.signal(index, IS_D2H);
    }

    /// Sets port interrupt causes, and interrupts the guest when it listens for them.
    fn signal(&mut self, index: usize, causes: u32) {
        let port = &mut self.ports[index];
        port.is |= causes;
        if causes & port.ie != 0 {
            self.interrupt();
        }
    }

    fn interrupt(&self) {
        if self.ghc & GHC_INTERRUPTS != 0
            && (1..16).contains(&self.line)
            && let Some(interrupts) = &self.interrupts
        {
            interrupts.raise(self.line);
        }
    }

    /// Ports with an enabled cause pending, as the HBA's IS register shows them. Derived
    /// rather than stored, so a cause the guest has not cleared yet is never lost.
    fn pending(&self) -> u32 {
        (0..PORTS)
            .filter(|&index| self.ports[index].is & self.ports[index].ie != 0)
            .fold(0, |pending, index| pending | 1 << index)
    }

    fn read(&self, offset: u64) -> u32 {
        match offset {
            CAP => CAPABILITIES,
            GHC => self.ghc,
            IS => self.pending(),
            PI => (1 << PORTS) - 1,
            VS => 0x0001_0000,
            _ if (PORT_BASE..PORT_BASE + PORT_SIZE * PORTS as u64).contains(&offset) => {
                let port = &self.ports[((offset - PORT_BASE) / PORT_SIZE) as usize];
                match (offset - PORT_BASE) % PORT_SIZE {
                    PX_CLB => port.clb as u32,
                    PX_CLBU => (port.clb >> 32) as u32,
                    PX_FB => port.fb as u32,
                    PX_FBU => (port.fb >> 32) as u32,
                    PX_IS => port.is,
                    PX_IE => port.ie,
                    PX_CMD => port.cmd,
                    PX_TFD => port.tfd,
                    PX_SIG => port.sig,
                    PX_SSTS => port.ssts,
                    PX_SCTL => port.sctl,
                    PX_SERR => port.serr,
                    PX_SACT => port.sact,
                    PX_CI => port.ci,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    /// A write of `value` to the bytes `mask` selects. Write-one-to-clear and
    /// write-one-to-set registers only see the written bytes; others keep the rest.
    fn write(&mut self, offset: u64, value: u32, mask: u32) {
        let merged = self.read(offset) & !mask | value & mask;
        let value = value & mask;
        match offset {
            GHC => {
                if value & GHC_RESET != 0 {
                    return self.reset();
                }
                let was = self.ghc;
                self.ghc = merged & GHC_INTERRUPTS | GHC_AHCI;
                if was & GHC_INTERRUPTS == 0 && self.pending() != 0 {
                    self.interrupt();
                }
            }
            _ if (PORT_BASE..PORT_BASE + PORT_SIZE * PORTS as u64).contains(&offset) => {
                let index = ((offset - PORT_BASE) / PORT_SIZE) as usize;
                self.port_write(index, (offset - PORT_BASE) % PORT_SIZE, value, merged);
            }
            _ => {}
        }
    }

    fn port_write(&mut self, index: usize, register: u64, value: u32, merged: u32) {
        let port = &mut self.ports[index];
        match register {
            PX_CLB => port.clb = port.clb & !0xFFFF_FFFF | u64::from(merged & !0x3FF),
            PX_CLBU => port.clb = port.clb & 0xFFFF_FFFF | u64::from(merged) << 32,
            PX_FB => port.fb = port.fb & !0xFFFF_FFFF | u64::from(merged & !0xFF),
            PX_FBU => port.fb = port.fb & 0xFFFF_FFFF | u64::from(merged) << 32,
            PX_IS => port.is &= !value,
            PX_IE => {
                let enabled = merged & !port.ie;
                port.ie = merged;
                if port.is & enabled != 0 {
                    self.interrupt();
                }
            }
            PX_CMD => {
                let was = port.cmd;
                // CLO (clear the busy bits) takes effect at once and reads back as 0.
                if merged & CMD_CLO != 0 {
                    port.tfd &= !u32::from(0x80 | DATA_REQUEST);
                }
                port.cmd = was & !CMD_WRITABLE | merged & CMD_WRITABLE;
                port.cmd &= !(CMD_FIS_RUNNING | CMD_LIST_RUNNING);
                if port.cmd & CMD_FIS_RX != 0 {
                    port.cmd |= CMD_FIS_RUNNING;
                }
                if port.cmd & CMD_START != 0 {
                    port.cmd |= CMD_LIST_RUNNING;
                } else {
                    (port.ci, port.sact) = (0, 0);
                }
                if was & CMD_FIS_RX == 0 {
                    self.send_signature(index);
                }
                if was & CMD_START == 0 {
                    self.run_commands(index);
                }
            }
            PX_SCTL => {
                let resetting = port.sctl & 0xF == 1;
                port.sctl = merged;
                if resetting && merged & 0xF == 0 {
                    self.reset_port(index);
                }
            }
            PX_SERR => port.serr &= !value,
            PX_SACT if port.cmd & CMD_START != 0 => port.sact |= value,
            PX_CI if port.cmd & CMD_START != 0 => {
                port.ci |= value;
                self.run_commands(index);
            }
            _ => {}
        }
    }

    /// Runs every issued command, lowest slot first.
    fn run_commands(&mut self, index: usize) {
        while self.ports[index].cmd & CMD_START != 0 && self.ports[index].ci != 0 {
            let slot = self.ports[index].ci.trailing_zeros();
            self.run(index, slot);
            self.ports[index].ci &= !(1 << slot);
        }
    }

    fn run(&mut self, index: usize, slot: u32) {
        let header = self.ports[index].clb + u64::from(slot) * 32;
        let (Some(flags), Some(low), Some(high)) = (
            self.dma.read_u32(header),
            self.dma.read_u32(header + 8),
            self.dma.read_u32(header + 12),
        ) else {
            return;
        };
        let table = (u64::from(high) << 32 | u64::from(low)) & !0x7F;
        let mut fis = [0u8; 20];
        if !self.dma.read(table, &mut fis) || fis[0] != FIS_H2D {
            return;
        }
        let command = Command {
            header,
            table,
            entries: u64::from(flags >> 16),
            fis,
        };
        // A control FIS: software reset. Releasing SRST brings the signature back.
        if fis[1] & 0x80 == 0 {
            if fis[15] & 0x04 == 0 {
                self.d2h(index, READY | SEEK_DONE, 1, 0, true);
                self.signal(index, IS_D2H);
            }
            return;
        }
        let result = self.execute(index, &command);
        let bytes = result.as_ref().map_or(0, |done| done.bytes);
        self.dma.write_u32(command.header + 4, bytes as u32);
        match result {
            Ok(done) => {
                let status = READY | SEEK_DONE;
                let mut causes = IS_D2H;
                if done.pio_in {
                    self.pio_setup(index, status, done.bytes);
                    causes |= IS_PIO_SETUP;
                }
                self.d2h(index, status, 0, done.count, false);
                self.signal(index, causes);
            }
            Err(failure) => {
                self.d2h(index, READY | SEEK_DONE | ERROR, failure.error, 0, failure.signature);
                self.signal(index, IS_D2H | IS_TASK_FILE_ERROR);
            }
        }
    }

    fn execute(&mut self, index: usize, command: &Command) -> Result<Completion, Failure> {
        let Some(drive) = self.ports[index].drive.as_mut() else {
            return Err(ABORT);
        };
        let code = command.fis[2];
        if drive.atapi() {
            return match code {
                0xA0 => self.packet(index, command),
                0xA1 => {
                    let data = ata::identify_bytes(&sata(ata::identify_cdrom()));
                    self.data_in(command, &data, true)
                }
                // IDENTIFY on an ATAPI drive fails with its signature: "I am ATAPI".
                0xEC => Err(Failure { error: ABORTED, signature: true }),
                // DEVICE RESET, SET FEATURES, power management.
                0x08 | 0xEF | 0xE0..=0xE3 | 0xE6 => Ok(Completion::none()),
                _ => Err(ABORT),
            };
        }
        let sectors = drive.sectors();
        let range = |lba: u64, count: u64| -> Result<u64, Failure> {
            if lba + count > sectors { Err(ABORT) } else { Ok(lba * SECTOR as u64) }
        };
        match code {
            0xEC => {
                let data = ata::identify_bytes(&sata(ata::identify_disk(drive)));
                self.data_in(command, &data, true)
            }
            // READ DMA, READ SECTORS, READ MULTIPLE, and their 48-bit forms.
            0xC8 | 0x25 | 0x20 | 0x24 | 0xC4 | 0x29 => {
                let extended = matches!(code, 0x25 | 0x24 | 0x29);
                let (lba, count) = if extended {
                    (command.lba48(), command.count48())
                } else {
                    (command.lba28(), command.count28())
                };
                let offset = range(lba, count)?;
                let mut data = vec![0u8; count as usize * SECTOR];
                let Media::Disk(disk) = &mut drive.media else { return Err(ABORT) };
                disk.read_at(offset, &mut data).map_err(|_| ABORT)?;
                self.data_in(command, &data, !matches!(code, 0xC8 | 0x25))
            }
            // WRITE DMA, WRITE SECTORS, WRITE MULTIPLE, and their 48-bit forms.
            0xCA | 0x35 | 0x30 | 0x34 | 0xC5 | 0x39 => {
                let extended = matches!(code, 0x35 | 0x34 | 0x39);
                let (lba, count) = if extended {
                    (command.lba48(), command.count48())
                } else {
                    (command.lba28(), command.count28())
                };
                let offset = range(lba, count)?;
                let data = self.gather(command, count as usize * SECTOR).ok_or(ABORT)?;
                let Some(Drive { media: Media::Disk(disk), .. }) = self.ports[index].drive.as_mut() else {
                    return Err(ABORT);
                };
                disk.write_at(offset, &data).map_err(|_| ABORT)?;
                Ok(Completion { bytes: data.len(), pio_in: false, count: 0 })
            }
            0xE7 | 0xEA => match &mut drive.media {
                Media::Disk(disk) => disk.flush().map(|()| Completion::none()).map_err(|_| ABORT),
                Media::Cdrom(_) => Ok(Completion::none()),
            },
            0xC6 => {
                // SET MULTIPLE MODE.
                let count = command.fis[12];
                if count > ata::MAX_MULTIPLE || !count.is_power_of_two() {
                    return Err(ABORT);
                }
                drive.multiple = count;
                Ok(Completion::none())
            }
            0xE5 => Ok(Completion { count: 0xFF, ..Completion::none() }), // CHECK POWER MODE: active.
            // SET FEATURES, INITIALIZE DEVICE PARAMETERS, RECALIBRATE, READ VERIFY, power.
            0xEF | 0x91 | 0x10..=0x1F | 0x40..=0x42 | 0xE0..=0xE3 | 0xE6 | 0x90 => {
                Ok(Completion::none())
            }
            _ => Err(ABORT),
        }
    }

    /// An ATAPI packet: its SCSI command sits in the table's ACMD area.
    fn packet(&mut self, index: usize, command: &Command) -> Result<Completion, Failure> {
        let mut packet = [0u8; 12];
        if !self.dma.read(command.table + 0x40, &mut packet) {
            return Err(ABORT);
        }
        let pio = command.fis[3] & 0x01 == 0;
        let Some(drive) = self.ports[index].drive.as_mut() else {
            return Err(ABORT);
        };
        let reply = match ata::packet(drive, &packet) {
            Reply::Read { lba, blocks } => match drive.read_cd(lba, blocks) {
                Ok(data) => Reply::Data(data),
                Err(_) => Reply::Fail(0x03, 0x11, 0x00), // Medium error: unrecovered read.
            },
            reply => reply,
        };
        let (data, sense) = match reply {
            Reply::Data(data) => (data, (0, 0, 0)),
            Reply::Fail(key, code, qualifier) => (Vec::new(), (key, code, qualifier)),
            Reply::Done | Reply::Read { .. } => (Vec::new(), (0, 0, 0)),
        };
        drive.sense = sense;
        if sense.0 != 0 {
            return Err(Failure { error: sense.0 << 4, signature: false });
        }
        self.data_in(command, &data, pio && !data.is_empty())
    }

    /// Copies `data` into the buffers the command's table lists.
    fn data_in(&self, command: &Command, data: &[u8], pio_in: bool) -> Result<Completion, Failure> {
        let mut done = 0;
        for (address, length) in self.entries(command) {
            if done == data.len() {
                break;
            }
            let part = length.min(data.len() - done);
            if !self.dma.write(address, &data[done..done + part]) {
                return Err(ABORT);
            }
            done += part;
        }
        Ok(Completion { bytes: done, pio_in, count: 0 })
    }

    /// Collects `length` bytes from the buffers the command's table lists.
    fn gather(&self, command: &Command, length: usize) -> Option<Vec<u8>> {
        let mut data = vec![0u8; length];
        let mut done = 0;
        for (address, size) in self.entries(command) {
            if done == length {
                break;
            }
            let part = size.min(length - done);
            if !self.dma.read(address, &mut data[done..done + part]) {
                return None;
            }
            done += part;
        }
        (done == length).then_some(data)
    }

    /// The physical region descriptors: buffer address and byte count.
    fn entries(&self, command: &Command) -> impl Iterator<Item = (u64, usize)> + '_ {
        let base = command.table + 0x80;
        (0..command.entries).map_while(move |entry| {
            let mut descriptor = [0u8; 16];
            let at = base + entry * 16;
            self.dma.read(at, &mut descriptor).then(|| {
                let word = |index: usize| {
                    u32::from_le_bytes(descriptor[4 * index..4 * index + 4].try_into().expect("4 bytes"))
                };
                let address = u64::from(word(1)) << 32 | u64::from(word(0) & !1);
                (address, (word(3) & 0x3F_FFFF) as usize + 1)
            })
        })
    }

    /// Posts a D2H Register FIS and updates PxTFD.
    fn d2h(&mut self, index: usize, status: u8, error: u8, count: u16, signature: bool) {
        let port = &mut self.ports[index];
        port.tfd = u32::from(error) << 8 | u32::from(status);
        if port.cmd & CMD_FIS_RX == 0 {
            return;
        }
        let mut fis = [0u8; 20];
        fis[0] = FIS_D2H;
        fis[1] = 0x40; // Interrupt.
        fis[2] = status;
        fis[3] = error;
        fis[12..14].copy_from_slice(&count.to_le_bytes());
        if signature {
            // Count, LBA low, mid, high: the signature the port also shows in PxSIG.
            let [count, low, mid, high] = port.sig.to_le_bytes();
            (fis[12], fis[4], fis[5], fis[6]) = (count, low, mid, high);
        }
        self.dma.write(port.fb + RX_D2H, &fis);
    }

    /// Posts a PIO Setup FIS: the data went to the host, `status` is how it ended.
    fn pio_setup(&self, index: usize, status: u8, bytes: usize) {
        let port = &self.ports[index];
        if port.cmd & CMD_FIS_RX == 0 {
            return;
        }
        let mut fis = [0u8; 20];
        fis[0] = FIS_PIO_SETUP;
        fis[1] = 0x60; // Device to host, interrupt.
        fis[2] = status | DATA_REQUEST;
        fis[15] = status;
        fis[16..18].copy_from_slice(&(bytes.min(0xFFFF) as u16).to_le_bytes());
        self.dma.write(port.fb + RX_PIO_SETUP, &fis);
    }
}

/// IDENTIFY data as a SATA drive reports it: Ultra DMA, which AHCI drivers expect (Linux
/// would fall back to PIO otherwise), and the link speed.
fn sata(mut words: [u16; 256]) -> [u16; 256] {
    words[53] |= 0x0004; // Word 88 valid.
    words[63] = 0x0007; // Multiword DMA modes supported, none selected.
    words[76] = 0x0002; // SATA Gen 1.
    words[88] = 0x407F; // Ultra DMA modes 0-6, mode 6 in use.
    words
}

/// ABAR behind the PCI function.
struct Registers(Arc<Mutex<Ahci>>);

impl Registers {
    fn lock(&self) -> MutexGuard<'_, Ahci> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

impl PciDevice for Registers {
    fn bar_read(&mut self, _: usize, offset: u64, data: &mut [u8]) {
        let value = self.lock().read(offset & !3).to_le_bytes();
        let start = (offset & 3) as usize;
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = value.get(start + index).copied().unwrap_or(0);
        }
    }

    fn bar_write(&mut self, _: usize, offset: u64, data: &[u8]) {
        let shift = 8 * (offset & 3) as usize;
        let (mut value, mut mask) = (0u32, 0u32);
        for (index, byte) in data.iter().take(4 - shift / 8).enumerate() {
            value |= u32::from(*byte) << (shift + 8 * index);
            mask |= 0xFF << (shift + 8 * index);
        }
        self.lock().write(offset & !3, value, mask);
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
    use crate::devices::ata::CD_BLOCK;
    use crate::memory::{GuestMemory, HostPages, Region};
    use crate::storage::MemoryImage;

    const LIST: u64 = 0x1000;
    const RECEIVED: u64 = 0x2000;
    const TABLE: u64 = 0x3000;
    const BUFFER: u64 = 0x10000;

    /// A controller over 1 MB of RAM, a disk on port 0 and a DVD on port 2, both started.
    fn controller() -> (Ahci, GuestMemory) {
        let mut memory = GuestMemory::default();
        memory.add(Region { start: 0, pages: HostPages::new(1 << 20).unwrap(), writable: true });
        let mut ahci = Ahci::new(memory.dma(), None);
        let disk = (0..64 * SECTOR).map(|index| (index / SECTOR) as u8).collect();
        ahci.attach(0, Media::Disk(Box::new(MemoryImage { data: disk, read_only: false })));
        let disc = (0..8 * CD_BLOCK).map(|index| (index / CD_BLOCK) as u8).collect();
        ahci.attach(2, Media::Cdrom(Some(Box::new(MemoryImage { data: disc, read_only: true }))));
        for port in [0, 2] {
            let base = PORT_BASE + PORT_SIZE * port;
            ahci.write(base + PX_CLB, LIST as u32, u32::MAX);
            ahci.write(base + PX_FB, RECEIVED as u32, u32::MAX);
            ahci.write(base + PX_CMD, CMD_FIS_RX | CMD_START, u32::MAX);
        }
        (ahci, memory)
    }

    /// Issues `fis` (and `packet` for ATAPI) in slot 0 of `port`, into a `length`-byte buffer
    /// split in two descriptors.
    fn issue(ahci: &mut Ahci, memory: &GuestMemory, port: u64, fis: [u8; 20], packet: Option<[u8; 12]>, length: u32) {
        let atapi: u32 = if packet.is_some() { 1 << 5 } else { 0 };
        let mut header = [0u8; 32];
        header[0..4].copy_from_slice(&(2 << 16 | atapi | 5).to_le_bytes());
        header[8..12].copy_from_slice(&(TABLE as u32).to_le_bytes());
        memory.write(LIST, &header);
        memory.write(TABLE, &fis);
        memory.write(TABLE + 0x40, &packet.unwrap_or_default());
        let half = length / 2;
        for (index, address) in [BUFFER, BUFFER + u64::from(half)].into_iter().enumerate() {
            let mut entry = [0u8; 16];
            entry[0..4].copy_from_slice(&(address as u32).to_le_bytes());
            entry[12..16].copy_from_slice(&(half - 1).to_le_bytes());
            memory.write(TABLE + 0x80 + 16 * index as u64, &entry);
        }
        ahci.write(PORT_BASE + PORT_SIZE * port + PX_CI, 1, u32::MAX);
    }

    fn read(memory: &GuestMemory, address: u64, length: usize) -> Vec<u8> {
        let mut data = vec![0u8; length];
        assert!(memory.read(address, &mut data));
        data
    }

    #[test]
    fn identifies_and_reads_a_disk() {
        let (mut ahci, memory) = controller();
        assert_eq!(ahci.read(PORT_BASE + PX_SIG), DISK_SIGNATURE);
        assert_eq!(ahci.read(PORT_BASE + PORT_SIZE * 2 + PX_SIG), ATAPI_SIGNATURE);
        assert_eq!(ahci.read(PORT_BASE + PORT_SIZE + PX_SSTS), 0); // Nothing on port 1.

        let mut fis = [0u8; 20];
        (fis[0], fis[1], fis[2]) = (FIS_H2D, 0x80, 0xEC);
        issue(&mut ahci, &memory, 0, fis, None, 512);
        assert_eq!(&read(&memory, BUFFER + 54, 8), b"IVTRAU L"); // "VIRTUAL ", byte-swapped.
        assert_eq!(read(&memory, LIST + 4, 4), 512u32.to_le_bytes()); // Bytes transferred.
        assert_eq!(read(&memory, RECEIVED + RX_PIO_SETUP + 15, 1), [READY | SEEK_DONE]);
        assert_eq!(ahci.read(PORT_BASE + PX_IS) & (IS_D2H | IS_PIO_SETUP), IS_D2H | IS_PIO_SETUP);
        assert_eq!(ahci.read(PORT_BASE + PX_CI), 0);

        // READ DMA EXT of sectors 5 and 6.
        (fis[2], fis[4], fis[7], fis[12]) = (0x25, 5, 0x40, 2);
        issue(&mut ahci, &memory, 0, fis, None, 1024);
        let data = read(&memory, BUFFER, 1024);
        assert!(data[..512].iter().all(|&byte| byte == 5) && data[512..].iter().all(|&byte| byte == 6));
        assert_eq!(ahci.read(PORT_BASE + PX_TFD), u32::from(READY | SEEK_DONE));

        // WRITE DMA EXT of 0xAB over sector 9, read back.
        memory.write(BUFFER, &[0xAB; 512]);
        (fis[2], fis[4], fis[12]) = (0x35, 9, 1);
        issue(&mut ahci, &memory, 0, fis, None, 512);
        memory.write(BUFFER, &[0; 512]);
        fis[2] = 0x25;
        issue(&mut ahci, &memory, 0, fis, None, 512);
        assert!(read(&memory, BUFFER, 512).iter().all(|&byte| byte == 0xAB));
    }

    #[test]
    fn atapi_reads_and_changes_discs() {
        let (mut ahci, memory) = controller();
        let mut fis = [0u8; 20];
        (fis[0], fis[1], fis[2], fis[3]) = (FIS_H2D, 0x80, 0xA0, 0x01);
        // READ(10) of blocks 3 and 4.
        issue(&mut ahci, &memory, 2, fis, Some([0x28, 0, 0, 0, 0, 3, 0, 0, 2, 0, 0, 0]), 4096);
        let data = read(&memory, BUFFER, 4096);
        assert!(data[..2048].iter().all(|&byte| byte == 3) && data[2048..].iter().all(|&byte| byte == 4));

        assert!(ahci.change_disc(2, None));
        assert!(!ahci.change_disc(0, None));
        issue(&mut ahci, &memory, 2, fis, Some([0; 12]), 2);
        let port = PORT_BASE + PORT_SIZE * 2;
        assert_ne!(ahci.read(port + PX_IS) & IS_TASK_FILE_ERROR, 0);
        assert_eq!(ahci.read(port + PX_TFD) >> 8, 0x20); // Not ready.
    }
}
