//! The client-side delivery queue on gpui's TestAppContext against the
//! MockSource (real worker threads per turn): the archive outbox scenarios,
//! ported to `AppStore`, plus offline targets, agentless rooms and change
//! notification. Mock turns run on real threads, so these tests allow the
//! scheduler to be woken from them (`allow_parking`).

use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::*;
use mlc_ui_state::*;
use std::sync::Arc;
use std::time::Duration;

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..2000 {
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

/// The seeded demo on an AppStore, with Atlas (#general) and Quill (#parser-rewrite).
fn demo(cx: &mut TestAppContext, permission_every: u32) -> (Arc<MockSource>, Entity<AppStore>, AgentInfo, AgentInfo) {
    // Mock agents run on real threads and wake the store from there.
    cx.executor().allow_parking();
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every }));
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4 && !s.permissions.is_empty());
    let (a, b) = store.read_with(cx, |s, _| (agent_named(s, "Atlas"), agent_named(s, "Quill")));
    (src, store, a, b)
}

fn agent_named(store: &AppStore, name: &str) -> AgentInfo { store.agents.values().find(|a| a.spec.name == name).cloned().unwrap() }

/// The whole conversation of `room`, straight from the source.
fn history(src: &MockSource, room: Room) -> Vec<Message> {
    match src.handle(Request::History { room, before: None, limit: 100_000 }).unwrap() {
        Response::Messages(m) => m,
        other => panic!("unexpected {other:?}"),
    }
}

fn enqueue(cx: &mut TestAppContext, store: &Entity<AppStore>, room: Room, text: &str, mode: QueueMode, targets: Vec<AgentId>) -> Result<(), String> {
    store.update(cx, |s, cx| s.enqueue(room, text.into(), vec![], mode, targets, cx))
}

#[gpui::test]
fn paused_drafts_are_shared_reorderable_and_delivered_in_order(cx: &mut TestAppContext) {
    let (src, store, a, b) = demo(cx, 0);
    let before = history(&src, a.room).len();
    store.update(cx, |s, cx| s.pause_queue(a.room, true, cx));
    for text in ["alpha", "discard", "beta"] {
        enqueue(cx, &store, a.room, text, QueueMode::Serial, vec![]).unwrap();
    }
    cx.run_until_parked();
    let view = store.read_with(cx, |s, _| s.queue(a.room));
    assert!(view.paused);
    store.read_with(cx, |s, _| {
        assert_eq!(s.queue_count(), 3);
        assert_eq!(s.active_queues(), vec![(a.room, view.clone())]);
    });
    assert_eq!(history(&src, a.room).len(), before);
    assert_eq!(store.update(cx, |s, cx| s.remove_job(b.room, view.jobs[1].id, cx)), None);
    assert_eq!(store.update(cx, |s, cx| s.remove_job(a.room, view.jobs[1].id, cx)).as_deref(), Some("discard"));
    store.update(cx, |s, cx| {
        s.move_job(a.room, view.jobs[2].id, true, cx);
        s.pause_queue(a.room, false, cx);
    });
    pump(cx, &store, |s| s.queue_count() == 0);
    let msgs = history(&src, a.room);
    let delivered = &msgs[before..];
    assert_eq!(delivered.len(), 4);
    assert_eq!(delivered[0].text(), "beta");
    assert_eq!(delivered[1].author, Author::Agent(a.id));
    assert_eq!(delivered[2].text(), "alpha");
    assert_eq!(delivered[3].author, Author::Agent(a.id));
    // Serial jobs leave no "recent delivery" behind, and the queue is gone.
    store.read_with(cx, |s, _| {
        assert!(s.queue(a.room).recent.is_empty() && s.latest_delivery(a.room).is_none());
        assert!(s.active_queues().is_empty());
    });
}

#[gpui::test]
fn parallel_turns_can_wait_for_separate_permissions_at_the_same_time(cx: &mut TestAppContext) {
    let (src, store, a, b) = demo(cx, 1);
    enqueue(cx, &store, a.room, "review", QueueMode::Parallel, vec![a.id, b.id, a.id]).unwrap();
    enqueue(cx, &store, a.room, "later", QueueMode::ByAgent, vec![b.id]).unwrap();
    pump(cx, &store, |s| [a.id, b.id].iter().all(|id| s.permissions.values().any(|p| p.agent == *id)));
    let view = store.read_with(cx, |s, _| s.queue(a.room));
    assert_eq!(view.jobs.len(), 3);
    assert!(view.jobs[0].running && view.jobs[1].running && !view.jobs[2].running);
    assert_eq!(store.update(cx, |s, cx| s.remove_job(a.room, view.jobs[0].id, cx)), None);
    assert!(!history(&src, b.room).iter().any(|m| m.text().contains("later")));
    let t = store.update(cx, |s, cx| s.clear_room(b.room, cx));
    run(cx, t).unwrap();
    let t = store.update(cx, |s, cx| s.clear_room(a.room, cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.queue_count() == 0);
    assert!(store.read_with(cx, |s, _| s.queue(a.room).jobs.is_empty()));
    // Nothing was dispatched after the clear.
    cx.run_until_parked();
    assert!(!history(&src, b.room).iter().any(|m| m.text().contains("later")));
}

#[gpui::test]
fn route_passes_only_the_visible_reply_to_the_next_agent(cx: &mut TestAppContext) {
    let (src, store, a, b) = demo(cx, 0);
    let before = history(&src, b.room).len();
    enqueue(cx, &store, a.room, "review results", QueueMode::Route, vec![a.id, b.id]).unwrap();
    pump(cx, &store, |s| s.queue_count() == 0);
    let reply = history(&src, a.room).last().unwrap().clone();
    assert_eq!(reply.author, Author::Agent(a.id));
    let reply = reply.text();
    assert!(!reply.is_empty() && !reply.contains('@'));
    // Reasoning and tool parts are not passed on; the target is addressed.
    assert_eq!(history(&src, b.room)[before].text(), format!("@quill review results\n\nPrevious step by Atlas:\n{reply}"));
    let recent = store.read_with(cx, |s, _| s.queue(a.room).recent);
    assert_eq!(recent.iter().map(|d| d.agent).collect::<Vec<_>>(), [b.id, a.id]);
    assert!(recent.iter().all(|d| !d.failed));
    assert_eq!(store.read_with(cx, |s, _| s.latest_delivery(a.room).unwrap().room), b.room);
    let t = store.update(cx, |s, cx| s.clear_room(b.room, cx));
    run(cx, t).unwrap();
    assert_eq!(store.read_with(cx, |s, _| s.queue(a.room).recent.len()), 1);
}

#[gpui::test]
fn route_hands_on_a_watched_reply_from_the_store(cx: &mut TestAppContext) {
    let (src, store, a, b) = demo(cx, 0);
    // Both rooms displayed: the reply's text comes from the loaded history.
    let _watch = store.update(cx, |s, cx| [s.watch_room(a.room, cx), s.watch_room(b.room, cx)]);
    pump(cx, &store, |s| [a.room, b.room].iter().all(|r| s.history(*r).is_some_and(|h| h.load == LoadState::Loaded)));
    let before = history(&src, b.room).len();
    enqueue(cx, &store, b.room, "@atlas summarize", QueueMode::Route, vec![a.id, b.id]).unwrap();
    pump(cx, &store, |s| s.queue_count() == 0);
    let a_msgs = history(&src, a.room);
    // The target was named already: no prefix for Atlas; Quill is addressed and Atlas's mention defused.
    assert_eq!(a_msgs[a_msgs.len() - 2].text(), "@atlas summarize");
    let reply = a_msgs.last().unwrap().text();
    let b_msgs = history(&src, b.room);
    assert_eq!(b_msgs[before].text(), format!("@quill @\u{2060}atlas summarize\n\nPrevious step by Atlas:\n{reply}"));
    assert_eq!(b_msgs.last().unwrap().author, Author::Agent(b.id));
    store.read_with(cx, |s, _| {
        assert_eq!(s.message(b.room, b_msgs.last().unwrap().id).map(|m| m.status.clone()), Some(MessageStatus::Complete));
        assert_eq!(s.latest_delivery(b.room).map(|d| d.message), Some(b_msgs.last().unwrap().id));
    });
}

#[gpui::test]
fn cancelled_route_never_starts_the_next_agent(cx: &mut TestAppContext) {
    let (src, store, a, b) = demo(cx, 1);
    let before = history(&src, b.room).len();
    enqueue(cx, &store, a.room, "review", QueueMode::Route, vec![a.id, b.id]).unwrap();
    pump(cx, &store, |s| s.permissions.values().any(|p| p.agent == a.id));
    let id = history(&src, a.room).iter().rev().find(|m| m.author == Author::Agent(a.id) && m.status == MessageStatus::Streaming).unwrap().id;
    src.handle(Request::CancelMessage { id }).unwrap();
    pump(cx, &store, |s| s.queue_count() == 0);
    cx.run_until_parked();
    assert_eq!(history(&src, b.room).len(), before);
    store.read_with(cx, |s, _| {
        assert!(s.queue(a.room).recent.is_empty(), "a cancelled reply is not a delivery");
        assert!(!s.queue(a.room).paused, "cancelling is not a failure");
    });
}

#[gpui::test]
fn seeded_permission_blocks_dispatch_and_cross_project_targets_are_rejected_atomically(cx: &mut TestAppContext) {
    let (src, store, a, _) = demo(cx, 0);
    let (request, outside) = store.read_with(cx, |s, _| {
        let outside = s.agents.values().find(|agent| agent.category != a.category).unwrap().id;
        (s.permissions.values().next().unwrap().clone(), outside)
    });
    let err = enqueue(cx, &store, a.room, "invalid", QueueMode::Parallel, vec![a.id, outside]).unwrap_err();
    assert_eq!(err, "Choose agents from this project.");
    assert!(store.read_with(cx, |s, _| s.queue(a.room).jobs.is_empty()));
    enqueue(cx, &store, a.room, "reconnect", QueueMode::ByAgent, vec![request.agent]).unwrap();
    cx.run_until_parked();
    assert!(!store.read_with(cx, |s, _| s.queue(a.room).jobs[0].running));
    src.handle(Request::ResolvePermission { id: request.id, allow: true, scope: PermissionScope::Once, reason: None }).unwrap();
    pump(cx, &store, |s| s.queue_count() == 0);
    let target = store.read_with(cx, |s, _| s.agents[&request.agent].clone());
    let msgs = history(&src, target.room);
    assert_eq!(msgs.last().unwrap().author, Author::Agent(target.id));
    assert_eq!(msgs[msgs.len() - 2].text(), "@bolt reconnect");
    assert_eq!(store.read_with(cx, |s, _| s.latest_delivery(a.room).map(|d| d.agent)), Some(target.id));
}

#[gpui::test]
fn offline_targets_are_brought_online_or_pause_their_conversation(cx: &mut TestAppContext) {
    let (src, store, a, b) = demo(cx, 0);
    // An explicit target that is offline gets the message as it comes online.
    let t = store.update(cx, |s, cx| s.stop_agent(b.id, cx));
    run(cx, t).unwrap();
    enqueue(cx, &store, a.room, "wake up", QueueMode::ByAgent, vec![b.id]).unwrap();
    pump(cx, &store, |s| s.queue_count() == 0);
    let msgs = history(&src, b.room);
    assert_eq!(msgs.last().unwrap().author, Author::Agent(b.id));
    assert_eq!(msgs[msgs.len() - 2].text(), "@quill wake up");
    assert!(store.read_with(cx, |s, _| s.agents[&b.id].state.lifecycle().is_online()));

    // The room's own agent offline: the Serial queue pauses and keeps the draft.
    let t = store.update(cx, |s, cx| s.stop_agent(a.id, cx));
    run(cx, t).unwrap();
    let before = history(&src, a.room).len();
    enqueue(cx, &store, a.room, "hello", QueueMode::Serial, vec![]).unwrap();
    pump(cx, &store, |s| s.queue(a.room).paused);
    store.read_with(cx, |s, _| {
        assert_eq!(s.queue(a.room).jobs.len(), 1);
        assert!(s.last_error.as_deref().is_some_and(|e| e.contains("@atlas is offline")), "{:?}", s.last_error);
    });
    assert_eq!(history(&src, a.room).len(), before);
    // Back online and resumed: delivered.
    let t = store.update(cx, |s, cx| s.agent_on(AgentRef::Id { id: a.id }, None, cx));
    run(cx, t).unwrap();
    store.update(cx, |s, cx| s.pause_queue(a.room, false, cx));
    pump(cx, &store, |s| s.queue_count() == 0);
    let msgs = history(&src, a.room);
    assert_eq!(msgs[before].text(), "hello");
    assert_eq!(msgs.last().unwrap().author, Author::Agent(a.id));
}

#[gpui::test]
fn agentless_rooms_get_a_plain_post_and_removed_agents_drop_their_jobs(cx: &mut TestAppContext) {
    let (src, store, a, b) = demo(cx, 0);
    let website = store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "website").unwrap().id;
        Room::channel(s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id)
    });
    enqueue(cx, &store, website, "note to self", QueueMode::Serial, vec![]).unwrap();
    pump(cx, &store, |s| s.queue_count() == 0);
    let msgs = history(&src, website);
    assert_eq!(msgs.last().unwrap().text(), "note to self");
    assert_eq!(msgs.last().unwrap().author, Author::Human);

    // A forum itself is not a conversation; a post is.
    let forum = store.read_with(cx, |s, _| s.channels_of(a.category).iter().find(|c| c.kind == ChannelKind::Forum).unwrap().id);
    let err = enqueue(cx, &store, Room::channel(forum), "x", QueueMode::Serial, vec![]).unwrap_err();
    assert_eq!(err, "Select a post to send a message.");
    assert_eq!(enqueue(cx, &store, a.room, " ", QueueMode::Serial, vec![]).unwrap_err(), "Enter a message before adding it to the queue.");
    assert_eq!(enqueue(cx, &store, a.room, "x", QueueMode::ByAgent, vec![]).unwrap_err(), "Choose an agent for this message.");

    // Paused jobs for an agent that is removed go with it.
    store.update(cx, |s, cx| s.pause_queue(a.room, true, cx));
    enqueue(cx, &store, a.room, "for quill", QueueMode::ByAgent, vec![b.id]).unwrap();
    enqueue(cx, &store, a.room, "route", QueueMode::Route, vec![a.id, b.id]).unwrap();
    enqueue(cx, &store, a.room, "mine", QueueMode::Serial, vec![]).unwrap();
    let t = store.update(cx, |s, cx| s.remove_agent(b.id, cx));
    run(cx, t).unwrap();
    let jobs = store.read_with(cx, |s, _| s.queue(a.room).jobs);
    assert_eq!(jobs.iter().map(|j| j.text.as_str()).collect::<Vec<_>>(), ["mine"]);
}

#[gpui::test]
fn queue_changes_notify_without_touching_state_revisions(cx: &mut TestAppContext) {
    let (_src, store, a, _) = demo(cx, 0);
    let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = changes.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&store, move |_, ev: &StoreEvent, _| {
            if *ev == StoreEvent::QueueChanged {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        })
    });
    let (rev, meta) = store.read_with(cx, |s, _| (s.queue_revision(), s.meta_revision));
    store.update(cx, |s, cx| s.pause_queue(a.room, true, cx));
    store.update(cx, |s, cx| s.pause_queue(a.room, true, cx));
    store.read_with(cx, |s, _| {
        assert_eq!(s.queue_revision(), rev + 1, "a repeated pause changes nothing");
        assert_eq!(s.meta_revision, meta);
        assert!(s.is_queue_paused(a.room));
    });
    assert_eq!(changes.load(std::sync::atomic::Ordering::SeqCst), 1);
    // A refused draft changes nothing either.
    assert!(enqueue(cx, &store, a.room, "", QueueMode::Serial, vec![]).is_err());
    assert_eq!(store.read_with(cx, |s, _| s.queue_revision()), rev + 1);
    enqueue(cx, &store, a.room, "x", QueueMode::Serial, vec![]).unwrap();
    let job = store.read_with(cx, |s, _| s.queue(a.room).jobs[0].clone());
    assert_eq!(store.update(cx, |s, cx| s.take_job(a.room, job.id, cx)), Some(job));
    assert_eq!(changes.load(std::sync::atomic::Ordering::SeqCst), 3);
}
