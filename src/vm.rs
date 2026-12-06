//! Machines on disk, and the EngineVM process that runs each one.
//!
//! Each machine is a folder in the machine folder (`~/VirtualMachine VMs` unless changed in
//! Preferences) or one added from elsewhere: `machine.json` (its settings), `disk.qcow2`
//! (or a disk image anywhere), `vars.fd` (UEFI variables; `vars.qcow2` from earlier
//! versions), `machine.log`, `serial.log`, and `run.json` while it runs.

use std::fs;
use std::hash::{BuildHasher as _, Hasher as _};
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use virtualmachine_engine::firmware;
use virtualmachine_engine::qcow2::{self, Qcow2};
use virtualmachine_engine::storage;

use crate::settings::Settings;

#[cfg(windows)]
use std::os::windows::process::CommandExt as _;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// UEFI variables as earlier versions made them; still used when present.
const VARS_QCOW2: &str = "vars.qcow2";
const GIB: u64 = 1 << 30;
/// The MAC address machines made before the setting existed have: the engine's default.
pub const DEFAULT_MAC: &str = "52:54:00:12:34:56";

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
            description: String::new(),
            disk: default_disk(),
            disk_fixed: false,
            second_disk: None,
            second_disk_gb: 0,
            boot_order: BootOrder::Automatic,
            pointing: Pointing::UsbTablet,
            mac_address: Some(random_mac()),
            cable_connected: true,
            port_forwards: Vec::new(),
            serial: SerialPort::Disconnected,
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
    #[serde(default)]
    pub description: String,
    /// The first hard disk: a file of the machine's folder (made with the machine) or a
    /// disk image anywhere (qcow2 or raw), kept when the machine is deleted.
    #[serde(default = "default_disk")]
    pub disk: PathBuf,
    /// The disk was made with all its space reserved on the host.
    #[serde(default)]
    pub disk_fixed: bool,
    /// A second hard disk, as `disk`; one of the machine's folder is made at the next save.
    #[serde(default)]
    pub second_disk: Option<PathBuf>,
    #[serde(default)]
    pub second_disk_gb: u32,
    #[serde(default)]
    pub boot_order: BootOrder,
    #[serde(default)]
    pub pointing: Pointing,
    /// `52:54:00:12:34:56`; none is `DEFAULT_MAC`, as before the setting existed.
    #[serde(default)]
    pub mac_address: Option<String>,
    #[serde(default = "enabled")]
    pub cable_connected: bool,
    #[serde(default)]
    pub port_forwards: Vec<PortForward>,
    #[serde(default)]
    pub serial: SerialPort,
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

/// Which drives the firmware tries first, as VirtualBox's boot order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootOrder {
    /// The optical drive while the disk holds no system, the disk once it does.
    #[default]
    Automatic,
    OpticalFirst,
    DiskFirst,
}

impl BootOrder {
    pub const ALL: [BootOrder; 3] = [BootOrder::Automatic, BootOrder::OpticalFirst, BootOrder::DiskFirst];

    pub fn label(self) -> &'static str {
        match self {
            BootOrder::Automatic => "Automatic",
            BootOrder::OpticalFirst => "Optical, Hard disk",
            BootOrder::DiskFirst => "Hard disk, Optical",
        }
    }

    /// The machine window's `--boot` value.
    fn argument(self) -> &'static str {
        match self {
            BootOrder::Automatic => "auto",
            BootOrder::OpticalFirst => "cdrom",
            BootOrder::DiskFirst => "disk",
        }
    }
}

/// The guest's pointing device, as VirtualBox's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pointing {
    #[default]
    UsbTablet,
    Ps2Mouse,
}

impl Pointing {
    pub const ALL: [Pointing; 2] = [Pointing::UsbTablet, Pointing::Ps2Mouse];

    pub fn label(self) -> &'static str {
        match self {
            Pointing::UsbTablet => "USB tablet",
            Pointing::Ps2Mouse => "PS/2 mouse",
        }
    }

    fn argument(self) -> &'static str {
        match self {
            Pointing::UsbTablet => "tablet",
            Pointing::Ps2Mouse => "ps2",
        }
    }
}

/// What COM1 is connected to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerialPort {
    /// The port is there, its output goes nowhere.
    #[default]
    Disconnected,
    /// Its output goes to `serial.log` in the machine's folder.
    LogFile,
}

impl SerialPort {
    pub const ALL: [SerialPort; 2] = [SerialPort::Disconnected, SerialPort::LogFile];

    pub fn label(self) -> &'static str {
        match self {
            SerialPort::Disconnected => "Disconnected",
            SerialPort::LogFile => "Log to file",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Protocol {
    Tcp,
    Udp,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Tcp => "TCP",
            Protocol::Udp => "UDP",
        }
    }
}

/// A NAT port forwarding rule: what reaches the host's port goes to the guest's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForward {
    pub protocol: Protocol,
    /// 127.0.0.1 for this host only, 0.0.0.0 for every network.
    pub host_ip: Ipv4Addr,
    pub host_port: u16,
    pub guest_port: u16,
}

impl PortForward {
    /// The machine window's `--forward` value.
    fn argument(self) -> String {
        let protocol = match self.protocol {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        };
        format!("{protocol}:{}:{}:{}", self.host_ip, self.host_port, self.guest_port)
    }
}

fn enabled() -> bool {
    true
}

fn default_disk() -> PathBuf {
    "disk.qcow2".into()
}

/// A random locally administered MAC address in QEMU's range, `52:54:00:xx:xx:xx`.
pub fn random_mac() -> String {
    let random = std::collections::hash_map::RandomState::new().build_hasher().finish();
    let [a, b, c, ..] = random.to_le_bytes();
    format!("52:54:00:{a:02X}:{b:02X}:{c:02X}")
}

/// Whether `text` is a MAC address a network card can have: six bytes in hexadecimal
/// separated by colons or dashes (or not), not multicast.
pub fn valid_mac(text: &str) -> bool {
    let digits: String = text.chars().filter(|c| !matches!(c, ':' | '-')).collect();
    digits.len() == 12
        && digits.chars().all(|c| c.is_ascii_hexdigit())
        && u8::from_str_radix(&digits[..2], 16).is_ok_and(|first| first & 1 == 0)
}

/// The guest disk size of an image, qcow2 or raw.
pub fn image_size(path: &Path) -> io::Result<u64> {
    Ok(storage::open(path, true)?.len())
}

/// Makes an empty qcow2 disk of `gb`, all its space reserved when `fixed`.
fn create_disk(path: &Path, gb: u32, fixed: bool) -> io::Result<()> {
    let size = u64::from(gb) * GIB;
    if fixed { qcow2::create_preallocated(path, size) } else { qcow2::create(path, size) }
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

/// Where machines go unless Preferences say otherwise; `settings.json` stays here.
pub fn default_root() -> PathBuf {
    home().join("VirtualMachine VMs")
}

/// The machine folder: new machines go here, and the machines in it are listed.
pub fn root() -> PathBuf {
    Settings::load().machine_folder.unwrap_or_else(default_root)
}

/// A machine's id: its folder, which no other machine has.
pub fn id(dir: &Path) -> String {
    dir.display().to_string()
}

/// The folders of the machine folder, then the machines added from elsewhere.
pub fn machine_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(root())
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    for dir in Settings::load().machines {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Lists a machine kept outside the machine folder, from its `machine.json` or its folder,
/// as VirtualBox's Machine > Add. Returns its id.
pub fn add_existing(path: &Path) -> io::Result<String> {
    let dir = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
    let machine = Machine::load(dir)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("no machine in {}", dir.display())))?;
    if !machine_dirs().contains(&machine.dir) {
        let mut settings = Settings::load();
        settings.machines.push(machine.dir.clone());
        settings.save();
    }
    Ok(machine.id)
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
    let new = default_root();
    if old.is_dir()
        && !new.exists()
        && let Err(err) = fs::rename(&old, &new)
    {
        eprintln!("cannot move {} to {}: {err}", old.display(), new.display());
    }
}

/// Every machine, by name.
pub fn list() -> Vec<Machine> {
    let mut machines: Vec<_> = machine_dirs().iter().filter_map(|dir| Machine::load(dir)).collect();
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
            id: id(dir),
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
        let machine = Self { id: id(&dir), dir, config };
        let made = machine.make_disks().and_then(|()| machine.save());
        if let Err(err) = made {
            let _ = fs::remove_dir_all(&machine.dir);
            return Err(err);
        }
        Ok(machine)
    }

    /// Makes the disks of the machine's folder that do not exist yet; images elsewhere are
    /// the user's own.
    fn make_disks(&self) -> io::Result<()> {
        let config = &self.config;
        let second = config.second_disk.as_ref().map(|disk| (disk, config.second_disk_gb));
        for (disk, gb) in [(&config.disk, config.disk_gb)].into_iter().chain(second) {
            let path = self.dir.join(disk);
            if disk.is_relative() && !path.exists() {
                create_disk(&path, gb, config.disk_fixed)?;
            }
        }
        Ok(())
    }

    /// New settings; a bigger qcow2 disk grows, a disk never shrinks.
    pub fn update(&mut self, config: Config) -> io::Result<()> {
        if config.disk_gb > self.config.disk_gb && Qcow2::detect(&self.disk()) {
            Qcow2::open(&self.disk(), false)?.resize(u64::from(config.disk_gb) * GIB)?;
        }
        self.config = config;
        self.make_disks()?;
        self.save()
    }

    fn save(&self) -> io::Result<()> {
        let text = serde_json::to_string_pretty(&self.config)?;
        fs::write(self.dir.join("machine.json"), text)
    }

    /// Deletes the machine's folder; disk images elsewhere stay.
    pub fn delete(&self) -> io::Result<()> {
        fs::remove_dir_all(&self.dir)?;
        let mut settings = Settings::load();
        if settings.machines.contains(&self.dir) {
            settings.machines.retain(|dir| dir != &self.dir);
            settings.save();
        }
        Ok(())
    }

    pub fn disk(&self) -> PathBuf {
        self.dir.join(&self.config.disk)
    }

    pub fn second_disk(&self) -> Option<PathBuf> {
        self.config.second_disk.as_ref().map(|disk| self.dir.join(disk))
    }

    pub fn serial_log(&self) -> PathBuf {
        self.dir.join("serial.log")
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

    /// Bytes the disks take on the host; dynamic ones grow as the guest writes.
    pub fn disk_used(&self) -> u64 {
        std::iter::once(self.disk())
            .chain(self.second_disk())
            .map(|disk| fs::metadata(disk).map_or(0, |meta| meta.len()))
            .sum()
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
        if let Some(disk) = self.second_disk() {
            command.arg("--disk2").arg(disk);
        }
        if let Some(iso) = self.config.iso.as_deref().filter(|iso| iso.is_file()) {
            command.arg("--cdrom").arg(iso);
        }
        command.arg("--boot").arg(self.config.boot_order.argument());
        command.arg("--pointing").arg(self.config.pointing.argument());
        if self.config.serial == SerialPort::LogFile {
            command.arg("--serial").arg(self.serial_log());
        }
        if !self.config.network {
            command.arg("--no-network");
        }
        if let Some(mac) = &self.config.mac_address {
            command.arg("--mac").arg(mac);
        }
        if !self.config.cable_connected {
            command.arg("--cable-disconnected");
        }
        for forward in &self.config.port_forwards {
            command.arg("--forward").arg(forward.argument());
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

    /// Runs `action` on the disk, then on a qcow2 second disk and qcow2 UEFI variables
    /// (earlier versions snapshotted them) when taking a snapshot or when they hold `tag`.
    fn on_images(&self, tag: &str, taking: bool, action: fn(&mut Qcow2, &str) -> io::Result<()>) -> io::Result<()> {
        action(&mut Qcow2::open(&self.disk(), false)?, tag)?;
        for other in self.second_disk().into_iter().chain([self.dir.join(VARS_QCOW2)]) {
            if !Qcow2::detect(&other) {
                continue;
            }
            let mut image = Qcow2::open(&other, false)?;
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

    /// machine.json files from before the VirtualBox-like settings load with what those
    /// machines had: the folder's disk, the engine's MAC, a tablet, automatic boot order.
    #[test]
    fn older_settings_get_the_former_behaviour() {
        let json = r#"{"name":"Old","os":"Windows","memory_mb":8192,"cpus":4,"disk_gb":80,"iso":null,"uefi":true,
            "network":true,"audio":true,"resolution":[1920,1080],"refresh_hz":null,"graphics":"Bochs","storage":"Ahci",
            "shared_folder":null,"clipboard":"Bidirectional","acceleration_3d":false}"#;
        let config: Config = serde_json::from_str(json).unwrap();
        assert_eq!(config.disk, PathBuf::from("disk.qcow2"));
        assert!(!config.disk_fixed && config.second_disk.is_none() && config.description.is_empty());
        assert_eq!((config.boot_order, config.pointing, config.serial), (BootOrder::Automatic, Pointing::UsbTablet, SerialPort::Disconnected));
        assert_eq!(config.mac_address, None);
        assert!(config.cable_connected && config.port_forwards.is_empty());
        let mut changed = config.clone();
        changed.description = "Build box".into();
        changed.second_disk = Some("disk2.qcow2".into());
        changed.second_disk_gb = 20;
        changed.boot_order = BootOrder::DiskFirst;
        changed.pointing = Pointing::Ps2Mouse;
        changed.serial = SerialPort::LogFile;
        changed.mac_address = Some(random_mac());
        changed.cable_connected = false;
        changed.port_forwards = vec![PortForward { protocol: Protocol::Tcp, host_ip: Ipv4Addr::LOCALHOST, host_port: 2222, guest_port: 22 }];
        let text = serde_json::to_string(&changed).unwrap();
        assert_eq!(serde_json::from_str::<Config>(&text).unwrap(), changed);
        assert_eq!(changed.port_forwards[0].argument(), "tcp:127.0.0.1:2222:22");
    }

    #[test]
    fn mac_addresses() {
        let mac = random_mac();
        assert!(mac.starts_with("52:54:00:") && valid_mac(&mac), "{mac}");
        assert_ne!(random_mac(), random_mac());
        assert!(valid_mac("525400abcdef") && valid_mac(DEFAULT_MAC));
        assert!(!valid_mac("01:00:5E:00:00:01"), "multicast");
        assert!(!valid_mac("52:54:00:12:34") && !valid_mac("52:54:00:12:34:GG"));
    }

    /// New machines get their disks in their folder: fixed ones take their whole size at
    /// once; images from elsewhere are left alone.
    #[test]
    fn disks_are_made_in_the_machine_folder() {
        let dir = std::env::temp_dir().join(format!("virtualmachine-disks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut config = Os::Other.defaults();
        config.disk_gb = 1;
        config.disk_fixed = true;
        let mut machine = Machine { id: id(&dir), dir: dir.clone(), config };
        machine.make_disks().unwrap();
        assert!(fs::metadata(machine.disk()).unwrap().len() > GIB, "the fixed disk is reserved");
        assert_eq!(image_size(&machine.disk()).unwrap(), GIB);
        // A second disk added later, the existing one untouched.
        machine.config.disk_fixed = false;
        machine.config.second_disk = Some("disk2.qcow2".into());
        machine.config.second_disk_gb = 2;
        machine.make_disks().unwrap();
        assert!(fs::metadata(machine.disk()).unwrap().len() > GIB);
        let second = machine.second_disk().unwrap();
        assert!(fs::metadata(&second).unwrap().len() < 1 << 20, "the second disk is dynamic");
        assert_eq!(image_size(&second).unwrap(), 2 * GIB);
        assert_eq!(machine.disk_used(), fs::metadata(machine.disk()).unwrap().len() + fs::metadata(&second).unwrap().len());
        // An image from elsewhere that does not exist is not made.
        let mut outside = machine.clone();
        outside.config.second_disk = Some(dir.join("elsewhere").join("missing.qcow2"));
        outside.make_disks().unwrap();
        assert!(!dir.join("elsewhere").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn run_files_with_a_qmp_port_still_load() {
        let info: RunInfo = serde_json::from_str(r#"{"pid":42,"qmp_port":4444}"#).unwrap();
        assert_eq!(info.pid, 42);
    }
}
