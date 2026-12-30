use mlc_protocol::*;
use mlc_store::{Approval, Store, StoreError};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn tmp_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("malachite.db")).unwrap();
    (dir, store)
}

fn category(name: &str, position: u32) -> Category {
    Category { id: CategoryId::new(), name: name.into(), root: PathBuf::from(format!("/src/{name}")), position, created_ms: now_ms() }
}

fn channel(cat: CategoryId, name: &str, kind: ChannelKind, position: u32) -> Channel {
    Channel { id: ChannelId::new(), category: cat, name: name.into(), kind, topic: None, position, created_ms: now_ms(), icon: None, icon_color: None }
}

fn thread(ch: &Channel, title: &str, updated_ms: Millis) -> ForumThread {
    ForumThread {
        id: ThreadId::new(),
        channel: ch.id,
        category: ch.category,
        title: title.into(),
        tags: vec!["bug".into(), "p1".into()],
        created_ms: 1,
        updated_ms,
    }
}

fn message(cat: CategoryId, room: Room, text: &str) -> Message {
    Message {
        id: MessageId::new(),
        category: cat,
        room,
        author: Author::Human,
        created_ms: now_ms(),
        parts: vec![Part::Text { text: text.into() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    }
}

fn agent(cat: CategoryId, room: Room, name: &str) -> AgentInfo {
    AgentInfo {
        id: AgentId::new(),
        category: cat,
        room,
        spec: AgentSpec {
            name: name.into(),
            provider: ProviderId::Custom("mock".into()),
            model: "echo".into(),
            system_prompt: Some("be nice".into()),
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: format!("agent/{name}"),
        workdir: PathBuf::from("/tmp/work"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: now_ms(),
        meta: Default::default(),
    }
}

fn permission(cat: CategoryId, agent: AgentId, sig: &str) -> PermissionRequest {
    PermissionRequest {
        id: PermissionId::new(),
        agent,
        category: cat,
        subject: PermissionSubject::Command { command: format!("{sig} --all"), cwd: PathBuf::from("/w") },
        reason: "unknown binary".into(),
        signature: sig.into(),
        resolution: PermissionResolution::Pending,
        created_ms: now_ms(),
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    }
}

/// A category with one text channel and one forum (+ one thread).
struct Fixture {
    cat: Category,
    text: Channel,
    forum: Channel,
    th: ForumThread,
}

fn fixture(store: &Store) -> Fixture {
    let cat = category("proj", 0);
    store.insert_category(&cat).unwrap();
    let text = channel(cat.id, "general", ChannelKind::Text, 0);
    let forum = channel(cat.id, "tasks", ChannelKind::Forum, 1);
    store.insert_channel(&text).unwrap();
    store.insert_channel(&forum).unwrap();
    let th = thread(&forum, "fix flaky test", 10);
    store.insert_thread(&th).unwrap();
    Fixture { cat, text, forum, th }
}

// ───────────────────────────── categories / channels / threads ─────────────

#[test]
fn category_crud() {
    let (_d, s) = tmp_store();
    assert_eq!(s.next_category_position().unwrap(), 0);
    let b = category("b", 1);
    let a = category("a", 0);
    s.insert_category(&b).unwrap();
    s.insert_category(&a).unwrap();
    assert_eq!(s.list_categories().unwrap(), vec![a.clone(), b.clone()]);
    assert_eq!(s.get_category(a.id).unwrap(), Some(a.clone()));
    assert_eq!(s.get_category(CategoryId::new()).unwrap(), None);
    assert_eq!(s.next_category_position().unwrap(), 2);

    // duplicate insert → constraint
    assert!(s.insert_category(&a).unwrap_err().is_constraint());

    let renamed = s.rename_category(a.id, "alpha").unwrap();
    assert_eq!(renamed.name, "alpha");
    assert_eq!(s.get_category(a.id).unwrap().unwrap().name, "alpha");
    assert!(s.rename_category(CategoryId::new(), "x").unwrap_err().is_not_found());

    let mut b2 = b.clone();
    b2.position = 0;
    b2.name = "bee".into();
    s.upsert_category(&b2).unwrap();
    assert_eq!(s.get_category(b.id).unwrap(), Some(b2));

    assert!(s.delete_category(a.id).unwrap());
    assert!(!s.delete_category(a.id).unwrap());
    assert_eq!(s.list_categories().unwrap().len(), 1);
}

#[test]
fn channel_crud_and_fk() {
    let (_d, s) = tmp_store();
    let cat = category("p", 0);
    s.insert_category(&cat).unwrap();

    // unknown category → FK violation
    let orphan = channel(CategoryId::new(), "x", ChannelKind::Text, 0);
    assert!(s.insert_channel(&orphan).unwrap_err().is_constraint());

    let c2 = channel(cat.id, "two", ChannelKind::Forum, 1);
    let mut c1 = channel(cat.id, "one", ChannelKind::Text, 0);
    c1.topic = Some("talk".into());
    s.insert_channel(&c2).unwrap();
    s.insert_channel(&c1).unwrap();
    assert_eq!(s.list_channels(cat.id).unwrap(), vec![c1.clone(), c2.clone()]);
    assert_eq!(s.list_channels(CategoryId::new()).unwrap(), vec![]);
    assert_eq!(s.next_channel_position(cat.id).unwrap(), 2);
    assert_eq!(s.get_channel(c2.id).unwrap().unwrap().kind, ChannelKind::Forum);

    assert_eq!(s.rename_channel(c1.id, "uno").unwrap().name, "uno");
    assert_eq!(s.set_channel_topic(c1.id, None).unwrap().topic, None);
    assert_eq!(s.set_channel_topic(c1.id, Some("t")).unwrap().topic.as_deref(), Some("t"));
    assert!(s.rename_channel(ChannelId::new(), "x").unwrap_err().is_not_found());

    assert!(s.delete_channel(c1.id).unwrap());
    assert_eq!(s.list_channels(cat.id).unwrap(), vec![c2]);
}

#[test]
fn channel_icon_is_a_patch_of_two_independent_parts() {
    let (_d, s) = tmp_store();
    let cat = category("p", 0);
    s.insert_category(&cat).unwrap();
    let mut ch = channel(cat.id, "general", ChannelKind::Text, 0);
    s.insert_channel(&ch).unwrap();
    assert_eq!((ch.icon.clone(), ch.icon_color.clone()), (None, None), "a new channel has the default look");
    let look = |c: &Channel| (c.icon.clone(), c.icon_color.clone());
    let named = |icon: &str, color: &str| (Some(icon.to_owned()), Some(color.to_owned()));

    // Setting both returns the updated channel and is what a later read sees.
    let set = s.set_channel_icon(ch.id, Some(Some("rocket-launch")), Some(Some("teal"))).unwrap();
    assert_eq!(look(&set), named("rocket-launch", "teal"));
    assert_eq!(s.get_channel(ch.id).unwrap().unwrap(), set);
    assert_eq!(s.list_channels(cat.id).unwrap(), vec![set.clone()]);

    // A part left out stays; `Some(None)` is the default for that part only.
    assert_eq!(look(&s.set_channel_icon(ch.id, None, Some(Some("pink"))).unwrap()), named("rocket-launch", "pink"));
    assert_eq!(look(&s.set_channel_icon(ch.id, Some(Some("bug")), None).unwrap()), named("bug", "pink"));
    assert_eq!(look(&s.set_channel_icon(ch.id, Some(None), None).unwrap()), (None, Some("pink".to_owned())));
    assert_eq!(look(&s.set_channel_icon(ch.id, None, Some(None)).unwrap()), (None, None));
    // Nothing to change is allowed and changes nothing.
    s.set_channel_icon(ch.id, Some(Some("star")), Some(Some("red"))).unwrap();
    assert_eq!(look(&s.set_channel_icon(ch.id, None, None).unwrap()), named("star", "red"));
    assert_eq!(look(&s.set_channel_icon(ch.id, Some(None), Some(None)).unwrap()), (None, None));

    // Renaming and topic changes don't touch the look...
    s.set_channel_icon(ch.id, Some(Some("rocket-launch")), Some(Some("teal"))).unwrap();
    assert_eq!(s.rename_channel(ch.id, "ship").unwrap().icon.as_deref(), Some("rocket-launch"));
    assert_eq!(s.set_channel_topic(ch.id, Some("t")).unwrap().icon_color.as_deref(), Some("teal"));
    // ...while an upsert writes the whole channel, look included.
    ch.icon = Some("bug".into());
    s.upsert_channel(&ch).unwrap();
    assert_eq!(look(&s.get_channel(ch.id).unwrap().unwrap()), (Some("bug".to_owned()), None));

    assert!(s.set_channel_icon(ChannelId::new(), Some(Some("bug")), None).unwrap_err().is_not_found());
}

/// The store keeps whatever name it is given (the daemon checks them), and a change of one part leaves
/// the other alone even when this build wouldn't have accepted that name: an icon a newer client chose
/// survives a color change.
#[test]
fn a_stored_name_this_build_does_not_know_survives_a_change_of_the_other_part() {
    let (_d, s) = tmp_store();
    let cat = category("p", 0);
    s.insert_category(&cat).unwrap();
    let mut ch = channel(cat.id, "general", ChannelKind::Text, 0);
    ch.icon = Some("an-icon-from-the-future".into());
    s.insert_channel(&ch).unwrap();
    let after = s.set_channel_icon(ch.id, None, Some(Some("blue"))).unwrap();
    assert_eq!((after.icon.as_deref(), after.icon_color.as_deref()), (Some("an-icon-from-the-future"), Some("blue")));
    // Only an explicit reset removes it.
    assert_eq!(s.set_channel_icon(ch.id, Some(None), None).unwrap().icon, None);
}

#[test]
fn thread_crud_and_ordering() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let older = thread(&f.forum, "older", 5);
    s.insert_thread(&older).unwrap();
    let list = s.list_threads(f.forum.id).unwrap();
    assert_eq!(list, vec![f.th.clone(), older.clone()]);
    assert_eq!(s.get_thread(older.id).unwrap().unwrap().tags, vec!["bug".to_string(), "p1".into()]);
    assert_eq!(s.list_category_threads(f.cat.id).unwrap().len(), 2);

    // a message in `older` bumps it to the top
    let mut m = message(f.cat.id, Room::thread(f.forum.id, older.id), "hi");
    m.created_ms = 100;
    s.insert_message(&m).unwrap();
    let list = s.list_threads(f.forum.id).unwrap();
    assert_eq!(list[0].id, older.id);
    assert_eq!(list[0].updated_ms, 100);

    // touch never goes backwards
    assert_eq!(s.touch_thread(older.id, 50).unwrap().updated_ms, 100);
    assert_eq!(s.touch_thread(older.id, 200).unwrap().updated_ms, 200);
    assert!(s.touch_thread(ThreadId::new(), 1).unwrap_err().is_not_found());

    assert_eq!(s.rename_thread(older.id, "renamed").unwrap().title, "renamed");
    assert!(s.delete_thread(older.id).unwrap());
    assert_eq!(s.get_message(m.id).unwrap(), None, "thread messages cascade");
    assert_eq!(s.list_threads(f.forum.id).unwrap(), vec![f.th]);
}

// ───────────────────────────── messages / history ──────────────────────────

#[test]
fn message_roundtrip_all_parts() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let ag = AgentId::new();
    let m = Message {
        id: MessageId::new(),
        category: f.cat.id,
        room: Room::channel(f.text.id),
        author: Author::Agent(ag),
        created_ms: 42,
        parts: vec![
            Part::Text { text: "hello **world**".into() },
            Part::Reasoning { text: "hmm".into() },
            Part::ToolCall { call_id: "c1".into(), name: "bash".into(), input: json!({"cmd": "ls", "n": [1, 2]}) },
            Part::ToolResult { call_id: "c1".into(), output: "a\nb".into(), is_error: false },
            Part::ContextInjected { summary: "repo map".into(), tokens: 1200 },
            Part::Commit { changeset: ChangesetId([3; 32]), summary: "fix".into(), files_changed: 2 },
            Part::Permission { request: permission(f.cat.id, ag, "cargo test") },
            Part::Usage { input_tokens: 10, output_tokens: 20, cached_tokens: 5 },
        ],
        status: MessageStatus::Failed { error: "boom".into() },
        place: Default::default(),
    };
    s.insert_message(&m).unwrap();
    // The store numbers what it inserts; everything else comes back as it went in.
    let mut stored = m.clone();
    stored.place.seq = 1;
    assert_eq!(s.get_message(m.id).unwrap(), Some(stored));
    assert!(s.insert_message(&m).unwrap_err().is_constraint());
    assert_eq!(s.get_message(MessageId::new()).unwrap(), None);

    // message in unknown channel → FK violation
    let bad = message(f.cat.id, Room::channel(ChannelId::new()), "x");
    assert!(s.insert_message(&bad).unwrap_err().is_constraint());
}

#[test]
fn upsert_keeps_history_position() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let room = Room::channel(f.text.id);
    let mut streaming = message(f.cat.id, room, "");
    streaming.status = MessageStatus::Streaming;
    streaming.parts.clear();
    s.upsert_message(&streaming).unwrap(); // upsert as insert
    let after = message(f.cat.id, room, "later");
    s.insert_message(&after).unwrap();

    streaming.apply(&PartDelta::Text { index: 0, text: "partial".into() });
    s.upsert_message(&streaming).unwrap();
    streaming.apply(&PartDelta::Text { index: 0, text: " done".into() });
    streaming.status = MessageStatus::Complete;
    s.upsert_message(&streaming).unwrap();

    let h = s.history(room, None, 10).unwrap();
    assert_eq!(h.len(), 2);
    assert_eq!(h[0].id, streaming.id);
    assert_eq!(h[0].text(), "partial done");
    assert_eq!(h[0].status, MessageStatus::Complete);
    assert_eq!(h[1].id, after.id);

    let upd = s
        .update_message(after.id, |m| {
            m.parts.push(Part::Usage { input_tokens: 1, output_tokens: 2, cached_tokens: 0 });
            m.id = MessageId::new(); // ignored
        })
        .unwrap();
    assert_eq!(upd.id, after.id);
    assert_eq!(s.get_message(after.id).unwrap().unwrap().parts.len(), 2);
    assert!(s.update_message(MessageId::new(), |_| {}).unwrap_err().is_not_found());

    assert_eq!(s.message_count(room).unwrap(), 2);
    assert!(s.delete_message(after.id).unwrap());
    assert!(!s.delete_message(after.id).unwrap());
    assert_eq!(s.message_count(room).unwrap(), 1);
}

#[test]
fn history_paging_newest_last_exclusive_cursor() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let room = Room::channel(f.text.id);
    let troom = Room::thread(f.forum.id, f.th.id);
    // Same created_ms on purpose: ordering must follow insertion order.
    let mut ids = Vec::new();
    let mut batch = Vec::new();
    for i in 0..25 {
        let mut m = message(f.cat.id, room, &format!("m{i}"));
        m.created_ms = 1000;
        ids.push(m.id);
        batch.push(m);
        // noise in other rooms
        s.insert_message(&message(f.cat.id, troom, &format!("t{i}"))).unwrap();
    }
    s.upsert_messages(&batch).unwrap();
    assert_eq!(s.message_count(room).unwrap(), 25);
    assert_eq!(s.message_count(troom).unwrap(), 25);
    assert_eq!(s.message_count(Room::channel(f.forum.id)).unwrap(), 0, "thread msgs are not in the bare channel");

    let p1 = s.history(room, None, 10).unwrap();
    assert_eq!(p1.iter().map(|m| m.id).collect::<Vec<_>>(), ids[15..25]);
    let p2 = s.history(room, Some(p1[0].id), 10).unwrap();
    assert_eq!(p2.iter().map(|m| m.id).collect::<Vec<_>>(), ids[5..15]);
    let p3 = s.history(room, Some(p2[0].id), 10).unwrap();
    assert_eq!(p3.iter().map(|m| m.id).collect::<Vec<_>>(), ids[0..5]);
    let p4 = s.history(room, Some(p3[0].id), 10).unwrap();
    assert!(p4.is_empty());
    assert!(s.history(room, None, 0).unwrap().is_empty());

    // whole history in one page
    let all = s.history(room, None, 1000).unwrap();
    assert_eq!(all.iter().map(|m| m.id).collect::<Vec<_>>(), ids);
    assert!(all.iter().all(|m| m.room == room));

    // thread history
    let th = s.history(troom, None, 5).unwrap();
    assert_eq!(th.len(), 5);
    assert_eq!(th.last().unwrap().text(), "t24");
    assert!(th.iter().all(|m| m.room == troom));

    // unknown cursor: falls back to ULID ordering
    let future = MessageId(ulid::Ulid::from_parts(now_ms() + 3_600_000, 0));
    assert_eq!(s.history(room, Some(future), 100).unwrap().len(), 25);
    let past = MessageId(ulid::Ulid::from_parts(1, 0));
    assert!(s.history(room, Some(past), 100).unwrap().is_empty());
    // cursor from another room: treated like an unknown cursor (ULID ordering)
    let other = s.history(troom, None, 1).unwrap()[0].id;
    let expect: Vec<MessageId> = ids.iter().copied().filter(|id| *id < other).collect();
    assert_eq!(s.history(room, Some(other), 100).unwrap().iter().map(|m| m.id).collect::<Vec<_>>(), expect);
    // a deleted cursor keeps paging working (ULID comparison, insertion order)
    s.delete_message(p2[0].id).unwrap();
    let p3b: Vec<MessageId> = s.history(room, Some(p2[0].id), 10).unwrap().iter().map(|m| m.id).collect();
    let expect: Vec<MessageId> = ids.iter().copied().filter(|id| *id < p2[0].id).collect();
    assert_eq!(p3b, expect[expect.len().saturating_sub(10)..]);
}

/// The daemon's side of running turns (docs/specs/live-turn.md): every change of place is stored, also when one event
/// moves several turns or only pushes one further down behind the others, and a page read from the database is what the
/// room in memory gives.
#[test]
fn running_turns_keep_their_places_and_pages_know_who_reaches_in() {
    use mlc_protocol::timeline::sink;
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let room = Room { channel: f.forum.id, thread: Some(f.th.id) };
    let elsewhere = Room::channel(f.text.id);
    let mut all: Vec<Message> = Vec::new();
    let (mut ms, mut shifts, mut most) = (1, 0, 0);
    for step in 0..90usize {
        // Another room shares the table and the counter.
        if step % 11 == 0 {
            s.insert_message(&message(f.cat.id, elsewhere, "noise")).unwrap();
        }
        ms += 1;
        let running: Vec<usize> = (0..all.len()).filter(|&i| all[i].status == MessageStatus::Streaming).collect();
        if step % 5 == 4 && running.len() > 2 {
            // One in the middle ends: those above go below it, those below make room.
            let mut order = running.clone();
            order.sort_by_key(|&i| all[i].live_pos());
            let mut ended = all.remove(order[1 + step % (order.len() - 1)]);
            ended.status = MessageStatus::Complete;
            let mut turns: Vec<Message> = all.iter().filter(|m| m.status == MessageStatus::Streaming).cloned().collect();
            let moved = sink(&mut turns.iter_mut().collect::<Vec<_>>(), ended.live_pos(), None, ms, &|_| false);
            shifts += moved.iter().filter(|x| all.iter().any(|m| m.id == x.id && m.place.cuts.len() == x.keep + 1 && m.live_pos() > ended.live_pos())).count();
            most = most.max(moved.len());
            turns.push(ended);
            s.upsert_messages(&turns).unwrap();
            for t in turns {
                all.retain(|m| m.id != t.id);
                all.push(t);
            }
        } else {
            for &i in &running {
                if (step + i) % 2 == 0 {
                    all[i].parts.push(Part::Text { text: format!("Step {step}.") });
                }
            }
            let mut m = message(f.cat.id, room, "x");
            if step % 3 == 0 {
                (m.status, m.parts) = (MessageStatus::Streaming, vec![]);
            }
            let mut turns: Vec<Message> = running.iter().map(|&i| all[i].clone()).collect();
            let (seq, turns) = s
                .insert_message_moving(&m, |seq| {
                    most = most.max(sink(&mut turns.iter_mut().collect::<Vec<_>>(), Pos { seq, n: 0 }, None, ms, &|_| false).len());
                    turns
                })
                .unwrap();
            m.place.seq = seq;
            for t in turns {
                all.retain(|m| m.id != t.id);
                all.push(t);
            }
            all.push(m);
        }
        all.sort_by_key(|m| m.place.seq);
    }
    assert!(shifts > 3 && most > 3, "{shifts} turns made room, up to {most} moved at once");
    assert_eq!(s.messages_through(room, None).unwrap().0, all);
    for limit in [1, 2, 7, 200] {
        let mut before = None;
        loop {
            let page = s.room_page(room, before, limit).unwrap();
            assert_eq!(page, RoomPage::of(&all, before, limit as usize), "before {before:?}, {limit} messages");
            if !page.has_more {
                break;
            }
            before = Some(page.floor());
        }
    }
}

#[test]
fn delete_room_messages_clears_one_room_only() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let room = Room::channel(f.text.id);
    let troom = Room::thread(f.forum.id, f.th.id);
    let other_th = thread(&f.forum, "other", 1);
    s.insert_thread(&other_th).unwrap();
    let oroom = Room::thread(f.forum.id, other_th.id);
    let a = agent(f.cat.id, room, "keeper");
    s.insert_agent(&a).unwrap();
    for i in 0..3 {
        s.insert_message(&message(f.cat.id, room, &format!("c{i}"))).unwrap();
        let mut m = message(f.cat.id, troom, &format!("t{i}"));
        m.created_ms = 500 + i;
        s.insert_message(&m).unwrap();
        s.insert_message(&message(f.cat.id, oroom, &format!("o{i}"))).unwrap();
    }
    let updated = s.get_thread(f.th.id).unwrap().unwrap().updated_ms;

    assert_eq!(s.delete_room_messages(troom).unwrap(), 3);
    assert_eq!(s.message_count(troom).unwrap(), 0);
    assert_eq!(s.message_count(oroom).unwrap(), 3, "a sibling thread keeps its messages");
    assert_eq!(s.message_count(room).unwrap(), 3);
    let th = s.get_thread(f.th.id).unwrap().expect("the thread stays");
    assert_eq!(th.updated_ms, updated, "clearing does not move the thread");

    assert_eq!(s.delete_room_messages(room).unwrap(), 3);
    assert!(s.history(room, None, 10).unwrap().is_empty());
    assert_eq!(s.get_channel(f.text.id).unwrap().map(|c| c.id), Some(f.text.id), "the channel stays");
    assert_eq!(s.get_agent(a.id).unwrap().map(|x| x.id), Some(a.id), "agents of the room stay");
    // The bare forum channel holds no messages of its own: its threads are untouched.
    assert_eq!(s.delete_room_messages(Room::channel(f.forum.id)).unwrap(), 0);
    assert_eq!(s.message_count(oroom).unwrap(), 3);
    assert_eq!(s.delete_room_messages(room).unwrap(), 0, "already empty");
}

#[test]
fn messages_through_and_batch_insert() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let room = Room::channel(f.text.id);
    let troom = Room::thread(f.forum.id, f.th.id);
    let mut ids = Vec::new();
    for i in 0..4u64 {
        let mut m = message(f.cat.id, room, &format!("c{i}"));
        m.created_ms = 100 + i;
        s.insert_message(&m).unwrap();
        ids.push(m.id);
        s.insert_message(&message(f.cat.id, troom, &format!("t{i}"))).unwrap();
    }

    // The whole room, oldest first; no "next" time.
    let (all, next) = s.messages_through(room, None).unwrap();
    assert_eq!(all.iter().map(|m| m.text()).collect::<Vec<_>>(), ["c0", "c1", "c2", "c3"]);
    assert_eq!(next, None);
    // Up to and including a message, plus when the following one was written.
    let (cut, next) = s.messages_through(room, Some(ids[1])).unwrap();
    assert_eq!(cut.iter().map(|m| m.id).collect::<Vec<_>>(), ids[..2]);
    assert_eq!(next, Some(102));
    let (cut, next) = s.messages_through(room, Some(ids[3])).unwrap();
    assert_eq!((cut.len(), next), (4, None), "the last message has no follower");
    // A message of another room (or none at all) is not a cut point here.
    let other = s.messages_through(troom, None).unwrap().0[0].id;
    assert!(s.messages_through(room, Some(other)).unwrap_err().is_not_found());
    assert!(s.messages_through(room, Some(MessageId::new())).unwrap_err().is_not_found());
    assert!(s.messages_through(Room::channel(ChannelId::new()), None).unwrap().0.is_empty());

    // Batch insert: in order, atomic, threads bumped.
    let th2 = thread(&f.forum, "copy", 1);
    s.insert_thread(&th2).unwrap();
    let r2 = Room::thread(f.forum.id, th2.id);
    let batch: Vec<Message> = (0..3u64)
        .map(|i| {
            let mut m = message(f.cat.id, r2, &format!("b{i}"));
            m.created_ms = 5_000 + i;
            m
        })
        .collect();
    s.insert_messages(&batch).unwrap();
    assert_eq!(s.history(r2, None, 10).unwrap().iter().map(|m| m.text()).collect::<Vec<_>>(), ["b0", "b1", "b2"]);
    assert_eq!(s.get_thread(th2.id).unwrap().unwrap().updated_ms, 5_002);
    let dup = vec![message(f.cat.id, r2, "new"), batch[0].clone()];
    assert!(s.insert_messages(&dup).is_err(), "an existing id fails the batch");
    assert_eq!(s.message_count(r2).unwrap(), 3, "nothing of a failed batch is kept");
    s.insert_messages(&[]).unwrap();
}

#[test]
fn finish_streaming_messages_marks_failed() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let room = Room::channel(f.text.id);
    let mut a = message(f.cat.id, room, "a");
    a.status = MessageStatus::Streaming;
    let b = message(f.cat.id, room, "b");
    s.insert_message(&a).unwrap();
    s.insert_message(&b).unwrap();
    assert_eq!(s.streaming_messages().unwrap().len(), 1);
    let st = MessageStatus::Failed { error: "daemon restarted".into() };
    let done = s.finish_streaming_messages(&st).unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].id, a.id);
    assert_eq!(done[0].status, st);
    assert_eq!(s.get_message(a.id).unwrap().unwrap().status, st);
    assert_eq!(s.get_message(b.id).unwrap().unwrap().status, MessageStatus::Complete);
    assert!(s.streaming_messages().unwrap().is_empty());
}

/// The parts saved while a message streams are in every read of it, survive a crash and end in the message.
#[test]
fn saved_parts_belong_to_the_message() {
    let (dir, s) = tmp_store();
    let f = fixture(&s);
    let room = Room::channel(f.text.id);
    let text = |t: &str| Part::Text { text: t.into() };
    let mut a = message(f.cat.id, room, "a");
    a.status = MessageStatus::Streaming;
    let mut b = message(f.cat.id, room, "b");
    b.status = MessageStatus::Streaming;
    let done = message(f.cat.id, room, "done");
    for m in [&mut a, &mut b] {
        m.place.seq = s.insert_message(m).unwrap();
    }
    s.insert_message(&done).unwrap();

    s.save_parts(&[(a.id, vec![(0, &text("a, longer")), (1, &text("second"))]), (b.id, vec![(1, &text("b too"))])]).unwrap();
    s.save_parts(&[(a.id, vec![(1, &text("second, longer")), (2, &text("third"))])]).unwrap();
    a.parts = vec![text("a, longer"), text("second, longer"), text("third")];
    b.parts.push(text("b too"));
    assert_eq!(s.get_message(a.id).unwrap().unwrap(), a);
    assert_eq!(s.streaming_messages().unwrap(), [a.clone(), b.clone()]);
    assert_eq!(s.history(room, None, 10).unwrap()[..2], [a.clone(), b.clone()]);
    assert_eq!(s.history(room, Some(done.id), 10).unwrap(), [a.clone(), b.clone()]);
    assert_eq!(s.room_page(room, None, 10).unwrap().messages[..2], [a.clone(), b.clone()]);
    assert_eq!(s.room_page(room, None, 1).unwrap().reaching_in, [a.clone(), b.clone()]);
    assert_eq!(s.messages_through(room, Some(b.id)).unwrap().0, [a.clone(), b.clone()]);

    // Only of what streams, all or none.
    assert!(s.save_parts(&[(a.id, vec![(0, &text("no"))]), (done.id, vec![(0, &text("no"))])]).unwrap_err().is_not_found());
    assert!(s.save_parts(&[(MessageId::new(), vec![(0, &text("no"))])]).unwrap_err().is_not_found());
    assert_eq!(s.get_message(a.id).unwrap().unwrap(), a);

    // A change of the whole message takes them in, and more can follow.
    a = s.update_message(a.id, |m| m.parts.push(text("fourth"))).unwrap();
    assert_eq!(a.parts.len(), 4);
    s.save_parts(&[(a.id, vec![(4, &text("fifth"))])]).unwrap();
    a.parts.push(text("fifth"));

    // A crash: the next start ends what streamed, with all that was saved.
    drop(s);
    let s = Store::open(dir.path().join("malachite.db")).unwrap();
    let st = MessageStatus::Failed { error: "daemon restarted".into() };
    (a.status, b.status) = (st.clone(), st.clone());
    assert_eq!(s.finish_streaming_messages(&st).unwrap(), [a.clone(), b.clone()]);
    assert_eq!(s.get_message(a.id).unwrap().unwrap(), a);
    assert_eq!(s.get_message(b.id).unwrap().unwrap(), b);

    // Deleted with their message, by itself and with its room.
    for whole_room in [false, true] {
        let mut c = message(f.cat.id, room, "c");
        c.status = MessageStatus::Streaming;
        s.insert_message(&c).unwrap();
        s.save_parts(&[(c.id, vec![(1, &text("more"))])]).unwrap();
        if whole_room {
            s.delete_room_messages(room).unwrap();
        } else {
            s.delete_message(c.id).unwrap();
        }
        s.insert_message(&c).unwrap();
        assert_eq!(s.get_message(c.id).unwrap().unwrap().parts, c.parts, "nothing of the deleted one");
        s.delete_message(c.id).unwrap();
    }
}

// ───────────────────────────── agents ──────────────────────────────────────

#[test]
fn agent_crud_and_backend_session() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let a1 = agent(f.cat.id, Room::channel(f.text.id), "alice");
    let mut a2 = agent(f.cat.id, Room::thread(f.forum.id, f.th.id), "bob");
    a2.created_ms = a1.created_ms + 1;
    s.insert_agent(&a1).unwrap();
    s.upsert_agent(&a2).unwrap();
    assert!(s.insert_agent(&a1).unwrap_err().is_constraint());

    let other_cat = category("other", 1);
    s.insert_category(&other_cat).unwrap();
    let oc = channel(other_cat.id, "x", ChannelKind::Text, 0);
    s.insert_channel(&oc).unwrap();
    let a3 = agent(other_cat.id, Room::channel(oc.id), "carol");
    s.insert_agent(&a3).unwrap();

    assert_eq!(s.get_agent(a1.id).unwrap(), Some(a1.clone()));
    assert_eq!(s.list_agents(Some(f.cat.id)).unwrap(), vec![a1.clone(), a2.clone()]);
    assert_eq!(s.list_agents(None).unwrap().len(), 3);
    assert_eq!(s.agents_in_room(Room::channel(f.text.id)).unwrap(), vec![a1.clone()]);
    assert_eq!(s.agents_in_room(Room::thread(f.forum.id, f.th.id)).unwrap(), vec![a2.clone()]);
    assert!(s.agents_in_room(Room::channel(f.forum.id)).unwrap().is_empty());

    // backend session survives upserts
    assert_eq!(s.backend_session(a1.id).unwrap(), None);
    s.set_backend_session(a1.id, Some("sess-123")).unwrap();
    let mut a1b = a1.clone();
    a1b.state = AgentState::RunningTool { name: "bash".into() };
    s.upsert_agent(&a1b).unwrap();
    assert_eq!(s.backend_session(a1.id).unwrap().as_deref(), Some("sess-123"));
    assert_eq!(s.get_agent(a1.id).unwrap().unwrap().state, a1b.state);
    s.set_backend_session(a1.id, None).unwrap();
    assert_eq!(s.backend_session(a1.id).unwrap(), None);
    assert!(s.set_backend_session(AgentId::new(), Some("x")).unwrap_err().is_not_found());
    assert_eq!(s.backend_session(AgentId::new()).unwrap(), None);

    let upd = s
        .update_agent(a2.id, |a| {
            a.input_tokens += 100;
            a.spec.permission_mode = PermissionMode::FullAuto;
            a.state = AgentState::Stopped;
        })
        .unwrap();
    assert_eq!(upd.input_tokens, 100);
    assert_eq!(s.get_agent(a2.id).unwrap(), Some(upd));
    assert!(s.update_agent(AgentId::new(), |_| {}).unwrap_err().is_not_found());

    // agent in unknown room → FK violation
    let bad = agent(f.cat.id, Room::channel(ChannelId::new()), "bad");
    assert!(s.insert_agent(&bad).unwrap_err().is_constraint());
}

#[test]
fn agent_activity_survives_upserts() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let mut a1 = agent(f.cat.id, Room::channel(f.text.id), "alice");
    a1.created_ms = 1_000;
    let mut a2 = agent(f.cat.id, Room::channel(f.text.id), "bob");
    a2.created_ms = 2_000;
    s.insert_agent(&a1).unwrap();
    s.insert_agent(&a2).unwrap();
    // Never active: its creation time.
    let act = s.agents_last_active().unwrap();
    assert_eq!((act[&a1.id], act[&a2.id]), (1_000, 2_000));
    s.set_agent_active(a1.id, 5_000).unwrap();
    a1.state = AgentState::Thinking;
    s.upsert_agent(&a1).unwrap();
    s.update_agent(a1.id, |a| a.state = AgentState::Idle).unwrap();
    let act = s.agents_last_active().unwrap();
    assert_eq!((act[&a1.id], act[&a2.id]), (5_000, 2_000));
    assert!(s.set_agent_active(AgentId::new(), 1).unwrap_err().is_not_found());
    s.delete_agent(a1.id).unwrap();
    assert!(!s.agents_last_active().unwrap().contains_key(&a1.id));
}

#[test]
fn replacing_an_agent_never_brings_it_back() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let mut a = agent(f.cat.id, Room::channel(f.text.id), "alice");
    a.created_ms = 1_000;
    // Unknown: nothing is written.
    assert!(!s.replace_agent(&a).unwrap());
    assert_eq!(s.get_agent(a.id).unwrap(), None);
    s.insert_agent(&a).unwrap();
    s.set_backend_session(a.id, Some("sess-1")).unwrap();
    s.set_agent_active(a.id, 9_000).unwrap();
    let mut b = a.clone();
    b.state = AgentState::Stopped;
    b.output_tokens = 7;
    assert!(s.replace_agent(&b).unwrap());
    assert_eq!(s.get_agent(a.id).unwrap(), Some(b.clone()));
    // The session and the activity time are left alone.
    assert_eq!(s.backend_session(a.id).unwrap().as_deref(), Some("sess-1"));
    assert_eq!(s.agents_last_active().unwrap()[&a.id], 9_000);
    // Deleted: a late write does not insert it again.
    assert!(s.delete_agent(a.id).unwrap());
    assert!(!s.replace_agent(&b).unwrap());
    assert_eq!(s.get_agent(a.id).unwrap(), None);
    assert!(s.list_agents(Some(f.cat.id)).unwrap().is_empty());
}

#[test]
fn delete_agent_drops_its_permissions_and_agent_approvals() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let a1 = agent(f.cat.id, Room::channel(f.text.id), "alice");
    let a2 = agent(f.cat.id, Room::channel(f.text.id), "bob");
    s.insert_agent(&a1).unwrap();
    s.insert_agent(&a2).unwrap();
    s.upsert_permission(&permission(f.cat.id, a1.id, "make")).unwrap();
    s.upsert_permission(&permission(f.cat.id, a2.id, "make")).unwrap();
    let ap = |agent: AgentId| Approval {
        scope: PermissionScope::Agent,
        category: Some(f.cat.id),
        agent: Some(agent),
        signature: "make".into(),
        created_ms: 1,
    };
    assert!(s.add_approval(&ap(a1.id)).unwrap());
    assert!(s.add_approval(&ap(a2.id)).unwrap());

    assert!(s.delete_agent(a1.id).unwrap());
    assert!(!s.delete_agent(a1.id).unwrap());
    let perms = s.list_permissions(None).unwrap();
    assert_eq!(perms.len(), 1);
    assert_eq!(perms[0].agent, a2.id);
    assert_eq!(s.list_approvals().unwrap(), vec![ap(a2.id)]);
}

// ───────────────────────────── approvals / permissions ─────────────────────

#[test]
fn approvals_crud_and_dedupe() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let other = category("other", 1);
    s.insert_category(&other).unwrap();

    let global = Approval { scope: PermissionScope::Global, category: None, agent: None, signature: "cargo test".into(), created_ms: 1 };
    let cat = Approval { scope: PermissionScope::Category, category: Some(f.cat.id), agent: None, signature: "make".into(), created_ms: 2 };
    let other_cat = Approval { scope: PermissionScope::Category, category: Some(other.id), agent: None, signature: "make".into(), created_ms: 3 };

    assert!(s.add_approval(&global).unwrap());
    // NULL category/agent must still dedupe
    assert!(!s.add_approval(&Approval { created_ms: 99, ..global.clone() }).unwrap());
    assert!(s.add_approval(&cat).unwrap());
    assert!(!s.add_approval(&cat).unwrap());
    assert!(s.add_approval(&other_cat).unwrap());
    // same signature, different scope → distinct
    let cat_global_sig = Approval { scope: PermissionScope::Category, category: Some(f.cat.id), agent: None, signature: "cargo test".into(), created_ms: 4 };
    assert!(s.add_approval(&cat_global_sig).unwrap());

    assert_eq!(s.list_approvals().unwrap(), vec![global.clone(), cat.clone(), other_cat.clone(), cat_global_sig.clone()]);
    assert_eq!(s.list_approvals_for(f.cat.id).unwrap(), vec![global.clone(), cat.clone(), cat_global_sig.clone()]);
    assert_eq!(s.list_approvals_for(other.id).unwrap(), vec![global.clone(), other_cat.clone()]);

    // approval for unknown category → FK violation
    let bad = Approval { category: Some(CategoryId::new()), ..cat.clone() };
    assert!(s.add_approval(&bad).unwrap_err().is_constraint());

    assert!(s.remove_approval(&Approval { created_ms: 0, ..global.clone() }).unwrap());
    assert!(!s.remove_approval(&global).unwrap());
    assert!(s.remove_approval(&cat).unwrap());
    assert_eq!(s.list_approvals().unwrap(), vec![other_cat, cat_global_sig]);
}

#[test]
fn permission_requests() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let other = category("other", 1);
    s.insert_category(&other).unwrap();
    let ag = AgentId::new(); // permissions do not require a persisted agent
    let mut p1 = permission(f.cat.id, ag, "docker run");
    p1.created_ms = 1;
    let mut p2 = permission(f.cat.id, ag, "curl");
    p2.created_ms = 2;
    p2.subject = PermissionSubject::Tool { name: "WebFetch".into(), input: json!({"url": "x"}) };
    let mut p3 = permission(other.id, ag, "make");
    p3.created_ms = 3;
    for p in [&p1, &p2, &p3] {
        s.upsert_permission(p).unwrap();
    }
    assert_eq!(s.get_permission(p2.id).unwrap(), Some(p2.clone()));
    assert_eq!(s.list_permissions(Some(f.cat.id)).unwrap(), vec![p1.clone(), p2.clone()]);
    assert_eq!(s.list_pending_permissions(None).unwrap().len(), 3);

    let r = s.resolve_permission(p1.id, PermissionResolution::Allowed { scope: PermissionScope::Category }).unwrap();
    assert_eq!(r.resolution, PermissionResolution::Allowed { scope: PermissionScope::Category });
    assert_eq!(s.get_permission(p1.id).unwrap(), Some(r));
    assert_eq!(s.list_pending_permissions(Some(f.cat.id)).unwrap(), vec![p2.clone()]);
    assert_eq!(s.list_permissions(Some(f.cat.id)).unwrap().len(), 2);
    assert!(s.resolve_permission(PermissionId::new(), PermissionResolution::Pending).unwrap_err().is_not_found());

    let mut p2d = p2.clone();
    p2d.resolution = PermissionResolution::Denied { reason: Some("no".into()) };
    s.upsert_permission(&p2d).unwrap();
    assert!(s.list_pending_permissions(Some(f.cat.id)).unwrap().is_empty());

    assert!(s.delete_permission(p3.id).unwrap());
    assert!(!s.delete_permission(p3.id).unwrap());

    let bad = permission(CategoryId::new(), ag, "x");
    assert!(s.upsert_permission(&bad).unwrap_err().is_constraint());
}

// ───────────────────────────── settings ────────────────────────────────────

#[test]
fn settings_roundtrip() {
    let (_d, s) = tmp_store();
    assert_eq!(s.get_setting("ui.layout").unwrap(), None);
    let layout = json!({"split": {"axis": "h", "children": [1, 2, {"tabs": ["a"]}]}, "sizes": [0.2, 0.8]});
    s.set_setting("ui.layout", &layout).unwrap();
    assert_eq!(s.get_setting("ui.layout").unwrap(), Some(layout));
    s.set_setting("ui.layout", &json!("v2")).unwrap();
    assert_eq!(s.get_setting("ui.layout").unwrap(), Some(json!("v2")));
    s.set_setting("ui.theme", &json!(null)).unwrap();
    assert_eq!(s.get_setting("ui.theme").unwrap(), Some(json!(null)));
    s.set_setting("model.default", &json!(3)).unwrap();
    let ui = s.list_settings("ui.").unwrap();
    assert_eq!(ui.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), vec!["ui.layout", "ui.theme"]);
    assert_eq!(s.list_settings("").unwrap().len(), 3);
    assert!(s.delete_setting("ui.theme").unwrap());
    assert!(!s.delete_setting("ui.theme").unwrap());
    assert_eq!(s.get_setting("ui.theme").unwrap(), None);
}

// ───────────────────────────── cascades ────────────────────────────────────

#[test]
fn delete_category_cascades_everything() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let keep = fixture(&s); // a second, unrelated category

    for fx in [&f, &keep] {
        let a = agent(fx.cat.id, Room::channel(fx.text.id), "a");
        s.insert_agent(&a).unwrap();
        s.set_backend_session(a.id, Some("s")).unwrap();
        s.insert_message(&message(fx.cat.id, Room::channel(fx.text.id), "x")).unwrap();
        s.insert_message(&message(fx.cat.id, Room::thread(fx.forum.id, fx.th.id), "y")).unwrap();
        s.upsert_permission(&permission(fx.cat.id, a.id, "make")).unwrap();
        s.add_approval(&Approval { scope: PermissionScope::Category, category: Some(fx.cat.id), agent: None, signature: "make".into(), created_ms: 1 }).unwrap();
    }
    let global = Approval { scope: PermissionScope::Global, category: None, agent: None, signature: "ls".into(), created_ms: 1 };
    s.add_approval(&global).unwrap();

    assert!(s.delete_category(f.cat.id).unwrap());

    assert_eq!(s.get_category(f.cat.id).unwrap(), None);
    assert!(s.list_channels(f.cat.id).unwrap().is_empty());
    assert_eq!(s.get_thread(f.th.id).unwrap(), None);
    assert!(s.list_category_threads(f.cat.id).unwrap().is_empty());
    assert!(s.history(Room::channel(f.text.id), None, 100).unwrap().is_empty());
    assert!(s.history(Room::thread(f.forum.id, f.th.id), None, 100).unwrap().is_empty());
    assert!(s.list_agents(Some(f.cat.id)).unwrap().is_empty());
    assert!(s.list_permissions(Some(f.cat.id)).unwrap().is_empty());
    assert_eq!(s.list_approvals_for(f.cat.id).unwrap(), vec![global.clone()]);

    // the other category is intact
    assert_eq!(s.list_channels(keep.cat.id).unwrap().len(), 2);
    assert_eq!(s.history(Room::channel(keep.text.id), None, 100).unwrap().len(), 1);
    assert_eq!(s.history(Room::thread(keep.forum.id, keep.th.id), None, 100).unwrap().len(), 1);
    assert_eq!(s.list_agents(None).unwrap().len(), 1);
    assert_eq!(s.list_permissions(None).unwrap().len(), 1);
    assert_eq!(s.list_approvals().unwrap().len(), 2);

    // no orphan rows anywhere
    let counts = raw_counts(&s);
    assert_eq!(counts, [1, 2, 1, 2, 1, 1, 2]);
}

#[test]
fn delete_channel_cascades_threads_messages_agents() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let in_thread = agent(f.cat.id, Room::thread(f.forum.id, f.th.id), "t");
    let in_text = agent(f.cat.id, Room::channel(f.text.id), "c");
    s.insert_agent(&in_thread).unwrap();
    s.insert_agent(&in_text).unwrap();
    s.upsert_permission(&permission(f.cat.id, in_thread.id, "make")).unwrap();
    s.insert_message(&message(f.cat.id, Room::thread(f.forum.id, f.th.id), "y")).unwrap();
    s.insert_message(&message(f.cat.id, Room::channel(f.text.id), "x")).unwrap();

    assert!(s.delete_channel(f.forum.id).unwrap());
    assert_eq!(s.get_thread(f.th.id).unwrap(), None);
    assert_eq!(s.get_agent(in_thread.id).unwrap(), None);
    assert!(s.list_permissions(None).unwrap().is_empty(), "agent cleanup trigger fired via cascade");
    assert_eq!(s.get_agent(in_text.id).unwrap(), Some(in_text));
    assert_eq!(s.history(Room::channel(f.text.id), None, 10).unwrap().len(), 1);
    assert_eq!(s.message_count(Room::thread(f.forum.id, f.th.id)).unwrap(), 0);
}

/// Row counts: [categories, channels, threads, messages, agents, permissions, approvals].
fn raw_counts(s: &Store) -> [i64; 7] {
    let c = rusqlite::Connection::open(s.path()).unwrap();
    let mut out = [0; 7];
    for (i, t) in ["categories", "channels", "threads", "messages", "agents", "permissions", "approvals"].iter().enumerate() {
        out[i] = c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0)).unwrap();
    }
    out
}

// ───────────────────────────── concurrency / persistence ───────────────────

#[test]
fn concurrent_readers_while_writing() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let room = Room::channel(f.text.id);
    const N: usize = 400;
    let done = Arc::new(AtomicBool::new(false));

    let writer = {
        let s = s.clone();
        let cat = f.cat.id;
        let done = done.clone();
        std::thread::spawn(move || {
            for i in 0..N {
                let mut m = message(cat, room, &format!("{i}"));
                m.status = MessageStatus::Streaming;
                s.insert_message(&m).unwrap();
                m.status = MessageStatus::Complete;
                m.parts.push(Part::Usage { input_tokens: i as u64, output_tokens: 0, cached_tokens: 0 });
                s.upsert_message(&m).unwrap();
            }
            done.store(true, Ordering::SeqCst);
        })
    };

    let readers: Vec<_> = (0..6)
        .map(|_| {
            let s = s.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                let mut last_count = 0u64;
                let mut reads = 0u32;
                loop {
                    let finished = done.load(Ordering::SeqCst);
                    let count = s.message_count(room).unwrap();
                    assert!(count >= last_count, "count went backwards");
                    last_count = count;
                    let page = s.history(room, None, 20).unwrap();
                    // pages are contiguous and in order
                    let nums: Vec<usize> = page.iter().map(|m| m.text().parse().unwrap()).collect();
                    for w in nums.windows(2) {
                        assert_eq!(w[0] + 1, w[1]);
                    }
                    if let Some(first) = page.first() {
                        let older = s.history(room, Some(first.id), 5).unwrap();
                        if let Some(o) = older.last() {
                            assert_eq!(o.text().parse::<usize>().unwrap() + 1, nums[0]);
                        }
                    }
                    reads += 1;
                    if finished {
                        break;
                    }
                }
                (last_count, reads)
            })
        })
        .collect();

    writer.join().unwrap();
    for r in readers {
        let (count, reads) = r.join().unwrap();
        assert_eq!(count, N as u64);
        assert!(reads > 0);
    }
    let all = s.history(room, None, 10_000).unwrap();
    assert_eq!(all.len(), N);
    assert!(all.iter().all(|m| m.status == MessageStatus::Complete && m.parts.len() == 2));
}

#[test]
fn concurrent_writers_from_many_threads() {
    let (_d, s) = tmp_store();
    let f = fixture(&s);
    let handles: Vec<_> = (0..8)
        .map(|t| {
            let s = s.clone();
            let cat = f.cat.id;
            let ch = f.text.id;
            std::thread::spawn(move || {
                for i in 0..50 {
                    s.insert_message(&message(cat, Room::channel(ch), &format!("{t}-{i}"))).unwrap();
                    s.set_setting(&format!("k{t}"), &json!(i)).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(s.message_count(Room::channel(f.text.id)).unwrap(), 400);
    for t in 0..8 {
        assert_eq!(s.get_setting(&format!("k{t}")).unwrap(), Some(json!(49)));
    }
}

#[test]
fn reopen_persists_everything() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("malachite.db");
    let (f, ag, msgs, perm, appr) = {
        let s = Store::open(&path).unwrap();
        let f = fixture(&s);
        let ag = agent(f.cat.id, Room::channel(f.text.id), "alice");
        s.insert_agent(&ag).unwrap();
        s.set_backend_session(ag.id, Some("claude-session")).unwrap();
        let msgs: Vec<Message> = (0..5).map(|i| message(f.cat.id, Room::channel(f.text.id), &format!("{i}"))).collect();
        for m in &msgs {
            s.insert_message(m).unwrap();
        }
        let perm = permission(f.cat.id, ag.id, "make");
        s.upsert_permission(&perm).unwrap();
        let appr = Approval { scope: PermissionScope::Global, category: None, agent: None, signature: "ls".into(), created_ms: 7 };
        s.add_approval(&appr).unwrap();
        s.set_setting("ui.layout", &json!({"a": 1})).unwrap();
        (f, ag, msgs, perm, appr)
    };

    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), mlc_store::SCHEMA_VERSION);
    assert_eq!(s.list_categories().unwrap(), vec![f.cat.clone()]);
    assert_eq!(s.list_channels(f.cat.id).unwrap(), vec![f.text.clone(), f.forum.clone()]);
    assert_eq!(s.list_threads(f.forum.id).unwrap(), vec![f.th.clone()]);
    // Numbered in insertion order (they are the room's first messages).
    let mut numbered = msgs.clone();
    numbered.iter_mut().zip(1..).for_each(|(m, n)| m.place.seq = n);
    assert_eq!(s.history(Room::channel(f.text.id), None, 100).unwrap(), numbered);
    assert_eq!(s.get_agent(ag.id).unwrap(), Some(ag.clone()));
    assert_eq!(s.backend_session(ag.id).unwrap().as_deref(), Some("claude-session"));
    assert_eq!(s.list_pending_permissions(None).unwrap(), vec![perm]);
    assert_eq!(s.list_approvals().unwrap(), vec![appr]);
    assert_eq!(s.get_setting("ui.layout").unwrap(), Some(json!({"a": 1})));
    s.checkpoint().unwrap();
}

#[test]
fn store_error_maps_to_rpc_error() {
    let e: RpcError = StoreError::NotFound("channel x".into()).into();
    assert_eq!(e.code, ErrorCode::NotFound);
    let e: RpcError = StoreError::Constraint("dup".into()).into();
    assert_eq!(e.code, ErrorCode::Conflict);
    let e: RpcError = StoreError::Io(std::io::Error::other("disk")).into();
    assert_eq!(e.code, ErrorCode::Internal);
}
