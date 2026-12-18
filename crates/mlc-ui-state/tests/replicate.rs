//! Copies composed on the client (`AppStore::replicate` for forums,
//! `AppStore::clone_project`) on gpui's TestAppContext against the MockSource.

use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::*;
use mlc_ui_state::*;
use std::path::PathBuf;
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

fn demo(cx: &mut TestAppContext) -> (Arc<MockSource>, Entity<AppStore>) {
    // No permission requests and no turns: nothing runs on a real thread.
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4);
    (src, store)
}

fn history(src: &MockSource, room: Room) -> Vec<Message> {
    match src.handle(Request::History { room, before: None, limit: 100_000 }).unwrap() {
        Response::Messages(m) => m,
        other => panic!("unexpected {other:?}"),
    }
}

fn category_named(s: &AppStore, name: &str) -> CategoryId { s.categories.iter().find(|c| c.name == name).unwrap().id }

fn channel_named(s: &AppStore, category: CategoryId, name: &str) -> Channel { s.channels_of(category).iter().find(|c| c.name == name).cloned().unwrap() }

fn titles(s: &AppStore, forum: ChannelId) -> Vec<String> {
    let mut v: Vec<String> = s.threads_of(forum).iter().map(|t| t.title.clone()).collect();
    v.sort();
    v
}

fn agents_in(s: &AppStore, room: Room) -> Vec<String> { s.agents.values().filter(|a| a.room == room).map(|a| a.spec.name.clone()).collect() }

fn has_commit(m: &Message) -> bool { m.parts.iter().any(|p| matches!(p, Part::Commit { .. })) }

/// A fork's history: its copies and the closing system notice (mlcd's
/// "Forked from <source>: …", not counted in `copied`), which starts with `from`.
fn split_notice<'a>(fork: &'a [Message], from: &str) -> &'a [Message] {
    let (notice, copies) = fork.split_last().expect("a fork notice");
    assert_eq!(notice.author, Author::System);
    assert!(notice.text().starts_with(&format!("Forked from {from}")), "{}", notice.text());
    copies
}

#[gpui::test]
fn forums_are_copied_with_every_post_and_their_agents(cx: &mut TestAppContext) {
    let (src, store) = demo(cx);
    let (cat, tasks) = store.read_with(cx, |s, _| {
        let cat = category_named(s, "malachite");
        (cat, channel_named(s, cat, "tasks"))
    });
    assert!(store.read_with(cx, |s, _| s.can_replicate(&Surface::Forum(tasks.id), false) && s.can_replicate(&Surface::Forum(tasks.id), true)));

    // Structure only: same titles, copies of the agents, no messages.
    let t = store.update(cx, |s, cx| s.replicate(&Surface::Forum(tasks.id), false, cx));
    let copy = run(cx, t).unwrap();
    assert_eq!(copy.thread, None);
    pump(cx, &store, |s| s.selected_room == Some(copy));
    store.read_with(cx, |s, _| {
        let ch = s.channel(copy.channel).unwrap();
        assert_eq!((ch.name.as_str(), ch.kind, ch.category), ("tasks-copy", ChannelKind::Forum, cat));
        assert_eq!(titles(s, copy.channel), titles(s, tasks.id));
        let fix = s.threads_of(copy.channel).iter().find(|t| t.title.starts_with("Fix flaky")).unwrap();
        assert_eq!(agents_in(s, Room::thread(copy.channel, fix.id)), ["Bolt-copy"]);
        let bolt = s.agents.values().find(|a| a.spec.name == "Bolt").unwrap();
        let bolt_copy = s.agents.values().find(|a| a.spec.name == "Bolt-copy").unwrap();
        assert_eq!(bolt_copy.spec.model, bolt.spec.model);
        assert_eq!(bolt_copy.state.lifecycle(), Lifecycle::OnlineIdle, "no permission or turn is copied");
    });
    for t in store.read_with(cx, |s, _| s.threads_of(copy.channel).to_vec()) {
        assert!(history(&src, Room::thread(copy.channel, t.id)).is_empty());
    }

    // With history: each post's conversation and agents, in a `-copy-2` forum.
    let t = store.update(cx, |s, cx| s.replicate(&Surface::Forum(tasks.id), true, cx));
    let fork = run(cx, t).unwrap();
    pump(cx, &store, |s| s.selected_room == Some(fork) && s.threads_of(fork.channel).len() == s.threads_of(tasks.id).len());
    let pairs = store.read_with(cx, |s, _| {
        assert_eq!(s.channel(fork.channel).unwrap().name, "tasks-copy-2");
        let originals = s.threads_of(tasks.id).to_vec();
        originals
            .into_iter()
            .map(|o| {
                let c = s.threads_of(fork.channel).iter().find(|t| t.title == o.title).unwrap().clone();
                (Room::thread(tasks.id, o.id), Room::thread(fork.channel, c.id), o.title)
            })
            .collect::<Vec<_>>()
    });
    for (from, to, title) in pairs {
        let (a, b) = (history(&src, from), history(&src, to));
        let b = split_notice(&b, &format!("#tasks › {title}: "));
        assert_eq!(a.len(), b.len());
        assert!(a.iter().zip(b).all(|(x, y)| x.text() == y.text() && x.id != y.id));
    }
    pump(cx, &store, |s| s.agents.values().filter(|a| a.spec.name.starts_with("Bolt-copy")).count() == 2);
}

#[gpui::test]
fn projects_are_cloned_on_a_new_folder_with_or_without_history(cx: &mut TestAppContext) {
    let (src, store) = demo(cx);
    let (cat, root) = store.read_with(cx, |s, _| {
        let cat = category_named(s, "malachite");
        (cat, s.category(cat).unwrap().root.clone())
    });
    assert!(store.read_with(cx, |s, _| !s.can_replicate(&Surface::Project(cat), false) && s.can_clone_project(true)));
    let t = store.update(cx, |s, cx| s.replicate(&Surface::Project(cat), false, cx));
    assert!(run(cx, t).unwrap_err().contains("folder"));

    // ── structure only ──
    let folder = PathBuf::from("/tmp/malachite-copy");
    let t = store.update(cx, |s, cx| s.clone_project(cat, folder.clone(), false, cx));
    let copy = run(cx, t).unwrap();
    assert_eq!((copy.name.as_str(), &copy.root), ("malachite-copy", &folder));
    assert_ne!(copy.root, root);
    pump(cx, &store, |s| s.selected_room.is_some_and(|r| s.category_of_room(r) == Some(copy.id)));
    store.read_with(cx, |s, _| {
        let names = |c: CategoryId| {
            let mut v: Vec<(String, ChannelKind)> = s.channels_of(c).iter().map(|ch| (ch.name.clone(), ch.kind)).collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        assert_eq!(names(copy.id), names(cat));
        let general = channel_named(s, copy.id, "general");
        assert_eq!(s.selected_room, Some(Room::channel(general.id)), "the first text channel is selected");
        assert_eq!(agents_in(s, Room::channel(general.id)), ["Atlas"], "names stay in a new project");
        let parser = channel_named(s, copy.id, "parser-rewrite");
        assert_eq!(agents_in(s, Room::channel(parser.id)), ["Quill"]);
        let tasks = channel_named(s, copy.id, "tasks");
        assert_eq!(titles(s, tasks.id), titles(s, channel_named(s, cat, "tasks").id));
        let fix = s.threads_of(tasks.id).iter().find(|t| t.title.starts_with("Fix flaky")).unwrap();
        assert_eq!(agents_in(s, Room::thread(tasks.id, fix.id)), ["Bolt"]);
        assert_eq!(s.agents.values().filter(|a| a.category == copy.id).count(), 3);
        assert!(s.pending_permissions(Some(copy.id)).is_empty());
        assert!(s.rooms_of(copy.id).iter().all(|r| history(&src, *r).is_empty()), "no messages without history");
    });

    // ── with history: conversations copied, authors relinked ──
    let t = store.update(cx, |s, cx| s.clone_project(cat, folder.clone(), true, cx));
    let fork = run(cx, t).unwrap();
    assert_eq!(fork.name, "malachite-copy-2");
    pump(cx, &store, |s| s.agents.values().filter(|a| a.category == fork.id).count() == 3);
    let (from, to, atlas, atlas_copy) = store.read_with(cx, |s, _| {
        let from = Room::channel(channel_named(s, cat, "general").id);
        let to = Room::channel(channel_named(s, fork.id, "general").id);
        let atlas = s.agents.values().find(|a| a.room == from).unwrap().id;
        let atlas_copy = s.agents.values().find(|a| a.room == to).unwrap().id;
        (from, to, atlas, atlas_copy)
    });
    let (a, b) = (history(&src, from), history(&src, to));
    let b = split_notice(&b, "#general in malachite: ");
    store.read_with(cx, |s, _| assert_eq!(agents_in(s, to), ["Atlas"], "a copy keeps its name in a new project, like on mlcd"));
    // Messages holding only reasoning or a pending question are not copied.
    assert!(b.len() <= a.len() && b.len() + 3 >= a.len(), "{} of {}", b.len(), a.len());
    // Commit cards name changes of the source project's repo: dropped.
    assert!(a.iter().any(has_commit) && !b.iter().any(has_commit));
    assert!(b.iter().all(|m| a.iter().any(|o| o.created_ms == m.created_ms && o.id != m.id)));
    assert!(a.iter().any(|m| m.author == Author::Agent(atlas)));
    assert!(b.iter().all(|m| m.author != Author::Agent(atlas)), "authors are relinked to the copies");
    assert!(b.iter().any(|m| m.author == Author::Agent(atlas_copy)));
    assert_eq!(history(&src, from).len(), a.len(), "the original is intact");
}
