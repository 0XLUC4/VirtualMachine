//! The hardware of the machine, one file per chip.

pub mod ahci;
mod ata;
mod cmos;
mod debugcon;
pub mod e1000;
pub mod display;
pub mod fw_cfg;
pub mod hda;
pub mod hpet;
mod i8042;
pub mod ide;
mod ioapic;
pub mod pci;
pub mod pflash;
mod pic;
mod pit;
pub mod usb;
pub mod pm;
pub mod serial;
pub mod tpm;
mod port92;
pub mod vmmouse;
pub mod vga;
pub mod virtio;
pub mod power;

use std::sync::{Arc, Mutex};

pub use cmos::Cmos;
pub use debugcon::{Console, DebugCon};
pub use display::{BochsDisplay, Mode, Screen};
pub use fw_cfg::FwCfg;
pub use i8042::I8042;
pub use ide::{Ide, Media};
pub use ioapic::IoApic;
pub use pci::PciBus;
pub use pic::{Pic, Shared};
pub use pit::Pit;
pub use usb::Uhci;
pub use pm::PowerManagement;
pub use port92::Port92;
pub use vmmouse::VmMouse;
pub use power::{Power, PowerEvent, ResetControl};

use crate::acpi;
use crate::devices::pci::MapRequests;
use crate::error::Result;
use crate::kick::Doorbell;
use crate::vm::{Platform, Vm};

/// Where interrupt lines go: to the 8259s and, in parallel, to the I/O APIC, as on a real
/// board. The system picks which one it listens to.
#[derive(Clone)]
pub struct Interrupts {
    pic: Arc<Mutex<Pic>>,
    ioapic: Arc<Mutex<IoApic>>,
}

impl Interrupts {
    pub fn new(pic: Arc<Mutex<Pic>>, ioapic: Arc<Mutex<IoApic>>) -> Self {
        Self { pic, ioapic }
    }

    /// An edge on ISA line `irq`. The timer, IRQ 0, is pin 2 of the I/O APIC (the MADT says so).
    pub fn raise(&self, irq: u8) {
        self.pic
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .raise(irq);
        let gsi = if irq == 0 { 2 } else { irq };
        self.raise_gsi(gsi);
    }

    /// An edge on I/O APIC pin `gsi` alone, for devices wired past the ISA lines (HPET).
    pub fn raise_gsi(&self, gsi: u8) {
        self.ioapic
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .raise(gsi);
    }
}

/// Frames from the network waiting for the card.
pub type Inbox = Arc<Mutex<std::collections::VecDeque<Vec<u8>>>>;

/// What the window drives in a running PC.
pub struct Pc {
    pub keyboard: Input,
    /// The bochs-display side of the graphics card: firmware and boot loaders draw there.
    pub screen: Screen,
    /// The virtio GPU, when the card has one: Linux draws there once its driver starts.
    pub gpu: Option<virtio::gpu::Display>,
    pub power_button: PowerButton,
    pub cdrom: Cdrom,
    /// The shared clipboard's host side, when the machine has one.
    pub clipboard: Option<virtio::console::Clipboard>,
}

/// The machine's power button: an ACPI system shuts down cleanly when it is pressed.
#[derive(Clone)]
pub struct PowerButton {
    pm: Arc<Mutex<PowerManagement>>,
    doorbell: Doorbell,
}

impl PowerButton {
    /// False when the guest does not listen to the button (still in the firmware, say).
    pub fn press(&self) -> bool {
        let listening = self
            .pm
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .press_power_button();
        self.doorbell.ring();
        listening
    }
}

/// The CD/DVD drive on the secondary master (AHCI port 2), its disc changed while the
/// machine runs.
#[derive(Clone)]
pub struct Cdrom {
    controller: Controller,
}

#[derive(Clone)]
enum Controller {
    Ide(Arc<Mutex<Ide>>),
    Ahci(Arc<Mutex<ahci::Ahci>>),
}

impl Cdrom {
    pub const CHANNEL: usize = 1;
    pub const UNIT: usize = 0;

    /// Inserts `disc`, or ejects with none. False when the machine has no such drive.
    pub fn change(&self, disc: Option<Box<dyn crate::storage::Backend>>) -> bool {
        match &self.controller {
            Controller::Ide(ide) => ide
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .change_disc(Self::CHANNEL, Self::UNIT, disc),
            Controller::Ahci(ahci) => ahci
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .change_disc(ahci::port(Self::CHANNEL, Self::UNIT), disc),
        }
    }
}

/// Keys and mouse moves from the VirtualMachine window to the PS/2 controller.
#[derive(Clone)]
pub struct Input {
    i8042: Arc<Mutex<I8042>>,
    vmmouse: Arc<Mutex<VmMouse>>,
    usb: Arc<Mutex<Uhci>>,
    doorbell: Doorbell,
}

impl Input {
    /// Scan codes, set 1.
    pub fn keys(&self, scancodes: &[u8]) {
        self.i8042
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .keys(scancodes);
        self.doorbell.ring();
    }

    /// Whether the guest reads an absolute pointer (the USB tablet, or VMware's mouse): the
    /// pointer then needs no capture.
    pub fn absolute_mouse(&self) -> bool {
        self.usb
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .tablet_active()
            || self
                .vmmouse
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .absolute()
    }

    /// The host pointer over the screen: its absolute position (0..65535 on each axis), the
    /// move since the last one in guest pixels, buttons (bit 0 left, 1 right, 2 middle) and
    /// wheel clicks. Guests reading the absolute mouse get the position; others the move,
    /// as a plain PS/2 mouse.
    pub fn pointer(&self, absolute: (u16, u16), relative: (i16, i16), buttons: u8, wheel: i8) {
        {
            let mut usb = self.usb.lock().unwrap_or_else(|poison| poison.into_inner());
            if usb.tablet_active() {
                usb.pointer(absolute.0, absolute.1, buttons, wheel);
                drop(usb);
                self.doorbell.ring();
                return;
            }
        }
        let mut vmmouse = self.vmmouse.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut i8042 = self.i8042.lock().unwrap_or_else(|poison| poison.into_inner());
        if vmmouse.absolute() {
            vmmouse.push(absolute.0, absolute.1, buttons, wheel);
            // An empty PS/2 packet: IRQ 12 tells the guest a position waits.
            i8042.mouse(0, 0, buttons, 0);
        } else {
            i8042.mouse(relative.0, relative.1, buttons, wheel);
        }
        drop((vmmouse, i8042));
        self.doorbell.ring();
    }
}

/// The memory map firmware gets through fw_cfg: all RAM usable, the firmware reserves its own.
fn e820((low, high): (u64, u64)) -> Vec<u8> {
    let mut map = Vec::with_capacity(40);
    for (start, length) in [(0u64, low), (1 << 32, high)] {
        if length > 0 {
            map.extend(start.to_le_bytes());
            map.extend(length.to_le_bytes());
            map.extend(1u32.to_le_bytes());
        }
    }
    map
}

/// The controller the drives of a PC hang on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StorageController {
    /// The PIIX3's IDE channels.
    #[default]
    Ide,
    /// An ICH9 AHCI controller in slot 4; drive (channel, unit) goes on port channel * 2 + unit.
    Ahci,
}

/// The graphics card in slot 2.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Graphics {
    /// bochs-display: a plain framebuffer, which every system drives.
    #[default]
    Bochs,
    /// virtio-vga: bochs-display for firmware, plus a virtio GPU with a hardware cursor and
    /// live resolution changes for Linux.
    VirtioGpu,
    /// A standard VGA card (QEMU's `-vga std`): legacy VGA text and graphics modes for DOS,
    /// old and hobby systems, plus bochs-display's VBE modes.
    StandardVga,
}

/// Which drives the firmware tries first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BootOrder {
    /// CD/DVD drives first while no disk holds a system, disks first once one does.
    #[default]
    Automatic,
    CdromFirst,
    DiskFirst,
}

/// What the guest's pointer is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pointing {
    /// A USB tablet, absolute: no capture where the guest drives it. A PS/2 mouse stays
    /// for firmware and systems without USB.
    #[default]
    UsbTablet,
    /// A PS/2 mouse (and VMware's absolute mouse) alone, without the USB controller.
    Ps2Mouse,
}

/// The MAC address of the network card when none is given, as QEMU's.
pub const DEFAULT_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

/// What goes into a PC besides its chipset.
#[derive(Default)]
pub struct PcConfig {
    /// Where the firmware's debug output goes.
    pub console: Console,
    /// The graphics card's ROM: SeaBIOS's `vgabios-bochs-display.bin`, or
    /// `vgabios-stdvga.bin` for the standard VGA card.
    pub video_bios: Option<Vec<u8>>,
    /// Drives: channel (0 primary, 1 secondary), unit (0 master, 1 slave), media.
    pub drives: Vec<(usize, usize, Media)>,
    /// What the drives hang on.
    pub storage: StorageController,
    /// A network card behind NAT, as VirtualBox's default.
    pub network: bool,
    /// The card's MAC address; `DEFAULT_MAC` when none.
    pub mac: Option<[u8; 6]>,
    /// The card reports no link and passes no frames, as an unplugged cable.
    pub cable_disconnected: bool,
    /// Host ports forwarded to the guest through the NAT.
    pub port_forwards: Vec<crate::net::nat::PortForward>,
    pub boot_order: BootOrder,
    pub pointing: Pointing,
    /// Where COM1's output goes; nowhere when none.
    pub serial: Option<Console>,
    /// The monitor's native resolution, as its EDID tells; 1024x768 when none.
    pub resolution: Option<(u32, u32)>,
    pub graphics: Graphics,
    /// 3D acceleration on the virtio GPU (virgl), when virglrenderer starts.
    pub virgl: bool,
    /// An HDA sound card in slot 5 playing to this output; no card when none.
    pub sound: Option<Box<dyn hda::AudioOut>>,
    /// A host folder shared through virtio-9p in slot 6, under a mount tag.
    pub shared_folder: Option<(String, std::path::PathBuf)>,
    /// A SPICE agent port (virtio-serial, slot 7) for the shared clipboard, reporting the
    /// guest's clipboard here.
    pub clipboard: Option<std::sync::mpsc::Sender<virtio::vdagent::ClipboardEvent>>,
    /// A TPM 2.0 (CRB interface), for UEFI guests: Windows 11 requires one.
    pub tpm: bool,
}

/// Whether a disk holds a system: its first sector ends with the boot signature (MBR, and
/// the protective MBR of GPT disks). A new, empty disk does not.
fn bootable(media: &mut Media) -> bool {
    let Media::Disk(disk) = media else {
        return false;
    };
    let mut sector = [0u8; 512];
    disk.read_at(0, &mut sector).is_ok() && sector[510..] == [0x55, 0xAA]
}

/// Firmware boot order. Automatic puts CD/DVD drives first, so an installer starts on an
/// empty disk, and disks first once one holds a system, so an installed system starts even
/// with its installer disc still in the drive. Paths are SeaBIOS's: an IDE drive by channel
/// and unit, an AHCI one by port.
fn boot_order(drives: &mut [(usize, usize, Media)], storage: StorageController, order: BootOrder) -> Vec<u8> {
    let installed = match order {
        BootOrder::Automatic => drives.iter_mut().any(|(_, _, media)| bootable(media)),
        BootOrder::CdromFirst => false,
        BootOrder::DiskFirst => true,
    };
    let cdroms = drives
        .iter()
        .filter(|(_, _, media)| matches!(media, Media::Cdrom(_)));
    let disks = drives
        .iter()
        .filter(|(_, _, media)| matches!(media, Media::Disk(_)));
    let order: Vec<_> = if installed { disks.chain(cdroms).collect() } else { cdroms.chain(disks).collect() };
    order
        .into_iter()
        .map(|&(channel, unit, _)| match storage {
            StorageController::Ide => format!("/pci@i0cf8/*@1,1/drive@{channel}/disk@{unit}"),
            StorageController::Ahci => format!(
                "/pci@i0cf8/*@{:x}/drive@{:x}/disk@0",
                ahci::SLOT,
                ahci::port(channel, unit)
            ),
        })
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes()
}

/// The chips every PC firmware expects on an i440FX board, a graphics card in slot 2,
/// and the IDE drives of `config`.
pub fn install_pc(vm: &mut Vm, config: PcConfig) -> Result<Pc> {
    let PcConfig {
        console,
        video_bios,
        mut drives,
        storage,
        resolution,
        graphics,
        virgl,
        serial,
        network,
        mac,
        cable_disconnected,
        port_forwards,
        boot_order: order,
        pointing,
        sound,
        shared_folder,
        clipboard,
        tpm,
    } = config;
    let memory = vm.memory_size();
    let split = vm.memory_split();
    let dma = vm.dma();
    let doorbell = vm.doorbell();
    let power = Power::default();
    let processors = vm.processor_count();
    let interrupter = vm.interrupter();
    let bus = &mut vm.bus;
    bus.attach_ports(DebugCon::PORT..=DebugCon::PORT, DebugCon::new(console));
    bus.attach_ports(0x70..=0x71, Cmos::new(split, processors));
    bus.attach_ports(0x92..=0x92, Port92::new(power.clone()));
    bus.attach_ports(
        ResetControl::PORT..=ResetControl::PORT,
        ResetControl::new(power.clone()),
    );
    let (pic_device, pic) = Shared::new(Pic::new());
    let pic_id = bus.add(pic_device);
    bus.map_ports(pic_id, 0x20..=0x21);
    bus.map_ports(pic_id, 0xA0..=0xA1);
    bus.map_ports(pic_id, 0x4D0..=0x4D1);
    let (pit_device, pit) = Shared::new(Pit::new());
    let pit_id = bus.add(pit_device);
    bus.map_ports(pit_id, 0x40..=0x43);
    bus.map_ports(pit_id, 0x61..=0x61);

    // The local APICs are Hyper-V's; the I/O APIC sends them messages.
    let (ioapic_device, ioapic) = Shared::new(IoApic::to_processors(interrupter));
    let ioapic_id = bus.add(ioapic_device);
    bus.map_mmio(ioapic_id, ioapic::BASE..ioapic::BASE + ioapic::SIZE);
    let interrupts = Interrupts::new(pic.clone(), ioapic);
    let (hpet_device, hpet) = Shared::new(hpet::Hpet::new(Some(interrupts.clone())));
    let hpet_id = bus.add(hpet_device);
    bus.map_mmio(hpet_id, hpet::BASE..hpet::BASE + hpet::SIZE);
    if tpm {
        let tpm_id = bus.add(tpm::TpmCrb::default());
        bus.map_mmio(tpm_id, tpm::BASE..tpm::BASE + tpm::SIZE);
    }

    let order = boot_order(&mut drives, storage, order);
    let mut ide = Ide::new(Some(interrupts.clone())).with_dma(dma.clone());
    let mut ahci = (storage == StorageController::Ahci)
        .then(|| ahci::Ahci::new(dma.clone(), Some(interrupts.clone())));
    for (channel, unit, media) in drives {
        match &mut ahci {
            Some(ahci) => ahci.attach(ahci::port(channel, unit), media),
            None => ide.attach(channel, unit, media),
        }
    }
    let ahci = ahci.map(|ahci| Arc::new(Mutex::new(ahci)));
    let (ide_device, ide) = Shared::new(ide);
    let ide_id = bus.add(ide_device);
    for (base, control, _) in [ide::PRIMARY, ide::SECONDARY] {
        bus.map_ports(ide_id, base..=base + 7);
        bus.map_ports(ide_id, control..=control);
    }

    let maps = MapRequests::default();
    let mut pci_bus = PciBus::i440fx(maps.clone());
    pci_bus.add(Ide::function(ide.clone()));
    let resolution = resolution.unwrap_or(display::DEFAULT_RESOLUTION);
    let (display, screen, gpu) = match graphics {
        Graphics::Bochs => {
            let (display, screen) = BochsDisplay::function(2, video_bios, resolution)?;
            (display, screen, None)
        }
        Graphics::VirtioGpu => {
            let (display, screen, gpu) =
                virtio::gpu::virtio_vga(2, video_bios, resolution, virgl, dma.clone(), interrupts.clone(), doorbell.clone())?;
            (display, screen, Some(gpu))
        }
        Graphics::StandardVga => {
            let (display, vga, screen) = vga::StdVga::function(2, video_bios, resolution, maps.clone())?;
            let vga_id = bus.add(Shared(vga));
            bus.map_ports(vga_id, vga::PORTS);
            bus.map_ports(vga_id, vga::DISPI_PORTS);
            bus.map_mmio(vga_id, vga::WINDOW);
            (display, screen, None)
        }
    };
    pci_bus.add(display);
    // Without the controller on the bus the guest never drives the tablet, and the pointer
    // goes to the PS/2 mouse.
    let usb = Arc::new(Mutex::new(Uhci::new(dma.clone(), interrupts.clone())));
    if pointing == Pointing::UsbTablet {
        pci_bus.add(Uhci::function(usb.clone()));
    }
    if let Some(ahci) = &ahci {
        pci_bus.add(ahci::Ahci::function(ahci.clone()));
    }
    let network = network.then(|| {
        let inbox: Inbox = Arc::default();
        let (delivery, bell) = (inbox.clone(), doorbell.clone());
        let mac = mac.unwrap_or(DEFAULT_MAC);
        let to_network = crate::net::nat::spawn(mac, &port_forwards, move |frame| {
            delivery.lock().unwrap_or_else(|poison| poison.into_inner()).push_back(frame);
            bell.ring();
        });
        let card = e1000::E1000::new(mac, dma.clone(), interrupts.clone(), to_network).with_cable(!cable_disconnected);
        let card = Arc::new(Mutex::new(card));
        pci_bus.add(e1000::E1000::function(3, card.clone()));
        (inbox, card)
    });
    let sound = sound.map(|output| {
        let hda = hda::Hda::new(dma.clone(), interrupts.clone(), Some(output)).with_doorbell(doorbell.clone());
        let hda = Arc::new(Mutex::new(hda));
        pci_bus.add(hda::Hda::function(hda.clone()));
        hda
    });
    if let Some((tag, folder)) = shared_folder {
        let share = virtio::p9::P9::new(&tag, &folder)
            .map_err(|err| crate::Error::Config(format!("cannot share {}: {err}", folder.display())))?;
        let share = Arc::new(Mutex::new(virtio::Virtio::new(share, dma.clone(), interrupts.clone())));
        pci_bus.add(virtio::Virtio::function(6, 0x01_80_00, share));
    }
    let clipboard = clipboard.map(|events| {
        let console = virtio::console::Console::new(events);
        let console = Arc::new(Mutex::new(virtio::Virtio::new(console, dma.clone(), interrupts.clone())));
        pci_bus.add(virtio::Virtio::function(7, 0x07_80_00, console.clone()));
        virtio::console::Clipboard::new(console, doorbell.clone())
    });
    let pci = bus.add(pci_bus);
    // Ports no device claims go to the PCI bus: I/O BARs land wherever firmware puts them.
    bus.set_fallback_ports(pci);
    bus.map_ports(pci, pci::ADDRESS_PORT..=pci::ADDRESS_PORT);
    bus.map_ports(pci, pci::DATA_PORTS);
    // BARs live in the PCI window; their device memory is reached through the bus.
    bus.map_mmio(pci, pci::MEMORY_WINDOW);

    let (i8042_device, i8042) = Shared::new(I8042::new(interrupts.clone(), power.clone()));
    let i8042_id = bus.add(i8042_device);
    bus.map_ports(i8042_id, 0x60..=0x60);
    bus.map_ports(i8042_id, 0x64..=0x64);

    bus.attach_ports(
        serial::COM1..=serial::COM1 + 7,
        serial::Serial::new(serial.unwrap_or_default(), Some(interrupts.clone())),
    );
    let (pm_device, pm) =
        Shared::new(PowerManagement::new(power.clone()).with_interrupts(interrupts.clone()));
    bus.attach_ports(pm::BASE..=pm::BASE + 11, pm_device);


    let mut fw_cfg = FwCfg::new(memory, processors as u16);
    fw_cfg.add_file("etc/e820", e820(split));
    fw_cfg.add_file("bootorder", order);
    let tables = acpi::build(processors, tpm);
    fw_cfg.add_file(acpi::TABLES_FILE, tables.tables);
    fw_cfg.add_file(acpi::RSDP_FILE, tables.rsdp);
    fw_cfg.add_file(acpi::LOADER_FILE, tables.loader);
    bus.attach_ports(fw_cfg::SELECTOR_PORT..=fw_cfg::DATA_PORT, fw_cfg);

    let vmmouse = Arc::new(Mutex::new(VmMouse::default()));
    vm.set_platform(Platform {
        pic,
        pit,
        interrupts,
        power,
        maps,
        vmmouse: vmmouse.clone(),
        usb: usb.clone(),
        network,
        hpet,
        sound,
    });
    Ok(Pc {
        keyboard: Input {
            i8042,
            vmmouse,
            usb,
            doorbell: doorbell.clone(),
        },
        power_button: PowerButton { pm, doorbell },
        cdrom: Cdrom {
            controller: match ahci {
                Some(ahci) => Controller::Ahci(ahci),
                None => Controller::Ide(ide),
            },
        },
        screen,
        gpu,
        clipboard,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MemoryImage;

    fn drives(installed: bool) -> Vec<(usize, usize, Media)> {
        let mut sector = vec![0u8; 512];
        if installed {
            sector[510..].copy_from_slice(&[0x55, 0xAA]);
        }
        let disk = MemoryImage { data: sector, read_only: false };
        vec![(0, 0, Media::Disk(Box::new(disk))), (Cdrom::CHANNEL, Cdrom::UNIT, Media::Cdrom(None))]
    }

    /// The first path of the boot order: true when it is the disk.
    fn disk_first(installed: bool, order: BootOrder) -> bool {
        let order = boot_order(&mut drives(installed), StorageController::Ide, order);
        order.starts_with(b"/pci@i0cf8/*@1,1/drive@0/disk@0")
    }

    #[test]
    fn boot_order_follows_the_setting() {
        assert!(!disk_first(false, BootOrder::Automatic), "an empty disk boots the installer");
        assert!(disk_first(true, BootOrder::Automatic), "an installed disk boots first");
        assert!(!disk_first(true, BootOrder::CdromFirst));
        assert!(disk_first(false, BootOrder::DiskFirst));
    }
}
