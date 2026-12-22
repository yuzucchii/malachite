//! AppStore entity smoke test on gpui's TestAppContext with a MockSource.

use gpui::TestAppContext;
use mlc_protocol::*;
use mlc_ui_state::*;
use std::sync::Arc;
use std::time::Duration;

fn pump(cx: &mut TestAppContext, store: &gpui::Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        // Mock agents run on real threads.
        std::thread::sleep(Duration::from_millis(5));
    }
    let dbg = store.read_with(cx, |s, _| format!("conn={:?} cats={} agents={} rooms={:?}", s.connection, s.categories.len(), s.agents.len(), s.rooms.values().map(|h| (h.load, h.messages.len(), h.error.clone())).collect::<Vec<_>>()));
    panic!("condition not reached: {dbg}");
}

#[gpui::test]
fn app_store_loads_selects_and_streams(cx: &mut TestAppContext) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 3 });
    let store = cx.update(|cx| AppStore::init(Arc::new(src), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty());
    let (room, _agent) = store.read_with(cx, |s, _| {
        assert!(s.connection.is_connected());
        assert_eq!(s.pending_permissions(None).len(), 1);
        assert!(!s.models.is_empty());
        let cat = s.categories[0].id;
        let general = s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id;
        let room = Room::channel(general);
        (room, s.agent_in_room(room).unwrap().id)
    });
    cx.update(|cx| assert_eq!(AppStore::global(cx), store));

    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    pump(cx, &store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));
    let first_len = store.read_with(cx, |s, _| s.messages(room).len());
    assert_eq!(first_len as u32, HISTORY_PAGE);

    let older = store.update(cx, |s, cx| s.load_older(room, cx));
    cx.run_until_parked();
    let added = cx.foreground_executor().block_test(older).unwrap();
    assert!(added > 0);

    // Actions that create structure select the new room. (Agent streaming is
    // covered by the reducer tests: mock agents run on real threads, which the
    // deterministic gpui test scheduler rejects.)
    let cat = store.read_with(cx, |s, _| s.categories[0].id);
    let t = store.update(cx, |s, cx| s.create_channel(cat, "new-chan".into(), ChannelKind::Text, None, cx));
    cx.run_until_parked();
    let ch = cx.foreground_executor().block_test(t).unwrap();
    let new_room = Room::channel(ch.id);
    store.read_with(cx, |s, _| {
        assert_eq!(s.selected_room, Some(new_room));
        assert_eq!(s.channels_of(cat).iter().filter(|c| c.id == ch.id).count(), 1);
    });
    pump(cx, &store, |s| s.history(new_room).is_some_and(|h| h.load == LoadState::Loaded));

    let sent = store.update(cx, |s, cx| s.send_message(new_room, "write the docs".into(), cx));
    cx.run_until_parked();
    let human = cx.foreground_executor().block_test(sent).unwrap();
    store.read_with(cx, |s, _| {
        assert_eq!(s.messages(new_room).len(), 1, "response + event are deduplicated");
        assert_eq!(s.messages(new_room)[0].id, human.id);
        assert!(!s.unread.contains_key(&new_room));
    });

    // Permission resolution through the store.
    let perm = store.read_with(cx, |s, _| s.pending_permissions(None)[0].id);
    let t = store.update(cx, |s, cx| s.resolve_permission(perm, true, PermissionScope::Once, None, cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    store.read_with(cx, |s, _| assert!(s.pending_permissions(None).is_empty()));

    // Errors are reported.
    let bad = store.update(cx, |s, cx| s.stop_agent(AgentId::new(), cx));
    cx.run_until_parked();
    assert!(cx.foreground_executor().block_test(bad).is_err());
    assert!(store.read_with(cx, |s, _| s.last_error.is_some()));
}

/// Minimal scripted source: one category/channel, a mutable server-side
/// history, and events pushed by the test.
struct FakeSource {
    cat: Category,
    chan: Channel,
    history: parking_lot::Mutex<Vec<Message>>,
    history_calls: parking_lot::Mutex<Vec<(Option<MessageId>, u32)>>,
    subs: parking_lot::Mutex<Vec<futures::channel::mpsc::UnboundedSender<SourceEvent>>>,
}

impl FakeSource {
    fn push(&self, ev: Event) {
        for tx in self.subs.lock().iter() {
            let _ = tx.unbounded_send(SourceEvent::Event(ev.clone()));
        }
    }
}

impl DataSource for FakeSource {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let resp = match request {
            Request::ListCategories => Response::Categories(vec![self.cat.clone()]),
            Request::ListChannels { .. } => Response::Channels(vec![self.chan.clone()]),
            Request::ListThreads { .. } => Response::Threads(vec![]),
            Request::ListAgents { .. } => Response::Agents(vec![]),
            Request::ListPermissions { .. } => Response::Permissions(vec![]),
            Request::AuthStatus => Response::AuthStatus(vec![]),
            Request::ListModels { .. } => Response::Models(vec![]),
            Request::History { before, limit, .. } => {
                self.history_calls.lock().push((before, limit));
                let h = self.history.lock();
                let end = before.and_then(|b| h.iter().position(|m| m.id == b)).unwrap_or(h.len());
                Response::Messages(h[end.saturating_sub(limit as usize)..end].to_vec())
            }
            other => return Box::pin(async move { Err(format!("unsupported: {other:?}")) }),
        };
        Box::pin(async move { Ok(resp) })
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
        self.subs.lock().push(tx);
        rx
    }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "fake" }
}

/// Regression: a message streaming while its room's history is loaded may end
/// up with lost/duplicated deltas; once it finishes the store refetches the
/// server copy and replaces it.
#[gpui::test]
fn app_store_refetches_raced_streaming_message(cx: &mut TestAppContext) {
    let cat = Category { id: CategoryId::new(), name: "p".into(), root: "/tmp".into(), position: 0, created_ms: 1 };
    let chan = Channel { id: ChannelId::new(), category: cat.id, name: "general".into(), kind: ChannelKind::Text, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None };
    let room = Room::channel(chan.id);
    let streaming = Message {
        id: MessageId::new(),
        category: cat.id,
        room,
        author: Author::System,
        created_ms: 10,
        parts: vec![Part::Text { text: "AB".into() }],
        status: MessageStatus::Streaming,
        place: Default::default(),
    };
    let src = Arc::new(FakeSource {
        cat: cat.clone(),
        chan,
        history: parking_lot::Mutex::new(vec![streaming.clone()]),
        history_calls: Default::default(),
        subs: Default::default(),
    });
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    cx.run_until_parked();
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    cx.run_until_parked();
    assert_eq!(store.read_with(cx, |s, _| s.message(room, streaming.id).unwrap().text()), "AB");

    // A delta that was already part of the snapshot arrives late: duplicated.
    let delta = |t: &str| Event::MessageDelta { id: streaming.id, category: cat.id, room, delta: PartDelta::Text { index: 0, text: t.into() } };
    src.push(delta("B"));
    src.push(delta("C"));
    cx.run_until_parked();
    assert_eq!(store.read_with(cx, |s, _| s.message(room, streaming.id).unwrap().text()), "ABBC");

    // The daemon persists the final message, then announces the finish.
    let mut fin = streaming.clone();
    fin.parts = vec![Part::Text { text: "ABC".into() }];
    fin.status = MessageStatus::Complete;
    *src.history.lock() = vec![fin.clone()];
    src.history_calls.lock().clear();
    src.push(Event::MessageFinished { id: streaming.id, category: cat.id, room, status: MessageStatus::Complete });
    cx.run_until_parked();
    assert_eq!(src.history_calls.lock().as_slice(), &[(None, REFRESH_PAGE)]);
    store.read_with(cx, |s, _| assert_eq!(s.message(room, streaming.id).unwrap(), &fin));
}

/// The sub-zero slice loads on connect, actions go through the store and
/// update it, and identical events do not notify observers.
#[gpui::test]
fn app_store_subzero_slice(cx: &mut TestAppContext) {
    use mlc_protocol::subzero::*;
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| AppStore::init(Arc::new(src.clone()), cx));
    pump(cx, &store, |s| s.subzero.is_connected() && !s.subzero.procs.is_empty() && s.subzero.budget.is_some());
    let (overdue, vite) = store.read_with(cx, |s, _| {
        let z = &s.subzero;
        assert!(z.daemon("mlcd").is_some());
        assert!(z.candidate_build().is_some());
        let att = z.attention();
        assert_eq!(att.len(), 2, "vite dev (unbounded) + overdue cargo test");
        let overdue = att.iter().find(|p| p.state == ProcState::Overdue).unwrap().key;
        let vite = att.iter().find(|p| p.lifetime == LifetimeKind::Unbounded).unwrap().key;
        (overdue, vite)
    });

    let notifications = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let n = notifications.clone();
    let _sub = cx.update(|cx| cx.observe(&store, move |_, _| n.set(n.get() + 1)));

    // Identical event: no notify.
    let p = store.read_with(cx, |s, _| s.subzero.proc(vite).unwrap().clone());
    src.emit(Event::Subzero(SzEvent::ProcUpdated(p.clone())));
    cx.run_until_parked();
    assert_eq!(notifications.get(), 0, "no change, no notify");
    let mut changed = p.clone();
    changed.mem_bytes += 1;
    src.emit(Event::Subzero(SzEvent::ProcUpdated(changed)));
    cx.run_until_parked();
    assert_eq!(notifications.get(), 1);

    // Extend the overdue process; acknowledge the unbounded one.
    let t = store.update(cx, |s, cx| s.sz_extend(overdue, Duration::from_secs(600), cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    let t = store.update(cx, |s, cx| s.sz_ack(vite, cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    store.read_with(cx, |s, _| {
        assert!(s.subzero.attention().is_empty(), "{:?}", s.subzero.attention());
        assert_eq!(s.subzero.proc(overdue).unwrap().state, ProcState::Running);
    });

    // Promote + kill.
    let t = store.update(cx, |s, cx| s.sz_promote(vite, "vite-dev".into(), cx));
    cx.run_until_parked();
    let d = cx.foreground_executor().block_test(t).unwrap().expect("daemon returned");
    assert_eq!(d.name, "vite-dev");
    store.read_with(cx, |s, _| assert!(s.subzero.daemon("vite-dev").is_some()));
    let t = store.update(cx, |s, cx| s.sz_kill(vite, cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    store.read_with(cx, |s, _| assert!(s.subzero.proc(vite).is_none()));

    // Daemons.
    let t = store.update(cx, |s, cx| s.daemon_enable("docs-preview".into(), cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    store.read_with(cx, |s, _| {
        let d = s.subzero.daemon("docs-preview").unwrap();
        assert!(d.enabled && d.running.is_some_and(|k| s.subzero.proc(k).is_some()));
    });

    // Apply the candidate UI build, then roll back: the rollback notice shows.
    let cand = store.read_with(cx, |s, _| s.subzero.candidate_build().unwrap().id.clone());
    let t = store.update(cx, |s, cx| s.ui_apply(cand.clone(), cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    store.read_with(cx, |s, _| {
        assert!(s.subzero.candidate_build().is_none());
        assert_eq!(s.subzero.current_build().unwrap().id, cand);
    });
    let t = store.update(cx, |s, cx| s.ui_rollback(cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    store.read_with(cx, |s, _| assert_eq!(s.subzero.rollback.as_ref().unwrap().from, cand));
    store.update(cx, |s, cx| s.dismiss_rollback_notice(cx));
    store.read_with(cx, |s, _| assert!(s.subzero.rollback.is_none()));

    // Errors are reported.
    let bad = store.update(cx, |s, cx| s.sz_kill(ProcKey { pid: 1, start_us: 1 }, cx));
    cx.run_until_parked();
    assert!(cx.foreground_executor().block_test(bad).is_err());
    assert!(store.read_with(cx, |s, _| s.last_error.is_some()));
}

/// A daemon without sub-zero (here: a source that rejects `Subzero`) leaves
/// the slice "not connected" without reporting an action error.
#[gpui::test]
fn app_store_subzero_unavailable(cx: &mut TestAppContext) {
    let cat = Category { id: CategoryId::new(), name: "p".into(), root: "/tmp".into(), position: 0, created_ms: 1 };
    let chan = Channel { id: ChannelId::new(), category: cat.id, name: "general".into(), kind: ChannelKind::Text, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None };
    let src = Arc::new(FakeSource { cat, chan, history: Default::default(), history_calls: Default::default(), subs: Default::default() });
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert!(matches!(s.subzero.link, SubzeroLink::Unavailable(_)), "{:?}", s.subzero.link);
        assert!(s.last_error.is_none());
        assert_eq!(s.categories.len(), 1);
    });
}

fn fake_source(history: Vec<Message>) -> (Arc<FakeSource>, Room, Category) {
    let cat = Category { id: CategoryId::new(), name: "p".into(), root: "/tmp".into(), position: 0, created_ms: 1 };
    let chan = Channel { id: ChannelId::new(), category: cat.id, name: "general".into(), kind: ChannelKind::Text, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None };
    let room = Room::channel(chan.id);
    let history = history.into_iter().map(|mut m| {
        m.room = room;
        m.category = cat.id;
        m
    });
    let src = Arc::new(FakeSource {
        cat: cat.clone(),
        chan,
        history: parking_lot::Mutex::new(history.collect()),
        history_calls: Default::default(),
        subs: Default::default(),
    });
    (src, room, cat)
}

fn text_msg(t: u64, text: &str) -> Message {
    Message {
        id: MessageId::new(),
        category: CategoryId::nil(),
        room: Room::channel(ChannelId::nil()),
        author: Author::Human,
        created_ms: t,
        parts: vec![Part::Text { text: text.into() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    }
}

/// A room's history lives exactly as long as something watches it (or it
/// is selected); watching it again refetches it from the source.
#[gpui::test]
fn app_store_evicts_unwatched_rooms(cx: &mut TestAppContext) {
    let (src, room, cat) = fake_source(vec![text_msg(10, "hello"), text_msg(11, "world")]);
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    cx.run_until_parked();
    assert!(store.read_with(cx, |s, _| s.categories.len() == 1 && s.history(room).is_none()));

    // Nothing watches it: a stray ensure_history does not load it.
    store.update(cx, |s, cx| s.ensure_history(room, cx));
    cx.run_until_parked();
    assert!(store.read_with(cx, |s, _| s.history(room).is_none()));
    assert!(src.history_calls.lock().is_empty());

    // watch → loaded
    let guard = store.update(cx, |s, cx| s.watch_room(room, cx));
    let second = store.update(cx, |s, cx| s.watch_room(room, cx));
    cx.run_until_parked();
    assert_eq!(src.history_calls.lock().len(), 1, "two watchers, one fetch");
    store.read_with(cx, |s, _| {
        assert_eq!(s.watchers(room), 2);
        assert_eq!(s.messages(room).len(), 2);
        assert_eq!(s.room_preview(room), Some("world"));
    });

    // One watcher left: still kept.
    drop(second);
    cx.run_until_parked();
    assert_eq!(store.read_with(cx, |s, _| s.messages(room).len()), 2);

    // drop the last guard → data gone (metadata stays)
    drop(guard);
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert_eq!(s.watchers(room), 0);
        assert!(s.history(room).is_none());
        assert!(s.rooms.is_empty());
        assert_eq!(s.room_preview(room), Some("world"));
        assert_eq!(s.categories.len(), 1);
    });

    // Events for the unwatched room only update metadata.
    let live = Message { author: Author::System, status: MessageStatus::Streaming, ..text_msg(20, "") };
    let live = Message { room, category: cat.id, parts: vec![], ..live };
    src.push(Event::MessageCreated(live.clone()));
    for _ in 0..50 {
        src.push(Event::MessageDelta { id: live.id, category: cat.id, room, delta: PartDelta::Text { index: 0, text: "word ".into() } });
    }
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert!(s.rooms.is_empty());
        assert_eq!(s.unread.get(&room), Some(&1));
        assert_eq!(s.room_last_activity(room), Some(20));
    });

    // rewatch → refetched
    src.history.lock().push(Message { parts: vec![Part::Text { text: "word word".into() }], status: MessageStatus::Complete, ..live });
    let guard = store.update(cx, |s, cx| s.watch_room(room, cx));
    cx.run_until_parked();
    assert_eq!(src.history_calls.lock().len(), 2, "refetched from the source");
    assert_eq!(store.read_with(cx, |s, _| s.messages(room).len()), 3);

    // The selected room is kept without a watcher; selecting another room
    // (or none) evicts it.
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    drop(guard);
    cx.run_until_parked();
    assert_eq!(store.read_with(cx, |s, _| s.messages(room).len()), 3);
    store.update(cx, |s, cx| s.select_room(None, cx));
    cx.run_until_parked();
    assert!(store.read_with(cx, |s, _| s.history(room).is_none()));

    // Released while the first page is in flight: the page is discarded.
    let guard = store.update(cx, |s, cx| s.watch_room(room, cx));
    drop(guard);
    cx.run_until_parked();
    assert!(store.read_with(cx, |s, _| s.rooms.is_empty()));
}

/// Eviction works the same on the mock source (the demo UI).
#[gpui::test]
fn app_store_evicts_on_mock_source(cx: &mut TestAppContext) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| AppStore::init(Arc::new(src), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty());
    let rooms: Vec<Room> = store.read_with(cx, |s, _| s.categories.iter().flat_map(|c| s.rooms_of(c.id)).collect());
    assert!(rooms.len() > 2);
    let guards: Vec<RoomInterest> = rooms.iter().map(|r| store.update(cx, |s, cx| s.watch_room(*r, cx))).collect();
    pump(cx, &store, |s| rooms.iter().all(|r| s.history(*r).is_some_and(|h| h.load == LoadState::Loaded)));
    store.read_with(cx, |s, _| {
        // Seeded finished messages carry reasoning; the store never keeps it.
        assert!(s.rooms.values().flat_map(|h| &h.messages).all(|m| m.status == MessageStatus::Streaming
            || !m.parts.iter().any(|p| matches!(p, Part::Reasoning { .. }))));
        assert!(s.rooms.values().any(|h| !h.messages.is_empty()));
    });
    drop(guards);
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert!(s.rooms.is_empty(), "every room evicted: {:?}", s.rooms.keys().collect::<Vec<_>>());
        assert!(rooms.iter().any(|r| s.room_preview(*r).is_some()));
    });
}
