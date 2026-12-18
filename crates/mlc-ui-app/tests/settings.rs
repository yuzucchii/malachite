//! Headless GPUI tests of the settings dialog on the real `init` +
//! `MalachiteRoot`: every page opens, sign-in (browser on the daemon,
//! simulated on the mock), API keys, the default provider and favorite
//! models persist, appearance controls, and the mock-only (G6) parts stay
//! off a non-mock source. "The daemon" is a recorder around the mock that
//! reports itself as `daemon` and answers `Login` with a URL (a recorder
//! named `mock` stands for the mock where its delayed sign-in thread would
//! upset the deterministic scheduler).

use std::future::Future as _;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use gpui::{Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px};
use mlc_protocol::{AuthState, ProviderId, Request, Response};
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_state::{
    AppStore, BoxFuture, ConnectionState, DataSource, FAVORITE_MODELS_SETTING, MockOptions, MockSource, PREFERRED_PROVIDER_SETTING,
    SourceEvent,
};
use serde_json::{Value, json};

const LOGIN_URL: &str = "https://auth.example.test/login?provider=openai";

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
        let dir = tmp.join(format!("mlc-ui-app-settings-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

/// The mock's data under another name (`daemon`: a non-mock source), with an
/// immediate sign-in URL for OpenAI. Records every request.
struct Recorder {
    mock: MockSource,
    name: &'static str,
    seen: Mutex<Vec<Request>>,
}

impl Recorder {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Recorder { mock: mock(), name, seen: Mutex::new(Vec::new()) })
    }
    fn saw(&self, request: &Request) -> bool {
        self.seen.lock().unwrap().contains(request)
    }
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        match request {
            Request::Login { provider: ProviderId::OpenAi } => Box::pin(std::future::ready(Ok(Response::AuthUrl { url: LOGIN_URL.into() }))),
            other => self.mock.call(other),
        }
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
}

fn mock() -> MockSource {
    MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 })
}

fn init(cx: &mut TestAppContext, source: Arc<dyn DataSource>) -> Entity<AppStore> {
    test_home();
    let store = cx.update(|cx| mlc_ui_app::init(source, cx));
    pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty() && !s.auth.is_empty() && !s.models.is_empty());
    store
}

fn init_daemon(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Recorder>) {
    let daemon = Recorder::new("daemon");
    (init(cx, daemon.clone()), daemon)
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

fn open(cx: &mut TestAppContext, page: SettingsPage) -> (Entity<MalachiteRoot>, &mut VisualTestContext) {
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    root.update_in(vcx, |r, w, cx| r.open_settings(page, w, cx));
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

/// Scroll the settings page under `selector` (positive `dy` goes back up).
fn scroll(cx: &mut VisualTestContext, selector: &str, dy: f32) {
    cx.run_until_parked();
    let b = cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str())).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_event(ScrollEvent { position: b.center(), delta: ScrollDelta::Pixels(point(px(0.), px(dy))), ..Default::default() });
    cx.run_until_parked();
}

fn get_setting(cx: &mut VisualTestContext, key: &str) -> Option<Value> {
    let task = cx.update(|_, cx| AppStore::global(cx).update(cx, |s, cx| s.get_setting(key.into(), cx)));
    cx.run_until_parked();
    let mut task = std::pin::pin!(task);
    match task.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())) {
        std::task::Poll::Ready(r) => r.expect("get_setting"),
        std::task::Poll::Pending => panic!("get_setting did not finish"),
    }
}

#[gpui::test]
fn every_page_opens_from_its_shortcut(cx: &mut TestAppContext) {
    init(cx, Arc::new(mock()));
    let (root, vcx) = open(cx, SettingsPage::Usage);
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Usage));
    assert!(shown(vcx, "settings-page:usage"));
    for (keys, page, selector) in [
        ("secondary-2", SettingsPage::Providers, "settings-page:providers"),
        ("secondary-3", SettingsPage::Layout, "settings-page:layout"),
        ("secondary-1", SettingsPage::Usage, "settings-page:usage"),
    ] {
        vcx.simulate_keystrokes(keys);
        vcx.run_until_parked();
        assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(page), "{keys}");
        assert!(shown(vcx, selector), "{selector}");
    }
    // Menus and the gear switch the page of the open dialog.
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Providers, w, cx));
    assert!(shown(vcx, "settings-page:providers") && !shown(vcx, "settings-page:usage"));
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!root.read_with(vcx, |r, _| r.is_settings_open()));
    assert!(!shown(vcx, "settings-page:providers"));
}

#[gpui::test]
fn daemon_sign_in_opens_the_browser(cx: &mut TestAppContext) {
    let (store, daemon) = init_daemon(cx);
    let (root, vcx) = open(cx, SettingsPage::Providers);
    daemon.seen.lock().unwrap().clear();
    click(vcx, "settings:sign-in:openai");
    assert_eq!(vcx.opened_url().as_deref(), Some(LOGIN_URL));
    assert!(daemon.saw(&Request::Login { provider: ProviderId::OpenAi }));
    assert!(root.read_with(vcx, |r, _| r.is_settings_open()), "the dialog stays open while the browser signs in");
    // Signed-in providers sign out; delegated Claude Code has neither.
    assert!(shown(vcx, "settings:sign-out:custom:mock"));
    assert!(!shown(vcx, "settings:sign-in:claude-code") && !shown(vcx, "settings:sign-out:claude-code"));
    assert!(store.read_with(vcx, |s, _| s.auth_for(&ProviderId::OpenAi).is_some_and(|a| a.state == AuthState::SignedOut)));
}

#[gpui::test]
fn daemon_api_key_signs_in_providers_without_a_browser_sign_in(cx: &mut TestAppContext) {
    let (store, daemon) = init_daemon(cx);
    let (_root, vcx) = open(cx, SettingsPage::Providers);
    assert!(!shown(vcx, "settings:sign-in:xai"), "xAI has no browser sign-in");
    click(vcx, "settings:api-key:xai");
    assert!(shown(vcx, "settings:save"));
    // Escape cancels the form first, then closes the dialog.
    vcx.simulate_keystrokes("escape");
    assert!(!shown(vcx, "settings:save") && shown(vcx, "settings-page:providers"));

    click(vcx, "settings:api-key:xai");
    vcx.simulate_input("xai-test-key");
    vcx.simulate_keystrokes("enter");
    pump(vcx, &store, |s| s.auth_for(&ProviderId::Xai).is_some_and(|a| matches!(a.state, AuthState::SignedIn { .. })));
    assert!(daemon.saw(&Request::SetApiKey { provider: ProviderId::Xai, key: "xai-test-key".into() }));
    assert!(!shown(vcx, "settings:save"), "the form closes once the key is stored");
    assert!(shown(vcx, "settings:sign-out:xai"));
    // The new account reaches the store's model accounts (chat picker).
    let accounts = store.read_with(vcx, |s, _| s.prefs.model_accounts.iter().map(|a| a.provider.clone()).collect::<Vec<_>>());
    assert!(accounts.contains(&ProviderId::Xai), "{accounts:?}");

    click(vcx, "settings:sign-out:xai");
    assert!(daemon.saw(&Request::Logout { provider: ProviderId::Xai }));
    pump(vcx, &store, |s| s.auth_for(&ProviderId::Xai).is_some_and(|a| a.state == AuthState::SignedOut));
    assert!(shown(vcx, "settings:api-key:xai"));
}

#[gpui::test]
fn mock_sign_in_is_simulated(cx: &mut TestAppContext) {
    let mock = Recorder::new("mock");
    init(cx, mock.clone());
    let (_root, vcx) = open(cx, SettingsPage::Providers);
    click(vcx, "settings:sign-in:openai");
    assert!(mock.saw(&Request::Login { provider: ProviderId::OpenAi }));
    assert_eq!(vcx.opened_url(), None, "the preview does not open a browser");
}

#[gpui::test]
fn default_provider_and_favorites_persist(cx: &mut TestAppContext) {
    let (store, _daemon) = init_daemon(cx);
    let (_root, vcx) = open(cx, SettingsPage::Providers);
    click(vcx, "settings:default:openai");
    assert_eq!(store.read_with(vcx, |s, _| s.prefs.preferred_provider.clone()), Some(ProviderId::OpenAi));
    assert_eq!(get_setting(vcx, PREFERRED_PROVIDER_SETTING), Some(json!(ProviderId::OpenAi)));

    let model = store.read_with(vcx, |s, _| s.models.iter().find(|m| m.provider == ProviderId::OpenAi).unwrap().id.clone());
    click(vcx, &format!("settings:favorite:{model}"));
    assert_eq!(store.read_with(vcx, |s, _| s.prefs.favorite_models.clone()), vec![model.clone()]);
    assert_eq!(get_setting(vcx, FAVORITE_MODELS_SETTING), Some(json!([model])));
    click(vcx, &format!("settings:favorite:{model}"));
    assert!(store.read_with(vcx, |s, _| s.prefs.favorite_models.is_empty()));
}

#[gpui::test]
fn mock_only_items_stay_off_the_daemon(cx: &mut TestAppContext) {
    let (store, _daemon) = init_daemon(cx);
    let (root, vcx) = open(cx, SettingsPage::Providers);
    for selector in ["settings:add-plan:openai", "settings:add-plan:claude-code", "settings:follow-chat", "settings:quota:0"] {
        assert!(!shown(vcx, selector), "{selector} is mock-only");
    }
    assert!(shown(vcx, "settings:default:openai"));
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    assert!(shown(vcx, "settings-page:usage"));
    for selector in ["settings:metric:cost", "settings:metric:limits"] {
        assert!(!shown(vcx, selector), "{selector} is mock-only");
    }
    assert!(shown(vcx, "settings:subscription-cost"), "Claude Code is marked as a subscription");
    // Model accounts come from the auth state, one per signed-in or delegated provider.
    let accounts = store.read_with(vcx, |s, _| s.prefs.model_accounts.iter().map(|a| (a.provider.clone(), a.label.clone())).collect::<Vec<_>>());
    assert_eq!(accounts, [(ProviderId::ClaudeCode, "claude CLI login".to_string()), (ProviderId::Custom("mock".into()), "demo".to_string())]);
}

#[gpui::test]
fn mock_shows_the_preview(cx: &mut TestAppContext) {
    let store = init(cx, Arc::new(mock()));
    let (root, vcx) = open(cx, SettingsPage::Providers);
    for selector in ["settings:add-plan:openai", "settings:follow-chat", "settings:quota:0"] {
        assert!(shown(vcx, selector), "{selector}");
    }
    assert_eq!(store.read_with(vcx, |s, _| s.prefs.model_accounts.len()), 5, "the demo subscriptions");
    // Adding a subscription reaches the store's model accounts.
    click(vcx, "settings:add-plan:openai");
    vcx.simulate_input("Team");
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    let labels = store.read_with(vcx, |s, _| s.prefs.model_accounts.iter().map(|a| a.label.clone()).collect::<Vec<_>>());
    assert!(labels.contains(&"Team".to_string()), "{labels:?}");
    assert!(!shown(vcx, "settings:save"));

    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    assert!(shown(vcx, "settings:metric:cost") && !shown(vcx, "settings:subscription-cost"));
    click(vcx, "settings:metric:cost");
    assert!(shown(vcx, "settings-page:usage"));
}

#[gpui::test]
fn appearance_controls_apply_and_keep_the_dialog_open(cx: &mut TestAppContext) {
    init(cx, Arc::new(mock()));
    let (root, vcx) = open(cx, SettingsPage::Layout);
    click(vcx, "settings:zoom-in");
    assert_eq!(root.read_with(vcx, |r, _| r.appearance().zoom), 1);
    click(vcx, "settings:zoom-out");
    assert_eq!(root.read_with(vcx, |r, _| r.appearance().zoom), 0);
    let before = root.read_with(vcx, |r, _| r.appearance().contrast);
    click(vcx, "settings:switch:contrast");
    assert_eq!(root.read_with(vcx, |r, _| r.appearance().contrast), !before);
    assert!(root.read_with(vcx, |r, _| r.is_settings_open()));

    scroll(vcx, "settings-page:layout", -2000.);
    click(vcx, "settings:licenses");
    assert!(shown(vcx, "settings:license-texts"));

    // Layout commands close the dialog.
    scroll(vcx, "settings-page:layout", 4000.);
    click(vcx, "settings:layout:0");
    assert!(!root.read_with(vcx, |r, _| r.is_settings_open()));
}
