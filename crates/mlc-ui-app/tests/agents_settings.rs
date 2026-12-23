//! Settings → Agents & context on the real `init` + `MalachiteRoot` (headless): the slider writes the global
//! auto-compaction threshold to the daemon's settings table, "Use automatic" clears it, a stored value is shown
//! as custom, keyboard steps are saved once after a pause, and a refused write leaves the value as it was. "The
//! daemon" is the mock behind a wrapper that records every `SetSetting` and can refuse them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use futures::channel::mpsc;
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, point, px};
use mlc_protocol::tuning::settings::{COMPACT_ENABLED, COMPACT_THRESHOLD};
use mlc_protocol::{Request, Response};
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockSource, SourceEvent};
use serde_json::{Value, json};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-agents-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

struct Daemon {
    mock: MockSource,
    /// Every `SetSetting` of the compaction keys, in order.
    writes: Mutex<Vec<(String, Value)>>,
    refuse: AtomicBool,
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if let Request::SetSetting { key, value } = &request
            && key.starts_with("agents.compaction.")
        {
            if self.refuse.load(Ordering::SeqCst) {
                return Box::pin(async { Err("Internal: the settings table is read-only".to_string()) });
            }
            self.writes.lock().unwrap().push((key.clone(), value.clone()));
        }
        self.mock.call(request)
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "mock" }
}

impl Daemon {
    fn new() -> Arc<Self> {
        Arc::new(Daemon { mock: MockSource::new(), writes: Mutex::new(Vec::new()), refuse: AtomicBool::new(false) })
    }
    fn thresholds(&self) -> Vec<Value> {
        self.writes.lock().unwrap().iter().filter(|(k, _)| k == COMPACT_THRESHOLD).map(|(_, v)| v.clone()).collect()
    }
    /// What the table holds now (asked the way the page asks).
    fn stored(&self, key: &str) -> Option<Value> {
        match futures::executor::block_on(self.mock.call(Request::GetSetting { key: key.into() })) {
            Ok(Response::Setting(v)) => v,
            other => panic!("GetSetting: {other:?}"),
        }
    }
    fn store(&self, key: &str, value: Value) {
        futures::executor::block_on(self.mock.call(Request::SetSetting { key: key.into(), value })).expect("seed a setting");
    }
}

fn open<'a>(cx: &'a mut TestAppContext, daemon: &Arc<Daemon>) -> (Entity<MalachiteRoot>, &'a mut VisualTestContext) {
    test_home();
    cx.executor().allow_parking();
    let store: Entity<AppStore> = cx.update(|cx| mlc_ui_app::init(daemon.clone(), cx));
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.connection.is_connected() && !s.categories.is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Agents, w, cx));
    vcx.run_until_parked();
    (root, vcx)
}

fn shown(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(selector).is_some()
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    cx.run_until_parked();
    let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

/// Press the slider where the threshold would be `percent` (10..=95): the page's track is the slider's width
/// without the half thumb that is kept free at each end.
fn click_slider_at(cx: &mut VisualTestContext, percent: f32) {
    cx.run_until_parked();
    let b = cx.debug_bounds("agents:slider").expect("the slider is rendered");
    let (left, width) = (b.origin.x + px(8.), b.size.width - px(16.));
    let x = left + width * ((percent - 10.) / 85.);
    cx.simulate_click(point(x, b.origin.y + px(16.)), Modifiers::none());
    cx.run_until_parked();
}

fn wait(cx: &mut VisualTestContext, ms: u64) {
    cx.executor().advance_clock(Duration::from_millis(ms));
    cx.run_until_parked();
}

#[gpui::test]
fn moving_the_slider_stores_the_threshold_and_use_automatic_clears_it(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    assert!(shown(vcx, "agents:slider") && shown(vcx, "agents:mode"));
    assert!(!shown(vcx, "agents:use-automatic"), "nothing stored: automatic, nothing to clear");

    click_slider_at(vcx, 65.);
    wait(vcx, 400);
    assert_eq!(daemon.stored(COMPACT_THRESHOLD), Some(json!(65)));
    assert_eq!(daemon.thresholds(), vec![json!(65)], "one write for one click");
    assert!(shown(vcx, "agents:use-automatic"), "now custom");

    click(vcx, "agents:use-automatic");
    wait(vcx, 400);
    assert_eq!(daemon.stored(COMPACT_THRESHOLD), Some(Value::Null), "automatic is stored as null");
    assert!(!shown(vcx, "agents:use-automatic"));
}

#[gpui::test]
fn keyboard_steps_are_saved_once_after_a_pause(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    click_slider_at(vcx, 60.);
    wait(vcx, 400);
    assert_eq!(daemon.thresholds(), vec![json!(60)]);

    // The slider has the focus after the click: three steps up and one down, quickly.
    vcx.simulate_keystrokes("right right right left");
    wait(vcx, 100);
    assert_eq!(daemon.thresholds(), vec![json!(60)], "nothing is sent while the keys are still being pressed");
    wait(vcx, 300);
    assert_eq!(daemon.thresholds(), vec![json!(60), json!(62)], "the steps are saved once, 300 ms after the last");

    vcx.simulate_keystrokes("pagedown");
    wait(vcx, 400);
    assert_eq!(daemon.stored(COMPACT_THRESHOLD), Some(json!(52)));
}

#[gpui::test]
fn a_stored_value_is_shown_as_custom_and_the_switch_stores_enabled(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    daemon.store(COMPACT_THRESHOLD, json!(40));
    let (_root, vcx) = open(cx, &daemon);
    assert!(shown(vcx, "agents:use-automatic"), "the page shows what the daemon holds");

    click(vcx, "agents:switch");
    wait(vcx, 100);
    assert_eq!(daemon.stored(COMPACT_ENABLED), Some(json!(false)));
    // Switched off: the slider is dimmed and does nothing.
    click_slider_at(vcx, 80.);
    wait(vcx, 400);
    assert_eq!(daemon.stored(COMPACT_THRESHOLD), Some(json!(40)));
}

#[gpui::test]
fn a_refused_write_leaves_the_value_as_it_was_and_says_so(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    daemon.store(COMPACT_THRESHOLD, json!(55));
    let (_root, vcx) = open(cx, &daemon);
    assert!(!shown(vcx, "agents:note"));
    daemon.refuse.store(true, Ordering::SeqCst);

    click(vcx, "agents:use-automatic");
    wait(vcx, 400);
    assert!(shown(vcx, "agents:note"), "the failure is stated");
    assert!(shown(vcx, "agents:use-automatic"), "and the page still shows the saved custom value");
    assert_eq!(daemon.stored(COMPACT_THRESHOLD), Some(json!(55)));
}

/// `mlc setting` in the terminal while the page is open.
#[gpui::test]
fn a_threshold_written_elsewhere_is_shown(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    assert!(!shown(vcx, "agents:use-automatic"));
    daemon.store(COMPACT_THRESHOLD, json!(40));
    for _ in 0..400 {
        if shown(vcx, "agents:use-automatic") {
            return;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    panic!("the page still says automatic");
}
