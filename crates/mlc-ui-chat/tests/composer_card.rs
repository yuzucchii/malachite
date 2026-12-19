//! The merged composer card on gpui's TestAppContext: per-room drafts, the
//! `#` / `/` suggestion sources next to the commands, the one send
//! dispatcher (immediate post or delivery queue), the model picker and the
//! composer shortcuts.
//!
//! The seeded MockSource sits behind a recorder (as in `composer.rs`). No
//! agent runs a turn: messages only go to rooms whose agent is offline or to
//! agents named in them that are offline (mock agents run on real threads,
//! which the deterministic scheduler rejects).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::channel::oneshot;
use gpui::{AppContext as _, Entity, Focusable as _, IntoElement as _, TestAppContext, VisualTestContext, point, px, size};
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_chat::chat::Suggestions;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, QueueMode, SourceEvent};
use mlc_ui_workspace::Widget as _;
use serde_json::json;

/// The mock, recording every request (`AgentOn` is forwarded without its delivery).
struct Recorder {
    mock: MockSource,
    seen: Mutex<Vec<Request>>,
    /// While set, the next `PostMessage` waits for it and then fails.
    hold: Mutex<Option<oneshot::Receiver<()>>>,
    /// Answer `UpdateAgent` like a daemon that doesn't know it.
    no_update: AtomicBool,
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
        if matches!(request, Request::UpdateAgent { .. }) && self.no_update.load(Ordering::SeqCst) {
            return Box::pin(async { Err("unsupported request: update_agent".to_string()) });
        }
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

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

fn setup(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Recorder>) {
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let rec = Arc::new(Recorder { mock, seen: Mutex::new(Vec::new()), hold: Mutex::new(None), no_update: AtomicBool::new(false) });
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

/// Draw the widget outside the window. Only while no popover panel is open:
/// those are deferred, which this kind of draw doesn't support (the window's
/// own draws cover them).
fn draw(cx: &mut VisualTestContext, view: &Entity<ChatWidget>) {
    let view = view.clone();
    cx.draw(point(px(0.), px(0.)), size(px(900.), px(700.)), move |_, _| gpui::AnyView::from(view).into_any_element());
}

/// `#general` of the seeded "malachite" project (Atlas's room) and another channel of it.
fn general(store: &Entity<AppStore>, cx: &mut TestAppContext) -> (Room, Room) {
    store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "malachite").unwrap().id;
        let general = Room::channel(s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id);
        let sibling = s.channels_of(cat).iter().map(|c| Room::channel(c.id)).find(|r| *r != general).unwrap();
        (general, sibling)
    })
}

fn agent(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentInfo {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).unwrap().clone())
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

fn show(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, room: Room) {
    chat.update(cx, |c, cx| c.set_pinned_room(Some(room), cx));
    cx.run_until_parked();
}

fn focus_composer(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    cx.update(|window, cx| {
        let fh = composer.read(cx).focus_handle(cx);
        window.focus(&fh, cx)
    });
    draw(cx, chat);
}

/// Unsent text stays with its room, also across the dock dropping the widget.
#[gpui::test]
fn drafts_follow_the_room(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx);
    let (general, sibling) = general(&store, cx);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(general, window, cx));
    vcx.run_until_parked();

    type_text(&chat, vcx, "half a thought for general");
    show(&chat, vcx, sibling);
    assert_eq!(composer_text(&chat, vcx), "", "another room starts empty");
    type_text(&chat, vcx, "and one for the sibling");
    show(&chat, vcx, general);
    assert_eq!(composer_text(&chat, vcx), "half a thought for general");
    assert_eq!(chat.read_with(vcx, |c, _| c.drafts()), [(sibling, "and one for the sibling".to_string())]);
    draw(vcx, &chat);

    // `save_state` carries the shown room's text and the others'.
    let state = chat.read_with(vcx, |c, cx| c.save_state(cx));
    assert_eq!(state["draft"], "half a thought for general");
    assert_eq!(state["drafts"], json!([[sibling, "and one for the sibling"]]));
    let again = vcx.update(|window, cx| cx.new(|cx| ChatWidget::new(state.clone(), window, cx)));
    vcx.run_until_parked();
    again.read_with(vcx, |c, cx| {
        assert_eq!(c.composer().read(cx).text(), "half a thought for general");
        assert_eq!(c.save_state(cx), state);
    });
    show(&again, vcx, sibling);
    assert_eq!(composer_text(&again, vcx), "and one for the sibling");

    // An emptied draft is forgotten.
    type_text(&again, vcx, "");
    show(&again, vcx, general);
    assert!(again.read_with(vcx, |c, _| c.drafts().is_empty()));
    assert_eq!(composer_text(&again, vcx), "half a thought for general");
}

/// Select `room` in the store (an unpinned chat follows it).
fn select(store: &Entity<AppStore>, cx: &mut VisualTestContext, room: Room) {
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    cx.run_until_parked();
}

/// `drafts()` order: by room.
fn by_room(mut list: Vec<(Room, String)>) -> Vec<(Room, String)> {
    list.sort_by_key(|(r, _)| (r.channel, r.thread));
    list
}

/// An unpinned chat saves the room its composer text was typed for
/// (`"draft_room"`). Rebuilt before anything is selected (a restart) or on
/// another room (the selection moved while the dock had dropped it), every
/// draft stays with its own room: none is shown in, sent to or lost in
/// another room.
#[gpui::test]
fn unpinned_drafts_keep_their_room_across_rebuilds(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx);
    let (general, ci) = general(&store, cx);
    assert_eq!(store.read_with(cx, |s, _| s.selected_room), None, "a restart: nothing is selected");

    let state = json!({ "draft": "fix the parser", "draft_room": general, "drafts": [[ci, "check CI"]] });
    let (chat, vcx) = cx.add_window_view(move |window, cx| ChatWidget::new(state, window, cx));
    vcx.run_until_parked();
    assert_eq!(chat.read_with(vcx, |c, _| c.room()), None);
    assert_eq!(composer_text(&chat, vcx), "", "the text waits in its room's draft");
    let both = by_room(vec![(general, "fix the parser".to_string()), (ci, "check CI".to_string())]);
    assert_eq!(chat.read_with(vcx, |c, _| c.drafts()), both);
    let saved = chat.read_with(vcx, |c, cx| c.save_state(cx));
    assert!(saved.get("draft").is_none() && saved.get("draft_room").is_none(), "{saved}");
    assert_eq!(saved["drafts"], json!(both.iter().map(|(r, t)| json!([r, t])).collect::<Vec<_>>()), "saved again, nothing is lost");

    // The first selection shows that room's own draft.
    select(&store, vcx, ci);
    assert_eq!(composer_text(&chat, vcx), "check CI");
    assert_eq!(chat.read_with(vcx, |c, _| c.drafts()), [(general, "fix the parser".to_string())]);
    select(&store, vcx, general);
    assert_eq!(composer_text(&chat, vcx), "fix the parser");
    assert_eq!(chat.read_with(vcx, |c, _| c.drafts()), [(ci, "check CI".to_string())]);
    let state = chat.read_with(vcx, |c, cx| c.save_state(cx));
    assert_eq!(state["draft"], "fix the parser");
    assert_eq!(state["draft_room"], json!(general));
    assert_eq!(state["drafts"], json!([[ci, "check CI"]]));

    // The dock drops the hidden tab, the selection moves to #ci, and the tab
    // is rebuilt from `state`: #ci's draft is in the composer, #general's waits.
    select(&store, vcx, ci);
    let again = vcx.update(|window, cx| cx.new(|cx| ChatWidget::new(state.clone(), window, cx)));
    vcx.run_until_parked();
    assert_eq!(again.read_with(vcx, |c, _| c.room()), Some(ci));
    assert_eq!(composer_text(&again, vcx), "check CI");
    assert_eq!(again.read_with(vcx, |c, _| c.drafts()), [(general, "fix the parser".to_string())]);
    select(&store, vcx, general);
    assert_eq!(composer_text(&again, vcx), "fix the parser");
    assert_eq!(again.read_with(vcx, |c, _| c.drafts()), [(ci, "check CI".to_string())]);
}

/// Saved state from before `"draft_room"`: the text stays in the composer of
/// the first room selected, and that room's own draft comes after it, so
/// neither is hidden, overwritten or dropped.
#[gpui::test]
fn older_saved_draft_joins_the_first_rooms_draft(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx);
    let (general, ci) = general(&store, cx);
    let state = json!({ "draft": "fix the parser", "drafts": [[ci, "check CI"]] });
    let (chat, vcx) = cx.add_window_view(move |window, cx| ChatWidget::new(state, window, cx));
    vcx.run_until_parked();
    assert_eq!(composer_text(&chat, vcx), "fix the parser", "no room to file it under");

    select(&store, vcx, ci);
    assert_eq!(composer_text(&chat, vcx), "fix the parser\ncheck CI");
    assert!(chat.read_with(vcx, |c, _| c.drafts()).is_empty(), "nothing hidden");
    select(&store, vcx, general);
    assert_eq!(composer_text(&chat, vcx), "");
    assert_eq!(chat.read_with(vcx, |c, _| c.drafts()), [(ci, "fix the parser\ncheck CI".to_string())]);

    // Rebuilt on a room (#general is selected): the text goes into its composer.
    let state = json!({ "draft": "fix the parser" });
    let other = vcx.update(|window, cx| cx.new(|cx| ChatWidget::new(state, window, cx)));
    vcx.run_until_parked();
    assert_eq!(other.read_with(vcx, |c, _| c.room()), Some(general));
    assert_eq!(composer_text(&other, vcx), "fix the parser");
}

/// A send that fails after the user moved on puts the text back into the
/// draft of the room it was meant for, before what was typed there since.
#[gpui::test]
fn failed_send_after_switching_rooms_goes_to_that_rooms_draft(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let (general, sibling) = general(&store, cx);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(general, window, cx));
    vcx.run_until_parked();

    let (release, held) = oneshot::channel();
    *rec.hold.lock().unwrap() = Some(held);
    type_text(&chat, vcx, "first");
    assert!(send(&chat, vcx));
    assert_eq!(composer_text(&chat, vcx), "", "the composer clears while the post is on its way");
    type_text(&chat, vcx, "second");
    show(&chat, vcx, sibling);
    type_text(&chat, vcx, "for the sibling");

    release.send(()).unwrap();
    vcx.run_until_parked();
    assert!(chat.read_with(vcx, |c, _| c.error().is_some_and(|e| e.starts_with("Send failed"))));
    assert_eq!(composer_text(&chat, vcx), "for the sibling", "the shown room's text is left alone");
    assert_eq!(chat.read_with(vcx, |c, _| c.drafts()), [(general, "first\nsecond".to_string())]);
    show(&chat, vcx, general);
    assert_eq!(composer_text(&chat, vcx), "first\nsecond");
    assert_eq!(posts(&rec.take()), [(general, "first".to_string())]);
}

/// `#` references and `/` prompts are separate suggestion kinds; the
/// commands keep their place at the start of a line.
#[gpui::test]
fn hash_and_template_suggestions_dont_change_commands(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx);
    let (general, _) = general(&store, cx);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(general, window, cx));
    vcx.run_until_parked();

    // `#gen` → the channel, inserted as plain text.
    type_text(&chat, vcx, "see #gen");
    let Some(Suggestions::Reference { start, items, .. }) = chat.read_with(vcx, |c, cx| c.suggestions(cx)) else { panic!("no references") };
    assert_eq!(start, 4);
    assert_eq!(items[0].insert, "#general");
    draw(vcx, &chat);
    assert!(chat.update(vcx, |c, cx| c.accept_suggestion(None, cx)));
    assert_eq!(composer_text(&chat, vcx), "see #general ");

    // `/rev` mid-line → templates; the token is replaced by the template.
    type_text(&chat, vcx, "fix /rev");
    let Some(Suggestions::Prompt { items, .. }) = chat.read_with(vcx, |c, cx| c.suggestions(cx)) else { panic!("no prompts") };
    assert_eq!(items[0].title.as_ref(), "Review changes");
    draw(vcx, &chat);
    assert!(chat.update(vcx, |c, cx| c.accept_suggestion(Some(0), cx)));
    let text = composer_text(&chat, vcx);
    assert!(text.starts_with("fix Review the current diff") && text.ends_with("issue. "), "{text}");
    type_text(&chat, vcx, "fix:/rev");
    assert!(chat.read_with(vcx, |c, cx| c.suggestions(cx)).is_none(), "not a token mid-word");
    type_text(&chat, vcx, "fix\n/rev");
    assert!(matches!(chat.read_with(vcx, |c, cx| c.suggestions(cx)), Some(Suggestions::Prompt { .. })), "a new line in a multi-line draft");

    // `/` at the start is still the command list, complete.
    type_text(&chat, vcx, "/");
    let Some(Suggestions::Slash(items)) = chat.read_with(vcx, |c, cx| c.suggestions(cx)) else { panic!("no commands") };
    assert_eq!(items.len(), slash::COMMANDS.len() + 1, "every protocol command plus the composer's own /compact");
    type_text(&chat, vcx, "/agent");
    assert!(matches!(chat.read_with(vcx, |c, cx| c.suggestions(cx)), Some(Suggestions::Slash(_))));

    // A line-start word that names no command offers templates only when one matches.
    type_text(&chat, vcx, "/review");
    let Some(Suggestions::Prompt { items, .. }) = chat.read_with(vcx, |c, cx| c.suggestions(cx)) else { panic!("no prompts") };
    assert_eq!(items[0].title.as_ref(), "Review changes");
    type_text(&chat, vcx, "/nonsense");
    assert!(chat.read_with(vcx, |c, cx| c.suggestions(cx)).is_none());

    // Mentions win over everything else.
    type_text(&chat, vcx, "/agent on @");
    assert!(matches!(chat.read_with(vcx, |c, cx| c.suggestions(cx)), Some(Suggestions::Mention { .. })));
    draw(vcx, &chat);
}

/// Enter posts at once unless the user engaged the queue: a non-Serial
/// route or a paused or busy queue. The room's agent answering doesn't hold a
/// message back (mlcd queues the delivery for a busy agent). Slash commands
/// always run at once.
#[gpui::test]
fn queue_is_used_only_when_engaged(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let (general, _) = general(&store, cx);
    let (atlas, quill) = (agent(&store, cx, "Atlas"), agent(&store, cx, "Quill"));
    assert_eq!(atlas.room, general);
    turn_off(&rec, cx, &store, atlas.id);
    turn_off(&rec, cx, &store, quill.id);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(general, window, cx));
    vcx.run_until_parked();
    rec.take();

    // Serial, idle room: straight to the room.
    type_text(&chat, vcx, "plain message");
    assert!(send(&chat, vcx));
    assert_eq!(posts(&rec.take()), [(general, "plain message".to_string())]);
    assert!(chat.read_with(vcx, |c, _| c.queued_messages().is_empty()));

    // A paused queue holds messages back (order is kept); commands still run.
    store.update(vcx, |s, cx| s.pause_queue(general, true, cx));
    type_text(&chat, vcx, "held back");
    assert!(send(&chat, vcx));
    assert!(posts(&rec.take()).is_empty());
    assert_eq!(chat.read_with(vcx, |c, _| c.queued_messages()), ["held back"]);
    assert_eq!(composer_text(&chat, vcx), "");
    draw(vcx, &chat);
    type_text(&chat, vcx, "/agent status");
    assert!(send(&chat, vcx));
    assert!(matches!(rec.take()[..], [Request::AgentStatus { .. }]));

    // "Return to editor" takes the job out of the queue.
    let job = store.read_with(vcx, |s, _| s.queue(general).jobs[0].id);
    chat.update_in(vcx, |c, window, cx| c.return_job_to_editor(job, window, cx));
    vcx.run_until_parked();
    assert_eq!(composer_text(&chat, vcx), "held back");
    assert!(chat.read_with(vcx, |c, _| c.queued_messages().is_empty()));
    store.update(vcx, |s, cx| s.pause_queue(general, false, cx));

    // Quill is answering in its room (as far as the UI knows): every message
    // goes at once (mlcd holds a plain one for Quill's next turn).
    let quill_off = store.read_with(vcx, |s, _| s.agents[&quill.id].clone());
    rec.mock.emit(Event::AgentUpserted(AgentInfo { state: AgentState::Thinking, ..quill_off.clone() }));
    show(&chat, vcx, quill.room);
    assert!(chat.read_with(vcx, |c, cx| c.is_streaming(cx)));
    rec.take();
    type_text(&chat, vcx, "@atlas have a look");
    assert!(send(&chat, vcx));
    assert_eq!(posts(&rec.take()), [(quill.room, "@atlas have a look".to_string())]);
    type_text(&chat, vcx, "after your turn");
    assert!(send(&chat, vcx));
    assert_eq!(posts(&rec.take()), [(quill.room, "after your turn".to_string())]);
    assert!(chat.read_with(vcx, |c, _| c.queued_messages().is_empty()), "the client queue isn't used for a busy agent");
    draw(vcx, &chat);
    rec.mock.emit(Event::AgentUpserted(quill_off));
    show(&chat, vcx, general);
    assert_eq!(composer_text(&chat, vcx), "held back", "the draft waited in its room");
    rec.take();

    // Parallel to two agents: one post per agent, in its own room.
    chat.update(vcx, |c, cx| {
        c.set_delivery_mode(QueueMode::Parallel, cx);
        for id in c.delivery_route().1 {
            c.toggle_recipient(id, cx);
        }
        c.toggle_recipient(atlas.id, cx);
        c.toggle_recipient(quill.id, cx);
    });
    assert_eq!(chat.read_with(vcx, |c, _| c.delivery_route()), (QueueMode::Parallel, vec![atlas.id, quill.id]));
    type_text(&chat, vcx, "/agent status");
    assert!(send(&chat, vcx));
    assert!(matches!(rec.take()[..], [Request::AgentStatus { .. }]), "commands are never queued");
    type_text(&chat, vcx, "held back");
    assert!(send(&chat, vcx));
    let mut rooms: Vec<Room> = posts(&rec.take()).into_iter().inspect(|(_, text)| assert!(text.ends_with("held back"), "{text}")).map(|(r, _)| r).collect();
    rooms.sort_by_key(|r| (r.channel, r.thread));
    let mut want = vec![atlas.room, quill.room];
    want.sort_by_key(|r| (r.channel, r.thread));
    assert_eq!(rooms, want);
    assert_eq!(composer_text(&chat, vcx), "");
    draw(vcx, &chat);
}

/// ⌘1 applies the first favorite through `configure_agent`; a source that
/// can't change models says so and isn't asked again.
#[gpui::test]
fn picker_changes_model_through_the_store(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx);
    let (general, _) = general(&store, cx);
    let atlas = agent(&store, cx, "Atlas");
    let models: Vec<ModelInfo> = store.read_with(cx, |s, _| s.models.iter().filter(|m| m.id != atlas.spec.model).take(2).cloned().collect());
    assert_eq!(models.len(), 2, "the mock lists models");
    store.update(cx, |s, cx| {
        for m in &models {
            s.toggle_favorite_model(&m.id, cx);
        }
    });
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(general, window, cx));
    vcx.run_until_parked();
    focus_composer(&chat, vcx);
    rec.take();

    vcx.simulate_keystrokes("secondary-1");
    vcx.run_until_parked();
    let updates: Vec<_> = rec.take().into_iter().filter(|r| matches!(r, Request::UpdateAgent { .. })).collect();
    let [Request::UpdateAgent { id, patch }] = &updates[..] else { panic!("{updates:?}") };
    assert_eq!((*id, patch.provider.as_ref(), patch.model.as_deref()), (atlas.id, Some(&models[0].provider), Some(models[0].id.as_str())));
    assert_eq!(store.read_with(vcx, |s, _| s.agents[&atlas.id].spec.model.clone()), models[0].id);
    assert!(chat.read_with(vcx, |c, _| c.error().is_none()));

    // ⌘⇧M opens the picker on the room's agent; Escape closes it.
    vcx.simulate_keystrokes("secondary-shift-m");
    assert!(chat.read_with(vcx, |c, _| c.is_model_picker_open()));
    vcx.simulate_keystrokes("escape");
    assert!(!chat.read_with(vcx, |c, _| c.is_model_picker_open()));

    // A source without UpdateAgent: the error says so, the next try isn't sent.
    rec.no_update.store(true, Ordering::SeqCst);
    focus_composer(&chat, vcx);
    vcx.simulate_keystrokes("secondary-2");
    vcx.run_until_parked();
    assert_eq!(chat.read_with(vcx, |c, _| c.error().map(str::to_string)).as_deref(), Some("Changing the model isn't available yet"));
    assert!(rec.take().iter().any(|r| matches!(r, Request::UpdateAgent { .. })));
    vcx.simulate_keystrokes("secondary-1");
    vcx.run_until_parked();
    assert!(!rec.take().iter().any(|r| matches!(r, Request::UpdateAgent { .. })));
    assert_eq!(store.read_with(vcx, |s, _| s.agents[&atlas.id].spec.model.clone()), models[0].id);
}

/// ⌘/ and ⌘⇧D open the prompt library and the delivery panel from the
/// composer; one panel at a time; Escape closes; plain keys pass through.
#[gpui::test]
fn shortcuts_open_the_composer_panels(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx);
    let (general, _) = general(&store, cx);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(general, window, cx));
    vcx.run_until_parked();
    focus_composer(&chat, vcx);

    vcx.simulate_keystrokes("secondary-/");
    assert!(chat.read_with(vcx, |c, _| c.is_prompt_library_open()));
    vcx.simulate_keystrokes("secondary-shift-d");
    chat.read_with(vcx, |c, _| assert!(c.is_delivery_open() && !c.is_prompt_library_open()));
    vcx.simulate_keystrokes("escape");
    assert!(!chat.read_with(vcx, |c, _| c.is_delivery_open()));

    // With nothing open, plain keys type.
    vcx.simulate_input("hi");
    assert_eq!(composer_text(&chat, vcx), "hi");
    chat.update_in(vcx, |c, window, cx| c.toggle_prompt_library(window, cx));
    vcx.run_until_parked();
    assert!(chat.read_with(vcx, |c, _| c.is_prompt_library_open()));
    chat.update_in(vcx, |c, window, cx| c.toggle_prompt_library(window, cx));
    vcx.run_until_parked();
    assert!(!chat.read_with(vcx, |c, _| c.is_prompt_library_open()));
    draw(vcx, &chat);
}
