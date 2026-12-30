//! Headless GPUI tests of the system widgets on a MockSource (in-memory, no
//! daemon, no sub-zero, nothing on disk): rendering, the "Needs you" actions,
//! group collapse, promote-to-daemon, daemons, and the Apply-new-UI overlay.

use gpui::{Context, Entity, IntoElement, Modifiers, Render, TestAppContext, VisualTestContext, Window, div, prelude::*, px};
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_system::*;
use mlc_ui_workspace::WidgetRegistry;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

struct Root {
    processes: Entity<ProcessesWidget>,
    daemons: Entity<DaemonsWidget>,
    overlay: Entity<SystemOverlay>,
}

impl Render for Root {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .child(div().flex_1().h_full().child(self.processes.clone()))
            .child(div().w(px(360.)).h_full().child(self.daemons.clone()))
            .child(self.overlay.clone())
    }
}

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

fn vpump(cx: &mut VisualTestContext, mut done: impl FnMut(&gpui::App) -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if cx.update(|_, cx| done(cx)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

fn setup(cx: &mut TestAppContext) -> (Entity<Root>, Entity<AppStore>, MockSource, &mut VisualTestContext) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src.clone()), cx);
        mlc_ui_system::register(cx);
        store
    });
    pump(cx, &store, |s| s.subzero.is_connected() && !s.subzero.procs.is_empty() && !s.agents.is_empty());
    let (root, cx) = cx.add_window_view(|window, cx| Root {
        processes: cx.new(|cx| ProcessesWidget::new(Value::Null, window, cx)),
        daemons: cx.new(|cx| DaemonsWidget::new(Value::Null, window, cx)),
        overlay: mlc_ui_system::overlay(cx),
    });
    cx.run_until_parked();
    (root, store, src, cx)
}

#[gpui::test]
fn registers_widget_kinds(cx: &mut TestAppContext) {
    let (_root, _store, _src, cx) = setup(cx);
    for kind in WIDGET_KINDS {
        let built = cx.update(|window, cx| {
            assert!(cx.global::<WidgetRegistry>().contains(kind));
            WidgetRegistry::build(kind, Value::Null, window, cx)
        });
        assert_eq!(cx.update(|_, cx| built.kind(cx)), kind);
    }
}

#[gpui::test]
fn processes_widget_renders_mock_slice(cx: &mut TestAppContext) {
    let (root, store, src, cx) = setup(cx);
    let processes = root.read_with(cx, |r, _| r.processes.clone());

    // Groups: agents (named) first, then daemon mlcd, UI, sub-zero.
    let labels: Vec<String> = processes.read_with(cx, |w, _| {
        w.rows()
            .iter()
            .filter_map(|r| match r {
                ProcRow::Owner { label, .. } => Some(label.clone()),
                _ => None,
            })
            .collect()
    });
    for name in ["Atlas", "Quill", "Bolt", "Iris", "daemon mlcd", "Malachite UI", "sub-zero"] {
        assert!(labels.iter().any(|l| l == name), "{name} missing from {labels:?}");
    }
    assert!(labels.iter().position(|l| l == "Atlas") < labels.iter().position(|l| l == "daemon mlcd"));

    // "Needs you": the unbounded vite dev and the overdue cargo test.
    let (vite, overdue) = processes.read_with(cx, |w, _| {
        let att = w.attention();
        assert_eq!(att.len(), 2);
        let vite = att.iter().find(|a| a.reason == mlc_ui_state::AttentionReason::Unbounded).unwrap();
        let overdue = att.iter().find(|a| a.reason == mlc_ui_state::AttentionReason::Overdue).unwrap();
        assert_eq!(vite.owner_label, "Iris");
        assert_eq!(overdue.owner_label, "Bolt");
        (vite.proc.key, overdue.proc.key)
    });
    let title = cx.update(|_, cx| mlc_ui_workspace::Widget::title(processes.read(cx), cx));
    assert_eq!(title.as_ref(), "Processes (2 need you)");

    // Memoization: an identical update does not re-render the widget.
    let renders = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let r = renders.clone();
    let _sub = cx.update(|_, cx| cx.observe(&processes, move |_, _| r.set(r.get() + 1)));
    let p = store.read_with(cx, |s, _| s.subzero.proc(vite).unwrap().clone());
    src.emit(Event::Subzero(SzEvent::ProcUpdated(p.clone())));
    cx.run_until_parked();
    assert_eq!(renders.get(), 0, "no change, no notify");
    let mut busier = p.clone();
    busier.cpu_cores += 1.0;
    src.emit(Event::Subzero(SzEvent::ProcUpdated(busier)));
    cx.run_until_parked();
    assert_eq!(renders.get(), 1);

    // Kill the overdue process from its "Needs you" card (a real click).
    let sel: &'static str = Box::leak(format!("sz-kill-att-{}", overdue.pid).into_boxed_str());
    click(cx, sel);
    vpump(cx, |cx| store.read(cx).subzero.proc(overdue).is_none());
    assert_eq!(processes.read_with(cx, |w, _| w.attention().len()), 1);

    // Collapse the first group by clicking its header.
    let before = processes.read_with(cx, |w, _| w.rows().len());
    click(cx, "sz-group-0");
    let (after, state) = processes.read_with(cx, |w, cx| (w.rows().len(), mlc_ui_workspace::Widget::save_state(w, cx)));
    assert!(after < before, "{after} < {before}");
    assert_eq!(state["collapsed"].as_array().map(Vec::len), Some(1));
}

#[gpui::test]
fn promote_to_daemon_then_enable(cx: &mut TestAppContext) {
    let (root, store, _src, cx) = setup(cx);
    let (processes, daemons) = root.read_with(cx, |r, _| (r.processes.clone(), r.daemons.clone()));
    let vite = store.read_with(cx, |s, _| s.subzero.procs.values().find(|p| p.lifetime == LifetimeKind::Unbounded).unwrap().key);

    cx.update(|window, cx| processes.update(cx, |w, cx| w.begin_promote(vite, window, cx)));
    cx.run_until_parked();
    assert_eq!(processes.read_with(cx, |w, _| w.promoting()), Some(vite));
    // The suggested name (`vite-dev`) is submitted as is.
    processes.update(cx, |w, cx| w.submit_promote(cx));
    vpump(cx, |cx| store.read(cx).subzero.daemon("vite-dev").is_some());
    vpump(cx, |cx| processes.read(cx).promoting().is_none());
    assert!(daemons.read_with(cx, |d, _| d.daemons().iter().any(|d| d.name == "vite-dev" && !d.enabled)));

    // Enable it through the store: the daemons widget follows.
    let t = store.update(cx, |s, cx| s.daemon_enable("vite-dev".into(), cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    vpump(cx, |cx| daemons.read(cx).daemons().iter().any(|d| d.name == "vite-dev" && d.enabled && d.running.is_some()));
}

#[gpui::test]
fn apply_new_ui_card_and_rollback_toast(cx: &mut TestAppContext) {
    let (root, store, _src, cx) = setup(cx);
    let overlay = root.read_with(cx, |r, _| r.overlay.clone());
    let cand = overlay.read_with(cx, |o, _| o.candidate().expect("candidate build shown").id.clone());

    click(cx, "sz-apply-go");
    vpump(cx, |cx| store.read(cx).subzero.current_build().is_some_and(|b| b.id == cand));
    vpump(cx, |cx| !overlay.read(cx).is_visible());

    let t = store.update(cx, |s, cx| s.ui_rollback(cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    vpump(cx, |cx| overlay.read(cx).rollback().is_some_and(|r| r.from == cand));
    overlay.update(cx, |o, cx| o.dismiss_rollback(cx));
    vpump(cx, |cx| !overlay.read(cx).is_visible());

    // A newly staged build shows the card again; Dismiss hides it.
    let t = store.update(cx, |s, cx| {
        s.call(Request::Subzero { request: SzRequest::StageUiBuild { binary: "/tmp/none".into(), note: Some("next".into()) } }, cx)
    });
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    vpump(cx, |cx| overlay.read(cx).candidate().is_some_and(|b| b.note.as_deref() == Some("next")));
    overlay.update(cx, |o, cx| o.dismiss(cx));
    vpump(cx, |cx| !overlay.read(cx).is_visible());
}

#[gpui::test]
fn dormant_tabs_show_registry_icons(cx: &mut TestAppContext) {
    use mlc_ui_kit::icons;
    use mlc_ui_workspace::{Dock, LayoutSnapshot, TreeSnapshot, WidgetSnapshot};
    let (_root, _store, _src, cx) = setup(cx);
    cx.update(|_, cx| {
        let reg = cx.global::<WidgetRegistry>();
        assert_eq!(reg.icon("processes").as_deref(), Some(icons::PROCESSES));
        assert_eq!(reg.icon("daemons").as_deref(), Some(icons::DAEMON));
        assert_eq!(reg.traits("processes"), processes_traits());
        assert_eq!(reg.traits("daemons"), daemons_traits());
        for kind in WIDGET_KINDS {
            let t = reg.traits(kind);
            assert!(t.tool && !t.hidden_from_launcher && !t.frameless && t.min_size.is_some(), "{kind}: {t:?}");
        }
    });

    // A layout restored with Daemons shown and Processes hidden: the hidden tab is not
    // built, yet shows the Processes glyph (from the registry).
    let snapshot = LayoutSnapshot::new(TreeSnapshot::tabs(vec![
        WidgetSnapshot::new("daemons", Value::Null),
        WidgetSnapshot::new("processes", Value::Null),
    ]));
    let dock = cx.update(|window, cx| cx.new(|cx| Dock::from_snapshot(snapshot, window, cx)));
    cx.update(|_, cx| {
        let dock = dock.read(cx);
        let tabs = dock.tabs();
        let hidden = tabs.iter().find(|t| t.kind_str() == "processes").expect("processes tab");
        assert!(!hidden.is_live());
        assert_eq!(hidden.icon(cx).as_deref(), Some(icons::PROCESSES));
        assert_eq!(hidden.title(cx).as_ref(), "Processes");
        let shown = tabs.iter().find(|t| t.kind_str() == "daemons").expect("daemons tab");
        assert!(shown.is_live());
        assert_eq!(shown.icon(cx).as_deref(), Some(icons::DAEMON));
    });
    // The live widget agrees with the registry, so a tab keeps its glyph across discard/rebuild.
    let built = cx.update(|window, cx| WidgetRegistry::build("processes", Value::Null, window, cx));
    assert_eq!(cx.update(|_, cx| built.icon(cx)).as_deref(), Some(icons::PROCESSES));
}

#[gpui::test]
fn overlay_clears_the_status_bar(cx: &mut TestAppContext) {
    let (root, _store, _src, cx) = setup(cx);
    let overlay = root.read_with(cx, |r, _| r.overlay.clone());
    assert!(overlay.read_with(cx, |o, _| o.candidate().is_some()), "the seed stages a candidate build");
    cx.simulate_resize(gpui::size(px(1200.), px(900.)));
    cx.run_until_parked();
    let bar = cx.update(|_, cx| status_bar_height(cx.global::<mlc_ui_theme::Theme>()));
    let control = cx.update(|_, cx| cx.global::<mlc_ui_theme::Theme>().metrics.control_height());
    assert_eq!(bar, control + px(5.));

    let card = cx.debug_bounds("sz-apply-ui").expect("card rendered");
    assert!(card.bottom() <= px(900.) - bar, "card {card:?} overlaps the {bar:?} status bar");
    assert!(card.right() <= px(1200.) && card.size.height > px(0.));
    // The Apply button stays clickable (inside the window).
    let apply = cx.debug_bounds("sz-apply-go").expect("apply rendered");
    assert!(apply.bottom() <= card.bottom() && apply.size.width > px(0.));

    // The app can ask for more room (e.g. an open terminal drawer), then give it back.
    overlay.update(cx, |o, cx| o.set_bottom_inset(Some(px(300.)), cx));
    cx.run_until_parked();
    let lifted = cx.debug_bounds("sz-apply-ui").expect("card rendered");
    assert!(lifted.bottom() <= px(600.), "{lifted:?}");
    assert_eq!(lifted.size, card.size);
    overlay.update(cx, |o, cx| o.set_bottom_inset(None, cx));
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("sz-apply-ui"), Some(card));
}

#[gpui::test]
fn overlay_card_fits_a_narrow_window(cx: &mut TestAppContext) {
    let (root, _store, _src, cx) = setup(cx);
    let overlay = root.read_with(cx, |r, _| r.overlay.clone());
    assert!(overlay.read_with(cx, |o, _| o.candidate().is_some()), "the seed stages a candidate build");
    // A window narrower than the card (380 px + margins): the card shrinks to fit instead of
    // running off the left edge, and its buttons stay on screen.
    for width in [320., 400., 1200.] {
        cx.simulate_resize(gpui::size(px(width), px(600.)));
        cx.run_until_parked();
        let card = cx.debug_bounds("sz-apply-ui").expect("card rendered");
        assert!(card.left() >= px(0.) && card.right() <= px(width), "{width}: {card:?} is not inside the window");
        let apply = cx.debug_bounds("sz-apply-go").expect("apply rendered");
        assert!(apply.left() >= card.left() && apply.right() <= card.right(), "{width}: {apply:?} is not inside {card:?}");
    }
}

/// The processes widget alone in a pane that clips like a dock pane does.
struct Pane(Entity<ProcessesWidget>);

impl Render for Pane {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().flex().child(div().flex_1().min_w_0().h_full().overflow_hidden().child(self.0.clone()))
    }
}

#[gpui::test]
fn narrow_process_list_drops_columns_and_settles(cx: &mut TestAppContext) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src.clone()), cx);
        mlc_ui_system::register(cx);
        store
    });
    pump(cx, &store, |s| s.subzero.is_connected() && !s.subzero.procs.is_empty());
    let (pane, cx) = cx.add_window_view(|window, cx| Pane(cx.new(|cx| ProcessesWidget::new(Value::Null, window, cx))));
    let processes = pane.read_with(cx, |p, _| p.0.clone());
    cx.simulate_resize(gpui::size(px(1000.), px(700.)));
    cx.run_until_parked();
    for col in ["sz-col-lifetime", "sz-col-time", "sz-col-mem", "sz-col-cpu", "sz-col-state"] {
        assert!(cx.debug_bounds(col).is_some(), "wide list shows {col}");
    }

    // At 440 px only time and CPU stay beside the command.
    cx.simulate_resize(gpui::size(px(440.), px(700.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("sz-col-time").is_some());
    assert!(cx.debug_bounds("sz-col-cpu").is_some());
    for col in ["sz-col-lifetime", "sz-col-state", "sz-col-mem"] {
        assert!(cx.debug_bounds(col).is_none(), "narrow list hides {col}");
    }
    let group = cx.debug_bounds("sz-group-0").expect("rows still render");
    assert!(group.right() <= px(440.) && group.size.width > px(200.), "{group:?}");
    let cpu = cx.debug_bounds("sz-col-cpu").unwrap();
    assert!(cpu.right() <= px(440.), "{cpu:?}");

    // Settled: another frame does not re-render the widget.
    let notifies = std::rc::Rc::new(std::cell::Cell::new(0));
    let n = notifies.clone();
    let _sub = cx.update(|_, cx| cx.observe(&processes, move |_, _| n.set(n.get() + 1)));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert_eq!(notifies.get(), 0);

    // Wide again: the columns come back. They follow the width in the very frame that has it
    // (a container query), so the widget never has to render itself a second time to apply them:
    // this used to assert the opposite (a notify per change of the column set), which was the
    // one-frame-late measurement.
    cx.simulate_resize(gpui::size(px(1000.), px(700.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("sz-col-lifetime").is_some());
    assert_eq!(notifies.get(), 0, "the columns follow the width without a second render of the widget");
}

/// How many there are is in the pane header; its menu opens and closes the groups, and a row's right-click menu has the rest.
#[gpui::test]
fn the_header_and_the_row_menus_have_every_control(cx: &mut TestAppContext) {
    use mlc_ui_workspace::Widget as _;
    let (root, store, _src, cx) = setup(cx);
    let (processes, daemons) = root.read_with(cx, |r, _| (r.processes.clone(), r.daemons.clone()));
    let controls = |cx: &mut VisualTestContext| {
        let controls = cx.update(|_, cx| ProcessesWidget::controls(&processes, cx));
        assert_eq!(controls.problems(), Vec::<String>::new());
        controls
    };
    let press = |cx: &mut VisualTestContext, id: &str| {
        let run = controls(cx).run(id).unwrap_or_else(|| panic!("no `{id}`"));
        cx.update(|window, cx| run(window, cx));
        cx.run_until_parked();
    };
    let all = processes.read_with(cx, |w, _| w.rows().len());
    assert!(controls(cx).context.unwrap().ends_with("running"));
    assert!(controls(cx).run("sz-expand-all").is_none(), "they are all open");
    press(cx, "sz-collapse-all");
    assert!(processes.read_with(cx, |w, _| w.rows().iter().all(|r| matches!(r, ProcRow::Owner { collapsed: true, .. }))));
    assert!(controls(cx).run("sz-collapse-all").is_none(), "they are all closed");
    press(cx, "sz-expand-all");
    assert_eq!(processes.read_with(cx, |w, _| w.rows().len()), all);
    press(cx, "sz-refresh");

    let controls = cx.update(|_, cx| DaemonsWidget::controls(&daemons, cx));
    assert_eq!(controls.problems(), Vec::<String>::new());
    assert!(controls.context.unwrap().ends_with("enabled"));
    assert!(controls.menu.iter().flat_map(|g| &g.items).any(|c| c.id == "sz-daemons-refresh"));

    // The right-click menu of the first process, and its last entry: Kill.
    let key = processes.read_with(cx, |w, _| w.rows().iter().find_map(|r| if let ProcRow::Proc(p) = r { Some(p.key) } else { None })).unwrap();
    let ix = processes.read_with(cx, |w, _| w.rows().iter().position(|r| matches!(r, ProcRow::Proc(p) if p.key == key))).unwrap();
    mlc_ui_kit::test_scene::a11y_on(cx);
    let row = cx.debug_bounds(Box::leak(format!("sz-rowbox-{ix}").into_boxed_str())).expect("the row is drawn");
    cx.simulate_mouse_down(row.center(), gpui::MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(row.center(), gpui::MouseButton::Right, Modifiers::none());
    cx.run_until_parked();
    let at = |cx: &mut VisualTestContext| mlc_ui_kit::test_scene::a11y_rect(cx, Some(gpui::accesskit::Role::MenuItem), "Kill");
    let (left, top, right, bottom) = at(cx).expect("the menu has Kill");
    cx.simulate_click(gpui::point(px((left + right) / 2.), px((top + bottom) / 2.)), Modifiers::none());
    vpump(cx, |cx| store.read(cx).subzero.proc(key).is_none());
}
