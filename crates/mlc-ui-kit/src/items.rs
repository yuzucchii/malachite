//! Per-widget item views: how the ITEMS INSIDE a widget that holds a collection are laid out
//! (List rows, Grid tiles or Cards). The widget keeps its place and size in the dock; only its
//! content changes. One shared component so widgets do not each reimplement it:
//!
//! * [`ItemView`]: the mode, with a stable key for the widget's saved state (an absent or
//!   unknown key is `List`, so snapshots saved before this existed load as a list).
//! * [`ItemViewSwitch`]: the small `List | Grid | Cards` segmented switch for a widget header.
//! * [`ItemCollection`]: lays out already-rendered items. `List` is a plain column; `Grid` and
//!   `Cards` wrap into as many equal tiles per row as fit (`min_width` of the mode), inside a
//!   scroll container whose [`ScrollHandle`] reveals the keyboard cursor.
//! * [`step`]: the pure keyboard navigation (arrows, home/end, page up/down) for the mode.
//!
//! A widget with a long variable-height list may keep its own virtualised list for `List` and
//! use [`ItemCollection`] for the wrapped modes.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ElementId, FontWeight, IntoElement, ParentElement, Pixels, RenderOnce, ScrollHandle, SharedString, Styled, Window, canvas,
    div, prelude::*, px,
};
use mlc_ui_theme::ActiveTheme as _;

use crate::scroll::ScrollExt;

/// Gap between tiles and cards, in px.
pub const GAP: f32 = 8.;

/// How a collection widget shows its items.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ItemView {
    #[default]
    List,
    Grid,
    Cards,
}

impl ItemView {
    pub const ALL: [ItemView; 3] = [ItemView::List, ItemView::Grid, ItemView::Cards];

    pub fn label(self) -> &'static str {
        match self {
            ItemView::List => "List",
            ItemView::Grid => "Grid",
            ItemView::Cards => "Cards",
        }
    }

    /// The name saved in the widget's state.
    pub fn key(self) -> &'static str {
        match self {
            ItemView::List => "list",
            ItemView::Grid => "grid",
            ItemView::Cards => "cards",
        }
    }

    /// Parses a saved name. `None` for an unknown one (callers use the default, `List`).
    pub fn from_key(key: &str) -> Option<ItemView> {
        ItemView::ALL.into_iter().find(|v| v.key() == key)
    }

    /// The mode saved in a widget's state JSON (`"view"`); `List` when absent or unknown.
    pub fn from_state(state: &serde_json::Value) -> ItemView {
        state.get("view").and_then(serde_json::Value::as_str).and_then(ItemView::from_key).unwrap_or_default()
    }

    /// Writes the mode into a widget's state object; `List` (the default) is not written.
    pub fn save_into(self, state: &mut serde_json::Value) {
        if self != ItemView::List
            && let Some(map) = state.as_object_mut()
        {
            map.insert("view".into(), self.key().into());
        }
    }

    /// Narrowest a tile of this mode gets before the row wraps, in px (a list has one column).
    pub fn min_width(self) -> f32 {
        match self {
            ItemView::List => f32::MAX,
            ItemView::Grid => 168.,
            ItemView::Cards => 300.,
        }
    }

    /// Whether items are laid out as wrapped tiles.
    pub fn is_wrapped(self) -> bool {
        self != ItemView::List
    }
}

/// Items per row for a container `width` px wide (at least 1).
pub fn columns(view: ItemView, width: f32) -> usize {
    if !view.is_wrapped() || !width.is_finite() || width <= 0. {
        return 1;
    }
    (((width + GAP) / (view.min_width() + GAP)).floor() as usize).max(1)
}

/// Keyboard navigation: the cursor after `key` (None: the key does nothing here). A list moves
/// with up/down; tiles also with left/right, and up/down jump a whole row. While `editing` (a
/// search box has the focus) left/right/home/end belong to the text. Wraps around at the ends
/// of a list and stops at the ends of a grid.
pub fn step(view: ItemView, key: &str, command: bool, editing: bool, cursor: usize, len: usize, columns: usize) -> Option<usize> {
    let end = len.checked_sub(1)?;
    let cursor = cursor.min(end);
    let cols = if view.is_wrapped() { columns.max(1) } else { 1 };
    Some(match key {
        "up" if cols == 1 => if cursor == 0 { end } else { cursor - 1 },
        "down" if cols == 1 => (cursor + 1) % len,
        "up" => cursor.checked_sub(cols).unwrap_or(cursor),
        "down" => (cursor + cols).min(end),
        "left" if view.is_wrapped() && !editing => cursor.saturating_sub(1),
        "right" if view.is_wrapped() && !editing => (cursor + 1).min(end),
        "pageup" => cursor.saturating_sub(6 * cols),
        "pagedown" => (cursor + 6 * cols).min(end),
        "home" if command || !editing => 0,
        "end" if command || !editing => end,
        _ => return None,
    })
}

type Change = Rc<dyn Fn(ItemView, &mut Window, &mut App)>;

/// The `List | Grid | Cards` switch for a widget's header.
#[derive(IntoElement)]
pub struct ItemViewSwitch {
    id: ElementId,
    view: ItemView,
    on_change: Option<Change>,
}

impl ItemViewSwitch {
    pub fn new(id: impl Into<ElementId>, view: ItemView) -> Self {
        Self { id: id.into(), view, on_change: None }
    }

    pub fn on_change(mut self, f: impl Fn(ItemView, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
}

impl RenderOnce for ItemViewSwitch {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let (hover, selected_bg, text, muted) = (c.hover, c.selected, c.text, c.text_muted);
        let id = self.id.clone();
        let buttons = ItemView::ALL.into_iter().enumerate().map(|(ix, view)| {
            let active = view == self.view;
            let on_change = self.on_change.clone();
            div()
                .id(ElementId::NamedChild(std::sync::Arc::new(id.clone()), view.key().into()))
                .debug_selector(move || format!("item-view:{}", view.key()))
                .role(gpui::Role::RadioButton)
                .aria_label(format!("{} view", view.label()))
                .aria_selected(active)
                .focusable()
                .tab_stop(ix == 0 || active)
                .flex()
                .items_center()
                .justify_center()
                .h(px(22.))
                .px(px(7.))
                .rounded(t.metrics.radius_sm)
                .cursor_pointer()
                .text_size(t.metrics.text_xs)
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if active { text } else { muted })
                .when(active, |d| d.bg(selected_bg))
                .when(!active, |d| d.hover(move |s| s.bg(hover).text_color(text)))
                .child(SharedString::from(view.label()))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    if let Some(f) = &on_change {
                        f(view, window, cx);
                    }
                })
        });
        div()
            .id(self.id)
            .role(gpui::Role::RadioGroup)
            .aria_label("Item view")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(1.))
            .p(px(2.))
            .rounded(t.metrics.radius)
            .bg(c.hover.opacity(0.6))
            .children(buttons)
    }
}

/// Lays out already-rendered items in the chosen view.
#[derive(IntoElement)]
pub struct ItemCollection {
    id: ElementId,
    view: ItemView,
    items: Vec<AnyElement>,
    width: Option<Rc<Cell<f32>>>,
    scroll: Option<ScrollHandle>,
}

impl ItemCollection {
    pub fn new(id: impl Into<ElementId>, view: ItemView, items: Vec<AnyElement>) -> Self {
        Self { id: id.into(), view, items, width: None, scroll: None }
    }

    /// Records the container's width here every frame, for [`columns`] (the keyboard).
    pub fn measure(mut self, width: Rc<Cell<f32>>) -> Self {
        self.width = Some(width);
        self
    }

    /// Tracks scrolling so the widget can reveal the cursor (`ScrollHandle::scroll_to_item`).
    pub fn track_scroll(mut self, handle: &ScrollHandle) -> Self {
        self.scroll = Some(handle.clone());
        self
    }
}

impl RenderOnce for ItemCollection {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let view = self.view;
        let width = self.width.clone();
        let scroll = self.scroll.clone();
        let items = self.items.into_iter().map(|item| match view {
            ItemView::List => div().w_full().flex_none().child(item),
            // Equal tiles: each starts at the mode's minimum width and the row's spare room is shared.
            _ => div().flex_basis(px(view.min_width())).flex_grow(1.).flex_shrink(1.).min_w(px(0.)).max_w_full().child(item),
        });
        div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .gap(px(if view.is_wrapped() { GAP } else { 4. }))
            .scroll_y(self.id)
            .when_some(scroll, |d, handle| d.track_scroll(&handle))
            .when(view.is_wrapped(), |d| d.flex_row().flex_wrap().content_start().items_start().pb(px(GAP)))
            .when(!view.is_wrapped(), |d| d.flex_col())
            .children(items)
            .when_some(width, |d, cell| {
                d.child(
                    canvas(
                        move |bounds, _, _| {
                            let w: Pixels = bounds.size.width;
                            cell.set(f32::from(w));
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn view_round_trips_through_widget_state_and_old_state_is_a_list() {
        for view in ItemView::ALL {
            let mut state = json!({"scope": "all"});
            view.save_into(&mut state);
            assert_eq!(ItemView::from_state(&state), view);
        }
        let mut list = json!({"scope": "all"});
        ItemView::List.save_into(&mut list);
        assert!(list.get("view").is_none(), "the default is not written");
        assert_eq!(ItemView::from_state(&json!({"scope": "all"})), ItemView::List);
        assert_eq!(ItemView::from_state(&json!({"view": "mosaic"})), ItemView::List);
        assert_eq!(ItemView::from_state(&json!(null)), ItemView::List);
    }

    #[test]
    fn columns_follow_the_width_and_a_list_has_one() {
        assert_eq!(columns(ItemView::List, 2000.), 1);
        assert_eq!(columns(ItemView::Grid, 100.), 1);
        assert_eq!(columns(ItemView::Grid, 560.), 3);
        assert_eq!(columns(ItemView::Cards, 560.), 1);
        assert_eq!(columns(ItemView::Cards, 700.), 2);
        assert_eq!(columns(ItemView::Grid, 0.), 1);
    }

    #[test]
    fn keys_move_the_cursor_by_the_layout() {
        let nav = |v, k, edit, c, len, cols| step(v, k, false, edit, c, len, cols);
        // A list wraps with up/down and ignores left/right.
        assert_eq!(nav(ItemView::List, "down", false, 4, 5, 1), Some(0));
        assert_eq!(nav(ItemView::List, "up", false, 0, 5, 1), Some(4));
        assert_eq!(nav(ItemView::List, "left", false, 2, 5, 1), None);
        // A grid of 3 columns: down jumps a row, right moves one, edges stop.
        assert_eq!(nav(ItemView::Grid, "down", false, 1, 8, 3), Some(4));
        assert_eq!(nav(ItemView::Grid, "down", false, 6, 8, 3), Some(7));
        assert_eq!(nav(ItemView::Grid, "up", false, 1, 8, 3), Some(1));
        assert_eq!(nav(ItemView::Grid, "right", false, 7, 8, 3), Some(7));
        assert_eq!(nav(ItemView::Cards, "left", false, 0, 8, 2), Some(0));
        // While typing in a search box the text keeps left/right.
        assert_eq!(nav(ItemView::Grid, "right", true, 1, 8, 3), None);
        assert_eq!(nav(ItemView::Grid, "home", true, 4, 8, 3), None);
        assert_eq!(step(ItemView::Grid, "home", true, true, 4, 8, 3), Some(0));
        assert_eq!(nav(ItemView::Grid, "end", false, 0, 8, 3), Some(7));
        assert_eq!(nav(ItemView::Grid, "down", false, 0, 0, 3), None);
    }
}

/// An item collection is a scroll container inside a dock pane or a page: one wheel event moves the collection or the
/// container behind it, never both.
#[cfg(test)]
mod scroll_tests {
    use gpui::{AnyElement, App, ScrollHandle, TestAppContext, Window, div, prelude::*, px};

    use super::{ItemCollection, ItemView};
    use crate::ScrollExt;
    use crate::test_scene::{open, pause, redraw, wheel, y};

    /// A 300 px page: 50 px of spacer, the 200 px tall collection of 40 rows (y 50..250), a long spacer.
    fn page(view: ItemView, items: &ScrollHandle, page: &ScrollHandle) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
        let (items, page) = (items.clone(), page.clone());
        move |_, _| {
            let rows = (0..40).map(|i| div().h(px(60.)).child(format!("item {i}")).into_any_element()).collect();
            div()
                .size(px(300.))
                .scroll_y("page")
                .track_scroll(&page)
                .child(div().h(px(50.)))
                .child(div().h(px(200.)).flex().flex_col().child(ItemCollection::new("items", view, rows).track_scroll(&items)))
                .child(div().h(px(800.)))
                .into_any_element()
        }
    }

    #[gpui::test]
    fn a_collection_in_a_page_scrolls_alone_and_hands_the_wheel_over_at_its_end(cx: &mut TestAppContext) {
        for view in ItemView::ALL {
            let (items, pg) = (ScrollHandle::new(), ScrollHandle::new());
            let (_, cx) = open(cx, page(view, &items, &pg));
            assert!(f32::from(items.max_offset().y) > 500., "{view:?}: the collection overflows");
            cx.simulate_event(wheel(100., 150., -40.));
            assert_eq!((y(&items), y(&pg)), (-40., 0.), "{view:?}: the collection moves and the page does not");
            cx.simulate_event(wheel(100., 150., -90000.));
            let end = y(&items);
            assert_eq!(end, -f32::from(items.max_offset().y), "{view:?}: to its end");
            cx.simulate_event(wheel(100., 150., -30.));
            assert_eq!((y(&items), y(&pg)), (end, 0.), "{view:?}: the end holds the rest of the gesture");
            pause(cx);
            cx.simulate_event(wheel(100., 150., -30.));
            assert_eq!((y(&items), y(&pg)), (end, -30.), "{view:?}: a new flick at the end scrolls the page");
        }
    }

    /// An agent card with a long command to approve, a skill card with a log: an item that scrolls inside the
    /// collection, which scrolls inside the page.
    #[gpui::test]
    fn a_scroller_inside_an_item_moves_alone_and_the_collection_gets_the_wheel_at_its_end(cx: &mut TestAppContext) {
        let (items, inner, pg) = (ScrollHandle::new(), ScrollHandle::new(), ScrollHandle::new());
        let (it, inn, pgh) = (items.clone(), inner.clone(), pg.clone());
        let (_, cx) = open(cx, move |_, _| {
            let rows = (0..10)
                .map(|i| match i {
                    // The first item is 120 px tall: a 100 px viewport of 400 px of command text, and 20 px of margin.
                    0 => div().h(px(120.)).child(div().h(px(100.)).w_full().scroll_y("command").track_scroll(&inn).child(div().h(px(400.)))).into_any_element(),
                    _ => div().h(px(120.)).into_any_element(),
                })
                .collect();
            div()
                .size(px(300.))
                .scroll_y("page")
                .track_scroll(&pgh)
                .child(div().h(px(50.)))
                .child(div().h(px(200.)).flex().flex_col().child(ItemCollection::new("items", ItemView::List, rows).track_scroll(&it)))
                .child(div().h(px(800.)))
                .into_any_element()
        });
        // The command box is the first thing in the collection: y 50..150.
        cx.simulate_event(wheel(100., 100., -40.));
        assert_eq!((y(&inner), y(&items), y(&pg)), (-40., 0., 0.), "the command box moves alone");
        cx.simulate_event(wheel(100., 100., -9000.));
        assert_eq!((y(&inner), y(&items), y(&pg)), (-300., 0., 0.), "to its end, and still alone");
        pause(cx);
        cx.simulate_event(wheel(100., 100., -30.));
        assert_eq!((y(&inner), y(&items), y(&pg)), (-300., -30., 0.), "at its end the collection gets the wheel, not the page");
    }

    #[gpui::test]
    fn a_collection_keeps_its_scroll_when_it_is_redrawn_and_reveals_items_for_the_keyboard(cx: &mut TestAppContext) {
        let (items, pg) = (ScrollHandle::new(), ScrollHandle::new());
        let (scene, cx) = open(cx, page(ItemView::List, &items, &pg));
        cx.simulate_event(wheel(100., 150., -100.));
        redraw(cx, &scene);
        assert_eq!(y(&items), -100., "a redraw does not reset the position");
        // The cursor row is brought into view through the caller's handle (the children are the rows).
        items.scroll_to_item(30);
        redraw(cx, &scene);
        // Row 30 spans 1800..1860 of the content; the viewport is 200 px: it is in view for offsets 1660..=1800.
        assert!((1660.0..=1800.0).contains(&-y(&items)), "row 30 is in view now: {}", y(&items));
    }
}
