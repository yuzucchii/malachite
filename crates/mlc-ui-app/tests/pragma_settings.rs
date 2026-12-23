//! Settings → Agents & context → Pragma on the real `init` + `MalachiteRoot` (headless): every limit of a workflow is shown
//! as the daemon holds it, written once as it was meant, and put back with a line when the daemon refuses it. "The daemon" is
//! the mock behind the wire's JSON (an unset key and a stored `null` come back as the same thing, as from mlcd).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use futures::channel::mpsc;
use gpui::{Bounds, Entity, Modifiers, Pixels, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px, size};
use mlc_protocol::tuning::settings::{PRAGMA_BUDGET_USD, PRAGMA_BUILDS, PRAGMA_MAX_AGENTS, PRAGMA_MAX_PARALLEL, PRAGMA_REVIEW_ROUNDS};
use mlc_protocol::{BuildInfo, Request, Response};
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockSource, SourceEvent};
use serde_json::{Value, json};

struct Daemon {
    mock: MockSource,
    writes: Mutex<Vec<(String, Value)>>,
    refuse: AtomicBool,
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if let Request::SetSetting { key, value } = &request
            && key.starts_with("agents.pragma.")
        {
            if self.refuse.load(Ordering::SeqCst) {
                return Box::pin(async { Err("Internal: the settings table is read-only".to_string()) });
            }
            if let Err(e) = mlc_protocol::pragma::check_setting(key, value) {
                return Box::pin(async move { Err(e) });
            }
            self.writes.lock().unwrap().push((key.clone(), value.clone()));
        }
        let answer = self.mock.call(request);
        Box::pin(async move { answer.await.map(|r| serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap()) })
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "mock" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.mock.daemon_build() }
}

impl Daemon {
    fn new() -> Arc<Self> { Arc::new(Daemon { mock: MockSource::new(), writes: Mutex::default(), refuse: AtomicBool::new(false) }) }
    fn written(&self, key: &str) -> Vec<Value> { self.writes.lock().unwrap().iter().filter(|(k, _)| k == key).map(|(_, v)| v.clone()).collect() }
    fn store(&self, key: &str, value: Value) {
        futures::executor::block_on(self.mock.call(Request::SetSetting { key: key.into(), value })).expect("seed a setting");
    }
}

fn open<'a>(cx: &'a mut TestAppContext, daemon: &Arc<Daemon>) -> (Entity<AppStore>, &'a mut VisualTestContext) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-pragma-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
    cx.executor().allow_parking();
    let store: Entity<AppStore> = cx.update(|cx| mlc_ui_app::init(daemon.clone(), cx));
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.pragma.loaded && !s.categories.is_empty() && s.subzero.budget.is_some()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.simulate_resize(size(px(1200.), px(HEIGHT)));
    vcx.run_until_parked();
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Agents, w, cx));
    vcx.run_until_parked();
    (store, vcx)
}

const HEIGHT: f32 = 900.;

/// Scroll the page until `selector` is in the middle of the window (a row below the fold cannot be clicked).
fn bring(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.run_until_parked();
    let find = |cx: &mut VisualTestContext| cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    let off = find(cx).center().y - px(HEIGHT / 2.);
    cx.simulate_event(ScrollEvent {
        position: point(px(600.), px(HEIGHT / 2.)),
        delta: ScrollDelta::Pixels(point(px(0.), -off)),
        ..Default::default()
    });
    cx.run_until_parked();
    find(cx)
}

fn shown(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(selector).is_some()
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let b = bring(cx, selector);
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

/// Click a slider at `fraction` of its track.
fn slide(cx: &mut VisualTestContext, selector: &'static str, fraction: f32) {
    let b = bring(cx, selector);
    let x = b.origin.x + px(8.) + (b.size.width - px(17.)) * fraction;
    cx.simulate_click(point(x, b.origin.y + px(16.)), Modifiers::none());
    cx.run_until_parked();
}

fn wait(cx: &mut VisualTestContext, ms: u64) {
    cx.executor().advance_clock(Duration::from_millis(ms));
    cx.run_until_parked();
}

#[gpui::test]
fn the_sliders_write_each_limit_once(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (store, vcx) = open(cx, &daemon);
    for (slider, key, value) in [
        ("pragma:slider", PRAGMA_MAX_PARALLEL, json!(64)),
        ("pragma:agents:slider", PRAGMA_MAX_AGENTS, json!(1000)),
        ("pragma:reviews:slider", PRAGMA_REVIEW_ROUNDS, json!(5)),
        ("pragma:builds:slider", PRAGMA_BUILDS, json!(32)),
    ] {
        slide(vcx, slider, 1.);
        wait(vcx, 400);
        assert_eq!(daemon.written(key), vec![value], "{key}: one write for one click");
    }
    // To the other end: no reviews, and builds that follow the Mac again.
    slide(vcx, "pragma:reviews:slider", 0.);
    slide(vcx, "pragma:builds:slider", 0.);
    wait(vcx, 400);
    assert_eq!((daemon.written(PRAGMA_REVIEW_ROUNDS).last(), daemon.written(PRAGMA_BUILDS).last()), (Some(&json!(0)), Some(&Value::Null)));
    store.read_with(vcx, |s, _| {
        let p = &s.pragma.settings;
        assert_eq!((p.max_parallel, p.max_agents, p.review_rounds, p.builds), (64, 1000, 0, None));
    });
}

#[gpui::test]
fn the_budget_is_an_amount_or_no_limit(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    daemon.store(PRAGMA_BUDGET_USD, json!(20));
    let (store, vcx) = open(cx, &daemon);
    let held = |cx: &mut VisualTestContext| store.read_with(cx, |s, _| s.pragma.settings.budget_micro_usd);
    assert_eq!(held(vcx), Some(20_000_000));
    assert!(shown(vcx, "pragma:budget:amount"));

    // "1", "12", "120" is one amount, not three budgets.
    click(vcx, "pragma:budget:amount");
    vcx.simulate_keystrokes("secondary-a");
    vcx.simulate_input("120");
    wait(vcx, 500);
    assert!(daemon.written(PRAGMA_BUDGET_USD).is_empty(), "still typing");
    wait(vcx, 600);
    assert_eq!((daemon.written(PRAGMA_BUDGET_USD), held(vcx)), (vec![json!(120.0)], Some(120_000_000)));

    // What is no amount is said and never written; leaving the field shows what holds.
    vcx.simulate_keystrokes("secondary-a");
    vcx.simulate_input("lots");
    wait(vcx, 1_200);
    assert!(shown(vcx, "pragma:budget:hint"));
    vcx.simulate_keystrokes("enter");
    assert!(!shown(vcx, "pragma:budget:hint"));
    assert_eq!(daemon.written(PRAGMA_BUDGET_USD).len(), 1);

    click(vcx, "pragma:budget:limit");
    assert!(shown(vcx, "pragma:budget:none") && !shown(vcx, "pragma:budget:amount"));
    let t = store.update(vcx, |s, cx| s.refresh_pragma_settings(cx));
    vcx.run_until_parked();
    let read = vcx.foreground_executor().block_test(t).unwrap();
    assert_eq!(read.budget_micro_usd, None, "no limit is still no limit when it is read again");
    vcx.run_until_parked();
    assert!(shown(vcx, "pragma:budget:none"));

    click(vcx, "pragma:budget:limit");
    assert!(shown(vcx, "pragma:budget:amount"));
    assert_eq!(held(vcx), Some(50_000_000));
}

/// Deleting passes "50" and "5" on the way to nothing, however slowly. An amount that is left like that is one once the field
/// is left, also with the dialog.
#[gpui::test]
fn deleting_the_budget_is_not_an_amount_until_the_field_is_left(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    daemon.store(PRAGMA_BUDGET_USD, json!(500));
    let (store, vcx) = open(cx, &daemon);
    let held = |cx: &mut VisualTestContext| store.read_with(cx, |s, _| s.pragma.settings.budget_micro_usd);
    let delete = |cx: &mut VisualTestContext, n: usize, pause: u64| {
        click(cx, "pragma:budget:amount");
        cx.simulate_keystrokes("end");
        for _ in 0..n {
            cx.simulate_keystrokes("backspace");
            wait(cx, pause);
        }
    };
    for pause in [50, 1_200] {
        delete(vcx, 3, pause);
        wait(vcx, 1_200);
        assert!(shown(vcx, "pragma:budget:hint"), "nothing is no amount");
        vcx.simulate_keystrokes("enter");
        wait(vcx, 1_200);
        assert!(!shown(vcx, "pragma:budget:hint"), "the amount that holds is back");
        assert_eq!((daemon.written(PRAGMA_BUDGET_USD), held(vcx)), (vec![], Some(500_000_000)), "{pause} ms between the keys");
    }
    delete(vcx, 1, 50);
    vcx.simulate_keystrokes("enter");
    wait(vcx, 50);
    assert_eq!((daemon.written(PRAGMA_BUDGET_USD), held(vcx)), (vec![json!(50.0)], Some(50_000_000)));
    delete(vcx, 1, 50);
    vcx.simulate_keystrokes("escape");
    wait(vcx, 1_200);
    assert!(!shown(vcx, "pragma:budget:amount"), "the dialog is closed");
    assert_eq!(held(vcx), Some(5_000_000));
}

#[gpui::test]
fn a_refused_limit_is_shown_as_it_was(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (store, vcx) = open(cx, &daemon);
    daemon.refuse.store(true, Ordering::SeqCst);
    assert!(!shown(vcx, "pragma:note"));
    click(vcx, "pragma:budget:limit");
    assert!(shown(vcx, "pragma:note") && shown(vcx, "pragma:budget:amount"), "the budget holds, and the page says why");
    slide(vcx, "pragma:agents:slider", 1.);
    wait(vcx, 400);
    assert!(shown(vcx, "pragma:note"));
    store.read_with(vcx, |s, _| assert_eq!(s.pragma.settings, Default::default()));
}

#[gpui::test]
fn the_wheel_over_the_models_moves_them_and_not_the_page(cx: &mut TestAppContext) {
    let (_, cx) = open(cx, &Daemon::new());
    click(cx, "pragma:model");
    let list = bring(cx, "pragma:model:list");
    wait(cx, 400); // Another gesture than the one that brought it here.
    let same = cx.debug_bounds("pragma:model:same").expect("the first entry");
    cx.simulate_event(ScrollEvent { position: list.center(), delta: ScrollDelta::Pixels(point(px(0.), px(-30.))), ..Default::default() });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("pragma:model:list"), Some(list), "the page stays");
    let now = cx.debug_bounds("pragma:model:same").expect("partly in view");
    assert_eq!(now.top(), same.top() - px(30.), "the models move");
}

/// Every scroll container of this crate takes part in scroll arbitration (docs/specs/scroll.md).
#[test]
fn no_raw_scroll_containers() {
    mlc_ui_kit::scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
}
