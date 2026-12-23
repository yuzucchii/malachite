//! Headless GPUI tests of Settings > API keys & search on the real `init` + `MalachiteRoot`. "The daemon" is the
//! mock (`mock/providers.rs`) behind a wrapper that records what the page sends, can list a synthetic catalog,
//! can answer "unsupported request" like an mlcd that predates keys, and can fail a key test the way a dead
//! network does.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use futures::channel::mpsc;
use gpui::{Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px};
use mlc_protocol::providers::{self, ProviderKind};
use mlc_protocol::{BuildInfo, KeyCheck, KeySlot, KeySource, ProviderId, ProviderKeys, ProviderState, Reach, Request, Response, build};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

use super::*;
use crate::app::{MalachiteRoot, SettingsPage};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-keys-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

/// How the fake daemon answers the provider requests.
#[derive(Default)]
struct Behavior {
    /// `ListProviders` answers with this many chat providers of the catalog, none with a key.
    synthetic: Option<usize>,
    unsupported: AtomicBool,
    fail_tests: AtomicBool,
    /// "Test sign-in" answers that the Vertex AI API is off.
    api_off: AtomicBool,
}

struct Fake {
    mock: MockSource,
    behavior: Behavior,
    seen: Mutex<Vec<Request>>,
}

impl Fake {
    fn new(behavior: Behavior) -> Arc<Self> {
        let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        Arc::new(Fake { mock, behavior, seen: Mutex::new(Vec::new()) })
    }

    fn mock() -> Arc<Self> { Self::new(Behavior::default()) }

    fn count(&self, matches: impl Fn(&Request) -> bool) -> usize { self.seen.lock().unwrap().iter().filter(|r| matches(r)).count() }
}

fn synthetic(n: usize) -> Vec<ProviderState> {
    providers::catalog()
        .iter()
        // Key providers only: the Google sign-in has a section of its own.
        .filter(|e| e.kind == ProviderKind::Chat && e.is_direct() && !e.uses_google_adc())
        .take(n)
        .map(|e| ProviderState {
            id: ProviderId::from_slug(&e.slug),
            name: e.name.clone(),
            kind: e.kind,
            entry: Some(e.clone()),
            keys: ProviderKeys::default(),
            reach: Reach::Unavailable,
            models: None,
            note: Some("Add a key to use it.".into()),
        })
        .collect()
}

impl DataSource for Fake {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        match &request {
            Request::ListProviders { .. } if self.behavior.unsupported.load(Ordering::SeqCst) => {
                return Box::pin(async { Err("BadRequest: unsupported request".to_string()) });
            }
            Request::ListProviders { .. } if self.behavior.synthetic.is_some() => {
                let list = synthetic(self.behavior.synthetic.unwrap_or(0));
                return Box::pin(async move { Ok(Response::Providers(list)) });
            }
            Request::TestKey { .. } if self.behavior.api_off.load(Ordering::SeqCst) => {
                let message = "The Vertex AI API is off in project demo-project. Turn it on: https://console.cloud.google.com/apis/library/aiplatform.googleapis.com?project=demo-project";
                let check = mlc_protocol::keys::KeyCheck { ok: false, message: message.into(), checked_ms: 1, detail: None };
                return Box::pin(async move { Ok(Response::KeyChecked(check)) });
            }
            Request::TestKey { .. } if self.behavior.fail_tests.load(Ordering::SeqCst) => {
                return Box::pin(async { Err("Unavailable: could not reach the provider".to_string()) });
            }
            _ => {}
        }
        self.mock.call(request)
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "daemon" }
    fn daemon_build(&self) -> Option<BuildInfo> { Some(build::current("mlcd")) }
}

fn init(cx: &mut TestAppContext, fake: &Arc<Fake>) -> Entity<AppStore> {
    test_home();
    cx.executor().allow_parking();
    let store = cx.update(|cx| crate::init(fake.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && !s.categories.is_empty() && (s.providers.loaded || !s.can_manage_keys()));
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

/// Wait (running the executor) until `done` holds.
fn wait(cx: &mut VisualTestContext, what: &str, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    panic!("{what}: not reached");
}

fn wait_store(cx: &mut VisualTestContext, store: &Entity<AppStore>, what: &str, mut done: impl FnMut(&AppStore) -> bool) {
    wait(cx, what, |cx| store.read_with(cx, |s, _| done(s)));
}

struct Opened {
    root: Entity<MalachiteRoot>,
    page: Entity<KeysPage>,
}

fn open(cx: &mut TestAppContext) -> (Opened, &mut VisualTestContext) {
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Keys, w, cx));
    vcx.run_until_parked();
    let page = LAST_PAGE.with(|p| p.borrow().clone()).and_then(|p| p.upgrade()).expect("the page was created");
    (Opened { root, page }, vcx)
}

fn bounds(cx: &mut VisualTestContext, selector: &str) -> Option<gpui::Bounds<gpui::Pixels>> {
    cx.run_until_parked();
    cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str()))
}

fn shown(cx: &mut VisualTestContext, selector: &str) -> bool { bounds(cx, selector).is_some() }

fn click(cx: &mut VisualTestContext, selector: &str) {
    let b = bounds(cx, selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

/// Type into the search field.
fn search(cx: &mut VisualTestContext, text: &str) {
    click(cx, "keys:search");
    cx.simulate_keystrokes("secondary-a backspace");
    cx.simulate_input(text);
    cx.run_until_parked();
}

fn slug(id: &ProviderId) -> String { id.to_string() }

/// The first provider of the mock that takes a key and has none.
fn keyless(store: &Entity<AppStore>, cx: &mut VisualTestContext) -> ProviderId {
    store.read_with(cx, |s, _| {
        s.providers.list.iter().find(|p| can_add_key(p) && p.kind == ProviderKind::Chat && !p.keys.has_key()).map(|p| p.id.clone()).expect("a provider without a key")
    })
}

fn provider(store: &Entity<AppStore>, cx: &mut VisualTestContext, id: &ProviderId) -> ProviderState {
    store.read_with(cx, |s, _| s.provider(id).cloned().expect("provider"))
}

fn open_rows(page: &Entity<KeysPage>, cx: &mut VisualTestContext) -> Vec<ProviderId> { page.read_with(cx, |p, _| p.open.iter().cloned().collect()) }

fn openrouter_var() -> String {
    providers::find("openrouter").and_then(|e| e.key_env.first().cloned()).unwrap_or_else(|| "OPEN_ROUTER_API_KEY".into())
}

// ───────────────────────────── the page ─────────────────────────────

#[gpui::test]
fn the_page_renders_the_mock_with_openrouter_first_and_what_was_detected(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    init(cx, &fake);
    let (opened, vcx) = open(cx);
    assert!(shown(vcx, "settings-page:keys"));
    for selector in ["keys:catalog", "keys:refresh-catalog", "keys:non-chat", "keys:search", "keys:list"] {
        assert!(shown(vcx, selector), "{selector}");
    }
    let or = slug(&ProviderId::OpenRouter);
    let var = openrouter_var();
    assert!(shown(vcx, &format!("keys:provider:{or}")), "OpenRouter is a card at the top");
    assert!(shown(vcx, &format!("keys:detected:{or}:{var}")), "the key found in ~/.zshrc is listed");
    assert!(shown(vcx, &format!("keys:save-detected:{or}:{var}")), "and can be saved");
    assert!(!shown(vcx, &format!("keys:slot:{or}:{}", var.to_lowercase().replace('_', "-"))), "a detected key is one row, not two");
    let items = opened.page.read_with(vcx, |p, _| p.items.clone());
    assert_eq!(items.first(), Some(&Item::Card(ProviderId::OpenRouter)));
    let first_row = items.iter().position(|i| matches!(i, Item::Row(_))).expect("rows");
    assert!(items[..first_row].iter().any(|i| matches!(i, Item::Card(id) if *id == ProviderId::from_slug("firecrawl"))), "the search providers come before the rows");
}

#[gpui::test]
fn the_credit_line_shows_what_the_last_test_found(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (_opened, vcx) = open(cx);
    let or = ProviderId::OpenRouter;
    store.update(vcx, |s, cx| s.set_key(ProviderId::OpenRouter, None, None, "sk-or-v1-0123456789abcdef".into(), true, cx)).detach();
    wait_store(vcx, &store, "key stored", |s| s.provider(&ProviderId::OpenRouter).is_some_and(|p| p.keys.slots.iter().any(|x| x.source == KeySource::Stored)));
    let slot = provider(&store, vcx, &or).keys.slots.iter().find(|s| s.source == KeySource::Stored).map(|s| s.id.clone()).expect("stored slot");
    let (_, text) = store.read_with(vcx, |s, _| credit_line(s.provider(&ProviderId::OpenRouter).unwrap(), now_ms())).expect("a credit line");
    assert!(text.contains("Not checked yet"), "{text}");
    click(vcx, &format!("keys:test:{}:{slot}", slug(&or)));
    wait_store(vcx, &store, "key checked", |s| s.provider(&ProviderId::OpenRouter).is_some_and(|p| p.keys.slots.iter().any(|x| x.last_check.is_some())));
    assert!(shown(vcx, "keys:credit"));
    let (ok, text) = store.read_with(vcx, |s, _| credit_line(s.provider(&ProviderId::OpenRouter).unwrap(), now_ms())).expect("a credit line");
    assert!(ok && text.contains("$4.10 of credit left"), "{text}");
}

#[gpui::test]
fn the_list_is_virtualized_only_the_visible_rows_exist(cx: &mut TestAppContext) {
    let fake = Fake::new(Behavior { synthetic: Some(40), ..Default::default() });
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    let ids: Vec<ProviderId> = store.read_with(vcx, |s, _| s.providers.list.iter().map(|p| p.id.clone()).collect());
    assert_eq!(ids.len(), 40);
    assert_eq!(opened.page.read_with(vcx, |p, _| p.items.len()), 41, "one heading and 40 rows");
    let first = format!("keys:row:{}", slug(&ids[0]));
    let last = format!("keys:row:{}", slug(&ids[39]));
    assert!(shown(vcx, &first), "the first row is in view");
    assert!(!shown(vcx, &last), "the last row is far below the fold and is not built");
    let rendered = ids.iter().filter(|id| shown(vcx, &format!("keys:row:{}", slug(id)))).count();
    assert!((3..25).contains(&rendered), "{rendered} of 40 rows are built");

    // Scrolling brings the end in and lets the start go.
    let list = bounds(vcx, "keys:list").expect("the list");
    for _ in 0..60 {
        vcx.simulate_event(ScrollEvent { position: list.center(), delta: ScrollDelta::Pixels(point(px(0.), px(-300.))), ..Default::default() });
        vcx.run_until_parked();
    }
    assert!(shown(vcx, &last), "the last row appears once scrolled to");
    assert!(!shown(vcx, &first), "and the first is gone");
}

#[gpui::test]
fn searching_filters_by_name_and_slug_and_says_when_nothing_matches(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    init(cx, &fake);
    let (opened, vcx) = open(cx);
    let groq = ProviderId::from_slug("groq");
    let together = ProviderId::from_slug("together");
    search(vcx, "groq");
    assert!(shown(vcx, &format!("keys:row:{}", slug(&groq))));
    assert!(!shown(vcx, &format!("keys:row:{}", slug(&together))));
    // Groq has a key: it sits under that heading, and the heading of the rest is gone.
    let titles: Vec<String> = opened.page.read_with(vcx, |p, _| {
        p.items.iter().filter_map(|i| if let Item::Heading { title, .. } = i { Some(title.to_string()) } else { None }).collect()
    });
    assert_eq!(titles, ["With a key (1)"]);

    search(vcx, "TOGETHER");
    assert!(shown(vcx, &format!("keys:row:{}", slug(&together))), "case does not matter");
    assert!(!shown(vcx, &format!("keys:row:{}", slug(&groq))));

    search(vcx, "zzz-no-such-provider");
    assert!(shown(vcx, "keys:note"));
    assert_eq!(opened.page.read_with(vcx, |p, _| p.items.clone()), vec![Item::Note("No provider matches “zzz-no-such-provider”.".into())]);

    search(vcx, "");
    assert!(shown(vcx, &format!("keys:provider:{}", slug(&ProviderId::OpenRouter))), "clearing the search brings everything back");
}

// ───────────────────────────── adding, using, removing keys ─────────────────────────────

#[gpui::test]
fn a_key_goes_through_the_store_and_the_input_is_cleared(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    let id = keyless(&store, vcx);
    search(vcx, id.catalog_slug().unwrap());
    click(vcx, &format!("keys:row:{}", slug(&id)));
    assert_eq!(open_rows(&opened.page, vcx), vec![id.clone()], "the row opens");
    // The cursor is already in the key field: a provider without a key is opened to add one.
    let secret = "sk-test-0123456789abcdef";
    vcx.simulate_input(secret);
    let typed = opened.page.read_with(vcx, |p, cx| p.forms[&id].key.read(cx).text().to_string());
    assert_eq!(typed, secret);
    click(vcx, &format!("keys:save:{}", slug(&id)));
    wait_store(vcx, &store, "key stored", |s| s.provider(&id).is_some_and(|p| p.keys.has_key()));

    let p = provider(&store, vcx, &id);
    assert_eq!(p.keys.slots.len(), 1);
    assert_eq!(p.keys.slots[0].id, "default");
    assert_eq!(p.keys.slots[0].hint, "…cdef", "the store has the hint, never the key");
    assert_eq!(fake.count(|r| matches!(r, Request::SetKey { provider, slot: None, label: None, activate: false, .. } if *provider == id)), 1);
    wait(vcx, "the page took the answer", |cx| opened.page.read_with(cx, |p, _| p.msgs.contains_key(&id)));
    opened.page.read_with(vcx, |page, cx| {
        let form = &page.forms[&id];
        assert_eq!(form.key.read(cx).text(), "", "the key field is empty again");
        assert_eq!(form.label.read(cx).text(), "");
        assert_eq!(page.msgs.get(&id).map(|m| (m.ok, m.text.to_string())), Some((true, "Key saved.".to_string())));
    });
    assert!(shown(vcx, &format!("keys:slot:{}:default", slug(&id))), "the new key is listed");
}

#[gpui::test]
fn enter_saves_and_a_second_key_needs_a_name(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    let id = keyless(&store, vcx);
    search(vcx, id.catalog_slug().unwrap());
    click(vcx, &format!("keys:row:{}", slug(&id)));
    vcx.simulate_input("sk-first-0123456789abcdef");
    vcx.simulate_keystrokes("enter");
    wait_store(vcx, &store, "first key", |s| s.provider(&id).is_some_and(|p| p.keys.slots.len() == 1));
    wait(vcx, "input cleared", |cx| opened.page.read_with(cx, |p, cx| p.forms[&id].key.read(cx).text().is_empty()));

    // The second key: no name, the page asks for one and sends nothing; the pasted key stays in the field.
    click(vcx, &format!("keys:key-input:{}", slug(&id)));
    vcx.simulate_input("sk-second-0123456789abcdef");
    click(vcx, &format!("keys:save:{}", slug(&id)));
    assert_eq!(fake.count(|r| matches!(r, Request::SetKey { .. })), 1, "nothing was sent without a name");
    let msg = opened.page.read_with(vcx, |p, _| p.msgs.get(&id).cloned()).expect("a message");
    assert!(!msg.ok && msg.text.contains("name"), "{msg:?}");
    assert!(shown(vcx, &format!("keys:msg:{}", slug(&id))));
    assert_eq!(opened.page.read_with(vcx, |p, cx| p.forms[&id].key.read(cx).text().to_string()), "sk-second-0123456789abcdef");

    click(vcx, &format!("keys:label-input:{}", slug(&id)));
    vcx.simulate_input("Work");
    vcx.simulate_keystrokes("enter");
    wait_store(vcx, &store, "second key", |s| s.provider(&id).is_some_and(|p| p.keys.slots.len() == 2));
    let p = provider(&store, vcx, &id);
    assert_eq!(p.keys.slots[1].id, "work");
    assert_eq!(p.keys.active.as_deref(), Some("default"), "a second key does not take over by itself");
    wait(vcx, "input cleared", |cx| opened.page.read_with(cx, |p, cx| p.forms[&id].key.read(cx).text().is_empty() && p.forms[&id].label.read(cx).text().is_empty()));
}

#[gpui::test]
fn a_refusal_of_the_daemon_shows_next_to_the_field_and_keeps_what_was_typed(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    // Together's key comes from the environment; naming a second key after it collides with that slot.
    let together = ProviderId::from_slug("together");
    store.update(vcx, |s, cx| s.set_key(ProviderId::from_slug("together"), None, None, "sk-first-0123456789abcdef".into(), false, cx)).detach();
    wait_store(vcx, &store, "first key", |s| s.provider(&together).is_some_and(|p| p.keys.slots.len() == 2));
    search(vcx, "together");
    click(vcx, &format!("keys:row:{}", slug(&together)));
    click(vcx, &format!("keys:label-input:{}", slug(&together)));
    vcx.simulate_input("TOGETHER_API_KEY");
    click(vcx, &format!("keys:key-input:{}", slug(&together)));
    vcx.simulate_input("sk-test-0123456789abcdef");
    vcx.simulate_keystrokes("enter");
    wait(vcx, "the refusal", |cx| opened.page.read_with(cx, |p, _| p.msgs.contains_key(&together)));
    let msg = opened.page.read_with(vcx, |p, _| p.msgs.get(&together).cloned()).unwrap();
    assert!(!msg.ok && msg.text.contains("environment"), "{msg:?}");
    assert!(!msg.text.contains("Conflict:"), "the error code is not shown: {msg:?}");
    assert!(shown(vcx, &format!("keys:msg:{}", slug(&together))));
    assert_eq!(opened.page.read_with(vcx, |p, cx| p.forms[&together].key.read(cx).text().to_string()), "sk-test-0123456789abcdef", "so it can be fixed without pasting again");
    assert_eq!(provider(&store, vcx, &together).keys.slots.len(), 2, "nothing more was stored");
    assert!(!opened.page.read_with(vcx, |p, _| p.busy.contains(&Op::Save(together.clone()))), "the button is free again");
}

#[gpui::test]
fn a_failed_test_shows_the_providers_message(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    // Groq's key failed its last check when the mock started: the line is there before anyone clicks.
    let groq = ProviderId::from_slug("groq");
    search(vcx, "groq");
    click(vcx, &format!("keys:row:{}", slug(&groq)));
    let check = format!("keys:check:{}:default", slug(&groq));
    assert!(shown(vcx, &check), "the last check is shown");
    let before = provider(&store, vcx, &groq).keys.slots[0].last_check.clone().expect("a check");
    assert!(!before.ok && before.message.contains("rejected"));

    // Testing again asks the provider again; the answer is the same refusal, with a newer time.
    click(vcx, &format!("keys:test:{}:default", slug(&groq)));
    wait(vcx, "the test ran", |cx| opened.page.read_with(cx, |p, _| p.outcomes.contains_key(&(groq.clone(), "default".to_string()))));
    assert_eq!(fake.count(|r| matches!(r, Request::TestKey { .. })), 1);
    assert!(shown(vcx, &check));
    let outcome = opened.page.read_with(vcx, |p, _| p.outcomes[&(groq.clone(), "default".to_string())].clone());
    assert!(!outcome.ok && outcome.text.contains("rejected"), "{outcome:?}");
}

#[gpui::test]
fn a_test_that_could_not_run_is_shown_even_though_nothing_was_recorded(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    fake.behavior.fail_tests.store(true, Ordering::SeqCst);
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    let together = ProviderId::from_slug("together");
    search(vcx, "together");
    click(vcx, &format!("keys:row:{}", slug(&together)));
    let slot = provider(&store, vcx, &together).keys.slots[0].id.clone();
    assert!(!shown(vcx, &format!("keys:check:{}:{slot}", slug(&together))), "never checked: no line yet");
    click(vcx, &format!("keys:test:{}:{slot}", slug(&together)));
    wait(vcx, "the test ended", |cx| opened.page.read_with(cx, |p, _| p.outcomes.contains_key(&(together.clone(), slot.clone()))));
    let outcome = opened.page.read_with(vcx, |p, _| p.outcomes[&(together.clone(), slot.clone())].clone());
    assert!(!outcome.ok && outcome.text.contains("could not reach the provider"), "{outcome:?}");
    assert!(!outcome.text.contains("Unavailable:"), "the error code is not shown");
    assert!(shown(vcx, &format!("keys:check:{}:{slot}", slug(&together))), "and it is on the page");
    assert!(!opened.page.read_with(vcx, |p, _| p.busy.iter().any(|o| matches!(o, Op::Test(..)))), "the button is free again");
}

#[gpui::test]
fn use_and_remove_act_on_the_slot_and_remove_asks_first(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    let deepseek = ProviderId::from_slug("deepseek");
    search(vcx, "deepseek");
    click(vcx, &format!("keys:row:{}", slug(&deepseek)));
    let work = format!("keys:use:{}:work", slug(&deepseek));
    assert!(shown(vcx, &work), "the key in use has no Use button, the other has");
    assert!(!shown(vcx, &format!("keys:use:{}:personal", slug(&deepseek))));
    click(vcx, &work);
    wait_store(vcx, &store, "key in use", |s| s.provider(&deepseek).is_some_and(|p| p.keys.active.as_deref() == Some("work")));
    assert!(shown(vcx, &format!("keys:use:{}:personal", slug(&deepseek))), "now the other one offers it");

    // One click on Remove only asks; Escape cancels the question; the second click removes.
    let remove = format!("keys:remove:{}:work", slug(&deepseek));
    click(vcx, &remove);
    assert_eq!(fake.count(|r| matches!(r, Request::RemoveKey { .. })), 0);
    assert!(shown(vcx, &format!("keys:remove-confirm:{}:work", slug(&deepseek))));
    click(vcx, &format!("keys:remove-confirm:{}:work", slug(&deepseek)));
    wait_store(vcx, &store, "key removed", |s| s.provider(&deepseek).is_some_and(|p| p.keys.slots.len() == 1));
    assert_eq!(fake.count(|r| matches!(r, Request::RemoveKey { slot, .. } if slot == "work")), 1);
    assert!(!shown(vcx, &format!("keys:slot:{}:work", slug(&deepseek))));
    assert_eq!(open_rows(&opened.page, vcx), vec![deepseek.clone()]);
}

#[gpui::test]
fn escape_cancels_the_removal_question_before_it_closes_the_row(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    init(cx, &fake);
    let (opened, vcx) = open(cx);
    let deepseek = ProviderId::from_slug("deepseek");
    search(vcx, "deepseek");
    click(vcx, &format!("keys:row:{}", slug(&deepseek)));
    let remove = format!("keys:remove:{}:work", slug(&deepseek));
    click(vcx, &remove);
    assert!(shown(vcx, &format!("keys:remove-confirm:{}:work", slug(&deepseek))));
    vcx.simulate_keystrokes("escape");
    assert!(shown(vcx, &remove), "the question was cancelled");
    assert_eq!(open_rows(&opened.page, vcx), vec![deepseek.clone()], "the row is still open");
    assert_eq!(fake.count(|r| matches!(r, Request::RemoveKey { .. })), 0);
}

#[gpui::test]
fn a_key_from_the_shell_is_used_or_saved_and_the_environment_cannot_be_removed(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (_opened, vcx) = open(cx);
    let or = ProviderId::OpenRouter;
    let var = openrouter_var();
    // OpenRouter is one of the providers whose shell key starts on; the switch shows it and turns it off and on.
    let use_it = format!("keys:use-detected:{}:{var}", slug(&or));
    assert!(shown(vcx, &use_it));
    assert!(provider(&store, vcx, &or).keys.detected.iter().all(|d| d.enabled));
    click(vcx, &use_it);
    wait_store(vcx, &store, "switched off", |s| s.provider(&ProviderId::OpenRouter).is_some_and(|p| p.keys.detected.iter().all(|d| !d.enabled)));
    assert_eq!(fake.count(|r| matches!(r, Request::UseDetectedKey { enabled: false, .. })), 1);
    assert!(provider(&store, vcx, &or).keys.slots.iter().all(|s| s.source == KeySource::Stored), "a key that is off is not a slot");
    click(vcx, &use_it);
    wait_store(vcx, &store, "switched on", |s| s.provider(&ProviderId::OpenRouter).is_some_and(|p| p.keys.detected.iter().all(|d| d.enabled)));

    // Save to Malachite: the detected row goes, the key becomes a stored slot.
    click(vcx, &format!("keys:save-detected:{}:{var}", slug(&or)));
    wait_store(vcx, &store, "key imported", |s| s.provider(&ProviderId::OpenRouter).is_some_and(|p| p.keys.detected.iter().all(|d| d.saved)));
    assert_eq!(fake.count(|r| matches!(r, Request::ImportDetectedKeys { vars } if *vars == vec![var.clone()])), 1);
    assert!(!shown(vcx, &format!("keys:detected:{}:{var}", slug(&or))));
    let p = provider(&store, vcx, &or);
    assert!(p.keys.slots.iter().all(|s| s.source == KeySource::Stored), "{p:?}");
    assert_eq!(p.keys.slots.len(), 1);

    // A key of the environment is listed with where it comes from and has no Remove.
    let together = ProviderId::from_slug("together");
    search(vcx, "together");
    click(vcx, &format!("keys:row:{}", slug(&together)));
    let slot = provider(&store, vcx, &together).keys.slots[0].id.clone();
    assert!(shown(vcx, &format!("keys:slot:{}:{slot}", slug(&together))));
    assert!(!shown(vcx, &format!("keys:remove:{}:{slot}", slug(&together))), "Malachite does not delete the environment");
}

// ───────────────────────────── keyboard ─────────────────────────────

#[gpui::test]
fn escape_closes_the_open_row_first_and_the_dialog_after_and_a_typed_key_does_not_survive(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    let id = keyless(&store, vcx);
    search(vcx, id.catalog_slug().unwrap());
    click(vcx, &format!("keys:row:{}", slug(&id)));
    vcx.simulate_input("sk-half-typed-0123456789");
    assert_eq!(open_rows(&opened.page, vcx), vec![id.clone()]);

    vcx.simulate_keystrokes("escape");
    assert!(open_rows(&opened.page, vcx).is_empty(), "the row closed");
    assert!(opened.root.read_with(vcx, |r, _| r.is_settings_open()), "the dialog did not");
    assert!(opened.page.read_with(vcx, |p, _| !p.forms.contains_key(&id)), "the half-typed key went with the row");
    // Opening it again starts empty.
    click(vcx, &format!("keys:row:{}", slug(&id)));
    opened.page.read_with(vcx, |p, cx| assert_eq!(p.forms[&id].key.read(cx).text(), ""));
    // Enter on the focused row toggles it: the keyboard way in and out.
    vcx.simulate_keystrokes("escape");
    vcx.simulate_keystrokes("enter");
    // GPUI turns Enter into a click on the key's release.
    vcx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").unwrap() });
    vcx.run_until_parked();
    assert_eq!(open_rows(&opened.page, vcx), vec![id.clone()], "Enter on the focused row opens it");
    vcx.simulate_keystrokes("escape");
    // Nothing open: Escape is the dialog's again.
    vcx.simulate_keystrokes("escape");
    assert!(!opened.root.read_with(vcx, |r, _| r.is_settings_open()));
}

#[gpui::test]
fn tab_walks_from_the_row_through_its_keys_to_the_fields_in_reading_order(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    init(cx, &fake);
    let (opened, vcx) = open(cx);
    let deepseek = ProviderId::from_slug("deepseek");
    search(vcx, "deepseek");
    click(vcx, &format!("keys:row:{}", slug(&deepseek)));
    let (label, key) = opened.page.read_with(vcx, |p, cx| (p.forms[&deepseek].label.focus_handle(cx), p.forms[&deepseek].key.focus_handle(cx)));
    let row = opened.page.read_with(vcx, |p, _| p.toggles[&deepseek].clone());
    vcx.update(|window, cx| window.focus(&row, cx));
    let mut order = Vec::new();
    for _ in 0..40 {
        vcx.simulate_keystrokes("tab");
        let (on_label, on_key) = vcx.update(|window, _| (label.is_focused(window), key.is_focused(window)));
        if on_label || on_key {
            order.push(if on_label { "label" } else { "key" });
        }
        if on_key {
            break;
        }
    }
    assert_eq!(order, ["label", "key"], "after the row's buttons (Use, Test, Remove of each key) come the name, then the key");
}

// ───────────────────────────── other states ─────────────────────────────

#[gpui::test]
fn an_mlcd_without_keys_gets_one_line_and_nothing_else(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    fake.behavior.unsupported.store(true, Ordering::SeqCst);
    init(cx, &fake);
    let (opened, vcx) = open(cx);
    assert_eq!(opened.page.read_with(vcx, |p, _| p.items.clone()), vec![Item::Note(UPDATE_MLCD.into())]);
    assert!(shown(vcx, "keys:note"));
    assert!(!shown(vcx, &format!("keys:provider:{}", slug(&ProviderId::OpenRouter))));
}

#[gpui::test]
fn showing_providers_without_chat_models_asks_for_them(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (_opened, vcx) = open(cx);
    let before = store.read_with(vcx, |s, _| s.providers.list.len());
    click(vcx, "keys:non-chat");
    wait_store(vcx, &store, "more providers", |s| s.providers.include_non_chat && s.providers.list.len() > before);
    assert!(fake.count(|r| matches!(r, Request::ListProviders { include_non_chat: true })) >= 1);
    click(vcx, "keys:non-chat");
    wait_store(vcx, &store, "fewer providers", |s| !s.providers.include_non_chat && s.providers.list.len() == before);
}

#[gpui::test]
fn refreshing_the_catalog_asks_the_daemon_and_the_line_says_it_just_happened(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (_opened, vcx) = open(cx);
    let line = store.read_with(vcx, |s, _| catalog_line(s.providers.catalog.as_ref(), s.providers.list.len(), now_ms()));
    assert!(line.contains("providers. Refresh"), "before any refresh only the list is known: {line}");
    click(vcx, "keys:refresh-catalog");
    wait_store(vcx, &store, "catalog fetched", |s| s.providers.catalog.as_ref().is_some_and(|c| c.fetched_ms.is_some()));
    assert_eq!(fake.count(|r| matches!(r, Request::RefreshCatalog)), 1);
    let line = store.read_with(vcx, |s, _| catalog_line(s.providers.catalog.as_ref(), s.providers.list.len(), now_ms()));
    assert!(line.ends_with("updated just now"), "{line}");
}

#[gpui::test]
fn firecrawl_has_an_address_field_and_a_provider_that_has_no_api_says_how_it_is_reached(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    let firecrawl = ProviderId::from_slug("firecrawl");
    // Search providers are always open cards.
    search(vcx, "firecrawl");
    assert!(shown(vcx, &format!("keys:key-input:{}", slug(&firecrawl))));
    let url = format!("keys:url-input:{}", slug(&firecrawl));
    assert!(shown(vcx, &url));
    click(vcx, &url);
    vcx.simulate_input("https://crawl.example.com");
    click(vcx, &format!("keys:save-url:{}", slug(&firecrawl)));
    wait_store(vcx, &store, "address stored", |s| s.provider(&firecrawl).is_some_and(|p| p.keys.base_url.as_deref() == Some("https://crawl.example.com")));
    // A refused address says so next to the field and the old one stays.
    click(vcx, &url);
    vcx.simulate_keystrokes("secondary-a backspace");
    vcx.simulate_input("http://insecure.example.com");
    vcx.simulate_keystrokes("enter");
    wait(vcx, "the refusal", |cx| opened.page.read_with(cx, |p, _| p.msgs.get(&firecrawl).is_some_and(|m| !m.ok)));
    assert!(shown(vcx, &format!("keys:msg:{}", slug(&firecrawl))));
    assert_eq!(provider(&store, vcx, &firecrawl).keys.base_url.as_deref(), Some("https://crawl.example.com"));

    // A chat provider without an API of ours is reached through OpenRouter and takes no key here.
    let no_api = store.read_with(vcx, |s, _| s.providers.list.iter().find(|p| gateway_only(p)).map(|p| p.id.clone())).expect("a provider without a direct API");
    search(vcx, no_api.catalog_slug().unwrap());
    click(vcx, &format!("keys:row:{}", slug(&no_api)));
    assert!(shown(vcx, &format!("keys:provider:{}", slug(&no_api))));
    assert!(!shown(vcx, &format!("keys:key-input:{}", slug(&no_api))));
    assert_eq!(open_rows(&opened.page, vcx), vec![no_api]);
}

#[gpui::test]
fn the_controls_stay_inside_the_dialog_even_in_a_narrow_window(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (_opened, vcx) = open(cx);
    for width in [1400., 760., 560.] {
        vcx.simulate_resize(gpui::size(px(width), px(640.)));
        vcx.run_until_parked();
        let id = keyless(&store, vcx);
        search(vcx, id.catalog_slug().unwrap());
        let row = format!("keys:row:{}", slug(&id));
        if !shown(vcx, &format!("keys:key-input:{}", slug(&id))) {
            click(vcx, &row);
        }
        let page = bounds(vcx, "settings-page:keys").expect("the page");
        let list = bounds(vcx, "keys:list").expect("the list");
        assert!(page.size.width <= px(width), "{width}: the window really got narrower ({page:?})");
        assert!(list.bottom() <= page.bottom() + px(1.), "{width}: the list ends inside the page");
        for selector in [
            "keys:catalog".to_string(),
            "keys:non-chat".to_string(),
            "keys:refresh-catalog".to_string(),
            "keys:search".to_string(),
            row.clone(),
            format!("keys:key-input:{}", slug(&id)),
            format!("keys:save:{}", slug(&id)),
        ] {
            let b = bounds(vcx, &selector).unwrap_or_else(|| panic!("{width}: `{selector}` not rendered"));
            assert!(b.left() >= page.left() - px(1.) && b.right() <= page.right() + px(1.), "{width}: `{selector}` {b:?} leaves the page {page:?}");
        }
        // The Save button is not squeezed to nothing by the two inputs.
        assert!(bounds(vcx, &format!("keys:save:{}", slug(&id))).unwrap().size.width >= px(60.), "{width}: Save keeps its size");
        // Close the row again so the next width starts alike.
        click(vcx, &row);
    }
}

// ───────────────────────────── pure helpers ─────────────────────────────

fn state(slug: &str) -> ProviderState {
    let e = providers::find(slug).unwrap_or_else(|| panic!("{slug} is in the catalog"));
    ProviderState {
        id: ProviderId::from_slug(&e.slug),
        name: e.name.clone(),
        kind: e.kind,
        entry: Some(e.clone()),
        keys: ProviderKeys::default(),
        reach: Reach::Unavailable,
        models: None,
        note: None,
    }
}

#[test]
fn search_matches_name_slug_and_alias_without_case() {
    let p = state("together");
    for q in ["together", "tog", "ther", "hosted:together"] {
        assert!(matches_query(&p, q), "{q}");
    }
    assert!(matches_query(&p, ""));
    assert!(!matches_query(&p, "groq"));
    let alias = providers::catalog().iter().find(|e| !e.aliases.is_empty() && e.kind == ProviderKind::Chat).expect("a provider with an alias");
    assert!(matches_query(&state(&alias.slug), &alias.aliases[0].to_lowercase()), "alias {}", alias.aliases[0]);
}

#[test]
fn keys_are_offered_where_they_would_be_used() {
    assert!(can_add_key(&state("openrouter")) && can_add_key(&state("brave-search")) && can_add_key(&state("firecrawl")));
    let no_api = providers::catalog().iter().find(|e| e.kind == ProviderKind::Chat && !e.is_direct()).expect("a chat provider without a direct API");
    let s = state(&no_api.slug);
    assert!(!can_add_key(&s) && gateway_only(&s));
    let direct = providers::catalog().iter().find(|e| e.kind == ProviderKind::Chat && e.is_direct() && e.slug != "openrouter").expect("a direct provider");
    assert!(can_add_key(&state(&direct.slug)) && !gateway_only(&state(&direct.slug)));
    // The sign-in and the CLI have no key at all.
    let claude = ProviderState { id: ProviderId::ClaudeCode, entry: None, ..state("together") };
    assert!(!can_add_key(&claude));
}

#[test]
fn the_address_field_is_for_firecrawl_and_for_an_address_already_set() {
    assert!(url_field(&state("firecrawl")).is_some());
    assert!(url_field(&state("together")).is_none());
    let mut p = state("together");
    p.keys.base_url = Some("https://proxy.example.com/v1".into());
    assert_eq!(url_field(&p).and_then(|u| u.current).as_deref(), Some("https://proxy.example.com/v1"));
}

#[test]
fn the_catalog_line_reads_like_the_spec() {
    let now = 1_000_000_000;
    let c = |fetched_ms, source| CatalogStatus { providers: 135, models: 477, source, fetched_ms, error: None };
    assert_eq!(catalog_line(Some(&c(Some(now - 3 * 3_600_000), CatalogSource::Live)), 0, now), "135 providers, 477 models, updated 3 h ago");
    assert_eq!(catalog_line(Some(&c(None, CatalogSource::Snapshot)), 0, now), "135 providers, 477 models, built-in list");
    assert_eq!(catalog_line(Some(&CatalogStatus { providers: 1, models: 1, ..c(None, CatalogSource::Cache) }), 0, now), "1 provider, 1 model, saved list");
    assert_eq!(catalog_line(None, 3, now), "3 providers. Refresh to see the model count and the latest list.");
}

#[test]
fn ago_rounds_to_the_nearest_unit_and_never_goes_negative() {
    let now = 10 * 86_400_000;
    assert_eq!(ago(now, now), "just now");
    assert_eq!(ago(now + 5_000, now), "just now", "a clock that is slightly behind");
    assert_eq!(ago(now - 5 * 60_000, now), "5 min ago");
    assert_eq!(ago(now - 90 * 60_000, now), "2 h ago");
    assert_eq!(ago(now - 49 * 3_600_000, now), "2 d ago");
}

#[test]
fn a_check_reads_as_message_detail_and_age() {
    let now = 50_000_000;
    let check = KeyCheck { ok: true, message: "Key accepted".into(), checked_ms: now - 3 * 3_600_000, detail: Some(" $4.10 of credit left ".into()) };
    assert_eq!(check_text(&check, now), "Key accepted · $4.10 of credit left · checked 3 h ago");
    let bare = KeyCheck { detail: None, ..check };
    assert_eq!(check_text(&bare, now), "Key accepted · checked 3 h ago");
}

#[test]
fn a_detected_key_is_one_row_and_not_also_a_slot() {
    let mut p = state("openrouter");
    let source = KeySource::ShellRc { var: "OPEN_ROUTER_API_KEY".into(), file: "~/.zshrc".into() };
    let slot = |id: &str, source: KeySource| KeySlot { id: id.into(), label: id.into(), source, hint: "…3f9a".into(), created_ms: 0, last_used_ms: None, last_check: None };
    p.keys.slots = vec![slot("open-router-api-key", source.clone()), slot("default", KeySource::Stored)];
    p.keys.detected = vec![DetectedKey { var: "OPEN_ROUTER_API_KEY".into(), provider: p.id.clone(), source: source.clone(), hint: "…3f9a".into(), saved: false, enabled: true }];
    assert_eq!(listed_slots(&p).iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["default"]);
    assert_eq!(slot_of(&p.keys.detected[0], &p.keys.slots).map(|s| s.id.as_str()), Some("open-router-api-key"));
    // Once saved it is an ordinary slot again.
    p.keys.detected[0].saved = true;
    p.keys.slots[0].source = KeySource::Stored;
    assert_eq!(listed_slots(&p).len(), 2);
    assert!(unsaved(&p).is_empty());
}

#[test]
fn only_https_addresses_are_opened() {
    assert!(is_https("https://platform.example.com/keys") && is_https("  HTTPS://x.example "));
    for bad in ["http://x.example", "javascript:alert(1)", "file:///etc/passwd", "ftp://x", "https:/x", "", "ht"] {
        assert!(!is_https(bad), "{bad}");
    }
}

#[test]
fn the_reach_chips_use_the_words_of_the_spec() {
    let words: Vec<&str> = [Reach::Direct, Reach::Gateway, Reach::Subscription, Reach::Cli, Reach::Unavailable].into_iter().map(reach_label).collect();
    assert_eq!(words, ["Own key", "Via OpenRouter", "Sign-in", "CLI", "Not configured"]);
}

// ───────────────────────────── the Google sign-in (docs/specs/gemini.md §6) ─────────────────────────────

#[gpui::test]
fn the_google_signin_row_has_its_own_section_a_copy_button_and_no_key_field(cx: &mut TestAppContext) {
    let fake = Fake::mock();
    let store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    let cloud = ProviderId::from_slug("google-cloud");
    let adk = ProviderId::from_slug("google-adk");
    let vertex = ProviderId::from_slug("google-vertex");

    // Its section comes before the keyed providers and the two Google key rows; the sign-in leads, ADK follows.
    let items = opened.page.read_with(vcx, |p, _| p.items.clone());
    let at = |want: &Item| items.iter().position(|i| i == want).unwrap_or_else(|| panic!("{want:?} not listed"));
    let heading = items.iter().position(|i| matches!(i, Item::Heading { title, .. } if title.as_ref() == "Google sign-in")).expect("a Google sign-in heading");
    assert_eq!(at(&Item::Row(cloud.clone())), heading + 1);
    assert_eq!(at(&Item::Row(adk.clone())), heading + 2);
    assert!(at(&Item::Row(cloud.clone())) < at(&Item::Row(vertex.clone())), "above the key rows");
    let keyed = items.iter().position(|i| matches!(i, Item::Heading { title, .. } if title.starts_with("With a key"))).expect("keyed section");
    assert!(heading < keyed);

    let p = provider(&store, vcx, &cloud);
    assert_eq!(signin_line(&p), Some((true, "Signed in as you@example.com · project demo-project".to_string())));
    assert_eq!(count_text(&p), "Signed in");
    assert!(!can_add_key(&p), "no key field on this row");

    search(vcx, "google-cloud");
    click(vcx, &format!("keys:row:{}", slug(&cloud)));
    assert_eq!(open_rows(&opened.page, vcx), vec![cloud.clone()]);
    assert!(shown(vcx, &format!("keys:signin:{}", slug(&cloud))), "the sign-in line");
    assert!(!shown(vcx, &format!("keys:key-input:{}", slug(&cloud))), "no key input");
    assert!(!shown(vcx, &format!("keys:save:{}", slug(&cloud))));

    // Copy puts the command on the clipboard; nothing is sent to the daemon.
    let before = fake.seen.lock().unwrap().len();
    click(vcx, &format!("keys:copy-signin:{}", slug(&cloud)));
    let clip = vcx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
    assert_eq!(clip, "agents-cli login -i");
    assert_eq!(fake.seen.lock().unwrap().len(), before, "copying asks the daemon nothing");
    assert!(shown(vcx, &format!("keys:msg:{}", slug(&cloud))));

    // Test sign-in answers next to the row and stores nothing on a slot.
    click(vcx, &format!("keys:test-signin:{}", slug(&cloud)));
    wait(vcx, "the sign-in was tested", |cx| {
        opened.page.read_with(cx, |p, _| p.msgs.get(&cloud).is_some_and(|m| m.ok && m.text.starts_with("Signed in")))
    });
    assert_eq!(fake.count(|r| matches!(r, Request::TestKey { provider, slot: None } if *provider == cloud)), 1);
    assert!(provider(&store, vcx, &cloud).keys.slots.is_empty());
}

#[gpui::test]
fn the_signin_words_follow_the_daemon(cx: &mut TestAppContext) {
    let _ = cx;
    let row = |slug: &str| {
        let e = providers::find(slug).unwrap().clone();
        ProviderState { id: ProviderId::from_slug(slug), name: e.name.clone(), kind: e.kind, entry: Some(e), keys: ProviderKeys::default(), reach: Reach::Unavailable, models: None, note: None }
    };
    // Signed out: the daemon's sentence; without one, the command to run.
    let mut out = row("google-cloud");
    assert_eq!(signin_line(&out).unwrap(), (false, "Not signed in. Run `agents-cli login -i` in a terminal, then come back.".to_string()));
    out.note = Some("Signed out: your Google sign-in expired.".into());
    assert_eq!(signin_line(&out).unwrap(), (false, "Signed out: your Google sign-in expired.".to_string()));
    assert_eq!(count_text(&out), "Signed out");
    // A daemon that says "signed in" only in its note.
    let mut noted = row("google-cloud");
    noted.note = Some("Signed in as you@x.com · project p. Requests go to Vertex AI with your Google sign-in, no key.".into());
    assert_eq!(signin_line(&noted).unwrap(), (true, "Signed in as you@x.com · project p".to_string()));
    assert_eq!(copy_commands(&out), vec![GOOGLE_SIGNIN_COMMAND]);
    // The ADK row: install first, then the sign-in.
    let mut adk = row("google-adk");
    adk.note = Some("Install the ADK runtime: `mlc adk install`".into());
    assert_eq!(copy_commands(&adk), vec![ADK_INSTALL_COMMAND]);
    adk.note = None;
    assert_eq!(copy_commands(&adk), vec![GOOGLE_SIGNIN_COMMAND]);
    // Key rows are untouched.
    let vertex = row("google-vertex");
    assert_eq!(signin_line(&vertex), None);
    assert!(copy_commands(&vertex).is_empty());
    assert_eq!(count_text(&vertex), "No key");
    // No key words on the sign-in rows.
    for text in [signin_line(&out).unwrap().1, count_text(&out)] {
        assert!(!text.to_lowercase().contains("key"), "{text}");
    }
}

/// "Turn it on" appears next to "the Vertex AI API is off", sends `EnableProviderApi` only when clicked, and the
/// answer replaces the error (gemini.md §17).
#[gpui::test]
fn an_api_that_is_off_can_be_turned_on_from_the_row(cx: &mut TestAppContext) {
    let fake = Fake::new(Behavior { api_off: AtomicBool::new(true), ..Default::default() });
    let _store = init(cx, &fake);
    let (opened, vcx) = open(cx);
    let cloud = ProviderId::from_slug("google-cloud");
    search(vcx, "google-cloud");
    click(vcx, &format!("keys:row:{}", slug(&cloud)));
    assert!(!shown(vcx, &format!("keys:enable-api:{}", slug(&cloud))), "nothing to fix before a test");

    click(vcx, &format!("keys:test-signin:{}", slug(&cloud)));
    wait(vcx, "the API-off answer", |cx| opened.page.read_with(cx, |p, _| p.msgs.get(&cloud).is_some_and(|m| !m.ok && m.text.contains("is off in project"))));
    vcx.run_until_parked();
    assert!(shown(vcx, &format!("keys:enable-api:{}", slug(&cloud))), "Turn it on is offered");
    assert_eq!(fake.count(|r| matches!(r, Request::EnableProviderApi { .. })), 0, "never sent by itself");

    click(vcx, &format!("keys:enable-api:{}", slug(&cloud)));
    wait(vcx, "the API was turned on", |cx| opened.page.read_with(cx, |p, _| p.msgs.get(&cloud).is_some_and(|m| m.ok && m.text.contains("is on in project"))));
    assert_eq!(fake.count(|r| matches!(r, Request::EnableProviderApi { provider } if *provider == cloud)), 1);
    vcx.run_until_parked();
    assert!(!shown(vcx, &format!("keys:enable-api:{}", slug(&cloud))), "the button goes once it is on");
}
