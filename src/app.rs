//! The window: machines on the left, the one picked in the middle, its snapshots and log on
//! the right, the host at the bottom.

use std::collections::HashMap;
use std::io;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Sizable as _, Theme, ThemeMode, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::form::{FormEvent, Host, VmForm};
use crate::monitor::{self, Live, LiveMap};
use crate::settings::Settings;
use crate::theme::{Dark, Palette, alpha};
use crate::ui::{button, gib, icon, icon_button, memory_mb, primary_button, segment, segments, tooltip};
use crate::vm::{self, Graphics, Machine, SerialPort, Snapshot};

const TITLE_BAR_HEIGHT: f32 = 40.0;
const SIDEBAR_WIDTH: f32 = 290.0;
/// Narrowest a column of machine details gets before the columns stack.
const DETAILS_COLUMN: f32 = 300.0;
const PANEL_WIDTH: f32 = 310.0;
/// Width of a window button, as Windows draws them.
const CONTROL_WIDTH: f32 = 46.0;
const CLOSE_RED: u32 = 0xc42b1c;
const LOG_LINES: usize = 400;
/// A machine that ends this soon after its start failed to boot; its log says why.
const EARLY_EXIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq)]
enum Panel {
    Snapshots,
    Log,
}

pub struct VirtualMachine {
    machines: Vec<Machine>,
    selected: Option<String>,
    live: LiveMap,
    form: Option<Entity<VmForm>>,
    /// Preferences show in place of the machine.
    preferences: bool,
    panel: Panel,
    search: Entity<InputState>,
    snapshot_name: Entity<InputState>,
    snapshots: Vec<Snapshot>,
    log: Vec<SharedString>,
    /// Operations under way; buttons wait for them.
    busy: usize,
    error: Option<SharedString>,
    started: HashMap<String, Instant>,
    host: Host,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl VirtualMachine {
    pub fn new(settings: Settings, window: &mut Window, cx: &mut Context<Self>) -> Self {
        apply_theme(settings.dark, window, cx);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let snapshot_name = cx.new(|cx| InputState::new(window, cx).placeholder("Snapshot name"));
        let subscriptions = vec![
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&snapshot_name, window, |app, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    app.take_snapshot(window, cx);
                }
            }),
        ];
        let updates = monitor::spawn();
        let watch = cx.spawn(async move |this, cx| {
            while let Ok(live) = updates.recv().await {
                if this.update(cx, |app, cx| app.on_live(live, cx)).is_err() {
                    break;
                }
            }
        });
        let mut system = sysinfo::System::new();
        system.refresh_memory();
        let host = Host {
            memory_mb: (system.total_memory() / (1 << 20)) as u32,
            cpus: std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
        };
        let machines = vm::list();
        let mut app = Self {
            selected: machines.first().map(|machine| machine.id.clone()),
            machines,
            live: LiveMap::new(),
            form: None,
            preferences: false,
            panel: Panel::Snapshots,
            search,
            snapshot_name,
            snapshots: Vec::new(),
            log: Vec::new(),
            busy: 0,
            error: None,
            started: HashMap::new(),
            host,
            _tasks: vec![watch],
            _subscriptions: subscriptions,
        };
        app.refresh_selected(cx);
        app
    }

    fn machine(&self) -> Option<&Machine> {
        let id = self.selected.as_deref()?;
        self.machines.iter().find(|machine| machine.id == id)
    }

    fn select(&mut self, id: String, cx: &mut Context<Self>) {
        if self.selected.as_deref() != Some(&id) {
            self.selected = Some(id);
            self.snapshots.clear();
            self.refresh_selected(cx);
        }
        self.form = None;
        self.preferences = false;
        cx.notify();
    }

    fn reload(&mut self, select: Option<String>, cx: &mut Context<Self>) {
        self.machines = vm::list();
        let known = |id: &str| self.machines.iter().any(|machine| machine.id == id);
        self.selected = select
            .or_else(|| self.selected.clone())
            .filter(|id| known(id))
            .or_else(|| self.machines.first().map(|machine| machine.id.clone()));
        self.refresh_selected(cx);
        cx.notify();
    }

    /// Reads the snapshots and log of the machine shown.
    fn refresh_selected(&mut self, cx: &mut Context<Self>) {
        let Some(machine) = self.machine().cloned() else {
            self.snapshots.clear();
            self.log.clear();
            return;
        };
        self.read_log();
        cx.spawn(async move |this, cx| {
            let id = machine.id.clone();
            let snapshots = cx
                .background_spawn(async move { machine.snapshots().unwrap_or_default() })
                .await;
            this.update(cx, |app, cx| {
                if app.selected.as_deref() == Some(id.as_str()) {
                    app.snapshots = snapshots;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn read_log(&mut self) {
        self.log = self
            .machine()
            .map(|machine| machine.log_tail(LOG_LINES).into_iter().map(Into::into).collect())
            .unwrap_or_default();
    }

    fn on_live(&mut self, live: LiveMap, cx: &mut Context<Self>) {
        let stopped: Vec<String> = self.live.keys().filter(|id| !live.contains_key(*id)).cloned().collect();
        for id in &stopped {
            let early = self.started.remove(id).is_some_and(|at| at.elapsed() < EARLY_EXIT);
            if early && let Some(machine) = self.machines.iter().find(|machine| &machine.id == id) {
                let reason = machine
                    .log_tail(LOG_LINES)
                    .into_iter()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or_else(|| "no reason given".into());
                self.error = Some(format!("{} stopped at start: {reason}", machine.config.name).into());
            }
        }
        let selected_changed = self
            .selected
            .as_ref()
            .is_some_and(|id| self.live.contains_key(id) != live.contains_key(id));
        self.live = live;
        if selected_changed {
            self.refresh_selected(cx);
        } else if self.panel == Panel::Log && self.selected.as_ref().is_some_and(|id| self.live.contains_key(id)) {
            self.read_log();
        }
        cx.notify();
    }

    /// Runs blocking work off the window thread, then `done` with its result. Failures show
    /// in the status bar.
    fn run<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        self.busy += 1;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { work() }).await;
            this.update(cx, |app, cx| {
                app.busy -= 1;
                match result {
                    Ok(value) => done(app, value, cx),
                    Err(err) => app.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn confirm(
        &mut self,
        message: &str,
        detail: &str,
        yes: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_yes: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let answer = window.prompt(PromptLevel::Warning, message, Some(detail), &[yes, "Cancel"], cx);
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                this.update(cx, |app, cx| on_yes(app, cx)).ok();
            }
        })
        .detach();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let Some(machine) = self.machine().cloned() else {
            return;
        };
        self.error = None;
        let id = machine.id.clone();
        self.run(cx, move || machine.start(), move |app, _, cx| {
            app.started.insert(id.clone(), Instant::now());
            app.live.insert(id, Live::default());
            app.refresh_selected(cx);
        });
    }

    fn selected_live(&self) -> Option<&Live> {
        self.live.get(self.selected.as_deref()?)
    }

    /// Ends the machine's process, after asking. Pause, reset and ACPI shutdown are in the
    /// machine's own window.
    fn power_off(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(machine) = self.machine().cloned() else {
            return;
        };
        self.confirm(
            "Power off this machine?",
            "Like pulling the plug: work not saved in the guest is lost.",
            "Power off",
            window,
            cx,
            move |app, cx| app.run(cx, move || vm::stop_process(&machine), |_, (), _| {}),
        );
    }

    fn open_form(&mut self, editing: Option<Machine>, window: &mut Window, cx: &mut Context<Self>) {
        let skip = editing.as_ref().map(|machine| machine.id.clone());
        let taken = self
            .machines
            .iter()
            .filter(|machine| Some(&machine.id) != skip.as_ref())
            .map(|machine| machine.config.name.clone())
            .collect();
        let host = self.host;
        let form = cx.new(|cx| VmForm::new(editing, taken, host, window, cx));
        let events = cx.subscribe(&form, |app, _, event: &FormEvent, cx| {
            app.form = None;
            match event {
                FormEvent::Saved(id) => app.reload(Some(id.clone()), cx),
                FormEvent::Cancelled => cx.notify(),
            }
        });
        self._subscriptions.push(events);
        self.form = Some(form);
        self.preferences = false;
        cx.notify();
    }

    /// Lists a machine from elsewhere, picked by its `machine.json`.
    fn add_existing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Add".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |app, cx| {
                app.run(cx, move || vm::add_existing(&path), |app, id, cx| {
                    app.form = None;
                    app.preferences = false;
                    app.reload(Some(id), cx);
                });
            })
            .ok();
        })
        .detach();
    }

    /// Picks the default machine folder; none goes back to `~/VirtualMachine VMs`.
    fn set_machine_folder(&mut self, pick: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !pick {
            let mut settings = Settings::load();
            settings.machine_folder = None;
            settings.save();
            self.reload(None, cx);
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |app, cx| {
                let mut settings = Settings::load();
                settings.machine_folder = (folder != vm::default_root()).then_some(folder);
                settings.save();
                app.reload(None, cx);
            })
            .ok();
        })
        .detach();
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(machine) = self.machine().cloned() else {
            return;
        };
        let message = format!("Delete {}?", machine.config.name);
        self.confirm(
            &message,
            "Its folder, with its disks, snapshots and settings, is deleted for good. Disk images from elsewhere are kept.",
            "Delete",
            window,
            cx,
            move |app, cx| app.run(cx, move || machine.delete(), |app, (), cx| app.reload(None, cx)),
        );
    }

    fn take_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(machine) = self.machine().cloned() else {
            return;
        };
        if self.selected_live().is_some() {
            self.error = Some("Power off the machine to take a snapshot.".into());
            cx.notify();
            return;
        }
        let typed = self.snapshot_name.read(cx).value().trim().to_owned();
        let tag = if typed.is_empty() {
            // The first free "snapshot-N".
            (1..)
                .map(|n| format!("snapshot-{n}"))
                .find(|tag| self.snapshots.iter().all(|snapshot| &snapshot.tag != tag))
                .unwrap_or_default()
        } else {
            typed
        };
        if self.snapshots.iter().any(|snapshot| snapshot.tag == tag) {
            self.error = Some(format!("A snapshot is already named {tag}.").into());
            cx.notify();
            return;
        }
        self.run(cx, move || machine.take_snapshot(&tag), |app, (), cx| app.refresh_selected(cx));
        self.snapshot_name.update(cx, |state, cx| state.set_value("", window, cx));
    }

    /// Restores or deletes a snapshot of a stopped machine, after asking.
    fn snapshot_action(&mut self, tag: String, restore: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(machine) = self.machine().cloned() else {
            return;
        };
        let (message, detail, yes) = if restore {
            (
                format!("Restore {tag}?"),
                "The disk goes back to that moment; what happened since is lost.",
                "Restore",
            )
        } else {
            (format!("Delete {tag}?"), "The machine itself is not changed.", "Delete")
        };
        self.confirm(&message, detail, yes, window, cx, move |app, cx| {
            app.run(
                cx,
                move || match restore {
                    true => machine.restore_snapshot(&tag),
                    false => machine.delete_snapshot(&tag),
                },
                |app, (), cx| app.refresh_selected(cx),
            );
        });
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dark = !cx.global::<Dark>().0;
        apply_theme(dark, window, cx);
        let mut settings = Settings::load();
        settings.dark = dark;
        settings.save();
        cx.notify();
    }

    fn render_title_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let dark = cx.global::<Dark>().0;
        h_flex()
            .id("title-bar")
            .flex_shrink_0()
            .h(px(TITLE_BAR_HEIGHT))
            .w_full()
            .bg(p.side)
            .border_b_1()
            .border_color(p.border)
            .when(cfg!(target_os = "macos"), |this| this.pl(px(78.0)))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .pl(px(12.0))
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(22.0))
                            .rounded(px(6.0))
                            .bg(p.primary)
                            .child(icon("app/layers.svg", 13.0, p.on_primary)),
                    )
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(crate::APP_NAME)),
            )
            .child(drag_area())
            .child(
                icon_button("preferences", "app/settings.svg", &p)
                    .tooltip(tooltip("Preferences"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preferences = true;
                        this.form = None;
                        cx.notify();
                    })),
            )
            .child(
                icon_button("theme", if dark { "app/sun.svg" } else { "app/moon.svg" }, &p)
                    .mr_1()
                    .tooltip(tooltip(if dark { "Light mode" } else { "Dark mode" }))
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_theme(window, cx))),
            )
            .child(window_controls(window, &p))
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let query = self.search.read(cx).value().to_lowercase();
        let rows: Vec<AnyElement> = self
            .machines
            .iter()
            .filter(|machine| query.is_empty() || machine.config.name.to_lowercase().contains(&query))
            .map(|machine| self.render_row(machine, &p, cx))
            .collect();
        let running = self.live.len();
        let creating = self.form.as_ref().is_some_and(|form| !form.read(cx).is_editing());
        let empty_search = rows.is_empty() && !self.machines.is_empty();
        v_flex()
            .flex_shrink_0()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .bg(p.side)
            .border_r_1()
            .border_color(p.border)
            .child(
                div().p_2().child(
                    Input::new(&self.search)
                        .small()
                        .prefix(icon("app/search.svg", 14.0, p.text_faint)),
                ),
            )
            .child(
                h_flex()
                    .id("new-machine")
                    .mx_2()
                    .h(px(30.0))
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(creating, |this| this.bg(p.selected))
                    .hover(|style| style.bg(p.hover))
                    .child(icon("app/plus.svg", 15.0, p.text_dim))
                    .child("New machine")
                    .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
            )
            .child(
                h_flex()
                    .id("add-machine")
                    .mx_2()
                    .h(px(30.0))
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(p.hover))
                    .child(icon("app/folder-open.svg", 15.0, p.text_dim))
                    .child("Add existing machine")
                    .on_click(cx.listener(|this, _, window, cx| this.add_existing(window, cx))),
            )
            .child(
                h_flex()
                    .mt_3()
                    .mx_2()
                    .px_2()
                    .h(px(28.0))
                    .text_sm()
                    .text_color(p.text_dim)
                    .child("Machines")
                    .child(div().ml_1p5().text_xs().text_color(p.text_faint).child(format!(
                        "{} · {running} running",
                        self.machines.len()
                    ))),
            )
            .child(
                v_flex()
                    .id("machines")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .gap_1()
                    .children(rows)
                    .when(empty_search, |this| {
                        this.child(div().p_2().text_sm().text_color(p.text_faint).child("No machine matches."))
                    }),
            )
    }

    fn render_row(&self, machine: &Machine, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let selected =
            self.selected.as_deref() == Some(machine.id.as_str()) && self.form.is_none() && !self.preferences;
        let live = self.live.get(&machine.id);
        let config = &machine.config;
        let id = machine.id.clone();
        let hover = p.hover;
        h_flex()
            .id(SharedString::from(format!("machine-{}", machine.id)))
            .h(px(50.0))
            .px_2()
            .gap_2p5()
            .rounded_lg()
            .border_1()
            .cursor_pointer()
            .map(|this| {
                if selected {
                    this.bg(p.selected).border_color(p.border)
                } else {
                    this.border_color(transparent_black()).hover(move |style| style.bg(hover))
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| this.select(id.clone(), cx)))
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .size(px(30.0))
                    .rounded_md()
                    .bg(p.hover)
                    .child(icon(config.os.icon(), 16.0, p.text)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(config.name.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_faint)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(match live {
                                Some(live) => format!("Running · CPU {:.0}%", live.cpu),
                                None => format!("{} · {}", config.os.label(), memory_mb(config.memory_mb)),
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(48.0))
                    .rounded_full()
                    .bg(p.hover)
                    .child(icon("app/monitor.svg", 22.0, p.text)),
            )
            .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child("Create your first virtual machine"))
            .child(
                div()
                    .max_w(px(340.0))
                    .text_center()
                    .text_sm()
                    .text_color(p.text_dim)
                    .child("Pick an installer ISO: VirtualMachine guesses the system and sets memory, processors and disk."),
            )
            .child(
                div().pt_2().child(
                    primary_button("create-first", "app/plus.svg", "New machine", &p)
                        .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
                ),
            )
    }

    fn render_details(&self, machine: &Machine, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let live = self.live.get(&machine.id).copied();
        let off = live.is_none();
        let idle = self.busy == 0;
        let config = &machine.config;
        let toolbar = h_flex()
            .flex_wrap()
            .gap_1p5()
            .map(|this| match off {
                true => this.child(
                    primary_button("start", "app/play.svg", "Start", &p)
                        .when(idle, |this| this.on_click(cx.listener(|this, _, _, cx| this.start(cx)))),
                ),
                false => this.child(
                    button("power-off", "app/square.svg", "Power off", idle, &p)
                        .tooltip(tooltip("Pause, reset and shut down are in the machine's window"))
                        .on_click(cx.listener(|this, _, window, cx| this.power_off(window, cx))),
                ),
            })
            .child(div().w(px(1.0)).h(px(18.0)).mx_1().bg(p.border))
            .child(
                icon_button("settings", "app/settings.svg", &p)
                    .tooltip(tooltip(if off { "Settings" } else { "Settings: stop the machine first" }))
                    .when(off, |this| {
                        let machine = machine.clone();
                        this.on_click(cx.listener(move |this, _, window, cx| {
                            this.open_form(Some(machine.clone()), window, cx)
                        }))
                    }),
            )
            .child(
                icon_button("folder", "app/folder-open.svg", &p)
                    .tooltip(tooltip("Open its folder"))
                    .on_click({
                        let dir = machine.dir.clone();
                        move |_, _, cx| cx.open_with_system(&dir)
                    }),
            )
            .child(
                icon_button("delete", "app/trash.svg", &p)
                    .tooltip(tooltip(if off { "Delete" } else { "Delete: stop the machine first" }))
                    .when(off, |this| this.on_click(cx.listener(|this, _, window, cx| this.delete(window, cx)))),
            );
        // Name above the toolbar: side by side, a narrow window leaves the name no room.
        let header = v_flex()
            .flex_shrink_0()
            .px_5()
            .py_4()
            .gap_3()
            .border_b_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .gap_3()
                    .child(icon(config.os.icon(), 20.0, p.text))
                    .child(
                        div()
                            .min_w_0()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(config.name.clone()),
                    )
                    .child(state_badge(!off, &p)),
            )
            .child(toolbar);

        let iso = config
            .iso
            .as_ref()
            .and_then(|iso| iso.file_name())
            .map_or_else(|| "None".to_owned(), |name| name.to_string_lossy().into_owned());
        let graphics = config.graphics();
        let adapter = match graphics == Graphics::VirtioGpu && config.acceleration_3d {
            true => format!("{}, 3D", graphics.label()),
            false => graphics.label().to_owned(),
        };
        // Columns wrap below each other when the window is narrow, instead of running under
        // the side panel.
        let file_name = |path: &std::path::Path| {
            path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
        };
        let allocation = if config.disk_fixed { "fixed" } else { "dynamic" };
        let disk = format!("{}, {} GB, {allocation}", file_name(&machine.disk()), config.disk_gb);
        let second_disk = machine
            .second_disk()
            .map_or_else(|| "None".to_owned(), |path| format!("{}, {} GB", file_name(&path), config.second_disk_gb));
        let forwards = match config.port_forwards.len() {
            0 => "None".to_owned(),
            1 => "1 rule".to_owned(),
            rules => format!("{rules} rules"),
        };
        let pointer = match config.pointing {
            vm::Pointing::UsbTablet => "USB tablet, no capture",
            vm::Pointing::Ps2Mouse => "PS/2 mouse, captured on click",
        };
        let description = match config.description.is_empty() {
            true => "None".to_owned(),
            false => config.description.clone(),
        };
        let serial = match config.serial {
            SerialPort::Disconnected => "Disconnected".to_owned(),
            SerialPort::LogFile => file_name(&machine.serial_log()),
        };
        let left = v_flex()
            .flex_1()
            .min_w(px(DETAILS_COLUMN))
            .gap_4()
            .child(card("app/settings.svg", "General", &p, [
                ("Location", machine.dir.display().to_string()),
                ("Description", description),
            ]))
            .child(card("app/cpu.svg", "System", &p, [
                ("Operating system", config.os.label().to_owned()),
                ("Memory", memory_mb(config.memory_mb)),
                ("Processors", config.cpus.to_string()),
                ("Boot order", config.boot_order.label().to_owned()),
                ("Firmware", if config.uefi { "UEFI" } else { "BIOS" }.to_owned()),
                ("Serial port", serial),
                ("Engine", "EngineVM".to_owned()),
                ("Acceleration", "Windows Hypervisor Platform".to_owned()),
            ]))
            .child(card("app/monitor.svg", "Display", &p, [
                ("Adapter", adapter),
                ("Window", "Separate, scales to fit".to_owned()),
                ("Pointer", pointer.to_owned()),
            ]));
        let right = v_flex()
            .flex_1()
            .min_w(px(DETAILS_COLUMN))
            .gap_4()
            .child(card("app/hard-drive.svg", "Storage", &p, [
                ("Disk", disk),
                ("Second disk", second_disk),
                ("Controller", config.storage.label().to_owned()),
                ("Used on host", gib(machine.disk_used())),
                ("Optical drive", iso),
            ]))
            .child(card("app/network.svg", "Network", &p, [
                ("Mode", if config.network { "NAT" } else { "Disabled" }.to_owned()),
                ("Adapter", "Intel PRO/1000".to_owned()),
                ("MAC address", config.mac_address.clone().unwrap_or_else(|| vm::DEFAULT_MAC.to_owned())),
                ("Cable", if config.cable_connected { "Connected" } else { "Disconnected" }.to_owned()),
                ("Port forwarding", forwards),
            ]))
            .child(card("app/volume-2.svg", "Audio", &p, [
                ("Controller", if config.audio { "Intel HD Audio" } else { "Disabled" }.to_owned()),
            ]));
        v_flex()
            .size_full()
            .child(header)
            .child(
                v_flex()
                    .id("details")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_5()
                    .gap_4()
                    .when_some(live, |this, live| this.child(usage(&live, config.memory_mb, &p)))
                    .child(h_flex().flex_wrap().items_start().gap_4().child(left).child(right)),
            )
    }

    /// App-wide settings, as VirtualBox's File > Preferences > General.
    fn render_preferences(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let folder = vm::root();
        let custom = folder != vm::default_root();
        let added = Settings::load().machines.len();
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
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Preferences"))
                    .child(div().text_sm().text_color(p.text_dim).child("Settings of VirtualMachine itself, for every machine.")),
            )
            .child(
                v_flex()
                    .flex_1()
                    .px_8()
                    .py_5()
                    .gap_2()
                    .max_w(px(680.0))
                    .child(div().text_base().font_weight(FontWeight::SEMIBOLD).pb_2().child("General"))
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Default machine folder"))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(p.border)
                                    .text_sm()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(folder.display().to_string()),
                            )
                            .child(
                                button("machine-folder", "app/folder-open.svg", "Change", true, &p)
                                    .on_click(cx.listener(|this, _, window, cx| this.set_machine_folder(true, window, cx))),
                            )
                            .when(custom, |this| {
                                this.child(button("default-folder", "app/rotate-ccw.svg", "Default", true, &p).on_click(
                                    cx.listener(|this, _, window, cx| this.set_machine_folder(false, window, cx)),
                                ))
                            }),
                    )
                    .child(div().text_xs().text_color(p.text_faint).child(format!(
                        "New machines are made here, and the machines in it are listed. Machines elsewhere stay where they are: Add existing machine lists them again ({added} added so far)."
                    ))),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .justify_end()
                    .px_6()
                    .py_3()
                    .border_t_1()
                    .border_color(p.border)
                    .child(primary_button("preferences-done", "app/x.svg", "Close", &p).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.preferences = false;
                            cx.notify();
                        },
                    ))),
            )
    }

    fn render_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let tabs = segments(&p)
            .w_full()
            .child(
                segment("tab-snapshots", "Snapshots", self.panel == Panel::Snapshots, &p).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.panel = Panel::Snapshots;
                        cx.notify();
                    },
                )),
            )
            .child(segment("tab-log", "Log", self.panel == Panel::Log, &p).on_click(cx.listener(|this, _, _, cx| {
                this.panel = Panel::Log;
                this.read_log();
                cx.notify();
            })));
        v_flex()
            .flex_shrink_0()
            .w(px(PANEL_WIDTH))
            .h_full()
            .bg(p.side)
            .border_l_1()
            .border_color(p.border)
            .child(div().p_2().child(tabs))
            .child(match self.panel {
                Panel::Snapshots => self.render_snapshots(&p, cx).into_any_element(),
                Panel::Log => self.render_log(&p).into_any_element(),
            })
    }

    fn render_snapshots(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.selected_live().is_some();
        let idle = self.busy == 0;
        let hover = p.hover;
        let rows = self.snapshots.iter().rev().enumerate().map(|(index, snapshot)| {
            let group: SharedString = format!("snapshot-{index}").into();
            let (restore_tag, delete_tag) = (snapshot.tag.clone(), snapshot.tag.clone());
            h_flex()
                .id(("snapshot", index))
                .group(group.clone())
                .px_2()
                .py_1p5()
                .gap_2p5()
                .rounded_md()
                .hover(move |style| style.bg(hover))
                .child(icon("app/camera.svg", 15.0, p.text_dim))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().overflow_hidden().text_ellipsis().child(snapshot.tag.clone()))
                        .child(div().text_xs().text_color(p.text_faint).child(snapshot.date.clone())),
                )
                .child(
                    h_flex()
                        .opacity(0.0)
                        .group_hover(group, |style| style.opacity(1.0))
                        .child(
                            icon_button(("restore", index), "app/rotate-ccw.svg", p)
                                .tooltip(tooltip("Restore"))
                                .when(idle && !running, |this| {
                                    this.on_click(cx.listener(move |this, _, window, cx| {
                                        this.snapshot_action(restore_tag.clone(), true, window, cx)
                                    }))
                                }),
                        )
                        .child(
                            icon_button(("delete-snapshot", index), "app/trash.svg", p)
                                .tooltip(tooltip("Delete"))
                                .when(idle && !running, |this| {
                                    this.on_click(cx.listener(move |this, _, window, cx| {
                                        this.snapshot_action(delete_tag.clone(), false, window, cx)
                                    }))
                                }),
                        ),
                )
        });
        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                h_flex()
                    .px_2()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.snapshot_name).small()))
                    .child(
                        button("take", "app/camera.svg", "Take", idle && !running, p).when(idle && !running, |this| {
                            this.on_click(cx.listener(|this, _, window, cx| this.take_snapshot(window, cx)))
                        }),
                    ),
            )
            .child(div().px_3().pt_2().text_xs().text_color(p.text_faint).child(if running {
                "Power off the machine to take, restore or delete snapshots."
            } else {
                "Snapshots hold the disk, not the memory."
            }))
            .child(
                v_flex()
                    .id("snapshots")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_2()
                    .gap_0p5()
                    .children(rows)
                    .when(self.snapshots.is_empty(), |this| {
                        this.child(div().p_2().text_sm().text_color(p.text_faint).child("No snapshot yet."))
                    }),
            )
    }

    fn render_log(&self, p: &Palette) -> impl IntoElement {
        v_flex()
            .id("log")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_3()
            .pb_3()
            .font_family(if cfg!(windows) { "Consolas" } else { "monospace" })
            .text_xs()
            .text_color(p.text_dim)
            .children(self.log.iter().map(|line| div().child(line.clone())))
            .when(self.log.is_empty(), |this| {
                this.child(div().pt_1().text_color(p.text_faint).child("Nothing yet: the machine writes here once started."))
            })
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let used: u64 = self.live.values().map(|live| live.memory).sum();
        let engine = if cfg!(windows) {
            "EngineVM · Windows Hypervisor Platform"
        } else {
            "EngineVM runs machines on Windows only"
        };
        h_flex()
            .flex_shrink_0()
            .h(px(26.0))
            .px_3()
            .gap_3()
            .bg(p.side)
            .border_t_1()
            .border_color(p.border)
            .text_xs()
            .text_color(p.text_dim)
            .child(icon("app/layers.svg", 12.0, p.text_faint))
            .child(engine)
            .when(self.busy > 0, |this| this.child(div().text_color(p.text_faint).child("Working…")))
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    h_flex()
                        .min_w_0()
                        .gap_1p5()
                        .text_color(p.red)
                        .child(icon("app/triangle-alert.svg", 12.0, p.red))
                        .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(error))
                        .child(
                            div()
                                .id("dismiss")
                                .cursor_pointer()
                                .child(icon("app/x.svg", 12.0, p.text_dim))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.error = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(div().flex_1())
            .child(format!(
                "{} running · {} of {} RAM · {} CPUs",
                self.live.len(),
                gib(used),
                memory_mb(self.host.memory_mb),
                self.host.cpus
            ))
    }
}

impl Render for VirtualMachine {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let center = match (&self.form, self.machine().cloned()) {
            (Some(form), _) => form.clone().into_any_element(),
            (None, _) if self.preferences => self.render_preferences(cx).into_any_element(),
            (None, Some(machine)) => self.render_details(&machine, cx).into_any_element(),
            (None, None) => self.render_empty(cx).into_any_element(),
        };
        let panel = if self.form.is_none() && !self.preferences && self.machine().is_some() {
            Some(self.render_panel(cx).into_any_element())
        } else {
            None
        };
        v_flex()
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .child(self.render_title_bar(window, cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(self.render_sidebar(cx))
                    .child(div().flex_1().min_w_0().h_full().child(center))
                    .children(panel),
            )
            .child(self.render_status_bar(cx))
    }
}

fn state_badge(running: bool, p: &Palette) -> impl IntoElement {
    let color = if running { p.green } else { p.text_faint };
    h_flex()
        .flex_shrink_0()
        .h(px(22.0))
        .px_2()
        .gap_1p5()
        .rounded_full()
        .bg(alpha(color, 0.12))
        .text_xs()
        .text_color(if running { color } else { p.text_dim })
        .child(if running { "Running" } else { "Powered off" })
}

fn card<const N: usize>(glyph: &'static str, title: &'static str, p: &Palette, rows: [(&'static str, String); N]) -> Div {
    v_flex()
        .p_4()
        .gap_2p5()
        .rounded_lg()
        .border_1()
        .border_color(p.border)
        .bg(p.card)
        .child(
            h_flex()
                .gap_2()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(icon(glyph, 15.0, p.text_dim))
                .child(title),
        )
        .children(rows.into_iter().map(|(label, value)| {
            h_flex()
                .gap_3()
                .justify_between()
                .text_sm()
                .child(div().flex_shrink_0().text_color(p.text_dim).child(label))
                .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(value))
        }))
}

/// What a running machine costs the host, as two bars.
fn usage(live: &Live, memory_mb: u32, p: &Palette) -> impl IntoElement {
    let memory_share = live.memory as f32 / (f64::from(memory_mb.max(1)) * 1048576.0) as f32;
    let bar = |label: &'static str, value: String, share: f32| {
        v_flex()
            .flex_1()
            .gap_1p5()
            .child(
                h_flex()
                    .justify_between()
                    .text_sm()
                    .child(div().text_color(p.text_dim).child(label))
                    .child(value),
            )
            .child(
                div().h(px(5.0)).w_full().rounded_full().bg(p.hover).child(
                    div()
                        .h_full()
                        .rounded_full()
                        .bg(p.green)
                        .w(relative(share.clamp(0.0, 1.0))),
                ),
            )
    };
    h_flex()
        .p_4()
        .gap_6()
        .rounded_lg()
        .border_1()
        .border_color(p.border)
        .bg(p.card)
        .child(bar("Host CPU", format!("{:.0}%", live.cpu), live.cpu / 100.0))
        .child(bar("Memory", format!("{} of {}", gib(live.memory), crate::ui::memory_mb(memory_mb)), memory_share))
}

fn apply_theme(dark: bool, window: &mut Window, cx: &mut App) {
    cx.set_global(Dark(dark));
    let mode = if dark { ThemeMode::Dark } else { ThemeMode::Light };
    Theme::change(mode, Some(window), cx);
}

/// The empty part of the title bar: it moves the window, a double click maximizes it.
fn drag_area() -> impl IntoElement {
    div()
        .id("drag")
        .flex_1()
        .h_full()
        .min_w(px(24.0))
        .window_control_area(WindowControlArea::Drag)
        // Windows moves the window itself, from the area above.
        .when(!cfg!(windows), |this| {
            this.on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
                .on_click(|event, window, _| {
                    if event.click_count() == 2 {
                        window.zoom_window();
                    }
                })
        })
}

/// Minimize, maximize and close, drawn as Windows draws them. macOS keeps its own.
fn window_controls(window: &Window, p: &Palette) -> impl IntoElement {
    if cfg!(target_os = "macos") {
        return h_flex();
    }
    let maximize = if window.is_maximized() { "app/copy.svg" } else { "app/square.svg" };
    let control = |id: &'static str, glyph: &'static str, size: f32, area: WindowControlArea| {
        let (hover, hover_text) = if area == WindowControlArea::Close {
            (Hsla::from(rgb(CLOSE_RED)), gpui_kit::white())
        } else {
            (p.hover, p.text)
        };
        div()
            .id(id)
            .group(id)
            .flex()
            .items_center()
            .justify_center()
            .w(px(CONTROL_WIDTH))
            .h_full()
            .hover(move |style| style.bg(hover))
            .window_control_area(area)
            .child(icon(glyph, size, p.text_dim).group_hover(id, move |style| style.text_color(hover_text)))
            .when(!cfg!(windows), |this| {
                this.on_click(move |_, window, _| match area {
                    WindowControlArea::Min => window.minimize_window(),
                    WindowControlArea::Max => window.zoom_window(),
                    _ => window.remove_window(),
                })
            })
    };
    h_flex()
        .h_full()
        .child(control("minimize", "app/minus.svg", 14.0, WindowControlArea::Min))
        .child(control("maximize", maximize, 11.0, WindowControlArea::Max))
        .child(control("close", "app/x.svg", 15.0, WindowControlArea::Close))
}
