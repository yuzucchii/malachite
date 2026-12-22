//! The image feed (`media_feed.rs`): images of rooms nobody shows arrive live, a history backfill finds older ones,
//! and verdicts reach the agent that owns the work (a reject at once with the image, approvals collected).

use gpui::{Entity, TestAppContext};
use mlc_protocol::attachment::{Attachment, AttachmentId, AttachmentKind, AttachmentSource};
use mlc_protocol::tuning::AgentMeta;
use mlc_protocol::*;
use mlc_ui_state::*;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The mock, recording every request.
struct Recorder {
    mock: MockSource,
    seen: Mutex<Vec<Request>>,
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        self.mock.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "recorder" }
}

impl Recorder {
    fn posts(&self) -> Vec<(Room, String, Vec<AttachmentId>)> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|r| match r {
                Request::PostMessage { room, text, attachments } => Some((*room, text.clone(), attachments.clone())),
                _ => None,
            })
            .collect()
    }
}

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-state-media-feed-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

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

fn mock(word_delay: Duration) -> MockSource { MockSource::with_options(MockOptions { word_delay, seed_demo: true, permission_every: 0 }) }

fn start(cx: &mut TestAppContext, mock: MockSource) -> (Entity<AppStore>, Arc<Recorder>) {
    set_test_home();
    cx.executor().allow_parking();
    let rec = Arc::new(Recorder { mock, seen: Mutex::new(Vec::new()) });
    let store = cx.update(|cx| AppStore::init(rec.clone(), cx));
    pump(cx, &store, |s| !s.categories.is_empty() && s.agents.len() >= 4);
    (store, rec)
}

fn agent_named(store: &AppStore, name: &str) -> AgentInfo { store.agents.values().find(|a| a.spec.name == name).cloned().unwrap() }

fn history(src: &MockSource, room: Room) -> Vec<Message> {
    match src.handle(Request::History { room, before: None, limit: 100_000 }).unwrap() {
        Response::Messages(m) => m,
        other => panic!("unexpected {other:?}"),
    }
}

#[gpui::test]
fn an_image_shows_up_while_its_message_streams_and_a_reject_reaches_its_agent(cx: &mut TestAppContext) {
    let (store, rec) = start(cx, mock(Duration::from_millis(40)));
    let atlas = store.read_with(cx, |s, _| agent_named(s, "Atlas"));
    let quill = store.read_with(cx, |s, _| agent_named(s, "Quill"));
    let cat = atlas.category;
    // Nothing shows Atlas's room.
    assert!(store.read_with(cx, |s, _| s.history(atlas.room).is_none_or(|h| h.load == LoadState::NotLoaded)));
    rec.mock.handle(Request::PostMessage { room: atlas.room, text: "please send an image".into(), attachments: vec![] }).unwrap();

    let mut streaming_seen = false;
    for _ in 0..2000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| !s.media_items(cat).is_empty()) {
            let msgs = history(&rec.mock, atlas.room);
            streaming_seen = msgs.last().is_some_and(|m| m.status == MessageStatus::Streaming);
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(streaming_seen, "the image should be in the feed before its message finishes");
    let item = store.read_with(cx, |s, _| s.media_items(cat)[0].clone());
    assert_eq!(item.room(), atlas.room);
    assert_eq!(item.author(), Some(&Author::Agent(atlas.id)));
    assert!(item.live);
    assert!(store.read_with(cx, |s, _| s.media_new_count(cat)) == 1);
    assert!(store.read_with(cx, |s, _| s.history(atlas.room).is_none_or(|h| h.load == LoadState::NotLoaded)), "the feed does not load the room");
    // Wait for the turn to end, then the caption has the message's words.
    pump(cx, &store, |s| s.agents.get(&atlas.id).is_some_and(|a| a.state == AgentState::Idle) && !s.media_items(cat)[0].caption.is_empty());

    let rev = store.read_with(cx, |s, _| s.media_revision());
    let note = format!("Too dark. Ask @{} for help.", quill.spec.name);
    store.update(cx, |s, cx| s.send_verdict(cat, item.id(), Verdict::Rejected { note: Some(note) }, cx)).unwrap();
    assert!(store.read_with(cx, |s, _| s.media_revision()) != rev);
    pump(cx, &store, |_| !rec.posts().is_empty());
    let (room, text, attachments) = rec.posts().pop().unwrap();
    assert_eq!(room, atlas.room);
    assert_eq!(attachments, vec![item.id().clone()]);
    // Addressed to the owner, so the room's routing gives it to exactly that agent.
    assert!(text.starts_with(&format!("@{} Rejected: poster-0.png", atlas.spec.name.to_lowercase())), "{text}");
    assert!(text.contains("Note: Too dark."), "{text}");
    assert!(!text.contains(&format!("@{}", quill.spec.name)), "mentions in the note are defused: {text}");
    assert_eq!(store.read_with(cx, |s, _| s.media_items(cat)[0].verdict.clone()), Some(Verdict::Rejected { note: Some(format!("Too dark. Ask @{} for help.", quill.spec.name)) }));
    store.update(cx, |s, cx| s.mark_media_seen(cat, cx));
    assert_eq!(store.read_with(cx, |s, _| s.media_new_count(cat)), 0);
}

#[gpui::test]
fn the_backfill_finds_older_images_once_and_they_are_not_new(cx: &mut TestAppContext) {
    let src = mock(Duration::ZERO);
    let Response::Categories(cats) = src.handle(Request::ListCategories).unwrap() else { panic!() };
    let cat = cats.iter().find(|c| c.name == "malachite").unwrap().id;
    let Response::Channel(ch) = src.handle(Request::CreateChannel { category: cat, name: "refs".into(), kind: ChannelKind::Text, topic: None }).unwrap() else {
        panic!()
    };
    let room = Room::channel(ch.id);
    let Response::Attachment(a) = src.handle(Request::AddAttachment { category: cat, source: AttachmentSource::Bytes { name: "sheet.png".into(), data: b"\x89PNG\r\n\x1a\nfake".to_vec() } }).unwrap() else {
        panic!()
    };
    src.handle(Request::PostMessage { room, text: "The reference sheet".into(), attachments: vec![a.id.clone()] }).unwrap();
    for i in 0..60 {
        src.handle(Request::PostMessage { room, text: format!("chatter {i}"), attachments: vec![] }).unwrap();
    }

    let (store, rec) = start(cx, src);
    assert!(store.read_with(cx, |s, _| s.media_items(cat).is_empty()));
    let task = store.update(cx, |s, cx| s.load_media(cat, cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(task);
    cx.run_until_parked();
    let items = store.read_with(cx, |s, _| s.media_items(cat).to_vec());
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].id(), &a.id);
    assert_eq!(items[0].caption, "The reference sheet");
    assert!(!items[0].live);
    assert_eq!(store.read_with(cx, |s, _| s.media_new_count(cat)), 0);
    // Bounded: no room is read past MEDIA_BACKFILL_PAGES pages.
    let pages = rec.seen.lock().unwrap().iter().filter(|r| matches!(r, Request::History { room: r, .. } if *r == room)).count();
    assert!((2..=MEDIA_BACKFILL_PAGES).contains(&pages), "{pages}");
    // Again: nothing doubles.
    let task = store.update(cx, |s, cx| s.load_media(cat, cx));
    cx.foreground_executor().block_test(task);
    cx.run_until_parked();
    assert_eq!(store.read_with(cx, |s, _| s.media_items(cat).len()), 1);
}

// ───────────────────────────── routing and approvals (no gpui) ─────────────────────────────

fn agent(category: CategoryId, room: Room, name: &str, model: &str, parent: Option<AgentId>) -> AgentInfo {
    AgentInfo {
        id: AgentId::new(),
        category,
        room,
        spec: AgentSpec {
            name: name.into(),
            provider: ProviderId::Hosted("google-vertex".into()),
            model: model.into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: format!("agent/{name}"),
        workdir: PathBuf::from("/tmp/w"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: 5,
        meta: AgentMeta { parent, depth: parent.map_or(0, |_| 1), ..Default::default() },
    }
}

fn image(name: &str, n: u8) -> Attachment {
    Attachment { id: AttachmentId::parse(&format!("{n:02x}").repeat(32)).unwrap(), name: name.into(), size: 2048, mime: "image/png".into(), kind: AttachmentKind::Image, language: None }
}

struct World {
    s: StoreState,
    cat: CategoryId,
    kitsune: AgentInfo,
    nb: AgentInfo,
}

/// Kitsune in #kitsune (itself a child of a chordinator elsewhere) and its image child "nb" in a post of `spawned`.
fn world() -> World {
    let mut s = StoreState::new();
    let c = Category { id: CategoryId::new(), name: "tenma".into(), root: PathBuf::from("/tmp"), position: 0, created_ms: 1 };
    let mk = |name: &str, kind| Channel { id: ChannelId::new(), category: c.id, name: name.into(), kind, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None };
    let (main, chord_ch, forum) = (mk("kitsune", ChannelKind::Text), mk("chordinator", ChannelKind::Text), mk("spawned", ChannelKind::Forum));
    s.set_categories(vec![c.clone()]);
    s.set_channels(c.id, vec![main.clone(), chord_ch.clone(), forum.clone()]);
    let chord = agent(c.id, Room::channel(chord_ch.id), "chordinator", "deepseek", None);
    let kitsune = agent(c.id, Room::channel(main.id), "kitsune", "deepseek-v4.1-flash", Some(chord.id));
    let nb = agent(c.id, Room::thread(forum.id, ThreadId::new()), "nb", "gemini-3.1-flash-image", Some(kitsune.id));
    for a in [&chord, &kitsune, &nb] {
        s.apply(&Event::AgentUpserted(a.clone()));
    }
    World { s, cat: c.id, kitsune, nb }
}

fn post(s: &mut StoreState, cat: CategoryId, room: Room, author: Author, at: Millis, text: &str, a: &Attachment) {
    let m = Message { id: MessageId::new(), category: cat, room, author, created_ms: at, parts: vec![Part::Text { text: text.into() }, Part::Attachment { attachment: a.clone() }], status: MessageStatus::Complete, place: Default::default() };
    s.apply(&Event::MessageCreated(m));
}

#[test]
fn an_image_childs_work_goes_to_its_parent_and_its_own_images_to_the_room_agent() {
    let mut w = world();
    assert!(w.s.is_media_child(&w.nb));
    assert!(!w.s.is_media_child(&w.kitsune));
    let a = image("image-1.png", 1);
    post(&mut w.s, w.cat, w.nb.room, Author::Agent(w.nb.id), 10, "Here.", &a);
    // Not relayed yet: the image child's parent.
    let item = w.s.media_item(w.cat, &a.id).unwrap().clone();
    assert_eq!(w.s.media_owner(&item).map(|o| o.id), Some(w.kitsune.id));
    // Relayed: still Kitsune, and one item.
    post(&mut w.s, w.cat, w.kitsune.room, Author::System, 20, "@kitsune your helper @nb finished: Here.\nPrompt: a fox, plain light background", &a);
    assert_eq!(w.s.media_items(w.cat).len(), 1);
    let item = w.s.media_item(w.cat, &a.id).unwrap().clone();
    assert_eq!(item.caption, "a fox, plain light background");
    assert_eq!(w.s.media_owner(&item).map(|o| o.id), Some(w.kitsune.id));
    // Kitsune's own send_media: Kitsune, not its parent (it is no image child).
    let b = image("sheet.png", 2);
    post(&mut w.s, w.cat, w.kitsune.room, Author::Agent(w.kitsune.id), 30, "Contact sheet", &b);
    let item = w.s.media_item(w.cat, &b.id).unwrap().clone();
    assert_eq!(w.s.media_owner(&item).map(|o| o.id), Some(w.kitsune.id));
}

#[test]
fn approvals_wait_and_go_with_the_next_reject_or_on_their_own() {
    let mut w = world();
    let imgs: Vec<Attachment> = (1..=4).map(|i| image(&format!("pose-{i}.png"), i)).collect();
    for (i, a) in imgs.iter().enumerate() {
        post(&mut w.s, w.cat, w.nb.room, Author::Agent(w.nb.id), 10 + i as u64, &format!("Prompt: pose {i} for @kitsune"), a);
    }
    let rev = w.s.media_revision();
    assert!(w.s.media_verdict(w.cat, &imgs[0].id, Verdict::Approved).unwrap().is_empty());
    assert!(w.s.media_verdict(w.cat, &imgs[1].id, Verdict::Approved).unwrap().is_empty());
    assert_eq!(w.s.media_approvals_waiting(w.cat), 2);
    assert!(w.s.media_revision() != rev);

    let posts = w.s.media_verdict(w.cat, &imgs[2].id, Verdict::Rejected { note: Some("hands are wrong".into()) }).unwrap();
    assert_eq!(posts.len(), 1);
    let p = &posts[0];
    assert_eq!((p.agent, p.room), (w.kitsune.id, w.kitsune.room));
    assert_eq!(p.attachments, vec![imgs[2].id.clone()]);
    assert!(p.text.starts_with("Rejected: pose-3.png (attachment:att_"), "{}", p.text);
    assert!(p.text.contains("Prompt: pose 2 for @\u{2060}kitsune"), "{}", p.text);
    assert!(p.text.contains("Note: hands are wrong"), "{}", p.text);
    assert!(p.text.contains("Approved 2 images:\n- pose-1.png (attachment:att_"), "{}", p.text);
    assert!(p.text.contains("- pose-2.png"), "{}", p.text);
    assert_eq!(w.s.media_approvals_waiting(w.cat), 0);

    // Changing one's mind: an approval of a rejected image replaces the reject.
    assert!(w.s.media_verdict(w.cat, &imgs[2].id, Verdict::Approved).unwrap().is_empty());
    assert!(w.s.media_verdict(w.cat, &imgs[3].id, Verdict::Approved).unwrap().is_empty());
    let posts = w.s.media_flush_approvals(w.cat);
    assert_eq!(posts.len(), 1);
    assert!(posts[0].attachments.is_empty());
    assert!(posts[0].text.starts_with("Approved 2 images:"), "{}", posts[0].text);
    assert_eq!(w.s.media_item(w.cat, &imgs[2].id).unwrap().verdict, Some(Verdict::Approved));
    assert!(w.s.media_flush_approvals(w.cat).is_empty());
}

#[test]
fn each_approval_says_whether_it_still_waits_and_a_gone_owners_approvals_stay() {
    let mut w = world();
    // Two owners: Kitsune (via its image child) and the chordinator's own image.
    let chord = w.s.agents.values().find(|a| a.spec.name == "chordinator").cloned().unwrap();
    let (a, b, c) = (image("a.png", 1), image("b.png", 2), image("c.png", 3));
    post(&mut w.s, w.cat, w.nb.room, Author::Agent(w.nb.id), 10, "a", &a);
    post(&mut w.s, w.cat, chord.room, Author::Agent(chord.id), 11, "b", &b);
    post(&mut w.s, w.cat, w.nb.room, Author::Agent(w.nb.id), 12, "c", &c);
    w.s.media_verdict(w.cat, &a.id, Verdict::Approved).unwrap();
    w.s.media_verdict(w.cat, &b.id, Verdict::Approved).unwrap();
    assert!(w.s.media_approval_waiting(w.cat, &a.id) && w.s.media_approval_waiting(w.cat, &b.id));
    // A reject for Kitsune takes A along; B (the chordinator's) still waits.
    w.s.media_verdict(w.cat, &c.id, Verdict::Rejected { note: None }).unwrap();
    assert!(!w.s.media_approval_waiting(w.cat, &a.id));
    assert!(w.s.media_approval_waiting(w.cat, &b.id));
    // The chordinator is removed: its approval cannot be sent and keeps waiting.
    w.s.apply(&Event::AgentRemoved { id: chord.id, category: w.cat });
    assert!(w.s.media_flush_approvals(w.cat).is_empty());
    assert!(w.s.media_approval_waiting(w.cat, &b.id));
    assert_eq!(w.s.media_approvals_waiting(w.cat), 1);
}

#[test]
fn an_image_nobody_owns_is_refused_plainly() {
    let mut w = world();
    let lonely = Room::channel(ChannelId::new());
    let a = image("x.png", 9);
    post(&mut w.s, w.cat, lonely, Author::Human, 5, "mine", &a);
    let e = w.s.media_verdict(w.cat, &a.id, Verdict::Rejected { note: None }).unwrap_err();
    assert!(e.contains("No agent owns this image"), "{e}");
    let e = w.s.media_verdict(w.cat, &image("y.png", 10).id, Verdict::Approved).unwrap_err();
    assert!(e.contains("no longer in the gallery"), "{e}");
}
