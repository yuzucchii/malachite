//! Chat widget behaviour on gpui's TestAppContext, past the first port:
//!
//! * a ready image chip shows its thumbnail (decoded here), released when
//!   the chip goes (removed or sent), also when the widget went before the
//!   post answered;
//! * the prompt library never writes before the settings were read: a failed
//!   read keeps the edits and merges them into the stored list later;
//! * a refused model change leaves the agent's account untouched;
//! * the channel topic and the agent's branch are always visible;
//! * delivery routes survive `save_state`;
//! * a restored pin to a deleted room says so (composer disabled);
//! * next steps of a delivered reply whose room isn't loaded never come from
//!   this room's own last message;
//! * Escape in the Trajectory tab returns to the chat (a list closes first).
//!
//! The seeded MockSource sits behind a recorder. No agent runs a turn:
//! messages only go to rooms without an online agent.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    AnyView, AppContext as _, Context, Entity, Focusable as _, IntoElement, Modifiers, Render, TestAppContext, VisualTestContext, Window, div,
    prelude::*, px, size,
};
use mlc_protocol::mention::PostResult;
use mlc_protocol::routing::RouteOutcome;
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_chat::chat::{AttachmentState, ChatTab, ROOM_INFO_SELECTOR, Suggestions, THUMBNAIL_SELECTOR, UNPIN_SELECTOR};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, ModelAccount, QueueMode, SourceEvent};
use mlc_ui_workspace::Widget as _;
use serde_json::json;

/// The mock, recording every request, with failures on demand.
struct Recorder {
    mock: MockSource,
    seen: Mutex<Vec<Request>>,
    /// `GetSetting` of these keys fails this many more times.
    failing_reads: Mutex<HashMap<String, usize>>,
    /// `SetSetting` of these keys fails.
    failing_writes: Mutex<HashSet<String>>,
    /// Answer `UpdateAgent` like a daemon that doesn't know it.
    no_update: AtomicBool,
    /// `PostMessage` into these rooms (of these projects) is answered here,
    /// without the mock: no agent turn runs on its threads.
    unrouted: Mutex<HashMap<Room, CategoryId>>,
    /// While set, the next `PostMessage` waits for it and then fails.
    hold: Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        if matches!(request, Request::PostMessage { .. })
            && let Some(rx) = self.hold.lock().unwrap().take()
        {
            return Box::pin(async move {
                let _ = rx.await;
                Err("Internal: the daemon went away".to_string())
            });
        }
        match &request {
            Request::GetSetting { key } => {
                if let Some(n) = self.failing_reads.lock().unwrap().get_mut(key).filter(|n| **n > 0) {
                    *n -= 1;
                    return Box::pin(async { Err("Internal: the daemon went away".to_string()) });
                }
            }
            Request::SetSetting { key, .. } if self.failing_writes.lock().unwrap().contains(key) => {
                return Box::pin(async { Err("Internal: disk full".to_string()) });
            }
            Request::UpdateAgent { .. } if self.no_update.load(Ordering::SeqCst) => {
                return Box::pin(async { Err("unsupported request: update_agent".to_string()) });
            }
            Request::PostMessage { room, text, .. } if self.unrouted.lock().unwrap().contains_key(room) => {
                let category = self.unrouted.lock().unwrap()[room];
                let message = Message {
                    id: MessageId::new(),
                    category,
                    room: *room,
                    author: Author::Human,
                    created_ms: now_ms(),
                    parts: vec![Part::Text { text: text.clone() }],
                    status: MessageStatus::Complete,
                    place: Default::default(),
                };
                let posted = PostResult { message, mentions: Vec::new(), route: RouteOutcome::Chat };
                return Box::pin(async move { Ok(Response::Posted(posted)) });
            }
            _ => {}
        }
        self.mock.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "recorder" }
}

impl Recorder {
    fn take(&self) -> Vec<Request> { std::mem::take(&mut *self.seen.lock().unwrap()) }
}

/// Values written to setting `key` in `requests`.
fn settings(requests: &[Request], key: &str) -> Vec<serde_json::Value> {
    requests
        .iter()
        .filter_map(|r| match r {
            Request::SetSetting { key: k, value } if k == key => Some(value.clone()),
            _ => None,
        })
        .collect()
}

fn posts(requests: &[Request]) -> Vec<(Room, String)> {
    requests
        .iter()
        .filter_map(|r| match r {
            Request::PostMessage { room, text, .. } => Some((*room, text.clone())),
            _ => None,
        })
        .collect()
}

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-fixes-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

fn setup(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Recorder>) {
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let rec = Arc::new(Recorder {
        mock,
        seen: Mutex::new(Vec::new()),
        failing_reads: Mutex::new(HashMap::new()),
        failing_writes: Mutex::new(HashSet::new()),
        no_update: AtomicBool::new(false),
        unrouted: Mutex::new(HashMap::new()),
        hold: Mutex::new(None),
    });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(rec.clone(), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump(cx, &store, |s| !s.categories.is_empty() && s.agents.len() >= 4 && !s.models.is_empty());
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
    panic!("store never reached the expected state");
}

fn malachite(store: &Entity<AppStore>, cx: &mut TestAppContext) -> CategoryId {
    store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "malachite").unwrap().id)
}

/// A channel of "malachite" by name.
fn channel(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> Channel {
    let cat = malachite(store, cx);
    store.read_with(cx, |s, _| s.channels_of(cat).iter().find(|c| c.name == name).unwrap().clone())
}

/// A new agent-less text channel of "malachite".
fn new_channel(store: &Entity<AppStore>, rec: &Recorder, cx: &mut TestAppContext, name: &str, topic: Option<&str>) -> Room {
    let cat = malachite(store, cx);
    let Ok(Response::Channel(ch)) =
        rec.mock.handle(Request::CreateChannel { category: cat, name: name.into(), kind: ChannelKind::Text, topic: topic.map(Into::into) })
    else {
        panic!("no channel")
    };
    pump(cx, store, |s| s.channel(ch.id).is_some());
    rec.take();
    Room::channel(ch.id)
}

fn agent(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentInfo {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).unwrap().clone())
}

/// A chat built by `build` as the root of a window big enough for the popovers.
fn window(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Window, &mut Context<ChatWidget>) -> ChatWidget + 'static,
) -> (Entity<ChatWidget>, &mut VisualTestContext) {
    let (chat, vcx) = cx.add_window_view(build);
    vcx.simulate_resize(size(px(1100.), px(900.)));
    vcx.run_until_parked();
    (chat, vcx)
}

fn open(cx: &mut TestAppContext, room: Room) -> (Entity<ChatWidget>, &mut VisualTestContext) {
    let (chat, vcx) = window(cx, move |window, cx| ChatWidget::for_room(room, window, cx));
    focus_composer(&chat, vcx);
    (chat, vcx)
}

fn focus_composer(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    cx.update(|window, cx| {
        let fh = composer.read(cx).focus_handle(cx);
        window.focus(&fh, cx)
    });
    cx.run_until_parked();
}

fn composer_focused(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> bool {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    cx.update(|window, cx| composer.read(cx).focus_handle(cx).is_focused(window))
}

fn type_text(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, text: &str) {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    composer.update(cx, |c, cx| {
        c.set_text(text, cx);
        c.move_cursor_to_end(cx);
    });
    cx.run_until_parked();
}

fn send(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> bool {
    let sent = chat.update(cx, |c, cx| c.send_from_composer(cx));
    cx.run_until_parked();
    sent
}

/// Let the window draw a frame, so its debug bounds are current.
fn refresh(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn shown(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    refresh(cx);
    cx.debug_bounds(selector).is_some()
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    refresh(cx);
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
}

/// What the `/` prompt list offers first (next steps, then saved prompts).
fn prompt_items(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> Vec<mlc_ui_chat::chat::PromptChoice> {
    type_text(chat, cx, "x /");
    let Some(Suggestions::Prompt { items, .. }) = chat.read_with(cx, |c, cx| c.suggestions(cx)) else { panic!("no prompts") };
    type_text(chat, cx, "");
    items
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

/// A ready image chip (pasted or picked) shows a 66 px thumbnail decoded on
/// this machine; other chips keep their glyph. Removing or sending the chip
/// releases the image.
#[gpui::test]
fn image_chips_show_thumbnails_released_with_the_chip(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let room = new_channel(&store, &rec, cx, "files", None);
    let (chat, vcx) = open(cx, room);

    chat.update(vcx, |c, cx| {
        c.attach_bytes("shot.png".into(), png(32, 16, [255, 0, 0, 255]), cx);
        c.attach_bytes("notes.txt".into(), b"hello".to_vec(), cx);
        c.attach_bytes("broken.png".into(), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec(), cx);
    });
    vcx.run_until_parked();
    let pending = chat.read_with(vcx, |c, _| c.pending_attachments().to_vec());
    assert!(pending.iter().all(|p| matches!(p.state, AttachmentState::Ready(_))), "{pending:?}");
    assert!(pending.iter().all(|p| p.local.is_none()), "local content is dropped once decoded (or not an image)");
    let image = pending[0].thumbnail.clone().expect("the PNG has a thumbnail");
    assert_eq!((image.size(0).width.0, image.size(0).height.0), (32, 16));
    assert!(pending[1].thumbnail.is_none() && pending[2].thumbnail.is_none(), "text and undecodable chips keep their glyph");
    let keys: Vec<u64> = pending.iter().map(|p| p.key).collect();
    drop(pending);
    refresh(vcx);
    let thumb = vcx.debug_bounds(THUMBNAIL_SELECTOR).expect("the thumbnail is drawn");
    assert_eq!((thumb.size.width, thumb.size.height), (px(66.), px(66.)));

    // Removing the chip releases its image.
    chat.update(vcx, |c, cx| c.remove_attachment(keys[0], cx));
    refresh(vcx);
    refresh(vcx);
    assert!(!shown(vcx, THUMBNAIL_SELECTOR));
    assert_eq!(Arc::strong_count(&image), 1, "nothing holds the removed chip's image");

    // A picked file: decoded from its path; sending releases it.
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("chat-fixes-thumbnails");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("picked.png");
    std::fs::write(&path, png(8, 8, [0, 0, 255, 255])).unwrap();
    chat.update(vcx, |c, cx| {
        c.remove_attachment(keys[1], cx);
        c.remove_attachment(keys[2], cx);
        c.attach_paths(vec![path], cx);
    });
    vcx.run_until_parked();
    let image = chat.read_with(vcx, |c, _| c.pending_attachments()[0].thumbnail.clone()).expect("the picked PNG has a thumbnail");
    assert!(shown(vcx, THUMBNAIL_SELECTOR));
    rec.take();
    type_text(&chat, vcx, "the screenshot");
    assert!(send(&chat, vcx));
    assert_eq!(posts(&rec.take()), [(room, "the screenshot".to_string())]);
    assert!(chat.read_with(vcx, |c, _| c.pending_attachments().is_empty()));
    refresh(vcx);
    refresh(vcx);
    assert_eq!(Arc::strong_count(&image), 1, "a sent chip's image is released");
}

/// A window slot the chat can leave (the dock dropping a hidden tab) while
/// the window, and its sprite atlas, stay.
struct Slot {
    chat: Option<Entity<ChatWidget>>,
}

impl Render for Slot {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement { div().size_full().flex().children(self.chat.clone()) }
}

/// A chip sent while the post is on its way leaves the composer; when the
/// widget goes before the answer, its painted thumbnail still leaves the
/// window's sprite atlas.
#[gpui::test]
fn sent_thumbnails_are_released_when_the_widget_goes_first(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let room = new_channel(&store, &rec, cx, "files", None);
    let (slot, vcx) = cx.add_window_view(|window, cx| Slot { chat: Some(cx.new(|cx| ChatWidget::for_room(room, window, cx))) });
    vcx.simulate_resize(size(px(1100.), px(900.)));
    vcx.run_until_parked();
    let chat = slot.read_with(vcx, |s, _| s.chat.clone().unwrap());

    chat.update(vcx, |c, cx| c.attach_bytes("shot.png".into(), png(24, 24, [0, 160, 0, 255]), cx));
    vcx.run_until_parked();
    let image = chat.read_with(vcx, |c, _| c.pending_attachments()[0].thumbnail.clone()).expect("the PNG has a thumbnail");
    refresh(vcx);
    assert!(vcx.update(|window, _| window.has_image_atlas_entry(&image)), "the thumbnail was painted");

    // Sent: the post waits; the widget goes meanwhile.
    let (release, held) = futures::channel::oneshot::channel();
    *rec.hold.lock().unwrap() = Some(held);
    type_text(&chat, vcx, "the screenshot");
    assert!(send(&chat, vcx));
    assert!(chat.read_with(vcx, |c, _| c.pending_attachments().is_empty()));
    let weak = chat.downgrade();
    drop(chat);
    slot.update(vcx, |s, cx| {
        s.chat = None;
        cx.notify();
    });
    refresh(vcx);
    assert!(weak.upgrade().is_none(), "the widget is gone");

    // The post answers: nothing shows the chip any more, its image goes.
    release.send(()).unwrap();
    vcx.run_until_parked();
    refresh(vcx);
    refresh(vcx);
    assert!(!vcx.update(|window, _| window.has_image_atlas_entry(&image)), "the sent chip's thumbnail left the atlas");
    assert_eq!(Arc::strong_count(&image), 1);
}

/// A failed read of the library keeps the edits in memory and writes
/// nothing; the next read (another chat widget) merges them into the stored
/// list. A failed write is shown above the composer.
#[gpui::test]
fn prompt_library_never_overwrites_an_unread_list(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    rec.mock.handle(Request::SetSetting { key: "ui.saved_prompts".into(), value: json!(["Stored A", "Stored B"]) }).unwrap();
    rec.failing_reads.lock().unwrap().insert("ui.saved_prompts".into(), 2);
    let general = Room::channel(channel(&store, cx, "general").id);
    let sibling = Room::channel(channel(&store, cx, "parser-rewrite").id);
    let (chat, vcx) = open(cx, general);
    assert!(!prompt_items(&chat, vcx).iter().any(|i| i.saved), "the stored list wasn't read");

    // Saved while unread: shown, not written (the retried read fails too).
    type_text(&chat, vcx, "Mine");
    click(vcx, "prompt-button");
    rec.take();
    click(vcx, "save-prompt");
    let seen = rec.take();
    assert!(seen.iter().any(|r| matches!(r, Request::GetSetting { key } if key == "ui.saved_prompts")), "the edit retries the read");
    assert!(settings(&seen, "ui.saved_prompts").is_empty(), "nothing written before a read: {seen:?}");
    assert!(shown(vcx, "unsave-0"));
    assert_eq!(rec.mock.handle(Request::GetSetting { key: "ui.saved_prompts".into() }).unwrap(), Response::Setting(Some(json!(["Stored A", "Stored B"]))));

    // The next widget reads it: the edit is merged into the stored list.
    let other = vcx.update(|window, cx| cx.new(|cx| ChatWidget::for_room(sibling, window, cx)));
    vcx.run_until_parked();
    let seen = rec.take();
    assert_eq!(settings(&seen, "ui.saved_prompts"), [json!(["Mine", "Stored A", "Stored B"])]);
    assert!(settings(&seen, "ui.show_next_steps").is_empty(), "unchanged settings aren't written");
    let saved: Vec<String> = prompt_items(&other, vcx).into_iter().filter(|i| i.saved).map(|i| i.text.to_string()).collect();
    assert_eq!(saved, ["Mine", "Stored A", "Stored B"]);

    // Once read, edits are written; a failed write says so.
    rec.failing_writes.lock().unwrap().insert("ui.saved_prompts".into());
    type_text(&chat, vcx, "");
    focus_composer(&chat, vcx);
    if !chat.read_with(vcx, |c, _| c.is_prompt_library_open()) {
        click(vcx, "prompt-button");
    }
    click(vcx, "unsave-0");
    let error = chat.read_with(vcx, |c, _| c.error().map(str::to_string)).unwrap_or_default();
    assert!(error.starts_with("Couldn't save the prompt library"), "{error:?}");
    assert_eq!(settings(&rec.take(), "ui.saved_prompts"), [json!(["Stored A", "Stored B"])]);
}

/// ⌘1 / ⌘2 pick favorites: the account follows an accepted change only; a
/// refused one (and the try after it) leaves the agent's account as it was.
#[gpui::test]
fn refused_model_change_keeps_the_account(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let general = Room::channel(channel(&store, cx, "general").id);
    let atlas = agent(&store, cx, "Atlas");
    let (m0, m1) = store.read_with(cx, |s, _| {
        let m0 = s.models.iter().find(|m| m.id != atlas.spec.model).unwrap().clone();
        let m1 = s.models.iter().find(|m| m.id != atlas.spec.model && m.provider != m0.provider).unwrap().clone();
        (m0, m1)
    });
    store.update(cx, |s, cx| {
        s.toggle_favorite_model(&m0.id, cx);
        s.toggle_favorite_model(&m1.id, cx);
        s.set_model_accounts(
            vec![
                ModelAccount { id: 10, provider: m0.provider.clone(), label: "Work".into() },
                ModelAccount { id: 11, provider: m1.provider.clone(), label: "Home".into() },
            ],
            cx,
        );
    });
    let (chat, vcx) = open(cx, general);
    let account = |vcx: &mut VisualTestContext| store.read_with(vcx, |s, _| s.prefs.agent_accounts.get(&atlas.id).copied());
    assert_eq!(account(vcx), None);

    vcx.simulate_keystrokes("secondary-1");
    vcx.run_until_parked();
    assert_eq!(store.read_with(vcx, |s, _| s.agents[&atlas.id].spec.model.clone()), m0.id);
    assert_eq!(account(vcx), Some(10), "an accepted change runs on the model's account");

    rec.no_update.store(true, Ordering::SeqCst);
    focus_composer(&chat, vcx);
    vcx.simulate_keystrokes("secondary-2");
    vcx.run_until_parked();
    assert_eq!(chat.read_with(vcx, |c, _| c.error().map(str::to_string)).as_deref(), Some("Changing the model isn't available yet"));
    assert_eq!(account(vcx), Some(10), "the refused change didn't touch the account");
    rec.take();
    vcx.simulate_keystrokes("secondary-2");
    vcx.run_until_parked();
    assert!(!rec.take().iter().any(|r| matches!(r, Request::UpdateAgent { .. })));
    assert_eq!(account(vcx), Some(10), "nor did the change known to be unavailable");
    assert_eq!(store.read_with(vcx, |s, _| s.agents[&atlas.id].spec.model.clone()), m0.id);
}

/// The chat with its tab-strip toolbar, as the dock shows them.
struct Host {
    toolbar: AnyView,
    chat: Entity<ChatWidget>,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_none().h(px(40.)).flex().justify_end().child(self.toolbar.clone()))
            .child(div().flex_1().min_h_0().flex().child(self.chat.clone()))
    }
}

/// The channel's topic and the room agent's branch are always there: the
/// topic as a caption in the toolbar (both in its tooltip), the branch in the
/// model button's tooltip, the topic under an empty transcript.
#[gpui::test]
fn topic_and_branch_are_always_visible(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let general = channel(&store, cx, "general");
    let atlas = agent(&store, cx, "Atlas");
    rec.mock.emit(Event::ChannelUpserted(Channel { topic: Some("Ship the parser".into()), ..general.clone() }));
    pump(cx, &store, |s| s.channel(general.id).is_some_and(|c| c.topic.is_some()));
    let room = Room::channel(general.id);
    let (host, vcx) = cx.add_window_view(|window, cx| {
        let chat = cx.new(|cx| ChatWidget::for_room(room, window, cx));
        Host { toolbar: chat.read(cx).toolbar().expect("a toolbar"), chat }
    });
    vcx.simulate_resize(size(px(1100.), px(900.)));
    vcx.run_until_parked();
    let chat = host.read_with(vcx, |h, _| h.chat.clone());
    let branch = format!("Atlas on branch {}", atlas.branch);
    assert!(!atlas.branch.is_empty());
    assert_eq!(chat.read_with(vcx, |c, cx| c.room_info(cx)), (Some("Ship the parser".to_string()), Some(branch.clone())));
    refresh(vcx);
    let info = vcx.debug_bounds(ROOM_INFO_SELECTOR).expect("the room info is drawn");
    assert!(info.size.width > px(60.), "the topic is a caption, not just a glyph: {info:?}");

    // A new topic shows at once; without one the branch still has its place.
    rec.mock.emit(Event::ChannelUpserted(Channel { topic: None, ..general.clone() }));
    pump(vcx, &store, |s| s.channel(general.id).is_some_and(|c| c.topic.is_none()));
    assert_eq!(chat.read_with(vcx, |c, cx| c.room_info(cx)), (None, Some(branch)));
    refresh(vcx);
    let info = vcx.debug_bounds(ROOM_INFO_SELECTOR).expect("the branch glyph is drawn");
    assert!(info.size.width < px(30.), "{info:?}");

    // An empty channel shows its topic under "No messages yet".
    let notes = new_channel(&store, &rec, vcx, "notes", Some("Write it down"));
    let (_, vcx) = open(vcx, notes);
    pump(vcx, &store, |s| s.history(notes).is_some_and(|h| h.load == mlc_ui_state::LoadState::Loaded));
    assert!(shown(vcx, "chat-empty-topic"));
}

/// Delivery routes are saved with the widget (not the default, Serial) and
/// come back with it.
#[gpui::test]
fn delivery_routes_survive_save_state(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx);
    let general = Room::channel(channel(&store, cx, "general").id);
    let (atlas, quill) = (agent(&store, cx, "Atlas"), agent(&store, cx, "Quill"));
    let (chat, vcx) = open(cx, general);
    assert!(chat.read_with(vcx, |c, cx| c.save_state(cx)).get("routes").is_none());
    chat.update(vcx, |c, cx| {
        c.set_delivery_mode(QueueMode::Parallel, cx);
        for id in c.delivery_route().1 {
            c.toggle_recipient(id, cx);
        }
        c.toggle_recipient(atlas.id, cx);
        c.toggle_recipient(quill.id, cx);
    });
    let state = chat.read_with(vcx, |c, cx| c.save_state(cx));
    assert_eq!(state["routes"], json!([[general, { "mode": "parallel", "targets": [atlas.id, quill.id] }]]));

    // The widget built from that state has it again (and saves it again).
    let restored = vcx.update(|window, cx| cx.new(|cx| ChatWidget::new(state.clone(), window, cx)));
    vcx.run_until_parked();
    assert_eq!(restored.read_with(vcx, |c, _| c.room()), Some(general));
    assert_eq!(restored.read_with(vcx, |c, _| c.delivery_route()), (QueueMode::Parallel, vec![atlas.id, quill.id]));
    assert_eq!(restored.read_with(vcx, |c, cx| c.save_state(cx))["routes"], state["routes"]);

    // Back to one by one: nothing to save.
    restored.update(vcx, |c, cx| c.set_delivery_mode(QueueMode::Serial, cx));
    assert!(restored.read_with(vcx, |c, cx| c.save_state(cx)).get("routes").is_none());
}

/// A pin restored from saved state whose room the loaded store doesn't list
/// shows "This conversation was deleted" with the composer disabled, until
/// the user follows the selection. A pin to a listed room is shown as usual.
#[gpui::test]
fn restored_pin_to_a_deleted_room_says_so(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx);
    let general = Room::channel(channel(&store, cx, "general").id);
    let gone = Room::channel(ChannelId::new());
    let (chat, vcx) = window(cx, move |window, cx| ChatWidget::new(json!({ "room": gone }), window, cx));
    assert!(chat.read_with(vcx, |c, _| c.pin_deleted()));
    assert_eq!(chat.read_with(vcx, |c, _| (c.room(), c.pinned_room())), (None, Some(gone)));
    assert_eq!(chat.read_with(vcx, |c, cx| c.title(cx)).as_ref(), "Deleted conversation");
    let composer = chat.read_with(vcx, |c, _| c.composer().clone());
    assert!(composer.read_with(vcx, |c, _| c.is_disabled()));
    type_text(&chat, vcx, "anyone?");
    assert!(!send(&chat, vcx));
    assert_eq!(chat.read_with(vcx, |c, cx| c.save_state(cx))["room"], json!(gone), "the pin is kept until the user lets go");

    store.update(vcx, |s, cx| s.select_room(Some(general), cx));
    vcx.run_until_parked();
    assert_eq!(chat.read_with(vcx, |c, _| c.room()), None, "a deleted pin doesn't follow the selection by itself");
    click(vcx, UNPIN_SELECTOR);
    assert_eq!(chat.read_with(vcx, |c, _| (c.pin_deleted(), c.pinned_room(), c.room())), (false, None, Some(general)));
    assert!(!composer.read_with(vcx, |c, _| c.is_disabled()));

    // A post of a loaded forum that isn't listed is gone too.
    let forum = store.read_with(vcx, |s, _| *s.threads.keys().next().expect("a loaded forum"));
    let post = Room::thread(forum, ThreadId::new());
    let restored = vcx.update(|window, cx| cx.new(|cx| ChatWidget::new(json!({ "room": post }), window, cx)));
    assert!(restored.read_with(vcx, |c, _| c.pin_deleted()));

    // A listed room is simply shown.
    let listed = vcx.update(|window, cx| cx.new(|cx| ChatWidget::new(json!({ "room": general }), window, cx)));
    assert_eq!(listed.read_with(vcx, |c, _| (c.pin_deleted(), c.room())), (false, Some(general)));
}

/// With a delivery route, the next steps follow the delivered reply. When
/// that reply's room isn't loaded its preview stands for it: this room's own
/// last message (a failure here) is never used instead.
#[gpui::test]
fn next_steps_of_an_unloaded_reply_use_its_preview(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let general = Room::channel(channel(&store, cx, "general").id);
    let (atlas, quill) = (agent(&store, cx, "Atlas"), agent(&store, cx, "Quill"));
    // Quill is idle; posts to its room never reach the mock (no turn runs).
    rec.unrouted.lock().unwrap().insert(quill.room, quill.category);
    let quill_now = store.read_with(cx, |s, _| s.agents[&quill.id].clone());
    rec.mock.emit(Event::AgentUpserted(AgentInfo { state: AgentState::Idle, ..quill_now }));
    pump(cx, &store, |s| s.agents[&quill.id].state == AgentState::Idle);
    rec.mock.emit(Event::MessageCreated(Message {
        id: MessageId::new(),
        category: atlas.category,
        room: general,
        author: Author::Agent(atlas.id),
        created_ms: now_ms() + 60_000,
        parts: vec![Part::Text { text: "The build broke.".into() }],
        status: MessageStatus::Failed { error: "exit status 1".into() },
        place: Default::default(),
    }));
    let (chat, vcx) = open(cx, general);
    pump(vcx, &store, |s| s.messages(general).last().is_some_and(|m| matches!(m.status, MessageStatus::Failed { .. })));
    assert_eq!(prompt_items(&chat, vcx)[0].detail.as_ref(), "Recovery", "Serial: this room's last reply");

    chat.update(vcx, |c, cx| {
        c.set_delivery_mode(QueueMode::ByAgent, cx);
        c.toggle_recipient(quill.id, cx);
    });
    assert_eq!(chat.read_with(vcx, |c, _| c.delivery_route()), (QueueMode::ByAgent, vec![quill.id]));
    rec.take();
    type_text(&chat, vcx, "Summarize the parser work");
    assert!(send(&chat, vcx));
    assert!(posts(&rec.take()).iter().any(|(room, _)| *room == quill.room));
    let reply = MessageId::new();
    rec.mock.emit(Event::MessageCreated(Message {
        id: reply,
        category: quill.category,
        room: quill.room,
        author: Author::Agent(quill.id),
        created_ms: now_ms() + 1_000,
        parts: vec![Part::Text { text: "The parser is done.".into() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    }));
    pump(vcx, &store, |s| s.latest_delivery(general).is_some_and(|d| d.message == reply));
    assert!(store.read_with(vcx, |s, _| s.message(quill.room, reply).is_none()), "the reply's room isn't loaded");
    let items = prompt_items(&chat, vcx);
    assert_ne!(items[0].detail.as_ref(), "Recovery", "never this room's own last message: {:?}", items[0]);
    assert!(store.read_with(vcx, |s, _| s.room_preview(quill.room).is_some_and(|p| p.contains("The parser is done"))));
    assert_eq!((items[0].title.as_ref(), items[0].detail.as_ref()), ("Next action", "Planning"), "the reply's preview stands for it");
}

/// Escape in the Trajectory tab returns to the chat with the composer
/// focused; with a suggestion list open it only closes the list.
#[gpui::test]
fn escape_returns_from_the_trajectory_tab(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx);
    let general = Room::channel(channel(&store, cx, "general").id);
    let (chat, vcx) = open(cx, general);

    chat.update(vcx, |c, cx| c.set_tab(ChatTab::Trajectory, cx));
    focus_composer(&chat, vcx);
    vcx.simulate_keystrokes("escape");
    assert_eq!(chat.read_with(vcx, |c, _| c.tab()), ChatTab::Chat);
    assert!(composer_focused(&chat, vcx));

    chat.update(vcx, |c, cx| c.set_tab(ChatTab::Trajectory, cx));
    type_text(&chat, vcx, "@");
    assert!(matches!(chat.read_with(vcx, |c, cx| c.suggestions(cx)), Some(Suggestions::Mention { .. })));
    vcx.simulate_keystrokes("escape");
    assert!(chat.read_with(vcx, |c, cx| c.suggestions(cx)).is_none(), "the list closes first");
    assert_eq!(chat.read_with(vcx, |c, _| c.tab()), ChatTab::Trajectory, "and only the list");
    vcx.simulate_keystrokes("escape");
    assert_eq!(chat.read_with(vcx, |c, _| c.tab()), ChatTab::Chat);
    assert!(composer_focused(&chat, vcx));
}
