//! VirtualMachine: desktop entry point.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod assets;
mod form;
mod monitor;
mod settings;
mod theme;
mod ui;
mod vm;

use gpui_kit::*;

use settings::Settings;

pub const APP_NAME: &str = "VirtualMachine";
const MIN_SIZE: (f32, f32) = (980.0, 600.0);

fn main() {
    // `virtualmachine --machine ...` is the window of one machine on the native engine,
    // started by the app for each machine: one program, one process per machine.
    #[cfg(windows)]
    {
        let mut arguments = std::env::args().skip(1);
        if arguments.next().as_deref() == Some("--machine") {
            return virtualmachine_vm::run(arguments.collect());
        }
    }
    vm::migrate_root();
    let settings = Settings::load();
    gpui_kit::application()
        .with_assets(assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // Machines keep running when the window closes, as they would in VirtualBox.
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1280.0), px(800.0)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(APP_NAME.into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(14.0), px(13.0))),
                }),
                window_min_size: Some(size(px(MIN_SIZE.0), px(MIN_SIZE.1))),
                app_id: Some("virtualmachine".into()),
                // Opaque: GPUI's renderer is patched to clear to black (patches/). A
                // transparent window gets a DWM accent that flashes around it.
                window_background: WindowBackgroundAppearance::Opaque,
                ..Default::default()
            };
            let opened = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| app::VirtualMachine::new(settings, window, cx))
            });
            if let Err(err) = opened {
                eprintln!("{APP_NAME}: cannot open the window: {err}");
                cx.quit();
            }
        });
}
