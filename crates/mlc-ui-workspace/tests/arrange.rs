//! Arrangement modes, the header as a drag handle, the direction arrows and the dividers' grab
//! area, driven through the real dock (the tree logic itself is tested in `layout/`).

mod support;

use gpui::{Modifiers, MouseButton, point, px};
use mlc_ui_workspace::{
    Arrangement, Axis, Direction, DockEvent, DropZone, KindTraits, LayoutSnapshot, Node, TreeSnapshot, WidgetDrag,
};
use serde_json::json;
use support::{Fixture, setup, snap};

fn kinds() -> Vec<(&'static str, &'static str, KindTraits)> {
    vec![("counted", "Counted", KindTraits::default())]
}

/// `H(a, V(b, c), d+e)`: four panes, five widgets.
fn sample() -> LayoutSnapshot {
    LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![
            (0.25, TreeSnapshot::tabs(vec![snap("counted", "a")])),
            (0.5, TreeSnapshot::split(Axis::Vertical, vec![(0.5, TreeSnapshot::tabs(vec![snap("counted", "b")])), (0.5, TreeSnapshot::tabs(vec![snap("counted", "c")]))])),
            (0.25, TreeSnapshot::tabs(vec![snap("counted", "d"), snap("counted", "e")])),
        ],
    ))
}

fn flat(panes: Vec<Vec<String>>) -> Vec<String> {
    let mut all: Vec<String> = panes.into_iter().flatten().collect();
    all.sort();
    all
}

fn pane_drag(f: &mut Fixture, pane: usize) -> WidgetDrag {
    let id = f.pane_ids()[pane];
    WidgetDrag::Pane { dock: f.dock.entity_id(), pane: id, title: "dragged".into() }
}

fn root_sizes(f: &mut Fixture) -> Vec<f32> {
    f.read(|d, _| match d.layout().root() {
        Node::Split(s) => s.sizes.clone(),
        Node::Tabs(_) => vec![],
    })
}

fn root_split(f: &mut Fixture) -> u64 {
    f.read(|d, _| match d.layout().root() {
        Node::Split(s) => s.id.0,
        Node::Tabs(_) => panic!("root is a pane"),
    })
}

#[test]
fn old_layouts_load_as_tiles_and_the_mode_round_trips() {
    // A layout saved before arrangements existed.
    let old = json!({"version": 1, "active_pane": 0, "root": {"type": "tabs", "widgets": [{"kind": "a"}]}});
    let snap = LayoutSnapshot::from_json(old).unwrap();
    assert_eq!(snap.arrangement, Arrangement::Tiles);
    // Tiles is not written (an older build reads what this one writes); the others are.
    assert!(snap.to_json().get("arrangement").is_none());
    let grid = snap.clone().with_arrangement(Arrangement::Grid);
    assert_eq!(grid.to_json()["arrangement"], "grid");
    assert_eq!(LayoutSnapshot::from_json(grid.to_json()).unwrap().arrangement, Arrangement::Grid);
    // A mode this build does not know opens as tiles instead of dropping the whole layout.
    let future = json!({"version": 1, "arrangement": "mosaic", "root": {"type": "tabs", "widgets": [{"kind": "a"}]}});
    assert_eq!(LayoutSnapshot::from_json(future).unwrap().arrangement, Arrangement::Tiles);
    // Normalizing keeps the mode.
    assert_eq!(grid.normalized().arrangement, Arrangement::Grid);
}

#[gpui::test]
fn modes_rearrange_without_rebuilding_or_losing_a_widget(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), sample(), 1000., 600.);
    let titles = flat(f.panes());
    assert_eq!(titles.len(), 5);
    let built = f.probe.built.get();
    let (events, _sub) = f.record_events();

    for mode in [Arrangement::Grid, Arrangement::List, Arrangement::Cards, Arrangement::Tiles] {
        f.update(|d, w, cx| d.set_arrangement(mode, w, cx));
        assert_eq!(f.read(|d, _| d.arrangement()), mode);
        assert_eq!(flat(f.panes()), titles, "{mode:?} lost or duplicated a widget");
        assert_eq!(f.probe.built.get(), built, "{mode:?} must move widgets, not rebuild them");
        assert_eq!(f.probe.live.get(), 4, "one live widget per pane");
        let snapshot = f.read(|d, cx| d.snapshot(cx));
        assert_eq!(snapshot.arrangement, mode);
    }
    assert!(events.borrow().contains(&DockEvent::LayoutChanged));

    // The arrangement survives save and restore.
    f.update(|d, w, cx| d.set_arrangement(Arrangement::List, w, cx));
    let saved = f.read(|d, cx| d.snapshot(cx));
    f.update(|d, w, cx| d.set_arrangement(Arrangement::Tiles, w, cx));
    f.update(|d, w, cx| d.restore(saved, w, cx));
    assert_eq!(f.read(|d, _| d.arrangement()), Arrangement::List);
    assert_eq!(flat(f.panes()), titles);
}

#[gpui::test]
fn a_flat_mode_stays_tidy_when_widgets_open_and_close(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), sample(), 1000., 900.);
    f.update(|d, w, cx| d.set_arrangement(Arrangement::List, w, cx));
    let depth = |f: &mut Fixture| {
        f.read(|d, _| match d.layout().root() {
            Node::Split(s) => (s.axis, s.children.iter().all(|c| matches!(c, Node::Tabs(_)))),
            Node::Tabs(_) => panic!("a list of several panes is a split"),
        })
    };
    assert_eq!(depth(&mut f), (Axis::Vertical, true));
    // A new widget in its own pane (what an edge drop or the launcher does) joins the column.
    let active = f.pane_ids()[0];
    f.update(|d, w, cx| {
        d.open_snapshot(snap("counted", "new"), Some(active), DropZone::Edge(Direction::Right), None, w, cx);
    });
    assert_eq!(f.pane_ids().len(), 5);
    assert_eq!(depth(&mut f), (Axis::Vertical, true));
    // Closing a pane re-tidies too.
    let last = f.pane_ids()[4];
    f.update(|d, w, cx| d.close_pane(last, w, cx));
    assert_eq!(f.pane_ids().len(), 4);
    assert_eq!(depth(&mut f), (Axis::Vertical, true));
    assert_eq!(f.probe.live.get(), 4);
}

#[gpui::test]
fn keys_and_the_menu_choose_the_mode(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), sample(), 1000., 600.);
    f.keys("cmd-alt-3");
    assert_eq!(f.read(|d, _| d.arrangement()), Arrangement::List);
    f.keys("cmd-alt-2");
    assert_eq!(f.read(|d, _| d.arrangement()), Arrangement::Grid);
    f.keys("cmd-alt-4");
    assert_eq!(f.read(|d, _| d.arrangement()), Arrangement::Cards);
    f.keys("cmd-alt-1");
    assert_eq!(f.read(|d, _| d.arrangement()), Arrangement::Tiles);

    // The corner pane's button opens a menu with the four modes.
    let button = f.bounds("dock-arrange").expect("the arrangement button is drawn");
    f.vcx.simulate_click(button.center(), Modifiers::none());
    f.vcx.run_until_parked();
    let grid = f.bounds("dock-arrange:Grid").expect("the menu lists Grid");
    for mode in Arrangement::ALL {
        assert!(f.bounds(format!("dock-arrange:{}", mode.label())).is_some());
    }
    f.vcx.simulate_click(grid.center(), Modifiers::none());
    f.vcx.run_until_parked();
    assert_eq!(f.read(|d, _| d.arrangement()), Arrangement::Grid);
    assert!(f.bounds("dock-arrange:Grid").is_none(), "the menu closes after a choice");
}

#[gpui::test]
fn dropping_a_header_swaps_or_moves_the_whole_pane(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), sample(), 1000., 600.);
    let panes = |f: &mut Fixture| f.panes().into_iter().map(|p| p.join("+")).collect::<Vec<_>>();
    assert_eq!(panes(&mut f), ["a #0", "b #0", "c #0", "d #0+Counted"].map(String::from));
    let (a, d_pane) = (f.pane_ids()[0], f.pane_ids()[3]);

    // Centre: the two panes (the whole tab group) trade places.
    let drag = pane_drag(&mut f, 0);
    f.update(|d, w, cx| d.drop_drag(&drag, d_pane, DropZone::Center, None, w, cx));
    assert_eq!(panes(&mut f)[0], "d #0+Counted", "the tab group moved as one: {:?}", panes(&mut f));
    assert_eq!(panes(&mut f)[3], "a #0");

    // Edge: the pane goes beside the target, nothing is lost.
    let before = flat(f.panes());
    let drag = WidgetDrag::Pane { dock: f.dock.entity_id(), pane: a, title: "a".into() };
    let b = f.pane_ids()[1];
    f.update(|d, w, cx| d.drop_drag(&drag, b, DropZone::Edge(Direction::Down), None, w, cx));
    assert_eq!(flat(f.panes()), before);
    assert_eq!(f.pane_ids().len(), 4);
    assert_eq!(f.read(|d, _| d.active_pane()), a);

    // A pane dragged over itself does nothing; one from another dock is refused.
    let (events, _sub) = f.record_events();
    let own = WidgetDrag::Pane { dock: f.dock.entity_id(), pane: a, title: "a".into() };
    f.update(|d, w, cx| d.drop_drag(&own, a, DropZone::Center, None, w, cx));
    let foreign = WidgetDrag::Pane { dock: f.shell.entity_id(), pane: a, title: "a".into() };
    let other = f.pane_ids()[0];
    f.update(|d, w, cx| d.drop_drag(&foreign, other, DropZone::Center, None, w, cx));
    assert!(events.borrow().is_empty());

    // In a list, an edge drop reorders instead of nesting.
    f.update(|d, w, cx| d.set_arrangement(Arrangement::List, w, cx));
    let order = f.pane_ids();
    let drag = WidgetDrag::Pane { dock: f.dock.entity_id(), pane: order[3], title: "x".into() };
    f.update(|d, w, cx| d.drop_drag(&drag, order[0], DropZone::Edge(Direction::Up), None, w, cx));
    assert_eq!(f.pane_ids(), vec![order[3], order[0], order[1], order[2]]);
    f.read(|d, _| assert!(matches!(d.layout().root(), Node::Split(s) if s.axis == Axis::Vertical && s.children.iter().all(|c| matches!(c, Node::Tabs(_))))));
}

#[gpui::test]
fn dragging_the_empty_header_to_the_window_edge_docks_the_pane(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), sample(), 1000., 600.);
    let c = f.pane_ids()[2];
    let handle = f.bounds(format!("dock-header:{}", c.0)).expect("the header's empty area is drawn");
    let none = Modifiers::none();
    let start = point(handle.left() + px(4.), handle.center().y);
    f.vcx.simulate_mouse_down(start, MouseButton::Left, none);
    for x in [400., 300., 150., 60., 20., 6.] {
        f.vcx.simulate_mouse_move(point(px(x), px(300.)), MouseButton::Left, none);
    }
    f.vcx.simulate_mouse_up(point(px(6.), px(300.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    // c is now the leftmost strip of the window; b stays alone in its place.
    assert_eq!(f.panes()[0], vec!["c #0"]);
    assert_eq!(f.pane_ids().len(), 4);
    assert_eq!(flat(f.panes()).len(), 5);
}

#[gpui::test]
fn arrows_pull_a_widget_and_the_dock_checks_the_room(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), sample(), 1000., 600.);
    let (a, c) = (f.pane_ids()[0], f.pane_ids()[2]);
    let before = f.read(|d, cx| d.snapshot(cx));

    // `a` is already the strip on the left edge: the arrow is dimmed and does nothing.
    assert!(!f.read(|d, _| d.can_pull(a, Direction::Left)));
    let moved = f.update(|d, w, cx| d.pull_pane(a, Direction::Left, false, w, cx));
    assert!(!moved);
    assert_eq!(f.read(|d, cx| d.snapshot(cx)), before, "a disabled arrow changes nothing");

    // `c` Right hops out of its column into the row, taking half of the column's width.
    f.update(|d, w, cx| d.focus_pane(c, w, cx));
    f.keys("cmd-ctrl-alt-right");
    assert_eq!(root_sizes(&mut f), vec![0.25, 0.25, 0.25, 0.25]);
    assert_eq!(f.read(|d, _| d.active_pane()), c, "pulling keeps the pane active");
    // Right again swaps with the tab group beside it.
    f.keys("cmd-ctrl-alt-right");
    let order = |f: &mut Fixture| f.panes().into_iter().map(|p| p.join("+")).collect::<Vec<_>>();
    assert_eq!(order(&mut f), ["a #0", "b #0", "d #0+Counted", "c #0"].map(String::from));
    // At the right end of a full-width row the arrow is dimmed: nothing is left to pull.
    assert!(!f.read(|d, _| d.can_pull(c, Direction::Right)));
    // The opposite arrow undoes the swap.
    f.keys("cmd-ctrl-alt-left");
    assert_eq!(order(&mut f), ["a #0", "b #0", "c #0", "d #0+Counted"].map(String::from));

    // Shift joins the neighbour as a tab instead.
    f.keys("cmd-ctrl-alt-shift-left");
    assert_eq!(f.panes()[1], vec!["b #0", "c #0"]);
    assert_eq!(flat(f.panes()).len(), 5);
    assert_eq!(f.probe.live.get(), 3);

    // A tab group splits its active tab out on that side.
    let group = f.pane_ids()[1];
    f.update(|d, w, cx| d.focus_pane(group, w, cx));
    f.keys("cmd-ctrl-alt-down");
    assert_eq!(f.pane_ids().len(), 4);
    assert_eq!(flat(f.panes()).len(), 5);
}

#[gpui::test]
fn arrows_in_a_flat_arrangement_swap_with_the_neighbour(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), sample(), 1000., 600.);
    f.update(|d, w, cx| d.set_arrangement(Arrangement::List, w, cx));
    let ids = f.pane_ids();
    assert!(!f.read(|d, _| d.can_pull(ids[0], Direction::Up)));
    assert!(!f.read(|d, _| d.can_pull(ids[1], Direction::Left)), "a list has no columns");
    assert!(f.update(|d, w, cx| d.pull_pane(ids[1], Direction::Up, false, w, cx)));
    assert_eq!(f.pane_ids(), vec![ids[1], ids[0], ids[2], ids[3]]);
}

#[gpui::test]
fn the_header_double_click_fills_the_dock_and_puts_it_back(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), sample(), 1000., 600.);
    let live = f.probe.live.get();
    let b = f.pane_ids()[1];
    f.update(|d, _, cx| d.toggle_maximize(b, cx));
    assert_eq!(f.read(|d, _| d.maximized_pane()), Some(b));
    assert_eq!(f.probe.live.get(), live, "the other panes keep their widgets");
    let first = f.pane_ids()[0].0;
    assert!(f.bounds(format!("dock-header:{first}")).is_none(), "only the maximized pane is drawn");
    f.keys("cmd-alt-m");
    assert_eq!(f.read(|d, _| d.maximized_pane()), None);
    assert!(f.bounds(format!("dock-header:{first}")).is_some());
    // A maximized pane that is closed does not leave the dock blank.
    f.update(|d, _, cx| d.toggle_maximize(b, cx));
    f.update(|d, w, cx| d.close_pane(b, w, cx));
    assert_eq!(f.read(|d, _| d.maximized_pane()), None);
}

#[gpui::test]
fn dividers_have_a_wide_grab_area_and_resize_by_keyboard(cx: &mut gpui::TestAppContext) {
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![(0.5, TreeSnapshot::tabs(vec![snap("counted", "l")])), (0.5, TreeSnapshot::tabs(vec![snap("counted", "r")]))],
    ));
    let mut f = setup(cx, &kinds(), snapshot, 800., 500.);
    let split = root_split(&mut f);
    let hit = f.bounds(format!("dock-divider:{split}:0")).expect("the grab area is drawn");
    assert!((f32::from(hit.size.width) - 12.).abs() < 0.5, "grab area is 12 px wide, was {:?}", hit.size);
    let none = Modifiers::none();
    let y = px(250.);
    let drag = |f: &mut Fixture, dx: f32| {
        let x = hit.center().x + px(dx);
        f.vcx.simulate_mouse_down(point(x, y), MouseButton::Left, none);
        f.vcx.simulate_mouse_move(point(x - px(10.), y), MouseButton::Left, none);
        f.vcx.simulate_mouse_move(point(x - px(60.), y), MouseButton::Left, none);
        f.vcx.simulate_mouse_up(point(x - px(60.), y), MouseButton::Left, none);
        f.vcx.run_until_parked();
    };
    // Seven pixels from the centre is outside the grab area: that press is on the pane.
    drag(&mut f, 7.);
    assert_eq!(root_sizes(&mut f), vec![0.5, 0.5]);
    // Five pixels is inside it.
    drag(&mut f, 5.);
    assert!(root_sizes(&mut f)[0] < 0.45, "{:?}", root_sizes(&mut f));

    // A press focuses the divider; the arrows then move it a step.
    f.vcx.simulate_click(point(hit.center().x - px(55.), y), none);
    f.vcx.run_until_parked();
    let now = root_sizes(&mut f)[0];
    f.keys("right");
    let later = root_sizes(&mut f)[0];
    assert!(later > now + 0.015 && later < now + 0.03, "{now} -> {later}");
    f.keys("shift-left");
    assert!(root_sizes(&mut f)[0] < later - 0.05);
}
