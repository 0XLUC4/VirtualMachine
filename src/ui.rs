//! Small building blocks shared by the views.

use gpui_kit::component::h_flex;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::theme::Palette;

pub fn icon(path: &'static str, size: f32, color: Hsla) -> Svg {
    svg()
        .path(path)
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}

pub fn tooltip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let text = text.into();
    move |window, cx| gpui_kit::component::tooltip::Tooltip::new(text.clone()).build(window, cx)
}

/// A square button holding an icon.
pub fn icon_button(id: impl Into<ElementId>, glyph: &'static str, p: &Palette) -> Stateful<Div> {
    let hover = p.hover;
    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded_md()
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(icon(glyph, 15.0, p.text_dim))
}

/// A bordered button with an icon and a label; a disabled one is faded and ignores the mouse.
pub fn button(
    id: impl Into<ElementId>,
    glyph: &'static str,
    label: &'static str,
    enabled: bool,
    p: &Palette,
) -> Stateful<Div> {
    let hover = p.hover;
    h_flex()
        .id(id)
        .flex_shrink_0()
        .h(px(28.0))
        .px_2p5()
        .gap_1p5()
        .rounded_md()
        .border_1()
        .border_color(p.border)
        .text_sm()
        .text_color(p.text)
        .child(icon(glyph, 14.0, p.text_dim))
        .child(label)
        .map(|this| {
            if enabled {
                this.cursor_pointer().hover(move |style| style.bg(hover))
            } else {
                this.opacity(0.4)
            }
        })
}

/// The filled button of a view's main action.
pub fn primary_button(id: impl Into<ElementId>, glyph: &'static str, label: &'static str, p: &Palette) -> Stateful<Div> {
    h_flex()
        .id(id)
        .flex_shrink_0()
        .h(px(28.0))
        .px_3()
        .gap_1p5()
        .rounded_md()
        .bg(p.primary)
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.on_primary)
        .cursor_pointer()
        .hover(|style| style.opacity(0.9))
        .child(icon(glyph, 14.0, p.on_primary))
        .child(label)
}

/// One choice of a segmented control, as the Names/Contents switch.
pub fn segment(id: impl Into<ElementId>, label: &'static str, active: bool, p: &Palette) -> Stateful<Div> {
    let hover = p.text;
    div()
        .id(id)
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .h(px(26.0))
        .rounded_md()
        .text_sm()
        .cursor_pointer()
        .map(|this| {
            if active {
                this.bg(p.selected).text_color(p.text).shadow_xs()
            } else {
                this.text_color(p.text_dim).hover(move |style| style.text_color(hover))
            }
        })
        .child(label)
}

pub fn segments(p: &Palette) -> Div {
    h_flex().p_0p5().gap_0p5().rounded_lg().bg(p.bg).border_1().border_color(p.border)
}

pub fn gib(bytes: u64) -> String {
    let gib = bytes as f64 / (1u64 << 30) as f64;
    match gib {
        10.0.. => format!("{gib:.0} GB"),
        1.0.. => format!("{gib:.1} GB"),
        _ => format!("{} MB", bytes >> 20),
    }
}

pub fn memory_mb(mb: u32) -> String {
    if mb >= 1024 && mb.is_multiple_of(1024) {
        format!("{} GB", mb / 1024)
    } else if mb >= 1024 {
        format!("{:.1} GB", f64::from(mb) / 1024.0)
    } else {
        format!("{mb} MB")
    }
}
