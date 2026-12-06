//! Neutral greys with a white (dark mode) or black (light mode) primary, as in AgentDeck.

use gpui_kit::{App, Global, Hsla, rgb};

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Hsla,
    /// Sidebar, side panel, title and status bars.
    pub side: Hsla,
    pub card: Hsla,
    pub hover: Hsla,
    pub selected: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub text_dim: Hsla,
    pub text_faint: Hsla,
    /// Fill of the primary button and its text.
    pub primary: Hsla,
    pub on_primary: Hsla,
    pub green: Hsla,
    pub amber: Hsla,
    pub red: Hsla,
}

fn color(value: u32) -> Hsla {
    rgb(value).into()
}

/// `value` with the given opacity.
pub fn alpha(value: Hsla, opacity: f32) -> Hsla {
    Hsla { a: opacity, ..value }
}

impl Palette {
    pub fn dark() -> Self {
        Self {
            bg: color(0x181818),
            side: color(0x1f1f1f),
            card: color(0x1d1d1d),
            hover: color(0x2a2a2a),
            selected: color(0x2c2c2c),
            border: color(0x2e2e2e),
            text: color(0xececec),
            text_dim: color(0x9d9d9d),
            text_faint: color(0x6b6b6b),
            primary: color(0xf2f2f2),
            on_primary: color(0x121212),
            green: color(0x4ade80),
            amber: color(0xfbbf24),
            red: color(0xf87171),
        }
    }

    pub fn light() -> Self {
        Self {
            bg: color(0xffffff),
            side: color(0xf7f7f7),
            card: color(0xfbfbfb),
            hover: color(0xececec),
            selected: color(0xffffff),
            border: color(0xe3e3e3),
            text: color(0x141414),
            text_dim: color(0x666666),
            text_faint: color(0x9a9a9a),
            primary: color(0x141414),
            on_primary: color(0xffffff),
            green: color(0x16a34a),
            amber: color(0xd97706),
            red: color(0xdc2626),
        }
    }

    /// The palette of the current theme.
    pub fn of(cx: &App) -> Self {
        if cx.try_global::<Dark>().is_none_or(|dark| dark.0) {
            Self::dark()
        } else {
            Self::light()
        }
    }
}

/// Whether the dark theme is on.
pub struct Dark(pub bool);

impl Global for Dark {}
