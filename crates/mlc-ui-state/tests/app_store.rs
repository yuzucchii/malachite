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
    let chan = Channel { id: ChannelId::new(), category: cat.id, name: "general".into(), kind: ChannelKind::Text, topic: None, position: 0, created_ms: 1 };
    let room = Room::channel(chan.id);
    let streaming = Message {
        id: MessageId::new(),
        category: cat.id,
        room,
        author: Author::System,
        created_ms: 10,
        parts: vec![Part::Text { text: "AB".into() }],
        status: MessageStatus::Streaming,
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
