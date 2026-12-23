//! One wheel event moves one scroll container (docs/specs/scroll.md), for the containers of the dock itself:
//!
//! * the dock's viewport, which scrolls when the window is smaller than the layout's minimum. It is the OUTER container of
//!   every widget there is, so it must only move when what is under the pointer does not;
//! * the tab strip of a header, which a vertical wheel pans;
//! * the lists of the dock's popups (the view launcher, the view switcher, the header editor). A popup dims the window and
//!   is modal: neither the wheel nor a press nor the pointer gets through to what it dims.
//!
//! The widgets here scroll the way real ones do: a `div`, a `uniform_list`, a `gpui::list` (the chat), a box inside a page.

mod support;

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    App, AppContext as _, Bounds, Context, InteractiveElement as _, IntoElement, ListAlignment, ListState, Modifiers, MouseButton,
    ParentElement as _, Pixels, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, TestAppContext,
    TouchPhase, UniformListScrollHandle, Window, div, list, point, px, size, uniform_list,
};
use mlc_ui_scroll::scene::{event, pause, swipe, wheel};
use mlc_ui_scroll::{ListScrollExt, ScrollExt, UniformListScrollExt};
use mlc_ui_workspace::{
    AnyWidget, Axis, KindTraits, LayoutSnapshot, PlacementStyle, TreeSnapshot, Widget, WidgetRegistry, WidgetSnapshot,
};
use serde_json::{Value, json};
use support::{Fixture, cmd, setup};

/// Every scroll container of this crate takes part in scroll arbitration (docs/specs/scroll.md).
#[test]
fn no_raw_scroll_containers() {
    mlc_ui_scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
}

// ── widgets that scroll ────────────────────────────────────────────────────────────────────────────────

const ROWS: usize = 20;
const ROW: f32 = 40.;

/// What a widget scrolls with.
enum Body {
    /// A `div` (a settings page, the daemons).
    Area(ScrollHandle),
    /// A `uniform_list` (the process table, the project tree).
    Uniform(UniformListScrollHandle),
    /// A `gpui::list` (the chat).
    List(ListState),
    /// A box inside a page (a code block in a message).
    Nested { page: ScrollHandle, block: ScrollHandle },
    /// Nothing: a button that fills the widget.
    Still,
}

/// A widget with that body. `state["label"]` is its title.
struct Page {
    kind: SharedString,
    label: String,
    body: Body,
    clicks: Rc<Cell<usize>>,
    hovered: Rc<Cell<bool>>,
}

impl Page {
    fn new(kind: SharedString, state: &Value) -> Self {
        let body = match kind.as_ref() {
            "area" => Body::Area(ScrollHandle::new()),
            "uniform" => Body::Uniform(UniformListScrollHandle::new()),
            "list" => Body::List(ListState::new(ROWS, ListAlignment::Top, px(200.))),
            "nested" => Body::Nested { page: ScrollHandle::new(), block: ScrollHandle::new() },
            _ => Body::Still,
        };
        let label = state["label"].as_str().unwrap_or(&kind).to_string();
        Self { kind, label, body, clicks: Rc::default(), hovered: Rc::default() }
    }

    /// Where its scroller is, and where the one inside it is (both 0 at the top).
    fn offsets(&self) -> (f32, f32) {
        let y = |handle: &ScrollHandle| f32::from(handle.offset().y);
        match &self.body {
            Body::Area(handle) => (y(handle), 0.),
            Body::Uniform(handle) => (y(&handle.0.borrow().base_handle), 0.),
            Body::List(state) => (f32::from(state.scroll_px_offset_for_scrollbar().y), 0.),
            Body::Nested { page, block } => (y(page), y(block)),
            Body::Still => (0., 0.),
        }
    }
}

impl Widget for Page {
    fn kind(&self) -> SharedString {
        self.kind.clone()
    }
    fn title(&self, _: &App) -> SharedString {
        self.label.clone().into()
    }
    fn save_state(&self, _: &App) -> Value {
        json!({"label": self.label})
    }
}

impl Render for Page {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let row = |i: usize| div().h(px(ROW)).w_full().flex_none().child(format!("row {i}"));
        let page = || div().size_full().flex().flex_col();
        match &self.body {
            Body::Area(handle) => page().scroll_y("area").track_scroll(handle).children((0..ROWS).map(row)).into_any_element(),
            Body::Uniform(handle) => uniform_list("uniform", ROWS, move |range, _, _| range.map(row).collect::<Vec<_>>())
                .guard_scroll(handle)
                .size_full()
                .into_any_element(),
            Body::List(state) => {
                list(state.clone(), move |i, _, _| row(i).into_any_element()).guard_scroll(state, "list").size_full().into_any_element()
            }
            Body::Nested { page: outer, block } => {
                let lines = div().flex_none().w_full().h(px(300.));
                page()
                    .scroll_y("page")
                    .track_scroll(outer)
                    .child(row(0))
                    .child(div().debug_selector(|| "block".into()).flex_none().h(px(100.)).scroll_y("block").track_scroll(block).child(lines))
                    .children((1..ROWS).map(row))
                    .into_any_element()
            }
            Body::Still => {
                let (clicks, hovered) = (self.clicks.clone(), self.hovered.clone());
                div()
                    .id("button")
                    .size_full()
                    .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
                    .on_hover(move |on, _, _| hovered.set(*on))
                    .into_any_element()
            }
        }
    }
}

const KINDS: [&str; 5] = ["area", "uniform", "list", "nested", "still"];
/// The smallest pane of every kind here.
const MIN: f32 = 300.;
/// Two such panes and the divider between them.
const TWO: f32 = 2. * MIN + 5.;

fn tabs(widgets: &[(&str, &str)]) -> TreeSnapshot<WidgetSnapshot> {
    TreeSnapshot::tabs(widgets.iter().map(|(kind, label)| WidgetSnapshot::new(*kind, json!({"label": label}))).collect())
}

/// Opens a window of `width` x `height` that is all dock, with `root` in it.
fn dock<'a>(cx: &'a mut TestAppContext, root: TreeSnapshot<WidgetSnapshot>, width: f32, height: f32) -> Fixture<'a> {
    let mut f = setup(cx, &[], LayoutSnapshot::default(), width, height);
    f.vcx.update(|_, cx| {
        let registry = cx.default_global::<WidgetRegistry>();
        for kind in KINDS {
            let traits = KindTraits { min_size: Some((MIN, MIN)), ..Default::default() };
            registry.register_with(kind, kind, traits, move |state, _, cx| AnyWidget::new(cx.new(|_| Page::new(kind.into(), &state))));
        }
    });
    f.vcx.simulate_resize(size(px(width), px(height)));
    f.update(|d, window, cx| d.restore(LayoutSnapshot::new(root), window, cx));
    f
}

/// Two panes, one above the other (or side by side), each showing one widget named after its kind.
fn pair<'a>(cx: &'a mut TestAppContext, axis: Axis, kinds: [&str; 2], width: f32, height: f32) -> Fixture<'a> {
    let root = TreeSnapshot::split(axis, kinds.iter().map(|kind| (0.5, tabs(&[(kind, kind)]))).collect());
    dock(cx, root, width, height)
}

/// Reads the widget titled `label`.
fn page<R>(f: &mut Fixture, label: &str, read: impl FnOnce(&Page) -> R) -> R {
    f.read(|d, cx| {
        let found = d.widgets().into_iter().filter_map(|w| w.downcast::<Page>()).find(|w| w.read(cx).label == label);
        read(found.unwrap_or_else(|| panic!("no widget {label} is shown")).read(cx))
    })
}

/// Where the widget titled `label` is scrolled to.
fn at(f: &mut Fixture, label: &str) -> f32 {
    page(f, label, |p| p.offsets().0)
}

/// Where the dock is scrolled to: the header of its first pane starts at the window's corner.
fn dock_at(f: &mut Fixture) -> (f32, f32) {
    let pane = f.pane_ids()[0].0;
    let bar = f.bounds(format!("dock-bar:{pane}")).expect("the header is drawn");
    (f32::from(bar.left()), f32::from(bar.top()))
}

fn drawn(f: &mut Fixture, selector: &str) -> Bounds<Pixels> {
    f.bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"))
}

fn centre(f: &mut Fixture, selector: &str) -> (f32, f32) {
    let c = drawn(f, selector).center();
    (f32::from(c.x), f32::from(c.y))
}

fn click(f: &mut Fixture, (x, y): (f32, f32)) {
    f.vcx.simulate_click(point(px(x), px(y)), Modifiers::none());
    f.vcx.run_until_parked();
}

fn point_at(f: &mut Fixture, (x, y): (f32, f32)) {
    f.vcx.simulate_mouse_move(point(px(x), px(y)), None::<MouseButton>, Modifiers::none());
    f.vcx.run_until_parked();
}

// ── a widget in a dock that scrolls ────────────────────────────────────────────────────────────────────

/// The owner's case: "if you're pointing the mouse at the innermost child, the outer ones don't scroll".
#[gpui::test]
fn the_wheel_over_a_widget_scrolls_it_alone_and_after_a_pause_at_its_end_the_dock(cx: &mut TestAppContext) {
    for kind in ["area", "uniform", "list"] {
        // 400 px of window for 605 px of panes: the dock scrolls by up to 205.
        let mut f = pair(cx, Axis::Vertical, [kind, "still"], 500., 400.);
        let (x, y) = (200., 150.);
        f.vcx.simulate_event(wheel(x, y, -30.));
        assert_eq!((at(&mut f, kind), dock_at(&mut f)), (-30., (0., 0.)), "{kind}: the widget scrolls, the dock does not");

        // A long flick runs past the end of the widget: the rest of it does not leak into the dock.
        for step in 0..40 {
            f.vcx.simulate_event(wheel(x, y, -60.));
            assert_eq!(dock_at(&mut f), (0., 0.), "{kind}: step {step} of the flick reached the dock");
        }
        let end = -(ROWS as f32 * ROW - (MIN - 50.));
        assert_eq!(at(&mut f, kind), end, "{kind}: at its end");

        // A new gesture there is the dock's, and stays the dock's.
        pause(f.vcx);
        for step in 1..=3 {
            f.vcx.simulate_event(wheel(x, y, -30.));
            assert_eq!((at(&mut f, kind), dock_at(&mut f)), (end, (0., -30. * step as f32)), "{kind}: the dock takes over");
        }

        // Back up: the widget is under the pointer and can move, so it goes first.
        pause(f.vcx);
        f.vcx.simulate_event(wheel(x, y, 30.));
        assert_eq!((at(&mut f, kind), dock_at(&mut f)), (end + 30., (0., -90.)), "{kind}: and back, alone");
    }
}

/// Three deep, as a code block in a chat in a small window: each level hands over to the next one out, one at a time.
#[gpui::test]
fn a_box_in_a_page_in_a_dock_hands_the_wheel_out_one_level_at_a_time(cx: &mut TestAppContext) {
    let mut f = pair(cx, Axis::Vertical, ["nested", "still"], 500., 400.);
    let (x, y) = (200., 150.);
    let all = |f: &mut Fixture| {
        let (page, block) = page(f, "nested", Page::offsets);
        (block, page, dock_at(f).1)
    };
    for _ in 0..12 {
        f.vcx.simulate_event(wheel(x, y, -30.));
        let (_, page, dock) = all(&mut f);
        assert_eq!((page, dock), (0., 0.), "only the box moves while the pointer is on it");
    }
    assert_eq!(all(&mut f), (-200., 0., 0.), "the box is at its end");

    pause(f.vcx);
    for _ in 0..40 {
        f.vcx.simulate_event(wheel(x, y, -30.));
        let (block, _, dock) = all(&mut f);
        assert_eq!((block, dock), (-200., 0.), "then only the page");
    }
    let (_, page_end, _) = all(&mut f);
    assert!(page_end < -400., "the page is at its end: {page_end}");

    pause(f.vcx);
    f.vcx.simulate_event(wheel(x, y, -30.));
    assert_eq!(all(&mut f), (-200., page_end, -30.), "then only the dock");
}

/// A flick that scrolls the dock carries the widgets along under a pointer that rests: they must not take it over.
#[gpui::test]
fn a_flick_that_scrolls_the_dock_is_not_taken_by_a_widget_that_slides_under_the_pointer(cx: &mut TestAppContext) {
    for kind in ["area", "uniform"] {
        let mut f = pair(cx, Axis::Vertical, ["still", kind], 500., 400.);
        let (x, y) = (200., 290.);
        for step in 1..=10 {
            f.vcx.simulate_event(wheel(x, y, -30.));
            let expected = (30. * step as f32).min(TWO - 400.);
            assert_eq!((dock_at(&mut f), at(&mut f, kind)), ((0., -expected), 0.), "{kind}: step {step} of the flick");
        }
        assert!(f32::from(drawn(&mut f, &format!("dock-tab:{kind}")).bottom()) < y, "{kind}: the widget did slide under the pointer");
        // After a pause it is an ordinary widget under the pointer.
        pause(f.vcx);
        f.vcx.simulate_event(wheel(x, y, -30.));
        assert_eq!((dock_at(&mut f).1, at(&mut f, kind)), (-(TWO - 400.), -30.), "{kind}: a new gesture is the widget's");
    }
}

/// The widgets go up and down: a swipe to the side belongs to the dock when the window is too narrow for the panes.
#[gpui::test]
fn a_sideways_swipe_over_a_widget_pans_the_dock(cx: &mut TestAppContext) {
    for kind in ["area", "uniform", "list"] {
        let mut f = pair(cx, Axis::Horizontal, [kind, "still"], 500., 400.);
        let (x, y) = (150., 150.);
        f.vcx.simulate_event(swipe(x, y, -20.));
        assert_eq!((at(&mut f, kind), dock_at(&mut f)), (0., (-20., 0.)), "{kind}: the swipe pans the dock");
        pause(f.vcx);
        f.vcx.simulate_event(wheel(x, y, -30.));
        assert_eq!((at(&mut f, kind), dock_at(&mut f)), (-30., (-20., 0.)), "{kind}: the wheel is the widget's");
        // At its end there is nothing left to scroll down: the dock overflows sideways only.
        for _ in 0..40 {
            f.vcx.simulate_event(wheel(x, y, -60.));
        }
        let end = at(&mut f, kind);
        pause(f.vcx);
        f.vcx.simulate_event(wheel(x, y, -60.));
        assert_eq!((at(&mut f, kind), dock_at(&mut f)), (end, (-20., 0.)), "{kind}: nothing moves");
    }
}

/// A hand that scrolls down often starts with a pixel to the side. The dock may pan by that pixel; the gesture is the
/// widget's all the same, also a slow one.
#[gpui::test]
fn a_scroll_that_starts_with_a_pixel_to_the_side_is_still_the_widgets(cx: &mut TestAppContext) {
    for kind in ["area", "uniform", "list"] {
        for step in [-3., -20.] {
            let mut f = pair(cx, Axis::Horizontal, [kind, "still"], 500., 400.);
            f.vcx.simulate_event(event(150., 150., -1., 0., TouchPhase::Started));
            for _ in 0..12 {
                std::thread::sleep(std::time::Duration::from_millis(3));
                f.vcx.simulate_event(event(150., 150., 0., step, TouchPhase::Moved));
            }
            let (widget, dock) = (at(&mut f, kind), dock_at(&mut f));
            assert!(widget <= step * 11. && dock.0 >= -2., "{kind}, {step} px a step: the widget is at {widget}, the dock at {dock:?}");
        }
    }
}

/// A dock with room for its layout never moves, wherever the widgets are.
#[gpui::test]
fn a_dock_that_fits_its_window_does_not_scroll(cx: &mut TestAppContext) {
    let mut f = pair(cx, Axis::Vertical, ["area", "still"], 500., 700.);
    for _ in 0..40 {
        f.vcx.simulate_event(wheel(200., 150., -60.));
    }
    pause(f.vcx);
    for (x, y) in [(200., 150.), (200., 25.), (200., 600.)] {
        f.vcx.simulate_event(wheel(x, y, -60.));
        f.vcx.simulate_event(swipe(x, y, -60.));
        pause(f.vcx);
    }
    assert_eq!(dock_at(&mut f), (0., 0.));
}

// ── the tab strip ──────────────────────────────────────────────────────────────────────────────────────

/// How far the strip of the first pane is panned: where its first tab is.
fn strip_at(f: &mut Fixture, first: &str) -> f32 {
    let pane = f.pane_ids()[0].0;
    f32::from(drawn(f, &format!("dock-tab:{first}")).left() - drawn(f, &format!("dock-tabs:{pane}")).left())
}

/// A pane of eight tabs side by side (more than fit) above another one, in a window that is too low.
fn long_strip(cx: &mut TestAppContext) -> Fixture<'_> {
    let names = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel"];
    let top = tabs(&names.map(|name| ("still", name)));
    let mut f = dock(cx, TreeSnapshot::split(Axis::Vertical, vec![(0.5, top), (0.5, tabs(&[("still", "still")]))]), 400., 400.);
    f.update(|d, _, cx| d.set_placement(PlacementStyle::Tabbed, cx));
    f
}

#[gpui::test]
fn the_wheel_over_a_tab_strip_pans_the_strip_alone_and_then_the_dock(cx: &mut TestAppContext) {
    let mut f = long_strip(cx);
    let (x, y) = (120., 25.);
    assert_eq!((strip_at(&mut f, "alpha"), dock_at(&mut f)), (0., (0., 0.)));
    // A vertical wheel pans the row of tabs, as people expect of one.
    f.vcx.simulate_event(wheel(x, y, -30.));
    assert_eq!((strip_at(&mut f, "alpha"), dock_at(&mut f)), (-30., (0., 0.)), "the strip pans, the dock stays");
    // So does a sideways swipe.
    f.vcx.simulate_event(swipe(x, y, -30.));
    assert_eq!((strip_at(&mut f, "alpha"), dock_at(&mut f)), (-60., (0., 0.)));
    for step in 0..40 {
        f.vcx.simulate_event(wheel(x, y, -60.));
        assert_eq!(dock_at(&mut f), (0., 0.), "step {step} of the flick reached the dock");
    }
    let end = strip_at(&mut f, "alpha");
    assert!(end < -200., "the strip is at its end: {end}");
    pause(f.vcx);
    f.vcx.simulate_event(wheel(x, y, -20.));
    assert_eq!((strip_at(&mut f, "alpha"), dock_at(&mut f)), (end, (0., -20.)), "after a pause at its end the dock scrolls");
}

#[gpui::test]
fn a_header_with_room_for_its_tabs_leaves_the_wheel_to_the_dock(cx: &mut TestAppContext) {
    let mut f = pair(cx, Axis::Vertical, ["area", "still"], 500., 400.);
    let title = centre(&mut f, "dock-tab:area");
    for (step, spot) in [title, (300., 25.)].into_iter().enumerate() {
        f.vcx.simulate_event(wheel(spot.0, spot.1, -5.));
        assert_eq!((dock_at(&mut f), at(&mut f, "area")), ((0., -5. * (step + 1) as f32), 0.), "over {spot:?}");
        pause(f.vcx);
    }
}

// ── dividers ───────────────────────────────────────────────────────────────────────────────────────────

/// The grab area of a divider lies 3.5 px over both neighbours. The wheel is not for a divider: it scrolls the widget under
/// the pointer, or in the gap between the panes the dock.
#[gpui::test]
fn the_wheel_over_a_divider_scrolls_what_is_under_it(cx: &mut TestAppContext) {
    // The panes end at 300 and begin again at 305: the grab area is 296.5..308.5.
    let mut f = pair(cx, Axis::Vertical, ["area", "still"], 500., 400.);
    f.vcx.simulate_event(wheel(200., 298., -30.));
    assert_eq!((at(&mut f, "area"), dock_at(&mut f)), (-30., (0., 0.)), "the edge of the widget is still the widget");
    pause(f.vcx);
    f.vcx.simulate_event(wheel(200., 302., -30.));
    assert_eq!((at(&mut f, "area"), dock_at(&mut f)), (-30., (0., -30.)), "the gap between the panes is the dock");
}

/// What a divider does take is the pointer: a press on the edge of a widget under the grab area is not the widget's.
#[gpui::test]
fn a_press_on_a_divider_is_not_a_press_on_the_widget_under_it(cx: &mut TestAppContext) {
    let mut f = pair(cx, Axis::Vertical, ["still", "area"], 500., 400.);
    let button = |f: &mut Fixture| page(f, "still", |p| (p.clicks.get(), p.hovered.get()));
    point_at(&mut f, (200., 298.));
    click(&mut f, (200., 298.));
    assert_eq!(button(&mut f), (0, false), "the edge of the button is under the grab area");
    point_at(&mut f, (200., 290.));
    click(&mut f, (200., 290.));
    assert_eq!(button(&mut f), (1, true), "beside it the button works");
}

// ── popups ─────────────────────────────────────────────────────────────────────────────────────────────

/// Opens the launcher (which lists more kinds than fit), the switcher or the header editor of the first pane and returns
/// something in its list to watch.
fn open_popup(f: &mut Fixture, popup: &str) -> &'static str {
    match popup {
        "launcher" => {
            f.keys(&cmd("t"));
            assert!(f.launcher_open());
            "dock-launcher-row:Kind 00"
        }
        "switcher" => {
            let heading = centre(f, "dock-tab:tab 0");
            click(f, heading);
            assert!(f.launcher_open());
            "dock-launcher-row:tab 0"
        }
        _ => {
            let pane = f.pane_ids()[0];
            assert!(f.update(|d, window, cx| d.open_header_editor(pane, window, cx)));
            "dock-editor:show:drag_grip"
        }
    }
}

fn popup_open(f: &mut Fixture) -> bool {
    f.read(|d, _| d.launcher_is_open() || d.header_editor_pane().is_some())
}

/// A window that is too low for its two panes, with a group of twelve tabs in the first (its title opens the switcher).
fn popup_dock(cx: &mut TestAppContext) -> Fixture<'_> {
    let names: Vec<String> = (0..12).map(|i| format!("tab {i}")).collect();
    let group: Vec<(&str, &str)> = names.iter().map(|name| ("still", name.as_str())).collect();
    let root = TreeSnapshot::split(Axis::Vertical, vec![(0.5, tabs(&group)), (0.5, tabs(&[("area", "area")]))]);
    let f = dock(cx, root, 700., 420.);
    f.vcx.update(|_, cx| {
        // The launcher lists the kinds in the order they were registered: these come first in a fresh registry.
        let mut fresh = WidgetRegistry::default();
        for i in 0..30 {
            let kind: SharedString = format!("kind-{i:02}").into();
            let name = kind.clone();
            fresh.register(kind, format!("Kind {i:02}"), move |state, _, cx| AnyWidget::new(cx.new(|_| Page::new(name.clone(), &state))));
        }
        for kind in KINDS {
            let traits = KindTraits { min_size: Some((MIN, MIN)), ..Default::default() };
            fresh.register_with(kind, kind, traits, move |state, _, cx| AnyWidget::new(cx.new(|_| Page::new(kind.into(), &state))));
        }
        cx.set_global(fresh);
    });
    f
}

/// The list of a popup scrolls, alone. At its end, and beside the popup, the wheel moves nothing: neither a widget nor the
/// dock scrolls behind the dim.
#[gpui::test]
fn a_popup_scrolls_its_own_list_and_nothing_behind_it(cx: &mut TestAppContext) {
    for popup in ["launcher", "switcher", "editor"] {
        let mut f = popup_dock(cx);
        // The second pane (the one with a list) is under the lower part of the window.
        let behind = |f: &mut Fixture| (at(f, "area"), dock_at(f));
        let row = open_popup(&mut f, popup);
        let start = drawn(&mut f, row);
        let (x, y) = (f32::from(start.center().x), f32::from(start.center().y) + 60.);
        f.vcx.simulate_event(wheel(x, y, -10.));
        assert_eq!(drawn(&mut f, row).top(), start.top() - px(10.), "{popup}: the wheel scrolls its list");
        assert_eq!(behind(&mut f), (0., (0., 0.)), "{popup}: and nothing else");
        for _ in 0..60 {
            f.vcx.simulate_event(wheel(x, y, -60.));
        }
        pause(f.vcx);
        for _ in 0..3 {
            f.vcx.simulate_event(wheel(x, y, -60.));
        }
        assert_eq!(behind(&mut f), (0., (0., 0.)), "{popup}: not at the end of its list either");

        // Beside it: over the header, the first widget, the list of the second one.
        for spot in [(680., 25.), (690., 150.), (690., 400.)] {
            pause(f.vcx);
            f.vcx.simulate_event(wheel(spot.0, spot.1, -60.));
            f.vcx.simulate_event(swipe(spot.0, spot.1, -60.));
            assert_eq!(behind(&mut f), (0., (0., 0.)), "{popup}: the wheel at {spot:?} went through the dim");
        }
        assert!(popup_open(&mut f), "{popup}: the wheel does not close it");

        // Closed, the page is itself again.
        f.keys("escape");
        assert!(!popup_open(&mut f));
        pause(f.vcx);
        f.vcx.simulate_event(wheel(690., 400., -30.));
        assert_eq!(behind(&mut f), (-30., (0., 0.)), "{popup}: the widget scrolls again once it is closed");
    }
}

/// A press outside a popup closes it and does nothing else, and what is dimmed does not light up under the pointer.
#[gpui::test]
fn the_press_that_closes_a_popup_presses_nothing_behind_it(cx: &mut TestAppContext) {
    for popup in ["launcher", "switcher", "editor"] {
        let mut f = popup_dock(cx);
        let spot = (690., 200.);
        open_popup(&mut f, popup);
        let state = |f: &mut Fixture| page(f, "tab 0", |p| (p.clicks.get(), p.hovered.get()));
        point_at(&mut f, spot);
        assert_eq!(state(&mut f), (0, false), "{popup}: the button behind the dim does not see the pointer");
        click(&mut f, spot);
        assert!(!popup_open(&mut f), "{popup}: a press outside closes it");
        assert_eq!(state(&mut f).0, 0, "{popup}: and is not a click on the button behind it");
        click(&mut f, spot);
        assert_eq!(state(&mut f).0, 1, "{popup}: the next one is");
        point_at(&mut f, (spot.0, spot.1 + 5.));
        assert!(state(&mut f).1, "{popup}: and the button sees the pointer again");
    }
}

/// The control that opens a popup also closes it.
#[gpui::test]
fn pressing_the_title_or_the_caret_again_closes_the_popup(cx: &mut TestAppContext) {
    // The title of a group: the switcher.
    let mut f = popup_dock(cx);
    let title = centre(&mut f, "dock-tab:tab 0");
    for round in 0..3 {
        click(&mut f, title);
        assert!(f.launcher_open(), "round {round}: the title opens the switcher");
        click(&mut f, title);
        assert!(!f.launcher_open(), "round {round}: and closes it");
    }
    // The title of a single view: the launcher.
    let mut f = pair(cx, Axis::Horizontal, ["still", "area"], 900., 600.);
    let title = centre(&mut f, "dock-tab:still");
    click(&mut f, title);
    assert!(f.launcher_open());
    click(&mut f, title);
    assert!(!f.launcher_open(), "the launcher closes too");
    // The caret after a strip of tabs.
    let mut f = dock(cx, tabs(&[("still", "one"), ("still", "two")]), 900., 600.);
    let pane = f.pane_ids()[0].0;
    let caret = centre(&mut f, &format!("dock-open:{pane}"));
    click(&mut f, caret);
    assert!(f.launcher_open());
    click(&mut f, caret);
    assert!(!f.launcher_open(), "and from the caret");
}

/// The popup itself takes the pointer: a row lights up under it, a click performs it, also after the list scrolled.
#[gpui::test]
fn the_rows_of_the_launcher_take_the_pointer_and_clicks(cx: &mut TestAppContext) {
    let mut f = popup_dock(cx);
    let shown = |f: &mut Fixture| f.read(|d, cx| d.active_widget().map(|w| w.kind(cx).to_string()));
    f.keys(&cmd("t"));
    let row = centre(&mut f, "dock-launcher-row:Kind 03");
    point_at(&mut f, row);
    f.keys("enter");
    assert_eq!(shown(&mut f).as_deref(), Some("kind-03"), "Enter performs the row under the pointer");

    f.keys(&cmd("t"));
    let row = centre(&mut f, "dock-launcher-row:Kind 04");
    f.vcx.simulate_event(wheel(row.0, row.1, -400.));
    let far = centre(&mut f, "dock-launcher-row:Kind 12");
    click(&mut f, far);
    assert!(!f.launcher_open());
    assert_eq!(shown(&mut f).as_deref(), Some("kind-12"), "a click performs a row that was scrolled to");
}

// ── whatever happens ───────────────────────────────────────────────────────────────────────────────────

/// A small deterministic generator (the crate has no `rand`).
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % sides
    }
}

/// Random wheels, swipes and tilted steps all over a crowded dock in a window too small for it: no event ever moves two
/// containers.
#[gpui::test]
fn no_event_ever_moves_two_containers(cx: &mut TestAppContext) {
    let strip: Vec<String> = (0..8).map(|i| format!("tab {i}")).collect();
    let strip: Vec<(&str, &str)> = strip.iter().map(|name| ("still", name.as_str())).collect();
    let column = |top, bottom| TreeSnapshot::split(Axis::Vertical, vec![(0.5, top), (0.5, bottom)]);
    let root = TreeSnapshot::split(
        Axis::Horizontal,
        vec![
            (0.5, column(tabs(&strip), tabs(&[("nested", "nested")]))),
            (0.5, column(tabs(&[("uniform", "uniform")]), tabs(&[("area", "area")]))),
        ],
    );
    let mut f = dock(cx, root, 420., 420.);
    f.update(|d, _, cx| d.set_placement(PlacementStyle::Tabbed, cx));
    let positions = |f: &mut Fixture| -> [f32; 6] {
        let ((page_at, block), dock) = (page(f, "nested", Page::offsets), dock_at(f));
        [strip_at(f, "tab 0"), page_at, block, at(f, "uniform"), at(f, "area"), dock.0 * 10_000. + dock.1]
    };
    let strip = format!("dock-tabs:{}", f.pane_ids()[0].0);
    let mut dice = Dice(7);
    let (mut spot, mut before) = ((200., 200.), positions(&mut f));
    let mut moved = [0usize; 6];
    for step in 0..3000 {
        match dice.roll(6) {
            0 => {
                // Anywhere, or at the two that are small (where they are now, if that is in the window).
                let anywhere = (dice.roll(420) as f32, dice.roll(420) as f32);
                let small = match dice.roll(4) {
                    0 => Some(centre(&mut f, &strip)),
                    1 => Some(centre(&mut f, "block")),
                    _ => None,
                };
                spot = small.filter(|(x, y)| (0. ..420.).contains(x) && (0. ..420.).contains(y)).unwrap_or(anywhere);
            }
            1 => pause(f.vcx),
            _ => {}
        }
        let (delta, tilt) = (dice.roll(121) as f32 - 60., dice.roll(9) as f32 - 4.);
        f.vcx.simulate_event(match dice.roll(8) {
            0 | 1 => swipe(spot.0, spot.1, delta),
            2 => event(spot.0, spot.1, tilt, delta, TouchPhase::Moved),
            3 => event(spot.0, spot.1, delta, tilt, TouchPhase::Moved),
            _ => wheel(spot.0, spot.1, delta),
        });
        let now = positions(&mut f);
        let changed: Vec<usize> = (0..6).filter(|&i| now[i] != before[i]).collect();
        assert!(changed.len() <= 1, "step {step}: one event at {spot:?} moved {changed:?} ({before:?} -> {now:?})");
        for i in changed {
            moved[i] += 1;
        }
        before = now;
    }
    assert!(moved.iter().all(|&n| n > 20), "every container was scrolled in this run: {moved:?}");
}
