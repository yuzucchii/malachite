//! Disclosure section: a clickable header row with a chevron and a body.

use std::rc::Rc;

use gpui::{AnyElement, App, ElementId, SharedString, Window, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme;

type ToggleHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

/// `Collapsible::new("reasoning-42", "Thought for 3s").default_open(false).child(body)`.
///
/// Uncontrolled by default (open state kept in element state while rendered);
/// call [`Collapsible::open`] + [`Collapsible::on_toggle`] for a controlled one.
#[derive(IntoElement)]
pub struct Collapsible {
    id: ElementId,
    header: AnyElement,
    header_end: Option<AnyElement>,
    children: Vec<AnyElement>,
    open: Option<bool>,
    default_open: bool,
    on_toggle: Option<ToggleHandler>,
    bordered: bool,
    muted_header: bool,
}

impl Collapsible {
    pub fn new(id: impl Into<ElementId>, header: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            header: header.into_any_element(),
            header_end: None,
            children: Vec::new(),
            open: None,
            default_open: false,
            on_toggle: None,
            bordered: false,
            muted_header: true,
        }
    }
    /// Header from plain text.
    pub fn text(id: impl Into<ElementId>, title: impl Into<SharedString>) -> Self {
        Self::new(id, div().min_w_0().truncate().child(title.into()))
    }
    /// Controlled open state.
    pub fn open(mut self, open: bool) -> Self {
        self.open = Some(open);
        self
    }
    /// Initial state when uncontrolled.
    pub fn default_open(mut self, open: bool) -> Self {
        self.default_open = open;
        self
    }
    /// Called with the *new* open state.
    pub fn on_toggle(mut self, f: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Rc::new(f));
        self
    }
    /// Element at the right side of the header (e.g. a badge or timestamp).
    pub fn header_end(mut self, el: impl IntoElement) -> Self {
        self.header_end = Some(el.into_any_element());
        self
    }
    /// Draw the whole thing as a bordered card.
    pub fn bordered(mut self, bordered: bool) -> Self {
        self.bordered = bordered;
        self
    }
    /// Use the regular text color for the header instead of muted.
    pub fn strong_header(mut self) -> Self {
        self.muted_header = false;
        self
    }
}

impl ParentElement for Collapsible {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for Collapsible {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = match self.open {
            Some(_) => None,
            None => {
                let default_open = self.default_open;
                Some(window.use_keyed_state(
                    ElementId::NamedChild(std::sync::Arc::new(self.id.clone()), "open".into()),
                    cx,
                    move |_, _| default_open,
                ))
            }
        };
        let is_open = self.open.unwrap_or_else(|| state.as_ref().map(|s| *s.read(cx)).unwrap_or(false));
        let t = cx.theme();
        let (text_color, hover_text) =
            if self.muted_header { (t.colors.text_muted, t.colors.text) } else { (t.colors.text, t.colors.text) };
        let on_toggle = self.on_toggle.clone();
        let header = div()
            .id(self.id.clone())
            .flex()
            .items_center()
            .gap(px(6.))
            .min_h(px(24.))
            .when(self.bordered, |d| d.px(t.metrics.gap))
            .cursor_pointer()
            .text_color(text_color)
            .hover(move |s| s.text_color(hover_text))
            .child(
                div()
                    .flex_none()
                    .w(px(10.))
                    .text_size(px(9.))
                    .child(if is_open { "▼" } else { "▶" }),
            )
            .child(div().flex_1().min_w_0().child(self.header))
            .children(self.header_end)
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                let next = !is_open;
                if let Some(state) = &state {
                    state.update(cx, |s, cx| {
                        *s = next;
                        cx.notify();
                    });
                }
                if let Some(f) = &on_toggle {
                    f(&next, window, cx);
                }
            });
        div()
            .flex()
            .flex_col()
            .w_full()
            .when(self.bordered, |d| {
                d.border_1().border_color(t.colors.border).rounded(t.metrics.radius).bg(t.colors.surface).py(px(4.))
            })
            .child(header)
            .when(is_open, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(t.metrics.gap_sm)
                        .pl(px(16.))
                        .pt(px(4.))
                        .when(self.bordered, |d| d.pr(t.metrics.gap).pb(px(4.)))
                        .children(self.children),
                )
            })
    }
}
