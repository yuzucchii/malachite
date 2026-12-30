//! Resource discipline in the dock: widgets that aren't rendered are discarded (only kind +
//! saved state are kept) and rebuilt on demand; rendered widgets are memoized.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    TestAppContext, VisualTestContext, Window, div, px,
};
use gpui::{Focusable as _, Modifiers, MouseButton};
use mlc_ui_workspace::actions::ActivateNextTab;
use mlc_ui_workspace::{
    AnyWidget, Axis, Direction, Dock, DockEvent, LayoutSnapshot, TabId, TreeSnapshot, Widget, WidgetSnapshot, register_widget,
};
use serde_json::{Value, json};

/// Counts live `Counted` entities, factory calls and renders per label.
#[derive(Default)]
struct Probe {
    live: Cell<usize>,
    built: Cell<usize>,
    renders: RefCell<HashMap<String, usize>>,
}

impl Probe {
    fn renders(&self, label: &str) -> usize {
        self.renders.borrow().get(label).copied().unwrap_or(0)
    }
}

struct Counted {
    label: String,
    n: i64,
    probe: Rc<Probe>,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.probe.live.set(self.probe.live.get() - 1);
    }
}

impl Widget for Counted {
    fn kind(&self) -> SharedString {
        "counted".into()
    }
    fn title(&self, _cx: &App) -> SharedString {
        format!("{} #{}", self.label, self.n).into()
    }
    fn icon(&self, _cx: &App) -> Option<SharedString> {
        Some("C".into())
    }
    fn save_state(&self, _cx: &App) -> Value {
        json!({"label": self.label, "n": self.n})
    }
}

impl Render for Counted {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        *self.probe.renders.borrow_mut().entry(self.label.clone()).or_default() += 1;
        div().size_full().child(format!("{} = {}", self.label, self.n))
    }
}

fn counted(label: &str, n: i64) -> WidgetSnapshot {
    WidgetSnapshot::new("counted", json!({"label": label, "n": n}))
}

struct Shell {
    dock: Entity<Dock>,
}

impl Render for Shell {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().w(px(800.)).h(px(500.)).child(self.dock.clone())
    }
}

fn setup(cx: &mut TestAppContext, snapshot: LayoutSnapshot) -> (Rc<Probe>, Entity<Dock>, &mut VisualTestContext) {
    let probe = Rc::new(Probe::default());
    let p = probe.clone();
    cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_workspace::init(cx);
        register_widget(cx, "counted", "Counted", move |state, _window, cx| {
            let label = state["label"].as_str().unwrap_or("?").to_string();
            let n = state["n"].as_i64().unwrap_or(0);
            p.built.set(p.built.get() + 1);
            p.live.set(p.live.get() + 1);
            let probe = p.clone();
            AnyWidget::new(cx.new(|_| Counted { label, n, probe }))
        });
    });
    let (shell, vcx) = cx.add_window_view(|window, cx| Shell { dock: cx.new(|cx| Dock::from_snapshot(snapshot, window, cx)) });
    let dock = shell.read_with(vcx, |s, _| s.dock.clone());
    vcx.run_until_parked();
    (probe, dock, vcx)
}

fn open(dock: &Entity<Dock>, vcx: &mut VisualTestContext, label: &str) {
    vcx.update(|window, cx| {
        dock.update(cx, |d, cx| {
            d.open_kind("counted", json!({"label": label}), None, window, cx);
        })
    });
    vcx.run_until_parked();
}

/// (title, live) of every tab, depth first.
fn tabs(dock: &Entity<Dock>, vcx: &mut VisualTestContext) -> Vec<(String, bool)> {
    vcx.update(|_, cx| dock.read(cx).tabs().iter().map(|t| (t.title(cx).to_string(), t.is_live())).collect())
}

fn active_counted(dock: &Entity<Dock>, vcx: &mut VisualTestContext) -> Entity<Counted> {
    vcx.update(|_, cx| dock.read(cx).active_widget().and_then(|w| w.downcast::<Counted>()).expect("active Counted"))
}

fn bump(w: &Entity<Counted>, vcx: &mut VisualTestContext, by: i64) {
    vcx.update(|_, cx| {
        w.update(cx, |w, cx| {
            w.n += by;
            cx.notify();
        })
    });
    vcx.run_until_parked();
}

fn tab_ids(dock: &Entity<Dock>, vcx: &mut VisualTestContext) -> Vec<TabId> {
    vcx.update(|_, cx| dock.read(cx).tabs().iter().map(|t| t.id()).collect())
}

fn record_events(dock: &Entity<Dock>, vcx: &mut VisualTestContext) -> (Rc<RefCell<Vec<DockEvent>>>, gpui::Subscription) {
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = events.clone();
    let sub = vcx.update(|_, cx| cx.subscribe(dock, move |_, ev: &DockEvent, _| sink.borrow_mut().push(ev.clone())));
    (events, sub)
}

#[gpui::test]
fn three_tabs_in_a_pane_keep_one_live_entity(cx: &mut TestAppContext) {
    let (probe, dock, vcx) = setup(cx, LayoutSnapshot::default());
    for label in ["a", "b", "c"] {
        open(&dock, vcx, label);
    }
    assert_eq!(probe.built.get(), 3);
    assert_eq!(probe.live.get(), 1, "only the shown tab keeps its entity");
    assert_eq!(
        tabs(&dock, vcx),
        vec![("a #0".into(), false), ("b #0".into(), false), ("c #0".into(), true)],
        "hidden tabs keep their title"
    );
    vcx.update(|_, cx| {
        let d = dock.read(cx);
        assert_eq!(d.widgets().len(), 1);
        assert!(d.find_widget_by_kind("counted", cx).is_some());
        let first = d.tabs()[0].id();
        assert_eq!(d.find_tab_by_kind("counted"), Some(first));
        assert!(!d.is_tab_visible(first));
        assert_eq!(d.tabs()[0].icon(cx).as_deref(), Some("C"));
    });

    // A layout restored with three tabs builds only the active one.
    let (probe, _dock, _vcx) =
        setup(cx, LayoutSnapshot::new(TreeSnapshot::Tabs { widgets: vec![counted("x", 1), counted("y", 2), counted("z", 3)], active: 1 }));
    assert_eq!(probe.built.get(), 1);
    assert_eq!(probe.live.get(), 1);
    assert_eq!(probe.renders("y"), 1);
}

#[gpui::test]
fn switching_tabs_rebuilds_from_saved_state(cx: &mut TestAppContext) {
    let (probe, dock, vcx) = setup(cx, LayoutSnapshot::default());
    open(&dock, vcx, "a");
    let a = active_counted(&dock, vcx);
    bump(&a, vcx, 5);
    let a_entity = a.entity_id();
    drop(a);
    open(&dock, vcx, "b");
    assert_eq!(probe.live.get(), 1);
    assert_eq!(tabs(&dock, vcx)[0], ("a #5".into(), false));

    let (events, _sub) = record_events(&dock, vcx);
    let ids = tab_ids(&dock, vcx);
    vcx.update(|window, cx| dock.update(cx, |d, cx| assert!(d.activate_tab(ids[0], window, cx))));
    vcx.run_until_parked();
    let a = active_counted(&dock, vcx);
    assert_ne!(a.entity_id(), a_entity, "a fresh entity");
    assert_eq!(a.read_with(vcx, |w, _| (w.label.clone(), w.n)), ("a".to_string(), 5), "state restored via save_state");
    assert_eq!(probe.live.get(), 1);
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged], "discarding a hidden widget is not a close");
    drop(a);

    // Keyboard cycling goes through the same path.
    events.borrow_mut().clear();
    vcx.dispatch_action(ActivateNextTab);
    vcx.run_until_parked();
    assert_eq!(active_counted(&dock, vcx).read_with(vcx, |w, _| w.label.clone()), "b");
    assert_eq!(probe.live.get(), 1);

    // Closing a hidden tab: no widget to close, the tab goes away.
    events.borrow_mut().clear();
    vcx.update(|window, cx| dock.update(cx, |d, cx| assert!(d.close_tab(ids[0], window, cx))));
    vcx.run_until_parked();
    assert_eq!(*events.borrow(), vec![DockEvent::TabClosed(ids[0]), DockEvent::LayoutChanged]);
    assert_eq!(tabs(&dock, vcx), vec![("b #0".into(), true)]);

    // Closing the last (live) tab drops its entity.
    events.borrow_mut().clear();
    let b = vcx.update(|_, cx| dock.read(cx).active_widget().unwrap());
    vcx.update(|window, cx| dock.update(cx, |d, cx| assert!(d.close_widget(b.entity_id(), window, cx))));
    let b_id = b.entity_id();
    // Entities are released when effects flush, i.e. at the end of an update.
    vcx.update(|_, _| drop(b));
    vcx.run_until_parked();
    assert_eq!(*events.borrow(), vec![DockEvent::WidgetClosed(b_id), DockEvent::TabClosed(ids[1]), DockEvent::LayoutChanged]);
    assert_eq!(probe.live.get(), 0);
}

#[gpui::test]
fn snapshot_and_restore_round_trip_dormant_tabs(cx: &mut TestAppContext) {
    let snap = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![
            (
                0.4,
                TreeSnapshot::Tabs {
                    widgets: vec![counted("a", 1), WidgetSnapshot::new("gone", json!({"keep": true})), counted("c", 3)],
                    active: 2,
                },
            ),
            (0.6, TreeSnapshot::Tabs { widgets: vec![counted("d", 4), counted("e", 5)], active: 0 }),
        ],
    ))
    .with_active_pane(1)
    .normalized();
    let (probe, dock, vcx) = setup(cx, snap.clone());
    assert_eq!(probe.built.get(), 2, "only c and d are built");
    assert_eq!(probe.live.get(), 2);
    // Never-shown tabs use the registry label (or the kind) and learned icon.
    assert_eq!(
        tabs(&dock, vcx),
        vec![
            ("Counted".into(), false),
            ("gone".into(), false),
            ("c #3".into(), true),
            ("d #4".into(), true),
            ("Counted".into(), false)
        ]
    );
    let saved = vcx.update(|_, cx| dock.read(cx).snapshot(cx));
    assert_eq!(saved, snap, "dormant tabs round-trip unchanged");
    assert_eq!(LayoutSnapshot::from_json_str(&saved.to_json_string()).unwrap(), snap);

    // Change state in a live widget, hide it, then restore everything.
    let d = active_counted(&dock, vcx);
    bump(&d, vcx, 10);
    drop(d);
    let ids = tab_ids(&dock, vcx);
    vcx.update(|window, cx| dock.update(cx, |dk, cx| dk.activate_tab(ids[4], window, cx)));
    vcx.run_until_parked();
    assert_eq!(probe.live.get(), 2);
    let saved = vcx.update(|_, cx| dock.read(cx).snapshot(cx));
    assert_eq!(saved.root.items()[3], &counted("d", 14), "hidden tab's saved state is in the snapshot");

    let (events, _sub) = record_events(&dock, vcx);
    let built = probe.built.get();
    vcx.update(|window, cx| dock.update(cx, |dk, cx| dk.restore(saved.clone(), window, cx)));
    vcx.run_until_parked();
    assert_eq!(probe.built.get(), built + 2, "restore builds only the shown tabs");
    assert_eq!(probe.live.get(), 2);
    assert_eq!(vcx.update(|_, cx| dock.read(cx).snapshot(cx)), saved);
    let closed = events.borrow().iter().filter(|e| matches!(e, DockEvent::TabClosed(_))).count();
    let widgets_closed = events.borrow().iter().filter(|e| matches!(e, DockEvent::WidgetClosed(_))).count();
    assert_eq!((closed, widgets_closed), (5, 2));

    // Moving a hidden tab to another pane shows it there.
    let ids = tab_ids(&dock, vcx);
    let right = vcx.update(|_, cx| dock.read(cx).layout().pane_ids()[1]);
    vcx.update(|window, cx| dock.update(cx, |dk, cx| assert!(dk.move_tab(ids[0], right, 0, window, cx))));
    vcx.run_until_parked();
    assert_eq!(probe.live.get(), 2);
    assert_eq!(active_counted(&dock, vcx).read_with(vcx, |w, _| (w.label.clone(), w.n)), ("a".to_string(), 1));

    // activate_or_open_kind finds hidden tabs instead of opening duplicates.
    let before = tab_ids(&dock, vcx).len();
    let w = vcx.update(|window, cx| dock.update(cx, |dk, cx| dk.activate_or_open_kind("gone", Value::Null, window, cx)));
    vcx.run_until_parked();
    assert_eq!(tab_ids(&dock, vcx).len(), before);
    assert_eq!(vcx.update(|_, cx| w.save_state(cx)), json!({"keep": true}));
}

#[gpui::test]
fn shown_widgets_are_memoized(cx: &mut TestAppContext) {
    let snap = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![(0.5, TreeSnapshot::tabs(vec![counted("left", 0)])), (0.5, TreeSnapshot::tabs(vec![counted("right", 0)]))],
    ));
    let (probe, dock, vcx) = setup(cx, snap);
    // Focus first: a focus change refreshes the whole window (bypassing view caches).
    vcx.update(|window, cx| dock.update(cx, |d, cx| d.focus_active(window, cx)));
    vcx.run_until_parked();
    let (left_before, right_before) = (probe.renders("left"), probe.renders("right"));
    assert!(left_before >= 1 && right_before >= 1, "both panes rendered");
    assert!(vcx.debug_bounds("dock-tab:left #0").is_some());

    let dock_notifies = Rc::new(Cell::new(0));
    let counter = dock_notifies.clone();
    let _obs = vcx.update(|_, cx| cx.observe(&dock, move |_, _| counter.set(counter.get() + 1)));

    let left = vcx.update(|_, cx| {
        let d = dock.read(cx);
        d.widgets().into_iter().find_map(|w| w.downcast::<Counted>().filter(|c| c.read(cx).label == "left")).unwrap()
    });
    bump(&left, vcx, 1);
    assert_eq!(probe.renders("left"), left_before + 1, "the notified widget re-renders");
    assert_eq!(probe.renders("right"), right_before, "the other pane is reused from cache");
    assert!(vcx.debug_bounds("dock-tab:left #1").is_some(), "tab strip shows the new title");
    assert_eq!(dock_notifies.get(), 0, "a widget change is not a dock change");

    // Re-activating the already shown tab changes nothing.
    let ids = tab_ids(&dock, vcx);
    vcx.update(|window, cx| dock.update(cx, |d, cx| d.activate_tab(ids[0], window, cx)));
    vcx.run_until_parked();
    assert_eq!(dock_notifies.get(), 0);
    assert_eq!(probe.renders("right"), right_before);
}

#[gpui::test]
fn keyboard_moves_in_the_tab_strip_keep_focus_and_one_live_entity(cx: &mut TestAppContext) {
    let (probe, dock, vcx) = setup(cx, LayoutSnapshot::new(TreeSnapshot::tabs(vec![counted("a", 0), counted("b", 0), counted("c", 0)])));
    assert_eq!(tabs(&dock, vcx)[0], ("a #0".into(), true));
    // Two tabs with short titles show a plain strip; three collapse into the switcher, whose
    // heading is the active tab: focus it by clicking it.
    let tab = vcx.debug_bounds("dock-tab:a #0").expect("active tab rendered");
    vcx.simulate_click(tab.center(), Modifiers::none());
    vcx.run_until_parked();
    let dock_focus = vcx.update(|_, cx| dock.read(cx).focus_handle(cx));
    let strip_focused = |vcx: &mut VisualTestContext| vcx.update(|window, cx| dock_focus.contains_focused(window, cx) && !dock_focus.is_focused(window));
    let (events, _sub) = record_events(&dock, vcx);
    // A heading opens the view switcher on click; close it again.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(vcx.update(|_, cx| !dock.read(cx).launcher_is_open()));
    assert!(strip_focused(vcx), "focus is back on the tab strip");

    vcx.simulate_keystrokes("right");
    vcx.run_until_parked();
    assert_eq!(tabs(&dock, vcx), vec![("a #0".into(), false), ("b #0".into(), true), ("Counted".into(), false)]);
    assert_eq!(probe.live.get(), 1);
    assert!(strip_focused(vcx), "focus stays on the strip");
    vcx.simulate_keystrokes("end");
    vcx.run_until_parked();
    assert_eq!(tabs(&dock, vcx)[2], ("c #0".into(), true));
    vcx.simulate_keystrokes("right");
    vcx.run_until_parked();
    assert_eq!(tabs(&dock, vcx)[0], ("a #0".into(), true), "wraps around");
    assert_eq!(probe.live.get(), 1);
    assert!(strip_focused(vcx));
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged; 3]);
}

#[gpui::test]
fn duplicating_a_hidden_tab_does_not_build_it(cx: &mut TestAppContext) {
    let (probe, dock, vcx) = setup(cx, LayoutSnapshot::default());
    open(&dock, vcx, "a");
    bump(&active_counted(&dock, vcx), vcx, 2);
    open(&dock, vcx, "b");
    assert_eq!((probe.built.get(), probe.live.get()), (2, 1));
    let ids = tab_ids(&dock, vcx);

    let copy = vcx.update(|window, cx| dock.update(cx, |d, cx| d.duplicate_tab(ids[0], None, window, cx))).expect("duplicated");
    vcx.run_until_parked();
    assert_eq!(probe.built.get(), 3, "only the copy is built (it is shown)");
    assert_eq!(probe.live.get(), 1);
    assert_eq!(tabs(&dock, vcx), vec![("a #2".into(), false), ("a #2".into(), true), ("b #0".into(), false)], "inserted after the source");
    assert_eq!(tab_ids(&dock, vcx)[1], copy);

    // Into a new pane: the hidden b is copied without being built.
    vcx.update(|window, cx| dock.update(cx, |d, cx| d.duplicate_tab(ids[1], Some(Direction::Right), window, cx)));
    vcx.run_until_parked();
    assert_eq!(probe.built.get(), 4);
    assert_eq!(probe.live.get(), 2, "one live widget per pane");
    assert_eq!(vcx.update(|_, cx| dock.read(cx).layout().pane_ids().len()), 2);
    assert_eq!(tabs(&dock, vcx)[3], ("b #0".into(), true));
}

#[gpui::test]
fn secondary_click_on_a_tab_shows_it_and_opens_the_panes_menu(cx: &mut TestAppContext) {
    let (_probe, dock, vcx) = setup(cx, LayoutSnapshot::new(TreeSnapshot::Tabs { widgets: vec![counted("a", 0), counted("b", 0)], active: 1 }));
    open(&dock, vcx, "c");
    let ids = tab_ids(&dock, vcx);
    // Make a visible in the strip first (two short tabs: a plain strip).
    vcx.update(|window, cx| dock.update(cx, |d, cx| d.close_tab(ids[2], window, cx)));
    vcx.run_until_parked();
    vcx.update(|window, cx| dock.update(cx, |d, cx| d.activate_tab(ids[0], window, cx)));
    vcx.run_until_parked();
    vcx.update(|window, cx| dock.update(cx, |d, cx| d.activate_tab(ids[1], window, cx)));
    vcx.run_until_parked();
    let tab = vcx.debug_bounds("dock-tab:a #0").expect("hidden tab a in the strip");
    let (events, _sub) = record_events(&dock, vcx);
    vcx.simulate_mouse_down(tab.center(), MouseButton::Right, Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged]);
    assert!(vcx.update(|_, cx| dock.read(cx).pane_menu_pane()).is_some());
    assert_eq!(tabs(&dock, vcx), vec![("a #0".into(), true), ("b #0".into(), false)]);
    vcx.simulate_mouse_up(tab.center(), MouseButton::Right, Modifiers::none());
}
