//! Icons built into the program, then those of the components.

use std::borrow::Cow;

use gpui_kit::{AssetSource, Result, SharedString};

macro_rules! embedded {
    ($($name:literal),* $(,)?) => {
        fn own(path: &str) -> Option<&'static [u8]> {
            match path {
                $(concat!("app/", $name, ".svg") => {
                    Some(include_bytes!(concat!("../assets/icons/", $name, ".svg")))
                })*
                _ => None,
            }
        }
    };
}

embedded!(
    "app-window",
    "box",
    "camera",
    "copy",
    "cpu",
    "disc-3",
    "folder-open",
    "hard-drive",
    "layers",
    "memory-stick",
    "minus",
    "monitor",
    "moon",
    "network",
    "pause",
    "play",
    "plus",
    "power",
    "rotate-ccw",
    "scroll-text",
    "search",
    "settings",
    "square",
    "square-terminal",
    "sun",
    "trash",
    "triangle-alert",
    "volume-2",
    "x",
);

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match own(path) {
            Some(bytes) => Ok(Some(Cow::Borrowed(bytes))),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}
