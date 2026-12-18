//! Shared content geometry. The dock owns the title, tabs and widget picker.
//! A context row names the current scope and holds secondary actions on the right.
use gpui::{App, Div, Entity, Focusable, FontWeight, SharedString, Window, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme;

pub const INSET: f32 = 16.;
pub const GAP: f32 = 12.;

pub fn body(cx: &App) -> Div {
    let t = cx.theme();
    div()
        .size_full()
        .flex()
        .flex_col()
        .min_h_0()
        .min_w_0()
        .px(px(INSET))
        .pt(px(4.))
        .pb(px(INSET))
        .gap(px(GAP))
        .font_family(t.fonts.ui.clone())
        .text_size(t.metrics.text_base)
        .text_color(t.colors.text)
}

pub fn context(title: impl Into<SharedString>, cx: &App) -> Div {
    let t = cx.theme();
    div()
        .flex()
        .flex_none()
        .items_center()
        .min_w_0()
        .gap(px(4.))
        .h(px(32.).max(t.metrics.text_sm + px(14.)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(t.metrics.text_sm)
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.colors.text_muted)
                .child(title.into()),
        )
}

/// The wrapper owns the single focus ring. Configure the editor with bordered(false) after field().
pub fn search(input: &Entity<crate::TextInput>, window: &Window, cx: &App) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let focus = input.focus_handle(cx);
    let focused = focus.is_focused(window);
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap(px(8.))
        .h(t.metrics.control_height().max(px(38.)))
        .pl(px(10.))
        .pr(px(4.))
        .rounded(t.metrics.radius)
        .bg(c.background.opacity(0.45))
        .border_1()
        .border_color(if focused { c.accent } else { c.border_strong })
        .on_mouse_down(gpui::MouseButton::Left, move |_, w, cx| w.focus(&focus, cx))
        .child(
            div()
                .flex_none()
                .font_family(mlc_ui_theme::icons::FONT)
                .text_size(px(16.))
                .text_color(c.text_muted)
                .child(crate::icons::SEARCH),
        )
        .child(div().flex_1().min_w_0().overflow_hidden().child(input.clone()))
}
