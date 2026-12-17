//! Form helpers: [`Field`], [`Checkbox`], [`Switch`], [`ListRow`] and the
//! [`Select`] dropdown entity.

use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, ClickEvent, Context, ElementId, EventEmitter, FocusHandle, Focusable,
    FontWeight, MouseDownEvent, Pixels, SharedString, Window, anchored, deferred, div, prelude::*, px,
};
use mlc_ui_theme::ActiveTheme;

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
    children: Vec<AnyElement>,
}

impl Field {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self { label: label.into(), hint: None, error: None, required: false, children: Vec::new() }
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
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .w_full()
            .child(
                div()
                    .flex()
                    .gap(px(2.))
                    .text_size(t.metrics.text_sm)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c.text_muted)
                    .child(self.label)
                    .when(self.required, |d| d.child(div().text_color(c.danger).child("*"))),
            )
            .children(self.children)
            .map(|d| match (self.error, self.hint) {
                (Some(e), _) => d.child(div().text_size(t.metrics.text_xs).text_color(c.danger).child(e)),
                (None, Some(h)) => d.child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(h)),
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
        Self { id: id.into(), checked, label: None, disabled: false, on_change: None }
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
        div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(8.))
            .when(self.disabled, |d| d.opacity(0.5))
            .when(!self.disabled, |d| d.cursor_pointer())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(16.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if checked { c.accent } else { c.border_strong })
                    .bg(if checked { c.accent } else { c.background })
                    .text_size(px(11.))
                    .text_color(c.accent_text)
                    .when(checked, |d| d.child("✓")),
            )
            .when_some(self.label, |d, l| d.child(div().text_size(t.metrics.text_sm).text_color(c.text).child(l)))
            .when_some(on_change, |d, f| d.on_click(move |_, window, cx| f(&!checked, window, cx)))
    }
}

/// Toggle switch. Same API as [`Checkbox`].
#[derive(IntoElement)]
pub struct Switch {
    id: ElementId,
    on: bool,
    label: Option<SharedString>,
    disabled: bool,
    on_change: Option<BoolHandler>,
}

impl Switch {
    pub fn new(id: impl Into<ElementId>, on: bool) -> Self {
        Self { id: id.into(), on, label: None, disabled: false, on_change: None }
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
        div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(8.))
            .when(self.disabled, |d| d.opacity(0.5))
            .when(!self.disabled, |d| d.cursor_pointer())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .w(px(30.))
                    .h(px(18.))
                    .p(px(2.))
                    .rounded_full()
                    .bg(if on { c.accent } else { c.border_strong })
                    .when(on, |d| d.justify_end())
                    .child(div().size(px(14.)).rounded_full().bg(c.accent_text)),
            )
            .when_some(self.label, |d, l| d.child(div().text_size(t.metrics.text_sm).text_color(c.text).child(l)))
            .when_some(on_change, |d, f| d.on_click(move |_, window, cx| f(&!on, window, cx)))
    }
}

// ── ListRow ─────────────────────────────────────────────────────────────────

/// Dense clickable row (sidebar channels, palette results, agent lists).
#[derive(IntoElement)]
pub struct ListRow {
    id: ElementId,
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
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        let label: SharedString = label.into();
        Self::custom(id, div().min_w_0().truncate().child(label))
    }
    /// Row whose label is an arbitrary element (e.g. a [`crate::HighlightedLabel`]).
    pub fn custom(id: impl Into<ElementId>, label: impl IntoElement) -> Self {
        Self {
            id: id.into(),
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
    /// Leading unicode glyph in muted color.
    pub fn icon(self, glyph: impl Into<SharedString>) -> Self {
        let glyph: SharedString = glyph.into();
        self.start(div().flex_none().w(px(16.)).flex().justify_center().opacity(0.75).child(glyph))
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
        let text_color = if self.selected || self.attention {
            c.text
        } else if self.muted {
            c.text_faint
        } else {
            c.text_muted
        };
        let hover_text = c.text;
        let on_click = self.on_click;
        let on_secondary = self.on_secondary_click;
        div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(8.))
            .w_full()
            .min_w_0()
            .h(self.height.unwrap_or(t.metrics.row_height))
            .pl(px(8.) + self.indent)
            .pr(px(6.))
            .rounded(t.metrics.radius_sm + px(2.))
            .text_size(t.metrics.text_base)
            .text_color(text_color)
            .when(self.selected, |d| d.bg(c.selected))
            .when(self.attention && !self.selected, |d| d.bg(c.warning.opacity(0.12)))
            .when(self.attention, |d| d.font_weight(FontWeight::SEMIBOLD))
            .when(!self.selected, |d| d.hover(move |s| s.bg(hover).text_color(hover_text)))
            .when(on_click.is_some(), |d| d.cursor_pointer())
            .children(self.start)
            .child(div().flex().flex_1().min_w_0().items_center().gap(px(6.)).child(self.label).when_some(
                self.detail,
                |d, detail| {
                    d.child(
                        div()
                            .flex_none()
                            .text_size(t.metrics.text_xs)
                            .text_color(c.text_faint)
                            .whitespace_nowrap()
                            .child(detail),
                    )
                },
            ))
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
}

impl SelectOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self { value: value.into(), label: label.into(), detail: None }
    }
    /// Value and label are the same string.
    pub fn simple(text: impl Into<SharedString>) -> Self {
        let s: SharedString = text.into();
        Self { value: s.clone(), label: s, detail: None }
    }
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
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
            focus_handle: cx.focus_handle(),
            options,
            selected: None,
            placeholder: "Select…".into(),
            open: false,
            width: None,
        }
    }
    pub fn selected_index(mut self, ix: Option<usize>) -> Self {
        self.selected = ix;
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
    /// Replace options; keeps the selection if the same value still exists.
    pub fn set_options(&mut self, options: Vec<SelectOption>, cx: &mut Context<Self>) {
        let prev = self.selected_value();
        self.options = options;
        self.selected = prev.and_then(|v| self.options.iter().position(|o| o.value == v));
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

    fn choose(&mut self, ix: usize, cx: &mut Context<Self>) {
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

impl Render for Select {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let hover = c.hover;
        let label = self
            .selected_option()
            .map(|o| (o.label.clone(), c.text))
            .unwrap_or((self.placeholder.clone(), c.text_faint));
        let open = self.open;
        let trigger = div()
            .id("select-trigger")
            .track_focus(&self.focus_handle)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .h(px(30.))
            .px(px(10.))
            .when_some(self.width, |d, w| d.w(w))
            .when(self.width.is_none(), |d| d.w_full())
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(if open { c.accent } else { c.border_strong })
            .bg(c.background)
            .cursor_pointer()
            .text_size(t.metrics.text_base)
            .child(div().min_w_0().truncate().text_color(label.1).child(label.0))
            .child(div().flex_none().text_size(px(10.)).text_color(c.text_muted).child("▾"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.open = !this.open;
                cx.notify();
            }));

        let menu = open.then(|| {
            let items = self.options.iter().enumerate().map(|(ix, o)| {
                let selected = Some(ix) == self.selected;
                div()
                    .id(("select-opt", ix))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(t.metrics.radius_sm + px(2.))
                    .cursor_pointer()
                    .text_color(c.text)
                    .when(selected, |d| d.bg(c.selected))
                    .hover(move |s| s.bg(hover))
                    .child(div().flex_none().w(px(12.)).text_color(c.accent).child(if selected { "✓" } else { "" }))
                    .child(div().flex_1().min_w_0().truncate().child(o.label.clone()))
                    .when_some(o.detail.clone(), |d, det| {
                        d.child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_faint).child(det))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.choose(ix, cx)))
            });
            deferred(
                anchored().anchor(Anchor::TopLeft).snap_to_window_with_margin(px(8.)).child(
                    div()
                        .id("select-menu")
                        .occlude()
                        .mt(px(4.))
                        .flex()
                        .flex_col()
                        .min_w(self.width.unwrap_or(px(200.)))
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .p(px(4.))
                        .bg(c.elevated)
                        .border_1()
                        .border_color(c.border_strong)
                        .rounded(t.metrics.radius)
                        .shadow_lg()
                        .text_size(t.metrics.text_sm)
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.open = false;
                            cx.notify();
                        }))
                        .children(items),
                ),
            )
            .priority(20)
        });

        div().flex().flex_col().when(self.width.is_none(), |d| d.w_full()).child(trigger).children(menu)
    }
}
