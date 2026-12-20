//! Providers, keys, firing and summaries in the store (docs/specs/providers.md §3, §6, §11), on gpui's
//! TestAppContext with the mock source, and with fake daemons for what the mock cannot do (an mlcd that predates
//! the requests, an answer that is overtaken by an event).

use futures::channel::{mpsc, oneshot};
use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::*;
use mlc_ui_state::*;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

fn run<T: 'static>(cx: &mut TestAppContext, t: Task<T>) -> T {
    cx.run_until_parked();
    let out = cx.foreground_executor().block_test(t);
    cx.run_until_parked();
    out
}

fn mock() -> Arc<MockSource> {
    Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }))
}

fn connected(cx: &mut TestAppContext) -> (Arc<MockSource>, Entity<AppStore>) {
    let src = mock();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.providers.loaded && s.agents.len() >= 4);
    (src, store)
}

fn hosted(slug: &str) -> ProviderId { ProviderId::Hosted(slug.into()) }

fn slot_ids(store: &Entity<AppStore>, cx: &mut TestAppContext, p: &ProviderId) -> Vec<String> {
    store.read_with(cx, |s, _| s.provider(p).map(|p| p.keys.slots.iter().map(|k| k.id.clone()).collect()).unwrap_or_default())
}

fn active(store: &Entity<AppStore>, cx: &mut TestAppContext, p: &ProviderId) -> Option<String> {
    store.read_with(cx, |s, _| s.provider(p).and_then(|p| p.keys.active.clone()))
}

#[gpui::test]
fn the_store_loads_a_believable_catalog_on_connect(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    store.read_with(cx, |s, _| {
        assert!(s.can_manage_keys());
        assert_eq!(s.providers.list.first().map(|p| &p.id), Some(&ProviderId::OpenRouter), "the gateway comes first");
        assert!(s.providers.list.len() >= 60, "the catalog is listed: {}", s.providers.list.len());
        let or = s.provider(&ProviderId::OpenRouter).unwrap();
        assert_eq!(or.keys.detected.len(), 1);
        assert!(!or.keys.detected[0].saved && matches!(&or.keys.detected[0].source, KeySource::ShellRc { file, .. } if file == "~/.zshrc"));
        assert_eq!(or.reach, Reach::Direct, "a detected key is usable at once");
        let ds = s.provider(&hosted("deepseek")).unwrap();
        assert_eq!(ds.keys.slots.iter().map(|k| k.id.as_str()).collect::<Vec<_>>(), ["personal", "work"]);
        let fc = s.provider(&hosted("firecrawl")).unwrap();
        assert_eq!(fc.keys.active_slot().and_then(|k| k.last_check.as_ref()).and_then(|c| c.detail.as_deref()), Some("1,482 credits left"));
        let groq = s.provider(&hosted("groq")).unwrap();
        assert!(groq.keys.active_slot().and_then(|k| k.last_check.as_ref()).is_some_and(|c| !c.ok), "a provider with a failed check");
        assert!(s.provider(&ProviderId::ClaudeCode).is_some_and(|p| p.reach == Reach::Cli));
    });
}

#[gpui::test]
fn setting_using_and_removing_keys_updates_the_state(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let p = hosted("together");
    let ds = hosted("deepseek");

    // A new named key goes into a slot of its own; the daemon's state comes back as an event.
    let t = store.update(cx, |s, cx| s.set_key(ds.clone(), None, Some("Backup account".into()), "sk-ds-0123456789abcdef".into(), false, cx));
    assert_eq!(run(cx, t).unwrap(), "backup-account");
    assert_eq!(slot_ids(&store, cx, &ds), ["personal", "work", "backup-account"]);
    assert_eq!(active(&store, cx, &ds).as_deref(), Some("personal"), "a later key does not take over");
    store.read_with(cx, |s, _| {
        let k = s.provider(&ds).unwrap().keys.slots.iter().find(|k| k.id == "backup-account").unwrap();
        assert_eq!(k.hint, "…cdef", "only the last four characters are ever shown");
        assert!(!format!("{:?}", s.providers).contains("0123456789abcdef"));
    });

    let t = store.update(cx, |s, cx| s.use_key(ds.clone(), "work".into(), cx));
    run(cx, t).unwrap();
    assert_eq!(active(&store, cx, &ds).as_deref(), Some("work"));

    // Removing the active slot hands the role to another one.
    let t = store.update(cx, |s, cx| s.remove_key(ds.clone(), "work".into(), cx));
    run(cx, t).unwrap();
    assert_eq!(slot_ids(&store, cx, &ds), ["personal", "backup-account"]);
    assert_eq!(active(&store, cx, &ds).as_deref(), Some("personal"));

    // The first key stored by Malachite is `default` and becomes active even next to a key from the environment.
    let t = store.update(cx, |s, cx| s.set_key(p.clone(), None, None, "tg-0123456789abcdef".into(), false, cx));
    assert_eq!(run(cx, t).unwrap(), "default");
    assert_eq!(active(&store, cx, &p).as_deref(), Some("default"));

    // An existing slot is replaced, not duplicated.
    let t = store.update(cx, |s, cx| s.set_key(p.clone(), Some("default".into()), None, "tg-ffffffffffff0000".into(), true, cx));
    assert_eq!(run(cx, t).unwrap(), "default");
    store.read_with(cx, |s, _| {
        let slots = &s.provider(&p).unwrap().keys.slots;
        assert_eq!(slots.iter().filter(|k| k.id == "default").count(), 1);
        assert_eq!(slots.iter().find(|k| k.id == "default").unwrap().hint, "…0000");
    });
}

#[gpui::test]
fn refused_requests_return_the_text_without_a_toast(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let ds = hosted("deepseek");

    let t = store.update(cx, |s, cx| s.set_key(ds.clone(), None, None, "   ".into(), false, cx));
    assert_eq!(run(cx, t).unwrap_err(), "the key is empty", "the error code is not part of the sentence");

    let t = store.update(cx, |s, cx| s.set_key(ds.clone(), Some("Bad Name".into()), None, "sk-ds-0123456789abcdef".into(), false, cx));
    assert!(run(cx, t).unwrap_err().contains("not a valid key name"));

    let t = store.update(cx, |s, cx| s.set_key(ProviderId::ClaudeCode, None, None, "sk-whatever-0123456789".into(), false, cx));
    assert!(run(cx, t).unwrap_err().contains("signs in with its own app"));

    // A key from the shell is not Malachite's to delete.
    let shell = store.read_with(cx, |s, _| s.provider(&ProviderId::OpenRouter).unwrap().keys.slots[0].id.clone());
    let t = store.update(cx, |s, cx| s.remove_key(ProviderId::OpenRouter, shell, cx));
    let err = run(cx, t).unwrap_err();
    assert!(err.contains("~/.zshrc") && err.contains("does not edit your shell files"), "{err}");

    let t = store.update(cx, |s, cx| s.use_key(ds.clone(), "nope".into(), cx));
    assert!(run(cx, t).unwrap_err().contains("not found"));

    let t = store.update(cx, |s, cx| s.test_key(hosted("cohere"), None, cx));
    assert!(run(cx, t).unwrap_err().contains("no key to test"));

    let t = store.update(cx, |s, cx| s.set_provider_base_url(hosted("firecrawl"), Some("http://insecure.example".into()), cx));
    assert!(run(cx, t).unwrap_err().contains("https://"));

    // None of that was toasted.
    store.read_with(cx, |s, _| assert!(s.last_error.is_none(), "{:?}", s.last_error));
}

#[gpui::test]
fn testing_a_key_returns_the_message_and_records_it(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);

    // Accepted: Ok with the message and the detail joined.
    let t = store.update(cx, |s, cx| s.test_key(hosted("firecrawl"), None, cx));
    assert_eq!(run(cx, t).unwrap(), "Key accepted · 1,482 credits left");

    // Rejected: Err with the provider's message, and the slot remembers it.
    let t = store.update(cx, |s, cx| s.test_key(hosted("groq"), None, cx));
    assert!(run(cx, t).unwrap_err().starts_with("401"));

    let ds = hosted("deepseek");
    let t = store.update(cx, |s, cx| s.set_key(ds.clone(), Some("rotated".into()), None, "sk-invalid-0123456789".into(), false, cx));
    run(cx, t).unwrap();
    let t = store.update(cx, |s, cx| s.test_key(ds.clone(), Some("rotated".into()), cx));
    assert!(run(cx, t).is_err());
    store.read_with(cx, |s, _| {
        let k = s.provider(&ds).unwrap().keys.slots.iter().find(|k| k.id == "rotated").unwrap();
        assert!(k.last_check.as_ref().is_some_and(|c| !c.ok), "the failed check is recorded on the slot");
    });
}

#[gpui::test]
fn importing_detected_keys_saves_them_into_slots(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let or = ProviderId::OpenRouter;
    let var = store.read_with(cx, |s, _| s.provider(&or).unwrap().keys.detected[0].var.clone());

    // One variable by name; an unknown one is skipped, not an error.
    let t = store.update(cx, |s, cx| s.import_keys(vec![var, "NOT_A_KEY_VAR".into()], cx));
    assert_eq!(run(cx, t).unwrap(), 1);
    store.read_with(cx, |s, _| {
        let p = s.provider(&or).unwrap();
        assert!(p.keys.detected[0].saved);
        assert_eq!((p.keys.slots[0].id.as_str(), &p.keys.slots[0].source), ("default", &KeySource::Stored));
        assert_eq!(p.keys.active.as_deref(), Some("default"));
    });

    // Everything else that is detected (Brave Search, Firecrawl, and DeepSeek's key that is switched off);
    // nothing is imported twice.
    let t = store.update(cx, |s, cx| s.import_keys(Vec::new(), cx));
    assert_eq!(run(cx, t).unwrap(), 3);
    let t = store.update(cx, |s, cx| s.import_keys(Vec::new(), cx));
    assert_eq!(run(cx, t).unwrap(), 0);
}

#[gpui::test]
fn a_key_found_in_a_shell_file_is_used_only_while_its_switch_is_on(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let ds = hosted("deepseek");
    let detected = |store: &Entity<AppStore>, cx: &mut TestAppContext, p: &ProviderId| {
        store.read_with(cx, |s, _| s.provider(p).unwrap().keys.detected.iter().map(|d| d.enabled).collect::<Vec<_>>())
    };
    // The owner asked for OpenRouter, Brave and Firecrawl to work from a shell file; DeepSeek's key waits for its switch.
    assert_eq!(detected(&store, cx, &ds), [false]);
    assert_eq!(slot_ids(&store, cx, &ds), ["personal", "work"], "a key that is switched off is not one of the slots");
    for auto in ["openrouter", "brave-search", "firecrawl"] {
        let id = ProviderId::from_slug(auto);
        assert_eq!(detected(&store, cx, &id), [true], "{auto}");
    }
    assert!(store.read_with(cx, |s, _| s.provider(&ProviderId::OpenRouter).unwrap().keys.signin_available), "OpenRouter signs in");
    assert!(store.read_with(cx, |s, _| s.provider(&ds).unwrap().keys.signed_in.is_none()));

    let t = store.update(cx, |s, cx| s.use_detected_key(ds.clone(), true, cx));
    run(cx, t).unwrap();
    assert_eq!(detected(&store, cx, &ds), [true]);
    assert_eq!(slot_ids(&store, cx, &ds), ["personal", "work", "deepseek-api-key"]);
    assert_eq!(active(&store, cx, &ds).as_deref(), Some("personal"), "switching a key on does not take over");

    let t = store.update(cx, |s, cx| s.use_detected_key(ds.clone(), false, cx));
    run(cx, t).unwrap();
    assert_eq!(slot_ids(&store, cx, &ds), ["personal", "work"]);

    // Nothing was found for Groq: the daemon's refusal comes back as text, without a toast.
    let t = store.update(cx, |s, cx| s.use_detected_key(hosted("groq"), true, cx));
    assert!(run(cx, t).unwrap_err().contains("no key for"));
    store.read_with(cx, |s, _| assert!(s.last_error.is_none()));
}

#[gpui::test]
fn the_catalog_refresh_and_base_urls_reach_the_state(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    assert!(store.read_with(cx, |s, _| s.providers.catalog.is_none()));
    let t = store.update(cx, |s, cx| s.refresh_catalog(cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| {
        let c = s.providers.catalog.as_ref().unwrap();
        assert_eq!(c.source, CatalogSource::Live);
        assert!(c.fetched_ms.is_some());
    });

    let fc = hosted("firecrawl");
    let t = store.update(cx, |s, cx| s.set_provider_base_url(fc.clone(), Some(" https://firecrawl.internal.example/ ".into()), cx));
    run(cx, t).unwrap();
    assert_eq!(store.read_with(cx, |s, _| s.provider(&fc).unwrap().keys.base_url.clone()).as_deref(), Some("https://firecrawl.internal.example"));
    let t = store.update(cx, |s, cx| s.set_provider_base_url(fc.clone(), None, cx));
    run(cx, t).unwrap();
    assert_eq!(store.read_with(cx, |s, _| s.provider(&fc).unwrap().keys.base_url.clone()), None);
}

#[gpui::test]
fn a_fired_agent_shows_meta_fired_until_it_is_rehired(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let atlas = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").cloned().unwrap());
    assert!(atlas.meta.fired.is_none());

    let t = store.update(cx, |s, cx| s.fire_agent(atlas.id, Some("  keeps looping on the same edit ".into()), cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.agents[&atlas.id].meta.fired.is_some());
    store.read_with(cx, |s, _| {
        let a = &s.agents[&atlas.id];
        let f = a.meta.fired.as_ref().unwrap();
        assert_eq!(f.reason, "keeps looping on the same edit");
        assert_eq!(a.state, AgentState::Stopped);
    });

    // Firing twice is refused with the reason it was let go for.
    let t = store.update(cx, |s, cx| s.fire_agent(atlas.id, None, cx));
    assert!(run(cx, t).unwrap_err().contains("already let go"));
    // A fired agent is not summarized.
    let t = store.update(cx, |s, cx| s.summarize_agent(atlas.id, cx));
    assert!(run(cx, t).unwrap_err().contains("hire it back"));

    let t = store.update(cx, |s, cx| s.rehire_agent(atlas.id, cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.agents[&atlas.id].meta.fired.is_none());
    let t = store.update(cx, |s, cx| s.rehire_agent(atlas.id, cx));
    assert!(run(cx, t).unwrap_err().contains("was not let go"));
}

#[gpui::test]
fn summarizing_an_agent_counts_the_compaction_and_keeps_the_messages(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let atlas = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").cloned().unwrap());
    store.update(cx, |s, cx| s.select_room(Some(atlas.room), cx));
    pump(cx, &store, |s| s.history(atlas.room).is_some_and(|h| h.load == LoadState::Loaded));
    let before = store.read_with(cx, |s, _| s.messages(atlas.room).len());

    let t = store.update(cx, |s, cx| s.summarize_agent(atlas.id, cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.agents[&atlas.id].meta.stats.compactions == 1);
    pump(cx, &store, |s| s.messages(atlas.room).len() > before);
    store.read_with(cx, |s, _| {
        assert!(s.agents[&atlas.id].meta.stats.saved_tokens > 0);
        assert!(s.messages(atlas.room).len() > before, "a notice was added and nothing was deleted");
    });
}

// ───────────────────────────── fake daemons ─────────────────────────────

/// An mlcd from before keys and providers: it cannot decode those requests.
struct OldDaemon {
    subs: Mutex<Vec<mpsc::UnboundedSender<SourceEvent>>>,
    calls: Mutex<Vec<String>>,
}

const OLDER_MLCD: &str = "unsupported request (unknown variant `list_providers`); this mlcd 0.1.0 is older than the client";

impl DataSource for OldDaemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let resp = match request {
            Request::ListCategories => Ok(Response::Categories(vec![])),
            Request::ListAgents { .. } => Ok(Response::Agents(vec![])),
            Request::ListPermissions { .. } => Ok(Response::Permissions(vec![])),
            Request::AuthStatus => Ok(Response::AuthStatus(vec![])),
            Request::ListModels { .. } => Ok(Response::Models(vec![])),
            req @ (Request::ListProviders { .. } | Request::SetKey { .. } | Request::FireAgent { .. }) => {
                self.calls.lock().push(format!("{req:?}").chars().take(12).collect());
                Err(OLDER_MLCD.to_string())
            }
            other => Err(format!("unsupported: {other:?}")),
        };
        Box::pin(async move { resp })
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> {
        let (tx, rx) = mpsc::unbounded();
        let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
        self.subs.lock().push(tx);
        rx
    }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "old-mlcd" }
}

#[gpui::test]
fn an_older_daemon_gets_a_friendly_message_and_the_capability_turns_off(cx: &mut TestAppContext) {
    let src = Arc::new(OldDaemon { subs: Default::default(), calls: Default::default() });
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && !src.calls.lock().is_empty());
    // The connect-time ListProviders is quiet: no toast, but the page can tell.
    pump(cx, &store, |s| !s.can_manage_keys());
    store.read_with(cx, |s, _| assert!(s.last_error.is_none() && !s.providers.loaded));

    let t = store.update(cx, |s, cx| s.set_key(ProviderId::OpenRouter, None, None, "sk-or-v1-0123456789".into(), false, cx));
    assert_eq!(run(cx, t).unwrap_err(), "Update mlcd to manage keys.");
    let t = store.update(cx, |s, cx| s.refresh_providers(false, cx));
    assert_eq!(run(cx, t).unwrap_err(), "Update mlcd to manage keys.");
    store.read_with(cx, |s, _| assert!(s.last_error.is_none(), "key actions never toast"));

    // Firing is a one-click button: the friendly text is also reported.
    let t = store.update(cx, |s, cx| s.fire_agent(AgentId::new(), None, cx));
    assert!(run(cx, t).unwrap_err().starts_with("Update mlcd"));
    store.read_with(cx, |s, _| assert!(s.last_error.as_deref().is_some_and(|e| e.starts_with("Update mlcd"))));
}

/// A daemon whose first `ListProviders` answer is held back by the test.
struct SlowList {
    subs: Mutex<Vec<mpsc::UnboundedSender<SourceEvent>>>,
    held: Mutex<Vec<oneshot::Sender<Result<Response, String>>>>,
    lists: Mutex<u32>,
    fresh: Mutex<Vec<ProviderState>>,
}

impl DataSource for SlowList {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let resp = match request {
            Request::ListCategories => Ok(Response::Categories(vec![])),
            Request::ListAgents { .. } => Ok(Response::Agents(vec![])),
            Request::ListPermissions { .. } => Ok(Response::Permissions(vec![])),
            Request::AuthStatus => Ok(Response::AuthStatus(vec![])),
            Request::ListModels { .. } => Ok(Response::Models(vec![])),
            Request::ListProviders { .. } => {
                let n = {
                    let mut l = self.lists.lock();
                    *l += 1;
                    *l
                };
                if n == 1 {
                    // The daemon read its state, then an event went out, then this answer is delivered.
                    let (tx, rx) = oneshot::channel();
                    self.held.lock().push(tx);
                    return Box::pin(async move { rx.await.unwrap_or_else(|_| Err("dropped".into())) });
                }
                Ok(Response::Providers(self.fresh.lock().clone()))
            }
            other => Err(format!("unsupported: {other:?}")),
        };
        Box::pin(async move { resp })
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> {
        let (tx, rx) = mpsc::unbounded();
        let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
        self.subs.lock().push(tx);
        rx
    }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "slow-list" }
}

#[gpui::test]
fn a_list_answer_that_an_event_overtook_does_not_roll_the_page_back(cx: &mut TestAppContext) {
    let provider = |keys: ProviderKeys| ProviderState {
        id: ProviderId::OpenRouter,
        name: "OpenRouter".into(),
        kind: ProviderKind::Gateway,
        entry: None,
        keys,
        reach: Reach::Direct,
        models: None,
        note: None,
    };
    let slot = KeySlot { id: "default".into(), label: "Default".into(), source: KeySource::Stored, hint: "…beef".into(), created_ms: 1, last_used_ms: None, last_check: None };
    let with_key = provider(ProviderKeys { slots: vec![slot], active: Some("default".into()), ..Default::default() });
    let without = provider(ProviderKeys::default());

    let src = Arc::new(SlowList { subs: Default::default(), held: Default::default(), lists: Mutex::new(0), fresh: Mutex::new(vec![with_key.clone()]) });
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |_| !src.held.lock().is_empty());

    // The key is stored while the first list is on its way; the event is applied, then the stale list arrives.
    for tx in src.subs.lock().iter() {
        let _ = tx.unbounded_send(SourceEvent::Event(Event::ProviderChanged(with_key.clone())));
    }
    pump(cx, &store, |s| s.provider(&ProviderId::OpenRouter).is_some_and(|p| p.keys.has_key()));
    let tx = src.held.lock().pop().unwrap();
    let _ = tx.send(Ok(Response::Providers(vec![without])));

    pump(cx, &store, |s| s.providers.loaded);
    assert_eq!(*src.lists.lock(), 2, "the overtaken answer was asked for again");
    store.read_with(cx, |s, _| assert!(s.provider(&ProviderId::OpenRouter).unwrap().keys.has_key(), "the key survives"));
}

#[gpui::test]
fn the_mock_lists_openrouter_models_with_every_kind_of_capability(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let t = store.update(cx, |s, cx| s.list_models(Some(ProviderId::OpenRouter), cx));
    let models = run(cx, t).unwrap();
    assert!(models.len() >= 28 && models.iter().all(|m| m.provider == ProviderId::OpenRouter));
    let has = |f: &dyn Fn(&ModelInfo) -> bool| models.iter().any(f);
    let r = |m: &ModelInfo| m.caps.reasoning.clone();
    assert!(has(&|m| r(m).efforts.len() == 5 && r(m).can_disable), "low..max");
    assert!(has(&|m| r(m).efforts == ["low", "medium", "high"]), "three levels");
    assert!(has(&|m| r(m).supported && r(m).efforts.is_empty() && r(m).can_disable), "a switch only");
    assert!(has(&|m| r(m).mandatory), "reasoning that cannot be turned off");
    assert!(has(&|m| m.caps.fast.is_some()) && has(&|m| m.caps.fast.is_none()));
    assert!(has(&|m| m.caps.tools == Some(false)));
    assert!(has(&|m| m.caps.price.as_ref().is_some_and(|p| p.is_free())));
    // The whole list is not cached over the all-providers list the picker uses.
    assert!(store.read_with(cx, |s, _| s.models.iter().all(|m| m.provider != ProviderId::OpenRouter)));
    let t = store.update(cx, |s, cx| s.list_models(Some(hosted("deepseek")), cx));
    assert!(!run(cx, t).unwrap().is_empty());
}

#[gpui::test]
fn the_google_signin_row_is_signed_in_and_takes_no_key(cx: &mut TestAppContext) {
    let (src, store) = connected(cx);
    let cloud = hosted("google-cloud");
    store.read_with(cx, |s, _| {
        let p = s.provider(&cloud).expect("the Google sign-in row is listed");
        assert_eq!(p.name, "Google Cloud (signed in)");
        assert!(p.entry.as_ref().is_some_and(|e| e.uses_google_adc()));
        assert_eq!(p.reach, Reach::Subscription, "a sign-in, so old UIs still parse it");
        assert!(p.keys.slots.is_empty() && p.keys.signin_available);
        assert_eq!(p.keys.signed_in.as_ref().and_then(|si| si.account.as_deref()), Some("you@example.com · project demo-project"));
        let adk = s.provider(&hosted("google-adk")).expect("the ADK row is listed");
        assert!(adk.keys.signed_in.is_none() && adk.note.as_deref().is_some_and(|n| n.contains("mlc adk install")));
        // The key rows stay what they were.
        assert!(s.provider(&hosted("google-vertex")).is_some_and(|p| p.keys.signed_in.is_none()));
    });

    // A key is refused with the daemon's sentence, quietly.
    let t = store.update(cx, |s, cx| s.set_key(cloud.clone(), None, None, "AQ.not-a-sign-in-0123456789".into(), false, cx));
    let err = run(cx, t).unwrap_err();
    assert_eq!(err, "Google Cloud uses your Google sign-in, not a key. Run `agents-cli login -i` or `gcloud auth application-default login`.");
    assert!(!err.contains("AQ."), "the key is never echoed");

    // "Test sign-in" answers with who is signed in and records nothing on a slot.
    let t = store.update(cx, |s, cx| s.test_key(cloud.clone(), None, cx));
    assert_eq!(run(cx, t).unwrap(), "Signed in · you@example.com · project demo-project");
    store.read_with(cx, |s, _| {
        assert!(s.provider(&cloud).unwrap().keys.slots.is_empty());
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
    });

    // Its models come from the sign-in (image models included for image children).
    let t = cx.foreground_executor().spawn(src.call(Request::ListModels { provider: Some(cloud.clone()) }));
    let models = match run(cx, t).unwrap() {
        Response::Models(m) => m,
        other => panic!("{other:?}"),
    };
    assert!(models.iter().any(|m| m.id == "gemini-3.5-flash") && models.iter().any(|m| m.id.contains("-image")), "{models:?}");
}
