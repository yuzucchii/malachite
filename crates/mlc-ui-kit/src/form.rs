//! Form helpers: [`Field`], [`Checkbox`], [`Switch`], [`ListRow`] and the
//! [`Select`] dropdown entity.

use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, ClickEvent, Context, ElementId, EventEmitter, FocusHandle, Focusable, FontWeight, MouseDownEvent,
    Pixels, SharedString, Window, anchored, deferred, div, prelude::*, px,
};
use mlc_ui_theme::ActiveTheme;

use crate::Tooltip;
use crate::button::focus_ring;
use crate::scroll::UniformListScrollExt;

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;
type MouseDownHandler = Rc<dyn Fn(&MouseDownEvent, &mut Window, &mut App)>;
type BoolHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

// ── Field ───────────────────────────────────────────────────────────────────

/// Label + control + optional hint / error, stacked vertically.
#[derive(IntoElement)]
pub struct Field {
    label: SharedString,
    hint: Option<SharedString>,
    error: Option<SharedString>,
    required: bool,
    optional: bool,
    children: Vec<AnyElement>,
}

impl Field {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            hint: None,
            error: None,
            required: false,
            optional: false,
            children: Vec::new(),
        }
    }
    pub fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = Some(hint.into());
        self
    }
    /// Error text (shown in danger color instead of the hint).
    pub fn error(mut self, error: Option<impl Into<SharedString>>) -> Self {
        self.error = error.map(Into::into);
        self
    }
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
    pub fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }
}

impl ParentElement for Field {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for Field {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let status = if self.required {
            Some("Required")
        } else if self.optional {
            Some("Optional")
        } else {
            None
        };
        let name = match status {
            Some(status) => format!("{}, {status}", self.label),
            None => self.label.to_string(),
        };
        div()
            .id(SharedString::from(format!("field-{}", self.label)))
            .role(gpui::Role::Group)
            .aria_label(name)
            .when_some(self.error.clone().or_else(|| self.hint.clone()), |d, text| {
                d.aria_description(text)
            })
            .flex()
            .flex_col()
            .gap(t.metrics.gap_sm)
            .flex_none()
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .gap(t.metrics.gap)
                    .items_center()
                    .text_size(t.metrics.text_sm)
                    .line_height(px(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c.text)
                    .child(div().min_w_0().truncate().child(self.label.clone()))
                    .when_some(status, |d, status| {
                        d.child(
                            div()
                                .flex_none()
                                .text_size(t.metrics.text_xs)
                                .font_weight(FontWeight::NORMAL)
                                .text_color(c.text_muted)
                                .child(status),
                        )
                    }),
            )
            .children(self.children)
            .map(|d| match (self.error, self.hint) {
                (Some(e), _) => d.child(
                    div()
                        .id(SharedString::from(format!("error-{}", self.label)))
                        .role(gpui::Role::Alert)
                        .aria_label(format!("{}. {e}", self.label))
                        .text_size(t.metrics.text_sm)
                        .line_height(px(20.))
                        .text_color(c.danger)
                        .child(e),
                ),
                (None, Some(h)) => d.child(
                    div()
                        .id(SharedString::from(format!("hint-{}", self.label)))
                        .min_w_0()
                        .text_size(t.metrics.text_xs)
                        .line_height(px(16.))
                        .text_color(c.text_muted)
                        .line_clamp(2)
                        .tooltip(Tooltip::text(h.clone()))
                        .child(h),
                ),
                (None, None) => d,
            })
    }
}

// ── Checkbox / Switch ───────────────────────────────────────────────────────

/// `Checkbox::new("auto", checked).label("Auto-commit").on_change(|new, w, cx| …)`.
#[derive(IntoElement)]
pub struct Checkbox {
    id: ElementId,
    checked: bool,
    label: Option<SharedString>,
    disabled: bool,
    on_change: Option<BoolHandler>,
}

impl Checkbox {
    pub fn new(id: impl Into<ElementId>, checked: bool) -> Self {
        Self {
            id: id.into(),
            checked,
            label: None,
            disabled: false,
            on_change: None,
        }
    }
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    /// Called with the new checked value.
    pub fn on_change(mut self, f: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
}

impl RenderOnce for Checkbox {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let checked = self.checked;
        let on_change = self.on_change.filter(|_| !self.disabled);
        let hover = c.hover;
        div()
            .id(self.id)
            .role(gpui::Role::CheckBox)
            .aria_label(self.label.clone().unwrap_or_else(|| "Checkbox".into()))
            .aria_toggled(checked.into())
            .aria_disabled(self.disabled)
            .flex()
            .min_w_0()
            .items_center()
            .gap(t.metrics.gap)
            .rounded(t.metrics.radius_sm)
            .when(self.disabled, |d| d.opacity(0.6).cursor_not_allowed())
            .when(on_change.is_some(), |d| {
                d.focusable()
                    .tab_stop(true)
                    .min_h(px(32.))
                    .px(px(4.))
                    .cursor_pointer()
                    .focus_visible(|s| s.shadow(focus_ring(c.accent)))
                    .hover(move |s| s.bg(hover))
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(16.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if checked { c.accent } else { c.text_muted })
                    .bg(if checked { c.accent } else { c.background })
                    .font_family(mlc_ui_theme::icons::FONT)
                    .text_size(px(14.))
                    .text_color(c.accent_text)
                    .line_height(px(16.))
                    .when(checked, |d| d.child(crate::icons::CHECK)),
            )
            .when_some(self.label, |d, l| {
                d.child(div().min_w_0().text_size(t.metrics.text_base).text_color(c.text).child(l))
            })
            .when_some(on_change, |d, f| {
                d.on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    f(&!checked, window, cx);
                })
            })
    }
}

/// Toggle switch. Same API as [`Checkbox`].
#[derive(IntoElement)]
pub struct Switch {
    accessible_name: Option<SharedString>,
    id: ElementId,
    on: bool,
    label: Option<SharedString>,
    disabled: bool,
    on_change: Option<BoolHandler>,
}

impl Switch {
    /// Name for an adjacent text label, without duplicating it inside the control.
    pub fn aria_label(mut self, name: impl Into<SharedString>) -> Self {
        self.accessible_name = Some(name.into());
        self
    }
    pub fn new(id: impl Into<ElementId>, on: bool) -> Self {
        Self {
            id: id.into(),
            accessible_name: None,
            on,
            label: None,
            disabled: false,
            on_change: None,
        }
    }
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    pub fn on_change(mut self, f: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
}

impl RenderOnce for Switch {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let on = self.on;
        let on_change = self.on_change.filter(|_| !self.disabled);
        let hover = c.hover;
        div()
            .id(self.id)
            .role(gpui::Role::Switch)
            .aria_label(
                self.accessible_name
                    .or_else(|| self.label.clone())
                    .unwrap_or_else(|| "Switch".into()),
            )
            .aria_toggled(on.into())
            .aria_disabled(self.disabled)
            .flex()
            .min_w_0()
            .items_center()
            .gap(t.metrics.gap)
            .rounded(t.metrics.radius_sm)
            .when(self.disabled, |d| d.opacity(0.6).cursor_not_allowed())
            .when(on_change.is_some(), |d| {
                d.focusable()
                    .tab_stop(true)
                    .min_h(px(32.))
                    .px(px(4.))
                    .cursor_pointer()
                    .focus_visible(|s| s.shadow(focus_ring(c.accent)))
                    .hover(move |s| s.bg(hover))
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .w(px(42.))
                    .h(px(25.))
                    .p(px(2.))
                    .rounded_full()
                    .bg(if on { c.accent } else { c.border_strong })
                    .when(on, |d| d.justify_end())
                    .child(div().size(px(21.)).rounded_full().bg(gpui::white())),
            )
            .when_some(self.label, |d, l| {
                d.child(div().min_w_0().text_size(t.metrics.text_base).text_color(c.text).child(l))
            })
            .when_some(on_change, |d, f| {
                d.on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    f(&!on, window, cx);
                })
            })
    }
}

// ── ListRow ─────────────────────────────────────────────────────────────────

/// Dense clickable row (sidebar channels, palette results, agent lists).
#[derive(IntoElement)]
pub struct ListRow {
    id: ElementId,
    nav_label: Option<SharedString>,
    start: Option<AnyElement>,
    label: AnyElement,
    detail: Option<SharedString>,
    end: Option<AnyElement>,
    selected: bool,
    attention: bool,
    muted: bool,
    indent: Pixels,
    height: Option<Pixels>,
    on_click: Option<ClickHandler>,
    on_secondary_click: Option<MouseDownHandler>,
}

impl ListRow {
    /// Navigation rows keep the full name accessible even when it is clipped.
    pub fn navigation(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        let name: SharedString = label.into();
        let mut row = Self::new(id, name.clone());
        row.nav_label = Some(name);
        row
    }

    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        let label: SharedString = label.into();
        Self::custom(id, div().min_w_0().truncate().child(label))
    }
    /// Row whose label is an arbitrary element (e.g. a [`crate::HighlightedLabel`]).
    pub fn custom(id: impl Into<ElementId>, label: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            nav_label: None,
            start: None,
            label: label.into_any_element(),
            detail: None,
            end: None,
            selected: false,
            attention: false,
            muted: false,
            indent: px(0.),
            height: None,
            on_click: None,
            on_secondary_click: None,
        }
    }
    /// Leading element (glyph, avatar, status dot).
    pub fn start(mut self, el: impl IntoElement) -> Self {
        self.start = Some(el.into_any_element());
        self
    }
    /// Leading Phosphor glyph, independent of the label's weight and line box.
    pub fn icon(self, glyph: impl Into<SharedString>) -> Self {
        let glyph: SharedString = glyph.into();
        self.start(
            div()
                .flex_none()
                .size(px(18.))
                .flex()
                .items_center()
                .justify_center()
                .font_family(mlc_ui_theme::icons::FONT)
                .font_weight(FontWeight::NORMAL)
                .text_size(px(17.))
                .line_height(px(18.))
                .child(glyph),
        )
    }
    /// Secondary text after the label (faint).
    pub fn detail(mut self, text: impl Into<SharedString>) -> Self {
        self.detail = Some(text.into());
        self
    }
    /// Trailing element (badge, time, buttons).
    pub fn end(mut self, el: impl IntoElement) -> Self {
        self.end = Some(el.into_any_element());
        self
    }
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
    /// Highlight that something needs the user (e.g. pending permission).
    pub fn attention(mut self, attention: bool) -> Self {
        self.attention = attention;
        self
    }
    /// Dim the label (e.g. stopped agent, read channel).
    pub fn muted(mut self, muted: bool) -> Self {
        self.muted = muted;
        self
    }
    pub fn indent(mut self, indent: Pixels) -> Self {
        self.indent = indent;
        self
    }
    pub fn height(mut self, h: Pixels) -> Self {
        self.height = Some(h);
        self
    }
    pub fn on_click(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Rc::new(f));
        self
    }
    /// Right mouse button down (context menus); `event.position` is window-relative.
    pub fn on_secondary_click(mut self, f: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_secondary_click = Some(Rc::new(f));
        self
    }
}

impl RenderOnce for ListRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let hover = c.hover;
        let navigation = self.nav_label.is_some();
        let text_color = if self.selected || self.attention || (navigation && !self.muted) {
            c.text
        } else if self.muted && !navigation {
            c.text_faint
        } else {
            c.text_muted
        };
        let focus = c.accent;
        let glyph_color = if self.attention {
            c.warning
        } else if self.selected {
            c.accent
        } else {
            c.text_muted
        };
        let hover_text = c.text;
        let on_click = self.on_click;
        let on_secondary = self.on_secondary_click;
        div()
            .id(self.id)
            .when_some(self.nav_label, |d, label| {
                d.role(gpui::Role::Button)
                    .aria_label(label)
                    .aria_selected(self.selected)
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(move |s| s.shadow(focus_ring(focus)))
            })
            .flex()
            .items_center()
            .gap(px(8.))
            .w_full()
            .min_w_0()
            .h(self.height.unwrap_or(t.metrics.row_height))
            .pl(px(8.) + self.indent)
            .pr(px(8.))
            .rounded(t.metrics.radius_sm + px(2.))
            .text_size(t.metrics.text_base)
            .text_color(text_color)
            .when(self.selected, |d| d.bg(if navigation { c.accent_subtle } else { c.selected }))
            .when(self.attention && !self.selected, |d| d.bg(c.warning.opacity(0.09)))
            .when(self.attention || (navigation && self.selected), |d| {
                d.font_weight(FontWeight::MEDIUM)
            })
            .when(!self.selected, |d| d.hover(move |s| s.bg(hover).text_color(hover_text)))
            .when(on_click.is_some(), |d| d.cursor_pointer())
            .when_some(self.start, |d, start| {
                if navigation {
                    d.child(div().flex_none().text_color(glyph_color).child(start))
                } else {
                    d.child(start)
                }
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(6.))
                    .child(self.label)
                    .when_some(self.detail, |d, detail| {
                        d.child(
                            div()
                                .max_w(gpui::relative(0.44))
                                .min_w_0()
                                .text_size(t.metrics.text_xs)
                                .text_color(c.text_muted)
                                .truncate()
                                .child(detail),
                        )
                    }),
            )
            .children(self.end.map(|e| div().flex_none().flex().items_center().gap(px(4.)).child(e)))
            .when_some(on_click, |d, f| d.on_click(move |ev, window, cx| f(ev, window, cx)))
            .when_some(on_secondary, |d, f| {
                d.on_mouse_down(gpui::MouseButton::Right, move |ev, window, cx| f(ev, window, cx))
            })
    }
}

// ── Select ──────────────────────────────────────────────────────────────────

/// One choice in a [`Select`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectOption {
    /// Stable value (id) returned by [`Select::selected_value`].
    pub value: SharedString,
    pub label: SharedString,
    /// Faint secondary text.
    pub detail: Option<SharedString>,
    /// Listed, greyed out, and never chosen by a person (`detail` says why).
    pub disabled: bool,
}

impl SelectOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            detail: None,
            disabled: false,
        }
    }
    /// Value and label are the same string.
    pub fn simple(text: impl Into<SharedString>) -> Self {
        let s: SharedString = text.into();
        Self {
            value: s.clone(),
            label: s,
            detail: None,
            disabled: false,
        }
    }
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }
    /// Grey the option out: neither the pointer nor the keyboard can choose it, and the arrows pass over it. It can still be
    /// the selected one ([`Select::set_selected`]).
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectEvent {
    /// Selection changed to `(index, value)`.
    Changed(usize, SharedString),
}

/// Dropdown select entity. `cx.new(|cx| Select::new(options, cx).selected_index(Some(0)))`,
/// subscribe to [`SelectEvent`].
pub struct Select {
    focus_handle: FocusHandle,
    options: Vec<SelectOption>,
    selected: Option<usize>,
    placeholder: SharedString,
    open: bool,
    field_label: Option<SharedString>,
    cursor: usize,
    trigger_bounds: Rc<std::cell::Cell<Option<gpui::Bounds<Pixels>>>>,
    prefix: String,
    last_input: Option<std::time::Instant>,
    scroll: gpui::UniformListScrollHandle,
    width: Option<Pixels>,
}

impl EventEmitter<SelectEvent> for Select {}

impl Focusable for Select {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Select {
    pub fn new(options: Vec<SelectOption>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle().tab_stop(!options.is_empty()),
            options,
            selected: None,
            placeholder: "Select…".into(),
            open: false,
            field_label: None,
            cursor: 0,
            trigger_bounds: Rc::default(),
            prefix: String::new(),
            last_input: None,
            scroll: gpui::UniformListScrollHandle::new(),
            width: None,
        }
    }
    pub fn field(mut self, label: impl Into<SharedString>) -> Self {
        self.field_label = Some(label.into());
        self
    }
    pub fn selected_index(mut self, ix: Option<usize>) -> Self {
        self.selected = ix.filter(|&i| i < self.options.len());
        self
    }
    pub fn placeholder(mut self, text: impl Into<SharedString>) -> Self {
        self.placeholder = text.into();
        self
    }
    pub fn width(mut self, w: Pixels) -> Self {
        self.width = Some(w);
        self
    }

    pub fn options(&self) -> &[SelectOption] {
        &self.options
    }
    pub fn selected(&self) -> Option<usize> {
        self.selected
    }
    pub fn selected_option(&self) -> Option<&SelectOption> {
        self.selected.and_then(|ix| self.options.get(ix))
    }
    pub fn selected_value(&self) -> Option<SharedString> {
        self.selected_option().map(|o| o.value.clone())
    }
    /// Replace options; keeps the selection if the same value still exists. A list that is open stays open: the
    /// highlighted option and the one at the top of the view keep their places (nobody chooses while options move).
    pub fn set_options(&mut self, options: Vec<SelectOption>, cx: &mut Context<Self>) {
        if self.options == options {
            return;
        }
        let new_place = |old: Option<&SelectOption>| old.and_then(|old| options.iter().position(|o| o.value == old.value));
        let selected = new_place(self.selected_option());
        let cursor = new_place(self.options.get(self.cursor)).unwrap_or(self.cursor.min(options.len().saturating_sub(1)));
        if self.open {
            crate::scroll::keep_top_row(&self.scroll, self.options.len(), |top| new_place(self.options.get(top)));
        }
        self.focus_handle = self.focus_handle.clone().tab_stop(!options.is_empty());
        self.open &= !options.is_empty();
        self.cursor = cursor;
        self.selected = selected;
        self.options = options;
        cx.notify();
    }
    /// Programmatic selection (does not emit).
    pub fn set_selected(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        self.selected = ix.filter(|&i| i < self.options.len());
        cx.notify();
    }
    /// Select by value (does not emit). Returns false if not found.
    pub fn set_selected_value(&mut self, value: &str, cx: &mut Context<Self>) -> bool {
        let ix = self.options.iter().position(|o| o.value.as_ref() == value);
        if ix.is_some() {
            self.selected = ix;
            cx.notify();
        }
        ix.is_some()
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        self.open = !self.open && !self.options.is_empty();
        self.cursor = self.selected.or_else(|| self.free(0..self.options.len())).unwrap_or(0);
        self.prefix.clear();
        if self.open {
            self.scroll.scroll_to_item(self.cursor, gpui::ScrollStrategy::Nearest);
        }
        cx.notify();
    }
    /// The first of `rows` that can be chosen.
    fn free(&self, mut rows: impl Iterator<Item = usize>) -> Option<usize> { rows.find(|ix| self.options.get(*ix).is_some_and(|o| !o.disabled)) }

    fn keys(&mut self, ev: &gpui::KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let count = self.options.len();
        if count == 0 || ev.keystroke.modifiers.control || ev.keystroke.modifiers.platform {
            return;
        }
        let key = ev.keystroke.key.as_str();
        match key {
            "down" | "up" | "enter" | "space" if !self.open => self.toggle(cx),
            _ if !self.open => return,
            "down" | "up" | "pageup" | "pagedown" | "home" | "end" => {
                let at = self.cursor.min(count - 1);
                let (page_up, page_down) = (at.saturating_sub(8), (at + 8).min(count - 1));
                // A page or a jump that ends on a disabled row goes on to the nearest one that can be chosen.
                let to = match key {
                    "down" => self.free((1..count).map(|by| (at + by) % count)),
                    "up" => self.free((1..count).map(|by| (at + count - by) % count)),
                    "pageup" => self.free((0..=page_up).rev().chain(page_up..at)),
                    "pagedown" => self.free((page_down..count).chain((at..page_down).rev())),
                    "home" => self.free(0..count),
                    _ => self.free((0..count).rev()),
                };
                self.cursor = to.unwrap_or(at);
            }
            "escape" => self.open = false,
            "enter" | "space" => self.choose(self.cursor, cx),
            "tab" => {
                self.open = false;
                cx.notify();
                return;
            }
            text if text.chars().count() == 1 && !ev.keystroke.modifiers.alt => {
                if self
                    .last_input
                    .is_none_or(|last| last.elapsed() > std::time::Duration::from_millis(850))
                {
                    self.prefix.clear();
                }
                self.last_input = Some(std::time::Instant::now());
                let start = self.prefix.len();
                self.prefix.push_str(&text.to_lowercase());
                if let Some(index) = self
                    .options
                    .iter()
                    .position(|o| !o.disabled && o.label.to_lowercase().starts_with(&self.prefix))
                {
                    self.cursor = index;
                } else {
                    self.prefix.truncate(start);
                }
            }
            _ => return,
        }
        self.scroll.scroll_to_item(self.cursor, gpui::ScrollStrategy::Nearest);
        cx.stop_propagation();
        cx.notify();
    }

    fn choose(&mut self, ix: usize, cx: &mut Context<Self>) {
        // The list stays open: its row says why. (Enter on the selected one is no choice and only closes.)
        if self.selected != Some(ix) && self.options.get(ix).is_some_and(|o| o.disabled) {
            return;
        }
        self.open = false;
        if let Some(opt) = self.options.get(ix) {
            let changed = self.selected != Some(ix);
            self.selected = Some(ix);
            if changed {
                cx.emit(SelectEvent::Changed(ix, opt.value.clone()));
            }
        }
        cx.notify();
    }
}

// Leave 8 px at the window edge, 4 px at the trigger and 8 px for menu chrome.
fn list_placement(top: Pixels, bottom: Pixels, height: Pixels, count: usize) -> (bool, Pixels) {
    let desired = px(36.) * count.min(8) as f32;
    let below = height - bottom - px(20.);
    let above = top - px(20.);
    let flip = below < desired && above > below;
    let available = if flip { above } else { below };
    (flip, desired.min(available.max(px(0.))))
}

impl Render for Select {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let hover = c.hover;
        let label = self
            .selected_option()
            .map(|o| (o.label.clone(), c.text))
            .unwrap_or((self.placeholder.clone(), c.text_muted));
        let empty = self.options.is_empty();
        let field = self.field_label.clone().unwrap_or_else(|| "Select".into());
        let active = self.options.get(self.cursor).filter(|_| self.open);
        let value = active.map(|o| o.label.clone()).unwrap_or_else(|| label.0.clone());
        let hover_border = c.text_muted;
        let open = self.open;
        let bounds = self.trigger_bounds.clone();
        let me = cx.entity_id();
        let trigger_height = if self.field_label.is_some() { (t.metrics.text_base * 1.45).round() + px(20.) } else { px(32.) };
        let trigger = div()
            .id("select-trigger")
            .role(gpui::Role::ComboBox)
            .aria_label(field.clone())
            .aria_value(value)
            .aria_expanded(open)
            .aria_disabled(empty)
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(Self::keys))
            .on_action(cx.listener(|this, _: &crate::Cancel, _, cx| {
                if this.open {
                    this.open = false;
                    cx.stop_propagation();
                    cx.notify();
                } else {
                    cx.propagate();
                }
            }))
            .focus_visible(|s| s.shadow(focus_ring(c.accent)))
            .flex()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .h(trigger_height)
            .px(px(11.))
            .when_some(self.width, |d, w| d.w(w))
            .when(self.width.is_none(), |d| d.w_full())
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(if open { c.accent } else { c.border })
            .bg(c.hover)
            .when(empty, |d| d.cursor_not_allowed())
            .when(!empty, |d| {
                d.cursor_pointer()
                    .when(!open, |d| d.hover(move |s| s.border_color(hover_border)))
                    .on_click(cx.listener(|this, _, w, cx| {
                        w.focus(&this.focus_handle, cx);
                        this.toggle(cx);
                    }))
            })
            .when(!open, |d| d.tooltip(Tooltip::text(label.0.clone())))
            .text_size(t.metrics.text_base)
            .line_height(px(20.))
            .child(div().flex_1().min_w_0().truncate().text_color(label.1).child(label.0))
            .child(
                div()
                    .flex_none()
                    .font_family(mlc_ui_theme::icons::FONT)
                    .text_size(px(14.))
                    .text_color(c.text_muted)
                    .child(if open {
                        crate::icons::CARET_UP
                    } else {
                        crate::icons::CHEVRON_DOWN
                    }),
            );

        let menu = open.then(|| {
            let rect = self.trigger_bounds.get().unwrap_or_default();
            let viewport = window.viewport_size();
            let (above, height) = list_placement(rect.top(), rect.bottom(), viewport.height, self.options.len());
            let width = rect.size.width.max(px(248.)).min((viewport.width - px(16.)).max(px(0.)));
            let items = gpui::uniform_list(
                "select-options",
                self.options.len(),
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                    let t = cx.theme();
                    let c = &t.colors;
                    range
                        .filter_map(|ix| {
                            let o = this.options.get(ix)?;
                            let selected = Some(ix) == this.selected;
                            Some(
                                div()
                                    .id(("select-opt", ix))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .h(px(36.))
                                    .px(px(8.))
                                    .rounded(t.metrics.radius_sm + px(2.))
                                    .map(|d| if o.disabled { d.cursor_not_allowed().text_color(c.text_faint) } else { d.cursor_pointer().text_color(c.text) })
                                    .role(gpui::Role::ListBoxOption)
                                    .aria_disabled(o.disabled)
                                    .aria_label(o.label.clone())
                                    .aria_selected(selected)
                                    .aria_position_in_set(ix + 1)
                                    .when_some(o.detail.clone(), |d, detail| d.aria_description(detail))
                                    .tooltip(Tooltip::text(match &o.detail {
                                        Some(detail) => format!("{} · {detail}", o.label),
                                        None => o.label.to_string(),
                                    }))
                                    .when(this.cursor == ix, |d| d.bg(c.accent_subtle).shadow(focus_ring(c.accent)))
                                    .when(!o.disabled, |d| d.hover(move |s| s.bg(hover)))
                                    .child(
                                        div()
                                            .flex_none()
                                            .w(px(16.))
                                            .font_family(mlc_ui_theme::icons::FONT)
                                            .text_size(px(16.))
                                            .text_color(if o.disabled { c.text_faint } else { c.accent })
                                            .when(selected, |d| d.child(crate::icons::CHECK)),
                                    )
                                    .child(div().flex_1().min_w_0().truncate().child(o.label.clone()))
                                    .when_some(o.detail.clone(), |d, det| {
                                        d.child(
                                            div()
                                                .min_w_0()
                                                .max_w(width * 0.44)
                                                .truncate()
                                                .text_ellipsis_middle()
                                                .text_size(t.metrics.text_xs)
                                                .text_color(c.text_muted)
                                                .child(det),
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| this.choose(ix, cx)))
                                    .into_any_element(),
                            )
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .guard_scroll(&self.scroll)
            .h(height)
            .w_full();
            // The list is placed where this element sits in the frame being drawn (an absolute child, so its
            // static position is the top-left corner of the trigger), not from the trigger's bounds measured on an
            // earlier frame: after a window resize or while a page scrolls it is never a frame behind its trigger.
            // Only the choices of side, height and width still come from the last measurement.
            let anchor = if above { Anchor::BottomLeft } else { Anchor::TopLeft };
            let offset = if above { gpui::point(px(0.), px(-4.)) } else { gpui::point(px(0.), trigger_height + px(4.)) };
            // Read when the click happens: where the trigger is on screen then.
            let trigger_now = self.trigger_bounds.clone();
            div().absolute().child(mlc_ui_theme::frost(19, None)).child(
                deferred(
                    anchored()
                        .anchor(anchor)
                        .offset(offset)
                        .snap_to_window_with_margin(px(8.))
                        .child(
                            div()
                                .id("select-menu")
                                .role(gpui::Role::ListBox)
                                .aria_label(field)
                                .aria_size_of_set(self.options.len())
                                .occlude()
                                .flex()
                                .flex_col()
                                .w(width)
                                .overflow_hidden()
                                .p(px(3.))
                                .bg(c.surface)
                                .border_1()
                                .border_color(c.border_strong)
                                .rounded(t.metrics.radius)
                                .shadow_lg()
                                .text_size(t.metrics.text_base)
                                .on_mouse_down_out(cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    if trigger_now.get().is_some_and(|trigger| trigger.contains(&ev.position)) {
                                        return;
                                    }
                                    this.open = false;
                                    cx.notify();
                                }))
                                .child(items),
                        ),
                )
                .priority(20),
            )
        });

        div()
            .flex()
            .flex_col()
            .when(self.width.is_none(), |d| d.w_full())
            .min_w_0()
            .on_children_prepainted(move |children, window, _| {
                let next = children.first().copied();
                if bounds.replace(next) != next && open {
                    // Re-place the open menu: re-render this Select only.
                    window.on_next_frame(move |_, cx| cx.notify(me));
                }
            })
            .child(trigger)
            .children(menu)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn replacing_options_tracks_values_and_leaves_an_open_list_open(cx: &mut App) {
        let options = || vec![SelectOption::simple("One"), SelectOption::simple("Two")];
        let select = cx.new(|cx| Select::new(options(), cx).selected_index(Some(99)));
        select.update(cx, |s, cx| {
            assert_eq!(s.selected(), None);
            s.set_selected(Some(1), cx);
            s.toggle(cx);
            assert!(s.open);
            assert_eq!(s.cursor, 1);
            s.set_options(["Zero", "One", "Two"].map(SelectOption::simple).to_vec(), cx);
            assert_eq!((s.open, s.selected(), s.cursor), (true, Some(2), 2));
            s.set_options(vec![SelectOption::simple("One")], cx);
            assert_eq!((s.open, s.selected(), s.cursor), (true, None, 0));
            s.set_options(Vec::new(), cx);
            assert!(!s.open);
            s.toggle(cx);
            assert!(!s.open);
            assert!(s.selected_value().is_none());
        });
    }

    #[test]
    fn dropdown_prefers_below_then_uses_the_larger_side() {
        assert_eq!(list_placement(px(240.), px(280.), px(400.), 2), (false, px(72.)));
        assert_eq!(list_placement(px(240.), px(280.), px(400.), 12), (true, px(220.)));
        assert_eq!(list_placement(px(60.), px(100.), px(240.), 12), (false, px(120.)));
        assert_eq!(list_placement(px(12.), px(52.), px(64.), 1).1, px(0.));
        assert_eq!(list_placement(px(0.), px(40.), px(900.), 400).1, px(288.));
    }
}

/// The open list of a select is a scroll container in an occluding popover over whatever page holds the select: one
/// wheel event moves the list or the page beside the popover, never both.
#[cfg(test)]
mod scroll_tests {
    use gpui::{AnyElement, App, Entity, ScrollHandle, TestAppContext, VisualTestContext, Window, div, prelude::*, px, size};

    use super::{Select, SelectOption};
    use crate::ScrollExt;
    use crate::test_scene::{open, pause, wheel, y};

    /// A 700 px page: 50 px of spacer, a select (y 50..82), a long spacer.
    fn page(select: &Entity<Select>, handle: &ScrollHandle) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
        let (select, handle) = (select.clone(), handle.clone());
        move |_, _| {
            div()
                .size(px(700.))
                .scroll_y("page")
                .track_scroll(&handle)
                .child(div().h(px(50.)))
                .child(div().w(px(300.)).child(select.clone()))
                .child(div().h(px(900.)))
                .into_any_element()
        }
    }

    fn new_select(cx: &mut TestAppContext, options: usize) -> Entity<Select> {
        cx.new(|cx| Select::new((0..options).map(|i| SelectOption::simple(format!("Option {i}"))).collect(), cx))
    }

    /// Opens the select and lets it measure its trigger and place its list.
    fn open_select(select: &Entity<Select>, cx: &mut VisualTestContext) {
        cx.simulate_resize(size(px(700.), px(700.)));
        select.update(cx, |s, cx| s.toggle(cx));
        for _ in 0..4 {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
        }
        cx.run_until_parked();
    }

    fn list_y(select: &Entity<Select>, cx: &mut VisualTestContext) -> f32 {
        select.read_with(cx, |s, _| f32::from(s.scroll.0.borrow().base_handle.offset().y))
    }

    // The list opens below the trigger (y 82..) and is 8 rows of 36 px: (100, 150) is inside it.
    const OVER_LIST: (f32, f32) = (100., 150.);

    /// The options of an open list change (a new branch): the one at the top of the view stays there.
    #[gpui::test]
    fn an_open_list_keeps_its_place_when_options_come_in_above(cx: &mut TestAppContext) {
        let (select, pg) = (new_select(cx, 30), ScrollHandle::new());
        let (_, cx) = open(cx, page(&select, &pg));
        open_select(&select, cx);
        cx.simulate_event(wheel(OVER_LIST.0, OVER_LIST.1, -100.));
        let change = |cx: &mut VisualTestContext, options: Vec<String>| {
            select.update(cx, |s, cx| s.set_options(options.into_iter().map(SelectOption::simple).collect(), cx));
            cx.run_until_parked();
            assert!(select.read_with(cx, |s, _| s.open), "the list stays open");
        };
        let old = || (0..30).map(|i| format!("Option {i}"));
        change(cx, old().collect());
        assert_eq!(list_y(&select, cx), -100., "the same options are no change");
        change(cx, ["A", "B"].map(String::from).into_iter().chain(old()).collect());
        assert_eq!(list_y(&select, cx), -100. - 2. * 36., "two more above");
        change(cx, old().skip(1).collect());
        assert_eq!(list_y(&select, cx), -100. + 36., "one less above");
        change(cx, old().skip(1).take(3).collect());
        assert_eq!(list_y(&select, cx), 0., "all of them fit");
    }

    #[gpui::test]
    fn the_open_list_scrolls_alone_and_the_page_beside_it_scrolls_on_its_own(cx: &mut TestAppContext) {
        let (select, pg) = (new_select(cx, 30), ScrollHandle::new());
        let (_, cx) = open(cx, page(&select, &pg));
        open_select(&select, cx);
        assert!(select.read_with(cx, |s, _| s.open), "the list is open");

        cx.simulate_event(wheel(OVER_LIST.0, OVER_LIST.1, -50.));
        assert_eq!((list_y(&select, cx), y(&pg)), (-50., 0.), "the list scrolls and the page does not");
        cx.simulate_event(wheel(OVER_LIST.0, OVER_LIST.1, -9000.));
        let end = list_y(&select, cx);
        assert!(end < -500., "the list is at its end ({end})");
        pause(cx);
        cx.simulate_event(wheel(OVER_LIST.0, OVER_LIST.1, -30.));
        assert_eq!((list_y(&select, cx), y(&pg)), (end, 0.), "the popover occludes the page: nothing behind it scrolls");
        // Beside the popover (it is 248 px wide and starts at the select's left edge) the page scrolls as usual.
        pause(cx);
        cx.simulate_event(wheel(600., 150., -30.));
        assert_eq!((list_y(&select, cx), y(&pg)), (end, -30.));
        assert!(select.read_with(cx, |s, _| s.open), "scrolling the page does not close the list");
    }

    /// Three options, the second and the last of four greyed out.
    #[gpui::test]
    fn a_disabled_option_cannot_be_chosen_with_the_pointer_or_the_keyboard(cx: &mut TestAppContext) {
        let options = ["Low", "Medium", "High", "Pragma"].map(|o| SelectOption::simple(o).disabled(matches!(o, "Medium" | "Pragma")));
        let select = cx.new(|cx| Select::new(options.to_vec(), cx).field("Effort").selected_index(Some(0)));
        let told = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (heard, pg) = (told.clone(), ScrollHandle::new());
        let _watch = cx.update(|cx| cx.subscribe(&select, move |_, super::SelectEvent::Changed(_, value), _| heard.borrow_mut().push(value.to_string())));
        let (_, cx) = open(cx, page(&select, &pg));
        open_select(&select, cx);
        let state = |cx: &mut VisualTestContext| select.read_with(cx, |s, _| (s.open, s.cursor, s.selected_value().unwrap().to_string()));

        // A click on the row does nothing: the list stays, and the reason with it.
        crate::test_scene::a11y_on(cx);
        let click = |cx: &mut VisualTestContext, label: &str| {
            let (left, top, right, bottom) = crate::test_scene::a11y_rect(cx, Some(gpui::accesskit::Role::ListBoxOption), label).expect("the row is drawn");
            cx.simulate_click(gpui::point(px((left + right) / 2.), px((top + bottom) / 2.)), gpui::Modifiers::none());
        };
        click(cx, "Pragma");
        assert_eq!(state(cx), (true, 0, "Low".into()));

        // The arrows, the jumps and typing pass over it.
        cx.update(|window, cx| window.focus(&gpui::Focusable::focus_handle(&select, cx), cx));
        for (key, cursor) in [("down", 2), ("down", 0), ("up", 2), ("up", 0), ("end", 2), ("home", 0), ("pagedown", 2), ("pageup", 0), ("m", 0), ("p", 0), ("h", 2)] {
            cx.simulate_keystrokes(key);
            assert_eq!(state(cx), (true, cursor, "Low".into()), "after `{key}`");
        }
        cx.simulate_keystrokes("enter");
        assert_eq!((state(cx), told.borrow().clone()), ((false, 2, "High".into()), vec!["High".to_string()]));

        // Selected from outside it shows, and the keyboard leaves it for the nearest one that can be chosen.
        select.update(cx, |s, cx| s.set_selected(Some(3), cx));
        open_select(&select, cx);
        assert_eq!(state(cx), (true, 3, "Pragma".into()));
        cx.simulate_keystrokes("up");
        assert_eq!(state(cx), (true, 2, "Pragma".into()));
        assert_eq!(told.borrow().len(), 1);
        click(cx, "Low");
        assert_eq!((state(cx).2, told.borrow().len()), ("Low".to_string(), 2), "the others are chosen with a click");
    }

    #[gpui::test]
    fn a_short_list_does_not_scroll_and_still_blocks_the_page_behind_it(cx: &mut TestAppContext) {
        let (select, pg) = (new_select(cx, 3), ScrollHandle::new());
        let (_, cx) = open(cx, page(&select, &pg));
        open_select(&select, cx);
        cx.simulate_event(wheel(OVER_LIST.0, 100., -50.));
        assert_eq!((list_y(&select, cx), y(&pg)), (0., 0.), "three options fit: the list has nothing to scroll");
    }
}

/// The open list sits under (or over) its trigger in the very frame the trigger moves in (a window resize, a page that
/// scrolls), not one frame later.
#[cfg(test)]
mod placement_tests {
    use gpui::{AnyElement, App, Entity, ScrollHandle, TestAppContext, VisualTestContext, Window, accesskit, div, prelude::*, px, size};

    use super::{Select, SelectOption};
    use crate::ScrollExt;
    use crate::test_scene::{a11y_on, a11y_rect, open, wheel};

    /// A select in a 300 px column centred in the window, `above` px from the top: its trigger moves when the window
    /// is resized.
    fn centered(select: &Entity<Select>, above: f32) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
        let select = select.clone();
        move |_, _| {
            div()
                .size_full()
                .flex()
                .justify_center()
                .child(div().w(px(300.)).pt(px(above)).child(div().debug_selector(|| "host".into()).child(select.clone())))
                .into_any_element()
        }
    }

    fn new_select(cx: &mut TestAppContext, options: usize) -> Entity<Select> {
        cx.new(|cx| Select::new((0..options).map(|i| SelectOption::simple(format!("Option {i}"))).collect(), cx).field("Kind"))
    }

    /// Opens the select and draws until it has measured its trigger; then switches accessibility on.
    fn open_and_settle(select: &Entity<Select>, cx: &mut VisualTestContext) {
        select.update(cx, |s, cx| s.toggle(cx));
        for _ in 0..4 {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
        }
        cx.run_until_parked();
        a11y_on(cx);
    }

    /// The open list's (left, top, right, bottom).
    fn popup(cx: &mut VisualTestContext) -> (f32, f32, f32, f32) {
        a11y_rect(cx, Some(accesskit::Role::ListBox), "Kind").expect("the list is drawn")
    }

    fn host(cx: &mut VisualTestContext) -> (f32, f32, f32, f32) {
        let b = cx.debug_bounds("host").expect("the select is drawn");
        (f32::from(b.left()), f32::from(b.top()), f32::from(b.right()), f32::from(b.bottom()))
    }

    #[gpui::test]
    fn the_list_follows_its_trigger_in_the_frame_the_window_is_resized(cx: &mut TestAppContext) {
        let select = new_select(cx, 5);
        let (_, cx) = open(cx, centered(&select, 60.));
        cx.simulate_resize(size(px(900.), px(700.)));
        open_and_settle(&select, cx);
        let (at, shown) = (host(cx), popup(cx));
        assert_eq!((shown.0, shown.1), (at.0, at.3 + 4.), "at rest the list is 4 px under the trigger");

        // The window gets narrower: the trigger moves 100 px to the left. Look at the first frame drawn after that.
        cx.simulate_resize(size(px(700.), px(700.)));
        let (at, shown) = (host(cx), popup(cx));
        assert_eq!(at.0, 200., "the trigger moved");
        assert_eq!((shown.0, shown.1), (200., at.3 + 4.), "the list moved with it, in the same frame");
    }

    #[gpui::test]
    fn a_list_that_opens_upwards_sits_on_top_of_its_trigger_and_follows_it(cx: &mut TestAppContext) {
        // Near the bottom of a 400 px window there is no room below: the list opens upwards.
        let select = new_select(cx, 8);
        let (_, cx) = open(cx, centered(&select, 320.));
        cx.simulate_resize(size(px(900.), px(400.)));
        open_and_settle(&select, cx);
        let (at, shown) = (host(cx), popup(cx));
        assert_eq!((shown.0, shown.3), (at.0, at.1 - 4.), "the list ends 4 px above the trigger");
        assert!(shown.1 >= 0., "and it fits in the window");

        cx.simulate_resize(size(px(700.), px(400.)));
        let (at, shown) = (host(cx), popup(cx));
        assert_eq!((shown.0, shown.3), (at.0, at.1 - 4.), "the list moved with its trigger in the same frame");
    }

    #[gpui::test]
    fn the_list_follows_its_trigger_in_the_frame_the_page_scrolls(cx: &mut TestAppContext) {
        let (select, page) = (new_select(cx, 5), ScrollHandle::new());
        let (sel, pg) = (select.clone(), page.clone());
        let (_, cx) = open(cx, move |_, _| {
            div()
                .size(px(700.))
                .scroll_y("page")
                .track_scroll(&pg)
                .child(div().h(px(100.)))
                .child(div().w(px(300.)).child(div().debug_selector(|| "host".into()).child(sel.clone())))
                .child(div().h(px(1500.)))
                .into_any_element()
        });
        cx.simulate_resize(size(px(700.), px(700.)));
        open_and_settle(&select, cx);
        let (at, shown) = (host(cx), popup(cx));
        assert_eq!((shown.0, shown.1), (at.0, at.3 + 4.));
        // The pointer is beside the list (it is 300 wide at the left edge of the page).
        cx.simulate_event(wheel(600., 300., -40.));
        let (now, shown) = (host(cx), popup(cx));
        assert_eq!(now.1, at.1 - 40., "the page scrolled and the trigger with it");
        assert_eq!((shown.0, shown.1), (now.0, now.3 + 4.), "the list moved with it, in the same frame");
    }
}
