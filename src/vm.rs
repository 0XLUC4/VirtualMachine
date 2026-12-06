//! Machines on disk, and the EngineVM process that runs each one.
//!
//! Each machine is a folder under `~/VirtualMachine VMs`: `machine.json` (its settings),
//! `disk.qcow2`, `vars.fd` (UEFI variables; `vars.qcow2` from earlier versions), `machine.log`,
//! and `run.json` while it runs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use virtualmachine_engine::firmware;
use virtualmachine_engine::qcow2::{self, Qcow2};

#[cfg(windows)]
use std::os::windows::process::CommandExt as _;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// UEFI variables as earlier versions made them; still used when present.
const VARS_QCOW2: &str = "vars.qcow2";
const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Os {
    Linux,
    Windows,
    Other,
    /// DOS, old Windows, TempleOS and other hobby systems: standard VGA and IDE.
    Legacy,
}

impl Os {
    pub const ALL: [Os; 4] = [Os::Linux, Os::Windows, Os::Other, Os::Legacy];

    pub fn label(self) -> &'static str {
        match self {
            Os::Linux => "Linux",
            Os::Windows => "Windows",
            Os::Other => "Other",
            Os::Legacy => "Legacy",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Os::Linux => "app/square-terminal.svg",
            Os::Windows => "app/app-window.svg",
            Os::Other => "app/box.svg",
            Os::Legacy => "app/cpu.svg",
        }
    }

    /// Settings a new machine of this kind starts with.
    pub fn defaults(self) -> Config {
        let (memory_mb, cpus, disk_gb, uefi) = match self {
            Os::Linux => (4096, 2, 32, false),
            Os::Windows => (8192, 4, 80, true),
            Os::Other => (2048, 2, 16, false),
            // 2 GB: the largest FAT16 disk DOS formats.
            Os::Legacy => (1024, 1, 2, false),
        };
        let legacy = self == Os::Legacy;
        Config {
            name: String::new(),
            os: self,
            memory_mb,
            cpus,
            disk_gb,
            iso: None,
            uefi,
            network: true,
            audio: true,
            resolution: None,
            refresh_hz: None,
            graphics: legacy.then_some(Graphics::StandardVga),
            storage: if legacy { Storage::Ide } else { Storage::Ahci },
            shared_folder: None,
            clipboard: Clipboard::Bidirectional,
            acceleration_3d: !legacy,
        }
    }

    /// The system an installer ISO holds, from its file name.
    pub fn guess(file_name: &str) -> Self {
        const LINUX: [&str; 16] = [
            "linux", "ubuntu", "debian", "fedora", "arch", "mint", "manjaro", "opensuse", "alpine",
            "kali", "centos", "rocky", "alma", "nixos", "pop-os", "endeavour",
        ];
        const LEGACY: [&str; 9] =
            ["templeos", "freedos", "msdos", "ms-dos", "kolibri", "menuet", "win95", "win98", "winme"];
        let name = file_name.to_lowercase();
        if LEGACY.iter().any(|system| name.contains(system)) {
            Os::Legacy
        } else if name.starts_with("win") || name.contains("windows") {
            Os::Windows
        } else if LINUX.iter().any(|distro| name.contains(distro)) {
            Os::Linux
        } else {
            Os::Other
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub name: String,
    pub os: Os,
    pub memory_mb: u32,
    pub cpus: u32,
    pub disk_gb: u32,
    pub iso: Option<PathBuf>,
    pub uefi: bool,
    /// A network adapter, behind NAT.
    #[serde(default = "enabled")]
    pub network: bool,
    /// A sound card (Intel HD Audio) playing to the host's default output.
    #[serde(default = "enabled")]
    pub audio: bool,
    /// The screen's native resolution.
    #[serde(default)]
    pub resolution: Option<(u32, u32)>,
    /// The refresh rate the guest's monitor offers, in Hz; none follows the host's monitor.
    #[serde(default)]
    pub refresh_hz: Option<u32>,
    /// The graphics card; none picks the system's usual one.
    #[serde(default)]
    pub graphics: Option<Graphics>,
    /// What the disk and CD/DVD drive hang on.
    #[serde(default)]
    pub storage: Storage,
    /// A host folder the guest mounts with 9P.
    #[serde(default)]
    pub shared_folder: Option<PathBuf>,
    /// Which way the clipboard is shared.
    #[serde(default)]
    pub clipboard: Clipboard,
    /// OpenGL on the host's GPU through virglrenderer, with VirtIO-GPU.
    #[serde(default = "enabled")]
    pub acceleration_3d: bool,
}

impl Config {
    /// The graphics card the machine gets: VirtIO-GPU for Linux unless chosen otherwise.
    pub fn graphics(&self) -> Graphics {
        self.graphics.unwrap_or(match self.os {
            Os::Linux => Graphics::VirtioGpu,
            Os::Windows | Os::Other => Graphics::Bochs,
            Os::Legacy => Graphics::StandardVga,
        })
    }
}

/// The graphics card, as VirtualBox's "Graphics Controller" setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Graphics {
    /// A virtio GPU next to bochs-display: hardware cursor, the guest display follows the
    /// window. Linux drives it with no extra driver.
    VirtioGpu,
    /// bochs-display alone: a plain framebuffer, for systems without a virtio GPU driver.
    Bochs,
    /// A standard VGA card (QEMU's `-vga std`): VGA text and graphics modes, for DOS, old and
    /// hobby systems, plus the Bochs VBE modes.
    StandardVga,
}

impl Graphics {
    pub const ALL: [Graphics; 3] = [Graphics::VirtioGpu, Graphics::Bochs, Graphics::StandardVga];

    pub fn label(self) -> &'static str {
        match self {
            Graphics::VirtioGpu => "VirtIO-GPU",
            Graphics::Bochs => "Bochs",
            Graphics::StandardVga => "Standard VGA",
        }
    }

    /// The machine window's `--graphics` value.
    fn argument(self) -> &'static str {
        match self {
            Graphics::VirtioGpu => "virtio-gpu",
            Graphics::Bochs => "bochs",
            Graphics::StandardVga => "vga",
        }
    }
}

/// The storage controller, as VirtualBox's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Storage {
    /// AHCI: OVMF reads discs from it by DMA (its IDE driver reads them a word per exit), and
    /// it costs fewer exits than IDE under SeaBIOS and Linux too.
    #[default]
    Ahci,
    /// IDE, for systems without an AHCI driver (DOS, old Windows, TempleOS).
    Ide,
}

impl Storage {
    pub const ALL: [Storage; 2] = [Storage::Ahci, Storage::Ide];

    pub fn label(self) -> &'static str {
        match self {
            Storage::Ahci => "AHCI (SATA)",
            Storage::Ide => "IDE (PATA)",
        }
    }

    /// The machine window's `--storage` value.
    fn argument(self) -> &'static str {
        match self {
            Storage::Ahci => "ahci",
            Storage::Ide => "ide",
        }
    }
}

/// Which way the shared clipboard goes, as VirtualBox's setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Clipboard {
    #[default]
    Disabled,
    HostToGuest,
    GuestToHost,
    Bidirectional,
}

impl Clipboard {
    pub const ALL: [Clipboard; 4] = [
        Clipboard::Disabled,
        Clipboard::HostToGuest,
        Clipboard::GuestToHost,
        Clipboard::Bidirectional,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Clipboard::Disabled => "Disabled",
            Clipboard::HostToGuest => "Host to guest",
            Clipboard::GuestToHost => "Guest to host",
            Clipboard::Bidirectional => "Bidirectional",
        }
    }

    /// The machine window's `--clipboard` value.
    fn argument(self) -> &'static str {
        match self {
            Clipboard::Disabled => "disabled",
            Clipboard::HostToGuest => "host-to-guest",
            Clipboard::GuestToHost => "guest-to-host",
            Clipboard::Bidirectional => "bidirectional",
        }
    }
}

fn enabled() -> bool {
    true
}

/// The process running a machine. Files from earlier versions also hold a QMP port, ignored.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct RunInfo {
    pub pid: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub tag: String,
    /// When it was taken, in the host's time zone.
    pub date: String,
}

#[derive(Clone)]
pub struct Machine {
    /// Its folder name, unique.
    pub id: String,
    pub dir: PathBuf,
    pub config: Config,
}

pub fn root() -> PathBuf {
    home().join("VirtualMachine VMs")
}

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Moves machines from the folder of the app's former name, once.
pub fn migrate_root() {
    let old = home().join("GodVM VMs");
    let new = root();
    if old.is_dir()
        && !new.exists()
        && let Err(err) = fs::rename(&old, &new)
    {
        eprintln!("cannot move {} to {}: {err}", old.display(), new.display());
    }
}

/// Every machine, by name.
pub fn list() -> Vec<Machine> {
    let Ok(entries) = fs::read_dir(root()) else {
        return Vec::new();
    };
    let mut machines: Vec<_> = entries
        .flatten()
        .filter_map(|entry| Machine::load(&entry.path()))
        .collect();
    machines.sort_by_key(|machine| machine.config.name.to_lowercase());
    machines
}

/// Whether OVMF and its variable template are in the firmware folder.
pub fn uefi_available() -> bool {
    firmware::path(firmware::UEFI_CODE).is_some() && firmware::path(firmware::UEFI_VARS).is_some()
}

/// Whether virglrenderer is in the firmware folder, for 3D acceleration.
pub fn acceleration_3d_available() -> bool {
    firmware::path(firmware::VIRGL).is_some()
}

/// A folder name from a machine name.
fn slug(name: &str) -> String {
    let slug: String = name
        .trim()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    if slug.trim_matches('-').is_empty() { "machine".to_owned() } else { slug }
}

/// `taken` (seconds since the epoch) in the host's time zone.
fn local_date(taken: u64) -> String {
    i64::try_from(taken)
        .ok()
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        .map(|date| date.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

impl Machine {
    fn load(dir: &Path) -> Option<Self> {
        let text = fs::read_to_string(dir.join("machine.json")).ok()?;
        Some(Self {
            id: dir.file_name()?.to_string_lossy().into_owned(),
            dir: dir.to_path_buf(),
            config: serde_json::from_str(&text).ok()?,
        })
    }

    /// Makes the folder, the disk and the settings; nothing is left behind on failure.
    pub fn create(config: Config) -> io::Result<Self> {
        let root = root();
        fs::create_dir_all(&root)?;
        let base = slug(&config.name);
        let dir = (0..)
            .map(|n| if n == 0 { root.join(&base) } else { root.join(format!("{base}-{n}")) })
            .find(|dir| !dir.exists())
            .expect("some folder name is free");
        fs::create_dir(&dir)?;
        let machine = Self {
            id: dir.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            dir,
            config,
        };
        let made = qcow2::create(&machine.disk(), u64::from(machine.config.disk_gb) * GIB).and_then(|()| machine.save());
        if let Err(err) = made {
            let _ = fs::remove_dir_all(&machine.dir);
            return Err(err);
        }
        Ok(machine)
    }

    /// New settings; a bigger disk grows, a disk never shrinks.
    pub fn update(&mut self, config: Config) -> io::Result<()> {
        if config.disk_gb > self.config.disk_gb {
            Qcow2::open(&self.disk(), false)?.resize(u64::from(config.disk_gb) * GIB)?;
        }
        self.config = config;
        self.save()
    }

    fn save(&self) -> io::Result<()> {
        let text = serde_json::to_string_pretty(&self.config)?;
        fs::write(self.dir.join("machine.json"), text)
    }

    pub fn delete(&self) -> io::Result<()> {
        fs::remove_dir_all(&self.dir)
    }

    pub fn disk(&self) -> PathBuf {
        self.dir.join("disk.qcow2")
    }

    /// The UEFI variables: a raw copy of OVMF's template the machine makes at its first start.
    fn vars(&self) -> PathBuf {
        let old = self.dir.join(VARS_QCOW2);
        if old.exists() { old } else { self.dir.join("vars.fd") }
    }

    pub fn log(&self) -> PathBuf {
        self.dir.join("machine.log")
    }

    pub fn run_file(&self) -> PathBuf {
        run_file(&self.dir)
    }

    pub fn run_info(&self) -> Option<RunInfo> {
        run_info(&self.dir)
    }

    /// Bytes the disk takes on the host; it grows as the guest writes.
    pub fn disk_used(&self) -> u64 {
        fs::metadata(self.disk()).map(|meta| meta.len()).unwrap_or(0)
    }

    /// Starts the machine detached, as its own window: this program again, with the
    /// machine's disk, memory and installer. It outlives the manager.
    pub fn start(&self) -> io::Result<RunInfo> {
        if !cfg!(windows) {
            return Err(io::Error::other(
                "machines run on Windows only for now (EngineVM needs the Windows Hypervisor Platform)",
            ));
        }
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--machine")
            .arg("--name")
            .arg(&self.config.name)
            .arg("--memory")
            .arg(self.config.memory_mb.to_string())
            .arg("--cpus")
            .arg(self.config.cpus.to_string())
            .arg("--disk")
            .arg(self.disk())
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(self.log())?);
        if let Some(iso) = self.config.iso.as_deref().filter(|iso| iso.is_file()) {
            command.arg("--cdrom").arg(iso);
        }
        if !self.config.network {
            command.arg("--no-network");
        }
        if !self.config.audio {
            command.arg("--no-audio");
        }
        if self.config.uefi {
            command.arg("--uefi").arg("--vars").arg(self.vars());
        }
        if let Some(hz) = self.config.refresh_hz {
            command.arg("--refresh").arg(hz.to_string());
        }
        if let Some((width, height)) = self.config.resolution {
            command.arg("--resolution").arg(format!("{width}x{height}"));
        }
        if let Some(folder) = self.config.shared_folder.as_deref().filter(|folder| folder.is_dir()) {
            command.arg("--share").arg(folder);
        }
        command.arg("--clipboard").arg(self.config.clipboard.argument());
        command.arg("--graphics").arg(self.config.graphics().argument());
        command.arg("--storage").arg(self.config.storage.argument());
        if self.config.graphics() == Graphics::VirtioGpu && self.config.acceleration_3d {
            command.arg("--3d");
        }
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn()?;
        let info = RunInfo { pid: child.id() };
        fs::write(self.run_file(), serde_json::to_string(&info)?)?;
        // Reaps it when it ends, so it never lingers as a zombie.
        std::thread::spawn(move || child.wait());
        Ok(info)
    }

    /// The last lines the machine printed.
    pub fn log_tail(&self, lines: usize) -> Vec<String> {
        let text = fs::read_to_string(self.log()).unwrap_or_default();
        let all: Vec<&str> = text.lines().collect();
        all[all.len().saturating_sub(lines)..]
            .iter()
            .map(|line| (*line).to_owned())
            .collect()
    }

    /// The disk's snapshots, oldest first. Reading is safe while the machine runs.
    pub fn snapshots(&self) -> io::Result<Vec<Snapshot>> {
        let snapshots = Qcow2::open(&self.disk(), true)?.snapshots()?;
        Ok(snapshots
            .into_iter()
            .map(|snapshot| Snapshot {
                tag: snapshot.name,
                date: local_date(snapshot.taken),
            })
            .collect())
    }

    /// Takes a disk snapshot; the machine must be off.
    pub fn take_snapshot(&self, tag: &str) -> io::Result<()> {
        self.on_images(tag, true, Qcow2::create_snapshot)
    }

    /// Puts the disks back as they were at `tag`; the machine must be off.
    pub fn restore_snapshot(&self, tag: &str) -> io::Result<()> {
        self.on_images(tag, false, Qcow2::apply_snapshot)
    }

    pub fn delete_snapshot(&self, tag: &str) -> io::Result<()> {
        self.on_images(tag, false, Qcow2::delete_snapshot)
    }

    /// Runs `action` on the disk, then on qcow2 UEFI variables (earlier versions snapshotted
    /// both) when taking a snapshot or when they hold `tag`.
    fn on_images(&self, tag: &str, taking: bool, action: fn(&mut Qcow2, &str) -> io::Result<()>) -> io::Result<()> {
        action(&mut Qcow2::open(&self.disk(), false)?, tag)?;
        let vars = self.dir.join(VARS_QCOW2);
        if Qcow2::detect(&vars) {
            let mut image = Qcow2::open(&vars, false)?;
            if taking || image.snapshots()?.iter().any(|snapshot| snapshot.name == tag) {
                action(&mut image, tag)?;
            }
        }
        Ok(())
    }
}

/// Ends the process running `machine`, at once.
pub fn stop_process(machine: &Machine) -> io::Result<()> {
    use sysinfo::{Pid, ProcessesToUpdate, System};
    let info = machine
        .run_info()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the machine is not running"))?;
    let pid = Pid::from_u32(info.pid);
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::Some(&[pid]));
    match system.process(pid) {
        Some(process) if process.kill() => Ok(()),
        _ => Err(io::Error::other("cannot stop the machine's process")),
    }
}

pub fn run_file(dir: &Path) -> PathBuf {
    dir.join("run.json")
}

pub fn run_info(dir: &Path) -> Option<RunInfo> {
    serde_json::from_str(&fs::read_to_string(run_file(dir)).ok()?).ok()
}

/// The host's main monitor refresh rate in Hz, when the system says.
#[cfg(windows)]
pub fn monitor_refresh_rate() -> Option<u32> {
    use windows_sys::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: a DEVMODEW with its size set; null means the main display.
    let found = unsafe { EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) };
    (found != 0 && mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency)
}

#[cfg(not(windows))]
pub fn monitor_refresh_rate() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guesses_os_from_iso() {
        assert_eq!(Os::guess("Win11_24H2_French_x64.iso"), Os::Windows);
        assert_eq!(Os::guess("ubuntu-24.04-desktop-amd64.iso"), Os::Linux);
        assert_eq!(Os::guess("freebsd-14.iso"), Os::Other);
        assert_eq!(Os::guess("TempleOS.ISO"), Os::Legacy);
    }

    #[test]
    fn legacy_systems_get_vga_and_ide() {
        let config = Os::Legacy.defaults();
        assert_eq!((config.graphics(), config.storage), (Graphics::StandardVga, Storage::Ide));
        assert!(!config.uefi && !config.acceleration_3d);
        assert_eq!(Os::Linux.defaults().storage, Storage::Ahci);
    }

    #[test]
    fn slugs_are_folder_names() {
        assert_eq!(slug("My VM: test"), "My-VM--test");
        assert_eq!(slug("  "), "machine");
    }

    /// Settings saved by earlier versions, with their engine choice, still load.
    #[test]
    fn loads_settings_with_an_engine() {
        for engine in ["Qemu", "GodVm", "Native"] {
            let json = format!(
                r#"{{"name":"Old","os":"Linux","memory_mb":2048,"cpus":2,"disk_gb":16,"iso":null,"uefi":false,"engine":"{engine}"}}"#
            );
            let config: Config = serde_json::from_str(&json).unwrap();
            assert_eq!(config.name, "Old");
            assert!(config.network && config.acceleration_3d);
            assert_eq!(config.storage, Storage::Ahci);
        }
    }

    #[test]
    fn run_files_with_a_qmp_port_still_load() {
        let info: RunInfo = serde_json::from_str(r#"{"pid":42,"qmp_port":4444}"#).unwrap();
        assert_eq!(info.pid, 42);
    }
}
