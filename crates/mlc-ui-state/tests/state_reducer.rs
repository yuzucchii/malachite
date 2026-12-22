//! StoreState (the gpui-free AppStore core) event application.

use futures::StreamExt;
use mlc_protocol::*;
use mlc_ui_state::*;
use std::path::PathBuf;
use std::time::Duration;

fn cat(name: &str, pos: u32) -> Category {
    Category { id: CategoryId::new(), name: name.into(), root: PathBuf::from("/tmp"), position: pos, created_ms: 1 }
}
fn chan(category: CategoryId, name: &str, kind: ChannelKind, pos: u32) -> Channel {
    Channel { id: ChannelId::new(), category, name: name.into(), kind, topic: None, position: pos, created_ms: 1, icon: None, icon_color: None }
}
fn msg(category: CategoryId, room: Room, author: Author, t: u64, text: &str) -> Message {
    Message {
        id: MessageId::new(),
        category,
        room,
        author,
        created_ms: t,
        parts: vec![Part::Text { text: text.into() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    }
}
fn agent(category: CategoryId, room: Room) -> AgentInfo {
    AgentInfo {
        id: AgentId::new(),
        category,
        room,
        spec: AgentSpec {
            name: "A".into(),
            provider: ProviderId::OpenAi,
            model: "m".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: "agent/a".into(),
        workdir: PathBuf::from("/tmp/w"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: 5,
        meta: Default::default(),
    }
}

struct Fixture {
    s: StoreState,
    c: Category,
    general: Channel,
    forum: Channel,
}

fn fixture() -> Fixture {
    let mut s = StoreState::new();
    let c = cat("p", 0);
    let general = chan(c.id, "general", ChannelKind::Text, 0);
    let forum = chan(c.id, "tasks", ChannelKind::Forum, 1);
    s.set_categories(vec![c.clone()]);
    s.set_channels(c.id, vec![forum.clone(), general.clone()]);
    Fixture { s, c, general, forum }
}

#[test]
fn bulk_loads_sort_and_select_first_category() {
    let mut s = StoreState::new();
    let b = cat("b", 1);
    let a = cat("a", 0);
    s.set_categories(vec![b.clone(), a.clone()]);
    assert_eq!(s.categories[0].name, "a");
    assert_eq!(s.selected_category, Some(a.id));
    let x = chan(a.id, "x", ChannelKind::Text, 2);
    let y = chan(a.id, "y", ChannelKind::Forum, 1);
    s.set_channels(a.id, vec![x.clone(), y.clone()]);
    assert_eq!(s.channels_of(a.id)[0].id, y.id);
    assert_eq!(s.category_of_room(Room::channel(x.id)), Some(a.id));
    assert_eq!(s.room_title(Room::channel(x.id)), "#x");
}

#[test]
fn messages_are_lazy_and_deltas_apply() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    // Not loaded: events are ignored (history will be fetched).
    let m0 = msg(c.id, room, Author::Human, 10, "hi");
    s.apply(&Event::MessageCreated(m0.clone()));
    assert!(s.messages(room).is_empty());

    assert!(s.begin_history_load(room));
    assert!(!s.begin_history_load(room), "second call is a no-op");
    // While loading, a streaming message arrives and gets deltas.
    let mut streaming = msg(c.id, room, Author::System, 20, "");
    streaming.parts.clear();
    streaming.status = MessageStatus::Streaming;
    s.apply(&Event::MessageCreated(streaming.clone()));
    s.apply(&Event::MessageDelta { id: streaming.id, category: c.id, room, delta: PartDelta::Reasoning { index: 0, text: "think ".into() } });
    s.apply(&Event::MessageDelta { id: streaming.id, category: c.id, room, delta: PartDelta::Reasoning { index: 0, text: "hard".into() } });
    s.apply(&Event::MessageDelta { id: streaming.id, category: c.id, room, delta: PartDelta::Text { index: 1, text: "Hello".into() } });
    s.apply(&Event::MessageDelta { id: streaming.id, category: c.id, room, delta: PartDelta::Text { index: 1, text: " world".into() } });

    // The server snapshot contains m0 and an older, emptier version of the streaming message.
    let mut snap = streaming.clone();
    snap.parts = vec![Part::Reasoning { text: "think ".into() }];
    s.finish_history_load(room, vec![m0.clone(), snap], 50);
    let h = s.history(room).unwrap();
    assert_eq!(h.load, LoadState::Loaded);
    assert!(!h.has_more);
    assert_eq!(h.messages.len(), 2);
    assert_eq!(h.messages[0].id, m0.id);
    assert_eq!(h.messages[1].parts, vec![Part::Reasoning { text: "think hard".into() }, Part::Text { text: "Hello world".into() }]);

    s.apply(&Event::MessageFinished { id: streaming.id, category: c.id, room, status: MessageStatus::Complete });
    assert_eq!(s.message(room, streaming.id).unwrap().status, MessageStatus::Complete);

    // Duplicate create (e.g. SendMessage response + event) does not duplicate.
    let m2 = msg(c.id, room, Author::Human, 30, "again");
    s.upsert_message(m2.clone());
    s.apply(&Event::MessageCreated(m2.clone()));
    assert_eq!(s.messages(room).len(), 3);
    assert_eq!(s.messages(room)[2].id, m2.id);
}

#[test]
fn older_pages_prepend() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let all: Vec<Message> = (0..5).map(|i| msg(c.id, room, Author::Human, i, &format!("{i}"))).collect();
    s.begin_history_load(room);
    s.finish_history_load(room, all[3..].to_vec(), 2);
    assert!(s.history(room).unwrap().has_more);
    let cursor = s.begin_load_older(room).unwrap();
    assert_eq!(cursor, all[3].id);
    assert_eq!(s.begin_load_older(room), None, "already loading");
    assert_eq!(s.finish_load_older(room, all[1..3].to_vec(), 2), 2);
    let cursor = s.begin_load_older(room).unwrap();
    assert_eq!(cursor, all[1].id);
    assert_eq!(s.finish_load_older(room, all[0..1].to_vec(), 2), 1);
    assert!(!s.history(room).unwrap().has_more);
    assert_eq!(s.begin_load_older(room), None);
    let texts: Vec<String> = s.messages(room).iter().map(|m| m.text()).collect();
    assert_eq!(texts, ["0", "1", "2", "3", "4"]);
}

/// `MessageCut`: a running turn that only made room for others (docs/specs/live-turn.md §3) has as many cuts as before, at a
/// lower place. That is news; what the client knows already is not.
#[test]
fn a_cut_that_only_moved_down_is_applied_and_an_old_one_is_not() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let cut = |n, part| Cut { at: Pos { seq: 3, n }, ms: 9, part, offset: 0, open: vec![] };
    let turn = |seq, n| Message {
        status: MessageStatus::Streaming,
        place: Place { seq, cuts: vec![cut(n, 1)] },
        ..msg(c.id, room, Author::Agent(AgentId::new()), seq, "One.")
    };
    let (a, b) = (turn(1, 1), turn(2, 2));
    let said = Message { place: Place { seq: 3, cuts: vec![] }, ..msg(c.id, room, Author::Human, 3, "hey") };
    let page = RoomPage { messages: vec![a.clone(), b.clone(), said], ..Default::default() };
    let event = |m: &Message, keep, cut| Event::MessageCut { id: m.id, category: c.id, room, keep, cut };
    let live = |s: &StoreState| s.segments(room).iter().filter(|x| x.last && x.pos.n > 0).map(|x| (s.messages(room)[x.msg].id, x.pos.n)).collect::<Vec<_>>();
    // `a` goes below `b`, then `b` below `a` with the place of its last cut alone: first while the page is on its way ...
    s.begin_history_load(room);
    s.apply(&event(&a, 0, cut(3, 1)));
    s.apply(&event(&b, 0, cut(4, 1)));
    s.finish_page_load(room, page);
    assert_eq!(live(&s), [(a.id, 3), (b.id, 4)]);
    // ... then live.
    s.apply(&event(&a, 0, cut(5, 1)));
    s.apply(&event(&b, 0, cut(6, 1)));
    assert_eq!(live(&s), [(a.id, 5), (b.id, 6)]);
    let layout = s.history(room).unwrap().layout;
    s.apply(&event(&b, 0, cut(6, 1)));
    s.apply(&event(&b, 0, cut(4, 1)));
    assert_eq!((live(&s), s.history(room).unwrap().layout), (vec![(a.id, 5), (b.id, 6)], layout), "nothing new");
}

#[test]
fn unread_and_selection() {
    let Fixture { mut s, c, general, forum } = fixture();
    let room = Room::channel(general.id);
    let a = agent(c.id, room);
    s.apply(&Event::AgentUpserted(a.clone()));
    s.apply(&Event::MessageCreated(msg(c.id, room, Author::Agent(a.id), 1, "x")));
    s.apply(&Event::MessageCreated(msg(c.id, room, Author::Human, 2, "y")));
    assert_eq!(s.unread.get(&room), Some(&1));
    s.select_room(Some(room));
    assert!(!s.unread.contains_key(&room));
    s.apply(&Event::MessageCreated(msg(c.id, room, Author::Agent(a.id), 3, "z")));
    assert!(!s.unread.contains_key(&room), "selected room stays read");
    assert_eq!(s.agent_in_room(room).unwrap().id, a.id);
    assert_eq!(s.author_name(Author::Agent(a.id)), "A");

    // Forum threads: activity reorders.
    let t1 = ForumThread { id: ThreadId::new(), channel: forum.id, category: c.id, title: "one".into(), tags: vec![], created_ms: 1, updated_ms: 1 };
    let t2 = ForumThread { id: ThreadId::new(), channel: forum.id, category: c.id, title: "two".into(), tags: vec![], created_ms: 2, updated_ms: 2 };
    s.apply(&Event::ThreadUpserted(t1.clone()));
    s.apply(&Event::ThreadUpserted(t2.clone()));
    assert_eq!(s.threads_of(forum.id)[0].id, t2.id);
    let troom = Room::thread(forum.id, t1.id);
    s.apply(&Event::MessageCreated(msg(c.id, troom, Author::Human, 100, "bump")));
    assert_eq!(s.threads_of(forum.id)[0].id, t1.id);
    assert_eq!(s.room_title(troom), "tasks › one");
    assert_eq!(s.rooms_of(c.id), vec![room, Room::thread(forum.id, t1.id), Room::thread(forum.id, t2.id)]);
}

#[test]
fn permissions_patch_cards() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let a = agent(c.id, room);
    s.apply(&Event::AgentUpserted(a.clone()));
    s.begin_history_load(room);
    s.finish_history_load(room, vec![], 50);
    let mut req = PermissionRequest {
        id: PermissionId::new(),
        agent: a.id,
        category: c.id,
        subject: PermissionSubject::Network { host: "example.com".into() },
        reason: "r".into(),
        signature: "curl".into(),
        resolution: PermissionResolution::Pending,
        created_ms: 1,
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    };
    let mut m = msg(c.id, room, Author::Agent(a.id), 1, "");
    m.parts = vec![Part::Permission { request: req.clone() }];
    s.apply(&Event::MessageCreated(m.clone()));
    s.apply(&Event::PermissionRequested(req.clone()));
    assert_eq!(s.pending_permissions(Some(c.id)).len(), 1);
    assert!(s.room_needs_attention(room));
    req.resolution = PermissionResolution::Denied { reason: None };
    s.apply(&Event::PermissionResolved(req.clone()));
    assert!(s.pending_permissions(None).is_empty());
    assert!(!s.room_needs_attention(room));
    assert_eq!(s.message(room, m.id).unwrap().parts[0], Part::Permission { request: req });
}

#[test]
fn deletes_cascade_and_fix_selection() {
    let Fixture { mut s, c, general, forum } = fixture();
    let room = Room::channel(general.id);
    let a = agent(c.id, room);
    s.apply(&Event::AgentUpserted(a.clone()));
    s.select_room(Some(room));
    s.begin_history_load(room);
    s.apply(&Event::ChannelDeleted { id: general.id, category: c.id });
    assert_eq!(s.selected_room, None);
    assert!(s.history(room).is_none());
    assert!(s.agents.is_empty());
    assert_eq!(s.channels_of(c.id).len(), 1);

    let c2 = cat("other", 5);
    s.apply(&Event::CategoryUpserted(c2.clone()));
    s.apply(&Event::CategoryDeleted { id: c.id });
    assert_eq!(s.categories.len(), 1);
    assert!(s.channel(forum.id).is_none());
    assert_eq!(s.selected_category, Some(c2.id));
}

#[test]
fn misc_events_and_lagged() {
    let Fixture { mut s, c, .. } = fixture();
    let cs = ChangesetInfo { id: ChangesetId([1; 32]), parents: vec![], author: Author::System, branch: "main".into(), message: "m".into(), created_ms: 1, files_changed: 1 };
    s.apply(&Event::Committed { category: c.id, changeset: cs.clone() });
    s.apply(&Event::Committed { category: c.id, changeset: cs.clone() });
    assert_eq!(s.commits[&c.id].len(), 1);
    let stats = IndexStats { files: 1, symbols: 2, bytes: 3, last_indexed_ms: 4 };
    s.apply(&Event::IndexUpdated { category: c.id, stats: stats.clone() });
    assert_eq!(s.index_stats[&c.id], stats);
    s.apply(&Event::AuthChanged(AuthStatus { provider: ProviderId::Xai, state: AuthState::SignedOut }));
    s.apply(&Event::AuthChanged(AuthStatus { provider: ProviderId::Xai, state: AuthState::SignedIn { account: None, expires_ms: None } }));
    assert_eq!(s.auth.len(), 1);
    assert!(matches!(s.auth_for(&ProviderId::Xai).unwrap().state, AuthState::SignedIn { .. }));
    assert_eq!(s.apply(&Event::Lagged { skipped: 3 }), Followup::RefetchAll);
    let rev = s.revision;
    assert!(s.set_connection(ConnectionState::Connected));
    assert!(!s.set_connection(ConnectionState::Connected));
    assert!(s.revision > rev);
    assert!(!s.set_connection(ConnectionState::Disconnected { error: "x".into() }));
    assert!(s.set_connection(ConnectionState::Connected));
}

#[test]
fn invalidate_then_reload_prefers_server() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let m = msg(c.id, room, Author::Human, 1, "old");
    s.begin_history_load(room);
    s.finish_history_load(room, vec![m.clone()], 50);
    assert_eq!(s.invalidate_rooms(), vec![room]);
    assert!(s.begin_history_load(room));
    let mut fresh = m.clone();
    fresh.parts = vec![Part::Text { text: "edited".into() }];
    s.finish_history_load(room, vec![fresh.clone()], 50);
    assert_eq!(s.messages(room), &[fresh]);
}

// ───────────── merges waiting for decisions ─────────────

fn pending(id: &str, into: &str, from: Option<&str>, created_ms: u64) -> PendingMerge {
    PendingMerge {
        id: id.into(),
        into: into.into(),
        from: from.map(str::to_string),
        ours: ChangesetId([1; 32]),
        theirs: ChangesetId([2; 32]),
        author: Author::Human,
        message: "merge".into(),
        created_ms,
        files: vec![ConflictFile { path: "a.rs".into(), candidates: vec![], decision: None, question: None }],
        combined: vec![],
    }
}

#[test]
fn merges_track_events_and_rooms() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let a = agent(c.id, room);
    s.upsert_agent(a.clone());
    assert!(!s.room_needs_attention(room));

    // Pending: upserted, sorted oldest first; only merges of the agent's branch show in its room.
    let mine = pending("m1", "main", Some("agent/a"), 20);
    let other = pending("m2", "main", Some("agent/b"), 10);
    s.apply(&Event::MergePending { category: c.id, merge: mine.clone() });
    s.apply(&Event::MergePending { category: c.id, merge: other.clone() });
    assert_eq!(s.merges_of(c.id).iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m2", "m1"]);
    assert_eq!(s.merges_for_room(room).iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m1"]);
    assert!(s.room_needs_attention(room));

    // A merge into the agent's branch (its commit raced) shows there too.
    s.apply(&Event::MergePending { category: c.id, merge: pending("m3", "agent/a", None, 30) });
    assert_eq!(s.merges_for_room(room).len(), 2);

    // Resolved: replaced in place; the same state again changes nothing.
    let mut decided = mine.clone();
    decided.files[0].decision = Some(ConflictDecision {
        pick: ConflictPick::Side { side: CandidateSide::Theirs },
        result: CandidateKind::File,
        by: Author::Agent(a.id),
        why: "newer".into(),
        decided_ms: 30,
    });
    s.apply(&Event::MergeResolved { category: c.id, merge: decided.clone(), path: "a.rs".into() });
    assert!(s.pending_merge(c.id, "m1").unwrap().is_ready());
    let rev = s.revision;
    s.apply(&Event::MergeResolved { category: c.id, merge: decided, path: "a.rs".into() });
    assert_eq!(s.revision, rev);

    // Finished (landed or abandoned): gone.
    s.apply(&Event::MergeFinished { category: c.id, merge: "m1".into(), into: "main".into(), landed: None });
    s.apply(&Event::MergeFinished { category: c.id, merge: "m3".into(), into: "agent/a".into(), landed: None });
    assert!(s.merges_for_room(room).is_empty());
    assert!(!s.room_needs_attention(room));
    let rev = s.revision;
    s.apply(&Event::MergeFinished { category: c.id, merge: "nope".into(), into: "main".into(), landed: None });
    assert_eq!(s.revision, rev);

    // A full refresh replaces the list; deleting the category drops it.
    s.set_merges(c.id, vec![mine]);
    assert_eq!(s.merges_of(c.id).len(), 1);
    s.apply(&Event::CategoryDeleted { id: c.id });
    assert!(s.merges_of(c.id).is_empty());
}

/// The mock's seeded merge: decide, show the chosen version, finish.
#[tokio::test]
async fn mock_merge_decisions() {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let mut rx = src.events();
    let mut s = StoreState::new();
    let Response::Categories(cats) = src.call(Request::ListCategories).await.unwrap() else { panic!() };
    let cat = cats[0].id;
    let Response::Agents(agents) = src.call(Request::ListAgents { category: None }).await.unwrap() else { panic!() };
    s.set_agents(None, agents.clone());
    let Response::PendingMerges(list) = src.call(Request::PendingMerges { category: cat }).await.unwrap() else { panic!() };
    s.set_merges(cat, list.clone());
    let m = &list[0];
    let quill = agents.iter().find(|a| a.spec.name == "Quill").unwrap();
    assert_eq!(s.merges_for_room(quill.room).len(), 1);
    assert_eq!(m.undecided().count(), 1);
    assert!(m.files.iter().any(|f| f.question.is_some()));

    // "Show code" of the proposed combined version.
    let decided = m.files.iter().find(|f| f.is_decided()).unwrap();
    let Response::VersionContents(v) = src
        .call(Request::ShowVersion { category: cat, merge: m.id.clone(), path: decided.path.clone(), candidate: CandidateRef::Decided })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(v.text.unwrap().contains("xargs"));

    // Finishing early fails; choosing the other one ("choose another") emits MergeResolved.
    assert!(src.call(Request::FinishMerge { category: cat, merge: m.id.clone() }).await.is_err());
    let waiting = m.undecided().next().unwrap().path.clone();
    let theirs = m.file(&waiting).unwrap().candidate(CandidateSide::Theirs).unwrap().change.clone().unwrap();
    let pick = ConflictChoice::Change { change: theirs.id.to_hex()[..8].to_string() };
    src.call(Request::ResolveFile { category: cat, merge: m.id.clone(), path: waiting.clone(), pick, why: "keep Quill's".into() })
        .await
        .unwrap();
    let Response::Merged { merge: None, .. } = src.call(Request::FinishMerge { category: cat, merge: m.id.clone() }).await.unwrap() else {
        panic!()
    };
    let mut saw_resolved = false;
    while let Ok(Some(sev)) = tokio::time::timeout(Duration::from_millis(100), rx.next()).await {
        let SourceEvent::Event(ev) = sev else { continue };
        saw_resolved |= matches!(&ev, Event::MergeResolved { path, .. } if *path == waiting);
        s.apply(&ev);
    }
    assert!(saw_resolved);
    assert!(s.merges_of(cat).is_empty(), "MergeFinished removed it");
}

/// End to end: drive the reducer with MockSource events; it must converge to the mock's history.
#[tokio::test]
async fn reducer_tracks_mock_stream() {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 1 });
    let mut rx = src.events();
    let mut s = StoreState::new();
    let Response::Categories(cats) = src.call(Request::ListCategories).await.unwrap() else { panic!() };
    s.set_categories(cats.clone());
    for c in &cats {
        let Response::Channels(ch) = src.call(Request::ListChannels { category: c.id }).await.unwrap() else { panic!() };
        s.set_channels(c.id, ch);
    }
    let Response::Agents(agents) = src.call(Request::ListAgents { category: None }).await.unwrap() else { panic!() };
    s.set_agents(None, agents);
    let general = s.channels_of(cats[0].id).iter().find(|c| c.name == "general").unwrap().clone();
    let room = Room::channel(general.id);
    s.select_room(Some(room));
    assert!(s.begin_history_load(room));
    let Response::Messages(page) = src.call(Request::History { room, before: None, limit: HISTORY_PAGE }).await.unwrap() else { panic!() };
    s.finish_history_load(room, page, HISTORY_PAGE);
    assert!(s.history(room).unwrap().has_more);

    src.call(Request::SendMessage { room, text: "hello there agent".into() }).await.unwrap();
    let run = async {
        loop {
            let Some(SourceEvent::Event(ev)) = rx.next().await else { continue };
            s.apply(&ev);
            match &ev {
                Event::PermissionRequested(p) => {
                    assert!(s.room_needs_attention(room));
                    src.call(Request::ResolvePermission { id: p.id, allow: true, scope: PermissionScope::Once, reason: None }).await.unwrap();
                }
                Event::MessageFinished { room: r, .. } if *r == room => break,
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), run).await.expect("turn finished");
    // Drain trailing events (agent idle).
    while let Ok(Some(SourceEvent::Event(ev))) = tokio::time::timeout(Duration::from_millis(100), rx.next()).await {
        s.apply(&ev);
    }
    let Response::Messages(server) = src.call(Request::History { room, before: None, limit: 2 }).await.unwrap() else { panic!() };
    let local = s.messages(room);
    assert_eq!(&local[local.len() - 2..], &server[..]);
    assert!(s.pending_permissions(None).iter().all(|p| p.agent != s.agent_in_room(room).unwrap().id));
    assert_eq!(s.agent_in_room(room).unwrap().state, AgentState::Idle);
}

// ───────────── history snapshot vs. live stream races (regressions) ─────────────

fn streaming(c: &Category, room: Room, t: u64, text: &str) -> Message {
    let mut m = msg(c.id, room, Author::System, t, text);
    m.status = MessageStatus::Streaming;
    m
}

fn delta(c: &Category, m: &Message, text: &str) -> Event {
    Event::MessageDelta { id: m.id, category: c.id, room: m.room, delta: PartDelta::Text { index: 0, text: text.into() } }
}

fn finished(c: &Category, m: &Message) -> Event {
    Event::MessageFinished { id: m.id, category: c.id, room: m.room, status: MessageStatus::Complete }
}

/// A delta emitted after the server snapshot but applied before the History
/// response used to be dropped ("AC" instead of "ABC").
#[test]
fn delta_received_while_loading_is_not_lost() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let m = streaming(&c, room, 10, "");
    s.apply(&Event::MessageCreated(m.clone())); // room NotLoaded: dropped
    assert!(s.begin_history_load(room));
    s.apply(&delta(&c, &m, "B"));
    let mut snap = m.clone();
    snap.parts = vec![Part::Text { text: "A".into() }];
    assert!(s.finish_history_load(room, vec![snap], 50).is_empty());
    s.apply(&delta(&c, &m, "C"));
    assert_eq!(s.message(room, m.id).unwrap().text(), "ABC");
}

/// Deltas buffered while loading that the snapshot already contains are not applied twice.
#[test]
fn buffered_delta_already_in_snapshot_is_skipped() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let m = streaming(&c, room, 10, "");
    assert!(s.begin_history_load(room));
    s.apply(&delta(&c, &m, "Hello"));
    s.apply(&delta(&c, &m, " wor"));
    s.apply(&delta(&c, &m, "ld!"));
    let mut snap = m.clone();
    snap.parts = vec![Part::Text { text: "Hello wor".into() }];
    s.finish_history_load(room, vec![snap], 50);
    assert_eq!(s.message(room, m.id).unwrap().text(), "Hello world!");
}

/// A delta emitted before the snapshot but delivered after it is appended twice
/// while streaming; when the message finishes the reducer asks for the server
/// copy, which replaces the corrupted one.
#[test]
fn stale_streaming_message_is_refetched_on_finish() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let m = streaming(&c, room, 10, "");
    let later = msg(c.id, room, Author::Human, 20, "later");
    assert!(s.begin_history_load(room));
    let mut snap = m.clone();
    snap.parts = vec![Part::Text { text: "AB".into() }];
    s.finish_history_load(room, vec![snap], 50);
    assert!(s.history(room).unwrap().is_stale(m.id));
    s.apply(&delta(&c, &m, "B")); // in-flight duplicate
    s.apply(&delta(&c, &m, "C"));
    s.apply(&Event::MessageCreated(later.clone()));
    assert_eq!(s.message(room, m.id).unwrap().text(), "ABBC");
    assert_eq!(s.apply(&finished(&c, &m)), Followup::RefetchMessage { room, id: m.id });
    assert_eq!(s.refetch_cursor(room, m.id), Some(later.id));
    let mut server = m.clone();
    server.parts = vec![Part::Text { text: "ABC".into() }];
    server.status = MessageStatus::Complete;
    s.apply_refreshed(room, vec![server.clone(), later.clone()]);
    assert_eq!(s.message(room, m.id).unwrap(), &server);
    assert!(!s.history(room).unwrap().is_stale(m.id));
    assert_eq!(s.messages(room).len(), 2);
}

/// Messages streamed live from their creation are exact: no refetch.
#[test]
fn live_streamed_message_is_not_refetched() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    s.begin_history_load(room);
    s.finish_history_load(room, vec![], 50);
    let m = streaming(&c, room, 10, "");
    s.apply(&Event::MessageCreated(m.clone()));
    s.apply(&delta(&c, &m, "x"));
    assert_eq!(s.apply(&finished(&c, &m)), Followup::None);
}

/// A message that finished while the page was in flight (after the snapshot)
/// is refetched right away.
#[test]
fn finish_buffered_while_loading_requests_refetch() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let m = streaming(&c, room, 10, "");
    assert!(s.begin_history_load(room));
    s.apply(&delta(&c, &m, "B"));
    s.apply(&finished(&c, &m));
    let mut snap = m.clone();
    snap.parts = vec![Part::Text { text: "A".into() }];
    assert_eq!(s.finish_history_load(room, vec![snap], 50), vec![m.id]);
    let got = s.message(room, m.id).unwrap();
    assert_eq!((got.text().as_str(), &got.status), ("AB", &MessageStatus::Complete));

    // Finished before the snapshot: the snapshot is final, buffered deltas are ignored.
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let m = streaming(&c, room, 10, "");
    assert!(s.begin_history_load(room));
    s.apply(&delta(&c, &m, "B"));
    s.apply(&finished(&c, &m));
    let mut snap = m.clone();
    snap.parts = vec![Part::Text { text: "AB".into() }];
    snap.status = MessageStatus::Complete;
    assert!(s.finish_history_load(room, vec![snap.clone()], 50).is_empty());
    assert_eq!(s.message(room, m.id).unwrap(), &snap);
}

/// Reloads (reconnect / `Lagged`) mark messages still streaming as stale.
#[test]
fn reload_marks_streaming_messages_stale() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    s.begin_history_load(room);
    s.finish_history_load(room, vec![], 50);
    let m = streaming(&c, room, 10, "");
    s.apply(&Event::MessageCreated(m.clone()));
    assert_eq!(s.apply(&Event::Lagged { skipped: 10 }), Followup::RefetchAll);
    assert_eq!(s.invalidate_rooms(), vec![room]);
    assert!(s.begin_history_load(room));
    let mut snap = m.clone();
    snap.parts = vec![Part::Text { text: "lots".into() }];
    s.finish_history_load(room, vec![snap], 50);
    assert!(s.history(room).unwrap().is_stale(m.id));
    assert_eq!(s.apply(&finished(&c, &m)), Followup::RefetchMessage { room, id: m.id });
}

// ───────────────────────────── sub-zero slice ─────────────────────────────

mod subzero_slice {
    use mlc_protocol::subzero::*;
    use mlc_protocol::*;
    use mlc_ui_state::*;
    use std::path::PathBuf;

    fn proc(pid: u32, owner: ProcOwner, lifetime: LifetimeKind, state: ProcState) -> ProcInfo {
        ProcInfo {
            key: ProcKey { pid, start_us: pid as u64 * 10 },
            ppid: 1,
            pgid: pid,
            owner,
            argv: vec!["cargo".into(), "test".into()],
            signature: "cargo test".into(),
            started_ms: pid as u64,
            lifetime,
            estimate: EstimateSource::Unknown,
            deadline_ms: None,
            mem_bytes: 100,
            cpu_cores: 0.5,
            state,
            tracked_via: TrackedVia::Tag,
        }
    }

    fn build(id: &str, created: u64, status: UiBuildStatus, current: bool) -> UiBuild {
        UiBuild {
            id: id.into(),
            path: PathBuf::from(id),
            created_ms: created,
            status,
            current,
            previous: false,
            note: None,
            origin: Default::default(),
            built_against: None,
            release: None,
            behind_release: None,
        }
    }

    fn sz(ev: SzEvent) -> Event { Event::Subzero(ev) }

    #[test]
    fn proc_lifecycle_and_change_detection() {
        let mut s = StoreState::new();
        let a = AgentId::new();
        let p = proc(10, ProcOwner::Agent(a), LifetimeKind::Bounded, ProcState::Running);
        assert_eq!(s.apply(&sz(SzEvent::ProcStarted(p.clone()))), Followup::None);
        assert_eq!(s.subzero.procs.len(), 1);
        assert_eq!(s.subzero.link, SubzeroLink::Connected, "events imply a reachable sub-zero");

        // Identical update: no revision bump (views memoize on it).
        let (rev, szrev) = (s.revision, s.subzero.revision);
        s.apply(&sz(SzEvent::ProcUpdated(p.clone())));
        assert_eq!((s.revision, s.subzero.revision), (rev, szrev));

        let mut q = p.clone();
        q.mem_bytes = 200;
        s.apply(&sz(SzEvent::ProcUpdated(q.clone())));
        assert!(s.revision > rev);
        assert_eq!(s.subzero.proc(p.key).unwrap().mem_bytes, 200);

        // An update carrying `Exited` removes the process, as does ProcExited.
        let mut gone = q.clone();
        gone.state = ProcState::Exited { code: Some(0), signal: None };
        s.apply(&sz(SzEvent::ProcUpdated(gone)));
        assert!(s.subzero.procs.is_empty());
        s.apply(&sz(SzEvent::ProcStarted(p.clone())));
        s.apply(&sz(SzEvent::ProcExited { key: p.key, owner: p.owner.clone(), state: ProcState::Exited { code: None, signal: Some(9) } }));
        assert!(s.subzero.procs.is_empty());
        let rev = s.revision;
        s.apply(&sz(SzEvent::ProcExited { key: p.key, owner: p.owner.clone(), state: ProcState::Exited { code: None, signal: Some(9) } }));
        assert_eq!(s.revision, rev, "exit of an unknown process is a no-op");
    }

    #[test]
    fn attention_list() {
        let mut s = StoreState::new();
        let a = AgentId::new();
        let running = proc(1, ProcOwner::Agent(a), LifetimeKind::Bounded, ProcState::Running);
        let overdue = proc(2, ProcOwner::Agent(a), LifetimeKind::Bounded, ProcState::Overdue);
        let unbounded = proc(3, ProcOwner::Agent(a), LifetimeKind::Unbounded, ProcState::Running);
        let flagged = proc(4, ProcOwner::Cli, LifetimeKind::Bounded, ProcState::Running);
        let daemon = proc(5, ProcOwner::Daemon("mlcd".into()), LifetimeKind::Daemon, ProcState::Running);
        for p in [&running, &overdue, &unbounded, &daemon] {
            s.apply(&sz(SzEvent::ProcStarted((*p).clone())));
        }
        s.apply(&sz(SzEvent::NeedsAttention(flagged.clone())));
        let keys = |s: &StoreState| s.subzero.attention().iter().map(|p| p.key.pid).collect::<Vec<_>>();
        assert_eq!(keys(&s), vec![2, 3, 4], "overdue first, then oldest");
        assert_eq!(s.subzero.attention_reason(&overdue), Some(AttentionReason::Overdue));
        assert_eq!(s.subzero.attention_reason(&unbounded), Some(AttentionReason::Unbounded));
        assert_eq!(s.subzero.attention_reason(&flagged), Some(AttentionReason::Flagged));
        assert_eq!(s.subzero.attention_reason(&running), None);

        // Acknowledged processes leave the list; a new NeedsAttention brings them back.
        assert!(s.update_subzero(|z| z.acknowledge(unbounded.key)));
        assert!(!s.update_subzero(|z| z.acknowledge(unbounded.key)), "second ack is a no-op");
        assert_eq!(keys(&s), vec![2, 4]);
        s.apply(&sz(SzEvent::NeedsAttention(unbounded.clone())));
        assert_eq!(keys(&s), vec![2, 3, 4]);
        // Extending clears the sub-zero flag.
        s.update_subzero(|z| z.clear_flag(flagged.key));
        assert_eq!(keys(&s), vec![2, 3]);
        // Terminating processes are not actionable.
        let mut term = overdue.clone();
        term.state = ProcState::Terminating;
        s.apply(&sz(SzEvent::ProcUpdated(term)));
        assert_eq!(keys(&s), vec![3]);

        // Grouping: agents first, then daemons, CLI.
        let groups: Vec<ProcOwner> = s.subzero.by_owner().into_iter().map(|(o, _)| o).collect();
        assert_eq!(groups, vec![ProcOwner::Agent(a), ProcOwner::Daemon("mlcd".into()), ProcOwner::Cli]);
        // set_procs replaces and prunes flags of vanished processes.
        s.update_subzero(|z| z.set_procs(vec![running.clone()]));
        assert!(s.subzero.flagged.is_empty() && s.subzero.acknowledged.is_empty());
        assert!(s.subzero.attention().is_empty());
    }

    #[test]
    fn budget_daemons_builds_rollback_and_gc() {
        let mut s = StoreState::new();
        let usage = BudgetUsage {
            hardware: Hardware { cpu_model: "m".into(), cores: 10, perf_cores: 6, efficiency_cores: 4, mem_bytes: 16 << 30 },
            budget: Budget { cpu_cores: 10.0, mem_bytes: 12 << 30, gpu_mem_bytes: 12 << 30, disk_bytes: None },
            cpu_cores: 2.5,
            mem_bytes: 3 << 30,
            per_owner: vec![],
        };
        s.apply(&sz(SzEvent::BudgetUpdated(usage.clone())));
        assert_eq!(s.subzero.usage(), (2.5, 3 << 30));
        let rev = s.revision;
        s.apply(&sz(SzEvent::BudgetUpdated(usage)));
        assert_eq!(s.revision, rev);

        let d = DaemonInfo {
            name: "mlcd".into(),
            path: PathBuf::from("/d/mlcd.bash"),
            enabled: true,
            header: DaemonHeader::default(),
            running: None,
            restarts: 0,
            last_exit: None,
            stale: false,
            binary: None,
        };
        let mut z = d.clone();
        z.name = "aaa".into();
        s.apply(&sz(SzEvent::DaemonChanged(d.clone())));
        s.apply(&sz(SzEvent::DaemonChanged(z)));
        assert_eq!(s.subzero.daemons.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), vec!["aaa", "mlcd"]);
        let mut d2 = d.clone();
        d2.restarts = 3;
        s.apply(&sz(SzEvent::DaemonChanged(d2)));
        assert_eq!(s.subzero.daemon("mlcd").unwrap().restarts, 3);

        // UI builds: a candidate shows the card until applied / dismissed.
        s.apply(&sz(SzEvent::UiBuildChanged(build("old", 1, UiBuildStatus::Good, true))));
        assert!(s.subzero.candidate_build().is_none());
        s.apply(&sz(SzEvent::UiBuildChanged(build("new", 2, UiBuildStatus::Candidate, false))));
        assert_eq!(s.subzero.candidate_build().unwrap().id, "new");
        assert_eq!(s.subzero.ui_builds[0].id, "new", "newest first");
        assert!(s.update_subzero(|z| z.dismiss_build("new")));
        assert!(s.subzero.candidate_build().is_none());
        // Applying makes it current; only one build is current.
        let mut applied = build("new", 2, UiBuildStatus::Good, true);
        applied.previous = false;
        s.apply(&sz(SzEvent::UiBuildChanged(applied)));
        assert_eq!(s.subzero.current_build().unwrap().id, "new");
        assert_eq!(s.subzero.ui_builds.iter().filter(|b| b.current).count(), 1);

        s.apply(&sz(SzEvent::UiRolledBack { from: "new".into(), to: "old".into(), reason: "crashed in probation".into() }));
        assert_eq!(s.subzero.rollback.as_ref().unwrap().reason, "crashed in probation");
        assert_eq!(s.subzero.current_build().unwrap().id, "old");
        assert!(s.update_subzero(|z| z.clear_rollback()));
        assert!(s.subzero.rollback.is_none());

        s.apply(&sz(SzEvent::Enforced { key: ProcKey { pid: 9, start_us: 1 }, owner: ProcOwner::Cli, action: EnforceAction::Deprioritize, reason: "cpu".into() }));
        assert_eq!(s.subzero.enforcements.len(), 1);

    }

    #[test]
    fn events_after_unavailable_request_a_refetch() {
        let mut s = StoreState::new();
        s.update_subzero(|z| z.set_link(SubzeroLink::Unavailable("Unavailable: sub-zero not connected".into())));
        let p = proc(1, ProcOwner::Ui, LifetimeKind::Daemon, ProcState::Running);
        assert_eq!(s.apply(&sz(SzEvent::ProcStarted(p.clone()))), Followup::RefetchSubzero);
        assert!(s.subzero.is_connected());
        assert_eq!(s.apply(&sz(SzEvent::ProcUpdated(p))), Followup::None);
    }

    #[test]
    fn owner_names_resolve_agents() {
        let mut s = StoreState::new();
        let c = CategoryId::new();
        let ch = ChannelId::new();
        let mut a = super::agent(c, Room::channel(ch));
        a.spec.name = "Atlas".into();
        s.upsert_agent(a.clone());
        assert_eq!(s.owner_name(&ProcOwner::Agent(a.id)), "Atlas");
        assert_eq!(s.owner_name(&ProcOwner::Daemon("mlcd".into())), "daemon mlcd");
        assert!(s.owner_name(&ProcOwner::Agent(AgentId::new())).starts_with("agent "));
    }
}

// ───────────── resource discipline: reasoning, eviction, revisions ─────────────

fn with_reasoning(category: CategoryId, room: Room, t: u64, status: MessageStatus) -> Message {
    Message {
        id: MessageId::new(),
        category,
        room,
        author: Author::System,
        created_ms: t,
        parts: vec![Part::Reasoning { text: "secret thoughts".into() }, Part::Text { text: "answer".into() }],
        status,
        place: Default::default(),
    }
}

fn has_reasoning(m: &Message) -> bool { m.parts.iter().any(|p| matches!(p, Part::Reasoning { .. })) }

#[test]
fn reasoning_is_streamed_then_dropped() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    assert!(s.begin_history_load(room));
    // History: finished messages lose their reasoning, streaming ones keep it.
    let done = with_reasoning(c.id, room, 10, MessageStatus::Complete);
    let live = with_reasoning(c.id, room, 20, MessageStatus::Streaming);
    s.finish_history_load(room, vec![done.clone(), live.clone()], HISTORY_PAGE);
    assert!(!has_reasoning(s.message(room, done.id).unwrap()));
    assert_eq!(s.message(room, done.id).unwrap().text(), "answer");
    assert!(has_reasoning(s.message(room, live.id).unwrap()));

    // Streamed reasoning is shown live…
    s.apply(&Event::MessageDelta { id: live.id, category: c.id, room, delta: PartDelta::Reasoning { index: 0, text: " more".into() } });
    assert!(matches!(&s.message(room, live.id).unwrap().parts[0], Part::Reasoning { text } if text == "secret thoughts more"));
    // …and dropped when the turn finishes.
    s.apply(&Event::MessageFinished { id: live.id, category: c.id, room, status: MessageStatus::Complete });
    let m = s.message(room, live.id).unwrap();
    assert!(!has_reasoning(m));
    assert_eq!(m.text(), "answer");

    // Upserted finished messages and older pages never keep it either.
    let upserted = with_reasoning(c.id, room, 30, MessageStatus::Failed { error: "x".into() });
    s.upsert_message(upserted.clone());
    assert!(!has_reasoning(s.message(room, upserted.id).unwrap()));
    s.rooms.get_mut(&room).unwrap().has_more = true;
    let cursor = s.begin_load_older(room).unwrap();
    assert_eq!(cursor, done.id);
    let older = with_reasoning(c.id, room, 1, MessageStatus::Complete);
    s.finish_load_older(room, vec![older.clone()], HISTORY_PAGE);
    assert!(!has_reasoning(s.message(room, older.id).unwrap()));
    assert!(s.messages(room).iter().all(|m| !has_reasoning(m)));
}

#[test]
fn evicted_rooms_keep_only_metadata() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    assert!(s.begin_history_load(room));
    let m1 = msg(c.id, room, Author::Human, 10, "first question");
    s.finish_history_load(room, vec![m1.clone()], HISTORY_PAGE);
    assert_eq!(s.room_preview(room), Some("first question"));

    assert!(s.evict_room(room));
    assert!(s.history(room).is_none());
    assert!(!s.evict_room(room), "already evicted");
    assert_eq!(s.room_preview(room), Some("first question"));
    assert_eq!(s.room_last_activity(room), Some(10));

    // Events for an evicted room update only metadata: nothing is buffered.
    let a = agent(c.id, room);
    s.upsert_agent(a.clone());
    let streaming = Message { status: MessageStatus::Streaming, author: Author::Agent(a.id), parts: vec![], ..msg(c.id, room, Author::System, 20, "") };
    s.apply(&Event::MessageCreated(streaming.clone()));
    for i in 0..100 {
        s.apply(&Event::MessageDelta { id: streaming.id, category: c.id, room, delta: PartDelta::Text { index: 0, text: format!("w{i} ") } });
    }
    s.apply(&Event::MessageFinished { id: streaming.id, category: c.id, room, status: MessageStatus::Complete });
    assert!(s.history(room).is_none());
    assert!(s.rooms.is_empty());
    assert_eq!(s.unread.get(&room), Some(&1));
    assert_eq!(s.room_last_activity(room), Some(20));
    let human = msg(c.id, room, Author::Human, 30, "a new question that is long enough");
    s.apply(&Event::MessageCreated(human));
    assert_eq!(s.room_preview(room), Some("a new question that is long enough"));
    assert!(s.rooms.is_empty());

    // Previews are capped.
    let long = msg(c.id, room, Author::Human, 40, &"x".repeat(10_000));
    s.upsert_message(long);
    assert_eq!(s.room_preview(room).unwrap().chars().count(), PREVIEW_CHARS);
}

#[test]
fn revisions_separate_metadata_from_message_content() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    s.select_room(Some(room));
    assert!(s.begin_history_load(room));
    let live = Message { status: MessageStatus::Streaming, parts: vec![], ..msg(c.id, room, Author::System, 10, "") };
    s.finish_history_load(room, vec![live.clone()], HISTORY_PAGE);
    let (meta, room_rev) = (s.meta_revision, s.history(room).unwrap().revision);

    // Streaming deltas change the room, not the navigation metadata.
    s.apply(&Event::MessageDelta { id: live.id, category: c.id, room, delta: PartDelta::Text { index: 0, text: "hi".into() } });
    assert_eq!(s.meta_revision, meta);
    assert!(s.history(room).unwrap().revision > room_rev);
    assert_eq!(s.history(room).unwrap().revision, s.revision);

    // Sub-zero / commits bump only the global revision.
    let rev = s.revision;
    s.apply(&Event::Committed {
        category: c.id,
        changeset: ChangesetInfo {
            id: ChangesetId::from_hex(&"ab".repeat(32)).unwrap(),
            parents: vec![],
            branch: "main".into(),
            author: Author::Human,
            message: "m".into(),
            created_ms: 1,
            files_changed: 1,
        },
    });
    assert!(s.revision > rev);
    assert_eq!(s.meta_revision, meta);

    // Metadata changes bump meta; identical ones do not.
    let a = agent(c.id, room);
    s.upsert_agent(a.clone());
    let meta2 = s.meta_revision;
    assert!(meta2 > meta);
    s.upsert_agent(a.clone());
    assert_eq!(s.meta_revision, meta2, "unchanged agent");
    s.select_category(Some(c.id));
    assert_eq!(s.meta_revision, meta2, "unchanged selection");
    assert!(s.set_error(Some("boom".into())));
    assert!(s.meta_revision > meta2);
    assert!(!s.set_error(Some("boom".into())));
}

// ───────────────────────── room and agent management ─────────────────────────

fn post(c: &Category, forum: &Channel, title: &str) -> ForumThread {
    ForumThread { id: ThreadId::new(), channel: forum.id, category: c.id, title: title.into(), tags: vec![], created_ms: 1, updated_ms: 1 }
}

fn question(c: &Category, a: &AgentInfo) -> PermissionRequest {
    PermissionRequest {
        id: PermissionId::new(),
        agent: a.id,
        category: c.id,
        subject: PermissionSubject::Network { host: "example.com".into() },
        reason: "r".into(),
        signature: "curl".into(),
        resolution: PermissionResolution::Pending,
        created_ms: 1,
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    }
}

#[test]
fn clearing_a_room_empties_it_and_drops_pages_in_flight() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let a = agent(c.id, room);
    s.begin_history_load(room);
    let page = vec![msg(c.id, room, Author::Human, 10, "hi"), msg(c.id, room, Author::Agent(a.id), 20, "hello")];
    s.finish_history_load(room, page.clone(), 50);
    s.apply(&Event::MessageCreated(msg(c.id, room, Author::Agent(a.id), 30, "more")));
    assert_eq!((s.unread.get(&room), s.room_preview(room)), (Some(&1), Some("more")));
    let (rev, meta, room_rev) = (s.revision, s.meta_revision, s.history(room).unwrap().revision);

    s.apply(&Event::RoomCleared { category: c.id, room });
    let h = s.history(room).unwrap();
    assert!(h.messages.is_empty() && h.load == LoadState::Loaded && !h.has_more);
    assert!(h.revision > room_rev && s.revision > rev && s.meta_revision > meta);
    assert_eq!((s.unread.get(&room), s.room_preview(room)), (None, None));
    assert_eq!(s.room_last_activity(room), Some(30), "the last activity stays");
    // Clearing it again leaves the metadata alone.
    let meta = s.meta_revision;
    s.apply(&Event::RoomCleared { category: c.id, room });
    assert_eq!(s.meta_revision, meta);

    // New messages after the clear show up normally.
    s.apply(&Event::MessageCreated(msg(c.id, room, Author::Human, 40, "again")));
    assert_eq!(s.messages(room).len(), 1);
    assert_eq!(s.room_preview(room), Some("again"));
}

#[test]
fn removing_a_message_fixes_unread_preview_and_a_page_in_flight() {
    let Fixture { mut s, c, general, forum } = fixture();
    let room = Room::channel(general.id);
    let a = agent(c.id, room);
    let first = msg(c.id, room, Author::Human, 10, "hi");
    let reply = msg(c.id, room, Author::Agent(a.id), 20, "hello");
    s.begin_history_load(room);
    s.finish_history_load(room, vec![first.clone()], 50);
    s.apply(&Event::MessageCreated(reply.clone()));
    assert_eq!((s.unread.get(&room), s.room_preview(room)), (Some(&1), Some("hello")));
    let meta = s.meta_revision;
    s.apply(&Event::MessageDeleted { id: reply.id, category: c.id, room });
    assert_eq!(s.messages(room).iter().map(|m| m.id).collect::<Vec<_>>(), [first.id]);
    assert_eq!(s.unread.get(&room), None, "the unread reply is gone");
    assert_eq!(s.room_preview(room), Some("hi"), "the preview falls back to the previous message");
    assert!(s.meta_revision > meta);
    // Deleting an unknown message is a no-op.
    let rev = s.revision;
    s.apply(&Event::MessageDeleted { id: MessageId::new(), category: c.id, room });
    assert_eq!(s.revision, rev);

    // A deletion while the first page is in flight is replayed onto it.
    let t = post(&c, &forum, "p");
    let proom = Room::thread(forum.id, t.id);
    s.set_threads(forum.id, vec![t.clone()]);
    let page = vec![msg(c.id, proom, Author::Human, 10, "a"), msg(c.id, proom, Author::Human, 11, "b")];
    s.begin_history_load(proom);
    s.apply(&Event::MessageDeleted { id: page[1].id, category: c.id, room: proom });
    s.finish_history_load(proom, page.clone(), 50);
    assert_eq!(s.messages(proom).iter().map(|m| m.id).collect::<Vec<_>>(), [page[0].id]);
}

#[test]
fn deleting_a_post_drops_it_and_its_agents_and_deselects() {
    let Fixture { mut s, c, general, forum } = fixture();
    let keep = post(&c, &forum, "keep");
    let gone = post(&c, &forum, "gone");
    s.set_threads(forum.id, vec![keep.clone(), gone.clone()]);
    let room = Room::thread(forum.id, gone.id);
    let a = agent(c.id, room);
    let other = agent(c.id, Room::channel(general.id));
    s.upsert_agent(a.clone());
    s.upsert_agent(other.clone());
    s.set_permissions(None, vec![question(&c, &a)]);
    s.select_room(Some(room));
    s.begin_history_load(room);
    s.finish_history_load(room, vec![msg(c.id, room, Author::Human, 5, "x")], 50);
    s.apply(&Event::ThreadDeleted { id: gone.id, forum: forum.id, category: c.id });
    assert_eq!(s.threads_of(forum.id).iter().map(|t| t.id).collect::<Vec<_>>(), [keep.id]);
    assert!(s.history(room).is_none() && s.room_preview(room).is_none());
    assert_eq!(s.selected_room, None);
    assert!(!s.agents.contains_key(&a.id) && s.agents.contains_key(&other.id));
    assert!(s.permissions.is_empty());
    // A second deletion is a no-op.
    let meta = s.meta_revision;
    s.apply(&Event::ThreadDeleted { id: gone.id, forum: forum.id, category: c.id });
    assert_eq!(s.meta_revision, meta);
}

#[test]
fn a_removed_agent_keeps_its_name_and_drops_its_questions() {
    let Fixture { mut s, c, general, .. } = fixture();
    let room = Room::channel(general.id);
    let mut a = agent(c.id, room);
    a.spec.name = "Atlas".into();
    s.upsert_agent(a.clone());
    s.set_permissions(None, vec![question(&c, &a)]);
    s.update_prefs(|p| {
        p.fast_agents.insert(a.id);
    });
    s.apply(&Event::AgentRemoved { id: a.id, category: c.id });
    assert!(!s.agents.contains_key(&a.id));
    assert!(s.permissions.is_empty());
    assert_eq!(s.author_name(Author::Agent(a.id)), "Atlas");
    assert_eq!(s.former_author(a.id), Some("Atlas"));
    assert!(!s.prefs.fast_agents.contains(&a.id), "per-agent preferences are forgotten");
    let meta = s.meta_revision;
    s.apply(&Event::AgentRemoved { id: a.id, category: c.id });
    assert_eq!(s.meta_revision, meta, "a repeated removal changes nothing");
    // Deleting the project forgets the names of its former agents.
    s.apply(&Event::CategoryDeleted { id: c.id });
    assert_eq!(s.former_author(a.id), None);
}

#[test]
fn a_moved_channel_survives_a_late_deletion_from_its_old_project() {
    let Fixture { mut s, c, general, .. } = fixture();
    let other = cat("q", 1);
    s.upsert_category(other.clone());
    let mut moved = general.clone();
    moved.category = other.id;
    s.apply(&Event::ChannelUpserted(moved.clone()));
    assert_eq!(s.category_of_room(Room::channel(general.id)), Some(other.id));
    assert!(s.channels_of(c.id).iter().all(|ch| ch.id != general.id));
    s.apply(&Event::ChannelDeleted { id: general.id, category: c.id });
    assert_eq!(s.channel(general.id).map(|ch| ch.category), Some(other.id), "the stale deletion is ignored");
    s.apply(&Event::ChannelDeleted { id: general.id, category: other.id });
    assert!(s.channel(general.id).is_none());
}

#[test]
fn management_requests_map_to_capabilities() {
    let room = Room::channel(ChannelId::new());
    assert_eq!(ManageAction::of(&Request::ClearRoom { room }), Some(ManageAction::ClearRoom));
    assert_eq!(
        ManageAction::of(&Request::ForkRoom { room, through: None, into: None, agents: true, only_agent: None }),
        Some(ManageAction::ForkRoom)
    );
    assert_eq!(ManageAction::of(&Request::ListCategories), None);
    assert!(StoreState::new().can(ManageAction::ForkRoom));
    assert!(is_unsupported("BadRequest: not available yet in this mlcd"));
    assert!(is_unsupported("unsupported request `fork_room`"));
    assert!(!is_unsupported("NotFound: room"));
}
