//! A machine: memory, processors, the bus, and the loops that run them.
//!
//! WHPX maps a process's memory into one partition only, so each machine runs in its own
//! process, as with QEMU and VirtualBox.

// WHPX constants keep their Windows names, also in match patterns.
#![allow(non_upper_case_globals)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Hypervisor::*;

use crate::bus::Bus;
use crate::devices::pci::MapRequests;
use crate::devices::pflash::{BLOCK_SIZE, Pflash};
use crate::devices::{Interrupts, Pic, Pit, Power, PowerEvent, Uhci, VmMouse, vmmouse};
use crate::emulator::{Context, Emulator};
use crate::error::{Error, Result};
use crate::kick::{Canceller, Doorbell, Kicker};
use crate::stats;

/// How often a processor that handed HLT to the monitor looks for work again.
const HALT_POLL: Duration = Duration::from_millis(1);
use crate::memory::{GuestMemory, HostPages, Region};
use crate::whp::{self, Partition, Vcpu};

/// The legacy VGA window: devices, not RAM.
const VGA_HOLE: std::ops::Range<u64> = 0xA0000..0xC0000;
/// RAM below 4 GB ends where PCI devices start (`pci::MEMORY_WINDOW`); the rest of the RAM
/// continues at 4 GB, as on real PCs.
const MAX_LOW_RAM: u64 = 0x8000_0000;
/// 256 GB, far beyond what hosts lend a guest today.
const MAX_RAM_MB: u64 = 256 << 10;
/// Where the BIOS shadow sits in the first megabyte: its last 128 KB.
const LOW_BIOS: u64 = 0xE0000;
const LOW_BIOS_SIZE: usize = 0x20000;
const FOUR_GB: u64 = 1 << 32;
/// Real-mode code segment attributes: present, readable code, accessed.
const REAL_MODE_CODE: u16 = 0x9B;

/// Why the processor stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// It ran HLT with interrupts off, or with nothing left to wake it.
    Halted,
    /// Another thread asked through a `Canceller`.
    Cancelled,
    /// A fault it could not handle (triple fault): a real PC resets.
    Crashed,
    /// The guest switched the machine off (ACPI S5).
    PowerOff,
    /// The guest asked for a restart (reset register, keyboard controller, port 0x92).
    Reset,
}

/// The chips the first processor's loop drives itself: timers, the 8259s, power.
pub struct Platform {
    pub pic: Arc<Mutex<Pic>>,
    pub pit: Arc<Mutex<Pit>>,
    pub interrupts: Interrupts,
    pub power: Power,
    /// Device memory moved by firmware, to map at its new place.
    pub maps: MapRequests,
    /// VMware's absolute mouse, reached through the backdoor port.
    pub vmmouse: Arc<Mutex<VmMouse>>,
    /// The USB controller, whose frames the loop walks on time.
    pub usb: Arc<Mutex<Uhci>>,
    /// The network card and the frames the network sent it.
    pub network: Option<(crate::devices::Inbox, Arc<Mutex<crate::devices::e1000::E1000>>)>,
    pub hpet: Arc<Mutex<crate::devices::hpet::Hpet>>,
    /// The sound card, whose streams the loop moves on time.
    pub sound: Option<Arc<Mutex<crate::devices::hda::Hda>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// RFLAGS.IF: the processor takes external interrupts.
const INTERRUPTS_ON: u64 = 1 << 9;
/// Internal activity state: the processor idles in HLT.
const HALT_SUSPEND: u64 = 1 << 1;
/// Most processors a machine gets; ACPI tables give each an 8-bit APIC id.
pub const MAX_PROCESSORS: u32 = 64;

/// One virtual processor and the instruction emulator for its exits.
struct Processor {
    emulator: Emulator,
    vcpu: Vcpu,
    index: u32,
    /// The last exit said the processor can take an external interrupt now.
    window_open: bool,
}

/// What every processor thread shares while the machine runs.
struct Machine<'a> {
    partition: &'a Partition,
    memory: &'a GuestMemory,
    bus: Mutex<&'a mut Bus>,
    platform: Option<&'a Platform>,
    kicker: &'a Kicker,
    exits: AtomicU64,
    /// How the run ended: the first processor to stop decides.
    outcome: Mutex<Option<Result<Stop>>>,
}

pub struct Vm {
    // Drop order: processors before the partition, the partition before the memory it maps.
    kicker: Kicker,
    processors: Vec<Processor>,
    partition: Partition,
    memory: GuestMemory,
    pub bus: Bus,
    platform: Option<Platform>,
    memory_size: u64,
    /// Processor exits handled so far, a cost measure.
    pub exits: u64,
}

impl Vm {
    /// A machine with `processors` and `memory_mb` of RAM from address 0, minus the VGA window.
    pub fn new(memory_mb: u64, processors: u32) -> Result<Self> {
        if !whp::available() {
            return Err(Error::Config(
                "the Windows Hypervisor Platform is off: turn it on in Windows features".into(),
            ));
        }
        let total = memory_mb << 20;
        if !(1..=MAX_RAM_MB).contains(&memory_mb) {
            return Err(Error::Config(format!("{memory_mb} MB of RAM is out of range")));
        }
        if !(1..=MAX_PROCESSORS).contains(&processors) {
            return Err(Error::Config(format!("{processors} processors is out of range")));
        }
        let size = total.min(MAX_LOW_RAM);
        let high = total - size;
        let partition = Partition::new(processors)?;
        let pages = HostPages::new(size as usize)?;
        // SAFETY: `pages` moves into `memory`, which the Vm drops after the partition.
        unsafe {
            partition.map(pages.as_ptr(), 0, VGA_HOLE.start.min(size), true)?;
            if size > VGA_HOLE.end {
                partition.map(
                    pages.as_ptr().add(VGA_HOLE.end as usize),
                    VGA_HOLE.end,
                    size - VGA_HOLE.end,
                    true,
                )?;
            }
        }
        let mut memory = GuestMemory::default();
        memory.add(Region {
            start: 0,
            pages,
            writable: true,
        });
        memory.add_hole(VGA_HOLE);
        if high > 0 {
            let pages = HostPages::new(high as usize)?;
            // SAFETY: as above.
            unsafe { partition.map(pages.as_ptr(), FOUR_GB, high, true)? };
            memory.add(Region {
                start: FOUR_GB,
                pages,
                writable: true,
            });
        }
        let processors = (0..processors)
            .map(|index| {
                let vcpu = partition.create_vcpu(index)?;
                if index > 0 {
                    // Application processors wait for the startup IPI the system sends them.
                    let mut suspended = WHV_REGISTER_VALUE::default();
                    suspended.Reg64 = 1;
                    vcpu.set_registers(&[WHvRegisterInternalActivityState], &[suspended])?;
                }
                Ok(Processor {
                    emulator: Emulator::new()?,
                    vcpu,
                    index,
                    window_open: false,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            kicker: Kicker::new(partition.handle(), processors.len() as u32),
            processors,
            partition,
            memory,
            bus: Bus::default(),
            platform: None,
            memory_size: total,
            exits: 0,
        })
    }

    /// The boot processor, which firmware starts on.
    fn boot_vcpu(&self) -> &Vcpu {
        &self.processors[0].vcpu
    }

    pub fn processor_count(&self) -> u32 {
        self.processors.len() as u32
    }

    /// Sends interrupts to the processors, for the I/O APIC.
    pub fn interrupter(&self) -> crate::whp::Interrupter {
        self.partition.interrupter()
    }

    /// RAM in bytes.
    pub fn memory_size(&self) -> u64 {
        self.memory_size
    }

    /// RAM below 4 GB, from address 0, and RAM from 4 GB, in bytes.
    pub fn memory_split(&self) -> (u64, u64) {
        let low = self.memory_size.min(MAX_LOW_RAM);
        (low, self.memory_size - low)
    }

    /// Hands the timer and interrupt controller to the run loop.
    pub fn set_platform(&mut self, platform: Platform) {
        self.platform = Some(platform);
    }

    /// Where the processor is, for diagnosis: instruction pointer, mode and the bytes there.
    pub fn processor_state(&mut self) -> Result<String> {
        let names = [WHvX64RegisterRip, WHvX64RegisterCs, WHvX64RegisterCr0, WHvX64RegisterEfer, WHvX64RegisterRflags, WHvX64RegisterCr3];
        let mut values = [WHV_REGISTER_VALUE::default(); 6];
        self.boot_vcpu().get_registers(&names, &mut values)?;
        // SAFETY: plain registers, and a segment register for CS.
        let (rip, cs, cr0, efer, rflags, cr3) = unsafe {
            (values[0].Reg64, values[1].Segment, values[2].Reg64, values[3].Reg64, values[4].Reg64, values[5].Reg64)
        };
        let linear = cs.Base.wrapping_add(rip);
        let code = match self.boot_vcpu().translate(linear, WHvTranslateGvaFlagValidateRead) {
            Ok((0, physical)) => {
                let mut bytes = [0u8; 16];
                self.memory.read(physical, &mut bytes);
                bytes.iter().map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().join(" ")
            }
            _ => "unreadable".into(),
        };
        Ok(format!(
            "rip=0x{rip:x} cs=0x{:x} base=0x{:x} cr0=0x{cr0:x} cr3=0x{cr3:x} efer=0x{efer:x} rflags=0x{rflags:x} code: {code}",
            cs.Selector, cs.Base
        ))
    }

    /// Direct access to guest RAM for devices.
    pub fn dma(&self) -> crate::memory::Dma {
        self.memory.dma()
    }

    pub fn memory(&mut self) -> &mut GuestMemory {
        &mut self.memory
    }

    /// Maps a BIOS image as ROM ending at 4 GB, copies its last 128 KB below 1 MB as PCs do,
    /// and points the processor at the reset vector.
    pub fn load_bios(&mut self, image: &[u8]) -> Result<()> {
        if image.len() < LOW_BIOS_SIZE || !image.len().is_multiple_of(0x1000) {
            return Err(Error::Config(format!(
                "a {} byte BIOS image is not valid",
                image.len()
            )));
        }
        self.map_rom(image)?;
        self.memory
            .load(LOW_BIOS, &image[image.len() - LOW_BIOS_SIZE..])?;
        self.reset_vector()
    }

    /// Maps UEFI firmware as on a PC with flash: `code` read-only, ending at 4 GB, and the
    /// variables chip (`vars`, written back as the firmware changes them) right below it.
    pub fn load_uefi(&mut self, code: &[u8], vars: Box<dyn crate::storage::Backend>) -> Result<()> {
        if code.is_empty() || !code.len().is_multiple_of(0x1000) {
            return Err(Error::Config(format!("a {} byte UEFI image is not valid", code.len())));
        }
        if vars.is_empty() || !vars.len().is_multiple_of(BLOCK_SIZE as u64) {
            return Err(Error::Config(format!("a {} byte variable store is not valid", vars.len())));
        }
        let code_start = self.map_rom(code)?;
        let base = code_start - vars.len();
        let flash = Pflash::new(base, vars)
            .map_err(|err| Error::Config(format!("cannot read the UEFI variables: {err}")))?;
        let size = flash.len();
        let id = self.bus.add(flash);
        self.bus.map_mmio(id, base..base + size);
        self.reset_vector()
    }

    /// Maps `image` as ROM ending at 4 GB; returns where it starts.
    fn map_rom(&mut self, image: &[u8]) -> Result<u64> {
        let start = FOUR_GB - image.len() as u64;
        let pages = HostPages::new(image.len())?;
        // SAFETY: the pages move into `memory`, dropped after the partition.
        unsafe {
            self.partition
                .map(pages.as_ptr(), start, image.len() as u64, false)?
        };
        self.memory.add(Region {
            start,
            pages,
            writable: false,
        });
        self.memory.load(start, image)?;
        Ok(start)
    }

    /// The x86 reset state: CS base 0xFFFF0000, IP 0xFFF0, the last 16 bytes below 4 GB.
    fn reset_vector(&mut self) -> Result<()> {
        self.set_real_mode_entry(0xF000, 0xFFFF_0000, 0xFFF0)
    }

    /// Starts the processor in real mode at `cs_base + ip`.
    pub fn set_real_mode_entry(&mut self, cs: u16, cs_base: u64, ip: u16) -> Result<()> {
        let mut segment = WHV_REGISTER_VALUE::default();
        segment.Segment = WHV_X64_SEGMENT_REGISTER {
            Base: cs_base,
            Limit: 0xFFFF,
            Selector: cs,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 {
                Attributes: REAL_MODE_CODE,
            },
        };
        let mut rip = WHV_REGISTER_VALUE::default();
        rip.Reg64 = u64::from(ip);
        self.boot_vcpu()
            .set_registers(&[WHvX64RegisterCs, WHvX64RegisterRip], &[segment, rip])
    }

    /// Starts the processor in 32-bit protected mode, flat 4 GB segments, no paging, at
    /// `eip` with the stack at `esp`. The three-entry GDT (null, code 0x08, data 0x10) is
    /// written at `gdt`. How a kernel loader starts a system without firmware.
    pub fn enter_protected_mode(&mut self, eip: u32, esp: u32, gdt: u64) -> Result<()> {
        const CODE: u16 = 0xC09B; // Present, ring 0, code, 32-bit, 4 KB granularity.
        const DATA: u16 = 0xC093;
        let descriptors: [u64; 3] = [0, 0x00CF_9B00_0000_FFFF, 0x00CF_9300_0000_FFFF];
        let table: Vec<u8> = descriptors
            .iter()
            .flat_map(|entry| entry.to_le_bytes())
            .collect();
        self.memory.load(gdt, &table)?;
        let segment = |selector: u16, attributes: u16| {
            let mut value = WHV_REGISTER_VALUE::default();
            value.Segment = WHV_X64_SEGMENT_REGISTER {
                Base: 0,
                Limit: 0xFFFF_FFFF,
                Selector: selector,
                Anonymous: WHV_X64_SEGMENT_REGISTER_0 {
                    Attributes: attributes,
                },
            };
            value
        };
        let mut gdtr = WHV_REGISTER_VALUE::default();
        gdtr.Table = WHV_X64_TABLE_REGISTER {
            Pad: [0; 3],
            Limit: (table.len() - 1) as u16,
            Base: gdt,
        };
        let number = |value: u64| {
            let mut register = WHV_REGISTER_VALUE::default();
            register.Reg64 = value;
            register
        };
        let names = [
            WHvX64RegisterCr0,
            WHvX64RegisterGdtr,
            WHvX64RegisterCs,
            WHvX64RegisterDs,
            WHvX64RegisterEs,
            WHvX64RegisterSs,
            WHvX64RegisterFs,
            WHvX64RegisterGs,
            WHvX64RegisterRip,
            WHvX64RegisterRsp,
            WHvX64RegisterRflags,
        ];
        let values = [
            number(0x11), // Protection on, x87 present.
            gdtr,
            segment(0x08, CODE),
            segment(0x10, DATA),
            segment(0x10, DATA),
            segment(0x10, DATA),
            segment(0x10, DATA),
            segment(0x10, DATA),
            number(u64::from(eip)),
            number(u64::from(esp)),
            number(0x2), // Bit 1 is always set.
        ];
        self.boot_vcpu().set_registers(&names, &values)
    }

    pub fn doorbell(&self) -> Doorbell {
        self.kicker.doorbell()
    }

    pub fn canceller(&self) -> Canceller {
        self.kicker.canceller()
    }

    /// Runs the processors, each on its own thread, until the machine stops for good.
    pub fn run(&mut self) -> Result<Stop> {
        let Self {
            kicker,
            processors,
            partition,
            memory,
            bus,
            platform,
            exits,
            ..
        } = self;
        let machine = Machine {
            partition,
            memory,
            bus: Mutex::new(bus),
            platform: platform.as_ref(),
            kicker,
            exits: AtomicU64::new(0),
            outcome: Mutex::new(None),
        };
        let (boot, others) = processors.split_first_mut().expect("a machine has a processor");
        std::thread::scope(|scope| {
            for processor in others {
                let machine = &machine;
                std::thread::Builder::new()
                    .name(format!("virtualmachine-cpu{}", processor.index))
                    .spawn_scoped(scope, move || machine.finish(processor.run(machine)))
                    .expect("a processor thread starts");
            }
            machine.finish(boot.run(&machine));
        });
        *exits += machine.exits.into_inner();
        let outcome = machine.outcome.into_inner().unwrap_or_else(|poison| poison.into_inner());
        outcome.unwrap_or(Ok(Stop::Cancelled))
    }
}

impl Machine<'_> {
    /// One processor stopped: the first decides how the run ended, and the others stop.
    fn finish(&self, result: Result<Stop>) {
        lock(&self.outcome).get_or_insert(result);
        self.kicker.stop();
    }

    /// Maps device memory (video memory) where firmware placed it.
    fn apply_maps(&self) -> Result<()> {
        let Some(platform) = self.platform else {
            return Ok(());
        };
        let requests: Vec<_> = lock(&platform.maps).drain(..).collect();
        for request in requests {
            if let Some(from) = request.from {
                self.partition.unmap(from, request.size)?;
            }
            if let Some(to) = request.to {
                // SAFETY: the host memory belongs to a device of the bus, which the Vm drops
                // after the partition.
                unsafe {
                    self.partition
                        .map(request.host as *mut u8, to, request.size, true)?
                };
            }
        }
        Ok(())
    }

    /// A power off or reset a chip asked for.
    fn power_request(&self) -> Option<Stop> {
        match self.platform?.power.take()? {
            PowerEvent::Off => Some(Stop::PowerOff),
            PowerEvent::Reset => Some(Stop::Reset),
        }
    }

    /// Lets timers raise their interrupts and hands frames to the network card; returns when
    /// the next timer is due.
    fn update_timers(&self) -> Option<Instant> {
        let platform = self.platform?;
        let now = Instant::now();
        let pit_deadline = {
            let mut pit = lock(&platform.pit);
            let fired = pit.fire(now);
            let deadline = pit.deadline(now);
            drop(pit);
            if fired {
                platform.interrupts.raise(0);
            }
            deadline
        };
        let usb_deadline = lock(&platform.usb).run(now);
        let hpet_deadline = {
            let mut hpet = lock(&platform.hpet);
            hpet.fire(now);
            hpet.deadline()
        };
        if let Some((inbox, card)) = &platform.network {
            let frames: Vec<Vec<u8>> = lock(inbox).drain(..).collect();
            if !frames.is_empty() {
                lock(card).receive(frames);
            }
        }
        let sound_deadline = platform.sound.as_ref().and_then(|hda| lock(hda).run(now));
        [pit_deadline, usb_deadline, hpet_deadline, sound_deadline].into_iter().flatten().min()
    }
}

/// What `stats` counts an exit as.
fn exit_key(exit: &WHV_RUN_VP_EXIT_CONTEXT) -> stats::Key {
    match exit.ExitReason {
        // SAFETY: an I/O port exit carries this variant.
        WHvRunVpExitReasonX64IoPortAccess => stats::Key::Port(unsafe { exit.Anonymous.IoPortAccess.PortNumber }),
        // SAFETY: a memory access exit carries this one.
        WHvRunVpExitReasonMemoryAccess => stats::Key::Mmio(unsafe { exit.Anonymous.MemoryAccess.Gpa } & !0xFFF),
        WHvRunVpExitReasonX64Halt => stats::Key::Exit("halt"),
        WHvRunVpExitReasonCanceled => stats::Key::Exit("cancelled"),
        WHvRunVpExitReasonX64InterruptWindow => stats::Key::Exit("interrupt window"),
        _ => stats::Key::Exit("other"),
    }
}

impl Processor {
    /// Runs this processor until the machine stops. The first one also drives the timers and
    /// the 8259s, which only it listens to.
    fn run(&mut self, machine: &Machine) -> Result<Stop> {
        let boot = self.index == 0;
        loop {
            machine.kicker.wait_while_paused();
            if machine.kicker.stop_requested() {
                return Ok(Stop::Cancelled);
            }
            if boot {
                let started = stats::start();
                let deadline = machine.update_timers();
                self.inject_pic(machine)?;
                machine.kicker.set_deadline(deadline);
                stats::finish(stats::Key::Cost("timers and 8259s"), started);
                stats::report_if_due();
            }
            let exit = self.vcpu.run()?;
            machine.exits.fetch_add(1, Ordering::Relaxed);
            let handling = stats::start();
            self.window_open = exit.ExitReason == WHvRunVpExitReasonX64InterruptWindow;
            let mut context = Context {
                vcpu: &self.vcpu,
                memory: machine.memory,
                bus: &machine.bus,
            };
            match exit.ExitReason {
                WHvRunVpExitReasonX64IoPortAccess => {
                    if !self.backdoor(machine, &exit)? {
                        self.emulator.io(&mut context, &exit)?;
                    }
                    machine.apply_maps()?;
                    if let Some(stop) = machine.power_request() {
                        return Ok(stop);
                    }
                }
                WHvRunVpExitReasonMemoryAccess => {
                    self.emulator.mmio(&mut context, &exit)?;
                    // PCI configuration through ECAM moves BARs too.
                    machine.apply_maps()?;
                    if let Some(stop) = machine.power_request() {
                        return Ok(stop);
                    }
                }
                // Hyper-V idles halted processors itself; should an older one hand HLT over,
                // look again shortly.
                WHvRunVpExitReasonX64Halt => machine
                    .kicker
                    .sleep_until(Some(Instant::now() + HALT_POLL)),
                // A timer deadline, an interrupt that can now be delivered, or a stop
                // request: the top of the loop sorts them out.
                WHvRunVpExitReasonCanceled | WHvRunVpExitReasonX64InterruptWindow => {}
                WHvRunVpExitReasonUnrecoverableException => return Ok(Stop::Crashed),
                reason => {
                    return Err(Error::UnhandledExit {
                        reason,
                        rip: exit.VpContext.Rip,
                    });
                }
            }
            if handling.is_some() {
                stats::finish(exit_key(&exit), handling);
            }
        }
    }

    /// VMware's backdoor: `in eax, dx` on its port answers in four registers, which the
    /// instruction emulator cannot do. True when handled.
    fn backdoor(&self, machine: &Machine, exit: &WHV_RUN_VP_EXIT_CONTEXT) -> Result<bool> {
        if exit.ExitReason != WHvRunVpExitReasonX64IoPortAccess {
            return Ok(false);
        }
        // SAFETY: an I/O port exit carries this variant.
        let io = unsafe { exit.Anonymous.IoPortAccess };
        // SAFETY: the access info is a plain bitfield; bit 0 is "write".
        let write = unsafe { io.AccessInfo.AsUINT32 } & 1 != 0;
        let Some(platform) = machine.platform else {
            return Ok(false);
        };
        if io.PortNumber != vmmouse::PORT || write {
            return Ok(false);
        }
        let names = [WHvX64RegisterRax, WHvX64RegisterRbx, WHvX64RegisterRcx, WHvX64RegisterRdx];
        let mut values = [WHV_REGISTER_VALUE::default(); 4];
        self.vcpu.get_registers(&names, &mut values)?;
        // SAFETY: general registers are 64-bit.
        let registers = values.map(|value| unsafe { value.Reg64 } as u32);
        let Some(out) = lock(&platform.vmmouse).backdoor(registers) else {
            return Ok(false);
        };
        let mut new = [WHV_REGISTER_VALUE::default(); 5];
        for (slot, value) in new.iter_mut().zip(out) {
            slot.Reg64 = u64::from(value);
        }
        // Past the IN instruction: its length is the low 4 bits of the exit's bitfield.
        new[4].Reg64 = exit.VpContext.Rip + u64::from(exit.VpContext._bitfield & 0x0F);
        let names = [
            WHvX64RegisterRax,
            WHvX64RegisterRbx,
            WHvX64RegisterRcx,
            WHvX64RegisterRdx,
            WHvX64RegisterRip,
        ];
        self.vcpu.set_registers(&names, &new)?;
        Ok(true)
    }

    /// Hands the 8259s' next interrupt to the processor as an external interrupt (the
    /// "virtual wire" of firmware and early boot). Hyper-V takes it right after telling the
    /// processor can, or while it idles in HLT with interrupts on, which the event ends;
    /// otherwise, ask to be told.
    fn inject_pic(&mut self, machine: &Machine) -> Result<()> {
        let Some(platform) = machine.platform else {
            return Ok(());
        };
        if !lock(&platform.pic).pending() {
            return Ok(());
        }
        let names = [
            WHvRegisterInternalActivityState,
            WHvX64RegisterRflags,
            WHvRegisterInterruptState,
        ];
        let mut values = [WHV_REGISTER_VALUE::default(); 3];
        self.vcpu.get_registers(&names, &mut values)?;
        // SAFETY: 64-bit registers.
        let (activity, rflags, shadow) =
            unsafe { (values[0].Reg64, values[1].Reg64, values[2].Reg64 & 1) };
        let halted = activity & HALT_SUSPEND != 0 && rflags & INTERRUPTS_ON != 0 && shadow == 0;
        let mut notify = WHV_REGISTER_VALUE::default();
        if std::mem::take(&mut self.window_open) || halted {
            let Some(vector) = lock(&platform.pic).acknowledge() else {
                return Ok(());
            };
            // Pending, type 5 (external interrupt) in bits 1-3, vector in bits 8-15.
            let mut event = WHV_REGISTER_VALUE::default();
            event.ExtIntEvent.Anonymous._bitfield = 1 | 5 << 1 | u64::from(vector) << 8;
            let mut awake = WHV_REGISTER_VALUE::default();
            awake.Reg64 = activity & !HALT_SUSPEND;
            self.vcpu.set_registers(
                &[
                    WHvRegisterPendingEvent,
                    WHvX64RegisterDeliverabilityNotifications,
                    WHvRegisterInternalActivityState,
                ],
                &[event, notify, awake],
            )
        } else {
            // Bit 1: exit when an interrupt can be delivered.
            notify.Reg64 = 1 << 1;
            self.vcpu
                .set_registers(&[WHvX64RegisterDeliverabilityNotifications], &[notify])
        }
    }
}
