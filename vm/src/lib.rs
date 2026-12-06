//! The window of one machine, as VirtualBoxVM is for VirtualBox: it runs the machine on
//! VirtualMachine's own engine, shows its screen, and gives it the keyboard and mouse. VirtualMachine starts
//! it as `virtualmachine --machine ...`, one process per machine.
//!
//! The right Control key is the host key, as in VirtualBox: alone it releases a captured
//! mouse; with F, P, R, H, E, Q or Delete it drives the window instead of the guest.

mod audio;
mod clipboard;
mod host;
mod keymap;
mod machine;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use virtualmachine_engine::devices::virtio::gpu::Display;
use virtualmachine_engine::devices::{BootOrder, Graphics, Pointing, Screen, StorageController};
use virtualmachine_engine::net::nat::{PortForward, Protocol};
use host::{HostCursor, PointerImage};
use keymap::{DELETE, LEFT_ALT, LEFT_CONTROL, LEFT_SHIFT, ScanCode};
use machine::{Firmware, Setup, Shared};

/// How often the bochs-display screen is compared when the monitor's rate is unknown: 60
/// frames a second. The virtio GPU wakes the window itself when the guest flushes a picture.
const FRAME: Duration = Duration::from_millis(16);

/// Pixels of a precise (touchpad) scroll that make one wheel notch.
const WHEEL_PIXELS: f32 = 120.0;

/// How often the window asks which monitor it is on: it may be dragged to another one.
const MONITOR_PERIOD: Duration = Duration::from_secs(1);
/// How often the status bar is redrawn when the picture does not change.
const STATUS_PERIOD: Duration = Duration::from_millis(250);
/// How long the window keeps a size before the guest display follows it: a drag of the
/// window's edge asks once, at its end.
const RESIZE_DELAY: Duration = Duration::from_millis(300);
const BAR_HEIGHT: f32 = 36.0;
const STATUS_HEIGHT: f32 = 24.0;
/// Menu titles sit at fixed places, so their menus open right under them.
const BRAND_WIDTH: f32 = 160.0;
const MENU_WIDTH: f32 = 76.0;
const NOTICE_TIME: Duration = Duration::from_secs(6);
const RESOLUTIONS: [(u32, u32); 7] = [
    (1024, 768),
    (1280, 720),
    (1280, 800),
    (1366, 768),
    (1600, 900),
    (1920, 1080),
    (2560, 1440),
];

fn color(value: u32) -> Hsla {
    rgb(value).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Menu {
    Machine,
    View,
    Devices,
    Input,
}

impl Menu {
    const ALL: [Menu; 4] = [Menu::Machine, Menu::View, Menu::Devices, Menu::Input];

    fn title(self) -> &'static str {
        match self {
            Menu::Machine => "Machine",
            Menu::View => "View",
            Menu::Devices => "Devices",
            Menu::Input => "Input",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Pause,
    Resume,
    Reset,
    Shutdown,
    PowerOff,
    Screenshot,
    Close,
    Fullscreen,
    ScaleToFit,
    ActualSize,
    AutoResize(bool),
    Resolution(u32, u32),
    InsertDisc,
    EjectDisc,
    ReleaseMouse,
    CtrlAltDelete,
    CtrlAltBackspace,
    CtrlAltF(u8),
    Mute(bool),
    Clipboard(clipboard::Mode),
    CopyMountLine,
}

struct Item {
    label: String,
    shortcut: &'static str,
    command: Command,
    enabled: bool,
    checked: bool,
}

fn item(label: impl Into<String>, shortcut: &'static str, command: Command) -> Option<Item> {
    Some(Item {
        label: label.into(),
        shortcut,
        command,
        enabled: true,
        checked: false,
    })
}

/// Which card the picture comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Bochs,
    Gpu,
}

struct VmWindow {
    machine: Shared,
    name: SharedString,
    focus: FocusHandle,
    image: Option<Arc<RenderImage>>,
    source: Source,
    /// The virtio GPU's picture, kept up to date from its damage, and its serial.
    frame: Vec<u8>,
    frame_serial: Option<u64>,
    /// Where the bochs-display picture is copied before it is compared with the one shown.
    scratch: Vec<u8>,
    /// The guest pointer image last turned into the host cursor.
    pointer_serial: Option<u64>,
    resolution: Option<(u32, u32)>,
    modifiers: Modifiers,
    /// The pointer in guest pixels, and the buttons held (bit 0 left, 1 right, 2 middle).
    pointer: (f32, f32),
    buttons: u8,
    cursor: HostCursor,
    /// The mouse belongs to the guest: hidden and held in the screen until the host key.
    captured: bool,
    /// Where the captured pointer is brought back after each move: screen and window pixels.
    capture_center: Option<((i32, i32), Point<Pixels>)>,
    /// Fractions of guest pixels not sent yet: rounding each move alone drifts the pointer.
    remainder: (f32, f32),
    /// Wheel notches not sent yet, and the host's lines per notch.
    wheel: f32,
    wheel_lines: f32,
    /// The right Control key is down, and whether it served a shortcut since.
    host_key: bool,
    host_key_used: bool,
    scale_to_fit: bool,
    /// The guest display follows the window's size (virtio GPU), as VirtualBox's
    /// View > Auto-resize Guest Display; the size asked for and since when.
    auto_resize: bool,
    wanted_size: Option<((u32, u32), Instant)>,
    /// The pointer is over the guest screen.
    hovered: bool,
    open_menu: Option<Menu>,
    notice: Option<(SharedString, Instant)>,
    redrawn: Instant,
    /// The window's handle, for the monitor it is on.
    hwnd: Option<isize>,
    /// The guest's monitor follows the host monitor's refresh rate (no rate was chosen).
    follow_monitor: bool,
    /// The refresh rate of the monitor the window is on, when known, and when it was read.
    monitor_hz: Option<u32>,
    monitor_checked: Instant,
    _tick: Task<()>,
    _frames: Task<()>,
    _activation: Subscription,
}

impl VmWindow {
    fn new(
        machine: Shared,
        name: SharedString,
        frames: async_channel::Receiver<()>,
        follow_monitor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Once per frame of the monitor the window is on (240 Hz included).
        let tick = cx.spawn_in(window, async move |this, cx| {
            let mut interval = FRAME;
            loop {
                cx.background_executor().timer(interval).await;
                let next = this.update_in(cx, |view, window, cx| {
                    view.refresh(window, cx);
                    view.follow_monitor_rate();
                    view.monitor_hz.map_or(FRAME, |hz| Duration::from_secs_f64(1.0 / f64::from(hz)))
                });
                match next {
                    Ok(next) => interval = next,
                    Err(_) => break,
                }
            }
        });
        let frames = cx.spawn_in(window, async move |this, cx| {
            while frames.recv().await.is_ok() {
                if this
                    .update_in(cx, |view, window, cx| view.refresh(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut cursor = HostCursor::default();
        let mut hwnd = None;
        if let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(window)
            && let raw_window_handle::RawWindowHandle::Win32(handle) = handle.as_raw()
        {
            cursor.attach(handle.hwnd.get());
            hwnd = Some(handle.hwnd.get());
        }
        // Switching to another window gives the mouse back.
        let activation = cx.observe_window_activation(window, |this, window, _| {
            if !window.is_window_active() {
                this.release_mouse();
            }
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            machine,
            name,
            focus,
            image: None,
            source: Source::Bochs,
            frame: Vec::new(),
            frame_serial: None,
            scratch: Vec::new(),
            pointer_serial: None,
            resolution: None,
            modifiers: Modifiers::default(),
            pointer: (0.0, 0.0),
            buttons: 0,
            cursor,
            captured: false,
            capture_center: None,
            remainder: (0.0, 0.0),
            wheel: 0.0,
            wheel_lines: host::wheel_lines(),
            host_key: false,
            host_key_used: false,
            scale_to_fit: true,
            auto_resize: true,
            wanted_size: None,
            hovered: false,
            open_menu: None,
            notice: None,
            redrawn: Instant::now(),
            hwnd,
            follow_monitor,
            monitor_hz: host::refresh_rate(hwnd),
            monitor_checked: Instant::now(),
            _tick: tick,
            _frames: frames,
            _activation: activation,
        }
    }

    /// Reads the refresh rate of the monitor the window is on now and then: the window draws
    /// at that rate, and a guest following the host's monitor gets it at its next start.
    fn follow_monitor_rate(&mut self) {
        if self.monitor_checked.elapsed() < MONITOR_PERIOD {
            return;
        }
        self.monitor_checked = Instant::now();
        let hz = host::refresh_rate(self.hwnd);
        if hz != self.monitor_hz {
            self.monitor_hz = hz;
            if let Some(hz) = hz.filter(|_| self.follow_monitor) {
                virtualmachine_engine::devices::display::set_refresh_rate(hz);
            }
        }
    }

    fn notify_user(&mut self, text: impl Into<SharedString>) {
        self.notice = Some((text.into(), Instant::now()));
    }

    /// Brings the picture up to date: from the virtio GPU while the guest drives it (its
    /// damage only, and only after a flush), else from bochs-display (compared with the
    /// picture shown). A new picture replaces the old one on the GPU.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (screen, gpu) = {
            let state = self.machine.lock();
            (state.screen.clone(), state.gpu.clone())
        };
        let gpu = gpu.filter(Display::active);
        let changed = match &gpu {
            Some(gpu) => self.gpu_picture(gpu, window),
            None => self.bochs_picture(screen.as_ref(), window),
        };
        self.sync_pointer(gpu.as_ref());
        if let Some(gpu) = &gpu {
            self.follow_window_size(gpu, window);
        }
        if changed || self.redrawn.elapsed() >= STATUS_PERIOD {
            self.redrawn = Instant::now();
            cx.notify();
        }
    }

    fn gpu_picture(&mut self, gpu: &Display, window: &mut Window) -> bool {
        if self.source != Source::Gpu {
            self.source = Source::Gpu;
            // The frame held the bochs side's picture: copy all of the scanout.
            self.frame.clear();
            self.frame_serial = None;
        }
        let Some(picture) = gpu.update(&mut self.frame) else {
            return false;
        };
        if self.frame_serial == Some(picture.serial) {
            return false;
        }
        self.frame_serial = Some(picture.serial);
        self.show(Some((picture.width, picture.height, self.frame.clone())), window);
        true
    }

    fn bochs_picture(&mut self, screen: Option<&Screen>, window: &mut Window) -> bool {
        let switched = self.source != Source::Bochs;
        self.source = Source::Bochs;
        let Some(mode) = screen.and_then(|screen| screen.copy_frame(&mut self.scratch)) else {
            let had = self.resolution.is_some();
            self.show(None, window);
            return had;
        };
        let shown = self.image.as_ref().and_then(|image| image.as_bytes(0));
        if !switched && self.resolution == Some((mode.width, mode.height)) && shown == Some(self.scratch.as_slice()) {
            return false;
        }
        let pixels = std::mem::take(&mut self.scratch);
        self.show(Some((mode.width, mode.height, pixels)), window);
        true
    }

    /// Replaces the picture with `width` x `height` BGRA `pixels`, or none.
    fn show(&mut self, picture: Option<(u32, u32, Vec<u8>)>, window: &mut Window) {
        self.resolution = picture.as_ref().map(|&(width, height, _)| (width, height));
        let image = picture.and_then(|(width, height, pixels)| {
            let buffer = image::RgbaImage::from_raw(width, height, pixels)?;
            Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
        });
        if let Some(old) = std::mem::replace(&mut self.image, image) {
            // Frees its texture.
            let _ = window.drop_image(old);
        }
    }

    /// Turns a new guest pointer image into the host cursor.
    fn sync_pointer(&mut self, gpu: Option<&Display>) {
        let (serial, image) = gpu.map_or((None, None), |gpu| {
            let (serial, image) = gpu.cursor();
            (Some(serial), image)
        });
        if serial != self.pointer_serial {
            self.pointer_serial = serial;
            self.cursor.set_guest_image(image.as_deref().map(|cursor| PointerImage {
                width: cursor.width,
                height: cursor.height,
                hotspot: cursor.hotspot,
                pixels: &cursor.pixels,
            }));
        }
        self.update_pointer();
    }

    /// Asks the guest for a display the size of the screen area, in device pixels, once
    /// the window has kept that size for a moment.
    fn follow_window_size(&mut self, gpu: &Display, window: &Window) {
        if !self.auto_resize {
            self.wanted_size = None;
            return;
        }
        let (top_bar, status) = self.chrome(window);
        let viewport = window.viewport_size();
        let scale = window.scale_factor();
        // Linux rounds mode widths down to multiples of 8: ask for one it keeps as is.
        let width = (f32::from(viewport.width) * scale) as u32 / 8 * 8;
        let height = ((f32::from(viewport.height) - top_bar - status) * scale) as u32;
        match self.wanted_size {
            Some((size, since)) if size == (width, height) => {
                if since.elapsed() >= RESIZE_DELAY {
                    gpu.request_size(width, height);
                }
            }
            _ => self.wanted_size = Some(((width, height), Instant::now())),
        }
    }

    // --- Keyboard ---

    fn send(&self, bytes: &[u8]) {
        if let Some(keyboard) = self.machine.lock().keyboard.clone() {
            keyboard.keys(bytes);
        }
    }

    fn key_up(&mut self, key: &str) {
        if self.host_key || keymap::symbol(key).is_some() {
            // Host shortcuts never reach the guest; symbols were sent whole when pressed.
            return;
        }
        if let Some(code) = keymap::scan_code(key) {
            self.send(&code.bytes(false));
        }
    }

    /// A digit or symbol types the character the host typed. The modifiers that made it on
    /// the host (Shift for digits and AltGr for | on AZERTY) are lifted for this key, Shift
    /// set as a US keyboard needs it, then all put back.
    fn key_down(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.host_key {
            self.host_key_used = true;
            return self.host_shortcut(key, window, cx);
        }
        let Some((code, shift)) = keymap::symbol(key) else {
            if let Some(code) = keymap::scan_code(key) {
                self.send(&code.bytes(true));
            }
            return;
        };
        let held = self.modifiers;
        let mut bytes = Vec::new();
        if held.control {
            bytes.extend(LEFT_CONTROL.bytes(false));
        }
        if held.alt {
            bytes.extend(LEFT_ALT.bytes(false));
        }
        if held.shift != shift {
            bytes.extend(LEFT_SHIFT.bytes(shift));
        }
        bytes.extend(code.bytes(true));
        bytes.extend(code.bytes(false));
        if held.shift != shift {
            bytes.extend(LEFT_SHIFT.bytes(held.shift));
        }
        if held.alt {
            bytes.extend(LEFT_ALT.bytes(true));
        }
        if held.control {
            bytes.extend(LEFT_CONTROL.bytes(true));
        }
        self.send(&bytes);
    }

    /// Control, Shift and Alt come as modifier changes, not key presses. The right Control
    /// key is the host key: it stays with the window.
    fn modifiers(&mut self, modifiers: Modifiers) {
        let mut forwarded = modifiers;
        if modifiers.control && !self.modifiers.control && host::right_control_down() {
            self.host_key = true;
            self.host_key_used = false;
        }
        if self.host_key {
            forwarded.control = self.modifiers.control;
            if !modifiers.control {
                self.host_key = false;
                forwarded.control = false;
                // Pressed alone, it gives the mouse back.
                if !self.host_key_used {
                    self.release_mouse();
                }
            }
        }
        let changes = [
            (self.modifiers.control, forwarded.control, LEFT_CONTROL),
            (self.modifiers.shift, forwarded.shift, LEFT_SHIFT),
            (self.modifiers.alt, forwarded.alt, LEFT_ALT),
        ];
        for (before, now, code) in changes {
            if before != now {
                self.send(&code.bytes(now));
            }
        }
        self.modifiers = forwarded;
    }

    fn host_shortcut(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let command = match key {
            "f" => Command::Fullscreen,
            "p" if self.machine.lock().paused() => Command::Resume,
            "p" => Command::Pause,
            "r" => Command::Reset,
            "h" => Command::Shutdown,
            "e" => Command::Screenshot,
            "q" => Command::Close,
            "g" => Command::AutoResize(!self.auto_resize),
            "c" => {
                if self.scale_to_fit {
                    Command::ActualSize
                } else {
                    Command::ScaleToFit
                }
            }
            "delete" => Command::CtrlAltDelete,
            _ => return,
        };
        self.run(command, window, cx);
    }

    fn chord(&self, keys: &[ScanCode]) {
        let mut bytes: Vec<u8> = keys.iter().flat_map(|key| key.bytes(true)).collect();
        bytes.extend(keys.iter().rev().flat_map(|key| key.bytes(false)));
        self.send(&bytes);
    }

    // --- Mouse ---

    fn absolute_mouse(&self) -> bool {
        self.machine
            .lock()
            .keyboard
            .as_ref()
            .is_some_and(|keyboard| keyboard.absolute_mouse())
    }

    fn chrome(&self, window: &Window) -> (f32, f32) {
        if window.is_fullscreen() {
            (0.0, 0.0)
        } else {
            (BAR_HEIGHT, STATUS_HEIGHT)
        }
    }

    /// The guest picture in window pixels (left, top, width, height) and window pixels per
    /// guest pixel: scaled to fit, or one guest pixel per screen pixel.
    fn picture(&self, window: &Window) -> Option<((f32, f32, f32, f32), f32)> {
        let (width, height) = self.resolution?;
        let (top_bar, status) = self.chrome(window);
        let viewport = window.viewport_size();
        let area_width = f32::from(viewport.width);
        let area_height = f32::from(viewport.height) - top_bar - status;
        let scale = if self.scale_to_fit {
            (area_width / width as f32).min(area_height / height as f32)
        } else {
            1.0 / window.scale_factor()
        };
        if scale <= 0.0 {
            return None;
        }
        let (shown_width, shown_height) = (width as f32 * scale, height as f32 * scale);
        let left = (area_width - shown_width) / 2.0;
        let top = top_bar + (area_height - shown_height) / 2.0;
        Some(((left, top, shown_width, shown_height), scale))
    }

    fn guest_position(&self, position: Point<Pixels>, window: &Window) -> Option<(f32, f32)> {
        let ((left, top, _, _), scale) = self.picture(window)?;
        let (width, height) = self.resolution?;
        let x = ((f32::from(position.x) - left) / scale).clamp(0.0, width as f32 - 1.0);
        let y = ((f32::from(position.y) - top) / scale).clamp(0.0, height as f32 - 1.0);
        Some((x, y))
    }

    fn send_pointer(&self, absolute: (u16, u16), relative: (i16, i16), wheel: i8) {
        if let Some(keyboard) = self.machine.lock().keyboard.clone() {
            keyboard.pointer(absolute, relative, self.buttons, wheel);
        }
    }

    /// A pointer event. An absolute guest gets the position wherever the pointer is; a
    /// relative one only while captured, as the move since the screen's center.
    fn pointer(&mut self, position: Point<Pixels>, wheel: i8, window: &Window) {
        let Some((width, height)) = self.resolution else {
            return;
        };
        if self.absolute_mouse() {
            let Some((x, y)) = self.guest_position(position, window) else {
                return;
            };
            let absolute = (
                (x / (width as f32 - 1.0).max(1.0) * 65535.0) as u16,
                (y / (height as f32 - 1.0).max(1.0) * 65535.0) as u16,
            );
            self.pointer = (x, y);
            return self.send_pointer(absolute, (0, 0), wheel);
        }
        if !self.captured {
            return;
        }
        let Some(((screen_center, window_center), (_, scale))) =
            self.capture_center.zip(self.picture(window))
        else {
            return;
        };
        let moved_x = f32::from(position.x) - f32::from(window_center.x);
        let moved_y = f32::from(position.y) - f32::from(window_center.y);
        // The event our own recentering causes: no move at all.
        let still = moved_x.abs() < 0.5 && moved_y.abs() < 0.5;
        if still && wheel == 0 {
            return;
        }
        let dx = self.remainder.0 + if still { 0.0 } else { moved_x / scale };
        let dy = self.remainder.1 + if still { 0.0 } else { moved_y / scale };
        let relative = (dx.trunc() as i16, dy.trunc() as i16);
        self.remainder = (dx - f32::from(relative.0), dy - f32::from(relative.1));
        if relative != (0, 0) || wheel != 0 {
            self.send_pointer((0, 0), relative, wheel);
        }
        // Back to the center, so the pointer never runs into the screen's edge.
        if !still {
            self.cursor.move_to(screen_center);
        }
    }

    fn capture_mouse(&mut self, window: &Window) {
        let Some(((left, top, width, height), _)) = self.picture(window) else {
            return;
        };
        let Some((center, (x, y))) =
            self.cursor.confine((left, top, width, height), window.scale_factor())
        else {
            return;
        };
        self.cursor.hide();
        self.cursor.move_to(center);
        self.capture_center = Some((center, point(px(x), px(y))));
        self.remainder = (0.0, 0.0);
        self.captured = true;
        self.notify_user("Mouse captured: press Right Ctrl to release it");
    }

    fn release_mouse(&mut self) {
        if self.captured {
            self.captured = false;
            self.capture_center = None;
            self.cursor.release();
            self.cursor.show();
        }
    }

    fn button(&mut self, button: MouseButton, pressed: bool, position: Point<Pixels>, window: &Window) {
        let bit = match button {
            MouseButton::Left => 1,
            MouseButton::Right => 2,
            MouseButton::Middle => 4,
            _ => return,
        };
        // The click that captures a relative mouse stays with the window.
        if pressed && !self.captured && !self.absolute_mouse() {
            return self.capture_mouse(window);
        }
        if pressed {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        self.pointer(position, 0, window);
    }

    fn hover(&mut self, hovered: bool) {
        self.hovered = hovered;
        self.update_pointer();
    }

    /// Over the screen of an absolute guest, only the guest's pointer shows: as the host
    /// cursor when the virtio GPU hands it over, else drawn by the guest in its picture.
    fn update_pointer(&mut self) {
        if self.captured {
            return;
        }
        let absolute = self.hovered && self.absolute_mouse();
        let guest_cursor = absolute && self.source == Source::Gpu && self.pointer_serial.is_some();
        self.cursor.show_guest(guest_cursor);
        if absolute && !guest_cursor {
            self.cursor.hide();
        } else {
            self.cursor.show();
        }
    }

    // --- Commands ---

    fn run(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        match command {
            Command::Pause => {
                self.release_mouse();
                self.machine.set_paused(true);
            }
            Command::Resume => self.machine.set_paused(false),
            Command::Reset => self.machine.restart(),
            Command::Shutdown => {
                if !self.machine.acpi_shutdown() {
                    self.notify_user("The guest ignores the power button: no ACPI system running");
                }
            }
            Command::PowerOff => self.machine.power_off(),
            Command::Close => {
                self.machine.power_off();
                window.remove_window();
            }
            Command::Screenshot => {
                let message = self.screenshot().unwrap_or_else(|err| format!("No screenshot: {err}"));
                self.notify_user(message);
            }
            Command::Fullscreen => {
                if !window.is_fullscreen() {
                    self.notify_user("Full screen: Right Ctrl+F to leave");
                }
                window.toggle_fullscreen();
            }
            Command::ScaleToFit => self.scale_to_fit = true,
            Command::ActualSize => self.scale_to_fit = false,
            Command::AutoResize(on) => {
                self.auto_resize = on;
                self.wanted_size = None;
            }
            Command::Resolution(width, height) => {
                let gpu = {
                    let mut state = self.machine.lock();
                    state.resolution = (width, height);
                    state.gpu.clone().filter(Display::active)
                };
                match gpu {
                    Some(gpu) => {
                        // A chosen size stays: the window's size no longer drives it.
                        self.auto_resize = false;
                        gpu.request_size(width, height);
                        self.notify_user(format!("Display set to {width}x{height}; View > Auto-resize turns following the window back on"));
                    }
                    None => self.notify_user(format!("{width}x{height} at the next start: Machine > Reset")),
                }
            }
            Command::InsertDisc => self.choose_disc(window, cx),
            Command::EjectDisc => match self.machine.change_disc(None) {
                Ok(()) => self.notify_user("Disc ejected"),
                Err(err) => self.notify_user(err),
            },
            Command::ReleaseMouse => self.release_mouse(),
            Command::Mute(muted) => {
                if let Some(speaker) = &self.machine.lock().speaker {
                    speaker.set_muted(muted);
                }
            }
            Command::CtrlAltDelete => self.chord(&[LEFT_CONTROL, LEFT_ALT, DELETE]),
            Command::CtrlAltBackspace => {
                self.chord(&[LEFT_CONTROL, LEFT_ALT, ScanCode::plain(0x0E)]);
            }
            Command::CtrlAltF(number) => {
                if let Some(key) = keymap::scan_code(&format!("f{number}")) {
                    self.chord(&[LEFT_CONTROL, LEFT_ALT, key]);
                }
            }
            Command::Clipboard(mode) => self.machine.lock().clipboard_mode = mode,
            Command::CopyMountLine => {
                clipboard::copy(&format!(
                    "sudo mkdir -p /mnt/{tag} && sudo mount -t 9p -o trans=virtio,version=9p2000.L,msize=524288 {tag} /mnt/{tag}",
                    tag = machine::SHARE_TAG
                ));
                self.notify_user("Mount command copied: paste it in a guest terminal (Ctrl+Shift+V)");
            }
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn choose_disc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Insert".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |view, cx| {
                let name = file_name(&path);
                match view.machine.change_disc(Some(path)) {
                    Ok(()) => view.notify_user(format!("{name} inserted")),
                    Err(err) => view.notify_user(err),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Saves the screen as a PNG in Pictures\VirtualMachine; returns where.
    fn screenshot(&self) -> Result<String, String> {
        let (width, height) = self.resolution.ok_or("the screen is off")?;
        let shown = self.image.as_ref().and_then(|image| image.as_bytes(0));
        let mut pixels = shown.ok_or("the screen is off")?.to_vec();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2); // BGRA to RGBA.
        }
        let home = std::env::var_os("USERPROFILE").ok_or("no user folder")?;
        let dir = PathBuf::from(home).join("Pictures").join("VirtualMachine");
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
        let path = dir.join(format!("{}-{seconds}.png", self.name));
        image::save_buffer(&path, &pixels, width, height, image::ExtendedColorType::Rgba8)
            .map_err(|err| err.to_string())?;
        Ok(format!("Screenshot saved to {}", path.display()))
    }

    fn items(&self, menu: Menu, window: &Window) -> Vec<Option<Item>> {
        let state = self.machine.lock();
        let (running, paused) = (state.running, state.paused());
        let gpu = state.gpu.clone().filter(Display::active);
        // With the virtio GPU, the size shown now; else the one the next start uses.
        let resolution = gpu.as_ref().map_or(state.resolution, Display::size);
        let cdrom = state.cdrom.as_deref().map(file_name);
        let muted = state.speaker.as_ref().map(audio::Speaker::muted);
        let (clipboard_mode, shared_folder) = (state.clipboard_mode, state.shared_folder.as_deref().map(file_name));
        drop(state);
        let enable = |entry: Option<Item>, enabled: bool| entry.map(|item| Item { enabled, ..item });
        let check = |entry: Option<Item>, checked: bool| entry.map(|item| Item { checked, ..item });
        match menu {
            Menu::Machine => vec![
                if paused {
                    item("Resume", "Right Ctrl+P", Command::Resume)
                } else {
                    enable(item("Pause", "Right Ctrl+P", Command::Pause), running)
                },
                enable(item("Reset", "Right Ctrl+R", Command::Reset), running),
                None,
                enable(item("ACPI shutdown", "Right Ctrl+H", Command::Shutdown), running),
                enable(item("Power off", "", Command::PowerOff), running),
                None,
                enable(item("Take screenshot", "Right Ctrl+E", Command::Screenshot), self.resolution.is_some()),
                None,
                item("Close", "Right Ctrl+Q", Command::Close),
            ],
            Menu::View => {
                let mut items = vec![
                    check(item("Full screen", "Right Ctrl+F", Command::Fullscreen), window.is_fullscreen()),
                    None,
                    check(item("Scale to fit", "Right Ctrl+C", Command::ScaleToFit), self.scale_to_fit),
                    check(item("Actual size", "Right Ctrl+C", Command::ActualSize), !self.scale_to_fit),
                    None,
                    enable(
                        check(
                            item("Auto-resize guest display", "Right Ctrl+G", Command::AutoResize(!self.auto_resize)),
                            self.auto_resize,
                        ),
                        gpu.is_some(),
                    ),
                    None,
                ];
                items.extend(RESOLUTIONS.iter().map(|&(width, height)| {
                    check(
                        item(format!("{width} x {height}"), "", Command::Resolution(width, height)),
                        resolution == (width, height),
                    )
                }));
                items
            }
            Menu::Devices => vec![
                item("Insert disc image...", "", Command::InsertDisc),
                enable(
                    item(
                        match &cdrom {
                            Some(name) => format!("Eject {name}"),
                            None => "Eject".to_owned(),
                        },
                        "",
                        Command::EjectDisc,
                    ),
                    cdrom.is_some(),
                ),
                None,
                enable(
                    check(item("Mute sound", "", Command::Mute(muted != Some(true))), muted == Some(true)),
                    muted.is_some(),
                ),
                None,
                enable(
                    item(
                        match &shared_folder {
                            Some(name) => format!("Copy mount command for {name}"),
                            None => "No shared folder (Settings)".to_owned(),
                        },
                        "",
                        Command::CopyMountLine,
                    ),
                    shared_folder.is_some(),
                ),
                None,
            ]
            .into_iter()
            .chain(clipboard::Mode::ALL.into_iter().map(|mode| {
                check(
                    item(format!("Shared clipboard: {}", mode.label()), "", Command::Clipboard(mode)),
                    clipboard_mode == mode,
                )
            }))
            .collect(),
            Menu::Input => vec![
                enable(item("Release mouse", "Right Ctrl", Command::ReleaseMouse), self.captured),
                None,
                enable(item("Send Ctrl+Alt+Del", "Right Ctrl+Del", Command::CtrlAltDelete), running),
                enable(item("Send Ctrl+Alt+Backspace", "", Command::CtrlAltBackspace), running),
                enable(item("Send Ctrl+Alt+F1", "", Command::CtrlAltF(1)), running),
                enable(item("Send Ctrl+Alt+F2", "", Command::CtrlAltF(2)), running),
                enable(item("Send Ctrl+Alt+F3", "", Command::CtrlAltF(3)), running),
            ],
        }
    }

    // --- Rendering ---

    fn render_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (status, running, paused) = {
            let state = self.machine.lock();
            (state.status.clone(), state.running, state.paused())
        };
        let state_text = if paused { "Paused".to_owned() } else { status };
        let titles = Menu::ALL.iter().map(|&menu| {
            let open = self.open_menu == Some(menu);
            div()
                .id(menu.title())
                .w(px(MENU_WIDTH))
                .h(px(28.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .text_sm()
                .text_color(color(0xd4d4d4))
                .cursor_pointer()
                .when(open, |this| this.bg(color(0x2e2e2e)))
                .hover(|style| style.bg(color(0x2a2a2a)))
                .child(menu.title())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_menu = if this.open_menu == Some(menu) { None } else { Some(menu) };
                    cx.notify();
                }))
        });
        h_flex()
            .flex_shrink_0()
            .h(px(BAR_HEIGHT))
            .pl_3()
            .bg(color(0x1f1f1f))
            .border_b_1()
            .border_color(color(0x2e2e2e))
            .child(
                h_flex()
                    .w(px(BRAND_WIDTH - 12.0))
                    .gap_2()
                    .overflow_hidden()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("VirtualMachine"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(color(0x9d9d9d))
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(self.name.clone()),
                    ),
            )
            .children(titles)
            .child(div().flex_1().h_full().window_control_area(WindowControlArea::Drag))
            .child(
                div()
                    .mr_2()
                    .text_xs()
                    .text_color(if running && !paused { color(0x4ade80) } else { color(0xfbbf24) })
                    .child(state_text),
            )
            .child(window_controls(window))
    }

    fn render_menu(&self, menu: Menu, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let index = Menu::ALL.iter().position(|&entry| entry == menu).unwrap_or(0);
        let left = BRAND_WIDTH + MENU_WIDTH * index as f32;
        let rows = self.items(menu, window).into_iter().enumerate().map(|(row, entry)| {
            let Some(entry) = entry else {
                return div().h(px(1.0)).my_1().bg(color(0x2e2e2e)).into_any_element();
            };
            let command = entry.command;
            h_flex()
                .id(("menu-item", row))
                .h(px(28.0))
                .px_2()
                .gap_2()
                .rounded_md()
                .text_sm()
                .map(|this| {
                    if entry.enabled {
                        this.text_color(color(0xececec))
                            .cursor_pointer()
                            .hover(|style| style.bg(color(0x2e2e2e)))
                            .on_click(cx.listener(move |this, _, window, cx| this.run(command, window, cx)))
                    } else {
                        this.text_color(color(0x5a5a5a))
                    }
                })
                .child(div().w(px(14.0)).child(if entry.checked { "✓" } else { "" }))
                .child(div().flex_1().child(entry.label))
                .child(div().text_xs().text_color(color(0x6b6b6b)).child(entry.shortcut))
                .into_any_element()
        });
        div()
            .absolute()
            .top(px(BAR_HEIGHT - 2.0))
            .left(px(left))
            .w(px(280.0))
            .p_1()
            .rounded_lg()
            .border_1()
            .border_color(color(0x2e2e2e))
            .bg(color(0x1f1f1f))
            .shadow_lg()
            .children(rows)
    }

    fn render_status(&self, window: &Window) -> impl IntoElement {
        let notice = self
            .notice
            .as_ref()
            .filter(|(_, at)| at.elapsed() < NOTICE_TIME)
            .map(|(text, _)| text.clone());
        let focused = self.focus.is_focused(window);
        let hint: SharedString = notice.unwrap_or_else(|| {
            if focused {
                "Keyboard to the machine · Right Ctrl is the host key".into()
            } else {
                "Click the screen to use the machine".into()
            }
        });
        let mouse = if self.absolute_mouse() {
            "Mouse integrated"
        } else if self.captured {
            "Mouse captured · Right Ctrl releases"
        } else {
            "Click to capture the mouse"
        };
        let cdrom = self
            .machine
            .lock()
            .cdrom
            .as_deref()
            .map_or_else(|| "No disc".to_owned(), file_name);
        let resolution = self
            .resolution
            .map_or_else(|| "No signal".to_owned(), |(width, height)| format!("{width}x{height}"));
        let field = |text: String| {
            div()
                .px_2()
                .border_l_1()
                .border_color(color(0x2e2e2e))
                .whitespace_nowrap()
                .child(text)
        };
        h_flex()
            .flex_shrink_0()
            .h(px(STATUS_HEIGHT))
            .pl_3()
            .bg(color(0x1f1f1f))
            .border_t_1()
            .border_color(color(0x2e2e2e))
            .text_xs()
            .text_color(color(0x9d9d9d))
            .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(hint))
            .child(field(format!("DVD: {cdrom}")))
            .child(field(mouse.to_owned()))
            .child(field(resolution))
    }
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

impl Render for VmWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fullscreen = window.is_fullscreen();
        let paused = self.machine.lock().paused();
        let picture = self.image.clone().map(|image| {
            let shown = img(ImageSource::Render(image));
            match (self.scale_to_fit, self.resolution) {
                (false, Some((width, height))) => {
                    let scale = window.scale_factor();
                    shown.w(px(width as f32 / scale)).h(px(height as f32 / scale)).flex_shrink_0()
                }
                _ => shown.size_full().object_fit(ObjectFit::Contain),
            }
        });
        let screen = div()
            .id("screen")
            .track_focus(&self.focus)
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .bg(gpui_kit::black())
            .on_hover(cx.listener(|this, hovered: &bool, _, _| this.hover(*hovered)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.key_down(&event.keystroke.key, window, cx);
                cx.stop_propagation();
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, _, cx| {
                this.key_up(&event.keystroke.key);
                cx.stop_propagation();
            }))
            .on_modifiers_changed(cx.listener(|this, event: &ModifiersChangedEvent, _, _| {
                this.modifiers(event.modifiers);
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, _| {
                this.pointer(event.position, 0, window);
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, _| {
                // GPUI reports lines (3 per notch on Windows); the guest scrolls its own lines
                // per click, so one notch must be one click. Fractions add up across events.
                let notches = match event.delta {
                    ScrollDelta::Lines(lines) => lines.y / this.wheel_lines,
                    ScrollDelta::Pixels(pixels) => f32::from(pixels.y) / WHEEL_PIXELS,
                };
                this.wheel += notches;
                let clicks = this.wheel.trunc().clamp(-8.0, 8.0);
                this.wheel -= clicks;
                if clicks != 0.0 {
                    this.pointer(event.position, clicks as i8, window);
                }
            }))
            .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                window.focus(&this.focus, cx);
                if this.open_menu.take().is_some() {
                    cx.notify();
                    return;
                }
                this.button(event.button, true, event.position, window);
            }))
            .map(|this| {
                [MouseButton::Left, MouseButton::Right, MouseButton::Middle]
                    .into_iter()
                    .fold(this, |this, button| {
                        this.on_mouse_up(
                            button,
                            cx.listener(move |this, event: &MouseUpEvent, window, _| {
                                this.button(button, false, event.position, window);
                            }),
                        )
                    })
            })
            .map(|this| match picture {
                Some(picture) => this.child(picture),
                None => this.child(div().text_sm().text_color(color(0x6b6b6b)).child("No signal")),
            })
            .when(paused, |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(gpui_kit::black().opacity(0.55))
                        .text_lg()
                        .text_color(color(0xececec))
                        .child("Paused · Right Ctrl+P to resume"),
                )
            });
        let menu = self
            .open_menu
            .map(|menu| self.render_menu(menu, window, cx).into_any_element());
        let bar = (!fullscreen).then(|| self.render_bar(window, cx).into_any_element());
        let status = (!fullscreen).then(|| self.render_status(window).into_any_element());
        v_flex()
            .relative()
            .size_full()
            .bg(color(0x181818))
            .text_color(color(0xececec))
            .children(bar)
            .child(screen)
            .children(status)
            .children(menu)
    }
}

/// Minimize, maximize and close, as Windows draws them.
fn window_controls(window: &Window) -> impl IntoElement {
    let control = |id: &'static str, label: &'static str, area: WindowControlArea| {
        let hover = if area == WindowControlArea::Close {
            color(0xc42b1c)
        } else {
            color(0x2a2a2a)
        };
        div()
            .id(id)
            .w(px(44.0))
            .h(px(BAR_HEIGHT))
            .flex()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(color(0x9d9d9d))
            .hover(move |style| style.bg(hover).text_color(gpui_kit::white()))
            .window_control_area(area)
            .child(label)
    };
    h_flex()
        .child(control("minimize", "–", WindowControlArea::Min))
        .child(control(
            "maximize",
            if window.is_maximized() { "❐" } else { "☐" },
            WindowControlArea::Max,
        ))
        .child(control("close", "✕", WindowControlArea::Close))
}

const USAGE: &str = "usage: virtualmachine --machine [--name NAME] [--cdrom image.iso] [--disk image.qcow2] [--disk2 image.qcow2] [--boot auto|cdrom|disk] [--memory MB] [--cpus N] [--resolution WxH] [--refresh HZ] [--no-network] [--mac 52:54:00:12:34:56] [--cable-disconnected] [--forward tcp|udp:HOST-IP:HOST-PORT:GUEST-PORT]... [--uefi] [--vars vars.qcow2] [--no-audio] [--share FOLDER] [--clipboard disabled|host-to-guest|guest-to-host|bidirectional] [--graphics virtio-gpu|bochs|vga] [--storage ahci|ide] [--pointing tablet|ps2] [--serial FILE] [--3d]";

/// The command line.
struct Arguments {
    name: String,
    cdrom: Option<PathBuf>,
    disk: Option<PathBuf>,
    /// A second hard disk, after the first.
    disk2: Option<PathBuf>,
    boot_order: BootOrder,
    memory_mb: u64,
    cpus: u32,
    resolution: (u32, u32),
    /// The guest monitor's refresh rate; none follows the host's.
    refresh_hz: Option<u32>,
    network: bool,
    mac: Option<[u8; 6]>,
    cable_connected: bool,
    port_forwards: Vec<PortForward>,
    /// Boot OVMF (UEFI) rather than SeaBIOS, its variables in `vars`.
    uefi: bool,
    vars: Option<PathBuf>,
    audio: bool,
    share: Option<PathBuf>,
    clipboard: clipboard::Mode,
    graphics: Graphics,
    /// What the disk and CD/DVD drive hang on.
    storage: StorageController,
    /// 3D acceleration (virgl) on the virtio GPU.
    virgl: bool,
    pointing: Pointing,
    /// Where COM1's output goes; nowhere when none.
    serial: Option<PathBuf>,
}

/// `52:54:00:12:34:56`, or the same without separators.
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let digits: String = text.chars().filter(|c| !matches!(c, ':' | '-')).collect();
    if digits.len() != 12 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (index, byte) in mac.iter_mut().enumerate() {
        *byte = u8::from_str_radix(digits.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    // A multicast address is no card's.
    (mac[0] & 1 == 0).then_some(mac)
}

/// `tcp:127.0.0.1:8080:80`: protocol, host address and port, guest port.
fn parse_forward(text: &str) -> Option<PortForward> {
    let mut parts = text.split(':');
    let protocol = match parts.next()? {
        "tcp" => Protocol::Tcp,
        "udp" => Protocol::Udp,
        _ => return None,
    };
    let address = parts.next()?.parse().ok()?;
    let host_port = parts.next()?.parse().ok()?;
    let guest_port = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some(PortForward {
        protocol,
        host: std::net::SocketAddrV4::new(address, host_port),
        guest_port,
    })
}

fn parse_arguments(arguments: Vec<String>) -> Result<Arguments, String> {
    let mut parsed = Arguments {
        name: "Machine".into(),
        cdrom: None,
        disk: None,
        disk2: None,
        boot_order: BootOrder::Automatic,
        memory_mb: 2048,
        cpus: 1,
        resolution: virtualmachine_engine::devices::display::DEFAULT_RESOLUTION,
        refresh_hz: None,
        network: true,
        mac: None,
        cable_connected: true,
        port_forwards: Vec::new(),
        uefi: false,
        vars: None,
        audio: true,
        share: None,
        clipboard: clipboard::Mode::default(),
        graphics: Graphics::Bochs,
        storage: StorageController::Ahci,
        virgl: false,
        pointing: Pointing::UsbTablet,
        serial: None,
    };
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let mut value = || {
            arguments
                .next()
                .ok_or_else(|| format!("{argument} needs a value\n{USAGE}"))
        };
        match argument.as_str() {
            "--name" => parsed.name = value()?,
            "--no-network" => parsed.network = false,
            "--uefi" => parsed.uefi = true,
            "--3d" => parsed.virgl = true,
            "--vars" => parsed.vars = Some(value()?.into()),
            "--no-audio" => parsed.audio = false,
            "--cdrom" => parsed.cdrom = Some(value()?.into()),
            "--disk" => parsed.disk = Some(value()?.into()),
            "--disk2" => parsed.disk2 = Some(value()?.into()),
            "--serial" => parsed.serial = Some(value()?.into()),
            "--cable-disconnected" => parsed.cable_connected = false,
            "--mac" => {
                parsed.mac = Some(parse_mac(&value()?).ok_or_else(|| format!("--mac takes a MAC address\n{USAGE}"))?);
            }
            "--forward" => {
                let forward = parse_forward(&value()?)
                    .ok_or_else(|| format!("--forward takes tcp|udp:HOST-IP:HOST-PORT:GUEST-PORT\n{USAGE}"))?;
                parsed.port_forwards.push(forward);
            }
            "--boot" => {
                parsed.boot_order = match value()?.as_str() {
                    "auto" => BootOrder::Automatic,
                    "cdrom" => BootOrder::CdromFirst,
                    "disk" => BootOrder::DiskFirst,
                    _ => return Err(format!("--boot takes auto, cdrom or disk\n{USAGE}")),
                };
            }
            "--pointing" => {
                parsed.pointing = match value()?.as_str() {
                    "tablet" => Pointing::UsbTablet,
                    "ps2" => Pointing::Ps2Mouse,
                    _ => return Err(format!("--pointing takes tablet or ps2\n{USAGE}")),
                };
            }
            "--share" => parsed.share = Some(value()?.into()),
            "--clipboard" => {
                parsed.clipboard = clipboard::Mode::parse(&value()?)
                    .ok_or_else(|| format!("--clipboard takes disabled, host-to-guest, guest-to-host or bidirectional
{USAGE}"))?;
            }
            "--graphics" => {
                parsed.graphics = match value()?.as_str() {
                    "virtio-gpu" => Graphics::VirtioGpu,
                    "bochs" => Graphics::Bochs,
                    "vga" => Graphics::StandardVga,
                    _ => return Err(format!("--graphics takes virtio-gpu, bochs or vga\n{USAGE}")),
                };
            }
            "--storage" => {
                parsed.storage = match value()?.as_str() {
                    "ahci" => StorageController::Ahci,
                    "ide" => StorageController::Ide,
                    _ => return Err(format!("--storage takes ahci or ide\n{USAGE}")),
                };
            }
            "--memory" => {
                parsed.memory_mb = value()?
                    .parse()
                    .map_err(|_| format!("--memory takes megabytes\n{USAGE}"))?;
            }
            "--cpus" => {
                parsed.cpus = value()?
                    .parse()
                    .map_err(|_| format!("--cpus takes a number
{USAGE}"))?;
            }
            "--refresh" => {
                let hz: u32 = value()?
                    .parse()
                    .map_err(|_| format!("--refresh takes a rate in Hz\n{USAGE}"))?;
                parsed.refresh_hz = Some(hz);
            }
            "--resolution" => {
                let text = value()?;
                let (width, height) = text
                    .split_once('x')
                    .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
                    .ok_or_else(|| format!("--resolution takes WIDTHxHEIGHT\n{USAGE}"))?;
                parsed.resolution = (width, height);
            }
            _ => return Err(USAGE.into()),
        }
    }
    Ok(parsed)
}

fn fail(message: &str) -> ! {
    eprintln!("virtualmachine: {message}");
    std::process::exit(1);
}

/// Runs one machine in its window until the window closes. `arguments` follow `--machine`.
pub fn run(arguments: Vec<String>) {
    let arguments = parse_arguments(arguments).unwrap_or_else(|err| fail(&err));
    // The window opens on the main monitor; it follows the window afterwards.
    let follow_monitor = arguments.refresh_hz.is_none();
    if let Some(hz) = arguments.refresh_hz.or_else(|| host::refresh_rate(None)) {
        virtualmachine_engine::devices::display::set_refresh_rate(hz);
    }
    let firmware = Firmware::find(arguments.uefi, arguments.graphics).unwrap_or_else(|err| fail(&err));
    if !virtualmachine_engine::available() {
        fail("turn on \"Windows Hypervisor Platform\" in Windows features");
    }
    let (clipboard_events, guest_clipboard) = std::sync::mpsc::channel();
    // One pending wake-up is enough: the window then reads the latest picture.
    let (frames, frame_wakes) = async_channel::bounded(1);
    let setup = Setup {
        firmware,
        memory_mb: arguments.memory_mb,
        cpus: arguments.cpus,
        disk: arguments.disk,
        disk2: arguments.disk2,
        boot_order: arguments.boot_order,
        network: arguments.network,
        mac: arguments.mac,
        cable_connected: arguments.cable_connected,
        port_forwards: arguments.port_forwards,
        pointing: arguments.pointing,
        serial: arguments.serial,
        uefi_vars: arguments.vars,
        sound: arguments.audio.then(audio::Speaker::open),
        shared_folder: arguments.share.clone(),
        clipboard: clipboard_events,
        graphics: arguments.graphics,
        storage: arguments.storage,
        virgl: arguments.virgl,
        frames,
    };
    let machine = machine::spawn(setup, arguments.cdrom, arguments.resolution);
    {
        let mut state = machine.lock();
        state.clipboard_mode = arguments.clipboard;
        state.shared_folder = arguments.share;
    }
    clipboard::spawn(machine.clone(), guest_clipboard);
    let name: SharedString = arguments.name.into();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let closing = machine.clone();
            cx.on_window_closed(move |cx, _| {
                if cx.windows().is_empty() {
                    closing.power_off();
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(
                None,
                size(px(1024.0), px(768.0 + BAR_HEIGHT + STATUS_HEIGHT)),
                cx,
            );
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(format!("{name} - VirtualMachine").into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                app_id: Some("virtualmachine-vm".into()),
                // Opaque: GPUI's renderer is patched to clear to black (patches/). A
                // transparent window gets a DWM accent that flashes around it.
                window_background: WindowBackgroundAppearance::Opaque,
                ..Default::default()
            };
            let opened = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| VmWindow::new(machine.clone(), name.clone(), frame_wakes.clone(), follow_monitor, window, cx))
            });
            if let Err(err) = opened {
                eprintln!("virtualmachine-vm: cannot open the window: {err}");
                cx.quit();
            }
        });
}

#[cfg(test)]
mod tests {
    // Not a glob: GPUI's prelude has its own `test` attribute.
    use super::{Arguments, BootOrder, Graphics, Pointing, Protocol, StorageController, parse_arguments};

    fn parse(arguments: &[&str]) -> Result<Arguments, String> {
        parse_arguments(arguments.iter().map(|argument| (*argument).to_owned()).collect())
    }

    #[test]
    fn graphics_controller_from_the_command_line() {
        assert_eq!(parse(&[]).unwrap().graphics, Graphics::Bochs);
        assert_eq!(parse(&["--graphics", "virtio-gpu"]).unwrap().graphics, Graphics::VirtioGpu);
        assert_eq!(parse(&["--graphics", "bochs"]).unwrap().graphics, Graphics::Bochs);
        assert_eq!(parse(&["--graphics", "vga"]).unwrap().graphics, Graphics::StandardVga);
        assert!(parse(&["--graphics", "cirrus"]).is_err());
        assert!(parse(&["--graphics"]).is_err());
        assert!(!parse(&[]).unwrap().virgl);
        assert!(parse(&["--graphics", "virtio-gpu", "--3d"]).unwrap().virgl);
    }

    #[test]
    fn network_settings_from_the_command_line() {
        let parsed = parse(&["--mac", "52:54:00:ab:cd:ef", "--cable-disconnected", "--forward", "tcp:127.0.0.1:2222:22", "--forward", "udp:0.0.0.0:5353:53"]).unwrap();
        assert_eq!(parsed.mac, Some([0x52, 0x54, 0, 0xAB, 0xCD, 0xEF]));
        assert!(!parsed.cable_connected);
        assert_eq!(parsed.port_forwards.len(), 2);
        assert_eq!((parsed.port_forwards[0].protocol, parsed.port_forwards[0].host.port(), parsed.port_forwards[0].guest_port), (Protocol::Tcp, 2222, 22));
        assert_eq!(parsed.port_forwards[1].protocol, Protocol::Udp);
        assert!(parse(&["--mac", "01:00:00:00:00:00"]).is_err(), "multicast");
        assert!(parse(&["--mac", "52:54:00"]).is_err());
        assert!(parse(&["--forward", "tcp:localhost:1:2"]).is_err());
        assert!(parse(&["--forward", "sctp:127.0.0.1:1:2"]).is_err());
    }

    #[test]
    fn boot_order_and_pointing_from_the_command_line() {
        assert_eq!(parse(&[]).unwrap().boot_order, BootOrder::Automatic);
        assert_eq!(parse(&["--boot", "disk"]).unwrap().boot_order, BootOrder::DiskFirst);
        assert_eq!(parse(&["--boot", "cdrom"]).unwrap().boot_order, BootOrder::CdromFirst);
        assert!(parse(&["--boot", "floppy"]).is_err());
        assert_eq!(parse(&[]).unwrap().pointing, Pointing::UsbTablet);
        assert_eq!(parse(&["--pointing", "ps2"]).unwrap().pointing, Pointing::Ps2Mouse);
    }

    #[test]
    fn storage_controller_from_the_command_line() {
        assert_eq!(parse(&[]).unwrap().storage, StorageController::Ahci);
        assert_eq!(parse(&["--storage", "ide"]).unwrap().storage, StorageController::Ide);
        assert!(parse(&["--storage", "scsi"]).is_err());
    }
}
