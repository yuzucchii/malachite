//! The agentic composer on gpui's TestAppContext (docs/specs/agentic-ui.md):
//! `/` commands → requests → inline answers, `@` autocomplete order and
//! keys, "Bring online", and attachments (picker, paste, size limit).
//!
//! The seeded MockSource sits behind a recorder, so the tests see the exact
//! requests the composer sends. No agent runs a turn: messages go to rooms
//! whose agent is offline, and "Bring online" is forwarded without delivery
//! (mock agents run on real threads, which the deterministic scheduler rejects).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{Focusable as _, ClipboardItem, Entity, Image, ImageFormat, IntoElement as _, TestAppContext, VisualTestContext, point, px, size};
use mlc_protocol::attachment::{AttachmentKind, MAX_BYTES_SETTING};
use mlc_protocol::subzero::SzRequest;
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_chat::chat::{AWAY_SELECTOR, AttachmentState, CommandStatus, DELIVERY_SELECTOR, EDITING_SELECTOR, Reached, Suggestions};
use mlc_ui_state::{AppStore, BoxFuture, CommandReply, ConnectionState, DataSource, MockOptions, MockSource, PostNotice, SourceEvent};

/// The mock, recording every request (`AgentOn` is forwarded without its delivery).
struct Recorder {
    mock: MockSource,
    seen: Mutex<Vec<Request>>,
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        let request = match request {
            Request::AgentOn { agent, .. } => Request::AgentOn { agent, deliver: None },
            other => other,
        };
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
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

fn setup(cx: &mut TestAppContext, before: impl FnOnce(&MockSource)) -> (Entity<AppStore>, Arc<Recorder>) {
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    before(&mock);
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
    rec.take();
    (store, rec)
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

fn draw(cx: &mut VisualTestContext, view: &Entity<ChatWidget>) {
    let view = view.clone();
    cx.draw(point(px(0.), px(0.)), size(px(900.), px(700.)), move |_, _| gpui::AnyView::from(view).into_any_element());
}

/// `#general` of the seeded "malachite" project (Atlas's room).
fn general(store: &Entity<AppStore>, cx: &mut TestAppContext) -> (CategoryId, Room) {
    store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "malachite").unwrap().id;
        (cat, Room::channel(s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id))
    })
}

fn agent_id(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentId {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).unwrap().id)
}

/// Turn an agent off through the mock directly (not recorded).
fn turn_off(rec: &Recorder, cx: &mut TestAppContext, store: &Entity<AppStore>, id: AgentId) {
    rec.mock.handle(Request::AgentOff { agent: AgentRef::Id { id }, confirm_busy: true }).unwrap();
    pump(cx, store, |s| s.agents[&id].state == AgentState::Stopped);
}

fn type_text(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, text: &str) {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    composer.update(cx, |c, cx| {
        c.set_text(text, cx);
        c.move_cursor_to_end(cx);
    });
}

fn composer_text(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> String {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    composer.read_with(cx, |c, _| c.text().to_string())
}

fn send(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> bool {
    let sent = chat.update(cx, |c, cx| c.send_from_composer(cx));
    cx.run_until_parked();
    sent
}

fn command_status(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> CommandStatus {
    chat.read_with(cx, |c, _| c.command_outcome().expect("a command outcome").status.clone())
}

#[gpui::test]
fn slash_commands_send_their_requests_and_answer_inline(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, |_| {});
    let (cat, room) = general(&store, cx);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();
    rec.take();

    // Typing "/" lists every command; more letters narrow it down.
    type_text(&chat, vcx, "/");
    let n = chat.read_with(vcx, |c, cx| c.suggestions(cx).map(|s| s.len()));
    // Every protocol command plus the composer's own `/compact`.
    assert_eq!(n, Some(mlc_protocol::slash::COMMANDS.len() + 1));
    type_text(&chat, vcx, "/agent o");
    let Some(Suggestions::Slash(items)) = chat.read_with(vcx, |c, cx| c.suggestions(cx)) else { panic!() };
    assert_eq!(items.iter().map(|s| s.command).collect::<Vec<_>>(), ["/agent on", "/agent off"]);
    assert!(chat.update(vcx, |c, cx| c.accept_suggestion(Some(1), cx)));
    assert_eq!(composer_text(&chat, vcx), "/agent off ");
    draw(vcx, &chat);

    // Busy agent: the request asks first; nothing is changed until confirmed.
    type_text(&chat, vcx, "/agent off @bolt");
    assert!(!chat.update(vcx, |c, cx| c.accept_suggestion(None, cx)), "a complete command is sent, not completed");
    assert!(send(&chat, vcx));
    assert_eq!(rec.take(), [Request::AgentOff { agent: AgentRef::Name { category: cat, name: "bolt".into() }, confirm_busy: false }]);
    assert_eq!(composer_text(&chat, vcx), "");
    let CommandStatus::Done(CommandReply::NeedsConfirm { agent, name, .. }) = command_status(&chat, vcx) else { panic!() };
    assert_eq!(name, "@bolt");
    draw(vcx, &chat);
    chat.update(vcx, |c, cx| c.confirm_agent_off(cx));
    vcx.run_until_parked();
    assert_eq!(rec.take(), [Request::AgentOff { agent, confirm_busy: true }]);
    let CommandStatus::Done(CommandReply::Info { title, .. }) = command_status(&chat, vcx) else { panic!() };
    assert!(title.starts_with("@bolt is offline"), "{title}");
    let bolt = agent_id(&store, vcx, "Bolt");
    assert_eq!(store.read_with(vcx, |s, _| s.agents[&bolt].state.clone()), AgentState::Stopped);

    // Status.
    type_text(&chat, vcx, "/agent status");
    assert!(send(&chat, vcx));
    assert_eq!(rec.take(), [Request::AgentStatus { category: Some(cat) }]);
    let CommandStatus::Done(CommandReply::Info { title, lines }) = command_status(&chat, vcx) else { panic!() };
    assert_eq!((title.as_str(), lines.len()), ("Agents: 2 online of 3", 3));

    // Errors are shown inline and the line goes back into the composer.
    type_text(&chat, vcx, "/agent on @nobody");
    assert!(send(&chat, vcx));
    let CommandStatus::Failed(e) = command_status(&chat, vcx) else { panic!() };
    assert!(e.contains("no agent named @nobody"), "{e}");
    assert_eq!(composer_text(&chat, vcx), "/agent on @nobody");
    assert!(store.read_with(vcx, |s, _| s.last_error.is_none()));
    rec.take();

    // A malformed command is not sent at all.
    type_text(&chat, vcx, "/agent on");
    assert!(!send(&chat, vcx));
    assert!(matches!(command_status(&chat, vcx), CommandStatus::Failed(_)));
    assert_eq!(composer_text(&chat, vcx), "/agent on");
    assert!(rec.take().is_empty());

    // Schedules go to sub-zero.
    type_text(&chat, vcx, "/schedule list");
    assert!(send(&chat, vcx));
    assert_eq!(rec.take(), [Request::Subzero { request: SzRequest::ScheduleList }]);
    draw(vcx, &chat);
}

#[gpui::test]
fn mention_autocomplete_lists_online_agents_first(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, |_| {});
    let (_, room) = general(&store, cx);
    let quill = agent_id(&store, cx, "Quill");
    turn_off(&rec, cx, &store, quill);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();

    type_text(&chat, vcx, "hey @");
    let Some(Suggestions::Mention { start, items, .. }) = chat.read_with(vcx, |c, cx| c.suggestions(cx)) else { panic!() };
    assert_eq!(start, 4);
    let handles: Vec<&str> = items.iter().map(|c| c.handle.as_str()).collect();
    assert_eq!(handles, ["chordinator", "bolt", "atlas", "quill"], "the Chordinator, online (busy first), then offline");
    assert!(items[0].builtin && items[3].lifecycle == Lifecycle::Offline);
    draw(vcx, &chat);

    // Keys: down moves the highlight, tab accepts, escape hides.
    let composer = chat.read_with(vcx, |c, _| c.composer().clone());
    vcx.update(|window, cx| { let fh = composer.read(cx).focus_handle(cx); window.focus(&fh, cx) });
    draw(vcx, &chat);
    vcx.simulate_keystrokes("down");
    assert_eq!(chat.read_with(vcx, |c, cx| c.selected_suggestion(cx)), 1);
    vcx.simulate_keystrokes("tab");
    assert_eq!(composer_text(&chat, vcx), "hey @bolt ");
    assert_eq!(composer.read_with(vcx, |c, _| c.cursor_offset()), "hey @bolt ".len());
    assert!(chat.read_with(vcx, |c, cx| c.suggestions(cx).is_none()));

    vcx.simulate_input("@q");
    let Some(Suggestions::Mention { items, .. }) = chat.read_with(vcx, |c, cx| c.suggestions(cx)) else { panic!() };
    assert_eq!(items.iter().map(|c| c.handle.as_str()).collect::<Vec<_>>(), ["quill"]);
    vcx.simulate_keystrokes("escape");
    assert!(chat.read_with(vcx, |c, cx| c.suggestions(cx).is_none()));
    assert_eq!(composer_text(&chat, vcx), "hey @bolt @q");

    // Enter on a command typed in full sends it instead of completing it.
    rec.take();
    type_text(&chat, vcx, "/agent status");
    assert!(chat.read_with(vcx, |c, cx| c.suggestions(cx).is_some()));
    vcx.simulate_keystrokes("enter");
    assert_eq!(rec.take(), [Request::AgentStatus { category: Some(store.read_with(vcx, |s, _| s.category_of_room(room).unwrap())) }]);
    assert_eq!(composer_text(&chat, vcx), "");
}

#[gpui::test]
fn offline_mentions_offer_bring_online(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, |_| {});
    let (cat, room) = general(&store, cx);
    let atlas = agent_id(&store, cx, "Atlas");
    turn_off(&rec, cx, &store, atlas);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();

    type_text(&chat, vcx, "@atlas @nobody please look");
    assert!(send(&chat, vcx));
    let sent = rec.take();
    assert!(sent.contains(&Request::PostMessage { room, text: "@atlas @nobody please look".into(), attachments: vec![] }), "{sent:?}");
    let notices = chat.read_with(vcx, |c, _| c.notices().to_vec());
    assert_eq!(notices.len(), 2);
    let PostNotice::BringOnline { agent, message, .. } = notices[0].notice.clone() else { panic!("{notices:?}") };
    assert_eq!(agent, atlas);
    assert!(matches!(&notices[1].notice, PostNotice::Unknown { error, .. } if error.contains("@nobody")));
    // The message is kept.
    assert!(store.read_with(vcx, |s, _| s.messages(room).iter().any(|m| m.id == message)));
    draw(vcx, &chat);

    chat.update(vcx, |c, cx| c.bring_online(0, cx));
    vcx.run_until_parked();
    assert_eq!(rec.take(), [Request::AgentOn { agent: AgentRef::Id { id: atlas }, deliver: Some(message) }]);
    assert_eq!(store.read_with(vcx, |s, _| s.agents[&atlas].state.clone()), AgentState::Idle);
    let left = chat.read_with(vcx, |c, _| c.notices().to_vec());
    assert_eq!(left.len(), 1, "the unknown name stays: {left:?}");
    draw(vcx, &chat);
    let _ = cat;
}

#[gpui::test]
fn attachments_from_picker_and_paste_respect_the_size_limit(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, |m| {
        m.handle(Request::SetSetting { key: MAX_BYTES_SETTING.into(), value: serde_json::json!(32) }).unwrap();
    });
    let (cat, room) = general(&store, cx);
    let atlas = agent_id(&store, cx, "Atlas");
    turn_off(&rec, cx, &store, atlas);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();
    rec.take();

    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("notes.md");
    let big = dir.path().join("big.log");
    std::fs::write(&small, "# notes\n").unwrap();
    std::fs::write(&big, "x".repeat(40)).unwrap();

    // The picker.
    chat.update(vcx, |c, cx| c.pick_files(cx));
    vcx.run_until_parked();
    assert!(vcx.did_prompt_for_paths());
    let picked = vec![small.clone(), big.clone()];
    vcx.simulate_path_prompt_response(move |_| Some(picked));
    vcx.run_until_parked();
    let pending = chat.read_with(vcx, |c, _| c.pending_attachments().to_vec());
    assert_eq!(pending.len(), 2);
    let AttachmentState::Ready(notes) = &pending[0].state else { panic!("{pending:?}") };
    assert_eq!((notes.name.as_str(), notes.kind, notes.language.as_deref()), ("notes.md", AttachmentKind::Text, Some("markdown")));
    assert_eq!(
        pending[1].state,
        AttachmentState::Failed("big.log is 40 B; attachments can be at most 32 B (setting `attachments.max_bytes`)".into()),
        "refused before uploading"
    );
    assert_eq!(rec.take(), [Request::AddAttachment { category: cat, source: attachment::AttachmentSource::Path { path: small.clone() } }]);
    draw(vcx, &chat);

    // A failed one blocks sending until removed.
    assert!(!send(&chat, vcx));
    assert!(chat.read_with(vcx, |c, _| c.error().is_some_and(|e| e.contains("failed"))));
    let key = pending[1].key;
    chat.update(vcx, |c, cx| c.remove_attachment(key, cx));

    // Pasting an image attaches it; pasting text still types it.
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    vcx.write_to_clipboard(ClipboardItem::new_image(&Image::from_bytes(ImageFormat::PNG, png.clone())));
    let composer = chat.read_with(vcx, |c, _| c.composer().clone());
    vcx.update(|window, cx| { let fh = composer.read(cx).focus_handle(cx); window.focus(&fh, cx) });
    draw(vcx, &chat);
    vcx.dispatch_action(mlc_ui_kit::input::Paste);
    vcx.run_until_parked();
    let pending = chat.read_with(vcx, |c, _| c.pending_attachments().to_vec());
    let AttachmentState::Ready(image) = &pending[1].state else { panic!("{pending:?}") };
    assert_eq!((image.name.as_str(), image.kind, image.size), ("pasted.png", AttachmentKind::Image, png.len() as u64));
    assert_eq!(composer_text(&chat, vcx), "");
    vcx.write_to_clipboard(ClipboardItem::new_string("see these".into()));
    vcx.dispatch_action(mlc_ui_kit::input::Paste);
    assert_eq!(composer_text(&chat, vcx), "see these");
    assert_eq!(chat.read_with(vcx, |c, _| c.pending_attachments().len()), 2);
    rec.take();

    // Sending carries the ready attachments; the message shows them as parts.
    assert!(send(&chat, vcx));
    let ids = vec![notes.id.clone(), image.id.clone()];
    assert_eq!(rec.take().into_iter().filter(|r| matches!(r, Request::PostMessage { .. })).collect::<Vec<_>>(), [Request::PostMessage {
        room,
        text: "see these".into(),
        attachments: ids
    }]);
    assert!(chat.read_with(vcx, |c, _| c.pending_attachments().is_empty()));
    let last = store.read_with(vcx, |s, _| s.messages(room).last().cloned().unwrap());
    assert_eq!(last.parts.iter().filter(|p| matches!(p, Part::Attachment { .. })).count(), 2);
    draw(vcx, &chat);
}

/// Pastes too big to send inline are staged as a file, but keep their own name.
#[gpui::test]
fn large_pastes_keep_their_name(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, |_| {});
    let (cat, room) = general(&store, cx);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();
    rec.take();

    let data = vec![7u8; mlc_ui_chat::chat::PASTE_INLINE_MAX + 16];
    chat.update(vcx, |c, cx| c.attach_bytes("pasted.png".into(), data.clone(), cx));
    vcx.run_until_parked();
    let pending = chat.read_with(vcx, |c, _| c.pending_attachments().to_vec());
    let AttachmentState::Ready(a) = &pending[0].state else { panic!("{pending:?}") };
    assert_eq!((pending[0].name.as_str(), a.name.as_str(), a.size), ("pasted.png", "pasted.png", data.len() as u64));
    // It went as a file (not inline bytes), and the staging folder is gone.
    let sent = rec.take();
    let [Request::AddAttachment { category, source: attachment::AttachmentSource::Path { path } }] = &sent[..] else { panic!("{sent:?}") };
    assert_eq!((*category, path.file_name().and_then(|n| n.to_str())), (cat, Some("pasted.png")));
    assert!(!path.exists() && !path.parent().unwrap().exists(), "staging removed: {}", path.display());
}

/// The pencil on the last message changes it: its text takes the draft's place once, and what is sent replaces it.
#[gpui::test]
fn the_pencil_edits_the_last_message(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, |_| {});
    let (_, room) = general(&store, cx);
    let atlas = agent_id(&store, cx, "Atlas");
    turn_off(&rec, cx, &store, atlas);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();
    let texts = |vcx: &mut VisualTestContext| store.read_with(vcx, |s, _| s.messages(room).iter().map(Message::text).collect::<Vec<_>>());
    let last = |vcx: &mut VisualTestContext| store.read_with(vcx, |s, _| s.messages(room).last().unwrap().id);

    type_text(&chat, vcx, "fix the lgin");
    assert!(send(&chat, vcx));
    let first = last(vcx);
    let before = texts(vcx);

    // Pressed twice: the text is there once.
    type_text(&chat, vcx, "a draft");
    for _ in 0..2 {
        chat.update(vcx, |c, cx| c.reuse_message(room, first, cx));
    }
    assert_eq!(composer_text(&chat, vcx), "fix the lgin");
    assert_eq!(chat.read_with(vcx, |c, _| c.editing()), Some(first));
    draw(vcx, &chat);
    assert!(vcx.debug_bounds(EDITING_SELECTOR).is_some());

    // Cancel: the draft comes back and nothing was sent.
    chat.update(vcx, |c, cx| assert!(c.cancel_edit(cx)));
    assert_eq!(composer_text(&chat, vcx), "a draft");
    assert_eq!(texts(vcx), before);

    // Send the change: one message, the new one, and the draft again.
    chat.update(vcx, |c, cx| c.reuse_message(room, first, cx));
    type_text(&chat, vcx, "fix the login");
    rec.take();
    assert!(send(&chat, vcx));
    assert!(rec.take().contains(&Request::DeleteMessage { id: first }));
    let mut after = before.clone();
    *after.last_mut().unwrap() = "fix the login".into();
    assert_eq!(texts(vcx), after);
    assert_eq!(composer_text(&chat, vcx), "a draft");
    assert_eq!(chat.read_with(vcx, |c, _| c.editing()), None);

    // Another message came after it: the pencil copies the text, and only once.
    let second = last(vcx);
    type_text(&chat, vcx, "and the tests");
    assert!(send(&chat, vcx));
    type_text(&chat, vcx, "again:");
    for _ in 0..2 {
        chat.update(vcx, |c, cx| c.reuse_message(room, second, cx));
    }
    assert_eq!(composer_text(&chat, vcx), "again:\n\nfix the login");
    assert_eq!(chat.read_with(vcx, |c, _| c.editing()), None);
}

/// Going to another room ends the edit; the draft from before stays with the room.
#[gpui::test]
fn an_edit_stays_in_its_room(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, |_| {});
    let (cat, room) = general(&store, cx);
    let atlas = agent_id(&store, cx, "Atlas");
    turn_off(&rec, cx, &store, atlas);
    let sibling = store.read_with(cx, |s, _| s.channels_of(cat).iter().map(|c| Room::channel(c.id)).find(|r| *r != room).unwrap());
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();
    type_text(&chat, vcx, "hello");
    assert!(send(&chat, vcx));
    let id = store.read_with(vcx, |s, _| s.messages(room).last().unwrap().id);
    type_text(&chat, vcx, "a draft");
    chat.update(vcx, |c, cx| c.reuse_message(room, id, cx));
    chat.update(vcx, |c, cx| c.set_pinned_room(Some(sibling), cx));
    vcx.run_until_parked();
    assert_eq!((composer_text(&chat, vcx).as_str(), chat.read_with(vcx, |c, _| c.editing())), ("", None));
    chat.update(vcx, |c, cx| c.set_pinned_room(Some(room), cx));
    vcx.run_until_parked();
    assert_eq!(composer_text(&chat, vcx), "a draft");
}

/// Under a message: whom it went to and how far they are. Above the box: who waits for the owner in another room.
#[gpui::test]
fn a_message_says_whom_it_reached_and_a_room_says_who_waits_elsewhere(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, |_| {});
    let (cat, room) = general(&store, cx);
    let atlas = agent_id(&store, cx, "Atlas");
    turn_off(&rec, cx, &store, atlas);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();
    type_text(&chat, vcx, "@atlas please look");
    assert!(send(&chat, vcx));
    let id = store.read_with(vcx, |s, _| s.messages(room).last().unwrap().id);
    let reached = |vcx: &mut VisualTestContext| vcx.update(|_, cx| chat.read(cx).message_recipients(id, cx).into_iter().map(|r| (r.name, r.reached)).collect::<Vec<_>>());
    assert_eq!(reached(vcx), [("@atlas".to_string(), Reached::Offline)]);
    draw(vcx, &chat);
    assert!(vcx.debug_bounds(DELIVERY_SELECTOR).is_some());

    // Another agent of the project asks for something in its own room.
    let other = store.read_with(vcx, |s, _| s.agents.values().find(|a| a.category == cat && a.room != room).cloned().expect("an agent elsewhere"));
    let before = vcx.update(|_, cx| chat.read(cx).waiting_elsewhere(cx).len());
    let request = PermissionRequest {
        id: PermissionId::new(),
        agent: other.id,
        category: cat,
        subject: PermissionSubject::Tool { name: "WebFetch".into(), input: serde_json::json!({"url": "https://example.com"}) },
        reason: String::new(),
        signature: "WebFetch".into(),
        resolution: PermissionResolution::Pending,
        created_ms: 1,
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    };
    rec.mock.emit(Event::PermissionRequested(request.clone()));
    vcx.run_until_parked();
    let waits = vcx.update(|_, cx| chat.read(cx).waiting_elsewhere(cx));
    assert!(waits.iter().any(|w| w.room == other.room) && waits.len() <= before + 1, "{waits:?}");
    draw(vcx, &chat);
    assert!(vcx.debug_bounds(AWAY_SELECTOR).is_some());

    // In the agent's own room its card says it.
    chat.update(vcx, |c, cx| c.set_pinned_room(Some(other.room), cx));
    vcx.run_until_parked();
    assert!(!vcx.update(|_, cx| chat.read(cx).waiting_elsewhere(cx)).iter().any(|w| w.room == other.room));
    chat.update(vcx, |c, cx| c.set_pinned_room(Some(room), cx));
    rec.mock.emit(Event::PermissionResolved(PermissionRequest { resolution: PermissionResolution::Allowed { scope: PermissionScope::Once }, ..request }));
    vcx.run_until_parked();
    assert_eq!(vcx.update(|_, cx| chat.read(cx).waiting_elsewhere(cx).len()), before);
}

/// What the composer says about a room stays with that room; chips stay
/// within their project.
#[gpui::test]
fn composer_assist_belongs_to_the_room(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, |_| {});
    let (cat, room) = general(&store, cx);
    let atlas = agent_id(&store, cx, "Atlas");
    turn_off(&rec, cx, &store, atlas);
    let (sibling, elsewhere) = store.read_with(cx, |s, _| {
        let sibling = s.channels_of(cat).iter().find(|c| Room::channel(c.id) != room).map(|c| Room::channel(c.id)).unwrap();
        let other = s.categories.iter().find(|c| c.id != cat && !s.channels_of(c.id).is_empty()).unwrap().id;
        (sibling, Room::channel(s.channels_of(other)[0].id))
    });
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();

    // A "Bring online" notice and a command answer in #general, and a chip.
    type_text(&chat, vcx, "@atlas look");
    assert!(send(&chat, vcx));
    assert_eq!(chat.read_with(vcx, |c, _| c.notices().len()), 1);
    type_text(&chat, vcx, "/agent status");
    assert!(send(&chat, vcx));
    assert!(chat.read_with(vcx, |c, _| c.command_outcome().is_some()));
    chat.update(vcx, |c, cx| c.attach_bytes("notes.txt".into(), b"hello".to_vec(), cx));
    vcx.run_until_parked();
    assert!(matches!(chat.read_with(vcx, |c, _| c.pending_attachments()[0].state.clone()), AttachmentState::Ready(_)));

    // Another room of the same project: notices and answers go, the chip stays.
    chat.update(vcx, |c, cx| c.set_pinned_room(Some(sibling), cx));
    vcx.run_until_parked();
    chat.read_with(vcx, |c, _| {
        assert!(c.notices().is_empty() && c.command_outcome().is_none());
        assert_eq!(c.pending_attachments().len(), 1);
    });
    draw(vcx, &chat);

    // A room of another project: the chip goes too (it was attached in the first one).
    chat.update(vcx, |c, cx| c.set_pinned_room(Some(elsewhere), cx));
    vcx.run_until_parked();
    assert!(chat.read_with(vcx, |c, _| c.pending_attachments().is_empty()));
    draw(vcx, &chat);
}
