//! Tab bar (underline / pill / segmented styles).

use std::rc::Rc;

use gpui::{AnyElement, App, ElementId, FontWeight, SharedString, Window, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme;

use crate::button::focus_ring;
use crate::display::Badge;
use crate::{ButtonSize, IconButton, Tooltip};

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
        Self {
            label: label.into(),
            icon: None,
            badge: None,
            closable: false,
        }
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
    label: Option<SharedString>,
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
            label: None,
            items: Vec::new(),
            selected: 0,
            variant: TabsVariant::Underline,
            on_select: None,
            on_close: None,
            end_slot: None,
            full_width: false,
        }
    }
    /// Accessible name for the group, independent of the current selection.
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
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

fn navigation_target(key: &str, ix: usize, count: usize) -> Option<usize> {
    if ix >= count {
        return None;
    }
    match key {
        "left" => Some(if ix == 0 { count - 1 } else { ix - 1 }),
        "right" => Some((ix + 1) % count),
        "home" => Some(0),
        "end" => Some(count - 1),
        _ => None,
    }
}

impl RenderOnce for Tabs {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let count = self.items.len();
        let selected = self.selected.min(count.saturating_sub(1));
        let group = std::sync::Arc::new(self.id.clone());
        // Keep one tab stop per group. Reuse the handles when selection changes.
        let handles: Rc<Vec<_>> = Rc::new(
            (0..count)
                .map(|ix| {
                    let key = ElementId::NamedChild(group.clone(), format!("focus-{ix}").into());
                    window
                        .use_keyed_state(key, cx, |_, cx| cx.focus_handle())
                        .read(cx)
                        .clone()
                        .tab_stop(ix == selected)
                })
                .collect(),
        );
        let t = cx.theme();
        let c = &t.colors;
        let variant = self.variant;
        let compact = self.full_width && window.viewport_size().width < px(440.);
        let tabs = self.items.into_iter().enumerate().map(|(ix, item)| {
            let active = ix == selected;
            let on_select = self.on_select.clone();
            let on_close = self.on_close.clone().filter(|_| item.closable);
            let hover_bg = c.hover;
            let hover_text = c.text;
            let focus = handles.clone();
            let select_key = on_select.clone();
            let mut tab = div()
                .id(ElementId::NamedChild(group.clone(), format!("tab-{ix}").into()))
                .role(gpui::Role::Tab)
                .aria_label(item.label.clone())
                .aria_selected(active)
                .aria_position_in_set(ix + 1)
                .track_focus(&handles[ix])
                .focus_visible(|s| s.shadow(focus_ring(c.accent)))
                .on_key_down(move |ev, w, cx| {
                    if ev.keystroke.modifiers.modified() || !focus[ix].is_focused(w) {
                        return;
                    }
                    if let Some(next) = navigation_target(&ev.keystroke.key, ix, count)
                        && let Some(select) = &select_key
                    {
                        cx.stop_propagation();
                        if next != ix {
                            w.focus(&focus[next], cx);
                            select(&next, w, cx);
                        }
                    }
                })
                .flex()
                .min_w_0()
                .items_center()
                .justify_center()
                .gap(t.metrics.gap_sm)
                .px(if compact { px(4.) } else { px(8.) })
                .cursor_pointer()
                .whitespace_nowrap()
                .text_size(if compact { t.metrics.text_xs } else { t.metrics.text_sm })
                .line_height(px(20.))
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if active { c.text } else { c.text_muted })
                .tooltip(Tooltip::text(item.label.clone()))
                .when(!active, |d| d.hover(move |s| s.bg(hover_bg).text_color(hover_text)))
                .when(self.full_width, |d| d.flex_1());
            tab = match variant {
                TabsVariant::Underline => {
                    tab.h_full()
                        .border_b_2()
                        .border_color(if active { c.accent } else { gpui::transparent_black() })
                }
                TabsVariant::Pill => tab
                    .h(px(28.))
                    .rounded(t.metrics.radius)
                    .when(active, |d| d.bg(c.accent_subtle)),
                TabsVariant::Segmented => tab
                    .h(px(32.))
                    .rounded(t.metrics.radius_sm)
                    .border_1()
                    .border_color(if active { c.hover } else { gpui::transparent_black() })
                    .when(active, |d| d.bg(c.selected)),
            };
            tab.when_some(item.icon.filter(|_| !compact), |d, i| {
                d.child(
                    div()
                        .flex_none()
                        .font_family(mlc_ui_theme::icons::FONT)
                        .font_weight(FontWeight::NORMAL)
                        .text_size(px(16.))
                        .when(active, |d| d.text_color(c.accent))
                        .child(i),
                )
            })
            .child(div().min_w_0().truncate().child(item.label.clone()))
            .when_some(item.badge, |d, b| d.child(Badge::new(b)))
            .when_some(on_close, |d, close| {
                d.child(
                    IconButton::new(("tab-close", ix), crate::icons::CLOSE)
                        .size(ButtonSize::Xs)
                        .tooltip(format!("Close {}", item.label))
                        .on_click(move |_, w, cx| close(&ix, w, cx)),
                )
            })
            .on_click(move |_, window, cx| {
                if let Some(f) = &on_select {
                    cx.stop_propagation();
                    f(&ix, window, cx);
                }
            })
        });
        let row = div()
            .id("tab-list")
            .role(gpui::Role::TabList)
            .aria_size_of_set(count)
            .when_some(self.label, |d, label| d.aria_label(label))
            .flex()
            .items_center()
            .min_w_0();
        let row = match variant {
            TabsVariant::Underline => row.h_full(),
            TabsVariant::Pill => row.gap(t.metrics.gap_sm),
            TabsVariant::Segmented => row
                .gap(t.metrics.gap_sm)
                // A 1 px border and 3 px inset align the track with 40 px inputs.
                .p(px(3.))
                .rounded(t.metrics.radius)
                .bg(c.hover)
                .border_1()
                .border_color(gpui::transparent_black()),
        };
        div()
            .id(self.id)
            .flex()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap(t.metrics.gap)
            .when(variant == TabsVariant::Underline, |d| d.h_full())
            .when(self.full_width, |d| d.w_full())
            .child(row.when(self.full_width, |d| d.flex_1()).children(tabs))
            .children(self.end_slot)
    }
}

#[cfg(test)]
mod tests {
    use super::navigation_target;

    #[test]
    fn arrow_keys_wrap_and_home_end_jump_without_stealing_tab() {
        assert_eq!(navigation_target("left", 0, 3), Some(2));
        assert_eq!(navigation_target("right", 2, 3), Some(0));
        assert_eq!(navigation_target("home", 1, 3), Some(0));
        assert_eq!(navigation_target("end", 1, 3), Some(2));
        assert_eq!(navigation_target("tab", 0, 3), None);
        assert_eq!(navigation_target("end", 0, 0), None);
        assert_eq!(navigation_target("right", 0, 1), Some(0));
    }
}
