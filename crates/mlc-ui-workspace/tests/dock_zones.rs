//! Dragging a widget over the dock: four drop sides, the whole-pane drag by the header, cancel
//! (Escape, release outside), drops onto itself and onto dividers. Nothing is ever lost.

mod support;

use gpui::{Modifiers, MouseButton, point, px};
use mlc_ui_workspace::{Axis, Direction, DockEvent, DropZone, KindTraits, LayoutSnapshot, Node, TreeSnapshot, WidgetDrag};
use support::{Fixture, setup, snap};

fn kinds() -> Vec<(&'static str, &'static str, KindTraits)> {
    vec![("counted", "Counted", KindTraits::default())]
}

/// `H(a,V(b,c))`-style text of the tree.
fn shape(f: &mut Fixture) -> String {
    fn walk(node: &Node<mlc_ui_workspace::Tab>, cx: &gpui::App) -> String {
        match node {
            Node::Tabs(t) => {
                let titles: Vec<String> = t.items.iter().map(|tab| tab.title(cx).trim_end_matches(" #0").to_string()).collect();
                titles.join("+")
            }
            Node::Split(s) => {
                let axis = if s.axis == Axis::Horizontal { "H" } else { "V" };
                format!("{axis}({})", s.children.iter().map(|c| walk(c, cx)).collect::<Vec<_>>().join(","))
            }
        }
    }
    f.read(|d, cx| walk(d.layout().root(), cx))
}

fn titles(f: &mut Fixture) -> Vec<String> {
    let mut all: Vec<String> = f.panes().into_iter().flatten().collect();
    all.sort();
    all
}

fn two_panes() -> LayoutSnapshot {
    LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![(0.5, TreeSnapshot::tabs(vec![snap("counted", "a")])), (0.5, TreeSnapshot::tabs(vec![snap("counted", "d")]))],
    ))
}

fn pane_drag(f: &mut Fixture, pane: usize) -> WidgetDrag {
    let id = f.pane_ids()[pane];
    WidgetDrag::Pane { dock: f.dock.entity_id(), pane: id, title: "dragged".into() }
}

fn drop_on(f: &mut Fixture, drag: &WidgetDrag, pane: usize, zone: DropZone) {
    let pane = f.pane_ids()[pane];
    f.update(|d, window, cx| d.drop_drag(drag, pane, zone, None, window, cx));
}

#[gpui::test]
fn each_of_the_four_sides_puts_the_widget_there_and_loses_nothing(cx: &mut gpui::TestAppContext) {
    let expected = [
        (Direction::Left, "H(a,d)"),
        (Direction::Right, "H(d,a)"),
        (Direction::Up, "V(a,d)"),
        (Direction::Down, "V(d,a)"),
    ];
    for (dir, want) in expected {
        let mut f = setup(cx, &kinds(), two_panes(), 1000., 700.);
        let drag = pane_drag(&mut f, 0);
        drop_on(&mut f, &drag, 1, DropZone::Edge(dir));
        assert_eq!(shape(&mut f), want, "a dropped on the {dir:?} side of d");
        assert_eq!(titles(&mut f), vec!["a #0", "d #0"], "nothing lost or duplicated");
    }
}

#[gpui::test]
fn dropping_a_widget_on_itself_changes_nothing(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), two_panes(), 1000., 700.);
    let before = shape(&mut f);
    let (events, _sub) = f.record_events();
    for dir in [Direction::Left, Direction::Right, Direction::Up, Direction::Down] {
        let drag = pane_drag(&mut f, 0);
        drop_on(&mut f, &drag, 0, DropZone::Edge(dir));
    }
    assert_eq!(shape(&mut f), before);
    assert!(events.borrow().is_empty(), "{:?}", events.borrow());
}

#[gpui::test]
fn a_tab_dragged_out_of_a_group_lands_on_the_chosen_side(cx: &mut gpui::TestAppContext) {
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![
            (0.5, TreeSnapshot::tabs(vec![snap("counted", "x"), snap("counted", "y")])),
            (0.5, TreeSnapshot::tabs(vec![snap("counted", "z")])),
        ],
    ));
    for (dir, want) in [(Direction::Left, "H(x,y,z)"), (Direction::Right, "H(x,z,y)"), (Direction::Up, "H(x,V(y,z))"), (Direction::Down, "H(x,V(z,y))")] {
        let mut f = setup(cx, &kinds(), snapshot.clone(), 1000., 700.);
        let y = f.tab_ids()[1];
        let title = f.read(|d, cx| d.tab(y).unwrap().title(cx));
        let drag = WidgetDrag::Tab { dock: f.dock.entity_id(), tab: y, title };
        drop_on(&mut f, &drag, 1, DropZone::Edge(dir));
        assert_eq!(shape(&mut f), want, "{dir:?}");
        assert_eq!(titles(&mut f), vec!["x #0", "y #0", "z #0"]);
    }
}

fn header_center(f: &mut Fixture, pane: usize) -> gpui::Point<gpui::Pixels> {
    let id = f.pane_ids()[pane];
    f.bounds(format!("dock-header:{}", id.0)).expect("header rendered").center()
}

#[gpui::test]
fn dragging_the_header_previews_one_side_and_the_drop_lands_there(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), two_panes(), 1000., 700.);
    let none = Modifiers::none();
    let start = header_center(&mut f, 0);
    f.vcx.simulate_mouse_down(start, MouseButton::Left, none);
    f.vcx.simulate_mouse_move(start + point(px(10.), px(0.)), MouseButton::Left, none);
    // Over the lower part of d (x = 750: the middle of the right pane, y = 650).
    f.vcx.simulate_mouse_move(point(px(750.), px(660.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    let d_pane = f.pane_ids()[1];
    let a_pane = f.pane_ids()[0];
    let (preview, dragged) = f.read(|d, _| (d.drop_preview(), d.dragged_pane()));
    assert_eq!(preview, Some((d_pane, DropZone::Edge(Direction::Down))));
    assert_eq!(dragged, Some(a_pane), "the dragged pane is the one dimmed");
    f.vcx.simulate_mouse_up(point(px(750.), px(660.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert_eq!(shape(&mut f), "V(d,a)");
    assert_eq!(f.read(|d, _| (d.drop_preview(), d.dragged_pane())), (None, None), "drag state ends with the drop");
}

#[gpui::test]
fn escape_and_a_release_outside_the_dock_put_everything_back(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), two_panes(), 1000., 700.);
    let before = shape(&mut f);
    let none = Modifiers::none();
    let (events, _sub) = f.record_events();

    // Escape in the middle of a drag.
    let start = header_center(&mut f, 0);
    f.vcx.simulate_mouse_down(start, MouseButton::Left, none);
    f.vcx.simulate_mouse_move(start + point(px(10.), px(0.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(point(px(750.), px(660.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert!(f.read(|d, _| d.drop_preview()).is_some());
    assert!(f.vcx.update(|_, cx| cx.has_active_drag()));
    f.keys("escape");
    assert!(!f.vcx.update(|_, cx| cx.has_active_drag()), "Escape ends the drag");
    assert_eq!(f.read(|d, _| (d.drop_preview(), d.dragged_pane())), (None, None));
    f.vcx.simulate_mouse_up(point(px(750.), px(660.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert_eq!(shape(&mut f), before, "a cancelled drag drops nothing");

    // Released outside the dock (outside the shell, e.g. on a status bar).
    let start = header_center(&mut f, 0);
    f.vcx.simulate_mouse_down(start, MouseButton::Left, none);
    f.vcx.simulate_mouse_move(start + point(px(10.), px(0.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(point(px(750.), px(660.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(point(px(1100.), px(760.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_up(point(px(1100.), px(760.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert_eq!(shape(&mut f), before);
    assert_eq!(f.read(|d, _| (d.drop_preview(), d.dragged_pane())), (None, None), "no stuck overlay or dimmed pane");
    assert!(events.borrow().iter().all(|e| !matches!(e, DockEvent::LayoutChanged)), "{:?}", events.borrow());
}

#[gpui::test]
fn a_release_over_a_divider_still_drops(cx: &mut gpui::TestAppContext) {
    // Top row a | b, below it c. c is dragged onto the right edge of a, over the divider's grab area.
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Vertical,
        vec![
            (
                0.5,
                TreeSnapshot::split(
                    Axis::Horizontal,
                    vec![(0.5, TreeSnapshot::tabs(vec![snap("counted", "a")])), (0.5, TreeSnapshot::tabs(vec![snap("counted", "b")]))],
                ),
            ),
            (0.5, TreeSnapshot::tabs(vec![snap("counted", "c")])),
        ],
    ));
    let mut f = setup(cx, &kinds(), snapshot, 1000., 700.);
    let none = Modifiers::none();
    assert_eq!(shape(&mut f), "V(H(a,b),c)");
    let inner = f.read(|d, _| match d.layout().root() {
        Node::Split(s) => match &s.children[0] {
            Node::Split(inner) => inner.id.0,
            Node::Tabs(_) => panic!("inner split"),
        },
        Node::Tabs(_) => panic!("root split"),
    });
    let hit = f.bounds(format!("dock-divider:{inner}:0")).expect("divider grab area rendered");
    let start = header_center(&mut f, 2);
    f.vcx.simulate_mouse_down(start, MouseButton::Left, none);
    f.vcx.simulate_mouse_move(start + point(px(10.), px(0.)), MouseButton::Left, none);
    // One pixel inside the grab area: still inside a's pane, but the divider takes the pointer.
    let on_divider = point(hit.origin.x + px(1.), px(150.));
    f.vcx.simulate_mouse_move(on_divider, MouseButton::Left, none);
    f.vcx.simulate_mouse_move(on_divider + point(px(0.), px(1.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert!(f.read(|d, _| d.drop_preview()).is_some(), "the preview stays while over the divider");
    f.vcx.simulate_mouse_up(on_divider + point(px(0.), px(1.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert_eq!(shape(&mut f), "H(a,c,b)", "c landed to the right of a");
    assert_eq!(titles(&mut f), vec!["a #0", "b #0", "c #0"]);
}
