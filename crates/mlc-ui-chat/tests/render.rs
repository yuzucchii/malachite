//! Copy buttons and attachment rendering on gpui's TestAppContext
//! (docs/specs/agentic-ui.md Part 5, TESTS "Copy" and "Files"):
//!
//! * the hover "Copy message" button and a fenced code block's copy button put
//!   exactly the raw text / just the code on the clipboard;
//! * an image renders inline (click to expand), code is highlighted and
//!   collapsed past the line threshold, a PDF / binary / HTML file is a
//!   download link, HTML is never read to render, and "Save…" copies the file;
//! * a pasted screenshot renders inline, a pasted binary file offers a
//!   download; an agent's attachment takes the same path as a person's.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    ClipboardEntry, ClipboardItem, Entity, ExternalPaths, Image, ImageFormat, Modifiers, TestAppContext, VisualTestContext,
    point, px, size,
};
use mlc_protocol::attachment::{Attachment, AttachmentKind};
use mlc_protocol::*;
use mlc_ui_chat::attachment::COLLAPSE_LINES;
use mlc_ui_chat::chat::{AttachmentRender, IMAGE_SELECTOR, SaveState, TEXT_SELECTOR, TEXT_TOGGLE_SELECTOR, download_selector};
use mlc_ui_chat::{ChatWidget, MESSAGE_COPY_SELECTOR};
use mlc_ui_kit::{CODE_COPY_SELECTOR, SyntaxToken};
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
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-render-home");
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

/// A PNG header (640×480) with no pixel data: enough to be recognised and sized.
fn png_header() -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend_from_slice(&640u32.to_be_bytes());
    png.extend_from_slice(&480u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0]);
    png
}

fn clipboard_text(cx: &mut VisualTestContext) -> Option<String> { cx.read_from_clipboard().and_then(|c| c.text()) }

#[gpui::test]
fn copy_buttons_copy_exact_text(cx: &mut TestAppContext) {
    let (store, _rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    // Leading spaces, a tab inside the code, trailing spaces and newlines: all kept.
    let text = "  Here it is:  \n\n```rust\nfn main() {\n\tprintln!(\"hi\");   \n}\n```\n\nThat's *all*.\n";
    send(&chat, vcx, text);
    let m = last_message(&store, vcx, room);
    assert_eq!(m.author, Author::Human);

    // The code block's copy button copies just the code.
    click(vcx, &chat, CODE_COPY_SELECTOR);
    assert_eq!(clipboard_text(vcx).as_deref(), Some("fn main() {\n\tprintln!(\"hi\");   \n}"));

    // The message's copy button only shows while the row is hovered …
    vcx.simulate_mouse_move(point(px(990.), px(2990.)), None, Modifiers::none());
    draw(vcx, &chat);
    assert!(vcx.debug_bounds(MESSAGE_COPY_SELECTOR).is_none(), "hidden while the row isn't hovered");
    let code = vcx.debug_bounds(CODE_COPY_SELECTOR).unwrap();
    vcx.simulate_mouse_move(point(code.origin.x - px(200.), code.origin.y + px(30.)), None, Modifiers::none());
    draw(vcx, &chat);
    assert!(vcx.debug_bounds(MESSAGE_COPY_SELECTOR).is_some(), "shown on hover");
    // … and copies the raw text exactly (as posted: the composer drops the trailing newline).
    let Part::Text { text: posted } = &m.parts[0] else { panic!("{m:?}") };
    assert_eq!(posted, text.trim_end_matches('\n'));
    click(vcx, &chat, MESSAGE_COPY_SELECTOR);
    assert_eq!(clipboard_text(vcx).as_deref(), Some(posted.as_str()));
}

#[gpui::test]
fn attachments_render_by_kind(cx: &mut TestAppContext) {
    let (store, rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    let code: String = (0..100).map(|i| format!("fn f{i}() -> u32 {{ {i} }} // \u{1b}[31mred\u{1b}[0m\n")).collect();
    let binary: Vec<u8> = (0..=255u8).cycle().take(3000).collect();
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("shot.png", png_header()),
        ("main.rs", code.clone().into_bytes()),
        ("paper.pdf", b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n1 0 obj".to_vec()),
        ("page.html", b"<!doctype html><script>alert(1)</script>".to_vec()),
        ("data.bin", binary.clone()),
    ];
    for (name, data) in &files {
        chat.update(vcx, |c, cx| c.attach_bytes(name.to_string(), data.clone(), cx));
    }
    vcx.run_until_parked();
    rec.take();
    send(&chat, vcx, "files");
    let m = last_message(&store, vcx, room);
    let atts = attachments_of(&m);
    assert_eq!(atts.iter().map(|(_, a)| a.kind).collect::<Vec<_>>(), [
        AttachmentKind::Image,
        AttachmentKind::Text,
        AttachmentKind::Pdf,
        AttachmentKind::Html,
        AttachmentKind::Binary
    ]);
    draw(vcx, &chat);
    vcx.run_until_parked();
    draw(vcx, &chat);
    let render = |vcx: &mut VisualTestContext, ix: usize| chat.read_with(vcx, |c, cx| c.attachment_render(m.id, atts[ix].0, cx).unwrap());

    // Only the image and the text file were read to render; never the HTML.
    let mut read: Vec<_> = rec.take().into_iter().filter_map(|r| if let Request::ReadAttachment { id } = r { Some(id) } else { None }).collect();
    read.sort();
    let mut want = vec![atts[0].1.id.clone(), atts[1].1.id.clone()];
    want.sort();
    assert_eq!(read, want);

    // Image: inline, shaped like the image, click to expand.
    let AttachmentRender::Image { size, expanded: false, .. } = render(vcx, 0) else { panic!("{:?}", render(vcx, 0)) };
    assert_eq!(size, (320., 240.));
    assert_eq!(vcx.debug_bounds(IMAGE_SELECTOR).unwrap().size.width, px(320.));
    click(vcx, &chat, IMAGE_SELECTOR);
    let AttachmentRender::Image { size, expanded: true, .. } = render(vcx, 0) else { panic!("{:?}", render(vcx, 0)) };
    assert_eq!(size, (640., 480.));

    // Code: highlighted, sanitized, collapsed past the threshold; "Show all" expands.
    let r = render(vcx, 1);
    let AttachmentRender::Text { preview, collapsed: true } = &r else { panic!("{r:?}") };
    assert_eq!((preview.lines, r.shown_lines()), (100, Some(COLLAPSE_LINES)));
    assert!(!preview.text.contains('\u{1b}') && preview.text.contains("// red"), "ANSI stripped");
    let (head, spans) = preview.shown(true);
    let keywords: Vec<&str> = spans.iter().filter(|(_, t)| *t == SyntaxToken::Keyword).map(|(r, _)| &head[r.clone()]).take(2).collect();
    assert_eq!(keywords, ["fn", "fn"]);
    assert!(spans.iter().any(|(_, t)| *t == SyntaxToken::Comment) && spans.iter().any(|(_, t)| *t == SyntaxToken::Number));
    assert!(vcx.debug_bounds(TEXT_SELECTOR).is_some());
    click(vcx, &chat, TEXT_TOGGLE_SELECTOR);
    let r = render(vcx, 1);
    assert!(matches!(r, AttachmentRender::Text { collapsed: false, .. }) && r.shown_lines() == Some(100), "{r:?}");

    // PDF, HTML, binary: download links with a file-type icon.
    for (ix, kind, label) in [(2, AttachmentKind::Pdf, "PDF"), (3, AttachmentKind::Html, "HTML"), (4, AttachmentKind::Binary, "BIN")] {
        let r = render(vcx, ix);
        let AttachmentRender::Download { kind: k, file_type } = &r else { panic!("{r:?}") };
        assert_eq!((*k, file_type.label.as_str()), (kind, label));
        assert!(vcx.debug_bounds(download_selector(kind)).is_some(), "{kind:?} link drawn");
    }
    // HTML stays download-only: nothing was fetched for it.
    assert!(chat.read_with(vcx, |c, _| c.attachment_file(&atts[3].1.id).is_none()));
    assert!(rec.take().iter().all(|r| !matches!(r, Request::ReadAttachment { .. })));

    // Saving the binary copies it where the person chose.
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("saved.bin");
    click(vcx, &chat, download_selector(AttachmentKind::Binary));
    assert_eq!(rec.take(), [Request::ReadAttachment { id: atts[4].1.id.clone() }]);
    let to = dest.clone();
    vcx.simulate_new_path_selection(move |_| Some(to));
    vcx.run_until_parked();
    assert_eq!(std::fs::read(&dest).unwrap(), binary);
    assert_eq!(chat.read_with(vcx, |c, _| c.attachment_save(&atts[4].1.id).cloned()), Some(SaveState::Saved(dest)));
    draw(vcx, &chat);

    // An agent's attachment renders through the same path.
    let atlas = store.read_with(vcx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").unwrap().id);
    let cat = m.category;
    let agent_msg = Message {
        id: MessageId::new(),
        category: cat,
        room,
        author: Author::Agent(atlas),
        created_ms: m.created_ms + 1,
        parts: vec![Part::Text { text: "here".into() }, Part::Attachment { attachment: atts[1].1.clone() }, Part::Attachment {
            attachment: atts[3].1.clone(),
        }],
        status: MessageStatus::Complete,
    };
    rec.mock.emit(Event::MessageCreated(agent_msg.clone()));
    pump(vcx, &store, |s| s.messages(room).last().is_some_and(|l| l.id == agent_msg.id));
    draw(vcx, &chat);
    vcx.run_until_parked();
    let r = chat.read_with(vcx, |c, cx| c.attachment_render(agent_msg.id, 1, cx).unwrap());
    assert!(matches!(r, AttachmentRender::Text { collapsed: true, .. }), "{r:?}");
    let r = chat.read_with(vcx, |c, cx| c.attachment_render(agent_msg.id, 2, cx).unwrap());
    assert!(matches!(r, AttachmentRender::Download { kind: AttachmentKind::Html, .. }), "{r:?}");
}

#[gpui::test]
fn pasted_screenshot_renders_inline_and_pasted_binary_offers_download(cx: &mut TestAppContext) {
    let (store, _rec, room) = setup(cx);
    let (chat, vcx) = open(cx, &store, room);
    let composer = chat.read_with(vcx, |c, _| c.composer().clone());
    vcx.update(|window, cx| {
        let fh = gpui::Focusable::focus_handle(composer.read(cx), cx);
        window.focus(&fh, cx)
    });
    draw(vcx, &chat);

    // A screenshot on the clipboard.
    vcx.write_to_clipboard(ClipboardItem::new_image(&Image::from_bytes(ImageFormat::PNG, png_header())));
    vcx.dispatch_action(mlc_ui_kit::input::Paste);
    vcx.run_until_parked();
    // A copied binary file.
    let dir = tempfile::tempdir().unwrap();
    let tool = dir.path().join("tool");
    std::fs::write(&tool, b"\xcf\xfa\xed\xfe\x07\x00\x00\x01\x00\x00").unwrap();
    vcx.write_to_clipboard(ClipboardItem { entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(vec![tool].into()))] });
    vcx.dispatch_action(mlc_ui_kit::input::Paste);
    vcx.run_until_parked();
    assert_eq!(chat.read_with(vcx, |c, _| c.pending_attachments().len()), 2);

    send(&chat, vcx, "");
    let m = last_message(&store, vcx, room);
    let atts = attachments_of(&m);
    assert_eq!(atts.len(), 2);
    draw(vcx, &chat);
    vcx.run_until_parked();
    draw(vcx, &chat);
    let shot = chat.read_with(vcx, |c, cx| c.attachment_render(m.id, atts[0].0, cx).unwrap());
    assert!(matches!(shot, AttachmentRender::Image { expanded: false, .. }), "{shot:?}");
    assert!(vcx.debug_bounds(IMAGE_SELECTOR).is_some());
    let bin = chat.read_with(vcx, |c, cx| c.attachment_render(m.id, atts[1].0, cx).unwrap());
    assert!(matches!(bin, AttachmentRender::Download { kind: AttachmentKind::Binary, .. }), "{bin:?}");
    assert!(vcx.debug_bounds(download_selector(AttachmentKind::Binary)).is_some());
}
