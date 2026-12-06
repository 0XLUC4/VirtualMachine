//! Creating a machine, or changing the settings of a stopped one, as VirtualBox's settings:
//! sections on the left, sliders for memory, processors and disk.

use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::theme::{Palette, alpha};
use crate::ui::{button, icon, memory_mb, primary_button, segment, segments};
use crate::vm::{self, Clipboard, Config, Graphics, Machine, Os, Storage};

const MAX_DISK_GB: u32 = 2048;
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
    Audio,
    SharedFolders,
}

impl Section {
    const ALL: [Section; 7] = [
        Section::General,
        Section::System,
        Section::Display,
        Section::Storage,
        Section::Network,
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
    name: Entity<InputState>,
    iso: Entity<InputState>,
    shared_folder: Entity<InputState>,
    memory: Amount,
    cpus: Amount,
    disk: Amount,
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
            name,
            iso,
            shared_folder,
            memory,
            cpus,
            disk,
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
        Ok(Config {
            name,
            os: self.os,
            memory_mb: Self::number(&self.memory, "Memory", cx)?,
            cpus: Self::number(&self.cpus, "Processors", cx)?,
            disk_gb: Self::number(&self.disk, "Disk", cx)?,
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
        })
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
        v_flex()
            .gap_5()
            .child(Self::field("Name", None, Input::new(&self.name), p))
            .child(Self::field("Operating system", None, os_choice, p))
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
                Some("What the guest's monitor offers: following your screen gives the guest its full smoothness (240 Hz on a 240 Hz screen).".to_owned()),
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
        let creating = self.editing.is_none();
        let iso = h_flex()
            .gap_2()
            .child(div().flex_1().child(Input::new(&self.iso)))
            .child(
                button("browse", "app/folder-open.svg", "Browse", true, p)
                    .on_click(cx.listener(|form, _, window, cx| form.browse(window, cx))),
            );
        let min_disk = self.disk.slider.read(cx).min_value() as u32;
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
            .child(Self::field(
                "Hard disk size",
                Some(if creating {
                    "Dynamically allocated: grows as the guest writes, it starts small.".to_owned()
                } else {
                    "Can grow, never shrink. Extend the partition in the guest after.".to_owned()
                }),
                Self::slider(&self.disk, "GB", (format!("{min_disk} GB"), format!("{MAX_DISK_GB} GB")), p),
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
                div().text_sm().text_color(p.text_dim).child("Intel PRO/1000 (e1000)"),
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
