//! Shared content geometry. The dock owns the header: the title, what the widget says beside it, its buttons and its one
//! menu (`mlc_ui_workspace::WidgetControls`). A widget has no bar of its own: [`body`] starts with the content, with a
//! [`search`] field over it only while somebody searches, and [`empty`] says what the widget is for when there is none.
use gpui::{
    AnchoredPositionMode, App, Div, Entity, Focusable, FontWeight, Pixels, Point, SharedString, Window, anchored, deferred, div, prelude::*, px,
};
use mlc_ui_theme::ActiveTheme;

pub const INSET: f32 = 18.;
pub const GAP: f32 = 14.;

pub fn body(cx: &App) -> Div {
    let t = cx.theme();
    div()
        .size_full()
        .flex()
        .flex_col()
        .min_h_0()
        .min_w_0()
        .px(px(INSET))
        .pt(px(8.))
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

/// What a widget says when it has nothing to show: a glyph, what is missing, and what it is for or what to do next. The one
/// button that starts it is a child of this, under the words.
pub fn empty(icon: &'static str, title: impl Into<SharedString>, detail: impl Into<SharedString>, cx: &App) -> Div {
    let t = cx.theme();
    let detail: SharedString = detail.into();
    div()
        .debug_selector(|| "panel-empty".into())
        .flex()
        .flex_none()
        .flex_col()
        .items_center()
        .gap(px(12.))
        .w_full()
        .px(px(INSET))
        .py(px(28.))
        .text_center()
        .child(
            div()
                .flex_none()
                .font_family(mlc_ui_theme::icons::FONT)
                .text_size(px(24.))
                .line_height(px(28.))
                .text_color(t.colors.text_faint)
                .child(icon),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(4.))
                .max_w(px(360.))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title.into()))
                .when(!detail.is_empty(), |d| d.child(div().text_size(t.metrics.text_sm).text_color(t.colors.text_muted).child(detail))),
        )
}

/// The buttons of a row: at most two, the rest is in the row's right-click menu. Their place is always kept, so nothing
/// moves; they are seen while the pointer is on the row (its `group`), while the keys are on one of them, or when `shown`
/// says so (the row is the selected one).
pub fn row_actions(group: impl Into<SharedString>, shown: bool) -> gpui::Stateful<Div> {
    let actions = div().id("row-actions").flex().flex_none().items_center().gap(px(2.));
    if shown { actions } else { actions.focusable().opacity(0.).group_hover(group, |s| s.opacity(1.)).in_focus(|s| s.opacity(1.)) }
}

/// `menu` over the page at `pos`: the right-click menu of a row or of a view.
pub fn over(menu: crate::Menu, pos: Point<Pixels>) -> Div {
    div().absolute().child(mlc_ui_theme::backdrop(7, None)).child(
        deferred(anchored().position_mode(AnchoredPositionMode::Window).position(pos).snap_to_window_with_margin(px(10.)).child(menu)).priority(8),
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
        .pl(px(12.))
        .pr(px(4.))
        .rounded(t.metrics.radius)
        .bg(c.background.opacity(0.45))
        .border_1()
        .border_color(if focused { c.focus } else { c.border })
        .on_mouse_down(gpui::MouseButton::Left, move |_, w, cx| w.focus(&focus, cx))
        .child(
            div()
                .flex_none()
                .font_family(mlc_ui_theme::icons::FONT)
                .text_size(px(16.))
                .text_color(c.text_faint)
                .child(crate::icons::SEARCH),
        )
        .child(div().flex_1().min_w_0().overflow_hidden().child(input.clone()))
}
