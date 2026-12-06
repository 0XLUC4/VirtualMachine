//! Runs a machine on its own thread, and restarts it when the guest resets. The window reads
//! the current handles (screen, keyboard, power button, CD drive) from `Shared`; they change
//! at each power-on.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};

use virtualmachine_engine::devices::virtio::{console::Clipboard, gpu::Display, vdagent::ClipboardEvent};
use virtualmachine_engine::devices::{self, Cdrom, Graphics, Input, Media, PowerButton, Screen};
use virtualmachine_engine::net::nat::PortForward;
use virtualmachine_engine::storage::{self, Backend};
use virtualmachine_engine::{Canceller, Stop, Vm, firmware};

use crate::audio::Speaker;
use crate::clipboard;

/// The firmware a machine boots: SeaBIOS and its video BIOS for the bochs-display card, or
/// OVMF for UEFI machines.
pub struct Firmware {
    pub bios: Vec<u8>,
    pub video_bios: Vec<u8>,
    pub uefi: Option<Uefi>,
}

/// OVMF's code, and the empty variable store new machines start from.
pub struct Uefi {
    pub code: Vec<u8>,
    pub vars_template: Vec<u8>,
}

impl Firmware {
    /// From the firmware folder (see `firmware::path`), with the video BIOS of `graphics`.
    pub fn find(uefi: bool, graphics: Graphics) -> Result<Self, String> {
        let read = |name: &str| firmware::read(name).map_err(|err| err.to_string());
        let video_bios = match graphics {
            Graphics::StandardVga => firmware::VGA_BIOS,
            Graphics::Bochs | Graphics::VirtioGpu => firmware::VIDEO_BIOS,
        };
        Ok(Self {
            bios: read(firmware::BIOS)?,
            video_bios: read(video_bios)?,
            uefi: match uefi {
                true => Some(Uefi {
                    code: read(firmware::UEFI_CODE)?,
                    vars_template: read(firmware::UEFI_VARS)?,
                }),
                false => None,
            },
        })
    }
}

/// The UEFI variable store at `path` (qcow2 or raw), made from the template when missing;
/// in memory, lost at power-off, when there is no path.
fn uefi_vars(uefi: &Uefi, path: Option<&Path>) -> Result<Box<dyn Backend>, String> {
    let Some(path) = path else {
        return Ok(Box::new(storage::MemoryImage {
            data: uefi.vars_template.clone(),
            read_only: false,
        }));
    };
    if !path.exists() {
        std::fs::write(path, &uefi.vars_template)
            .map_err(|err| format!("cannot create {}: {err}", path.display()))?;
    }
    open(path, false)
}

/// What does not change while the window is open: firmware, memory, disk.
pub struct Setup {
    pub firmware: Firmware,
    pub memory_mb: u64,
    pub cpus: u32,
    /// A disk image (qcow2 or raw), on the primary master.
    pub disk: Option<PathBuf>,
    /// A second disk image, on the primary slave (AHCI port 1).
    pub disk2: Option<PathBuf>,
    pub boot_order: devices::BootOrder,
    /// A network card behind NAT.
    pub network: bool,
    pub mac: Option<[u8; 6]>,
    pub cable_connected: bool,
    pub port_forwards: Vec<PortForward>,
    pub pointing: devices::Pointing,
    /// A file COM1 writes to, made empty at each power-on.
    pub serial: Option<PathBuf>,
    /// Where a UEFI machine keeps its variables.
    pub uefi_vars: Option<PathBuf>,
    /// An HDA sound card playing to the host's speakers; no card when none.
    pub sound: Option<Speaker>,
    /// A host folder the guest mounts with 9P under `SHARE_TAG`.
    pub shared_folder: Option<PathBuf>,
    /// Where the guest's clipboard events go (the clipboard thread).
    pub clipboard: Sender<ClipboardEvent>,
    pub graphics: Graphics,
    /// What the drives hang on: AHCI, or IDE for systems without an AHCI driver.
    pub storage: devices::StorageController,
    /// 3D acceleration (virgl) on the virtio GPU, when virglrenderer starts.
    pub virgl: bool,
    /// Rung when the virtio GPU shows a new picture or pointer: the window redraws at once.
    pub frames: async_channel::Sender<()>,
}

/// The 9P mount tag of the shared folder.
pub const SHARE_TAG: &str = "virtualmachine";

fn open(path: &Path, read_only: bool) -> Result<Box<dyn Backend>, String> {
    storage::open(path, read_only).map_err(|err| format!("cannot open {}: {err}", path.display()))
}

/// What the window sees of the machine, and the settings it may change.
#[derive(Default)]
pub struct State {
    pub screen: Option<Screen>,
    /// The virtio GPU, which shows instead of `screen` once the guest drives it.
    pub gpu: Option<Display>,
    pub keyboard: Option<Input>,
    power_button: Option<PowerButton>,
    cdrom_drive: Option<Cdrom>,
    canceller: Option<Canceller>,
    pub status: String,
    pub running: bool,
    /// The disc in the CD/DVD drive, kept across restarts.
    pub cdrom: Option<PathBuf>,
    /// The monitor's native resolution, applied at power-on.
    pub resolution: (u32, u32),
    /// The host's speakers, which the window mutes.
    pub speaker: Option<Speaker>,
    /// The guest's clipboard, while the machine runs, and which way it is shared.
    pub clipboard: Option<Clipboard>,
    pub clipboard_mode: clipboard::Mode,
    pub shared_folder: Option<PathBuf>,
    restart: bool,
    quit: bool,
}

impl State {
    pub fn paused(&self) -> bool {
        self.canceller.as_ref().is_some_and(Canceller::is_paused)
    }
}

#[derive(Clone, Default)]
pub struct Shared(Arc<Mutex<State>>);

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Like the reset button.
    pub fn restart(&self) {
        let mut state = self.lock();
        state.restart = true;
        if let Some(canceller) = &state.canceller {
            canceller.resume();
            canceller.cancel();
        }
    }

    /// Like pulling the plug.
    pub fn power_off(&self) {
        let mut state = self.lock();
        state.quit = true;
        if let Some(canceller) = &state.canceller {
            canceller.cancel();
        }
    }

    /// Like pressing the power button: the guest shuts down by itself. False when it does
    /// not listen.
    pub fn acpi_shutdown(&self) -> bool {
        let button = self.lock().power_button.clone();
        button.is_some_and(|button| button.press())
    }

    pub fn set_paused(&self, paused: bool) {
        let state = self.lock();
        if let Some(canceller) = &state.canceller {
            if paused {
                canceller.pause();
            } else {
                canceller.resume();
            }
        }
    }

    /// Puts `path` in the CD/DVD drive, or empties it with none.
    pub fn change_disc(&self, path: Option<PathBuf>) -> Result<(), String> {
        let disc = match &path {
            Some(path) => Some(open(path, true)?),
            None => None,
        };
        let mut state = self.lock();
        if let Some(drive) = &state.cdrom_drive {
            drive.change(disc);
        }
        state.cdrom = path;
        Ok(())
    }
}

pub fn spawn(setup: Setup, cdrom: Option<PathBuf>, resolution: (u32, u32)) -> Shared {
    let shared = Shared::default();
    {
        let mut state = shared.lock();
        state.cdrom = cdrom;
        state.resolution = resolution;
        state.speaker = setup.sound.clone();
    }
    let worker = shared.clone();
    std::thread::Builder::new()
        .name("virtualmachine-machine".into())
        .spawn(move || run(&setup, &worker))
        .expect("the machine thread starts");
    shared
}

fn run(setup: &Setup, shared: &Shared) {
    loop {
        let stop = boot(setup, shared);
        let mut state = shared.lock();
        state.running = false;
        state.canceller = None;
        state.power_button = None;
        state.cdrom_drive = None;
        state.clipboard = None;
        let restart = std::mem::take(&mut state.restart);
        state.status = match &stop {
            _ if state.quit => "Powered off".into(),
            Ok(Stop::Reset | Stop::Crashed) => "Restarting".into(),
            Ok(Stop::Cancelled) if restart => "Restarting".into(),
            Ok(Stop::PowerOff) => "The guest shut down".into(),
            Ok(Stop::Halted) => "The guest halted".into(),
            Ok(Stop::Cancelled) => "Stopped".into(),
            Err(err) => format!("Error: {err}"),
        };
        let again = !state.quit && (restart || matches!(stop, Ok(Stop::Reset | Stop::Crashed)));
        if !again {
            return;
        }
        // The old GPU's 3D renderer ends with it: virglrenderer runs once per process.
        state.gpu = None;
    }
}

/// One power-on: builds the machine, publishes its handles, runs it to its stop. The
/// machine is dropped before the next one is built: a process holds one at a time.
fn boot(setup: &Setup, shared: &Shared) -> Result<Stop, String> {
    let (cdrom, resolution) = {
        let state = shared.lock();
        (state.cdrom.clone(), state.resolution)
    };
    let mut drives = Vec::new();
    if let Some(disk) = &setup.disk {
        drives.push((0, 0, Media::Disk(open(disk, false)?)));
    }
    if let Some(disk) = &setup.disk2 {
        drives.push((0, 1, Media::Disk(open(disk, false)?)));
    }
    let disc = match &cdrom {
        Some(iso) => Some(open(iso, true)?),
        None => None,
    };
    drives.push((Cdrom::CHANNEL, Cdrom::UNIT, Media::Cdrom(disc)));
    let firmware = &setup.firmware;
    let mut vm = Vm::new(setup.memory_mb, setup.cpus).map_err(|err| err.to_string())?;
    let config = devices::PcConfig {
        video_bios: Some(firmware.video_bios.clone()),
        drives,
        resolution: Some(resolution),
        network: setup.network,
        mac: setup.mac,
        cable_disconnected: !setup.cable_connected,
        port_forwards: setup.port_forwards.clone(),
        boot_order: setup.boot_order,
        pointing: setup.pointing,
        serial: match &setup.serial {
            Some(path) => Some(
                devices::Console::to_file(path).map_err(|err| format!("cannot create {}: {err}", path.display()))?,
            ),
            None => None,
        },
        sound: setup.sound.clone().map(|speaker| Box::new(speaker) as Box<dyn devices::hda::AudioOut>),
        shared_folder: setup.shared_folder.clone().map(|folder| (SHARE_TAG.to_owned(), folder)),
        clipboard: Some(setup.clipboard.clone()),
        // UEFI machines get what Windows 11 asks for: a TPM.
        tpm: firmware.uefi.is_some(),
        storage: setup.storage,
        graphics: setup.graphics,
        virgl: setup.virgl,
        ..Default::default()
    };
    let pc = devices::install_pc(&mut vm, config).map_err(|err| err.to_string())?;
    if let Some(gpu) = &pc.gpu {
        // The machine's log tells whether the guest renders on the host's GPU.
        match gpu.acceleration() {
            Some(Ok(())) => eprintln!("virtualmachine: 3D acceleration on (virglrenderer)"),
            Some(Err(err)) => eprintln!("virtualmachine: 3D acceleration off: {err}"),
            None => {}
        }
        let frames = setup.frames.clone();
        // A full channel already holds a wake-up: the window reads the latest picture.
        gpu.on_change(move || {
            let _ = frames.try_send(());
        });
    }
    match &firmware.uefi {
        Some(uefi) => {
            let vars = uefi_vars(uefi, setup.uefi_vars.as_deref())?;
            vm.load_uefi(&uefi.code, vars)
        }
        None => vm.load_bios(&firmware.bios),
    }
    .map_err(|err| err.to_string())?;
    {
        let mut state = shared.lock();
        if state.quit {
            return Ok(Stop::Cancelled);
        }
        state.screen = Some(pc.screen);
        state.gpu = pc.gpu;
        state.keyboard = Some(pc.keyboard);
        state.power_button = Some(pc.power_button);
        state.cdrom_drive = Some(pc.cdrom);
        state.clipboard = pc.clipboard;
        state.canceller = Some(vm.canceller());
        state.running = true;
        state.status = "Running".into();
    }
    vm.run().map_err(|err| err.to_string())
}
