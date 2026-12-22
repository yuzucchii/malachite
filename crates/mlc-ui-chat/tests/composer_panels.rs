//! The composer's popovers driven by clicks and keys in a real test window:
//! the prompt library (insert, save, unsave, "Show in chat" and the next-step
//! chips), the delivery panel and queue strip (every action goes through the
//! store's queue) and the model picker (model, favorite, effort and
//! permission changes through the store).
//!
//! The popovers are `deferred`, so they are drawn by the window itself (never
//! by `VisualTestContext::draw`). Every control of the card is found by its
//! element id, which is also its debug selector (`"queue-delete-0"`).
//!
//! The seeded MockSource sits behind a recorder. No agent runs a turn:
//! messages only go to rooms without an agent (mock agents run on real
//! threads, which the deterministic scheduler rejects).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{AppContext as _, Entity, Focusable as _, Modifiers, TestAppContext, VisualTestContext, px, size};
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_chat::chat::Suggestions;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, FAVORITE_MODELS_SETTING, MockOptions, MockSource, QueueMode, SourceEvent};
use serde_json::json;

/// The mock, recording every request.
struct Recorder {
    mock: MockSource,
    seen: Mutex<Vec<Request>>,
    /// Answer `UpdateAgent` like a daemon that doesn't know it.
    no_update: AtomicBool,
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        if matches!(request, Request::UpdateAgent { .. }) && self.no_update.load(Ordering::SeqCst) {
            return Box::pin(async { Err("unsupported request: update_agent".to_string()) });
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

/// `(room, text)` of every `PostMessage` in `requests`.
fn posts(requests: &[Request]) -> Vec<(Room, String)> {
    requests
        .iter()
        .filter_map(|r| match r {
            Request::PostMessage { room, text, .. } => Some((*room, text.clone())),
            _ => None,
        })
        .collect()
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

fn updates(requests: &[Request]) -> Vec<(AgentId, AgentPatch)> {
    requests
        .iter()
        .filter_map(|r| match r {
            Request::UpdateAgent { id, patch } => Some((*id, patch.clone())),
            _ => None,
        })
        .collect()
}

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

fn setup(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Recorder>) {
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let rec = Arc::new(Recorder { mock, seen: Mutex::new(Vec::new()), no_update: AtomicBool::new(false) });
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

/// A channel of a seeded project by name.
fn channel(store: &Entity<AppStore>, cx: &mut TestAppContext, project: &str, name: &str) -> Room {
    store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == project).unwrap().id;
        Room::channel(s.channels_of(cat).iter().find(|c| c.name == name).unwrap().id)
    })
}

fn agent(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentInfo {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).unwrap().clone())
}

/// A chat pinned to `room` as the root of a window big enough for the popovers.
fn open(cx: &mut TestAppContext, room: Room) -> (Entity<ChatWidget>, &mut VisualTestContext) {
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.simulate_resize(size(px(1100.), px(900.)));
    vcx.run_until_parked();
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

fn type_text(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, text: &str) {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    composer.update(cx, |c, cx| {
        c.set_text(text, cx);
        c.move_cursor_to_end(cx);
    });
    cx.run_until_parked();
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

/// Whether the window's last frame drew the element with this selector.
fn shown(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(selector).is_some()
}

/// Click the middle of the element drawn with this selector.
fn click(cx: &mut VisualTestContext, selector: &'static str) {
    cx.run_until_parked();
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
}

/// What the prompt library lists (the `/` prompts for an empty query).
fn library_items(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> Vec<mlc_ui_chat::chat::PromptChoice> {
    type_text(chat, cx, "x /");
    let Some(Suggestions::Prompt { items, .. }) = chat.read_with(cx, |c, cx| c.suggestions(cx)) else { panic!("no prompts") };
    type_text(chat, cx, "");
    items
}

/// Clicks in the prompt library insert prompts, save and remove the draft
/// (settings `ui.saved_prompts`, shared by every chat) and turn the next-step
/// chips on (`ui.show_next_steps`); keys pick a prompt for a `/word`.
#[gpui::test]
fn prompt_library_inserts_saves_and_shows_next_steps(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let general = channel(&store, cx, "malachite", "general");
    let sibling = channel(&store, cx, "malachite", "parser-rewrite");
    let atlas = agent(&store, cx, "Atlas");
    // Atlas's last reply failed: its next steps are the recovery prompts.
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

    let items = library_items(&chat, vcx);
    assert_eq!((items[0].title.as_ref(), items[0].detail.as_ref()), ("Diagnose error", "Recovery"), "next steps come first");
    assert!(items.len() > 4 && items.iter().all(|i| !i.saved));
    assert!(!shown(vcx, "next-step-0"), "next-step chips are off by default");

    // "Show in chat" turns the chips on and is saved.
    click(vcx, "prompt-button");
    assert!(chat.read_with(vcx, |c, _| c.is_prompt_library_open()));
    assert!(shown(vcx, "completion-0") && !shown(vcx, "save-prompt"), "nothing to save from an empty draft");
    rec.take();
    click(vcx, "auto-prompts");
    assert_eq!(settings(&rec.take(), "ui.show_next_steps"), [json!(true)]);
    click(vcx, "prompt-button");
    assert!(!chat.read_with(vcx, |c, _| c.is_prompt_library_open()));
    click(vcx, "next-step-0");
    assert_eq!(composer_text(&chat, vcx), format!("{} ", items[0].text));
    assert!(!shown(vcx, "next-step-0"), "chips only above an empty composer");

    // A row of the library inserts its prompt and closes the library.
    type_text(&chat, vcx, "");
    click(vcx, "prompt-button");
    click(vcx, "completion-3");
    assert_eq!(composer_text(&chat, vcx), format!("{} ", items[3].text));
    assert!(!chat.read_with(vcx, |c, _| c.is_prompt_library_open()));

    // ⌘/ over a `/word`: Down and Enter replace the word with the next prompt.
    type_text(&chat, vcx, "Plan /rev");
    focus_composer(&chat, vcx);
    vcx.simulate_keystrokes("secondary-/");
    assert!(chat.read_with(vcx, |c, _| c.is_prompt_library_open()));
    vcx.simulate_keystrokes("down enter");
    assert_eq!(composer_text(&chat, vcx), format!("Plan {} ", items[1].text));
    assert!(!chat.read_with(vcx, |c, _| c.is_prompt_library_open()));

    // "Save draft" keeps the draft for every chat; the trash removes it.
    type_text(&chat, vcx, "Ship it carefully");
    click(vcx, "prompt-button");
    rec.take();
    click(vcx, "save-prompt");
    assert_eq!(settings(&rec.take(), "ui.saved_prompts"), [json!(["Ship it carefully"])]);
    assert!(shown(vcx, "unsave-0") && !shown(vcx, "save-prompt"), "the saved prompt is listed first; the draft is saved already");
    let other = vcx.update(|window, cx| cx.new(|cx| ChatWidget::for_room(sibling, window, cx)));
    let saved = library_items(&other, vcx);
    assert!(saved[0].saved && saved[0].text == "Ship it carefully", "{:?}", saved[0]);
    assert!(chat.read_with(vcx, |c, _| c.is_prompt_library_open()), "saving keeps the library open");
    click(vcx, "unsave-0");
    assert_eq!(settings(&rec.take(), "ui.saved_prompts"), [json!([])]);
    assert!(!shown(vcx, "unsave-0"));
}

/// The delivery panel and the queue strip: pause / resume, reorder, remove
/// and "Return to editor" act on the store's queue; mode and recipient rows
/// change the room's route. The room has no agent, so a resumed message is a
/// plain post.
#[gpui::test]
fn delivery_panel_and_queue_strip_act_through_the_store(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let room = channel(&store, cx, "website", "general");
    let iris = agent(&store, cx, "Iris");
    let (chat, vcx) = open(cx, room);
    let jobs = |vcx: &mut VisualTestContext| store.read_with(vcx, |s, _| s.queue(room).jobs.iter().map(|j| j.text.clone()).collect::<Vec<_>>());
    assert!(!shown(vcx, "outbox-status"), "no strip while the queue isn't used");

    // ⌘⇧D opens the panel; its toggle pauses the room's queue.
    vcx.simulate_keystrokes("secondary-shift-d");
    assert!(chat.read_with(vcx, |c, _| c.is_delivery_open()));
    assert!(shown(vcx, "delivery-mode-0") && !shown(vcx, "recipient-0"), "One by one needs no recipients");
    click(vcx, "queue-toggle");
    assert!(store.read_with(vcx, |s, _| s.is_queue_paused(room)));
    click(vcx, "queue-close");
    assert!(!chat.read_with(vcx, |c, _| c.is_delivery_open()));
    assert!(shown(vcx, "outbox-status"), "a paused queue shows the strip");

    // Messages wait while paused.
    rec.take();
    for text in ["one", "two", "three"] {
        type_text(&chat, vcx, text);
        assert!(send(&chat, vcx));
    }
    assert!(posts(&rec.take()).is_empty());
    assert_eq!(jobs(vcx), ["one", "two", "three"]);

    // The strip opens the panel; rows move, remove and return jobs.
    click(vcx, "outbox-status");
    assert!(chat.read_with(vcx, |c, _| c.is_delivery_open()));
    assert!(shown(vcx, "queue-delete-2") && !shown(vcx, "Move up-0") && !shown(vcx, "Move down-2"), "the ends can't move further");
    click(vcx, "Move down-0");
    assert_eq!(jobs(vcx), ["two", "one", "three"]);
    click(vcx, "Move up-2");
    assert_eq!(jobs(vcx), ["two", "three", "one"]);
    click(vcx, "queue-delete-1");
    assert_eq!(jobs(vcx), ["two", "one"]);
    click(vcx, "queue-edit-1");
    assert_eq!(composer_text(&chat, vcx), "one");
    assert_eq!(jobs(vcx), ["two"]);
    assert!(!chat.read_with(vcx, |c, _| c.is_delivery_open()), "the editor takes over");
    vcx.simulate_keystrokes("secondary-shift-d");
    assert!(shown(vcx, "queue-delete-0") && !shown(vcx, "queue-edit-0"), "no return to a busy editor");
    vcx.simulate_keystrokes("escape");
    assert!(!chat.read_with(vcx, |c, _| c.is_delivery_open()));

    // The strip's quick toggle resumes: the waiting message is posted.
    rec.take();
    click(vcx, "queue-toggle-quick");
    pump(vcx, &store, |s| !s.is_queue_paused(room) && s.queue(room).jobs.is_empty());
    assert_eq!(posts(&rec.take()), [(room, "two".to_string())]);
    assert!(chat.read_with(vcx, |c, _| c.queued_messages().is_empty()));
    assert!(!shown(vcx, "outbox-status"), "the strip goes with the last job");

    // Mode rows pick their default recipients; recipient rows toggle them.
    type_text(&chat, vcx, "");
    focus_composer(&chat, vcx);
    vcx.simulate_keystrokes("secondary-shift-d");
    click(vcx, "delivery-mode-1");
    assert_eq!(chat.read_with(vcx, |c, _| c.delivery_route()), (QueueMode::Parallel, vec![iris.id]), "every online agent of the project");
    assert!(shown(vcx, "recipient-0") && !shown(vcx, "recipient-1"));
    click(vcx, "recipient-0");
    assert_eq!(chat.read_with(vcx, |c, _| c.delivery_route()), (QueueMode::Parallel, vec![]));
    assert!(shown(vcx, "recipients"), "the card asks for recipients instead of a model");
    click(vcx, "delivery-mode-3");
    assert_eq!(chat.read_with(vcx, |c, _| c.delivery_route()), (QueueMode::ByAgent, vec![iris.id]), "By agent: the first agent");
    assert!(shown(vcx, "model-picker"), "one recipient: the picker edits that agent");
    click(vcx, "delivery-mode-0");
    assert_eq!(chat.read_with(vcx, |c, _| c.delivery_route()), (QueueMode::Serial, vec![]));
    assert!(!shown(vcx, "model-picker") && !shown(vcx, "recipients"), "a room without an agent");
    assert!(posts(&rec.take()).is_empty(), "choosing a route sends nothing");
}

/// The model picker's rows change the agent through the store: a model
/// (click or Enter in the search), a favorite, the effort and the permission
/// mode. A source without `UpdateAgent` disables model and effort changes.
#[gpui::test]
fn picker_rows_change_the_agent_through_the_store(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let general = channel(&store, cx, "malachite", "general");
    let atlas = agent(&store, cx, "Atlas");
    let (chat, vcx) = open(cx, general);
    let spec = |vcx: &mut VisualTestContext| store.read_with(vcx, |s, _| s.agents[&atlas.id].spec.clone());

    // A model row: "Favorites" plus a query searches every provider.
    click(vcx, "model-picker");
    assert!(chat.read_with(vcx, |c, _| c.is_model_picker_open()));
    click(vcx, "favorites");
    vcx.simulate_input("sonnet");
    assert!(shown(vcx, "choose-model-0") && !shown(vcx, "choose-model-1"), "only Sonnet matches");
    rec.take();
    click(vcx, "choose-model-0");
    let [(id, patch)] = &updates(&rec.take())[..] else { panic!("one UpdateAgent") };
    assert_eq!(*id, atlas.id);
    assert_eq!(
        (patch.provider.clone(), patch.model.as_deref(), patch.reasoning_effort.clone()),
        (Some(ProviderId::ClaudeCode), Some("sonnet"), Some(Some("medium".into()))),
        "a reasoning model without an effort gets medium"
    );
    assert!(!chat.read_with(vcx, |c, _| c.is_model_picker_open()), "choosing closes the picker");
    let now = spec(vcx);
    assert_eq!((now.provider, now.model.as_str()), (ProviderId::ClaudeCode, "sonnet"));

    // Enter in the search chooses the highlighted row.
    click(vcx, "model-picker");
    click(vcx, "favorites");
    vcx.simulate_input("grok code");
    vcx.simulate_keystrokes("enter");
    let [(_, patch)] = &updates(&rec.take())[..] else { panic!("one UpdateAgent") };
    assert_eq!((patch.model.as_deref(), patch.reasoning_effort.clone()), (Some("grok-code-fast-1"), Some(Some("medium".into()))), "the effort is kept");
    assert!(!chat.read_with(vcx, |c, _| c.is_model_picker_open()));

    // The star adds a favorite (saved); the picker stays open.
    click(vcx, "model-picker");
    click(vcx, "favorites");
    vcx.simulate_input("opus");
    click(vcx, "star-0");
    assert_eq!(store.read_with(vcx, |s, _| s.prefs.favorite_models.clone()), ["opus"]);
    assert_eq!(settings(&rec.take(), FAVORITE_MODELS_SETTING), [json!(["opus"])]);
    assert!(chat.read_with(vcx, |c, _| c.is_model_picker_open()));

    // Effort rows: only the effort is sent, the model stays what it is.
    click(vcx, "effort-2");
    let [(_, patch)] = &updates(&rec.take())[..] else { panic!("one UpdateAgent") };
    assert_eq!(*patch, AgentPatch { reasoning_effort: Some(Some("high".into())), ..Default::default() });
    let now = spec(vcx);
    assert_eq!((now.model.as_str(), now.reasoning_effort.as_deref()), ("grok-code-fast-1", Some("high")));

    // Permissions: the footer opens the list; a row sets the mode.
    click(vcx, "access");
    assert!(shown(vcx, "permission-2"));
    click(vcx, "permission-2");
    assert!(rec.take().iter().any(|r| matches!(r, Request::SetPermissionMode { agent, mode: PermissionMode::FullAuto } if *agent == atlas.id)));
    assert_eq!(spec(vcx).permission_mode, PermissionMode::FullAuto);
    assert!(!shown(vcx, "permission-2"), "back to the reasoning levels");
    vcx.simulate_keystrokes("escape");
    assert!(!chat.read_with(vcx, |c, _| c.is_model_picker_open()));

    // Without UpdateAgent: the error says so once, then nothing is asked.
    rec.no_update.store(true, Ordering::SeqCst);
    click(vcx, "model-picker");
    click(vcx, "effort-0");
    assert_eq!(updates(&rec.take()).len(), 1);
    assert_eq!(chat.read_with(vcx, |c, _| c.error().map(str::to_string)).as_deref(), Some("Changing the reasoning effort isn't available yet"));
    click(vcx, "effort-1");
    click(vcx, "favorites");
    vcx.simulate_input("gpt-5");
    click(vcx, "choose-model-0");
    assert!(updates(&rec.take()).is_empty(), "disabled rows send nothing");
    let now = spec(vcx);
    assert_eq!((now.model.as_str(), now.reasoning_effort.as_deref()), ("grok-code-fast-1", Some("high")));
}
