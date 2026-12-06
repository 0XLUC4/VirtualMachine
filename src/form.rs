//! Creating a machine, or changing the settings of a stopped one, as VirtualBox's settings:
//! sections on the left, sliders for memory, processors and disk.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::theme::{Palette, alpha};
use crate::ui::{button, icon, icon_button, memory_mb, primary_button, segment, segments, tooltip};
use crate::vm::{
    self, BootOrder, Clipboard, Config, Graphics, Machine, Os, Pointing, PortForward, Protocol, SerialPort, Storage,
};

const MAX_DISK_GB: u32 = 2048;
const GIB: u64 = 1 << 30;
const MIN_MEMORY_MB: u32 = 256;
/// Refresh rates offered besides following the host's monitor.
const REFRESH_RATES: [u32; 8] = [60, 75, 100, 120, 144, 165, 240, 360];
/// The display resolutions offered, as the machine window's View menu.
const RESOLUTIONS: [(u32, u32); 7] = [
    (1024, 768),
    (1280, 720),
    (1280, 800),
    (1366, 768),
    (1600, 900),
    (1920, 1080),
    (2560, 1440),
];

pub enum FormEvent {
    /// The id of the machine made or changed.
    Saved(String),
    Cancelled,
}

/// What the host offers, to keep settings in reach.
#[derive(Clone, Copy)]
pub struct Host {
    pub memory_mb: u32,
    pub cpus: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    General,
    System,
    Display,
    Storage,
    Network,
    Serial,
    Audio,
    SharedFolders,
}

impl Section {
    const ALL: [Section; 8] = [
        Section::General,
        Section::System,
        Section::Display,
        Section::Storage,
        Section::Network,
        Section::Serial,
        Section::Audio,
        Section::SharedFolders,
    ];

    fn label(self) -> &'static str {
        match self {
            Section::General => "General",
            Section::System => "System",
            Section::Display => "Display",
            Section::Storage => "Storage",
            Section::Network => "Network",
            Section::Serial => "Serial port",
            Section::Audio => "Audio",
            Section::SharedFolders => "Shared folders",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Section::General => "app/settings.svg",
            Section::System => "app/cpu.svg",
            Section::Display => "app/monitor.svg",
            Section::Storage => "app/hard-drive.svg",
            Section::Network => "app/network.svg",
            Section::Serial => "app/scroll-text.svg",
            Section::Audio => "app/volume-2.svg",
            Section::SharedFolders => "app/folder-open.svg",
        }
    }
}

/// A number set with a slider and a field, kept in step.
struct Amount {
    slider: Entity<SliderState>,
    field: Entity<InputState>,
}

/// Where a hard disk comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DiskSource {
    /// None: for the second disk only.
    None,
    /// A new qcow2 image in the machine's folder.
    New,
    /// A disk image anywhere, qcow2 or raw.
    Existing,
}

/// A port forwarding rule being edited.
struct ForwardRow {
    protocol: Protocol,
    host_ip: Entity<InputState>,
    host_port: Entity<InputState>,
    guest_port: Entity<InputState>,
}

pub struct VmForm {
    editing: Option<Machine>,
    /// Names of the other machines.
    taken: Vec<String>,
    host: Host,
    section: Section,
    os: Os,
    uefi: bool,
    network: bool,
    audio: bool,
    resolution: (u32, u32),
    /// None follows the host's monitor.
    refresh_hz: Option<u32>,
    graphics: Graphics,
    acceleration_3d: bool,
    storage: Storage,
    clipboard: Clipboard,
    boot_order: BootOrder,
    pointing: Pointing,
    serial: SerialPort,
    cable_connected: bool,
    /// The first disk of a new machine; an existing machine keeps its own.
    disk_source: DiskSource,
    disk_fixed: bool,
    second_source: DiskSource,
    forwards: Vec<ForwardRow>,
    name: Entity<InputState>,
    description: Entity<InputState>,
    iso: Entity<InputState>,
    shared_folder: Entity<InputState>,
    disk_image: Entity<InputState>,
    second_image: Entity<InputState>,
    mac: Entity<InputState>,
    memory: Amount,
    cpus: Amount,
    disk: Amount,
    second_disk: Amount,
    error: Option<SharedString>,
    saving: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<FormEvent> for VmForm {}

impl VmForm {
    pub fn new(
        editing: Option<Machine>,
        taken: Vec<String>,
        host: Host,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = editing
            .as_ref()
            .map_or_else(|| Os::Linux.defaults(), |machine| machine.config.clone());
        let iso = config.iso.as_ref().map(|path| path.display().to_string()).unwrap_or_default();
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Ubuntu 24.04").default_value(config.name.clone()));
        let iso = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Installer disc image (.iso), optional")
                .default_value(iso)
        });
        let folder = config.shared_folder.as_ref().map(|path| path.display().to_string()).unwrap_or_default();
        let shared_folder = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("A host folder, optional")
                .default_value(folder)
        });
        let description = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Optional")
                .default_value(config.description.clone())
        });
        let disk_image = cx.new(|cx| InputState::new(window, cx).placeholder("A disk image (.qcow2, .img)"));
        let second = editing.as_ref().and_then(Machine::second_disk);
        let second_text = second.as_ref().map(|path| path.display().to_string()).unwrap_or_default();
        let second_image = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("A disk image (.qcow2, .img)")
                .default_value(second_text)
        });
        let mac = config.mac_address.clone().unwrap_or_else(|| vm::DEFAULT_MAC.to_owned());
        let mac = cx.new(|cx| InputState::new(window, cx).default_value(mac));
        let forwards = config
            .port_forwards
            .iter()
            .map(|forward| Self::forward_row(Some(*forward), window, cx))
            .collect();
        let mut subscriptions = Vec::new();
        let min_disk = editing.as_ref().map_or(1, |machine| machine.config.disk_gb);
        let memory = Self::amount(
            config.memory_mb,
            (MIN_MEMORY_MB, host.memory_mb.max(MIN_MEMORY_MB)),
            256,
            window,
            cx,
            &mut subscriptions,
        );
        let cpus = Self::amount(config.cpus, (1, host.cpus.max(1)), 1, window, cx, &mut subscriptions);
        let disk = Self::amount(config.disk_gb, (min_disk, MAX_DISK_GB), 1, window, cx, &mut subscriptions);
        let second_disk = Self::amount(16, (1, MAX_DISK_GB), 1, window, cx, &mut subscriptions);
        name.update(cx, |state, cx| state.focus(window, cx));
        Self {
            editing,
            taken,
            host,
            section: Section::General,
            os: config.os,
            uefi: config.uefi,
            network: config.network,
            audio: config.audio,
            resolution: config.resolution.unwrap_or(RESOLUTIONS[0]),
            refresh_hz: config.refresh_hz,
            graphics: config.graphics(),
            acceleration_3d: config.acceleration_3d,
            storage: config.storage,
            clipboard: config.clipboard,
            boot_order: config.boot_order,
            pointing: config.pointing,
            serial: config.serial,
            cable_connected: config.cable_connected,
            disk_source: DiskSource::New,
            disk_fixed: config.disk_fixed,
            second_source: if second.is_some() { DiskSource::Existing } else { DiskSource::None },
            forwards,
            name,
            description,
            iso,
            shared_folder,
            disk_image,
            second_image,
            mac,
            memory,
            cpus,
            disk,
            second_disk,
            error: None,
            saving: false,
            _subscriptions: subscriptions,
        }
    }

    /// A slider over `range` and a field, each following the other.
    fn amount(
        value: u32,
        (min, max): (u32, u32),
        step: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
        subscriptions: &mut Vec<Subscription>,
    ) -> Amount {
        let value = value.clamp(min, max);
        let slider = cx.new(|_| {
            SliderState::new()
                .min(min as f32)
                .max(max as f32)
                .step(step as f32)
                .default_value(value as f32)
        });
        let field = cx.new(|cx| InputState::new(window, cx).default_value(value.to_string()));
        let target = field.clone();
        subscriptions.push(cx.subscribe_in(&slider, window, move |_, _, event: &SliderEvent, window, cx| {
            if let SliderEvent::Change(value) = event {
                let text = (value.end().round() as u32).to_string();
                target.update(cx, |state, cx| {
                    if state.value() != text.as_str() {
                        state.set_value(text, window, cx);
                    }
                });
            }
        }));
        let target = slider.clone();
        subscriptions.push(cx.subscribe_in(&field, window, move |_, field, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::Change)
                && let Ok(number) = field.read(cx).value().trim().parse::<u32>()
            {
                let number = number.clamp(min, max) as f32;
                target.update(cx, |state, cx| state.set_value(number, window, cx));
            }
        }));
        Amount { slider, field }
    }

    /// A rule's fields, from `forward` or empty for a new rule (TCP, this host only).
    fn forward_row(forward: Option<PortForward>, window: &mut Window, cx: &mut Context<Self>) -> ForwardRow {
        let text = |value: Option<String>, placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value.unwrap_or_default())
            })
        };
        let host_ip = forward.map_or(Ipv4Addr::LOCALHOST, |forward| forward.host_ip).to_string();
        ForwardRow {
            protocol: forward.map_or(Protocol::Tcp, |forward| forward.protocol),
            host_ip: text(Some(host_ip), "127.0.0.1", window, cx),
            host_port: text(forward.map(|forward| forward.host_port.to_string()), "8080", window, cx),
            guest_port: text(forward.map(|forward| forward.guest_port.to_string()), "80", window, cx),
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    fn set_text(field: &Entity<InputState>, text: String, window: &mut Window, cx: &mut Context<Self>) {
        field.update(cx, |state, cx| state.set_value(text, window, cx));
    }

    /// Both the field and its slider.
    fn set_amount(amount: &Amount, value: u32, window: &mut Window, cx: &mut Context<Self>) {
        Self::set_text(&amount.field, value.to_string(), window, cx);
        amount.slider.update(cx, |state, cx| state.set_value(value as f32, window, cx));
    }

    /// Choosing a system for a new machine brings its usual settings.
    fn pick_os(&mut self, os: Os, window: &mut Window, cx: &mut Context<Self>) {
        self.os = os;
        if self.editing.is_none() {
            let defaults = os.defaults();
            let memory = defaults.memory_mb.min(self.host.memory_mb / 2 / 1024 * 1024).max(1024);
            Self::set_amount(&self.memory, memory, window, cx);
            Self::set_amount(&self.cpus, defaults.cpus.min(self.host.cpus), window, cx);
            Self::set_amount(&self.disk, defaults.disk_gb, window, cx);
            self.uefi = defaults.uefi && vm::uefi_available();
            self.graphics = defaults.graphics();
            self.storage = defaults.storage;
            self.acceleration_3d = defaults.acceleration_3d;
        }
        cx.notify();
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |form, window, cx| form.set_iso(path, window, cx)).ok();
        })
        .detach();
    }

    /// Puts a file or folder the user picks into `field`.
    fn browse_into(&mut self, field: Entity<InputState>, files: bool, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files,
            directories: !files,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |_, window, cx| Self::set_text(&field, path.display().to_string(), window, cx))
                .ok();
        })
        .detach();
    }

    /// A new machine takes its system and name from the installer when they are not set.
    fn set_iso(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        Self::set_text(&self.iso, path.display().to_string(), window, cx);
        if self.editing.is_some() {
            return;
        }
        let file = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
        self.pick_os(Os::guess(&file), window, cx);
        if self.name.read(cx).value().trim().is_empty() {
            Self::set_text(&self.name, file, window, cx);
        }
    }

    fn number(amount: &Amount, what: &str, cx: &App) -> Result<u32, String> {
        let text = amount.field.read(cx).value();
        let value: u32 = text
            .trim()
            .parse()
            .map_err(|_| format!("{what}: \"{text}\" is not a whole number."))?;
        let slider = amount.slider.read(cx);
        let (min, max) = (slider.min_value() as u32, slider.max_value() as u32);
        if (min..=max).contains(&value) {
            Ok(value)
        } else {
            Err(format!("{what} must be between {min} and {max}."))
        }
    }

    fn validate(&self, cx: &App) -> Result<Config, String> {
        let name = self.name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return Err("Give the machine a name (General).".into());
        }
        if self.taken.iter().any(|taken| taken.eq_ignore_ascii_case(&name)) {
            return Err(format!("A machine is already named \"{name}\"."));
        }
        let iso = self.iso.read(cx).value().trim().trim_matches('"').to_owned();
        let iso = (!iso.is_empty()).then(|| PathBuf::from(iso));
        if let Some(path) = &iso
            && !path.is_file()
        {
            return Err(format!("No disc image at {} (Storage).", path.display()));
        }
        let folder = self.shared_folder.read(cx).value().trim().trim_matches('"').to_owned();
        let shared_folder = (!folder.is_empty()).then(|| PathBuf::from(folder));
        if let Some(path) = &shared_folder
            && !path.is_dir()
        {
            return Err(format!("No folder at {} (Shared folders).", path.display()));
        }
        let (disk, disk_gb, disk_fixed) = self.first_disk(cx)?;
        let (second_disk, second_disk_gb) = self.second_disk(cx)?;
        let mac = self.mac.read(cx).value().trim().to_uppercase();
        if !vm::valid_mac(&mac) {
            return Err(format!("\"{mac}\" is not a MAC address (Network)."));
        }
        let port_forwards = self.port_forwards(cx)?;
        Ok(Config {
            name,
            os: self.os,
            memory_mb: Self::number(&self.memory, "Memory", cx)?,
            cpus: Self::number(&self.cpus, "Processors", cx)?,
            disk_gb,
            iso,
            uefi: self.uefi,
            network: self.network,
            audio: self.audio,
            resolution: Some(self.resolution),
            refresh_hz: self.refresh_hz,
            graphics: Some(self.graphics),
            storage: self.storage,
            shared_folder,
            clipboard: self.clipboard,
            acceleration_3d: self.acceleration_3d,
            description: self.description.read(cx).value().trim().to_owned(),
            disk,
            disk_fixed,
            second_disk,
            second_disk_gb,
            boot_order: self.boot_order,
            pointing: self.pointing,
            mac_address: Some(mac),
            cable_connected: self.cable_connected,
            port_forwards,
            serial: self.serial,
        })
    }

    /// A disk image path typed in `field`, which must exist, and its size in GB.
    fn image(field: &Entity<InputState>, what: &str, cx: &App) -> Result<(PathBuf, u32), String> {
        let text = field.read(cx).value().trim().trim_matches('"').to_owned();
        let path = PathBuf::from(&text);
        if text.is_empty() || !path.is_file() {
            return Err(format!("Choose an existing disk image for the {what} (Storage)."));
        }
        let size = vm::image_size(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        Ok((path, u32::try_from(size.div_ceil(GIB)).unwrap_or(u32::MAX)))
    }

    /// The first disk: its path, size in GB and whether its space is reserved.
    fn first_disk(&self, cx: &App) -> Result<(PathBuf, u32, bool), String> {
        if let Some(machine) = &self.editing {
            let config = &machine.config;
            let gb = match self.disk_resizable() {
                true => Self::number(&self.disk, "Disk", cx)?,
                false => config.disk_gb,
            };
            return Ok((config.disk.clone(), gb, config.disk_fixed));
        }
        match self.disk_source {
            DiskSource::Existing => {
                let (path, gb) = Self::image(&self.disk_image, "hard disk", cx)?;
                Ok((path, gb, false))
            }
            DiskSource::New | DiskSource::None => {
                Ok(("disk.qcow2".into(), Self::number(&self.disk, "Disk", cx)?, self.disk_fixed))
            }
        }
    }

    /// Whether the machine's disk can grow here: a qcow2 image.
    fn disk_resizable(&self) -> bool {
        self.editing
            .as_ref()
            .is_none_or(|machine| virtualmachine_engine::qcow2::Qcow2::detect(&machine.disk()))
    }

    /// The second disk, kept as it was when unchanged; a new one gets the first free name.
    fn second_disk(&self, cx: &App) -> Result<(Option<PathBuf>, u32), String> {
        match self.second_source {
            DiskSource::None => Ok((None, 0)),
            DiskSource::New => {
                let dir = self.editing.as_ref().map(|machine| machine.dir.as_path());
                let name = (2..)
                    .map(|n| PathBuf::from(format!("disk{n}.qcow2")))
                    .find(|name| dir.is_none_or(|dir: &Path| !dir.join(name).exists()))
                    .unwrap_or_default();
                Ok((Some(name), Self::number(&self.second_disk, "Second disk", cx)?))
            }
            DiskSource::Existing => {
                let (path, gb) = Self::image(&self.second_image, "second hard disk", cx)?;
                let current = self.editing.as_ref().and_then(|machine| Some((machine.second_disk()?, &machine.config)));
                match current {
                    Some((current, config)) if current == path => Ok((config.second_disk.clone(), gb)),
                    _ => Ok((Some(path), gb)),
                }
            }
        }
    }

    fn port_forwards(&self, cx: &App) -> Result<Vec<PortForward>, String> {
        let mut forwards: Vec<PortForward> = Vec::new();
        for (index, row) in self.forwards.iter().enumerate() {
            let rule = index + 1;
            let text = |field: &Entity<InputState>| field.read(cx).value().trim().to_owned();
            let port = |field: &Entity<InputState>, what: &str| {
                text(field)
                    .parse::<u16>()
                    .ok()
                    .filter(|&port| port != 0)
                    .ok_or_else(|| format!("Port forwarding rule {rule}: the {what} port must be 1 to 65535 (Network)."))
            };
            let forward = PortForward {
                protocol: row.protocol,
                host_ip: text(&row.host_ip).parse().map_err(|_| {
                    format!("Port forwarding rule {rule}: the host IP must be an IPv4 address such as 127.0.0.1 (Network).")
                })?,
                host_port: port(&row.host_port, "host")?,
                guest_port: port(&row.guest_port, "guest")?,
            };
            if forwards
                .iter()
                .any(|other| other.protocol == forward.protocol && other.host_port == forward.host_port)
            {
                return Err(format!("Port forwarding rule {rule}: host port {} is used twice (Network).", forward.host_port));
            }
            forwards.push(forward);
        }
        Ok(forwards)
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let config = match self.validate(cx) {
            Ok(config) => config,
            Err(message) => {
                self.error = Some(message.into());
                cx.notify();
                return;
            }
        };
        self.saving = true;
        self.error = None;
        cx.notify();
        let editing = self.editing.clone();
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_spawn(async move {
                    match editing {
                        Some(mut machine) => machine.update(config).map(|()| machine.id),
                        None => Machine::create(config).map(|machine| machine.id),
                    }
                })
                .await;
            this.update(cx, |form, cx| {
                form.saving = false;
                match saved {
                    Ok(id) => cx.emit(FormEvent::Saved(id)),
                    Err(err) => form.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn field(label: &'static str, hint: Option<String>, control: impl IntoElement, p: &Palette) -> Div {
        v_flex()
            .gap_1p5()
            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(label))
            .child(control)
            .when_some(hint, |this, hint| this.child(div().text_xs().text_color(p.text_faint).child(hint)))
    }

    /// Segments for `options`, the chosen one lit; clicking one hands its value to `pick`.
    fn choice<T: Copy + PartialEq + 'static>(
        id: &'static str,
        options: &[(T, &'static str)],
        chosen: T,
        pick: fn(&mut Self, T),
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        segments(p).children(options.iter().enumerate().map(|(index, &(value, label))| {
            segment((id, index), label, chosen == value, p).on_click(cx.listener(move |form, _, _, cx| {
                pick(form, value);
                cx.notify();
            }))
        }))
    }

    /// A path field with a Browse button that fills it.
    fn path_field(&self, id: &'static str, field: &Entity<InputState>, files: bool, p: &Palette, cx: &mut Context<Self>) -> Div {
        let target = field.clone();
        h_flex().gap_2().child(div().flex_1().child(Input::new(field))).child(
            button(id, "app/folder-open.svg", "Browse", true, p)
                .on_click(cx.listener(move |form, _, window, cx| form.browse_into(target.clone(), files, window, cx))),
        )
    }

    /// A slider with its field and unit, and the scale's ends below.
    fn slider(amount: &Amount, unit: &'static str, ends: (String, String), p: &Palette) -> Div {
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_3()
                    .child(div().flex_1().child(Slider::new(&amount.slider)))
                    .child(div().w(px(84.0)).child(Input::new(&amount.field)))
                    .child(div().w(px(28.0)).text_sm().text_color(p.text_dim).child(unit)),
            )
            .child(
                h_flex()
                    .mr(px(124.0))
                    .justify_between()
                    .text_xs()
                    .text_color(p.text_faint)
                    .child(ends.0)
                    .child(ends.1),
            )
    }

    /// How much of the host the memory takes, as VirtualBox colors its slider: green is
    /// comfortable, amber tight, red starves the host.
    fn memory_gauge(&self, p: &Palette, cx: &App) -> Div {
        let value = self.memory.slider.read(cx).value().end();
        let share = value / self.host.memory_mb.max(1) as f32;
        let (color, text) = match share {
            ..0.5 => (p.green, "Leaves the host plenty of memory."),
            ..0.8 => (p.amber, "The host keeps little memory: it may slow down."),
            _ => (p.red, "The host may run out of memory."),
        };
        h_flex()
            .gap_2()
            .text_xs()
            .text_color(color)
            .child(
                div().w(px(120.0)).h(px(5.0)).rounded_full().bg(p.hover).child(
                    div()
                        .h_full()
                        .rounded_full()
                        .bg(color)
                        .w(relative(share.clamp(0.0, 1.0))),
                ),
            )
            .child(text)
    }

    fn general(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let os_choice = segments(p).children(Os::ALL.iter().map(|&os| {
            segment(("os", os as usize), os.label(), self.os == os, p)
                .on_click(cx.listener(move |form, _, window, cx| form.pick_os(os, window, cx)))
        }));
        let clipboard_choice = segments(p).children(Clipboard::ALL.iter().enumerate().map(|(index, &mode)| {
            segment(("clipboard", index), mode.label(), self.clipboard == mode, p).on_click(cx.listener(
                move |form, _, _, cx| {
                    form.clipboard = mode;
                    cx.notify();
                },
            ))
        }));
        let location = match &self.editing {
            Some(machine) => machine.dir.display().to_string(),
            None => vm::root().display().to_string(),
        };
        let location_hint = match self.editing {
            Some(_) => "The machine's folder: its settings, disks, logs and UEFI variables.",
            None => "A folder for the machine is made in the default machine folder (Preferences, in the title bar).",
        };
        v_flex()
            .gap_5()
            .child(Self::field("Name", None, Input::new(&self.name), p))
            .child(Self::field("Operating system", None, os_choice, p))
            .child(Self::field("Description", None, Input::new(&self.description), p))
            .child(Self::field(
                "Location",
                Some(location_hint.to_owned()),
                div().text_sm().text_color(p.text_dim).child(location),
                p,
            ))
            .child(Self::field(
                "Engine",
                Some(
                    "The app's own hypervisor, on the Windows Hypervisor Platform: each machine runs in its own window. Windows only."
                        .to_owned(),
                ),
                div().text_sm().text_color(p.text_dim).child("EngineVM"),
                p,
            ))
            .child(Self::field(
                "Shared clipboard",
                Some("Text only, with the SPICE agent Linux desktops ship (spice-vdagent).".to_owned()),
                clipboard_choice,
                p,
            ))
    }

    fn system(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let uefi_ok = vm::uefi_available();
        let firmware = segments(p)
            .child(segment("bios", "BIOS", !self.uefi, p).on_click(cx.listener(|form, _, _, cx| {
                form.uefi = false;
                cx.notify();
            })))
            .child(
                segment("uefi", "UEFI", self.uefi, p)
                    .when(!uefi_ok, |this| this.opacity(0.4))
                    .when(uefi_ok, |this| {
                        this.on_click(cx.listener(|form, _, _, cx| {
                            form.uefi = true;
                            cx.notify();
                        }))
                    }),
            );
        let memory_ends = (memory_mb(MIN_MEMORY_MB), memory_mb(self.host.memory_mb));
        let boot_options = BootOrder::ALL.map(|order| (order, order.label()));
        let boot_order = Self::choice("boot", &boot_options, self.boot_order, |form, order| form.boot_order = order, p, cx);
        let pointing_options = Pointing::ALL.map(|pointing| (pointing, pointing.label()));
        let pointing =
            Self::choice("pointing", &pointing_options, self.pointing, |form, pointing| form.pointing = pointing, p, cx);
        v_flex()
            .gap_5()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Base memory"))
                    .child(Self::slider(&self.memory, "MB", memory_ends, p))
                    .child(self.memory_gauge(p, cx)),
            )
            .child(Self::field(
                "Processors",
                Some(format!("The host has {} logical processors.", self.host.cpus)),
                Self::slider(&self.cpus, "CPU", ("1".into(), self.host.cpus.to_string()), p),
                p,
            ))
            .child(Self::field(
                "Boot order",
                Some(match self.boot_order {
                    BootOrder::Automatic => "The installer disc while the disk holds no system, the disk once it does.",
                    BootOrder::OpticalFirst => "The disc in the optical drive first, even once a system is installed.",
                    BootOrder::DiskFirst => "The hard disk first; the disc starts only when the disk does not.",
                }.to_owned()),
                boot_order,
                p,
            ))
            .child(Self::field(
                "Pointing device",
                Some(match self.pointing {
                    Pointing::UsbTablet => "Absolute: the pointer goes in and out of the window freely where the guest drives USB.",
                    Pointing::Ps2Mouse => "For systems without USB: the window captures the mouse on click, Right Ctrl releases it.",
                }.to_owned()),
                pointing,
                p,
            ))
            .child(Self::field(
                "Firmware",
                Some(if uefi_ok {
                    "UEFI for Windows 11 and recent systems, BIOS for older ones.".to_owned()
                } else {
                    "OVMF is missing from the firmware folder.".to_owned()
                }),
                firmware,
                p,
            ))
            .child(Self::field(
                "Acceleration",
                Some("Enable \"Windows Hypervisor Platform\" in Windows features.".to_owned()),
                div().text_sm().text_color(p.text_dim).child("Windows Hypervisor Platform"),
                p,
            ))
    }

    fn display(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let choices = h_flex().flex_wrap().gap_2().children(RESOLUTIONS.iter().map(|&(width, height)| {
            let chosen = self.resolution == (width, height);
            div()
                .id(SharedString::from(format!("resolution-{width}x{height}")))
                .px_3()
                .py_1p5()
                .rounded_md()
                .border_1()
                .text_sm()
                .cursor_pointer()
                .map(|this| {
                    if chosen {
                        this.border_color(p.text).bg(p.selected)
                    } else {
                        this.border_color(p.border).text_color(p.text_dim)
                    }
                })
                .child(format!("{width} x {height}"))
                .on_click(cx.listener(move |form, _, _, cx| {
                    form.resolution = (width, height);
                    cx.notify();
                }))
        }));
        let monitor = vm::monitor_refresh_rate();
        let rate_chip = |id: SharedString, label: String, rate: Option<u32>, chosen: bool| {
            div()
                .id(id)
                .px_3()
                .py_1p5()
                .rounded_md()
                .border_1()
                .text_sm()
                .cursor_pointer()
                .map(|this| {
                    if chosen {
                        this.border_color(p.text).bg(p.selected)
                    } else {
                        this.border_color(p.border).text_color(p.text_dim)
                    }
                })
                .child(label)
                .on_click(cx.listener(move |form, _, _, cx| {
                    form.refresh_hz = rate;
                    cx.notify();
                }))
        };
        let monitor_label = match monitor {
            Some(hz) => format!("Monitor ({hz} Hz)"),
            None => "Monitor".to_owned(),
        };
        let rates = h_flex()
            .flex_wrap()
            .gap_2()
            .child(rate_chip("refresh-monitor".into(), monitor_label, None, self.refresh_hz.is_none()))
            .children(REFRESH_RATES.iter().map(|&hz| {
                rate_chip(
                    SharedString::from(format!("refresh-{hz}")),
                    format!("{hz} Hz"),
                    Some(hz),
                    self.refresh_hz == Some(hz),
                )
            }));
        let controller = segments(p).children(Graphics::ALL.iter().enumerate().map(|(index, &graphics)| {
            segment(("graphics", index), graphics.label(), self.graphics == graphics, p).on_click(cx.listener(
                move |form, _, _, cx| {
                    form.graphics = graphics;
                    cx.notify();
                },
            ))
        }));
        let acceleration = segments(p)
            .child(segment("3d-on", "Enabled", self.acceleration_3d, p).on_click(cx.listener(|form, _, _, cx| {
                form.acceleration_3d = true;
                cx.notify();
            })))
            .child(segment("3d-off", "Disabled", !self.acceleration_3d, p).on_click(cx.listener(|form, _, _, cx| {
                form.acceleration_3d = false;
                cx.notify();
            })));
        let acceleration_note = if vm::acceleration_3d_available() {
            "OpenGL in the guest runs on the host's GPU (virgl, through virglrenderer): a smoother desktop. Linux with VirtIO-GPU."
        } else {
            "virglrenderer is missing from the firmware folder: the machine runs in 2D."
        };
        v_flex()
            .gap_5()
            .child(Self::field(
                "Screen resolution",
                Some("The monitor's native resolution: the system starts in it.".to_owned()),
                choices,
                p,
            ))
            .child(Self::field(
                "Refresh rate",
                Some("What the guest's monitor offers. Monitor follows the screen the machine's window is on, whatever its rate (240 Hz on a 240 Hz screen); a new rate reaches the guest at its next start.".to_owned()),
                rates,
                p,
            ))
            .child(Self::field(
                "Graphics controller",
                Some(match self.graphics {
                    Graphics::VirtioGpu => {
                        "Smooth pointer (drawn by the host) and the guest display follows the window (View > Auto-resize). Linux drives it as is; firmware and boot menus still show. 64 MB video memory."
                            .to_owned()
                    }
                    Graphics::Bochs => {
                        "A plain framebuffer every system drives (Windows, older systems). The window scales the screen to fit. 64 MB video memory."
                            .to_owned()
                    }
                    Graphics::StandardVga => {
                        "A VGA compatible card: text mode and VGA graphics for DOS, old Windows, TempleOS and hobby systems, plus high resolutions through VBE. 64 MB video memory."
                            .to_owned()
                    }
                }),
                controller,
                p,
            ))
            .when(self.graphics == Graphics::VirtioGpu, |this| {
                this.child(Self::field("Enable 3D acceleration", Some(acceleration_note.to_owned()), acceleration, p))
            })
    }

    fn storage(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let iso = h_flex()
            .gap_2()
            .child(div().flex_1().child(Input::new(&self.iso)))
            .child(
                button("browse", "app/folder-open.svg", "Browse", true, p)
                    .on_click(cx.listener(|form, _, window, cx| form.browse(window, cx))),
            );
        let min_disk = self.disk.slider.read(cx).min_value() as u32;
        let size_slider = Self::slider(&self.disk, "GB", (format!("{min_disk} GB"), format!("{MAX_DISK_GB} GB")), p);
        let hard_disk = match &self.editing {
            Some(machine) => {
                let config = &machine.config;
                let allocation = if config.disk_fixed { "Fixed size" } else { "Dynamically allocated" };
                let file = machine.disk().display().to_string();
                let (control, hint) = match self.disk_resizable() {
                    true => (size_slider, format!("{file}, {allocation}. Can grow, never shrink: extend the partition in the guest after.")),
                    false => (
                        div().text_sm().text_color(p.text_dim).child(format!("{} GB", config.disk_gb)),
                        format!("{file}. A raw image keeps its size."),
                    ),
                };
                Self::field("Hard disk", Some(hint), control, p)
            }
            None => {
                let sources = [(DiskSource::New, "Create a new disk"), (DiskSource::Existing, "Use an existing disk")];
                let source = Self::choice("disk-source", &sources, self.disk_source, |form, source| form.disk_source = source, p, cx);
                let allocations = [(false, "Dynamically allocated"), (true, "Fixed size")];
                let allocation = Self::choice("allocation", &allocations, self.disk_fixed, |form, fixed| form.disk_fixed = fixed, p, cx);
                let body = match self.disk_source {
                    DiskSource::Existing => v_flex().gap_1p5().child(self.path_field("browse-disk", &self.disk_image, true, p, cx)).child(
                        div().text_xs().text_color(p.text_faint).child(
                            "A qcow2 or raw image, used where it is: deleting the machine keeps it. Snapshots need qcow2.",
                        ),
                    ),
                    DiskSource::New | DiskSource::None => v_flex()
                        .gap_3()
                        .child(size_slider)
                        .child(Self::field(
                            "Allocation",
                            Some(if self.disk_fixed {
                                "Fixed size: the whole size is reserved on the host now; the disk never grows.".to_owned()
                            } else {
                                "Dynamically allocated: grows as the guest writes, it starts small.".to_owned()
                            }),
                            allocation,
                            p,
                        )),
                };
                Self::field("Hard disk", None, v_flex().gap_3().child(source).child(body), p)
            }
        };
        let second_sources = [
            (DiskSource::None, "None"),
            (DiskSource::New, "New disk"),
            (DiskSource::Existing, "Existing disk"),
        ];
        let second_source =
            Self::choice("second-source", &second_sources, self.second_source, |form, source| form.second_source = source, p, cx);
        let second_body = match self.second_source {
            DiskSource::None => None,
            DiskSource::New => Some(
                v_flex()
                    .gap_1p5()
                    .child(Self::slider(&self.second_disk, "GB", ("1 GB".into(), format!("{MAX_DISK_GB} GB")), p))
                    .child(div().text_xs().text_color(p.text_faint).child(if self.disk_fixed {
                        "A new qcow2 image in the machine's folder, fixed size as the first disk."
                    } else {
                        "A new qcow2 image in the machine's folder, dynamically allocated as the first disk."
                    })),
            ),
            DiskSource::Existing => Some(v_flex().child(self.path_field("browse-second", &self.second_image, true, p, cx))),
        };
        let controller = segments(p).children(Storage::ALL.iter().enumerate().map(|(index, &storage)| {
            segment(("storage", index), storage.label(), self.storage == storage, p).on_click(cx.listener(
                move |form, _, _, cx| {
                    form.storage = storage;
                    cx.notify();
                },
            ))
        }));
        let controller_note = match self.storage {
            Storage::Ahci => "Fast, for modern systems (Windows, Linux).",
            Storage::Ide => "For systems without an AHCI driver: DOS, old Windows, TempleOS.",
        };
        v_flex()
            .gap_5()
            .child(Self::field(
                "Optical drive",
                Some("The installer, or any disc image to put in the drive.".to_owned()),
                iso,
                p,
            ))
            .child(hard_disk)
            .child(Self::field(
                "Second hard disk",
                Some("On the same controller, after the first disk. Detaching it keeps its file.".to_owned()),
                v_flex().gap_3().child(second_source).children(second_body),
                p,
            ))
            .child(Self::field(
                "Controller",
                Some(format!("{controller_note} A system installed on one may not start on the other.")),
                controller,
                p,
            ))
    }

    fn browse_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Share".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |form, window, cx| {
                Self::set_text(&form.shared_folder, path.display().to_string(), window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn shared_folders(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let folder = h_flex()
            .gap_2()
            .child(div().flex_1().child(Input::new(&self.shared_folder)))
            .child(
                button("browse-folder", "app/folder-open.svg", "Browse", true, p)
                    .on_click(cx.listener(|form, _, window, cx| form.browse_folder(window, cx))),
            );
        v_flex()
            .gap_5()
            .child(Self::field(
                "Folder",
                Some("Shared with the guest through 9P (virtio), read and write.".to_owned()),
                folder,
                p,
            ))
            .child(Self::field(
                "Mounting",
                Some(
                    "No guest additions: Linux mounts it itself. Devices > Copy mount command in the machine's window puts the command on the clipboard; add the line to /etc/fstab to mount it at each start."
                        .to_owned(),
                ),
                div()
                    .text_sm()
                    .text_color(p.text_dim)
                    .child("sudo mount -t 9p -o trans=virtio,version=9p2000.L virtualmachine /mnt"),
                p,
            ))
    }

    fn network(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let toggle = segments(p)
            .child(segment("network-on", "Enabled", self.network, p).on_click(cx.listener(|form, _, _, cx| {
                form.network = true;
                cx.notify();
            })))
            .child(segment("network-off", "Disabled", !self.network, p).on_click(cx.listener(|form, _, _, cx| {
                form.network = false;
                cx.notify();
            })));
        let cables = [(true, "Connected"), (false, "Disconnected")];
        let cable = Self::choice("cable", &cables, self.cable_connected, |form, connected| form.cable_connected = connected, p, cx);
        let mac = h_flex().gap_2().child(div().flex_1().child(Input::new(&self.mac))).child(
            button("refresh-mac", "app/rotate-ccw.svg", "Refresh", true, p).on_click(cx.listener(|form, _, window, cx| {
                Self::set_text(&form.mac, vm::random_mac(), window, cx);
            })),
        );
        v_flex()
            .gap_5()
            .child(Self::field("Network adapter", None, toggle, p))
            .child(Self::field(
                "Attached to",
                Some("NAT: the machine reaches the network through the host, unseen from outside.".to_owned()),
                div().text_sm().text_color(p.text_dim).child("NAT"),
                p,
            ))
            .child(Self::field(
                "Adapter type",
                None,
                div().text_sm().text_color(p.text_dim).child("Intel PRO/1000 MT Desktop (82540EM)"),
                p,
            ))
            .child(Self::field(
                "MAC address",
                Some("Unique per machine, so two machines on one network do not clash.".to_owned()),
                mac,
                p,
            ))
            .child(Self::field(
                "Cable",
                Some("Disconnected: the guest sees a card with no link.".to_owned()),
                cable,
                p,
            ))
            .child(Self::field(
                "Port forwarding",
                Some(
                    "Connections to the host's port reach the guest's (at 10.0.2.15). Host IP 127.0.0.1 is this computer only, 0.0.0.0 every network."
                        .to_owned(),
                ),
                self.forwarding(p, cx),
                p,
            ))
    }

    /// The forwarding rules as rows of fields, as VirtualBox's Port Forwarding table.
    fn forwarding(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let header = h_flex()
            .gap_2()
            .text_xs()
            .text_color(p.text_faint)
            .child(div().w(px(104.0)).child("Protocol"))
            .child(div().flex_1().child("Host IP"))
            .child(div().w(px(84.0)).child("Host port"))
            .child(div().w(px(84.0)).child("Guest port"))
            .child(div().w(px(26.0)));
        let rows = self.forwards.iter().enumerate().map(|(index, row)| {
            let protocols = segments(p).w(px(104.0)).children([Protocol::Tcp, Protocol::Udp].into_iter().enumerate().map(
                |(choice, protocol)| {
                    segment(("protocol", index * 2 + choice), protocol.label(), row.protocol == protocol, p).on_click(
                        cx.listener(move |form, _, _, cx| {
                            if let Some(row) = form.forwards.get_mut(index) {
                                row.protocol = protocol;
                            }
                            cx.notify();
                        }),
                    )
                },
            ));
            h_flex()
                .gap_2()
                .child(protocols)
                .child(div().flex_1().child(Input::new(&row.host_ip)))
                .child(div().w(px(84.0)).child(Input::new(&row.host_port)))
                .child(div().w(px(84.0)).child(Input::new(&row.guest_port)))
                .child(
                    icon_button(("remove-forward", index), "app/x.svg", p)
                        .tooltip(tooltip("Remove the rule"))
                        .on_click(cx.listener(move |form, _, _, cx| {
                            if index < form.forwards.len() {
                                form.forwards.remove(index);
                            }
                            cx.notify();
                        })),
                )
        });
        v_flex()
            .gap_2()
            .when(!self.forwards.is_empty(), |this| this.child(header))
            .children(rows)
            .child(
                h_flex().child(button("add-forward", "app/plus.svg", "Add rule", true, p).on_click(cx.listener(
                    |form, _, window, cx| {
                        let row = Self::forward_row(None, window, cx);
                        form.forwards.push(row);
                        cx.notify();
                    },
                ))),
            )
    }

    fn serial(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let modes = SerialPort::ALL.map(|mode| (mode, mode.label()));
        let mode = Self::choice("serial", &modes, self.serial, |form, mode| form.serial = mode, p, cx);
        let file = match &self.editing {
            Some(machine) => machine.serial_log().display().to_string(),
            None => "serial.log in the machine's folder".to_owned(),
        };
        v_flex()
            .gap_5()
            .child(Self::field("Port", None, div().text_sm().text_color(p.text_dim).child("COM1 (I/O 0x3F8, IRQ 4)"), p))
            .child(Self::field(
                "Port mode",
                Some(match self.serial {
                    SerialPort::Disconnected => "The port is there; what the guest sends goes nowhere.".to_owned(),
                    SerialPort::LogFile => format!(
                        "What the guest sends goes to {file}, emptied at each start. Linux writes its boot messages there with console=ttyS0."
                    ),
                }),
                mode,
                p,
            ))
    }

    fn audio(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let toggle = segments(p)
            .child(segment("audio-on", "Enabled", self.audio, p).on_click(cx.listener(|form, _, _, cx| {
                form.audio = true;
                cx.notify();
            })))
            .child(segment("audio-off", "Disabled", !self.audio, p).on_click(cx.listener(|form, _, _, cx| {
                form.audio = false;
                cx.notify();
            })));
        v_flex()
            .gap_5()
            .child(Self::field("Audio", None, toggle, p))
            .child(Self::field(
                "Host audio output",
                Some("The host's default output device; Devices > Mute sound in the machine's window.".to_owned()),
                div().text_sm().text_color(p.text_dim).child("Default"),
                p,
            ))
            .child(Self::field(
                "Audio controller",
                None,
                div().text_sm().text_color(p.text_dim).child("Intel HD Audio"),
                p,
            ))
    }
}

impl Render for VmForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let creating = self.editing.is_none();
        let title = match &self.editing {
            Some(machine) => format!("Settings of {}", machine.config.name),
            None => "New virtual machine".to_owned(),
        };
        let navigation = v_flex().w(px(180.0)).flex_shrink_0().gap_0p5().children(Section::ALL.iter().map(|&section| {
            let active = self.section == section;
            let hover = p.hover;
            h_flex()
                .id(section.label())
                .h(px(32.0))
                .px_2p5()
                .gap_2p5()
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .map(|this| {
                    if active {
                        this.bg(p.selected).text_color(p.text)
                    } else {
                        this.text_color(p.text_dim).hover(move |style| style.bg(hover))
                    }
                })
                .child(icon(section.icon(), 15.0, if active { p.text } else { p.text_dim }))
                .child(section.label())
                .on_click(cx.listener(move |form, _, _, cx| {
                    form.section = section;
                    cx.notify();
                }))
        }));
        let content = match self.section {
            Section::General => self.general(&p, cx),
            Section::System => self.system(&p, cx),
            Section::Display => self.display(&p, cx),
            Section::Storage => self.storage(&p, cx),
            Section::Network => self.network(&p, cx),
            Section::Serial => self.serial(&p, cx),
            Section::Audio => self.audio(&p, cx),
            Section::SharedFolders => self.shared_folders(&p, cx),
        };
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .flex_shrink_0()
                    .px_8()
                    .pt_6()
                    .pb_4()
                    .gap_1()
                    .border_b_1()
                    .border_color(p.border)
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(div().text_sm().text_color(p.text_dim).child(if creating {
                        "Pick an installer in Storage: VirtualMachine guesses the system and fills in the rest."
                    } else {
                        "Changes apply at the next start."
                    })),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(div().p_4().child(navigation))
                    .child(
                        v_flex()
                            .id("settings-content")
                            .flex_1()
                            .h_full()
                            .min_w_0()
                            .overflow_y_scroll()
                            .px_6()
                            .py_5()
                            .child(
                                v_flex()
                                    .max_w(px(620.0))
                                    .gap_2()
                                    .child(div().text_base().font_weight(FontWeight::SEMIBOLD).pb_2().child(self.section.label()))
                                    .child(content),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .px_6()
                    .py_3()
                    .gap_2()
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        div().flex_1().min_w_0().when_some(self.error.clone(), |this, error| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(alpha(p.red, 0.08))
                                    .text_sm()
                                    .text_color(p.red)
                                    .child(icon("app/triangle-alert.svg", 14.0, p.red))
                                    .child(error),
                            )
                        }),
                    )
                    .child(
                        button("cancel", "app/x.svg", "Cancel", !self.saving, &p)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Cancelled))),
                    )
                    .child(
                        primary_button(
                            "save",
                            if creating { "app/plus.svg" } else { "app/settings.svg" },
                            match (creating, self.saving) {
                                (_, true) => "Saving…",
                                (true, false) => "Create",
                                (false, false) => "Save",
                            },
                            &p,
                        )
                        .on_click(cx.listener(|form, _, _, cx| form.save(cx))),
                    ),
            )
    }
}
