//! [`Radio`]: one selectable row of a pick-one list (a dot, a label, an optional detail line).
//!
//! The kit's [`Checkbox`](crate::Checkbox) covers pick-many. A radio row is a plain controlled element: the caller
//! owns the selected value and draws one `Radio` per option. Rows are focusable (tab stops) and activate with a
//! click, Enter or Space like the other form controls.

use std::rc::Rc;

use gpui::{App, ElementId, SharedString, Window, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme;

use crate::button::focus_ring;

type Handler = Rc<dyn Fn(&mut Window, &mut App)>;

/// `Radio::new("db-postgres", selected).label("postgres").on_select(|w, cx| …)`.
#[derive(IntoElement)]
pub struct Radio {
    id: ElementId,
    selected: bool,
    label: SharedString,
    detail: Option<SharedString>,
    disabled: bool,
    on_select: Option<Handler>,
}

impl Radio {
    pub fn new(id: impl Into<ElementId>, selected: bool) -> Self {
        Self { id: id.into(), selected, label: SharedString::default(), detail: None, disabled: false, on_select: None }
    }
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = label.into();
        self
    }
    /// A second, muted line under the label.
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    /// Called when the row is chosen (also when it is already selected: the caller decides).
    pub fn on_select(mut self, f: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Rc::new(f));
        self
    }
}

impl RenderOnce for Radio {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let selected = self.selected;
        let on_select = self.on_select.filter(|_| !self.disabled);
        let (hover, accent, focus, ring_off, text, muted) = (c.hover, c.accent, c.focus, c.text_muted, c.text, c.text_muted);
        div()
            .id(self.id)
            .role(gpui::Role::RadioButton)
            .aria_label(self.label.clone())
            .aria_toggled(selected.into())
            .aria_disabled(self.disabled)
            .flex()
            .min_w_0()
            .items_center()
            .gap(t.metrics.gap)
            .rounded(t.metrics.radius_sm)
            .when(selected, |d| d.bg(c.accent_subtle))
            .when(self.disabled, |d| d.opacity(0.6).cursor_not_allowed())
            .when(on_select.is_some(), |d| {
                d.focusable()
                    .tab_stop(true)
                    .min_h(px(32.))
                    .px(px(6.))
                    .py(px(3.))
                    .cursor_pointer()
                    .focus_visible(|s| s.shadow(focus_ring(focus)))
                    .hover(move |s| s.bg(hover))
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(16.))
                    .rounded_full()
                    .border_1()
                    .border_color(if selected { accent } else { ring_off })
                    .bg(c.background)
                    .when(selected, |d| d.child(div().size(px(8.)).rounded_full().bg(accent))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(div().min_w_0().text_size(t.metrics.text_base).text_color(text).child(self.label))
                    .when_some(self.detail, |d, detail| d.child(div().min_w_0().text_size(t.metrics.text_xs).text_color(muted).child(detail))),
            )
            .when_some(on_select, |d, f| {
                d.on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    f(window, cx);
                })
            })
    }
}
