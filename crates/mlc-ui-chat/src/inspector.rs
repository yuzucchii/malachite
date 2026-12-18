//! Shared presentation for the two project-scoped code inspectors (Diff and Symbols).
#![allow(dead_code)] // used by the diff/symbols views
use std::cell::Cell;
use std::rc::Rc;

use gpui::{App, Bounds, Context, Div, Entity, FontWeight, Hsla, KeyDownEvent, Pixels, Point, SharedString, div, point, prelude::*, px};
use mlc_ui_kit::{TextInput, icons};
use mlc_ui_theme::ActiveTheme;

pub(crate) fn row() -> Div {
    div().flex().items_center().min_w_0()
}
pub(crate) fn column() -> Div {
    div().flex().flex_col().min_w_0().min_h_0()
}
pub(crate) fn glyph(icon: &'static str, color: Hsla) -> Div {
    div()
        .flex_none()
        .font_family(icons::FONT)
        .font_weight(FontWeight::NORMAL)
        .text_size(px(16.))
        .line_height(px(20.))
        .text_color(color)
        .child(icon)
}

/// Bounds captured while the widget lays out (window coordinates).
pub(crate) type BoundsCell = Rc<Cell<Option<Bounds<Pixels>>>>;

/// Shift+F10 or the Menu key, without other modifiers: open the selected
/// row's context menu (the same keys as nav's lists, the app's panels and
/// the kit's text input).
pub(crate) fn context_key(ev: &KeyDownEvent) -> bool {
    let m = ev.keystroke.modifiers;
    !m.alt
        && !m.control
        && !m.platform
        && !m.function
        && matches!((m.shift, ev.keystroke.key.as_str()), (true, "f10") | (false, "contextmenu" | "menu"))
}

/// Where a menu opened from the keyboard goes: under `row` (as nav's
/// sidebar rows do), kept inside the list's `viewport`. Without a laid-out
/// row, just inside the `panel`. Never the pointer, which may be anywhere.
pub(crate) fn keyboard_menu_position(row: Option<(Bounds<Pixels>, Bounds<Pixels>)>, panel: Option<Bounds<Pixels>>) -> Point<Pixels> {
    match (row, panel) {
        (Some((row, viewport)), _) => point(row.left() + px(28.), row.bottom().clamp(viewport.top(), viewport.bottom())),
        (None, Some(panel)) => point(panel.left() + px(12.), panel.top() + px(12.)),
        (None, None) => Point::default(),
    }
}

/// Measure the actual widget rather than the window. A docked panel can be
/// short even at fullscreen, and expanding detail should never hide its list.
/// The panel's bounds go to `panel` (keyboard menus open inside it).
pub(crate) fn frame<T: 'static>(compact: bool, set: fn(&mut T, bool), panel: &BoundsCell, cx: &Context<T>) -> Div {
    let panel_cell = panel.clone();
    let weak = cx.entity().downgrade();
    let t = cx.theme();
    let cutoff = px(460.) + (t.metrics.text_base - px(14.)).max(px(0.)) * 9.;
    div()
        .size_full()
        .overflow_hidden()
        .font_family(t.fonts.ui.clone())
        .text_color(t.colors.text)
        .text_size(t.metrics.text_base)
        .on_children_prepainted(move |bounds, w, cx| {
            panel_cell.set(bounds.first().copied());
            if let Some(panel) = bounds.first() {
                let short = panel.size.height < cutoff;
                if short != compact {
                    let weak = weak.clone();
                    w.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            set(this, short);
                            cx.notify();
                        });
                    });
                }
            }
        })
}

pub(crate) fn caption(text: impl Into<SharedString>, cx: &App) -> Div {
    let t = cx.theme();
    let text: SharedString = text.into();
    div()
        .min_w_0()
        .truncate()
        .text_size(t.metrics.text_xs)
        .text_color(t.colors.text_muted)
        .child(text)
}

pub(crate) fn search(input: &Entity<TextInput>, window: &gpui::Window, cx: &App) -> Div {
    mlc_ui_kit::panel::search(input, window, cx).flex_1()
}

pub(crate) fn notice(icon: &'static str, title: &'static str, detail: impl Into<SharedString>, cx: &App) -> Div {
    let t = cx.theme();
    let detail: SharedString = detail.into();
    let color = if icon == icons::ERROR {
        t.colors.danger
    } else {
        t.colors.accent
    };
    column()
        .w_full()
        .flex_none()
        .p(px(16.))
        .gap(px(8.))
        .child(
            row()
                .gap(px(9.))
                .child(glyph(icon, color))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title)),
        )
        .child(
            div()
                .text_size(t.metrics.text_sm)
                .line_height(t.metrics.text_sm + px(7.))
                .text_color(t.colors.text_muted)
                .child(detail),
        )
}
