//! Headless GPUI tests of the update surfaces on the real `init` + `MalachiteRoot` (docs/specs/updates.md §9):
//! the compatibility banner (shown for each compatibility state, dismissed for the session, its button talks to
//! the store), the status-bar chip, and Settings → Updates & About (the mock's fake release walks through
//! Check → Download → Apply → Roll back, controls are disabled when they cannot work, every button is
//! reachable with Tab and works with Enter). "The daemon" is the mock behind a wrapper that can report any
//! build, flap its connection and records every request it is sent.

use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use futures::channel::mpsc;
use gpui::{Entity, FocusHandle, Modifiers, MouseButton, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px};
use mlc_protocol::build::{self, caps};
use mlc_protocol::subzero::{SzEvent, SzRequest};
use mlc_protocol::*;
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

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
        let dir = tmp.join(format!("mlc-ui-app-updates-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

/// The mock's data and update service, reporting a build of our choosing, recording what it is asked. In
/// `flap` mode (`Fake::flapping`) its event stream is ours: the connection can be dropped and re-made and
/// events are injected, but the mock's own update events are not forwarded (a thread could not wake gpui's
/// deterministic scheduler), so flows that depend on them run on the plain mode.
struct Fake {
    flap: bool,
    mock: MockSource,
    build: Mutex<Option<BuildInfo>>,
    seen: Mutex<Vec<Request>>,
    subs: Mutex<Vec<mpsc::UnboundedSender<SourceEvent>>>,
}

impl Fake {
    fn new(build: Option<BuildInfo>) -> Arc<Self> {
        let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        Arc::new(Fake { flap: false, mock, build: Mutex::new(build), seen: Mutex::new(Vec::new()), subs: Mutex::new(Vec::new()) })
    }

    /// Like [`Fake::new`], with a connection that can be dropped and re-made.
    fn flapping(build: Option<BuildInfo>) -> Arc<Self> {
        let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        Arc::new(Fake { flap: true, mock, build: Mutex::new(build), seen: Mutex::new(Vec::new()), subs: Mutex::new(Vec::new()) })
    }

    /// A daemon that is fine in every way.
    fn fitting() -> Arc<Self> { Self::new(Some(build::current("mlcd"))) }

    fn saw(&self, request: &Request) -> bool { self.seen.lock().unwrap().contains(request) }

    fn count(&self, matches: impl Fn(&Request) -> bool) -> usize { self.seen.lock().unwrap().iter().filter(|r| matches(r)).count() }

    fn send(&self, event: SourceEvent) {
        for tx in self.subs.lock().unwrap().iter() {
            let _ = tx.unbounded_send(event.clone());
        }
    }

    fn emit(&self, event: Event) {
        if self.flap {
            self.send(SourceEvent::Event(event));
        } else {
            self.mock.emit(event);
        }
    }

    /// The daemon went away and came back as `build`.
    fn reconnect_as(&self, build: Option<BuildInfo>) {
        self.send(SourceEvent::Connection(ConnectionState::Disconnected { error: "gone".into() }));
        *self.build.lock().unwrap() = build;
        self.send(SourceEvent::Connection(ConnectionState::Connected));
    }

    fn disconnect(&self) { self.send(SourceEvent::Connection(ConnectionState::Disconnected { error: "gone".into() })); }
}

impl DataSource for Fake {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        self.mock.call(request)
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> {
        if !self.flap {
            return self.mock.events();
        }
        let (tx, rx) = mpsc::unbounded();
        let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
        self.subs.lock().unwrap().push(tx);
        rx
    }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "daemon" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.build.lock().unwrap().clone() }
}

fn daemon(api: u32, min_peer_api: u32, provides: &[&str]) -> BuildInfo {
    BuildInfo { api, min_peer_api, caps: provides.iter().map(|c| c.to_string()).collect(), ..build::current("mlcd") }
}

fn init(cx: &mut TestAppContext, fake: &Arc<Fake>) -> Entity<AppStore> {
    test_home();
    // The mock's update service pushes its events from a thread of its own.
    cx.executor().allow_parking();
    let store = cx.update(|cx| mlc_ui_app::init(fake.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty() && s.connection.is_connected() && !s.subzero.ui_builds.is_empty());
    store
}

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    panic!("condition not reached");
}

fn open_root(cx: &mut TestAppContext) -> (Entity<MalachiteRoot>, &mut VisualTestContext) {
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    (root, vcx)
}

fn open_page(cx: &mut TestAppContext) -> (Entity<MalachiteRoot>, &mut VisualTestContext) {
    let (root, vcx) = open_root(cx);
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Updates, w, cx));
    vcx.run_until_parked();
    (root, vcx)
}

fn shown(cx: &mut VisualTestContext, selector: &str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str())).is_some()
}

fn click(cx: &mut VisualTestContext, selector: &str) {
    cx.run_until_parked();
    let b = cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str())).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

/// Scroll the page until `selector` is inside it (the dialog clips the rest, and a click there would land on
/// the backdrop, which closes the dialog). Returns where to point at it.
fn reveal(cx: &mut VisualTestContext, selector: &str) -> gpui::Point<gpui::Pixels> {
    let page = cx.debug_bounds("settings-page:updates").expect("the page is open");
    for _ in 0..40 {
        cx.run_until_parked();
        let target = cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str())).unwrap_or_else(|| panic!("`{selector}` not rendered")).center();
        if page.contains(&target) {
            return target;
        }
        let dy = if target.y > page.bottom() { -160. } else { 160. };
        cx.simulate_event(ScrollEvent { position: page.center(), delta: ScrollDelta::Pixels(point(px(0.), px(dy))), ..Default::default() });
    }
    panic!("`{selector}` could not be scrolled into view");
}

fn focused(cx: &mut VisualTestContext) -> Option<FocusHandle> { cx.update(|window, cx| window.focused(cx)) }

fn release(version: &str) -> ReleaseSummary {
    ReleaseSummary {
        id: format!("{version}+abc123abc123"),
        version: version.into(),
        commit: "abc123abc123".into(),
        channel: "stable".into(),
        notes: "## Changes\n\n* faster things\n* [details](https://example.com/notes)".into(),
        download_bytes: 41_943_040,
        changes: vec!["mlcd".into(), "malachite-ui".into()],
        signed: true,
        ..Default::default()
    }
}

fn status() -> UpdateStatus { UpdateStatus { feed_configured: true, installed_mode: true, trusted_keys: 1, ..Default::default() } }

/// Let the store learn a new update status the way mlcd pushes it.
fn push(cx: &mut TestAppContext, store: &Entity<AppStore>, fake: &Fake, st: UpdateStatus) {
    fake.emit(Event::UpdateChanged(st.clone()));
    pump(cx, store, |s| s.update == st);
}

// ───────────────────────────── the compatibility banner ─────────────────────────────

#[gpui::test]
fn a_daemon_that_fits_shows_no_banner_and_no_chip(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    init(cx, &fake);
    let (_root, vcx) = open_root(cx);
    assert!(!shown(vcx, "compat-banner"));
    assert!(!shown(vcx, "status:update"));
}

/// A banner with its dismiss button and the action button, whose click must send `expected`.
fn banner_case(cx: &mut TestAppContext, build: Option<BuildInfo>, expected: Request) {
    let fake = Fake::new(build);
    init(cx, &fake);
    let (_root, vcx) = open_root(cx);
    assert!(shown(vcx, "compat-banner"), "a banner");
    assert!(shown(vcx, "compat-banner:action"), "its button");
    assert!(shown(vcx, "compat-banner:dismiss"), "it can be dismissed");
    click(vcx, "compat-banner:action");
    let sent: Vec<Request> = fake.seen.lock().unwrap().iter().filter(|r| matches!(r, Request::Subzero { .. })).cloned().collect();
    assert!(sent.contains(&expected), "the button did not send {expected:?}; sub-zero saw {sent:?}");
}

fn restart_mlcd() -> Request { Request::Subzero { request: SzRequest::RestartDaemon { name: "mlcd".into() } } }

#[gpui::test]
fn a_daemon_that_predates_the_handshake_gets_a_restart_button(cx: &mut TestAppContext) {
    banner_case(cx, None, restart_mlcd());
}

#[gpui::test]
fn a_daemon_that_lacks_features_gets_a_restart_button(cx: &mut TestAppContext) {
    banner_case(cx, Some(daemon(1, 1, &[caps::MANAGE_V1, caps::BUILD_INFO])), restart_mlcd());
}

#[gpui::test]
fn a_daemon_that_is_too_old_gets_a_restart_button(cx: &mut TestAppContext) {
    banner_case(cx, Some(daemon(0, 0, caps::DAEMON)), restart_mlcd());
}

/// The app is the old side: the button restarts the UI through sub-zero's `RestartUi` (re-runs the custom-versus-
/// default policy, records no acceptance of a build; `ApplyUiBuild` would pin the build it names).
#[gpui::test]
fn an_app_that_is_too_old_gets_a_relaunch_button(cx: &mut TestAppContext) {
    banner_case(cx, Some(daemon(1, 99, caps::DAEMON)), Request::Subzero { request: SzRequest::RestartUi });
}

#[gpui::test]
fn the_banner_goes_when_the_daemon_that_comes_back_fits(cx: &mut TestAppContext) {
    let fake = Fake::flapping(None);
    let store = init(cx, &fake);
    let (_root, vcx) = open_root(cx);
    assert!(shown(vcx, "compat-banner"));
    click(vcx, "compat-banner:action");
    // sub-zero restarted mlcd from the binary on disk: it comes back as this build.
    fake.reconnect_as(Some(build::current("mlcd")));
    pump(vcx, &store, |s| s.connection.is_connected() && s.daemon_build.is_some());
    assert!(!shown(vcx, "compat-banner"));
}

#[gpui::test]
fn a_dismissed_banner_stays_away_for_the_session_and_returns_on_the_next_connect(cx: &mut TestAppContext) {
    let fake = Fake::flapping(None);
    let store = init(cx, &fake);
    let (_root, vcx) = open_root(cx);
    click(vcx, "compat-banner:dismiss");
    assert!(!shown(vcx, "compat-banner"));
    // Unrelated news does not bring it back.
    push(vcx, &store, &fake, UpdateStatus { feed_configured: true, ..status() });
    store.update(vcx, |s, cx| s.select_category(None, cx));
    vcx.run_until_parked();
    assert!(!shown(vcx, "compat-banner"));
    // A new connection is a new daemon: still unfit, so the banner is back.
    fake.reconnect_as(None);
    pump(vcx, &store, |s| s.connection.is_connected() && s.compat_banner().is_some());
    assert!(shown(vcx, "compat-banner"));
    // And it never comes back once the condition is gone.
    fake.reconnect_as(Some(build::current("mlcd")));
    pump(vcx, &store, |s| s.connection.is_connected() && s.compat_banner().is_none());
    assert!(!shown(vcx, "compat-banner"));
}

#[gpui::test]
fn a_stale_daemon_gets_a_quiet_banner_a_chip_and_a_restart_button_on_the_page(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (root, vcx) = open_root(cx);
    assert!(!shown(vcx, "compat-banner") && !shown(vcx, "status:update"));
    fake.emit(Event::Subzero(SzEvent::DaemonStale { name: "mlcd".into(), running_since_ms: 1, binary_mtime_ms: 2 }));
    pump(vcx, &store, |s| s.daemon_is_stale());
    assert!(shown(vcx, "compat-banner"), "the stale daemon is announced");
    assert!(shown(vcx, "status:update"), "and the chip says mlcd needs a restart");
    // The chip opens the page, which offers the restart.
    click(vcx, "status:update");
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Updates));
    assert!(shown(vcx, "updates:restart-mlcd"));
    click(vcx, "updates:restart-mlcd");
    assert!(fake.saw(&Request::Subzero { request: SzRequest::RestartDaemon { name: "mlcd".into() } }));
}

#[gpui::test]
fn the_open_updates_action_opens_the_page(cx: &mut TestAppContext) {
    // The state side never produces it today, but the app maps it: drive the mapping directly.
    let fake = Fake::fitting();
    init(cx, &fake);
    let (root, vcx) = open_root(cx);
    root.update_in(vcx, |r, w, cx| r.compat_action(mlc_ui_state::BannerAction::OpenUpdates, w, cx));
    vcx.run_until_parked();
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Updates));
}

// ───────────────────────────── the status-bar chip ─────────────────────────────

#[gpui::test]
fn the_chip_follows_the_update_state_and_opens_the_page(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (root, vcx) = open_root(cx);
    assert!(!shown(vcx, "status:update"));

    push(vcx, &store, &fake, UpdateStatus { available: Some(release("0.2.0")), ..status() });
    assert!(shown(vcx, "status:update"), "update available");
    push(vcx, &store, &fake, UpdateStatus { staged: Some(release("0.2.0")), phase: UpdatePhase::Staged, ..status() });
    assert!(shown(vcx, "status:update"), "update ready");
    // While sub-zero switches releases (which can last the whole drain) the chip says so; there is nothing to offer.
    push(vcx, &store, &fake, UpdateStatus { staged: Some(release("0.2.0")), phase: UpdatePhase::Applying, ..status() });
    assert!(shown(vcx, "status:update"), "the chip says that a release is being applied");
    push(vcx, &store, &fake, status());
    assert!(!shown(vcx, "status:update"), "nothing to do");

    push(vcx, &store, &fake, UpdateStatus { staged: Some(release("0.2.0")), phase: UpdatePhase::Staged, ..status() });
    click(vcx, "status:update");
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Updates));
}

#[gpui::test]
fn no_chip_without_a_connection(cx: &mut TestAppContext) {
    let fake = Fake::flapping(Some(build::current("mlcd")));
    let store = init(cx, &fake);
    let (_root, vcx) = open_root(cx);
    push(vcx, &store, &fake, UpdateStatus { available: Some(release("0.2.0")), ..status() });
    assert!(shown(vcx, "status:update"));
    fake.disconnect();
    pump(vcx, &store, |s| !s.connection.is_connected());
    assert!(!shown(vcx, "status:update"), "an old status of a daemon that is gone is not offered");
}

// ───────────────────────────── the page ─────────────────────────────

#[gpui::test]
fn the_page_opens_from_its_shortcut_and_asks_for_the_status(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    init(cx, &fake);
    let (root, vcx) = open_root(cx);
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Layout, w, cx));
    vcx.run_until_parked();
    let before = fake.count(|r| *r == Request::UpdateStatus);
    vcx.simulate_keystrokes("secondary-9");
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Updates));
    assert!(shown(vcx, "settings-page:updates") && shown(vcx, "updates:headline"));
    assert!(fake.count(|r| *r == Request::UpdateStatus) > before, "opening the page refreshes the status");
    vcx.simulate_keystrokes("escape");
    assert!(!root.read_with(vcx, |r, _| r.is_settings_open()));
}

#[gpui::test]
fn the_fake_release_goes_through_check_download_apply_and_roll_back(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (root, vcx) = open_page(cx);
    assert!(shown(vcx, "updates:check"));
    for hidden in ["updates:download", "updates:apply", "updates:apply-idle", "updates:cancel", "updates:notes", "updates:outcome"] {
        assert!(!shown(vcx, hidden), "{hidden} has nothing to act on yet");
    }
    // Nothing to go back to yet: the button is there but does not ask.
    assert!(shown(vcx, "updates:rollback"));
    click(vcx, "updates:rollback");
    assert!(!shown(vcx, "updates:rollback-yes"));

    // Check → a newer release with notes.
    click(vcx, "updates:check");
    assert!(fake.saw(&Request::UpdateCheck));
    pump(vcx, &store, |s| s.update.available.is_some() && s.update.phase == UpdatePhase::Idle);
    assert!(shown(vcx, "updates:download") && shown(vcx, "updates:notes"), "what is available, with its notes");
    assert!(shown(vcx, "updates:last-check"));

    // Download → staged.
    click(vcx, "updates:download");
    assert!(fake.saw(&Request::UpdateDownload));
    pump(vcx, &store, |s| s.update.staged.is_some() && s.update.phase == UpdatePhase::Staged);
    assert!(shown(vcx, "updates:apply") && shown(vcx, "updates:apply-idle"));
    assert!(!shown(vcx, "updates:download"), "downloaded: nothing left to download");
    assert!(shown(vcx, "updates:notes"), "the staged release keeps its notes");

    // Apply → applied.
    click(vcx, "updates:apply");
    assert!(fake.saw(&Request::UpdateApply { when: ApplyWhen::Now }));
    pump(vcx, &store, |s| matches!(s.update.last_outcome, Some(UpdateOutcome::Applied { .. })) && s.update.phase == UpdatePhase::Idle);
    assert!(shown(vcx, "updates:outcome"), "how it ended");
    assert!(!shown(vcx, "updates:apply"));
    pump(vcx, &store, |s| s.subzero.previous_release().is_some());

    // Roll back asks first, and Escape keeps the release without closing the dialog.
    click(vcx, "updates:rollback");
    assert!(shown(vcx, "updates:rollback-yes") && shown(vcx, "updates:rollback-no"));
    vcx.simulate_keystrokes("escape");
    assert!(!shown(vcx, "updates:rollback-yes"));
    assert!(root.read_with(vcx, |r, _| r.is_settings_open()));
    assert!(!fake.saw(&Request::UpdateRollback));
    click(vcx, "updates:rollback");
    click(vcx, "updates:rollback-no");
    assert!(!shown(vcx, "updates:rollback-yes") && !fake.saw(&Request::UpdateRollback));
    click(vcx, "updates:rollback");
    click(vcx, "updates:rollback-yes");
    assert!(fake.saw(&Request::UpdateRollback));
    pump(vcx, &store, |s| matches!(s.update.last_outcome, Some(UpdateOutcome::RolledBack { .. })));
    assert!(shown(vcx, "updates:outcome"));
    assert!(shown(vcx, "updates:rollback-notice"), "sub-zero's rollback notice is on the page");
    click(vcx, "updates:rollback-notice-dismiss");
    assert!(!shown(vcx, "updates:rollback-notice"));
}

#[gpui::test]
fn apply_when_idle_asks_for_the_idle_variant(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (_root, vcx) = open_page(cx);
    push(vcx, &store, &fake, UpdateStatus { staged: Some(release("0.2.0")), phase: UpdatePhase::Staged, ..status() });
    click(vcx, "updates:apply-idle");
    assert!(fake.saw(&Request::UpdateApply { when: ApplyWhen::WhenIdle }));
}

#[gpui::test]
fn progress_shows_while_downloading_and_can_be_cancelled(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (_root, vcx) = open_page(cx);
    assert!(!shown(vcx, "updates:progress"));
    push(vcx, &store, &fake, UpdateStatus { available: Some(release("0.2.0")), phase: UpdatePhase::Downloading { done: 10 << 20, total: 40 << 20 }, ..status() });
    assert!(shown(vcx, "updates:progress"), "the page follows the daemon's progress events");
    assert!(shown(vcx, "updates:cancel"));
    assert!(!shown(vcx, "updates:download") && !shown(vcx, "updates:apply"));
    push(vcx, &store, &fake, UpdateStatus { available: Some(release("0.2.0")), phase: UpdatePhase::Downloading { done: 30 << 20, total: 40 << 20 }, ..status() });
    assert!(shown(vcx, "updates:progress"));
    click(vcx, "updates:cancel");
    assert!(fake.saw(&Request::UpdateCancel));
    // A total of zero (unknown) and a done beyond the total do not break the bar.
    push(vcx, &store, &fake, UpdateStatus { available: Some(release("0.2.0")), phase: UpdatePhase::Downloading { done: 5, total: 0 }, ..status() });
    assert!(shown(vcx, "updates:progress"));
    push(vcx, &store, &fake, UpdateStatus { available: Some(release("0.2.0")), phase: UpdatePhase::Downloading { done: 50, total: 10 }, ..status() });
    assert!(shown(vcx, "updates:progress"));
}

#[gpui::test]
fn a_failure_is_shown_and_the_controls_come_back(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (_root, vcx) = open_page(cx);
    push(vcx, &store, &fake, UpdateStatus { phase: UpdatePhase::Failed { message: "the signature did not verify".into() }, available: Some(release("0.2.0")), ..status() });
    assert!(shown(vcx, "updates:check") && shown(vcx, "updates:download"), "after a failure it can be tried again");
    push(vcx, &store, &fake, UpdateStatus { last_error: Some("feed unreachable".into()), ..status() });
    assert!(shown(vcx, "updates:last-error"));
}

#[gpui::test]
fn without_a_feed_the_check_does_nothing_and_says_why(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    // (Opening the page refreshes the status from the daemon, so the news comes after.)
    let (_root, vcx) = open_page(cx);
    push(vcx, &store, &fake, UpdateStatus { feed_configured: false, ..status() });
    assert!(shown(vcx, "updates:check"), "visible, but disabled");
    click(vcx, "updates:check");
    assert!(!fake.saw(&Request::UpdateCheck), "a disabled button sends nothing");
}

#[gpui::test]
fn a_refused_check_is_shown_next_to_the_controls(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    // The status says there is a feed, but the daemon refuses (the setting was emptied meanwhile).
    store.update(cx, |s, cx| s.set_setting("updates.url".into(), serde_json::json!(""), cx)).detach();
    cx.run_until_parked();
    let (_root, vcx) = open_page(cx);
    // mlcd says there is a feed (as it did a moment ago) while the setting is already empty.
    push(vcx, &store, &fake, status());
    assert!(shown(vcx, "updates:check"));
    click(vcx, "updates:check");
    // The mock answers `Unavailable: no update feed is configured`; the quiet check returns it to the page.
    for _ in 0..200 {
        if shown(vcx, "updates:error") {
            break;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    assert!(shown(vcx, "updates:error"), "the refusal is on the page, not only a toast");
}

#[gpui::test]
fn a_daemon_without_the_update_service_gets_a_page_that_says_so(cx: &mut TestAppContext) {
    let fake = Fake::new(Some(daemon(1, 1, &[caps::MANAGE_V1, caps::CHANNEL_ICONS, caps::BUILD_INFO, caps::QUIESCE])));
    init(cx, &fake);
    assert_eq!(fake.count(|r| *r == Request::UpdateStatus), 0, "no service, no question");
    let (_root, vcx) = open_page(cx);
    assert_eq!(fake.count(|r| *r == Request::UpdateStatus), 0);
    assert!(shown(vcx, "settings-page:updates") && shown(vcx, "updates:headline"));
    click(vcx, "updates:check");
    assert!(!fake.saw(&Request::UpdateCheck));
    // The compatibility banner already told what is missing.
    assert!(shown(vcx, "compat-banner"));
}

#[gpui::test]
fn huge_release_notes_do_not_break_the_page(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (_root, vcx) = open_page(cx);
    let mut r = release("0.2.0");
    r.notes = format!("# Notes\n\n{}", "é ".repeat(200_000));
    push(vcx, &store, &fake, UpdateStatus { available: Some(r), ..status() });
    assert!(shown(vcx, "updates:notes"));
    // A release without notes says so instead of showing an empty box.
    let mut r = release("0.2.0");
    r.notes = String::new();
    push(vcx, &store, &fake, UpdateStatus { available: Some(r), ..status() });
    assert!(shown(vcx, "updates:notes"));
}

#[gpui::test]
fn the_page_reports_sub_zeros_rollback_and_ui_fallback(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (_root, vcx) = open_page(cx);
    assert!(!shown(vcx, "updates:fallback-notice"));
    fake.emit(Event::Subzero(SzEvent::UiFellBack { from: "mine".into(), to: "default".into(), reason: "too old for the release".into() }));
    pump(vcx, &store, |s| s.subzero.ui_fallback.is_some());
    assert!(shown(vcx, "updates:fallback-notice"));
    click(vcx, "updates:fallback-notice-dismiss");
    assert!(!shown(vcx, "updates:fallback-notice"));
    assert!(store.read_with(vcx, |s, _| s.subzero.ui_fallback.is_none()));
}

// ───────────────────────────── the keyboard ─────────────────────────────

const BUTTONS: [&str; 5] = ["updates:check", "updates:apply", "updates:apply-idle", "updates:rollback", "updates:restart-mlcd"];

/// Every button of the page is a Tab stop, and Enter on one does what a click does.
#[gpui::test]
fn every_button_is_reachable_with_tab_and_works_with_enter(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    // A staged release and a stale daemon: the page shows every button.
    fake.emit(Event::Subzero(SzEvent::DaemonStale { name: "mlcd".into(), running_since_ms: 1, binary_mtime_ms: 2 }));
    pump(cx, &store, |s| s.daemon_is_stale());
    // A previous release, so that Roll back is enabled: walk the mock through a whole update first.
    store.update(cx, |s, cx| s.update_check(cx)).detach();
    pump(cx, &store, |s| s.update.available.is_some() && s.update.phase == UpdatePhase::Idle);
    store.update(cx, |s, cx| s.update_download(cx)).detach();
    pump(cx, &store, |s| s.update.staged.is_some() && s.update.phase == UpdatePhase::Staged);
    store.update(cx, |s, cx| s.update_apply(ApplyWhen::Now, cx)).detach();
    pump(cx, &store, |s| matches!(s.update.last_outcome, Some(UpdateOutcome::Applied { .. })) && s.update.phase == UpdatePhase::Idle);
    pump(cx, &store, |s| s.subzero.previous_release().is_some());
    let (_root, vcx) = open_page(cx);
    push(vcx, &store, &fake, UpdateStatus { staged: Some(release("0.3.0")), phase: UpdatePhase::Staged, ..status() });
    for b in BUTTONS {
        assert!(shown(vcx, b), "{b} is on the page");
    }

    // The Tab cycle of the dialog.
    let mut cycle: Vec<FocusHandle> = Vec::new();
    for _ in 0..80 {
        vcx.simulate_keystrokes("tab");
        let Some(now) = focused(vcx) else { continue };
        if cycle.contains(&now) {
            break;
        }
        cycle.push(now);
    }
    assert!(cycle.len() >= BUTTONS.len(), "Tab visits the page's controls, saw {} stops", cycle.len());

    for b in BUTTONS {
        let at = reveal(vcx, b);
        vcx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        let handle = focused(vcx).unwrap_or_else(|| panic!("{b} takes focus"));
        assert!(cycle.contains(&handle), "{b} is not in the Tab order");
    }

    // Enter on the focused Check now button asks the feed.
    assert!(shown(vcx, "settings-page:updates"), "the dialog is still open");
    assert!(shown(vcx, "updates:check"), "Check now is still there");
    let at = reveal(vcx, "updates:check");
    vcx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    vcx.run_until_parked();
    let before = fake.count(|r| *r == Request::UpdateCheck);
    // A key press is a down and an up; the element turns the pair into a click.
    vcx.simulate_keystrokes("enter");
    vcx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").unwrap() });
    pump(vcx, &store, |_| fake.count(|r| *r == Request::UpdateCheck) > before);
    pump(vcx, &store, |s| s.update.phase != UpdatePhase::Checking);
}

/// How many stops one trip around the dialog has.
fn tab_stops(vcx: &mut VisualTestContext) -> usize {
    let mut cycle: Vec<FocusHandle> = Vec::new();
    for _ in 0..80 {
        vcx.simulate_keystrokes("tab");
        let Some(now) = focused(vcx) else { continue };
        if cycle.contains(&now) {
            break;
        }
        cycle.push(now);
    }
    cycle.len()
}

/// A disabled button is not a Tab stop (and clicking it does nothing, see the feed test).
#[gpui::test]
fn disabled_buttons_are_not_tab_stops(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (_root, vcx) = open_page(cx);
    push(vcx, &store, &fake, UpdateStatus { feed_configured: false, ..status() });
    let without_feed = tab_stops(vcx);
    push(vcx, &store, &fake, status());
    let with_feed = tab_stops(vcx);
    assert_eq!(with_feed, without_feed + 1, "Check now joins the Tab order once it can work");
}

// ───────────────────────────── `malachite --mock` ─────────────────────────────

/// The desktop preview (`malachite --mock`) runs the showcase seed: the page and its fake release work there too.
#[gpui::test]
fn the_showcase_mock_has_a_working_updates_page(cx: &mut TestAppContext) {
    test_home();
    cx.executor().allow_parking();
    // `mock_source` without its workflow playing: a thread of its own is none of the test scheduler's.
    let source = Arc::new(mlc_ui_state::MockSource::showcase());
    let store = cx.update(|cx| mlc_ui_app::init(source, cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.daemon_build.is_some() && s.update.feed_configured);
    let (_root, vcx) = open_page(cx);
    assert!(!shown(vcx, "compat-banner"), "the mock is a complete daemon");
    click(vcx, "updates:check");
    pump(vcx, &store, |s| s.update.available.is_some() && s.update.phase == UpdatePhase::Idle);
    assert!(shown(vcx, "updates:download") && shown(vcx, "updates:notes"));
}

// ───────────────────────────── regressions of the integration review ─────────────────────────────

/// A daemon that has the update service but lacks `channel-icons`: the banner offers "Restart mlcd" and so does
/// the page.
fn degraded_daemon() -> Arc<Fake> {
    Fake::new(Some(daemon(1, 1, &[caps::MANAGE_V1, caps::UPDATES_V1, caps::BUILD_INFO, caps::QUIESCE])))
}

fn applying() -> UpdateStatus { UpdateStatus { staged: Some(release("0.2.0")), phase: UpdatePhase::Applying, ..status() } }

/// While sub-zero switches releases it restarts mlcd itself and health-checks the new one (§7 steps 4 and 5).
/// A second restart from the page races that and can fail the health check (a spurious rollback).
#[gpui::test]
fn the_page_does_not_offer_a_daemon_restart_while_a_release_is_being_applied(cx: &mut TestAppContext) {
    let fake = degraded_daemon();
    let store = init(cx, &fake);
    let (root, vcx) = open_page(cx);
    // Control: at rest the very same click sends the restart (so the click below does reach the button).
    push(vcx, &store, &fake, UpdateStatus { staged: Some(release("0.2.0")), phase: UpdatePhase::Staged, ..status() });
    let at = reveal(vcx, "updates:restart-mlcd");
    vcx.simulate_click(at, Modifiers::none());
    vcx.run_until_parked();
    assert!(fake.saw(&restart_mlcd()), "control: the restart button works at rest");
    fake.seen.lock().unwrap().clear();
    pump(vcx, &store, |_| true);

    push(vcx, &store, &fake, applying());
    assert!(root.read_with(vcx, |r, _| r.is_settings_open()));
    let at = reveal(vcx, "updates:restart-mlcd");
    vcx.simulate_click(at, Modifiers::none());
    vcx.run_until_parked();
    assert!(root.read_with(vcx, |r, _| r.is_settings_open()), "the click landed on the page, not on the backdrop");
    assert!(
        !fake.saw(&restart_mlcd()),
        "`Restart mlcd` went to sub-zero in the middle of an activation (phase Applying); the buttons that would race it are disabled, this one is not"
    );
}

#[gpui::test]
fn the_banner_does_not_restart_mlcd_while_a_release_is_being_applied(cx: &mut TestAppContext) {
    let fake = degraded_daemon();
    let store = init(cx, &fake);
    let (_root, vcx) = open_root(cx);
    push(vcx, &store, &fake, applying());
    assert!(shown(vcx, "compat-banner:action"));
    click(vcx, "compat-banner:action");
    assert!(!fake.saw(&restart_mlcd()), "the banner's Restart mlcd raced the activation that is restarting mlcd");
}

/// The protocol says `SzRequest::RestartUi` is "what the compatibility banner's Relaunch uses": it re-runs the
/// custom-versus-default policy and records no acceptance of a build. `ApplyUiBuild` (what the banner sends) pins
/// the build it names against the release policy, which is what `RestartUi` was added to avoid.
#[gpui::test]
fn the_relaunch_button_restarts_the_ui_through_restart_ui(cx: &mut TestAppContext) {
    let fake = Fake::new(Some(daemon(1, 99, caps::DAEMON)));
    init(cx, &fake);
    let (_root, vcx) = open_root(cx);
    assert!(shown(vcx, "compat-banner:action"));
    click(vcx, "compat-banner:action");
    let sent: Vec<Request> = fake.seen.lock().unwrap().iter().filter(|r| matches!(r, Request::Subzero { .. })).cloned().collect();
    assert!(
        sent.contains(&Request::Subzero { request: SzRequest::RestartUi }),
        "the banner did not send RestartUi; sub-zero saw {sent:?}"
    );
}

/// `installed_mode` is false for a developer's build: mlcd refuses `UpdateCheck` there ("this mlcd runs from a
/// development build ..."). The page enables Check now (it never reads `installed_mode`), so the first thing a
/// developer who sets `updates.url` sees is an error.
#[gpui::test]
fn check_now_is_not_offered_to_a_dev_build(cx: &mut TestAppContext) {
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (_root, vcx) = open_page(cx);
    push(vcx, &store, &fake, UpdateStatus { installed_mode: false, feed_configured: true, trusted_keys: 1, ..Default::default() });
    click(vcx, "updates:check");
    assert!(
        !fake.saw(&Request::UpdateCheck),
        "Check now sent a request that a dev-mode mlcd always refuses (spec §4.2: remote updates are not applied to a dev setup)"
    );
}

fn press(cx: &mut VisualTestContext, selector: &str) {
    let at = reveal(cx, selector);
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
}

fn rel(id: &str, status: subzero_release::ReleaseStatus, active: bool, previous: bool, installed_ms: u64) -> subzero_release::ReleaseInfo {
    subzero_release::ReleaseInfo {
        id: id.into(),
        version: id.split('+').next().unwrap().into(),
        commit: "c".into(),
        channel: "stable".into(),
        status,
        active,
        previous,
        installed_ms,
        ..Default::default()
    }
}

mod subzero_release {
    pub use mlc_protocol::subzero::{ReleaseInfo, ReleaseStatus};
}

/// After every rollback (by hand or automatic) sub-zero's `previous` link names the release that was just left,
/// which is marked `Bad`, and sub-zero refuses to go back to a `Bad` release ("will not go back to it"). The
/// page keeps offering "Go back to <that release>"; the only thing that button can do is fail (and leave mlcd's
/// status in `Failed`).
#[gpui::test]
fn roll_back_is_not_offered_when_the_previous_release_is_marked_bad(cx: &mut TestAppContext) {
    use subzero_release::ReleaseStatus::{Bad, Good};
    let fake = Fake::fitting();
    let store = init(cx, &fake);
    let (_root, vcx) = open_page(cx);
    push(vcx, &store, &fake, status());
    fake.emit(Event::Subzero(SzEvent::ReleaseChanged(rel("0.3.0+aaa", Good, true, false, 30))));
    fake.emit(Event::Subzero(SzEvent::ReleaseChanged(rel("0.2.0+bbb", Good, false, true, 20))));
    pump(vcx, &store, |s| s.subzero.previous_release().is_some_and(|p| p.id == "0.2.0+bbb"));

    // Control: a healthy previous release can be gone back to (the page asks first).
    press(vcx, "updates:rollback");
    assert!(shown(vcx, "updates:rollback-yes"), "control: the question is asked for a good previous release");
    press(vcx, "updates:rollback-no");
    assert!(!shown(vcx, "updates:rollback-yes"));

    // The release that was left after a rollback: `previous`, and `Bad`.
    fake.emit(Event::Subzero(SzEvent::ReleaseChanged(rel("0.2.0+bbb", Bad, false, true, 20))));
    pump(vcx, &store, |s| s.subzero.previous_release().is_some_and(|p| p.status == Bad));
    press(vcx, "updates:rollback");
    assert!(
        !shown(vcx, "updates:rollback-yes"),
        "the page asks \"Roll back now?\" for a release that sub-zero marked Bad and will refuse"
    );
}
