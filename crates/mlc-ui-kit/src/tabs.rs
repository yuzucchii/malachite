//! Tab bar (underline / pill / segmented styles).

use std::rc::Rc;

use gpui::{AnyElement, App, ElementId, FontWeight, SharedString, Window, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme;

use crate::display::Badge;

type IndexHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabsVariant {
    /// Text tabs with an accent underline on the active one (Chat | Trajectory).
    #[default]
    Underline,
    /// Rounded pills.
    Pill,
    /// Joined segmented control inside a bordered track.
    Segmented,
}

/// One tab.
#[derive(Clone, Debug)]
pub struct TabItem {
    pub label: SharedString,
    pub icon: Option<SharedString>,
    pub badge: Option<SharedString>,
    pub closable: bool,
}

impl TabItem {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self { label: label.into(), icon: None, badge: None, closable: false }
    }
    pub fn icon(mut self, glyph: impl Into<SharedString>) -> Self {
        self.icon = Some(glyph.into());
        self
    }
    pub fn badge(mut self, badge: impl Into<SharedString>) -> Self {
        self.badge = Some(badge.into());
        self
    }
    pub fn closable(mut self, closable: bool) -> Self {
        self.closable = closable;
        self
    }
}

/// `Tabs::new("chat-tabs").tab("Chat").tab("Trajectory").selected(ix).on_select(|ix, w, cx| …)`
#[derive(IntoElement)]
pub struct Tabs {
    id: ElementId,
    items: Vec<TabItem>,
    selected: usize,
    variant: TabsVariant,
    on_select: Option<IndexHandler>,
    on_close: Option<IndexHandler>,
    end_slot: Option<AnyElement>,
    full_width: bool,
}

impl Tabs {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            items: Vec::new(),
            selected: 0,
            variant: TabsVariant::Underline,
            on_select: None,
            on_close: None,
            end_slot: None,
            full_width: false,
        }
    }
    pub fn tab(mut self, label: impl Into<SharedString>) -> Self {
        self.items.push(TabItem::new(label));
        self
    }
    pub fn item(mut self, item: TabItem) -> Self {
        self.items.push(item);
        self
    }
    pub fn items(mut self, items: impl IntoIterator<Item = TabItem>) -> Self {
        self.items.extend(items);
        self
    }
    pub fn selected(mut self, ix: usize) -> Self {
        self.selected = ix;
        self
    }
    pub fn variant(mut self, variant: TabsVariant) -> Self {
        self.variant = variant;
        self
    }
    pub fn on_select(mut self, f: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Rc::new(f));
        self
    }
    /// Close-button handler for tabs marked `closable`.
    pub fn on_close(mut self, f: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(f));
        self
    }
    /// Element right-aligned after the tabs.
    pub fn end_slot(mut self, el: impl IntoElement) -> Self {
        self.end_slot = Some(el.into_any_element());
        self
    }
    /// Stretch tabs to fill the width (segmented).
    pub fn full_width(mut self) -> Self {
        self.full_width = true;
        self
    }
}

impl RenderOnce for Tabs {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let variant = self.variant;
        let tabs = self.items.into_iter().enumerate().map(|(ix, item)| {
            let active = ix == self.selected;
            let on_select = self.on_select.clone();
            let on_close = self.on_close.clone();
            let hover_bg = c.hover;
            let hover_text = c.text;
            let mut tab = div()
                .id(ElementId::NamedChild(std::sync::Arc::new(self.id.clone()), format!("tab-{ix}").into()))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .cursor_pointer()
                .whitespace_nowrap()
                .text_size(t.metrics.text_sm)
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if active { c.text } else { c.text_muted })
                .when(self.full_width, |d| d.flex_1());
            tab = match variant {
                TabsVariant::Underline => tab
                    .h_full()
                    .px(px(10.))
                    .border_b_2()
                    .border_color(if active { c.accent } else { gpui::transparent_black() })
                    .hover(move |s| s.text_color(hover_text)),
                TabsVariant::Pill => tab
                    .h(px(26.))
                    .px(px(10.))
                    .rounded_full()
                    .when(active, |d| d.bg(c.accent_subtle).text_color(c.accent_hover))
                    .when(!active, |d| d.hover(move |s| s.bg(hover_bg).text_color(hover_text))),
                TabsVariant::Segmented => tab
                    .h(px(24.))
                    .px(px(10.))
                    .rounded(t.metrics.radius_sm + px(2.))
                    .when(active, |d| d.bg(c.elevated).shadow_sm())
                    .when(!active, |d| d.hover(move |s| s.text_color(hover_text))),
            };
            tab.when_some(item.icon, |d, i| d.child(i))
                .child(item.label)
                .when_some(item.badge, |d, b| d.child(Badge::new(b)))
                .when(item.closable && on_close.is_some(), |d| {
                    let on_close = on_close.clone();
                    d.child(
                        div()
                            .id(("tab-close", ix))
                            .flex_none()
                            .px(px(3.))
                            .rounded(px(3.))
                            .text_size(px(10.))
                            .text_color(c.text_faint)
                            .hover(move |s| s.bg(hover_bg).text_color(hover_text))
                            .child("✕")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                if let Some(f) = &on_close {
                                    f(&ix, window, cx);
                                }
                            }),
                    )
                })
                .on_click(move |_, window, cx| {
                    if let Some(f) = &on_select {
                        f(&ix, window, cx);
                    }
                })
        });
        let row = div().flex().items_center().min_w_0();
        let row = match variant {
            TabsVariant::Underline => row.h_full().gap(px(2.)),
            TabsVariant::Pill => row.gap(px(4.)),
            TabsVariant::Segmented => row
                .gap(px(2.))
                .p(px(2.))
                .rounded(t.metrics.radius)
                .bg(c.background)
                .border_1()
                .border_color(c.border),
        };
        div()
            .id(self.id.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap(t.metrics.gap)
            .when(variant == TabsVariant::Underline, |d| d.h_full())
            .when(self.full_width, |d| d.w_full())
            .child(row.when(self.full_width, |d| d.w_full()).children(tabs))
            .children(self.end_slot)
    }
}
