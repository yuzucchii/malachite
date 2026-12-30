//! The gallery (kind `"gallery"`, docs/specs: live view P3) on gpui's VisualTestContext with the seeded mock: images
//! arrive live (before their message finishes), newest first; the tab counts new ones; the viewer's backdrop and
//! alpha badge; approve, reject with a note and "Send N approvals" reach the owning agent; Open in room; the
//! thumbnail budget; saved state.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use mlc_protocol::attachment::{AttachmentId, AttachmentSource};
use mlc_protocol::*;
use mlc_ui_chat::gallery::{
    ALPHA_SELECTOR, APPROVE_SELECTOR, Alpha, BACKDROP_SELECTOR, GalleryWidget, OPEN_ROOM_SELECTOR, REJECT_SELECTOR, SEND_APPROVALS_SELECTOR,
    StatusFilter, ThumbState, TILE_SELECTOR, VIEWER_IMAGE_SELECTOR, VIEWER_SELECTOR,
};
use mlc_ui_kit::Backdrop;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};
use mlc_ui_workspace::{Widget, WidgetRegistry};
use serde_json::{Value, json};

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
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-gallery-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

fn pump_until(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    for _ in 0..2000 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

fn start(cx: &mut TestAppContext, word_delay: Duration) -> (Entity<AppStore>, Arc<Recorder>) {
    set_test_home();
    cx.executor().allow_parking();
    let mock = MockSource::with_options(MockOptions { word_delay, seed_demo: true, permission_every: 0 });
    let rec = Arc::new(Recorder { mock, seen: Mutex::new(Vec::new()) });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(rec.clone(), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump_until(cx, |cx| store.read_with(cx, |s, _| !s.categories.is_empty() && s.agents.len() >= 4));
    (store, rec)
}

fn agent_named(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentInfo {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).cloned().unwrap())
}

/// A fresh channel without an agent in `cat`.
fn channel(rec: &Recorder, store: &Entity<AppStore>, cx: &mut TestAppContext, cat: CategoryId, name: &str) -> Room {
    let Ok(Response::Channel(ch)) = rec.mock.handle(Request::CreateChannel { category: cat, name: name.into(), kind: ChannelKind::Text, topic: None })
    else {
        panic!("no channel")
    };
    pump_until(cx, |cx| store.read_with(cx, |s, _| s.channel(ch.id).is_some()));
    Room::channel(ch.id)
}

/// Post `png` as `name` into `room` (as the person, straight to the mock).
fn post_image(rec: &Recorder, cat: CategoryId, room: Room, name: &str, png: Vec<u8>, text: &str) -> AttachmentId {
    let Ok(Response::Attachment(a)) = rec.mock.handle(Request::AddAttachment { category: cat, source: AttachmentSource::Bytes { name: name.into(), data: png } })
    else {
        panic!("no attachment")
    };
    rec.mock.handle(Request::PostMessage { room, text: text.into(), attachments: vec![a.id.clone()] }).unwrap();
    a.id
}

fn open(cx: &mut TestAppContext, state: Value) -> (Entity<GalleryWidget>, &mut VisualTestContext) {
    let (g, vcx) = cx.add_window_view(|window, cx| GalleryWidget::new(state, window, cx));
    vcx.simulate_resize(size(px(1000.), px(800.)));
    vcx.run_until_parked();
    (g, vcx)
}

fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

/// Debug bounds of a computed selector (they must be `'static`; tests only).
fn bounds(cx: &mut VisualTestContext, selector: String) -> Option<gpui::Bounds<gpui::Pixels>> { cx.debug_bounds(Box::leak(selector.into_boxed_str())) }

fn click(cx: &mut VisualTestContext, selector: &str) {
    let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
    draw(cx);
    let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn"));
    cx.simulate_mouse_move(b.center(), None, Modifiers::none());
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

fn focus_gallery(g: &Entity<GalleryWidget>, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        let h = g.read(cx).focus_handle(cx).unwrap();
        window.focus(&h, cx);
    });
    cx.run_until_parked();
}

fn wait_thumbs(g: &Entity<GalleryWidget>, cx: &mut VisualTestContext, ids: &[AttachmentId]) {
    for _ in 0..2000 {
        draw(cx);
        if g.read_with(cx, |g, _| ids.iter().all(|id| matches!(g.thumb(id), Some(ThumbState::Ready { .. })))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("thumbnails not decoded: {:?}", g.read_with(cx, |g, _| ids.iter().map(|id| g.thumb(id).cloned()).collect::<Vec<_>>()));
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

/// A real `w`×`h` PNG of one RGBA color (uncompressed deflate blocks).
fn png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let row: Vec<u8> = std::iter::once(0).chain(rgba.iter().copied().cycle().take((w * 4) as usize)).collect();
    let raw = row.repeat(h as usize);
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, b) in blocks.iter().enumerate() {
        z.push((i + 1 == blocks.len()) as u8);
        z.extend_from_slice(&(b.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        z.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |ty: &[u8], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut td = ty.to_vec();
        td.extend_from_slice(data);
        out.extend_from_slice(&td);
        out.extend_from_slice(&crc32(&td).to_be_bytes());
    };
    let mut ihdr = w.to_be_bytes().to_vec();
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

fn malachite(store: &Entity<AppStore>, cx: &mut TestAppContext) -> CategoryId {
    store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "malachite").unwrap().id)
}

#[gpui::test]
fn an_image_gets_a_tile_while_its_message_streams_and_the_tab_counts_it_until_looked_at(cx: &mut TestAppContext) {
    let (store, rec) = start(cx, Duration::from_millis(40));
    let atlas = agent_named(&store, cx, "Atlas");
    let cat = atlas.category;
    let (g, vcx) = open(cx, json!({ "category": cat.to_string() }));
    assert_eq!(g.read_with(vcx, |g, cx| g.title(cx)).as_ref(), "Gallery · malachite");
    draw(vcx);
    assert!(bounds(vcx, format!("{TILE_SELECTOR}-0")).is_none());

    rec.mock.handle(Request::PostMessage { room: atlas.room, text: "please send an image".into(), attachments: vec![] }).unwrap();
    let mut streaming = false;
    for _ in 0..2000 {
        vcx.run_until_parked();
        if !g.read_with(vcx, |g, _| g.visible().is_empty()) {
            let Response::Messages(m) = rec.mock.handle(Request::History { room: atlas.room, before: None, limit: 1000 }).unwrap() else { panic!() };
            streaming = m.last().is_some_and(|m| m.status == MessageStatus::Streaming);
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(streaming, "the tile should come before the message finishes");
    draw(vcx);
    assert!(bounds(vcx, format!("{TILE_SELECTOR}-0")).is_some(), "a tile is drawn");
    assert_eq!(g.read_with(vcx, |g, cx| g.title(cx)).as_ref(), "Gallery · 1 new");

    // Clicking into the gallery is looking at it.
    focus_gallery(&g, vcx);
    draw(vcx);
    assert_eq!(g.read_with(vcx, |g, cx| g.new_count(cx)), 0);
    assert_eq!(g.read_with(vcx, |g, cx| g.title(cx)).as_ref(), "Gallery · malachite");
}

/// The squares say "transparent": they are behind such pictures only, not around one that is wider than its tile.
#[gpui::test]
fn only_a_transparent_picture_has_squares_behind_it(cx: &mut TestAppContext) {
    let (store, rec) = start(cx, Duration::ZERO);
    let cat = malachite(&store, cx);
    let room = channel(&rec, &store, cx, cat, "pictures");
    let solid = post_image(&rec, cat, room, "solid.png", png(64, 16, [10, 90, 200, 255]), "solid");
    let clear = post_image(&rec, cat, room, "clear.png", png(64, 16, [10, 90, 200, 80]), "clear");
    let (g, vcx) = open(cx, json!({ "category": cat.to_string() }));
    wait_thumbs(&g, vcx, &[solid.clone(), clear.clone()]);
    draw(vcx);
    let at = |id: &AttachmentId, vcx: &mut VisualTestContext| g.read_with(vcx, |g, _| g.visible().iter().position(|v| v == id)).unwrap();
    let (solid, clear) = (at(&solid, vcx), at(&clear, vcx));
    assert!(bounds(vcx, format!("gallery-checker-{clear}")).is_some());
    assert!(bounds(vcx, format!("gallery-checker-{solid}")).is_none());
}

#[gpui::test]
fn the_viewer_shows_newest_first_with_backdrops_alpha_badges_and_steps(cx: &mut TestAppContext) {
    let (store, rec) = start(cx, Duration::ZERO);
    let cat = malachite(&store, cx);
    let room = channel(&rec, &store, cx, cat, "art");
    let opaque = post_image(&rec, cat, room, "flat.png", png(64, 48, [200, 30, 30, 255]), "Prompt: a red card on a flat light background");
    let clear = post_image(&rec, cat, room, "cut.png", png(40, 40, [0, 0, 0, 0]), "the cut out");
    let (g, vcx) = open(cx, json!({ "category": cat.to_string() }));
    pump_until(vcx, |cx| g.read_with(cx, |g, _| g.visible().len() >= 2));
    assert_eq!(g.read_with(vcx, |g, _| g.visible()[..2].to_vec()), vec![clear.clone(), opaque.clone()], "newest first");
    wait_thumbs(&g, vcx, &[clear.clone(), opaque.clone()]);
    assert_eq!(g.read_with(vcx, |g, _| g.image_facts(&clear)), Some(((40, 40), Alpha::Transparent { percent: 100 })));
    assert_eq!(g.read_with(vcx, |g, _| g.image_facts(&opaque)), Some(((64, 48), Alpha::Opaque)));

    click(vcx, &format!("{TILE_SELECTOR}-0"));
    assert_eq!(g.read_with(vcx, |g, _| g.viewer_image().cloned()), Some(clear.clone()));
    draw(vcx);
    assert!(vcx.debug_bounds(VIEWER_SELECTOR).is_some());
    assert!(vcx.debug_bounds(VIEWER_IMAGE_SELECTOR).is_some());
    assert!(bounds(vcx, format!("{ALPHA_SELECTOR}-transparent")).is_some());
    assert!(bounds(vcx, format!("{BACKDROP_SELECTOR}-checker")).is_some());

    // B cycles the backdrop.
    vcx.simulate_keystrokes("b");
    draw(vcx);
    assert_eq!(g.read_with(vcx, |g, _| g.backdrop()), Backdrop::Black);
    assert!(bounds(vcx, format!("{BACKDROP_SELECTOR}-black")).is_some());
    assert!(bounds(vcx, format!("{BACKDROP_SELECTOR}-checker")).is_none());

    // → is the older image, opaque; 1 is 100%, 0 fits.
    vcx.simulate_keystrokes("right");
    draw(vcx);
    assert_eq!(g.read_with(vcx, |g, _| g.viewer_image().cloned()), Some(opaque.clone()));
    assert!(bounds(vcx, format!("{ALPHA_SELECTOR}-opaque")).is_some());
    assert!(bounds(vcx, format!("{ALPHA_SELECTOR}-transparent")).is_none());
    vcx.simulate_keystrokes("1");
    draw(vcx);
    assert!(g.read_with(vcx, |g, _| g.viewer_actual_size()));
    let b = vcx.debug_bounds(VIEWER_IMAGE_SELECTOR).unwrap();
    assert_eq!((f32::from(b.size.width), f32::from(b.size.height)), (64., 48.), "100% is one pixel per point");
    vcx.simulate_keystrokes("0");
    draw(vcx);
    let b = vcx.debug_bounds(VIEWER_IMAGE_SELECTOR).unwrap();
    assert!(f32::from(b.size.width) > 64., "fit fills the pane");
    vcx.simulate_keystrokes("left");
    assert_eq!(g.read_with(vcx, |g, _| g.viewer_image().cloned()), Some(clear.clone()));

    // Esc goes back to the grid.
    vcx.simulate_keystrokes("escape");
    draw(vcx);
    assert!(g.read_with(vcx, |g, _| g.viewer_image().is_none()));
    assert!(vcx.debug_bounds(VIEWER_SELECTOR).is_none());
}

#[gpui::test]
fn approvals_wait_a_reject_goes_at_once_with_its_note_and_open_in_room_selects_the_room(cx: &mut TestAppContext) {
    let (store, rec) = start(cx, Duration::ZERO);
    let atlas = agent_named(&store, cx, "Atlas");
    let cat = atlas.category;
    let first = post_image(&rec, cat, atlas.room, "a.png", png(16, 16, [10, 200, 10, 255]), "Prompt: a green square");
    let second = post_image(&rec, cat, atlas.room, "b.png", png(16, 16, [10, 10, 200, 255]), "Prompt: a blue square");
    let (g, vcx) = open(cx, json!({ "category": cat.to_string() }));
    pump_until(vcx, |cx| g.read_with(cx, |g, _| g.visible().len() >= 2));
    let posts_before = rec.posts().len();

    // A approves the newest and moves on; nothing is sent yet.
    click(vcx, &format!("{TILE_SELECTOR}-0"));
    assert_eq!(g.read_with(vcx, |g, _| g.viewer_image().cloned()), Some(second.clone()));
    vcx.simulate_keystrokes("a");
    assert_eq!(g.read_with(vcx, |g, cx| g.approvals_waiting(cx)), 1);
    assert_eq!(g.read_with(vcx, |g, _| g.viewer_image().cloned()), Some(first.clone()), "the viewer moves on");
    vcx.run_until_parked();
    assert_eq!(rec.posts().len(), posts_before, "an approval waits");

    // "Send 1 approval" (in the pane header).
    vcx.simulate_keystrokes("escape");
    let send = vcx.update(|_, cx| GalleryWidget::controls(&g, cx)).run(SEND_APPROVALS_SELECTOR).expect("an approval waits");
    vcx.update(|window, cx| send(window, cx));
    pump_until(vcx, |_| rec.posts().len() > posts_before);
    let (room, text, attachments) = rec.posts().pop().unwrap();
    assert_eq!(room, atlas.room);
    assert!(text.starts_with("@atlas Approved 1 image:"), "{text}");
    assert!(text.contains("b.png") && text.contains("a blue square"), "{text}");
    assert!(attachments.is_empty());
    assert_eq!(g.read_with(vcx, |g, cx| g.approvals_waiting(cx)), 0);

    // R opens the note, Enter sends the reject with the image.
    // The mock Atlas answers a message that says "image" with a picture of its own; let it land so the tiles stay put.
    pump_until(vcx, |cx| g.read_with(cx, |g, _| g.visible().len() >= 3));
    let n = rec.posts().len();
    let ix = g.read_with(vcx, |g, _| g.visible().iter().position(|i| *i == first)).expect("the first image is shown");
    click(vcx, &format!("{TILE_SELECTOR}-{ix}"));
    assert_eq!(g.read_with(vcx, |g, _| g.viewer_image().cloned()), Some(first.clone()));
    vcx.simulate_keystrokes("r");
    assert!(g.read_with(vcx, |g, _| g.note_open()));
    vcx.simulate_input("too dark");
    // Typing in the note did not act on the image.
    assert_eq!(g.read_with(vcx, |g, cx| g.approvals_waiting(cx)), 0);
    vcx.simulate_keystrokes("enter");
    pump_until(vcx, |_| rec.posts().len() > n);
    let (room, text, attachments) = rec.posts().pop().unwrap();
    assert_eq!(room, atlas.room);
    assert_eq!(attachments, vec![first.clone()]);
    assert!(text.starts_with("@atlas Rejected: a.png"), "addressed to the owner: {text}");
    assert!(text.contains("Note: too dark"), "{text}");
    assert!(!g.read_with(vcx, |g, _| g.note_open()));
    // The keys are the gallery's again without a click: Esc leaves the viewer.
    draw(vcx);
    assert!(g.read_with(vcx, |g, _| g.viewer_image().is_some()));
    vcx.simulate_keystrokes("escape");
    assert!(g.read_with(vcx, |g, _| g.viewer_image().is_none()), "focus went back to the gallery after the reject");

    // The verdict filters list them.
    g.update(vcx, |g, cx| g.set_status_filter(StatusFilter::Rejected, cx));
    assert_eq!(g.read_with(vcx, |g, _| g.visible().to_vec()), vec![first.clone()]);
    g.update(vcx, |g, cx| g.set_status_filter(StatusFilter::Approved, cx));
    assert_eq!(g.read_with(vcx, |g, _| g.visible().to_vec()), vec![second.clone()]);
    g.update(vcx, |g, cx| g.set_status_filter(StatusFilter::All, cx));

    // Buttons do the same: Approve, then Reject… opens the note.
    g.update(vcx, |g, cx| g.show(second.clone(), cx));
    click(vcx, APPROVE_SELECTOR);
    assert_eq!(g.read_with(vcx, |g, cx| g.approvals_waiting(cx)), 1);
    g.update(vcx, |g, cx| g.show(second.clone(), cx));
    click(vcx, REJECT_SELECTOR);
    assert!(g.read_with(vcx, |g, _| g.note_open()));
    vcx.simulate_keystrokes("escape");
    assert!(!g.read_with(vcx, |g, _| g.note_open()));

    // Open in room selects the room the image was made in.
    store.update(vcx, |s, cx| s.select_room(None, cx));
    click(vcx, OPEN_ROOM_SELECTOR);
    assert_eq!(store.read_with(vcx, |s, _| s.selected_room), Some(atlas.room));
}

#[gpui::test]
fn the_thumbnail_budget_drops_tiles_not_drawn(cx: &mut TestAppContext) {
    let (store, rec) = start(cx, Duration::ZERO);
    let cat = malachite(&store, cx);
    let room = channel(&rec, &store, cx, cat, "sheets");
    let ids: Vec<AttachmentId> = (0..3).map(|i| post_image(&rec, cat, room, &format!("s{i}.png"), png(32, 32, [i * 60, 90, 90, 255]), "sheet")).collect();
    let (g, vcx) = open(cx, json!({ "category": cat.to_string() }));
    pump_until(vcx, |cx| g.read_with(cx, |g, _| g.visible().len() >= 3));
    wait_thumbs(&g, vcx, &ids);
    assert!(g.read_with(vcx, |g, _| g.thumb_bytes()) >= 3 * 32 * 32 * 4);

    // Drawn tiles stay even over budget.
    g.update(vcx, |g, cx| g.set_thumbnail_budget(1, cx));
    assert!(g.read_with(vcx, |g, _| g.thumb_bytes()) > 0);
    // Hidden by a filter and drawn once more: they go.
    g.update(vcx, |g, cx| g.set_status_filter(StatusFilter::Rejected, cx));
    draw(vcx);
    g.update(vcx, |g, cx| g.set_thumbnail_budget(1, cx));
    assert_eq!(g.read_with(vcx, |g, _| g.thumb_bytes()), 0);
    assert!(ids.iter().all(|id| g.read_with(vcx, |g, _| g.thumb(id).is_none())));
    // Shown again, they are decoded again.
    g.update(vcx, |g, cx| {
        g.set_thumbnail_budget(0, cx);
        g.set_status_filter(StatusFilter::All, cx)
    });
    wait_thumbs(&g, vcx, &ids);
}

#[gpui::test]
fn the_registered_kind_saves_its_project_backdrop_and_filter(cx: &mut TestAppContext) {
    let (store, _rec) = start(cx, Duration::ZERO);
    let cat = malachite(&store, cx);
    let kinds = cx.update(|cx| cx.global::<WidgetRegistry>().kinds());
    assert!(kinds.iter().any(|k| k.kind.as_ref() == "gallery"), "registered");
    let state = json!({ "category": cat.to_string(), "backdrop": "white", "status": "pending" });
    let (g, vcx) = open(cx, state.clone());
    assert_eq!(g.read_with(vcx, |g, cx| g.save_state(cx)), state);
    assert_eq!(g.read_with(vcx, |g, _| (g.backdrop(), g.status_filter(), g.category())), (Backdrop::White, StatusFilter::Pending, Some(cat)));
    assert_eq!(g.read_with(vcx, |g, _| g.kind()).as_ref(), "gallery");
    // Unpinned, it follows the selected project and saves nothing.
    let (g2, vcx2) = open(vcx, Value::Null);
    assert_eq!(g2.read_with(vcx2, |g, cx| g.save_state(cx)), Value::Null);
    assert!(g2.read_with(vcx2, |g, _| g.category()).is_some());
}
