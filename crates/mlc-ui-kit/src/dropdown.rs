//! [`dropdown`]: a panel that opens over the page, under its button (or above it where there is more room). Nothing on
//! the page moves. [`Select`](crate::Select) is the list of plain options; this is for a panel with a content of its own,
//! such as a list with a search.
//!
//! Every list of options is made of the same three parts: [`select_button`], [`select_panel`] and [`select_option`].

use std::cell::Cell;
use std::rc::Rc;

use gpui::{Anchor, AnyElement, App, Bounds, Div, ElementId, Pixels, Point, Role, SharedString, Stateful, Window, anchored, deferred, div, point, prelude::*, px};
use mlc_ui_theme::ActiveTheme as _;

use crate::icons;

/// The height of a row of options.
pub const OPTION_HEIGHT: Pixels = px(36.);
/// The text of a button and of its options starts at the same distance from their common edge.
const BUTTON_PAD: Pixels = px(12.);
const PANEL_PAD: Pixels = px(4.);
const OPTION_PAD: Pixels = px(8.);

/// Space between the button and its panel, and between the panel and the window's edge.
const GAP: Pixels = px(4.);
const EDGE: Pixels = px(8.);

/// Where the button was drawn last. The view that owns the dropdown keeps it.
#[derive(Clone, Default)]
pub struct DropdownPlace(Rc<Cell<Option<Bounds<Pixels>>>>);

impl DropdownPlace {
    /// Whether the panel opens above the button, and the height it may have there (at most `wanted`).
    pub fn room(&self, wanted: Pixels, window: &Window) -> (bool, Pixels) {
        let Some(button) = self.0.get() else { return (false, wanted) };
        room(button.top(), button.bottom(), window.viewport_size().height, wanted)
    }

    /// A press on the button is no press outside of the panel: the button closes it itself.
    pub fn contains(&self, at: Point<Pixels>) -> bool { self.0.get().is_some_and(|button| button.contains(&at)) }
}

fn room(top: Pixels, bottom: Pixels, height: Pixels, wanted: Pixels) -> (bool, Pixels) {
    let below = height - bottom - GAP - EDGE;
    let above = top - GAP - EDGE;
    let up = below < wanted && above > below;
    (up, wanted.min(if up { above } else { below }.max(px(0.))))
}

/// `button` with `panel` over the page, their right edges in line. The caller sizes the result, `button` fills it; `above`
/// is what [`DropdownPlace::room`] said. The panel occludes and closes itself (`on_mouse_down_out`).
pub fn dropdown(place: &DropdownPlace, button: impl IntoElement, above: bool, panel: Option<AnyElement>) -> Div {
    let place = place.0.clone();
    div()
        .relative()
        .flex()
        .flex_col()
        .on_children_prepainted(move |children, _, _| place.set(children.first().copied()))
        .child(button)
        .children(panel.map(|panel| {
            let (anchor, gap) = if above { (Anchor::BottomRight, -GAP) } else { (Anchor::TopRight, GAP) };
            div()
                .absolute()
                .right_0()
                .map(|d| if above { d.top_0() } else { d.bottom_0() })
                .child(mlc_ui_theme::frost(19, None))
                .child(deferred(anchored().anchor(anchor).offset(point(px(0.), gap)).snap_to_window_with_margin(EDGE).child(panel)).priority(20))
        }))
}

/// The height of a button in a form, the same as a one-line text field's.
pub fn select_height(cx: &App) -> Pixels { (cx.theme().metrics.text_base * 1.45).round() + px(20.) }

/// The closed control: the chosen `label` (or a placeholder) and an arrow. The caller adds its size, name and what it does.
pub fn select_button(id: impl Into<ElementId>, label: SharedString, placeholder: bool, open: bool, disabled: bool, cx: &App) -> Stateful<Div> {
    let t = cx.theme();
    let c = &t.colors;
    let (hover, focus) = (c.border_strong, c.focus);
    div()
        .id(id)
        .role(Role::ComboBox)
        .aria_expanded(open)
        .aria_disabled(disabled)
        .flex()
        .items_center()
        .gap(px(8.))
        .min_w_0()
        .px(BUTTON_PAD)
        .rounded(t.metrics.radius)
        .border_1()
        .border_color(if open { c.border_strong } else { c.border })
        .bg(c.hover)
        .text_size(t.metrics.text_base)
        .line_height(px(20.))
        .focus_visible(move |s| s.border_color(focus))
        .map(|d| match disabled {
            true => d.opacity(0.55).cursor_not_allowed(),
            false => d.cursor_pointer().when(!open, |d| d.hover(move |s| s.border_color(hover))),
        })
        .child(div().flex_1().min_w_0().truncate().text_color(if placeholder { c.text_muted } else { c.text }).child(label))
        .child(
            div()
                .flex_none()
                .font_family(icons::FONT)
                .text_size(px(14.))
                .text_color(c.text_muted)
                .child(if open { icons::CARET_UP } else { icons::CHEVRON_DOWN }),
        )
}

/// The panel of a list. The caller adds its width, its content and how it closes.
pub fn select_panel(id: impl Into<ElementId>, cx: &App) -> Stateful<Div> {
    let t = cx.theme();
    let c = &t.colors;
    div()
        .id(id)
        .role(Role::ListBox)
        .occlude()
        .flex()
        .flex_col()
        .gap(PANEL_PAD)
        .p(PANEL_PAD)
        .overflow_hidden()
        .rounded(t.metrics.radius)
        .border_1()
        .border_color(c.border_strong)
        .bg(c.surface)
        .shadow_lg()
        .text_size(t.metrics.text_base)
}

/// One row of a list: name at the left, detail at the right, then the check of the chosen one. `chosen` is `None` in a
/// list where nothing is chosen (it adds something, say): no room is kept for a check there. One row is `active`, whether
/// the keys or the pointer got there: the caller moves it when the pointer does.
pub fn select_option(
    id: impl Into<ElementId>,
    label: SharedString,
    detail: Option<SharedString>,
    chosen: Option<bool>,
    active: bool,
    disabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let t = cx.theme();
    let c = &t.colors;
    div()
        .id(id)
        .role(Role::ListBoxOption)
        .aria_label(label.clone())
        .aria_selected(chosen == Some(true))
        .aria_disabled(disabled)
        .when_some(detail.clone(), |d, detail| d.aria_description(detail))
        .flex()
        .flex_none()
        .w_full()
        .items_center()
        .gap(px(12.))
        .h(OPTION_HEIGHT)
        .px(OPTION_PAD)
        .rounded(t.metrics.radius_sm + px(2.))
        .map(|d| if disabled { d.cursor_not_allowed().text_color(c.text_faint) } else { d.cursor_pointer().text_color(c.text) })
        .when(active, |d| d.bg(c.selected))
        .child(div().flex_1().min_w_0().truncate().child(label))
        .when_some(detail, |d, detail| {
            let color = if disabled { c.text_faint } else { c.text_muted };
            d.child(div().flex_shrink(1.).min_w_0().max_w(gpui::relative(0.55)).truncate().text_size(t.metrics.text_xs).text_color(color).child(detail))
        })
        .when_some(chosen, |d, chosen| {
            d.child(
                div()
                    .flex_none()
                    .w(px(16.))
                    .font_family(icons::FONT)
                    .text_size(px(15.))
                    .text_color(c.accent)
                    .when(chosen, |d| d.child(icons::CHECK)),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_opens_where_there_is_room() {
        assert_eq!(room(px(100.), px(134.), px(900.), px(340.)), (false, px(340.)));
        assert_eq!(room(px(700.), px(734.), px(900.), px(340.)), (true, px(340.)));
        // Neither side has enough: the larger one, and only as high as it is.
        assert_eq!(room(px(200.), px(234.), px(500.), px(340.)), (false, px(254.)));
        assert_eq!(room(px(270.), px(304.), px(500.), px(340.)), (true, px(258.)));
    }
}
