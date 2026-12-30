//! Headless GPUI tests of the "shell keys are not accounts" screens on the real `init` + `MalachiteRoot`:
//! the Providers page offers a sign-out only for a provider that really signs in (the daemon reports an API key as
//! "signed in", which is not an account), a key found in a shell file has a "Use this key" switch that talks to the
//! daemon, and Tab reaches every provider row although the list only draws the rows in view. "The daemon" is the mock behind a recorder that reports a DeepSeek key as a sign-in.

use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use mlc_protocol::providers::{self, ProviderKind};
use mlc_protocol::{AuthState, AuthStatus, ProviderId, Request, Response};
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-optin-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

struct Daemon {
    mock: MockSource,
    seen: Mutex<Vec<Request>>,
}

impl Daemon {
    fn new() -> Arc<Self> {
        let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        Arc::new(Daemon { mock, seen: Mutex::new(Vec::new()) })
    }
    fn saw(&self, request: &Request) -> bool { self.seen.lock().unwrap().contains(request) }
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        if matches!(request, Request::AuthStatus) {
            // What an mlcd does for a key it found in a shell file: it calls the provider "signed in".
            let list = vec![
                AuthStatus { provider: ProviderId::OpenAi, state: AuthState::SignedOut },
                AuthStatus { provider: deepseek(), state: AuthState::SignedIn { account: None, expires_ms: None } },
            ];
            return Box::pin(std::future::ready(Ok(Response::AuthStatus(list))));
        }
        self.mock.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "daemon" }
}

fn deepseek() -> ProviderId { ProviderId::from_slug("deepseek") }

fn init(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Daemon>) {
    test_home();
    cx.executor().allow_parking();
    let daemon = Daemon::new();
    let store = cx.update(|cx| mlc_ui_app::init(daemon.clone(), cx));
    pump(cx, &store, |s| !s.auth.is_empty() && s.providers.loaded && !s.models.is_empty());
    (store, daemon)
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

fn open(cx: &mut TestAppContext, page: SettingsPage) -> &mut VisualTestContext {
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    root.update_in(vcx, |r, w, cx| r.open_settings(page, w, cx));
    vcx.run_until_parked();
    vcx
}

fn bounds(cx: &mut VisualTestContext, selector: &str) -> Option<gpui::Bounds<gpui::Pixels>> {
    cx.run_until_parked();
    cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str()))
}

fn click(cx: &mut VisualTestContext, selector: &str) {
    let b = bounds(cx, selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
fn an_api_key_that_the_daemon_calls_a_sign_in_gets_no_sign_out(cx: &mut TestAppContext) {
    let (store, _daemon) = init(cx);
    pump(cx, &store, |s| s.auth_for(&deepseek()).is_some());
    let vcx = open(cx, SettingsPage::Providers);
    let slug = deepseek().to_string();
    click(vcx, &format!("keys:row:{slug}"));
    assert!(bounds(vcx, &format!("settings:sign-out:{slug}")).is_none(), "an API key is not an account");
    assert!(bounds(vcx, &format!("settings:sign-in:{slug}")).is_none());
    assert!(bounds(vcx, &format!("keys:key-input:{slug}")).is_some(), "its row holds the key");
    click(vcx, &format!("keys:row:{slug}"));
    // ChatGPT really signs in.
    click(vcx, "providers:add");
    vcx.simulate_input("openai");
    click(vcx, "providers:add:openai");
    assert!(bounds(vcx, "settings:sign-in:openai").is_some());
}

#[gpui::test]
fn the_switch_of_a_detected_key_sends_use_detected_key_and_shows_the_answer(cx: &mut TestAppContext) {
    let (_store, daemon) = init(cx);
    let vcx = open(cx, SettingsPage::Providers);
    let slug = deepseek().to_string();
    let var = providers::find("deepseek").and_then(|e| e.key_env.first().cloned()).expect("a key variable");
    click(vcx, &format!("keys:row:{slug}"));
    // The mock finds DeepSeek's key in ~/.zshrc and, as the daemon does, leaves it off.
    let switch = format!("keys:use-detected:{slug}:{var}");
    assert!(bounds(vcx, &switch).is_some());
    assert!(bounds(vcx, &format!("keys:detected-note:{slug}:{var}")).is_some());
    click(vcx, &switch);
    assert!(daemon.saw(&Request::UseDetectedKey { provider: deepseek(), enabled: true }));
    assert!(bounds(vcx, &format!("keys:detect-msg:{slug}")).is_some(), "the answer shows beside the switch");
    click(vcx, &switch);
    assert!(daemon.saw(&Request::UseDetectedKey { provider: deepseek(), enabled: false }));
}

#[gpui::test]
fn tab_reaches_a_provider_row_far_below_the_drawn_ones(cx: &mut TestAppContext) {
    let (store, _daemon) = init(cx);
    let vcx = open(cx, SettingsPage::Providers);
    // Low enough that the last rows are outside what the list draws.
    vcx.simulate_resize(gpui::size(gpui::px(1000.), gpui::px(380.)));
    let last = store.read_with(vcx, |s, _| {
        s.providers.list.iter().rev().find(|p| p.kind == ProviderKind::Search && p.keys.has_key()).map(|p| p.id.to_string()).expect("a web search provider with a key")
    });
    let row = format!("keys:row:{last}");
    assert!(bounds(vcx, &row).is_none(), "the list does not draw it at first");
    let mut reached = false;
    for _ in 0..500 {
        vcx.simulate_keystrokes("tab");
        vcx.run_until_parked();
        if let (Some(r), Some(l)) = (bounds(vcx, &row), bounds(vcx, "keys:list"))
            && r.top() >= l.top()
            && r.bottom() <= l.bottom()
        {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab never brought `{last}` into view");
}
