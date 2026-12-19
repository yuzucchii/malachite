//! Drag and drop onto the dock: tab moves (hidden tabs included), views dragged in from other
//! widgets, the sizing fallback for edge drops, and reordering inside a strip.

mod support;

use gpui::{Modifiers, MouseButton, point, px};
use mlc_ui_workspace::{
    Axis, Direction, DockEvent, DropZone, KindTraits, LayoutSnapshot, TreeSnapshot, WidgetDrag, WidgetSnapshot,
};
use serde_json::json;
use support::{Fixture, setup, snap};

fn kinds() -> Vec<(&'static str, &'static str, KindTraits)> {
    vec![
        ("counted", "Counted", KindTraits::default()),
        ("wide", "Wide", KindTraits { min_size: Some((352., 320.)), ..Default::default() }),
        ("rail", "Projects", KindTraits { frameless: true, hidden_from_launcher: true, ..Default::default() }),
    ]
}

fn tab_drag(f: &mut Fixture, ix: usize) -> WidgetDrag {
    let tab = f.tab_ids()[ix];
    let title = f.read(|d, cx| d.tab(tab).unwrap().title(cx));
    WidgetDrag::Tab { dock: f.dock.entity_id(), tab, title }
}

fn view_drag(kind: &str, state: serde_json::Value, row: Option<(String, String, usize)>) -> WidgetDrag {
    WidgetDrag::View { snapshot: WidgetSnapshot::new(kind, state), title: "dragged".into(), row }
}

fn drop_on(f: &mut Fixture, drag: &WidgetDrag, pane: usize, zone: DropZone, index: Option<usize>) {
    let pane = f.pane_ids()[pane];
    f.update(|d, window, cx| d.drop_drag(drag, pane, zone, index, window, cx));
}

#[gpui::test]
fn hidden_tabs_move_between_panes_and_are_built_where_shown(cx: &mut gpui::TestAppContext) {
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![
            (0.5, TreeSnapshot::tabs(vec![snap("counted", "a"), snap("counted", "b"), snap("counted", "c")])),
            (0.5, TreeSnapshot::tabs(vec![snap("counted", "d")])),
        ],
    ));
    let mut f = setup(cx, &kinds(), snapshot, 800., 500.);
    assert_eq!((f.probe.built.get(), f.probe.live.get()), (2, 2));

    // b is hidden: dropping it on the right pane shows (builds) it there.
    let (events, _sub) = f.record_events();
    let b = tab_drag(&mut f, 1);
    drop_on(&mut f, &b, 1, DropZone::Center, None);
    assert_eq!(f.panes(), vec![vec!["a #0", "Counted"], vec!["d #0", "b #0"]]);
    assert_eq!(f.probe.built.get(), 3);
    assert_eq!(f.probe.live.get(), 2, "one live widget per pane");
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged]);

    // Moving the shown a away builds the source pane's next tab (c).
    events.borrow_mut().clear();
    let a = tab_drag(&mut f, 0);
    drop_on(&mut f, &a, 1, DropZone::Center, None);
    assert_eq!(f.panes(), vec![vec!["c #0"], vec!["d #0", "b #0", "a #0"]]);
    assert_eq!(f.probe.live.get(), 2);
    assert_eq!(f.active_title().as_deref(), Some("a #0"));
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged]);

    // A tab of another dock is refused.
    events.borrow_mut().clear();
    let foreign = WidgetDrag::Tab { dock: f.shell.entity_id(), tab: f.tab_ids()[0], title: "c #0".into() };
    drop_on(&mut f, &foreign, 1, DropZone::Center, None);
    assert!(events.borrow().is_empty());
}

#[gpui::test]
fn dragged_views_open_a_tab_or_focus_the_matching_one(cx: &mut gpui::TestAppContext) {
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![(0.3, TreeSnapshot::tabs(vec![snap("rail", "r")])), (0.7, TreeSnapshot::tabs(vec![snap("counted", "a")]))],
    ));
    let mut f = setup(cx, &kinds(), snapshot, 900., 500.);
    let built = f.probe.built.get();

    // No tab matches: a new one is opened from the snapshot, built once.
    drop_on(&mut f, &view_drag("counted", json!({"label": "x"}), None), 1, DropZone::Center, None);
    assert_eq!(f.panes(), vec![vec!["r #0"], vec!["a #0", "x #0"]]);
    assert_eq!(f.probe.built.get(), built + 1);
    assert_eq!(f.probe.live.get(), 2);

    // A tab whose saved state matches: no new tab, the existing one is shown.
    let (events, _sub) = f.record_events();
    drop_on(&mut f, &view_drag("counted", json!({"label": "a"}), None), 1, DropZone::Center, None);
    assert_eq!(f.panes(), vec![vec!["r #0"], vec!["a #0", "x #0"]]);
    assert_eq!(f.active_title().as_deref(), Some("a #0"));
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged]);

    // A matching tab dropped on an edge moves into a new pane.
    drop_on(&mut f, &view_drag("counted", json!({"label": "x"}), None), 1, DropZone::Edge(Direction::Down), None);
    assert_eq!(f.panes(), vec![vec!["r #0"], vec!["a #0"], vec!["x #0"]]);

    // Tree rows are handled by frameless panes themselves (content drops only).
    events.borrow_mut().clear();
    let row = view_drag("counted", json!({"label": "y"}), Some(("projects".into(), "p1".into(), 0)));
    drop_on(&mut f, &row, 0, DropZone::Center, None);
    assert!(events.borrow().is_empty(), "not dropped onto the frameless pane");
    drop_on(&mut f, &row, 1, DropZone::Center, None);
    assert_eq!(f.panes(), vec![vec!["r #0"], vec!["a #0", "y #0"], vec!["x #0"]], "other panes take it");
}

#[gpui::test]
fn edge_drops_that_would_not_fit_become_tabs(cx: &mut gpui::TestAppContext) {
    // 500 px wide: two "wide" kinds (352×320 minimum) can't sit side by side; 820 px tall: two can stack.
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Vertical,
        vec![
            (0.5, TreeSnapshot::tabs(vec![snap("wide", "a")])),
            (0.5, TreeSnapshot::tabs(vec![snap("wide", "b"), snap("wide", "c")])),
        ],
    ));
    let mut f = setup(cx, &kinds(), snapshot, 500., 820.);

    let b = tab_drag(&mut f, 1);
    drop_on(&mut f, &b, 0, DropZone::Edge(Direction::Right), None);
    assert_eq!(f.panes(), vec![vec!["a #0", "b #0"], vec!["c #0"]], "moved into the pane as a tab");

    // The same pane: nothing to do, the tab is just shown.
    let (events, _sub) = f.record_events();
    let b = tab_drag(&mut f, 1);
    drop_on(&mut f, &b, 0, DropZone::Edge(Direction::Left), None);
    assert_eq!(f.pane_ids().len(), 2);
    assert!(events.borrow().is_empty(), "b was already shown: {:?}", events.borrow());

    // A third row would not fit either (3 × 320 + 2 × 5 > 820): opening beside falls back to a tab.
    let top = f.pane_ids()[0];
    f.update(|d, window, cx| d.open_snapshot(snap("wide", "n"), Some(top), DropZone::Edge(Direction::Down), None, window, cx));
    assert_eq!(f.panes(), vec![vec!["a #0", "b #0", "n #0"], vec!["c #0"]]);
    let split = f.update(|d, window, cx| d.split_active(Direction::Right, window, cx));
    assert_eq!(split, Some(top), "split_active fell back to a tab of the same pane");
    assert_eq!(f.pane_ids().len(), 2);

    // Kinds without a declared minimum use the default (200 px): 352 + 5 + 200 > 500 too.
    f.update(|d, window, cx| d.open_snapshot(snap("counted", "s"), Some(top), DropZone::Edge(Direction::Right), None, window, cx));
    assert_eq!(f.pane_ids().len(), 2);
    // Stacking a small view below the bottom pane fits (320 + 5 + 320 + 5 + 160 ≤ 820).
    let bottom = f.pane_ids()[1];
    f.update(|d, window, cx| d.open_snapshot(snap("counted", "t"), Some(bottom), DropZone::Edge(Direction::Down), None, window, cx));
    assert_eq!(f.panes().last().cloned(), Some(vec!["t #0".to_string()]), "split off below");
}

#[gpui::test]
fn strip_drops_reorder_with_the_gap_before_removal(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), LayoutSnapshot::default(), 800., 500.);
    for label in ["a", "b", "c"] {
        f.update(|d, window, cx| {
            d.open_kind("counted", json!({"label": label}), None, window, cx);
        });
    }
    let a = tab_drag(&mut f, 0);
    drop_on(&mut f, &a, 0, DropZone::Center, Some(2));
    assert_eq!(f.panes(), vec![vec!["b #0", "a #0", "c #0"]]);
    let c = tab_drag(&mut f, 2);
    drop_on(&mut f, &c, 0, DropZone::Center, Some(0));
    assert_eq!(f.panes(), vec![vec!["c #0", "b #0", "a #0"]]);

    // The shown tab dropped back into its own gap (either side): nothing changes.
    assert_eq!(f.active_title().as_deref(), Some("c #0"));
    let (events, _sub) = f.record_events();
    let (notifies, _obs) = f.count_notifies();
    let c = tab_drag(&mut f, 0);
    drop_on(&mut f, &c, 0, DropZone::Center, Some(0));
    drop_on(&mut f, &c, 0, DropZone::Center, Some(1));
    assert_eq!(f.panes(), vec![vec!["c #0", "b #0", "a #0"]]);
    assert!(events.borrow().is_empty());
    assert_eq!(notifies.get(), 0, "a drop that changed nothing doesn't notify");

    // A hidden tab dropped into its own gap is shown.
    let a = tab_drag(&mut f, 2);
    drop_on(&mut f, &a, 0, DropZone::Center, Some(3));
    assert_eq!(f.panes(), vec![vec!["c #0", "b #0", "a #0"]]);
    assert_eq!(f.active_title().as_deref(), Some("a #0"));
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged]);
}

#[gpui::test]
fn mouse_drags_move_the_widget_and_a_no_op_drop_only_clears_the_overlay(cx: &mut gpui::TestAppContext) {
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![(0.5, TreeSnapshot::tabs(vec![snap("counted", "a")])), (0.5, TreeSnapshot::tabs(vec![snap("counted", "d")]))],
    ));
    let mut f = setup(cx, &kinds(), snapshot, 800., 500.);
    let none = Modifiers::none();
    let tab = f.bounds("dock-tab:a #0").expect("tab a rendered");
    let (events, _sub) = f.record_events();
    f.vcx.simulate_mouse_down(tab.center(), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(tab.center() + point(px(12.), px(0.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(point(px(600.), px(300.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(point(px(601.), px(300.)), MouseButton::Left, none);
    assert!(events.borrow().is_empty(), "nothing moves before the drop");
    f.vcx.simulate_mouse_up(point(px(601.), px(300.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    // The title of a single widget is part of the header: dragging it moves the whole pane. There
    // is no "merge as tab" target: the nearest side of the pane under the pointer takes it.
    assert_eq!(f.panes(), vec![vec!["d #0"], vec!["a #0"]], "dropped below the right pane");
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged]);

    // Drag a's tab and drop it back onto its own pane: nothing changes, the overlay goes.
    events.borrow_mut().clear();
    let tab = f.bounds("dock-tab:a #0").expect("tab a rendered");
    f.vcx.simulate_mouse_down(tab.center(), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(tab.center() + point(px(12.), px(0.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(point(px(400.), px(300.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(point(px(401.), px(300.)), MouseButton::Left, none);
    let (notifies, _obs) = f.count_notifies();
    f.vcx.simulate_mouse_up(point(px(401.), px(300.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert_eq!(f.panes(), vec![vec!["d #0"], vec!["a #0"]]);
    assert!(events.borrow().is_empty(), "{:?}", events.borrow());
    assert!(notifies.get() >= 1, "the drop overlay is cleared");
}
