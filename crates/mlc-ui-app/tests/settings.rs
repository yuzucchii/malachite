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
use mlc_ui_theme::ActiveTheme as _;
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

/// Scroll the settings page until `selector` is well inside it.
fn bring(cx: &mut VisualTestContext, page: &str, selector: &str) {
    scroll(cx, page, 9000.);
    for _ in 0..60 {
        let view = cx.debug_bounds(Box::leak(page.to_string().into_boxed_str())).unwrap_or_else(|| panic!("`{page}` not rendered"));
        let row = cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str()));
        if row.is_some_and(|b| b.top() > view.top() && b.bottom() + px(20.) < view.bottom()) {
            return;
        }
        scroll(cx, page, -80.);
    }
    panic!("`{selector}` is not on the page");
}

/// Open the row of a connected provider.
fn open_provider(cx: &mut VisualTestContext, id: &ProviderId) {
    let row = format!("keys:row:{id}");
    bring(cx, "keys:list", &row);
    click(cx, &row);
}

/// Choose `id` in one of the dropdowns of the Providers page (`add`, `default`, `favorite`), found by typing `text`.
fn pick(cx: &mut VisualTestContext, dropdown: &str, text: &str, id: &str) {
    if dropdown != "add" {
        bring(cx, "keys:list", &format!("providers:{dropdown}"));
    }
    click(cx, &format!("providers:{dropdown}"));
    cx.simulate_input(text);
    click(cx, &format!("providers:{dropdown}:{id}"));
    assert!(!shown(cx, "providers:list"), "choosing closes the dropdown");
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
        ("secondary-7", SettingsPage::Layout, "settings-page:layout"),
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

/// Chat's "Open Settings" next to a fix names the page ("Models", "Providers", "Agents"): Settings opens there, also for
/// the names a page had before, and on its first page for a name it does not have.
#[gpui::test]
fn a_fix_opens_settings_on_the_page_it_names(cx: &mut TestAppContext) {
    init(cx, Arc::new(mock()));
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    for (named, page) in [
        ("Models", SettingsPage::Models),
        ("Keys", SettingsPage::Providers),
        ("agents", SettingsPage::Agents),
        ("API keys", SettingsPage::Providers),
        ("API keys & search", SettingsPage::Providers),
        ("Providers & subscriptions", SettingsPage::Providers),
        ("About", SettingsPage::About),
        ("Nowhere", SettingsPage::Usage),
    ] {
        vcx.update(|w, cx| mlc_ui_state::show_menu(mlc_ui_state::Surface::Settings(named.into()), point(px(10.), px(10.)), w, cx));
        vcx.run_until_parked();
        assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(page), "{named}");
    }
}

#[gpui::test]
fn daemon_sign_in_opens_the_browser(cx: &mut TestAppContext) {
    let (store, daemon) = init_daemon(cx);
    let (root, vcx) = open(cx, SettingsPage::Providers);
    daemon.seen.lock().unwrap().clear();
    assert!(!shown(vcx, "keys:row:openai"), "nobody is signed in to ChatGPT");
    pick(vcx, "add", "openai", "openai");
    click(vcx, "settings:sign-in:openai");
    assert_eq!(vcx.opened_url().as_deref(), Some(LOGIN_URL));
    assert!(daemon.saw(&Request::Login { provider: ProviderId::OpenAi }));
    assert!(root.read_with(vcx, |r, _| r.is_settings_open()), "the dialog stays open while the browser signs in");
    // Signed-in providers sign out; delegated Claude Code has neither.
    open_provider(vcx, &ProviderId::ClaudeCode);
    assert!(!shown(vcx, "settings:sign-in:claude-code") && !shown(vcx, "settings:sign-out:claude-code"));
    assert!(store.read_with(vcx, |s, _| s.auth_for(&ProviderId::OpenAi).is_some_and(|a| a.state == AuthState::SignedOut)));
}

#[gpui::test]
fn api_key_providers_have_a_key_field_and_no_sign_in(cx: &mut TestAppContext) {
    let (_store, _daemon) = init_daemon(cx);
    let (_root, vcx) = open(cx, SettingsPage::Providers);
    let xai = ProviderId::Xai.to_string();
    if shown(vcx, &format!("keys:row:{xai}")) {
        open_provider(vcx, &ProviderId::Xai);
    } else {
        pick(vcx, "add", "xai", &xai);
    }
    assert!(shown(vcx, &format!("keys:key-input:{xai}")));
    assert!(!shown(vcx, &format!("settings:sign-in:{xai}")), "xAI has no browser sign-in");
    assert!(!shown(vcx, &format!("settings:sign-out:{xai}")));
}

#[gpui::test]
fn mock_sign_in_is_simulated(cx: &mut TestAppContext) {
    let mock = Recorder::new("mock");
    init(cx, mock.clone());
    let (_root, vcx) = open(cx, SettingsPage::Providers);
    open_provider(vcx, &ProviderId::OpenAi);
    click(vcx, "settings:sign-in:openai");
    assert!(mock.saw(&Request::Login { provider: ProviderId::OpenAi }));
    assert_eq!(vcx.opened_url(), None, "the preview does not open a browser");
}

#[gpui::test]
fn default_provider_and_favorites_persist(cx: &mut TestAppContext) {
    let (store, _daemon) = init_daemon(cx);
    let (_root, vcx) = open(cx, SettingsPage::Providers);
    let or = ProviderId::OpenRouter;
    pick(vcx, "default", "openrouter", &or.to_string());
    assert_eq!(store.read_with(vcx, |s, _| s.prefs.preferred_provider.clone()), Some(or.clone()));
    assert_eq!(get_setting(vcx, PREFERRED_PROVIDER_SETTING), Some(json!(or)));
    scroll(vcx, "keys:list", 9000.);
    assert!(shown(vcx, &format!("providers:is-default:{or}")), "its row says so");

    let model = store.read_with(vcx, |s, _| s.models.iter().find(|m| m.provider == ProviderId::OpenAi).unwrap().id.clone());
    assert!(!shown(vcx, &format!("settings:favorite:{model}")), "no chip before it is chosen");
    pick(vcx, "favorite", &model, &model);
    assert_eq!(store.read_with(vcx, |s, _| s.prefs.favorite_models.clone()), vec![model.clone()]);
    assert_eq!(get_setting(vcx, FAVORITE_MODELS_SETTING), Some(json!([model])));
    bring(vcx, "keys:list", &format!("settings:favorite:{model}"));
    click(vcx, &format!("settings:favorite:{model}"));
    assert!(store.read_with(vcx, |s, _| s.prefs.favorite_models.is_empty()));
}

#[gpui::test]
fn mock_only_items_stay_off_the_daemon(cx: &mut TestAppContext) {
    let (store, _daemon) = init_daemon(cx);
    let (root, vcx) = open(cx, SettingsPage::Providers);
    open_provider(vcx, &ProviderId::ClaudeCode);
    for selector in ["settings:add-plan:openai", "settings:add-plan:claude-code", "settings:follow-chat", "settings:quota:0"] {
        assert!(!shown(vcx, selector), "{selector} is mock-only");
    }
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    assert!(shown(vcx, "settings-page:usage"));
    for selector in ["settings:metric:cost", "settings:metric:limits"] {
        assert!(!shown(vcx, selector), "{selector} is mock-only");
    }
    assert!(shown(vcx, "settings:subscription-cost"), "Claude Code is marked as a subscription");
    // Model accounts come from the auth state, one per signed-in or delegated provider.
    let accounts = store.read_with(vcx, |s, _| s.prefs.model_accounts.iter().map(|a| (a.provider.clone(), a.label.clone())).collect::<Vec<_>>());
    assert_eq!(accounts, [(ProviderId::ClaudeCode, "claude CLI login".to_string())], "and none for the test provider");
}

#[gpui::test]
fn mock_shows_the_preview(cx: &mut TestAppContext) {
    let store = init(cx, Arc::new(mock()));
    let (root, vcx) = open(cx, SettingsPage::Providers);
    open_provider(vcx, &ProviderId::OpenAi);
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
    let pick = |vcx: &mut VisualTestContext, selector: &str| {
        bring(vcx, "settings-page:layout", selector);
        click(vcx, selector);
        root.read_with(vcx, |r, _| r.appearance())
    };
    assert!(pick(vcx, "settings:theme:light").light);
    assert_eq!(vcx.update(|_, cx| cx.theme().appearance), mlc_ui_theme::Appearance::Light);
    assert!(!pick(vcx, "settings:theme:dark").light);
    assert_eq!(pick(vcx, "settings:accent:teal").accent, mlc_ui_theme::Accent::Teal);
    let teal = mlc_ui_theme::Accent::Teal.color(mlc_ui_theme::Appearance::Dark);
    assert_eq!(vcx.update(|_, cx| cx.theme().colors.accent), teal, "the theme has the chosen accent");
    pick(vcx, "settings:accent:blue");
    assert_eq!(pick(vcx, "settings:reading-width:wide").width, mlc_ui_theme::ReadingWidth::Wide);
    pick(vcx, "settings:reading-width:normal");
    bring(vcx, "settings-page:layout", "settings:switch:contrast");
    let before = root.read_with(vcx, |r, _| r.appearance().contrast);
    click(vcx, "settings:switch:contrast");
    assert_eq!(root.read_with(vcx, |r, _| r.appearance().contrast), !before);
    assert!(root.read_with(vcx, |r, _| r.is_settings_open()));

    // Layout commands close the dialog.
    bring(vcx, "settings-page:layout", "settings:layout:0");
    click(vcx, "settings:layout:0");
    assert!(!root.read_with(vcx, |r, _| r.is_settings_open()));
}

/// About is the last page. What it copies for a bug report names versions and the kind of computer, nothing else.
#[gpui::test]
fn about_opens_from_its_tab_and_copies_details_without_secrets(cx: &mut TestAppContext) {
    let (store, _daemon) = init_daemon(cx);
    let (root, vcx) = open(cx, SettingsPage::Updates);
    assert!(!shown(vcx, "about:copy"), "Updates and About are two pages");
    click(vcx, "settings-tab:about");
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::About));
    assert!(shown(vcx, "settings-page:about") && shown(vcx, "about:fact"));

    click(vcx, "about:copy");
    let text = vcx.read_from_clipboard().and_then(|c| c.text()).expect("the details");
    let lines: Vec<&str> = text.lines().map(|l| l.split([' ', ':']).next().unwrap()).collect();
    assert_eq!(lines, ["Malachite", "mlcd", "sub-zero", "Compatibility", "Release", "System"], "{text}");
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
    // No agent, project, account, folder or piece of a key.
    let (names, hints) = store.read_with(vcx, |s, _| {
        let agents = s.agents.values().map(|a| a.spec.name.clone());
        let projects = s.categories.iter().map(|c| c.name.clone());
        let hints = s.providers.list.iter().flat_map(|p| p.keys.slots.iter().map(|k| k.hint.trim_start_matches('…').to_string())).filter(|h| !h.is_empty());
        (agents.chain(projects).filter(|n| !n.eq_ignore_ascii_case("malachite")).collect::<Vec<_>>(), hints.collect::<Vec<_>>())
    });
    assert!(!names.is_empty() && !hints.is_empty());
    for private in names.iter().chain(&hints).map(String::as_str).chain(["you@example.com", "/Users/", "\\Users\\", "/home/"]) {
        assert!(!text.contains(private), "`{private}` is in the details:\n{text}");
    }

    // The mark answers a click with another line; the fonts' licenses open here.
    click(vcx, "about:mark");
    assert!(shown(vcx, "about:fact"));
    bring(vcx, "settings-page:about", "settings:licenses");
    click(vcx, "settings:licenses");
    assert!(shown(vcx, "settings:license-texts"));
}

#[gpui::test]
fn the_placement_style_is_chosen_in_layout_settings_and_reaches_the_dock(cx: &mut TestAppContext) {
    init(cx, Arc::new(mock()));
    let (root, vcx) = open(cx, SettingsPage::Layout);
    let dock = root.read_with(vcx, |r, _| r.dock().clone());
    assert_eq!(dock.read_with(vcx, |d, _| d.placement()), mlc_ui_workspace::PlacementStyle::Split, "today's behaviour until chosen");
    for (key, style) in [("tabbed", mlc_ui_workspace::PlacementStyle::Tabbed), ("fibonacci", mlc_ui_workspace::PlacementStyle::Fibonacci)] {
        bring(vcx, "settings-page:layout", &format!("settings:placement:{key}"));
        click(vcx, &format!("settings:placement:{key}"));
        assert_eq!(dock.read_with(vcx, |d, _| d.placement()), style);
    }
    let saved = get_setting(vcx, "ui.placement");
    assert_eq!(saved, Some(serde_json::json!({ "style": "fibonacci" })));
}
