//! Rich file rendering in chat (package U1, docs/specs/skills.md section 15.4) on gpui's TestAppContext:
//! classes by mime and name, what is read to render, the audio player through a fake backend, safe Open,
//! thumbnails with a byte budget, the lightbox and its keyboard.

#![allow(dead_code, unused_imports)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    Entity, Modifiers, TestAppContext, VisualTestContext, point, px, size,
};
use mlc_protocol::attachment::{Attachment, AttachmentKind};
use mlc_protocol::*;
use mlc_ui_chat::chat::{
    AUDIO_SELECTOR, AttachmentRender, FileState, IMAGE_SELECTOR, LIGHTBOX_SELECTOR, MediaBackend, MediaProbe, MetaState, RICH_SELECTOR,
    RichBody, VIDEO_SELECTOR, download_selector, install_media_backend,
};
use mlc_ui_chat::ChatWidget;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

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
    fn take(&self) -> Vec<Request> { std::mem::take(&mut *self.seen.lock().unwrap()) }
}

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-media-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..500 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

/// The seeded mock plus a fresh, agent-less channel `#files` in "malachite".
fn setup(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Recorder>, Room) {
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let rec = Arc::new(Recorder { mock, seen: Mutex::new(Vec::new()) });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(rec.clone(), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump(cx, &store, |s| !s.categories.is_empty() && s.agents.len() >= 4);
    let cat = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "malachite").unwrap().id);
    let Ok(Response::Channel(ch)) =
        rec.mock.handle(Request::CreateChannel { category: cat, name: "files".into(), kind: ChannelKind::Text, topic: None })
    else {
        panic!("no channel")
    };
    pump(cx, &store, |s| s.channel(ch.id).is_some());
    rec.take();
    (store, rec, Room::channel(ch.id))
}

/// Let the window draw a frame (its own size, set in `open`), so the
/// rendered frame's debug bounds are current.
fn draw(cx: &mut VisualTestContext, _view: &Entity<ChatWidget>) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn open<'a>(cx: &'a mut TestAppContext, store: &Entity<AppStore>, room: Room) -> (Entity<ChatWidget>, &'a mut VisualTestContext) {
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.simulate_resize(size(px(1000.), px(3000.)));
    pump(vcx, store, |s| s.history(room).is_some_and(|h| h.load == mlc_ui_state::LoadState::Loaded));
    (chat, vcx)
}

fn send(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, text: &str) {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    composer.update(cx, |c, cx| {
        c.set_text(text, cx);
        c.move_cursor_to_end(cx);
    });
    assert!(chat.update(cx, |c, cx| c.send_from_composer(cx)), "{:?}", chat.read_with(cx, |c, _| c.error().map(str::to_string)));
    cx.run_until_parked();
}

fn last_message(store: &Entity<AppStore>, cx: &mut VisualTestContext, room: Room) -> Message {
    store.read_with(cx, |s, _| s.messages(room).last().cloned().expect("a message"))
}

fn attachments_of(m: &Message) -> Vec<(usize, Attachment)> {
    m.parts
        .iter()
        .enumerate()
        .filter_map(|(i, p)| match p {
            Part::Attachment { attachment } => Some((i, attachment.clone())),
            _ => None,
        })
        .collect()
}

fn center(b: gpui::Bounds<gpui::Pixels>) -> gpui::Point<gpui::Pixels> { b.center() }

fn click(cx: &mut VisualTestContext, view: &Entity<ChatWidget>, selector: &'static str) {
    draw(cx, view);
    let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn"));
    cx.simulate_mouse_move(center(b), None, Modifiers::none());
    cx.simulate_click(center(b), Modifiers::none());
    cx.run_until_parked();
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

/// A 640×480 screenshot.
fn png_header() -> Vec<u8> { png(640, 480, [10, 20, 30, 255]) }

/// Red pixels of a decoded (BGRA) image.
fn red_pixels(image: &gpui::RenderImage) -> usize {
    image.as_bytes(0).unwrap().chunks(4).filter(|p| p[2] > 200 && p[1] < 60 && p[0] < 60 && p[3] > 200).count()
}

/// The decoded image of attachment `id` (once fetched).
fn decoded(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, id: &attachment::AttachmentId) -> Option<Arc<gpui::RenderImage>> {
    match chat.read_with(cx, |c, _| c.attachment_file(id).cloned()) {
        Some(FileState::Ready { image, .. }) => image,
        other => panic!("{id:?}: {other:?}"),
    }
}

fn clipboard_text(cx: &mut VisualTestContext) -> Option<String> { cx.read_from_clipboard().and_then(|c| c.text()) }


fn attach(chat: &Entity<ChatWidget>, vcx: &mut VisualTestContext, files: &[(&str, Vec<u8>)]) {
    for (name, data) in files {
        chat.update(vcx, |c, cx| c.attach_bytes(name.to_string(), data.clone(), cx));
    }
    vcx.run_until_parked();
}

fn render_of(chat: &Entity<ChatWidget>, vcx: &mut VisualTestContext, m: &Message, part: usize) -> AttachmentRender {
    chat.read_with(vcx, |c, cx| c.attachment_render(m.id, part, cx).unwrap())
}

fn wav_bytes() -> Vec<u8> {
    let mut v = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x40\x1f\x00\x00\x80\x3e\x00\x00\x02\x00\x10\x00data\x00\x00\x00\x00".to_vec();
    v.extend([0u8; 16]);
    v
}

fn zip_bytes(entries: u16) -> Vec<u8> {
    let mut z = b"PK\x03\x04".to_vec();
    z.extend([0u8; 30]);
    z.extend(b"PK\x05\x06\0\0\0\0");
    z.extend(entries.to_le_bytes());
    z.extend(entries.to_le_bytes());
    z.extend([0u8; 10]);
    z
}

/// A backend that plays nothing and records what it was asked.
#[derive(Default)]
struct FakeBackend {
    log: Mutex<Vec<String>>,
    done: Mutex<Option<Box<dyn FnOnce(bool) + Send>>>,
}

impl MediaBackend for FakeBackend {
    fn play(&self, path: &std::path::Path, start: f64, done: Box<dyn FnOnce(bool) + Send>) -> Result<(), String> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        self.log.lock().unwrap().push(format!("play {name} @{start}"));
        // Starting a play ends the previous one.
        if let Some(prev) = self.done.lock().unwrap().replace(done) {
            prev(false);
        }
        Ok(())
    }
    fn stop(&self) {
        self.log.lock().unwrap().push("stop".into());
        if let Some(prev) = self.done.lock().unwrap().take() {
            prev(false);
        }
    }
    fn can_seek(&self) -> bool { true }
    fn probe(&self, path: &std::path::Path, _class: mlc_protocol::media::MediaClass) -> MediaProbe {
        let _ = path;
        MediaProbe { duration: Some(83.5), dims: Some((1280, 720)), pages: None, poster: None }
    }
}

#[gpui::test]
fn files_render_by_class_and_only_content_is_read(cx: &mut TestAppContext) {
    let (store, rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("table.csv", b"name,qty\napple,3\n\"pear, green\",10\n".to_vec()),
        ("conf.json", b"{\"b\":1,\"a\":[1,2]}".to_vec()),
        ("README.md", b"# Title\n\nSome *text*.\n".to_vec()),
        ("clip.wav", wav_bytes()),
        ("movie.mp4", (0..200u8).collect()),
        ("bundle.zip", zip_bytes(3)),
        ("page.html", b"<!doctype html><p>x".to_vec()),
        ("run.command", b"\x00\x01#!/bin/sh".to_vec()),
        ("shot.png", png(64, 48, [200, 0, 0, 255])),
    ];
    attach(&chat, vcx, &files);
    rec.take();
    send(&chat, vcx, "rich");
    let m = last_message(&store, vcx, room);
    let atts = attachments_of(&m);
    assert_eq!(atts.len(), files.len());
    draw(vcx, &chat);
    vcx.run_until_parked();
    draw(vcx, &chat);
    let r = |vcx: &mut VisualTestContext, ix: usize| render_of(&chat, vcx, &m, atts[ix].0);

    // CSV: a table, not text.
    let AttachmentRender::Rich { body: RichBody::Csv(t), .. } = r(vcx, 0) else { panic!("{:?}", r(vcx, 0)) };
    assert_eq!((t.header.as_slice(), t.rows.len(), t.rows[1][0].as_str()), (["name".to_string(), "qty".to_string()].as_slice(), 2, "pear, green"));
    assert!(t.numeric[1]);
    // JSON: re-indented, key order kept.
    let AttachmentRender::Rich { body: RichBody::Json(p), .. } = r(vcx, 1) else { panic!("{:?}", r(vcx, 1)) };
    assert!(p.text.starts_with("{\n  \"b\": 1,\n  \"a\": ["), "{}", p.text);
    // Markdown: a parsed document.
    assert!(matches!(r(vcx, 2), AttachmentRender::Rich { body: RichBody::Markdown(_), .. }));
    // Audio and video: players and cards; zip, html, unknown: download cards.
    assert!(matches!(r(vcx, 3), AttachmentRender::Audio { playing: false }));
    assert!(matches!(r(vcx, 4), AttachmentRender::Video));
    assert!(matches!(r(vcx, 5), AttachmentRender::Download { kind: AttachmentKind::Binary, .. }));
    assert!(matches!(r(vcx, 6), AttachmentRender::Download { kind: AttachmentKind::Html, .. }));
    assert!(matches!(r(vcx, 7), AttachmentRender::Download { kind: AttachmentKind::Binary, .. }));
    assert!(matches!(r(vcx, 8), AttachmentRender::Image { .. }));
    for sel in [RICH_SELECTOR, AUDIO_SELECTOR, VIDEO_SELECTOR, IMAGE_SELECTOR, download_selector(AttachmentKind::Html)] {
        assert!(vcx.debug_bounds(sel).is_some(), "{sel} drawn");
    }

    // Without a media backend only the files that show content were read.
    let mut read: Vec<_> = rec.take().into_iter().filter_map(|r| if let Request::ReadAttachment { id } = r { Some(id) } else { None }).collect();
    read.sort();
    let mut want: Vec<_> = [0, 1, 2, 8].iter().map(|i| atts[*i].1.id.clone()).collect();
    want.sort();
    assert_eq!(read, want);
    for i in [3, 4, 5, 6, 7] {
        assert!(chat.read_with(vcx, |c, _| c.attachment_file(&atts[i].1.id).is_none() && c.attachment_meta(&atts[i].1.id).is_none()), "file {i} untouched");
    }

    // Things the system would run are never opened from the chat, and say so; nothing is fetched for them.
    chat.update(vcx, |c, cx| c.open_attachment(atts[7].1.clone(), false, cx));
    vcx.run_until_parked();
    let note = chat.read_with(vcx, |c, _| c.attachment_note(&atts[7].1.id).cloned()).expect("a note");
    assert!(note.problem && note.text.contains("never opened"), "{note:?}");
    chat.update(vcx, |c, cx| c.open_attachment(atts[6].1.clone(), false, cx));
    assert!(chat.read_with(vcx, |c, _| c.attachment_note(&atts[6].1.id).is_some_and(|n| n.problem)), "html is refused too");
    assert!(rec.take().iter().all(|r| !matches!(r, Request::ReadAttachment { .. })));
}

#[gpui::test]
fn backend_gives_durations_entries_and_one_player_at_a_time(cx: &mut TestAppContext) {
    let (store, _rec, room) = setup(cx);
    let backend = Arc::new(FakeBackend::default());
    cx.update(|cx| install_media_backend(cx, backend.clone()));
    let (chat, vcx) = open(cx, &store, room);
    attach(&chat, vcx, &[("one.wav", wav_bytes()), ("two.wav", {
        let mut w = wav_bytes();
        w.push(1);
        w
    }), ("bundle.zip", zip_bytes(7))]);
    send(&chat, vcx, "audio");
    let m = last_message(&store, vcx, room);
    let atts = attachments_of(&m);
    draw(vcx, &chat);
    for _ in 0..50 {
        vcx.run_until_parked();
        draw(vcx, &chat);
        std::thread::sleep(Duration::from_millis(2));
    }
    let meta = |vcx: &mut VisualTestContext, i: usize| chat.read_with(vcx, |c, _| c.attachment_meta(&atts[i].1.id).cloned());
    let Some(MetaState::Ready(one)) = meta(vcx, 0) else { panic!("{:?}", meta(vcx, 0)) };
    assert_eq!(one.probe.duration, Some(83.5));
    assert_eq!(one.path.file_name().unwrap(), "one.wav", "probed through a copy with the real name");
    let Some(MetaState::Ready(zip)) = meta(vcx, 2) else { panic!("{:?}", meta(vcx, 2)) };
    assert_eq!(zip.entries, Some(7));

    // Play one, then the other: the first stops by itself.
    chat.update(vcx, |c, cx| c.toggle_audio(atts[0].1.clone(), None, cx));
    for _ in 0..20 {
        vcx.run_until_parked();
    }
    assert_eq!(chat.read_with(vcx, |c, _| c.playing_attachment().cloned()), Some(atts[0].1.id.clone()));
    assert!(matches!(render_of(&chat, vcx, &m, atts[0].0), AttachmentRender::Audio { playing: true }));
    chat.update(vcx, |c, cx| c.toggle_audio(atts[1].1.clone(), None, cx));
    for _ in 0..20 {
        vcx.run_until_parked();
    }
    assert_eq!(chat.read_with(vcx, |c, _| c.playing_attachment().cloned()), Some(atts[1].1.id.clone()), "the second took over");
    // The backend says it ended: the bar goes back to Play.
    let done = backend.done.lock().unwrap().take().expect("a play in progress");
    done(true);
    for _ in 0..20 {
        vcx.run_until_parked();
    }
    assert_eq!(chat.read_with(vcx, |c, _| c.playing_attachment().cloned()), None);
    // Seeking restarts from the position; clicking Pause stops.
    chat.update(vcx, |c, cx| c.toggle_audio(atts[0].1.clone(), Some(30.), cx));
    for _ in 0..20 {
        vcx.run_until_parked();
    }
    assert!(backend.log.lock().unwrap().iter().any(|l| l == "play one.wav @30"), "{:?}", backend.log.lock().unwrap());
    chat.update(vcx, |c, cx| c.toggle_audio(atts[0].1.clone(), None, cx));
    vcx.run_until_parked();
    assert_eq!(chat.read_with(vcx, |c, _| c.playing_attachment().cloned()), None);
    assert_eq!(backend.log.lock().unwrap().last().map(String::as_str), Some("stop"));
}

#[gpui::test]
fn lightbox_steps_zooms_and_closes(cx: &mut TestAppContext) {
    let (store, _rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    attach(&chat, vcx, &[("a.png", png(64, 48, [200, 0, 0, 255])), ("b.png", png(80, 40, [0, 200, 0, 255])), ("c.png", png(30, 30, [0, 0, 200, 255]))]);
    send(&chat, vcx, "pics");
    draw(vcx, &chat);
    vcx.run_until_parked();
    draw(vcx, &chat);
    let state = |vcx: &mut VisualTestContext| chat.read_with(vcx, |c, _| c.lightbox_state());
    assert_eq!(state(vcx), None);
    click(vcx, &chat, IMAGE_SELECTOR);
    draw(vcx, &chat);
    let (i, n, z) = state(vcx).expect("open");
    assert_eq!((n, z), (3, 1.0));
    // Arrow keys step through the room's images and stop at the ends.
    vcx.simulate_keystrokes("right right right");
    assert_eq!(state(vcx).map(|s| s.0), Some(2));
    vcx.simulate_keystrokes("left");
    assert_eq!(state(vcx).map(|s| s.0), Some(1));
    // Zoom in and out, 0 fits again.
    vcx.simulate_keystrokes("+");
    let z1 = state(vcx).unwrap().2;
    assert!(z1 > 1.0, "{z1}");
    vcx.simulate_keystrokes("- - - - - - - - - - - -");
    assert!(state(vcx).unwrap().2 >= 0.2, "never below the floor");
    vcx.simulate_keystrokes("0");
    assert_eq!(state(vcx).unwrap().2, 1.0);
    draw(vcx, &chat);
    assert!(vcx.debug_bounds(mlc_ui_chat::chat::LIGHTBOX_IMAGE_SELECTOR).is_some());
    // A click far from the picture closes it.
    vcx.simulate_click(point(px(8.), px(2900.)), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(state(vcx), None, "a click on the scrim closes the viewer");
    let _ = i;

    // Reopened, Esc closes too and the composer has the keyboard back.
    click(vcx, &chat, IMAGE_SELECTOR);
    assert!(state(vcx).is_some());
    vcx.simulate_keystrokes("escape");
    assert_eq!(state(vcx), None);
}

#[gpui::test]
fn large_images_get_thumbnails_and_the_viewer_the_full_decode(cx: &mut TestAppContext) {
    let (store, _rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    attach(&chat, vcx, &[("big.png", png(2000, 1000, [10, 120, 10, 255]))]);
    send(&chat, vcx, "big");
    let m = last_message(&store, vcx, room);
    let id = attachments_of(&m)[0].1.id.clone();
    draw(vcx, &chat);
    for _ in 0..50 {
        vcx.run_until_parked();
        draw(vcx, &chat);
        if chat.read_with(vcx, |c, _| matches!(c.attachment_file(&id), Some(FileState::Ready { .. }))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let Some(FileState::Ready { image: Some(image), dims, .. }) = chat.read_with(vcx, |c, _| c.attachment_file(&id).cloned()) else { panic!() };
    assert_eq!(dims, Some((2000, 1000)));
    let s = image.size(0);
    assert_eq!((s.width.0, s.height.0), (1280, 640), "the row keeps a thumbnail");
    click(vcx, &chat, IMAGE_SELECTOR);
    for _ in 0..100 {
        vcx.run_until_parked();
        if chat.read_with(vcx, |c, _| c.lightbox_full_size().is_some()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(chat.read_with(vcx, |c, _| c.lightbox_full_size()), Some((2000, 1000)), "the viewer decodes the original");
    vcx.simulate_keystrokes("escape");
    assert_eq!(chat.read_with(vcx, |c, _| c.lightbox_full_size()), None);
}

#[gpui::test]
fn visible_thumbnails_over_budget_do_not_thrash(cx: &mut TestAppContext) {
    let (store, _rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    // A budget below one thumbnail: both images are on screen, so both stay and nothing reloads forever.
    chat.update(vcx, |c, _| c.set_thumbnail_budget(1_000, None));
    attach(&chat, vcx, &[("a.png", png(100, 100, [1, 2, 3, 255])), ("b.png", png(100, 101, [1, 2, 3, 255]))]);
    send(&chat, vcx, "two");
    let m = last_message(&store, vcx, room);
    let atts = attachments_of(&m);
    for _ in 0..30 {
        draw(vcx, &chat);
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(3));
    }
    for (_, a) in &atts {
        assert!(chat.read_with(vcx, |c, _| matches!(c.attachment_file(&a.id), Some(FileState::Ready { image: Some(_), .. }))), "{a:?} kept");
    }
}

#[gpui::test]
fn a_broken_image_shows_a_card_with_retry(cx: &mut TestAppContext) {
    let (store, rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    attach(&chat, vcx, &[("broken.png", b"\x89PNG\r\n\x1a\nnot really a png".to_vec())]);
    send(&chat, vcx, "broken");
    let m = last_message(&store, vcx, room);
    let atts = attachments_of(&m);
    draw(vcx, &chat);
    for _ in 0..30 {
        vcx.run_until_parked();
        draw(vcx, &chat);
    }
    let r = render_of(&chat, vcx, &m, atts[0].0);
    assert!(matches!(r, AttachmentRender::Failed(_)), "{r:?}");
    rec.take();
    chat.update(vcx, |c, cx| c.retry_attachment(&atts[0].1.id, cx));
    vcx.run_until_parked();
    assert!(rec.take().iter().any(|r| matches!(r, Request::ReadAttachment { .. })), "retry reads the file again");
}

/// Draw until the decoded state of every attachment of `m` is in.
fn settle(chat: &Entity<ChatWidget>, vcx: &mut VisualTestContext, m: &Message) {
    let atts = attachments_of(m);
    for _ in 0..100 {
        draw(vcx, chat);
        vcx.run_until_parked();
        if atts.iter().all(|(_, a)| chat.read_with(vcx, |c, _| matches!(c.attachment_file(&a.id), Some(FileState::Ready { .. } | FileState::Failed(_))))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    draw(vcx, chat);
}

fn inside(inner: gpui::Bounds<gpui::Pixels>, outer: gpui::Bounds<gpui::Pixels>) -> bool {
    inner.origin.x >= outer.origin.x
        && inner.origin.y >= outer.origin.y
        && inner.origin.x + inner.size.width <= outer.origin.x + outer.size.width + px(0.5)
        && inner.origin.y + inner.size.height <= outer.origin.y + outer.size.height + px(0.5)
}

#[gpui::test]
fn a_transparent_image_shows_a_checkerboard_and_a_badge(cx: &mut TestAppContext) {
    let (store, _rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    attach(&chat, vcx, &[("cut.png", png(64, 48, [200, 0, 0, 100]))]);
    send(&chat, vcx, "cutout");
    let m = last_message(&store, vcx, room);
    settle(&chat, vcx, &m);
    let id = attachments_of(&m)[0].1.id.clone();
    assert_eq!(chat.read_with(vcx, |c, _| c.attachment_alpha(&id)), Some(mlc_ui_chat::gallery::Alpha::Transparent { percent: 100 }));
    let image = vcx.debug_bounds(IMAGE_SELECTOR).expect("the preview");
    let checker = vcx.debug_bounds("attachment-checker").expect("a checkerboard behind a transparent image");
    assert!(inside(checker, image) && checker.size.width > px(10.), "{checker:?} in {image:?}");
    assert!(vcx.debug_bounds("attachment-alpha-transparent").is_some(), "the caption says it is transparent");
    assert!(vcx.debug_bounds("attachment-alpha-opaque").is_none());

    // The viewer draws the checkerboard under the picture too.
    click(vcx, &chat, IMAGE_SELECTOR);
    draw(vcx, &chat);
    let pic = vcx.debug_bounds(mlc_ui_chat::chat::LIGHTBOX_IMAGE_SELECTOR).expect("the picture");
    let under = vcx.debug_bounds("lightbox-checker").expect("a checkerboard in the viewer");
    assert!(inside(under, pic), "{under:?} in {pic:?}");
    vcx.simulate_keystrokes("escape");
}

#[gpui::test]
fn an_opaque_image_has_no_checkerboard(cx: &mut TestAppContext) {
    let (store, _rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    attach(&chat, vcx, &[("photo.png", png(64, 48, [10, 200, 10, 255]))]);
    send(&chat, vcx, "photo");
    let m = last_message(&store, vcx, room);
    settle(&chat, vcx, &m);
    let id = attachments_of(&m)[0].1.id.clone();
    assert_eq!(chat.read_with(vcx, |c, _| c.attachment_alpha(&id)), Some(mlc_ui_chat::gallery::Alpha::Opaque));
    assert!(vcx.debug_bounds(IMAGE_SELECTOR).is_some());
    assert!(vcx.debug_bounds("attachment-checker").is_none());
    assert!(vcx.debug_bounds("attachment-alpha-opaque").is_some());
    click(vcx, &chat, IMAGE_SELECTOR);
    draw(vcx, &chat);
    assert!(vcx.debug_bounds(mlc_ui_chat::chat::LIGHTBOX_IMAGE_SELECTOR).is_some());
    assert!(vcx.debug_bounds("lightbox-checker").is_none());
}

#[gpui::test]
fn images_of_one_message_lay_out_as_a_grid_and_the_viewer_steps_through_all(cx: &mut TestAppContext) {
    let (store, _rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    attach(
        &chat,
        vcx,
        &[
            ("a.png", png(64, 48, [200, 0, 0, 255])),
            ("b.png", png(48, 64, [0, 200, 0, 255])),
            ("c.png", png(30, 30, [0, 0, 200, 90])),
            ("d.png", png(90, 40, [200, 200, 0, 255])),
        ],
    );
    send(&chat, vcx, "four");
    let m = last_message(&store, vcx, room);
    settle(&chat, vcx, &m);
    // One grid row for the four images.
    let grids = chat.read_with(vcx, |c, _| {
        c.rows().iter().filter(|r| matches!(&r.kind, mlc_ui_chat::model::RowKind::Part { row: mlc_ui_chat::model::PartRow::ImageGrid { parts }, .. } if parts.len() == 4)).count()
    });
    assert_eq!(grids, 1);
    let grid = vcx.debug_bounds("attachment-grid").expect("the grid");
    let cells: Vec<_> = ["attachment-grid-0", "attachment-grid-1", "attachment-grid-2", "attachment-grid-3"]
        .into_iter()
        .map(|n| vcx.debug_bounds(n).unwrap_or_else(|| panic!("{n}")))
        .collect();
    for w in cells.windows(2) {
        assert_eq!(w[0].origin.y, w[1].origin.y, "one line: {cells:?}");
        assert!(w[1].origin.x >= w[0].origin.x + w[0].size.width, "side by side: {cells:?}");
    }
    for c in &cells {
        assert!(inside(*c, grid), "{c:?} in {grid:?}");
    }
    // Every image still renders as an image, and the see-through one has its checkerboard.
    for (p, _) in attachments_of(&m) {
        assert!(matches!(render_of(&chat, vcx, &m, p), AttachmentRender::Image { .. }));
    }
    let checker = vcx.debug_bounds("attachment-checker").expect("checkerboard behind c.png");
    assert!(inside(checker, cells[2]), "{checker:?} in {:?}", cells[2]);

    // The viewer steps through all of the room's images.
    let state = |vcx: &mut VisualTestContext| chat.read_with(vcx, |c, _| c.lightbox_state());
    click(vcx, &chat, IMAGE_SELECTOR);
    let (_, n, _) = state(vcx).expect("open");
    assert_eq!(n, 4);
    vcx.simulate_keystrokes("left left left left");
    assert_eq!(state(vcx).map(|s| s.0), Some(0));
    vcx.simulate_keystrokes("right right right right");
    assert_eq!(state(vcx).map(|s| s.0), Some(3));
    vcx.simulate_keystrokes("escape");
}
