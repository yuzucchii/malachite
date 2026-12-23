//! AppStore room and agent management, project files, capability gating and
//! UI preferences, on gpui's TestAppContext (MockSource, and a fake daemon
//! that doesn't implement the management requests yet).

use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::*;
use mlc_ui_state::*;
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
    // No permission requests: nothing waits on a real thread.
    Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }))
}

fn agent_named(store: &AppStore, name: &str) -> AgentInfo { store.agents.values().find(|a| a.spec.name == name).cloned().unwrap() }

fn loaded(cx: &mut TestAppContext, store: &Entity<AppStore>, room: Room) {
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    pump(cx, store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));
}

#[gpui::test]
fn store_forks_renames_clears_and_removes(cx: &mut TestAppContext) {
    let src = mock();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4);
    let atlas = store.read_with(cx, |s, _| agent_named(s, "Atlas"));
    let room = atlas.room;
    loaded(cx, &store, room);
    let original = store.read_with(cx, |s, _| s.messages(room).len());
    assert!(original > 0);

    // ── fork: a sibling channel with a copy of Atlas, selected ──
    let t = store.update(cx, |s, cx| s.fork_room(room, None, None, true, None, cx));
    let fork = run(cx, t).unwrap();
    assert_eq!(fork.agents.len(), 1);
    assert_eq!(fork.agents[0].0, atlas.id);
    let copy = fork.agents[0].1;
    pump(cx, &store, |s| s.selected_room == Some(fork.room) && s.history(fork.room).is_some_and(|h| h.load == LoadState::Loaded));
    store.read_with(cx, |s, _| {
        assert_eq!(s.channel(fork.room.channel).map(|c| c.name.as_str()), Some("general-fork"));
        assert_eq!(s.agents[&copy].spec.name, "Atlas-copy");
        assert_eq!(s.agents[&copy].room, fork.room);
        // The copies and mlcd's closing "Forked from …" notice (not counted).
        assert_eq!(s.messages(fork.room).len() as u32, (fork.copied + 1).min(HISTORY_PAGE));
        let notice = s.messages(fork.room).last().unwrap();
        assert_eq!(notice.author, Author::System);
        assert!(notice.text().starts_with("Forked from #general: "), "{}", notice.text());
        assert!(s.messages(fork.room).iter().all(|m| m.author != Author::Agent(atlas.id)), "authors are remapped");
    });

    // ── rename by surface ──
    let t = store.update(cx, |s, cx| s.rename(&Surface::Room(fork.room), "experiments".into(), cx));
    run(cx, t).unwrap();
    let t = store.update(cx, |s, cx| s.rename(&Surface::Agent(copy), "Scout".into(), cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| {
        assert_eq!(s.channel(fork.room.channel).unwrap().name, "experiments");
        assert_eq!(s.agents[&copy].spec.name, "Scout");
        assert!(!s.can_rename(&Surface::Workspace) && !s.can_remove(&Surface::Layout));
        assert!(s.can_rename(&Surface::Agent(copy)) && s.can_remove(&Surface::Message(room, MessageId::new())));
    });
    let t = store.update(cx, |s, cx| s.rename(&Surface::Workspace, "x".into(), cx));
    assert!(run(cx, t).unwrap_err().contains("can't rename"));

    // ── model switch ──
    let t = store.update(cx, |s, cx| s.configure_agent(copy, ProviderId::Xai, "grok-4".into(), Some(Some("high".into())), cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| {
        let spec = &s.agents[&copy].spec;
        assert_eq!((&spec.provider, spec.model.as_str(), spec.reasoning_effort.as_deref()), (&ProviderId::Xai, "grok-4", Some("high")));
    });

    // ── delete one message, then clear the original room (selecting a room
    // evicts the previous one) ──
    loaded(cx, &store, room);
    let victim = store.read_with(cx, |s, _| s.messages(room).last().unwrap().id);
    let t = store.update(cx, |s, cx| s.remove(&Surface::Message(room, victim), cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| assert!(s.message(room, victim).is_none()));
    let t = store.update(cx, |s, cx| s.clear_room(room, cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| {
        assert!(s.messages(room).is_empty());
        assert!(s.agents.contains_key(&atlas.id), "clearing keeps the agent");
    });
    loaded(cx, &store, fork.room);
    assert!(store.read_with(cx, |s, _| !s.messages(fork.room).is_empty()), "the fork keeps its copy");

    // ── remove the copy: its messages keep its name ──
    let t = store.update(cx, |s, cx| s.remove(&Surface::Agent(copy), cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| {
        assert!(!s.agents.contains_key(&copy));
        assert_eq!(s.author_name(Author::Agent(copy)), "Scout");
    });

    // ── delete a selected forum post: deselected, its agent goes too ──
    let bolt = store.read_with(cx, |s, _| agent_named(s, "Bolt"));
    let post = bolt.room;
    loaded(cx, &store, post);
    let t = store.update(cx, |s, cx| s.rename(&Surface::Room(post), "Flaky reconnect".into(), cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| assert_eq!(s.thread(post.channel, post.thread.unwrap()).unwrap().title, "Flaky reconnect"));
    let t = store.update(cx, |s, cx| s.remove(&Surface::Room(post), cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| {
        assert_eq!(s.selected_room, None);
        assert!(s.thread(post.channel, post.thread.unwrap()).is_none());
        assert!(!s.agents.contains_key(&bolt.id));
        assert!(s.pending_permissions(None).iter().all(|p| p.agent != bolt.id));
    });

    // ── errors are reported ──
    let t = store.update(cx, |s, cx| s.remove_agent(AgentId::new(), cx));
    assert!(run(cx, t).is_err());
    assert!(store.read_with(cx, |s, _| s.last_error.is_some()));
    assert!(store.read_with(cx, |s, _| s.can(ManageAction::RemoveAgent)), "a NotFound doesn't disable the action");
}

#[gpui::test]
fn store_reads_project_files_quietly(cx: &mut TestAppContext) {
    let src = mock();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2);
    let cat = store.read_with(cx, |s, _| s.categories[0].id);
    let t = store.update(cx, |s, cx| s.list_files(cat, None, cx));
    let files = run(cx, t).unwrap();
    assert!(files.iter().any(|f| f.path == "README.md") && files.iter().any(|f| f.path == "crates/mlc-cli/src/main.rs"), "{files:?}");
    let t = store.update(cx, |s, cx| s.read_file(cat, "README.md".into(), None, None, cx));
    assert!(run(cx, t).unwrap().text.unwrap().starts_with("# malachite"));
    let t = store.update(cx, |s, cx| s.read_file(cat, "src/main.rs".into(), None, None, cx));
    assert!(run(cx, t).unwrap_err().contains("is not a file on main"));
    let t = store.update(cx, |s, cx| s.outline(cat, "crates/mlc-client/src/lib.rs".into(), cx));
    assert_eq!(run(cx, t).unwrap().iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), ["Client", "status"]);
    let t = store.update(cx, |s, cx| s.grep(cat, "fn status".into(), 10, cx));
    assert_eq!(run(cx, t).unwrap().len(), 2);
    store.read_with(cx, |s, _| {
        assert!(s.last_error.is_none(), "file errors are returned, not raised");
        assert!(s.can(ManageAction::ReadFile));
    });
}

#[gpui::test]
fn store_preferences_persist_through_settings(cx: &mut TestAppContext) {
    let src = mock();
    src.handle(Request::SetSetting { key: FAVORITE_MODELS_SETTING.into(), value: serde_json::json!(["gpt-5-codex"]) }).unwrap();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty());
    store.read_with(cx, |s, _| {
        assert_eq!(s.prefs.favorite_models, ["gpt-5-codex"], "loaded with the first refetch");
        assert_eq!(s.prefs.preferred_provider, None);
    });
    let now = store.update(cx, |s, cx| s.toggle_favorite_model("sonnet", cx));
    assert!(now);
    store.update(cx, |s, cx| s.set_preferred_provider(Some(ProviderId::Xai), cx));
    cx.run_until_parked();
    let setting = |key: &str| match src.handle(Request::GetSetting { key: key.into() }).unwrap() {
        Response::Setting(value) => value,
        other => panic!("{other:?}"),
    };
    assert_eq!(setting(FAVORITE_MODELS_SETTING), Some(serde_json::json!(["gpt-5-codex", "sonnet"])));
    assert_eq!(setting(PREFERRED_PROVIDER_SETTING), Some(serde_json::to_value(Some(ProviderId::Xai)).unwrap()));

    // Session-only preferences, forgotten with the agent.
    let atlas = store.read_with(cx, |s, _| agent_named(s, "Atlas"));
    let accounts = store.read_with(cx, |s, _| ModelAccount::from_auth(&s.auth));
    assert!(!accounts.is_empty());
    store.update(cx, |s, cx| {
        s.set_model_accounts(accounts.clone(), cx);
        s.assign_account(atlas.id, Some(accounts[0].id), cx);
        s.set_fast(atlas.id, true, cx);
    });
    store.read_with(cx, |s, _| {
        assert_eq!(s.prefs.agent_accounts.get(&atlas.id), Some(&accounts[0].id));
        assert!(s.prefs.fast_agents.contains(&atlas.id));
    });
    // An account that goes away takes its assignments along.
    store.update(cx, |s, cx| s.set_model_accounts(vec![], cx));
    store.read_with(cx, |s, _| assert!(s.prefs.agent_accounts.is_empty()));
    let t = store.update(cx, |s, cx| s.remove_agent(atlas.id, cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| assert!(!s.prefs.fast_agents.contains(&atlas.id)));
}

/// A daemon from before the GUI port: management requests are answered
/// "not available yet" or "unsupported request".
struct OldDaemon {
    cat: Category,
    chan: Channel,
    subs: parking_lot::Mutex<Vec<futures::channel::mpsc::UnboundedSender<SourceEvent>>>,
}

impl OldDaemon {
    fn send(&self, ev: SourceEvent) {
        for tx in self.subs.lock().iter() {
            let _ = tx.unbounded_send(ev.clone());
        }
    }
}

impl DataSource for OldDaemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let resp = match request {
            Request::ListCategories => Ok(Response::Categories(vec![self.cat.clone()])),
            Request::ListChannels { .. } => Ok(Response::Channels(vec![self.chan.clone()])),
            Request::ListThreads { .. } => Ok(Response::Threads(vec![])),
            Request::ListAgents { .. } => Ok(Response::Agents(vec![])),
            Request::ListPermissions { .. } => Ok(Response::Permissions(vec![])),
            Request::AuthStatus => Ok(Response::AuthStatus(vec![])),
            Request::ListModels { .. } => Ok(Response::Models(vec![])),
            Request::History { .. } => Ok(Response::Messages(vec![])),
            Request::ClearRoom { .. } => Err("BadRequest: not available yet in this mlcd".to_string()),
            Request::ListFiles { .. } => Err("unsupported request `list_files`".to_string()),
            Request::RemoveAgent { .. } => Err("NotFound: agent".to_string()),
            other => Err(format!("unsupported: {other:?}")),
        };
        Box::pin(async move { resp })
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
        self.subs.lock().push(tx);
        rx
    }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "old-mlcd" }
}

#[gpui::test]
fn capabilities_degrade_on_an_older_daemon(cx: &mut TestAppContext) {
    let cat = Category { id: CategoryId::new(), name: "p".into(), root: "/tmp".into(), position: 0, created_ms: 1 };
    let chan = Channel { id: ChannelId::new(), category: cat.id, name: "general".into(), kind: ChannelKind::Text, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None };
    let room = Room::channel(chan.id);
    let src = Arc::new(OldDaemon { cat: cat.clone(), chan, subs: Default::default() });
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.categories.len() == 1);
    // The connect probe got "unsupported request `list_files`", not mlcd's
    // "older than the client": that speaks only for ListFiles, learned below.
    store.read_with(cx, |s, _| assert!(s.can(ManageAction::ClearRoom) && s.can(ManageAction::ListFiles)));

    // Quiet: no error toast, but the explorer can tell it is unavailable.
    let t = store.update(cx, |s, cx| s.list_files(cat.id, None, cx));
    assert!(run(cx, t).is_err());
    store.read_with(cx, |s, _| {
        assert!(!s.can(ManageAction::ListFiles));
        assert!(s.last_error.is_none());
    });
    let t = store.update(cx, |s, cx| s.clear_room(room, cx));
    assert!(run(cx, t).is_err());
    store.read_with(cx, |s, _| {
        assert!(!s.can(ManageAction::ClearRoom));
        assert!(s.can(ManageAction::DeleteMessage), "only the refused action");
        assert!(s.last_error.as_deref().is_some_and(|e| e.contains("not available yet")));
    });
    // A plain error says nothing about support.
    let t = store.update(cx, |s, cx| s.remove_agent(AgentId::new(), cx));
    assert!(run(cx, t).is_err());
    assert!(store.read_with(cx, |s, _| s.can(ManageAction::RemoveAgent)));

    // After a reconnect (maybe to an upgraded daemon) it is asked again.
    src.send(SourceEvent::Connection(ConnectionState::Disconnected { error: "gone".into() }));
    src.send(SourceEvent::Connection(ConnectionState::Connected));
    pump(cx, &store, |s| s.connection.is_connected() && s.can(ManageAction::ClearRoom) && s.can(ManageAction::ListFiles));
}

/// What an mlcd from before the management requests answers to any of them
/// (`mlc-daemon/src/server.rs`: it can't decode the request).
const OLDER_MLCD: &str = "BadRequest: unsupported request (unknown variant); this mlcd 0.1.0 is older than the client";

/// A daemon that answers the capability probe (`ListFiles` of the nil project)
/// as an older mlcd while `old` is set, else as a current one (`NotFound`).
/// While `hold` is set, listings wait until the test answers them (`answer`).
/// Records every `ListFiles`.
struct Probed {
    cat: Category,
    chan: Channel,
    old: std::sync::atomic::AtomicBool,
    hold: std::sync::atomic::AtomicBool,
    held: parking_lot::Mutex<Vec<futures::channel::oneshot::Sender<Result<Response, String>>>>,
    listings: parking_lot::Mutex<Vec<Request>>,
    subs: parking_lot::Mutex<Vec<futures::channel::mpsc::UnboundedSender<SourceEvent>>>,
}

impl Probed {
    fn new(old: bool) -> Arc<Self> {
        let cat = Category { id: CategoryId::new(), name: "p".into(), root: "/tmp".into(), position: 0, created_ms: 1 };
        let chan = Channel { id: ChannelId::new(), category: cat.id, name: "general".into(), kind: ChannelKind::Text, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None };
        Arc::new(Probed {
            cat,
            chan,
            old: old.into(),
            hold: false.into(),
            held: Default::default(),
            listings: Default::default(),
            subs: Default::default(),
        })
    }

    fn set_old(&self, old: bool) { self.old.store(old, std::sync::atomic::Ordering::SeqCst) }

    fn listings(&self) -> usize { self.listings.lock().len() }

    /// Answer the oldest held listing.
    fn answer(&self, old: bool) {
        let tx = self.held.lock().remove(0);
        let _ = tx.send(if old { Err(OLDER_MLCD.into()) } else { Err(format!("NotFound: category {} not found", CategoryId::nil())) });
    }

    fn reconnect(&self) {
        for ev in [ConnectionState::Disconnected { error: "gone".into() }, ConnectionState::Connected] {
            for tx in self.subs.lock().iter() {
                let _ = tx.unbounded_send(SourceEvent::Connection(ev.clone()));
            }
        }
    }
}

impl DataSource for Probed {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let resp = match request {
            Request::ListCategories => Ok(Response::Categories(vec![self.cat.clone()])),
            Request::ListChannels { .. } => Ok(Response::Channels(vec![self.chan.clone()])),
            Request::ListThreads { .. } => Ok(Response::Threads(vec![])),
            Request::ListAgents { .. } => Ok(Response::Agents(vec![])),
            Request::ListPermissions { .. } => Ok(Response::Permissions(vec![])),
            Request::AuthStatus => Ok(Response::AuthStatus(vec![])),
            Request::ListModels { .. } => Ok(Response::Models(vec![])),
            Request::History { .. } => Ok(Response::Messages(vec![])),
            req @ Request::ListFiles { .. } => {
                self.listings.lock().push(req);
                if self.hold.load(std::sync::atomic::Ordering::SeqCst) {
                    let (tx, rx) = futures::channel::oneshot::channel();
                    self.held.lock().push(tx);
                    return Box::pin(async move { rx.await.unwrap_or_else(|_| Err("dropped".into())) });
                }
                if self.old.load(std::sync::atomic::Ordering::SeqCst) {
                    Err(OLDER_MLCD.to_string())
                } else {
                    Err(format!("NotFound: category {} not found", CategoryId::nil()))
                }
            }
            // An mlcd that can't decode a request it has never heard of (here: channel icons).
            Request::SetChannelIcon { .. } => Err(OLDER_MLCD.to_string()),
            other => Err(format!("unsupported: {other:?}")),
        };
        Box::pin(async move { resp })
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
        self.subs.lock().push(tx);
        rx
    }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "probed" }
}

fn capable(s: &AppStore) -> [bool; ManageAction::ALL.len()] { ManageAction::ALL.map(|a| s.can(a)) }

#[gpui::test]
fn the_connect_probe_finds_an_older_mlcd(cx: &mut TestAppContext) {
    let src = Probed::new(true);
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.categories.len() == 1);
    store.read_with(cx, |s, _| {
        assert_eq!(capable(s), [false; ManageAction::ALL.len()], "every management action is off before anyone tries one");
        assert!(s.last_error.is_none(), "the probe is never a toast: {:?}", s.last_error);
        let (room, post) = (Room::channel(src.chan.id), Room::thread(src.chan.id, ThreadId::new()));
        assert!(!s.can_rename(&Surface::Room(post)) && !s.can_remove(&Surface::Room(post)));
        assert!(!s.can_remove(&Surface::Message(room, MessageId::new())));
        assert!(s.can_rename(&Surface::Room(room)) && s.can_remove(&Surface::Room(room)), "channels need no new request");
        assert!(!s.can_replicate(&Surface::Room(room), true), "no fork");
        assert!(s.can_replicate(&Surface::Room(room), false), "clones need no new request");
    });
    // One read-only probe: a listing of a project that cannot exist.
    assert_eq!(*src.listings.lock(), [Request::ListFiles { category: CategoryId::nil(), branch: None }]);
}

#[gpui::test]
fn the_connect_probe_keeps_a_current_source_capable(cx: &mut TestAppContext) {
    let src = Probed::new(false);
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.categories.len() == 1);
    assert_eq!(src.listings(), 1);
    store.read_with(cx, |s, _| {
        assert_eq!(capable(s), [true; ManageAction::ALL.len()]);
        assert!(s.last_error.is_none(), "the probe's NotFound is not a toast: {:?}", s.last_error);
    });

    // The mock answers the probe NotFound too.
    let store = cx.update(|cx| AppStore::init(mock(), cx));
    pump(cx, &store, |s| s.categories.len() == 2);
    store.read_with(cx, |s, _| {
        assert_eq!(capable(s), [true; ManageAction::ALL.len()]);
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
    });
}

#[gpui::test]
fn a_reconnect_resets_capabilities_and_probes_again(cx: &mut TestAppContext) {
    let src = Probed::new(true);
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.categories.len() == 1 && !s.can(ManageAction::ForkRoom));

    // Upgraded meanwhile: everything comes back.
    src.set_old(false);
    src.reconnect();
    pump(cx, &store, |s| s.connection.is_connected() && s.can(ManageAction::ForkRoom));
    store.read_with(cx, |s, _| assert_eq!(capable(s), [true; ManageAction::ALL.len()]));
    assert_eq!(src.listings(), 2);

    // Downgraded: off again.
    src.set_old(true);
    src.reconnect();
    pump(cx, &store, |s| s.connection.is_connected() && !s.can(ManageAction::ForkRoom));
    store.read_with(cx, |s, _| assert_eq!(capable(s), [false; ManageAction::ALL.len()]));
    assert_eq!(src.listings(), 3);
}

#[gpui::test]
fn the_probe_answer_is_one_change_and_a_stale_one_is_ignored(cx: &mut TestAppContext) {
    let src = Probed::new(false);
    src.hold.store(true, std::sync::atomic::Ordering::SeqCst);
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.categories.len() == 1);
    let notified = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = notified.clone();
    let _observer = cx.update(|cx| cx.observe(&store, move |_, _| count.set(count.get() + 1)));

    // Until the probe answers, everything stays available.
    assert_eq!(src.listings(), 1);
    store.read_with(cx, |s, _| assert_eq!(capable(s), [true; ManageAction::ALL.len()]));

    // A newer connection starts before the first probe answers.
    src.reconnect();
    cx.run_until_parked();
    assert_eq!(src.listings(), 2);
    let before = store.read_with(cx, |s, _| s.revision);
    notified.set(0);
    src.answer(true); // the first connection's probe: stale
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert_eq!(capable(s), [true; ManageAction::ALL.len()], "an answer from an older connection is ignored");
        assert_eq!(s.revision, before);
    });
    assert_eq!(notified.get(), 0);

    // The current connection's probe: one revision bump, one notify.
    src.answer(true);
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert_eq!(capable(s), [false; ManageAction::ALL.len()]);
        assert_eq!(s.revision, before + 1);
        assert_eq!(s.meta_revision, s.revision, "menus see it");
    });
    assert_eq!(notified.get(), 1);
}

#[gpui::test]
fn store_replicates_with_and_without_history(cx: &mut TestAppContext) {
    let src = mock();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4);
    let (atlas, quill) = store.read_with(cx, |s, _| (agent_named(s, "Atlas"), agent_named(s, "Quill")));

    // Structure only: an empty sibling channel with a copy of the agent.
    let t = store.update(cx, |s, cx| s.replicate(&Surface::Room(atlas.room), false, cx));
    let copy = run(cx, t).unwrap();
    pump(cx, &store, |s| s.selected_room == Some(copy) && s.history(copy).is_some_and(|h| h.load == LoadState::Loaded));
    store.read_with(cx, |s, _| {
        assert_eq!(s.channel(copy.channel).unwrap().name, "general-copy");
        assert!(s.messages(copy).is_empty());
        let a = s.agent_in_room(copy).unwrap();
        assert_eq!((a.spec.name.as_str(), &a.spec.model), ("Atlas-copy", &atlas.spec.model));
    });
    // Again: the next free names.
    let t = store.update(cx, |s, cx| s.replicate(&Surface::Agent(atlas.id), false, cx));
    let again = run(cx, t).unwrap();
    pump(cx, &store, |s| s.agent_in_room(again).is_some());
    store.read_with(cx, |s, _| {
        assert_eq!(s.channel(again.channel).unwrap().name, "general-copy-2");
        assert_eq!(s.agent_in_room(again).unwrap().spec.name, "Atlas-copy-2");
    });

    // A forum post, structure only.
    let bolt = store.read_with(cx, |s, _| agent_named(s, "Bolt"));
    let t = store.update(cx, |s, cx| s.replicate(&Surface::Room(bolt.room), false, cx));
    let post = run(cx, t).unwrap();
    pump(cx, &store, |s| s.agent_in_room(post).is_some());
    store.read_with(cx, |s, _| {
        assert_eq!(post.channel, bolt.room.channel);
        assert_eq!(s.thread(post.channel, post.thread.unwrap()).unwrap().title, "Fix flaky socket reconnect test (copy)");
        assert_eq!(s.agent_in_room(post).unwrap().spec.name, "Bolt-copy");
    });

    // With history, up to a message.
    loaded(cx, &store, quill.room);
    let (second, total) = store.read_with(cx, |s, _| (s.messages(quill.room)[1].id, s.messages(quill.room).len()));
    assert!(total > 2);
    let t = store.update(cx, |s, cx| s.replicate(&Surface::Message(quill.room, second), true, cx));
    let fork = run(cx, t).unwrap();
    pump(cx, &store, |s| s.selected_room == Some(fork) && s.history(fork).is_some_and(|h| h.load == LoadState::Loaded));
    store.read_with(cx, |s, _| {
        // At most the first two messages, then the fork notice.
        let (notice, copies) = s.messages(fork).split_last().unwrap();
        assert!(copies.len() <= 2 && !copies.is_empty());
        assert_eq!((notice.author, notice.text().starts_with("Forked from #parser-rewrite: ")), (Author::System, true));
        assert!(s.can_replicate(&Surface::Message(fork, second), true));
        assert!(!s.can_replicate(&Surface::Project(s.categories[0].id), false));
    });
    let t = store.update(cx, |s, cx| s.replicate(&Surface::Workspace, false, cx));
    assert!(run(cx, t).unwrap_err().contains("can't copy"));
}

/// The built-in `@chordinator` (every mlcd project has one) is never copied:
/// no "Clone agent" or "Fork with conversation" row, and a direct call errors
/// before anything is created (it used to make an empty `<channel>-copy`).
#[gpui::test]
fn the_builtin_agent_is_never_replicated(cx: &mut TestAppContext) {
    let src = mock();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4);
    let atlas = store.read_with(cx, |s, _| agent_named(s, "Atlas"));
    // The mock has no coordinator: announce one in #general, as mlcd would.
    let chordinator = AgentInfo {
        id: AgentId::new(),
        spec: AgentSpec { name: "Chordinator".into(), ..atlas.spec.clone() },
        branch: "agent/chordinator".into(),
        created_ms: atlas.created_ms + 1,
        ..atlas.clone()
    };
    src.emit(Event::AgentUpserted(chordinator.clone()));
    pump(cx, &store, |s| s.agents.contains_key(&chordinator.id));
    let target = Surface::Agent(chordinator.id);
    store.read_with(cx, |s, _| {
        assert!(!s.can_replicate(&target, false), "no Clone agent row");
        assert!(!s.can_replicate(&target, true), "no Fork with conversation row");
        assert!(s.can_replicate(&Surface::Agent(atlas.id), false) && s.can_replicate(&Surface::Agent(atlas.id), true), "other agents are copied");
        assert!(s.can_replicate(&Surface::Room(atlas.room), false), "and so is the coordinator's room (without it)");
    });
    let channels = |s: &AppStore| s.channels_of(atlas.category).iter().map(|c| c.name.clone()).collect::<Vec<_>>();
    let agents = |s: &AppStore| s.agents.len();
    let (before, selected, agent_count) = store.read_with(cx, |s, _| (channels(s), s.selected_room, agents(s)));
    for history in [false, true] {
        let t = store.update(cx, |s, cx| s.replicate(&target, history, cx));
        let err = run(cx, t).unwrap_err();
        assert!(err.contains("@chordinator is built in"), "history {history}: {err}");
    }
    store.read_with(cx, |s, _| {
        assert_eq!(channels(s), before, "no empty copy channel");
        assert_eq!(s.selected_room, selected);
        assert_eq!(agents(s), agent_count, "no agent copy");
    });
    let Response::Channels(listed) = src.handle(Request::ListChannels { category: atlas.category }).unwrap() else { panic!() };
    assert_eq!(listed.len(), before.len(), "the source made nothing either");
}

// ───────────────────────────── channel icons ─────────────────────────────

fn text_and_forum(store: &AppStore) -> (Channel, Channel) {
    let all: Vec<Channel> = store.categories.iter().flat_map(|c| store.channels_of(c.id).to_vec()).collect();
    let text = all.iter().find(|c| c.kind == ChannelKind::Text).cloned().expect("a text channel");
    let forum = all.iter().find(|c| c.kind == ChannelKind::Forum).cloned().expect("a forum");
    (text, forum)
}

#[gpui::test]
fn a_channel_icon_is_changed_part_by_part_and_refused_for_forums(cx: &mut TestAppContext) {
    let store = cx.update(|cx| AppStore::init(mock(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4);
    let (text, forum) = store.read_with(cx, |s, _| text_and_forum(s));
    store.read_with(cx, |s, _| {
        assert_eq!((text.icon.as_deref(), text.icon_color.as_deref()), (None, None), "the seed is plain");
        assert!(s.can_set_channel_icon(text.id) && !s.can_set_channel_icon(forum.id), "forums keep their icon");
        assert!(!s.can_set_channel_icon(ChannelId::new()), "an unknown channel");
    });
    let revision = store.read_with(cx, |s, _| s.meta_revision);
    let look = |cx: &mut TestAppContext| store.read_with(cx, |s, _| {
        let ch = s.channel(text.id).unwrap();
        (ch.icon.clone(), ch.icon_color.clone())
    });
    let named = |icon: &str, color: &str| (Some(icon.to_owned()), Some(color.to_owned()));
    let set = |cx: &mut TestAppContext, icon: Option<Option<&str>>, color: Option<Option<&str>>| {
        let t = store.update(cx, |s, cx| s.set_channel_icon(text.id, icon.map(|n| n.map(Into::into)), color.map(|n| n.map(Into::into)), cx));
        run(cx, t)
    };

    set(cx, Some(Some("rocket-launch")), Some(Some("teal"))).unwrap();
    assert_eq!(look(cx), named("rocket-launch", "teal"));
    store.read_with(cx, |s, _| {
        assert_eq!(s.channel(text.id).unwrap().name, text.name, "only the look changed");
        assert!(s.meta_revision != revision, "views that render navigation metadata are told");
    });

    // A part left out is kept, so a change made elsewhere to the other part is not undone.
    set(cx, None, Some(Some("pink"))).unwrap();
    assert_eq!(look(cx), named("rocket-launch", "pink"));
    set(cx, Some(Some("bug")), None).unwrap();
    assert_eq!(look(cx), named("bug", "pink"));
    // `Some(None)` is the default for that part alone.
    set(cx, Some(None), None).unwrap();
    assert_eq!(look(cx), (None, Some("pink".to_owned())));
    set(cx, None, Some(None)).unwrap();
    assert_eq!(look(cx), (None, None));

    // The source says no to a forum and to a name it doesn't know; the channel stays as it was.
    let t = store.update(cx, |s, cx| s.set_channel_icon(forum.id, Some(Some("bug".into())), None, cx));
    assert!(run(cx, t).unwrap_err().contains("forum"));
    let t = store.update(cx, |s, cx| s.set_channel_icon(text.id, Some(Some("not-an-icon".into())), None, cx));
    assert!(run(cx, t).unwrap_err().contains("icon"));
    store.read_with(cx, |s, _| {
        assert_eq!(s.channel(forum.id).unwrap().icon, None);
        assert_eq!(s.channel(text.id).unwrap().icon, None);
        assert!(s.can(ManageAction::SetChannelIcon), "a refusal for a bad request is not 'unsupported'");
    });
}

#[gpui::test]
fn another_client_changing_an_icon_reaches_the_store_by_event(cx: &mut TestAppContext) {
    let src = mock();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4);
    let (text, _) = store.read_with(cx, |s, _| text_and_forum(s));
    // Not through the store: as a second window or the CLI would.
    let request = Request::SetChannelIcon { id: text.id, icon: Some(Some("bug".into())), color: Some(Some("red".into())) };
    let answer = futures::executor::block_on(src.call(request));
    assert!(matches!(answer, Ok(Response::Channel(_))), "{answer:?}");
    pump(cx, &store, |s| s.channel(text.id).is_some_and(|c| c.icon.as_deref() == Some("bug") && c.icon_color.as_deref() == Some("red")));
    // A change of only the color by someone else leaves the icon this client shows.
    let request = Request::SetChannelIcon { id: text.id, icon: None, color: Some(Some("blue".into())) };
    futures::executor::block_on(src.call(request)).unwrap();
    pump(cx, &store, |s| s.channel(text.id).is_some_and(|c| c.icon.as_deref() == Some("bug") && c.icon_color.as_deref() == Some("blue")));
}

#[gpui::test]
fn an_mlcd_without_channel_icons_is_learned_from_the_first_refusal(cx: &mut TestAppContext) {
    // A daemon that has the ten management requests but not this later one: the connect probe can't
    // tell, so the action starts out available and turns off for this connection once refused.
    let src = Probed::new(false);
    let id = src.chan.id;
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.categories.len() == 1);
    store.read_with(cx, |s, _| assert!(s.can_set_channel_icon(id)));
    let t = store.update(cx, |s, cx| s.set_channel_icon(id, Some(Some("bug".into())), None, cx));
    assert!(run(cx, t).is_err());
    store.read_with(cx, |s, _| {
        assert!(!s.can(ManageAction::SetChannelIcon) && !s.can_set_channel_icon(id));
        assert!(s.can(ManageAction::ClearRoom), "only the refused action");
    });
}
