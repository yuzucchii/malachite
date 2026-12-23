//! The pill over the end of a text that is scrolled away from it: a conversation, a terminal.
use gpui::{App, Div, ElementId, SharedString, Stateful, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme as _;

use crate::{Tooltip, icons};

/// "Jump to latest". The caller puts it over the bottom edge ([`jump_row`]) and handles the click.
pub fn jump_button(id: impl Into<ElementId>, tooltip: impl Into<SharedString>, cx: &App) -> Stateful<Div> {
    let t = cx.theme();
    let c = &t.colors;
    let hover = c.hover;
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(6.))
        .h(px(28.))
        .px(px(12.))
        .rounded_full()
        .border_1()
        .border_color(c.border_strong)
        .bg(c.elevated)
        .shadow_sm()
        .cursor_pointer()
        // A press on it is not one on the text behind it.
        .block_mouse_except_scroll()
        .hover(move |d| d.bg(hover))
        .text_size(t.metrics.text_xs)
        .text_color(c.text)
        .tooltip(Tooltip::text(tooltip))
        .child(div().font_family(icons::FONT).text_size(px(13.)).child(icons::CHEVRON_DOWN))
        .child("Jump to latest")
}

/// Where the pill lies: in the middle of the bottom edge of its (relative) parent.
pub fn jump_row() -> Div { div().absolute().bottom(px(8.)).left_0().right_0().flex().justify_center() }
