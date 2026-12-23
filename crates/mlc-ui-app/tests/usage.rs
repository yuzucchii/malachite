//! Headless GPUI tests of usage in the app (docs/specs/usage.md §5) on the real `init` + `MalachiteRoot` over the
//! mock: the status bar's meter for windows, a hold, dollars and the turn estimate (and no percentage without a
//! number), Settings → Usage's limits with their reset times, cap edits and pause-on-warning reaching mlcd, Resume
//! now, and an older mlcd that is asked nothing. "mlcd" is a recorder around the mock that keeps its name (`mock`:
//! the demo accounts) and, unless told otherwise, its build (`usage.v1`).

use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use gpui::{Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px, size};
use mlc_protocol::build::BuildInfo;
use mlc_protocol::usage::{
    CapScope, HoldReason, LimitStatus, MeterSource, SUBSCRIPTION, UsageHold, UsageMeter, UsageReport, UsageWindow,
};
use mlc_protocol::{AgentId, Event, ProviderId, Request, Response, Room, now_ms};
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent, clock_text};

/// Point `MLC_HOME` at a temporary directory, once per test binary.
fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let tmp = std::env::temp_dir();
        if std::env::var_os("MLC_HOME").is_some_and(|home| {
            let home = std::path::PathBuf::from(home);
            home.starts_with(&tmp) || home.starts_with("/private/tmp") || home.starts_with("/tmp")
        }) {
            return;
        }
        let dir = tmp.join(format!("mlc-ui-app-usage-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

/// The mock under a name, with or without its build (`usage.v1`). Records every request.
struct Recorder {
    mock: MockSource,
    name: &'static str,
    build: bool,
    seen: Mutex<Vec<Request>>,
}

impl Recorder {
    fn saw(&self, request: &Request) -> bool {
        self.seen.lock().unwrap().contains(request)
    }
    fn saw_any(&self, what: impl Fn(&Request) -> bool) -> bool {
        self.seen.lock().unwrap().iter().any(what)
    }
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        self.mock.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> {
        self.mock.events()
    }
    fn connection_state(&self) -> ConnectionState {
        self.mock.connection_state()
    }
    fn name(&self) -> &'static str {
        self.name
    }
    fn daemon_build(&self) -> Option<BuildInfo> {
        if self.build { self.mock.daemon_build() } else { None }
    }
}

fn recorder(name: &'static str, build: bool) -> Arc<Recorder> {
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    Arc::new(Recorder { mock, name, build, seen: Mutex::new(Vec::new()) })
}

/// The app on `source` with a window, once the seed (and, with `usage.v1`, mlcd's usage) is in.
fn start(cx: &mut TestAppContext, source: Arc<Recorder>) -> (Entity<AppStore>, Entity<MalachiteRoot>, &mut VisualTestContext) {
    test_home();
    let usage = source.build;
    let store = cx.update(|cx| mlc_ui_app::init(source, cx));
    pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty() && !s.auth.is_empty() && (!usage || s.usage.loaded));
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    (store, root, vcx)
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

fn shown(cx: &mut VisualTestContext, selector: &str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str())).is_some()
}

/// Scroll the Usage page until `selector` is in view.
fn reveal(cx: &mut VisualTestContext, selector: &str) {
    let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
    for _ in 0..40 {
        cx.run_until_parked();
        let page = cx.debug_bounds("settings-page:usage").expect("the Usage page");
        let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
        // Below the page's heading, above its footer.
        let dy = if b.top() < page.top() + px(130.) {
            200.
        } else if b.bottom() > page.bottom() - px(48.) {
            -200.
        } else {
            return;
        };
        cx.simulate_event(ScrollEvent { position: page.center(), delta: ScrollDelta::Pixels(point(px(0.), px(dy))), ..Default::default() });
    }
    panic!("`{selector}` never came into view");
}

fn click(cx: &mut VisualTestContext, selector: &str) {
    cx.run_until_parked();
    let b = cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str())).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

/// A seeded agent's id and room.
fn agent(store: &Entity<AppStore>, cx: &mut VisualTestContext, name: &str) -> (AgentId, Room) {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).map(|a| (a.id, a.room))).unwrap_or_else(|| panic!("{name}"))
}

/// Open `name`'s chat and read the status bar's usage item: (text, tooltip, what the store says for it).
fn status_for(store: &Entity<AppStore>, root: &Entity<MalachiteRoot>, cx: &mut VisualTestContext, name: &str) -> (String, String, String) {
    let (id, room) = agent(store, cx, name);
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    cx.run_until_parked();
    let provider = store.read_with(cx, |s, _| s.agents[&id].spec.provider.clone());
    let (text, tip) = root.read_with(cx, |r, cx| r.status_usage(cx));
    let expected = store.read_with(cx, |s, _| s.meter_text(&provider, Some(id), now_ms())).unwrap_or_else(|| panic!("no meter for {name}"));
    (text, tip, expected)
}

#[gpui::test]
fn usage_status_bar_says_the_window_the_hold_the_dollars_and_the_estimate(cx: &mut TestAppContext) {
    let mlcd = recorder("mock", true);
    let (store, root, vcx) = start(cx, mlcd.clone());

    // A subscription: its binding window, with a bar; every window and the tokens in the tooltip.
    let (text, tip, expected) = status_for(&store, &root, vcx, "Quill");
    assert_eq!(text, expected);
    assert!(text.starts_with("Claude · 5-hour 42% · resets "), "{text}");
    for line in ["5-hour: 42% used · resets ", "weekly: 64% used · resets ", "input", "Settings → Usage"] {
        assert!(tip.contains(line), "{line:?} in {tip:?}");
    }
    assert!(shown(vcx, "status:usage") && shown(vcx, "status:usage-bar"));
    assert!(!shown(vcx, "session-usage"), "no demo windows beside mlcd's");

    // Held for the 5-hour limit: when it resumes, no bar.
    let (quill, _) = agent(&store, vcx, "Quill");
    let now = now_ms();
    let hold = UsageHold {
        window: Some("5-hour".into()),
        until_ms: Some(now + 3_600_000),
        ..UsageHold::new(ProviderId::ClaudeCode, SUBSCRIPTION, HoldReason::LimitReached, now)
    };
    mlcd.mock.set_hold(quill, Some(hold));
    vcx.run_until_parked();
    let (text, _, expected) = status_for(&store, &root, vcx, "Quill");
    assert_eq!(text, expected);
    assert!(text.starts_with("Claude: limit reached · resumes "), "{text}");
    assert!(!shown(vcx, "status:usage-bar"));
    mlcd.mock.set_hold(quill, None);
    vcx.run_until_parked();

    // An API key: dollars against the cap, estimated.
    let (text, _, expected) = status_for(&store, &root, vcx, "Bolt");
    assert_eq!(text, expected);
    assert_eq!(text, "xAI · $4.62 of $5.00 (est.)");
    assert!(!shown(vcx, "status:usage-bar"));

    // Nothing reported: Malachite's estimate in turns.
    let (text, _, expected) = status_for(&store, &root, vcx, "Iris");
    assert_eq!(text, expected);
    assert!(text.ends_with(" in the last 5 h (estimate)"), "{text}");

    // A window without a number: its status, no percentage, no bar.
    mlcd.mock.emit(Event::UsageChanged(UsageReport {
        provider: ProviderId::ClaudeCode,
        account: SUBSCRIPTION.into(),
        meter: UsageMeter::Windows {
            windows: vec![UsageWindow {
                id: "five_hour".into(),
                label: "5-hour".into(),
                used_pct: None,
                status: LimitStatus::Allowed,
                resets_at_ms: Some(now + 2 * 3_600_000),
                window_minutes: Some(300),
                binding: true,
            }],
        },
        source: MeterSource::Stream,
        observed_ms: now + 60_000,
    }));
    vcx.run_until_parked();
    let (text, _, expected) = status_for(&store, &root, vcx, "Quill");
    assert_eq!(text, expected);
    assert!(text.starts_with("Claude · 5-hour ok · resets ") && !text.contains('%'), "{text}");
    assert!(!shown(vcx, "status:usage-bar"));
    let limits = root.read_with(vcx, |r, cx| r.usage_limits(cx));
    let five = limits.iter().find(|l| l.starts_with("Claude Code · Subscription · 5-hour: ")).expect("the 5-hour row");
    assert!(five.starts_with("Claude Code · Subscription · 5-hour: ok · resets ") && !five.contains('%'), "{five}");

    // A click opens Settings → Usage.
    click(vcx, "status:usage");
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Usage));
    assert!(shown(vcx, "settings-page:usage"));
}

#[gpui::test]
fn usage_limits_list_every_window_with_its_reset_time(cx: &mut TestAppContext) {
    let (store, root, vcx) = start(cx, recorder("mock", true));
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    assert!(shown(vcx, "settings-page:usage") && shown(vcx, "settings:metric:limits"));
    assert!(!shown(vcx, "settings:subscription-cost"), "the page before usage.v1 is gone");

    let now = now_ms();
    let lines = root.read_with(vcx, |r, cx| r.usage_limits(cx));
    let (zone, claude) = store.read_with(vcx, |s, _| (s.usage.zone, s.report_for(&ProviderId::ClaudeCode).cloned().expect("Claude's report")));
    let windows = claude.meter.windows();
    assert_eq!(windows.len(), 2, "the 5-hour and the weekly window");
    for (w, used) in windows.iter().zip(["42% used", "64% used"]) {
        let reset = format!("resets {}", clock_text(w.resets_at_ms.expect("a reset time"), now, zone));
        let row = format!("Claude Code · Subscription · {}: {used} · {reset} · in ", w.label);
        assert!(lines.iter().any(|l| l.starts_with(&row)), "{row:?} in {lines:#?}");
        assert!(shown(vcx, &format!("settings:limit:{}:{SUBSCRIPTION}:{}", ProviderId::ClaudeCode, w.id)));
    }
    // ChatGPT's weekly window is near its limit; xAI is metered; the mock provider is an estimate.
    assert!(lines.iter().any(|l| l.contains("weekly: 90% used, near the limit · resets ")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.contains(" · Spent: $4.62 · estimated from list prices")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.contains(" · Estimate: 3 turns in the last 5 h")), "{lines:#?}");
    assert!(shown(vcx, "settings:pause-on-warning"));
}

#[gpui::test]
fn usage_cap_edits_and_pause_on_warning_reach_mlcd(cx: &mut TestAppContext) {
    let mlcd = recorder("mock", true);
    let (store, root, vcx) = start(cx, mlcd.clone());
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    click(vcx, "settings:metric:cost");
    assert!(shown(vcx, "settings-page:usage") && shown(vcx, "settings:cap:default"));

    // The default cap: typed in dollars, Enter saves.
    reveal(vcx, "settings:cap:default");
    click(vcx, "settings:cap-edit:default");
    assert!(shown(vcx, "settings:cap-input"));
    vcx.simulate_input("7.50");
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(mlcd.saw(&Request::SetSpendCap { scope: CapScope::Default, micro_usd: Some(7_500_000) }));
    assert_eq!(store.read_with(vcx, |s, _| s.usage.status.caps.default_micro_usd), Some(7_500_000));
    assert!(!shown(vcx, "settings:cap-input"), "the editor closes");

    // Something that is not dollars is refused here, and nothing is sent.
    let (bolt, _) = agent(&store, vcx, "Bolt");
    let key = format!("agent:{bolt}");
    let sent = mlcd.seen.lock().unwrap().len();
    reveal(vcx, &format!("settings:cap:{key}"));
    click(vcx, &format!("settings:cap-edit:{key}"));
    vcx.simulate_input("lots");
    vcx.simulate_keystrokes("enter");
    assert!(shown(vcx, "settings:cap-error"));
    assert_eq!(mlcd.seen.lock().unwrap().len(), sent);
    // Escape leaves the editor, not the dialog.
    vcx.simulate_keystrokes("escape");
    assert!(!shown(vcx, "settings:cap-input") && shown(vcx, "settings-page:usage"));
    // Nothing at all is not a cap either: it would stop Bolt before its first step.
    for zero in ["0", "0.00", "$0", "0.000000"] {
        click(vcx, &format!("settings:cap-edit:{key}"));
        vcx.simulate_input(zero);
        vcx.simulate_keystrokes("enter");
        assert!(shown(vcx, "settings:cap-error"), "{zero} is refused");
        assert!(!mlcd.saw(&Request::SetSpendCap { scope: CapScope::Agent(bolt), micro_usd: Some(0) }), "{zero}: nothing is sent");
        vcx.simulate_keystrokes("escape");
    }

    // Remove: Bolt has the default's cap again.
    click(vcx, &format!("settings:cap-clear:{key}"));
    assert!(mlcd.saw(&Request::SetSpendCap { scope: CapScope::Agent(bolt), micro_usd: None }));
    assert_eq!(store.read_with(vcx, |s, _| s.cap_of(bolt)), Some(7_500_000));

    // Pause on warning, then at 85%.
    click(vcx, "settings:metric:limits");
    reveal(vcx, "settings:pause-save");
    click(vcx, "settings:pause-on-warning");
    assert!(mlcd.saw(&Request::SetPauseOnWarning { on: true, at_pct: None }));
    assert!(store.read_with(vcx, |s, _| s.usage.status.pause_on_warning));
    click(vcx, "settings:pause-at");
    vcx.simulate_input("150");
    vcx.simulate_keystrokes("enter");
    assert!(shown(vcx, "settings:pause-error"));
    assert!(!mlcd.saw_any(|r| matches!(r, Request::SetPauseOnWarning { at_pct: Some(_), .. })));
    vcx.simulate_keystrokes("backspace backspace backspace");
    vcx.simulate_input("85");
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(mlcd.saw(&Request::SetPauseOnWarning { on: true, at_pct: Some(85) }));
    assert_eq!(store.read_with(vcx, |s, _| s.usage.status.pause_at_pct), Some(85));
    assert!(!shown(vcx, "settings:pause-error"));
}

#[gpui::test]
fn usage_a_waiting_agent_can_be_resumed_from_the_page(cx: &mut TestAppContext) {
    let mlcd = recorder("mock", true);
    let (store, root, vcx) = start(cx, mlcd.clone());
    let (quill, _) = agent(&store, vcx, "Quill");
    let now = now_ms();
    let hold = UsageHold { until_ms: Some(now + 3_600_000), ..UsageHold::new(ProviderId::ClaudeCode, SUBSCRIPTION, HoldReason::LimitReached, now) };
    mlcd.mock.set_hold(quill, Some(hold));
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    assert!(shown(vcx, &format!("settings:hold:{quill}")));
    click(vcx, &format!("settings:resume:{quill}"));
    assert!(mlcd.saw(&Request::ResumeHold { agent: Some(quill), provider: None }));
}

#[gpui::test]
fn usage_an_older_mlcd_is_asked_nothing_and_keeps_the_tokens(cx: &mut TestAppContext) {
    let mlcd = recorder("daemon", false);
    let (store, root, vcx) = start(cx, mlcd.clone());
    let (text, tip, _) = {
        let (_, room) = agent(&store, vcx, "Quill");
        store.update(vcx, |s, cx| s.select_room(Some(room), cx));
        vcx.run_until_parked();
        let (text, tip) = root.read_with(vcx, |r, cx| r.status_usage(cx));
        (text, tip, ())
    };
    assert!(text.ends_with(" out") && text.contains(" in · "), "tokens: {text}");
    assert!(tip.contains("subscription"), "{tip}");
    assert!(!shown(vcx, "status:usage-bar") && !shown(vcx, "session-usage"));

    vcx.simulate_resize(size(px(1000.), px(800.)));
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    assert!(shown(vcx, "settings-page:usage") && shown(vcx, "settings:subscription-cost"));
    assert!(root.read_with(vcx, |r, cx| r.usage_limits(cx)).is_empty());
    click(vcx, "settings:refresh");
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Usage), "the click reached Refresh");
    assert!(!mlcd.saw_any(|r| matches!(r, Request::UsageStatus { .. } | Request::RefreshUsage { .. } | Request::SetSpendCap { .. })));
}

#[gpui::test]
fn usage_refresh_asks_mlcd_for_fresh_numbers(cx: &mut TestAppContext) {
    let mlcd = recorder("mock", true);
    let (_store, root, vcx) = start(cx, mlcd.clone());
    assert!(mlcd.saw(&Request::UsageStatus { agent: None }), "asked on connect");
    // Narrow enough that the header fits the test's wide stand-in glyphs (`capabilities_settings` measures it
    // with the real fonts).
    vcx.simulate_resize(size(px(1000.), px(800.)));
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    click(vcx, "settings:refresh");
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Usage));
    assert!(mlcd.saw(&Request::RefreshUsage { provider: None }));
}

#[gpui::test]
fn usage_the_page_fits_wide_and_narrow_windows(cx: &mut TestAppContext) {
    let (store, root, vcx) = start(cx, recorder("mock", true));
    let (bolt, _) = agent(&store, vcx, "Bolt");
    let rows = [
        format!("settings:limit:{}:{SUBSCRIPTION}:five_hour", ProviderId::ClaudeCode),
        format!("settings:limit:{}:{SUBSCRIPTION}:secondary", ProviderId::OpenAi),
        "settings:pause-on-warning".to_string(),
        "settings:pause-save".to_string(),
    ];
    let costs = [format!("settings:provider-spend:{}", ProviderId::Xai), format!("settings:cap:agent:{bolt}"), "settings:cap-edit:default".into()];
    for (w, h) in [(1600., 1000.), (900., 700.), (720., 560.)] {
        vcx.simulate_resize(size(px(w), px(h)));
        root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
        click(vcx, "settings:metric:limits");
        for (half, list) in [("limits", &rows[..]), ("cost", &costs[..])] {
            click(vcx, &format!("settings:metric:{half}"));
            let page = vcx.debug_bounds("settings-page:usage").expect("page");
            for tab in ["settings:metric:limits", "settings:metric:cost"] {
                let b = vcx.debug_bounds(tab).expect(tab);
                assert!(b.right() <= page.right() && b.left() >= page.left(), "{w}: {tab} {b:?} outside {page:?}");
            }
            for row in list {
                reveal(vcx, row);
                let b = vcx.debug_bounds(Box::leak(row.clone().into_boxed_str())).expect("row");
                assert!(b.left() >= page.left() && b.right() <= page.right(), "{w} {half}: {row} {b:?} outside {page:?}");
            }
        }
        // The buttons stay inside their row.
        reveal(vcx, &format!("settings:cap:agent:{bolt}"));
        let row = vcx.debug_bounds(Box::leak(format!("settings:cap:agent:{bolt}").into_boxed_str())).expect("Bolt's row");
        for button in [format!("settings:cap-edit:agent:{bolt}"), format!("settings:cap-clear:agent:{bolt}")] {
            let b = vcx.debug_bounds(Box::leak(button.clone().into_boxed_str())).expect("button");
            assert!(b.right() <= row.right() - px(8.), "{w}: {button} {b:?} past {row:?}");
        }
        click(vcx, &format!("settings:cap-edit:agent:{bolt}"));
        let save = vcx.debug_bounds("settings:cap-cancel").expect("the editor");
        assert!(save.right() <= row.right() - px(8.), "{w}: the editor {save:?} past {row:?}");
        vcx.simulate_keystrokes("escape");
        root.update_in(vcx, |r, w, cx| r.close_settings(w, cx));
    }
}
