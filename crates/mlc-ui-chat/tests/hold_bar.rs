//! Usage holds in the chat (docs/specs/usage.md §5) and the attach hint (docs/specs/capabilities.md §1), on gpui's
//! TestAppContext against the seeded MockSource.
//!
//! The mock sits behind a recorder that records every hold and cap request before the mock answers it as mlcd would
//! (a resumed or cancelled agent's `AgentUpserted` comes without its hold). Holds are put on agents with
//! `MockSource::set_hold`. Reset times are in the Mac's zone, so the clock words are not compared, only the rest.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    AnyView, AppContext as _, Context, Entity, IntoElement, Modifiers, ParentElement as _, Render, Styled as _, TestAppContext, VisualTestContext,
    Window, div, px, size,
};
use mlc_protocol::capability::HelperChoice;
use mlc_protocol::usage::{CapScope, HoldReason, SUBSCRIPTION, UsageHold};
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};
use mlc_ui_workspace::Widget as _;

const BAR: &str = "chat-hold-bar";
const RESUME: &str = "chat-hold-resume";
const RAISE: &str = "chat-hold-raise";
const CANCEL: &str = "chat-hold-cancel";
const EDITOR: &str = "chat-cap-editor";
const SAVE: &str = "chat-cap-save";
const HINT: &str = "chat-attach-hint";
const HELD: &str = "chat-status-held";
const METER: &str = "chat-hold-meter";

const MINUTE: u64 = 60_000;

/// The mock, recording the hold and cap requests it is sent.
struct Recorder {
    mock: MockSource,
    sent: Mutex<Vec<Request>>,
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if matches!(request, Request::ResumeHold { .. } | Request::CancelHold { .. } | Request::SetSpendCap { .. }) {
            self.sent.lock().unwrap().push(request.clone());
        }
        self.mock.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "recorder" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.mock.daemon_build() }
}

impl Recorder {
    fn take(&self) -> Vec<Request> { std::mem::take(&mut *self.sent.lock().unwrap()) }
}

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-hold-bar-home");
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
    panic!("store never reached the expected state");
}

fn connect(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Recorder>) {
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let rec = Arc::new(Recorder { mock, sent: Mutex::new(Vec::new()) });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(rec.clone(), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump(cx, &store, |s| !s.categories.is_empty() && s.agents.len() >= 4);
    (store, rec)
}

fn agent(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentInfo {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).cloned().unwrap_or_else(|| panic!("no {name}")))
}

/// The chat and its tab-strip toolbar, as the dock shows them.
struct Host {
    chat: Entity<ChatWidget>,
    toolbar: AnyView,
}

impl Render for Host {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().flex().flex_col().child(div().h(px(36.)).flex().child(self.toolbar.clone())).child(div().flex_1().min_h_0().child(self.chat.clone()))
    }
}

fn open(cx: &mut TestAppContext, room: Room) -> (Entity<ChatWidget>, &mut VisualTestContext) {
    let (host, vcx) = cx.add_window_view(|window, cx| {
        let chat = cx.new(|cx| ChatWidget::for_room(room, window, cx));
        let toolbar = chat.read(cx).toolbar().expect("the chat has a toolbar");
        Host { chat, toolbar }
    });
    vcx.simulate_resize(size(px(1000.), px(900.)));
    vcx.run_until_parked();
    let chat = host.read_with(vcx, |h, _| h.chat.clone());
    (chat, vcx)
}

fn refresh(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn drawn(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    refresh(cx);
    cx.debug_bounds(selector).is_some()
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    refresh(cx);
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
}

/// Wait (in the window) until `done` holds for the store.
fn settle(vcx: &mut VisualTestContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..500 {
        vcx.run_until_parked();
        if store.read_with(vcx, |s, _| done(s)) {
            refresh(vcx);
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("store never reached the expected state");
}

/// Waiting for ChatGPT's 5-hour window, resuming in two hours, with `queued` messages parked.
fn limit_hold(queued: usize) -> UsageHold {
    let now = now_ms();
    let mut h = UsageHold::new(ProviderId::OpenAi, SUBSCRIPTION, HoldReason::LimitReached, now);
    h.window = Some("5-hour".into());
    h.until_ms = Some(now + 120 * MINUTE + 30_000);
    h.queued = (0..queued).map(|_| MessageId::new()).collect();
    h
}

fn hold(rec: &Recorder, vcx: &mut VisualTestContext, store: &Entity<AppStore>, agent: AgentId, h: Option<UsageHold>) {
    let held = h.is_some();
    rec.mock.set_hold(agent, h);
    settle(vcx, store, |s| s.is_held(agent) == held);
}

/// A held agent reads "<name> · waiting for ChatGPT's 5-hour limit · resumes at …" ("resumes Tue …" past midnight) in the header, with the Waiting dot,
/// its short state and a meter chip of the window it waits for; without the hold the header is quiet again.
#[gpui::test]
fn the_header_says_what_a_held_agent_waits_for(cx: &mut TestAppContext) {
    let (store, rec) = connect(cx);
    let atlas = agent(&store, cx, "Atlas");
    let (chat, vcx) = open(cx, atlas.room);
    assert_eq!(chat.read_with(vcx, |c, cx| c.header_status(cx)), None, "an idle agent shows no status");
    assert!(!drawn(vcx, HELD));

    hold(&rec, vcx, &store, atlas.id, Some(limit_hold(0)));
    // The hold bar reads the usage status (caps and meters) once, as the store did not yet.
    settle(vcx, &store, |s| s.usage.loaded);
    let status = chat.read_with(vcx, |c, cx| c.header_status(cx)).expect("a held agent has a status");
    assert!(status.starts_with("Atlas · waiting for ChatGPT's 5-hour limit · resumes "), "{status}");
    assert!(!status.contains("(in "), "the header has no countdown: {status}");
    assert!(drawn(vcx, HELD), "the held status is drawn");
    assert!(drawn(vcx, METER), "with the meter of the window it waits for");

    hold(&rec, vcx, &store, atlas.id, None);
    assert_eq!(chat.read_with(vcx, |c, cx| c.header_status(cx)), None);
    assert!(!drawn(vcx, HELD) && !drawn(vcx, METER));
}

/// The hold bar names the limit, the resume time with its countdown and the queued messages; Resume now and Cancel
/// each send their request for the room's agent, and the bar goes when mlcd clears the hold.
#[gpui::test]
fn resume_now_and_cancel_ask_mlcd_and_the_bar_goes_with_the_hold(cx: &mut TestAppContext) {
    let (store, rec) = connect(cx);
    let atlas = agent(&store, cx, "Atlas");
    let (chat, vcx) = open(cx, atlas.room);
    assert!(!drawn(vcx, BAR));
    assert_eq!(chat.read_with(vcx, |c, cx| c.hold_bar_text(cx)), None);

    hold(&rec, vcx, &store, atlas.id, Some(limit_hold(2)));
    let text = chat.read_with(vcx, |c, cx| c.hold_bar_text(cx)).expect("a bar for the held agent");
    assert!(text.starts_with("Waiting for ChatGPT's 5-hour limit · resumes "), "{text}");
    assert!(text.contains("(in 2 h 1 m)"), "the countdown, rounded up to the minute: {text}");
    assert!(text.ends_with(" · 2 messages queued"), "{text}");
    assert!(drawn(vcx, BAR) && drawn(vcx, RESUME) && drawn(vcx, CANCEL));
    assert!(!drawn(vcx, RAISE), "a limit offers Resume now, not Raise cap…");

    rec.take();
    click(vcx, RESUME);
    settle(vcx, &store, |s| !s.is_held(atlas.id));
    assert_eq!(rec.take(), [Request::ResumeHold { agent: Some(atlas.id), provider: None }]);
    assert!(!drawn(vcx, BAR), "the bar goes with the hold");
    assert_eq!(chat.read_with(vcx, |c, cx| c.hold_bar_text(cx)), None);

    hold(&rec, vcx, &store, atlas.id, Some(limit_hold(1)));
    assert!(chat.read_with(vcx, |c, cx| c.hold_bar_text(cx)).unwrap().ends_with(" · 1 message queued"));
    click(vcx, CANCEL);
    settle(vcx, &store, |s| !s.is_held(atlas.id));
    assert_eq!(rec.take(), [Request::CancelHold { agent: Some(atlas.id), provider: None }]);
    assert!(!drawn(vcx, BAR));
}

/// The bar takes the busy line's place: while a turn runs in the room it is not drawn (and the header shows the
/// work); when the turn ends and the agent still waits, it is back.
#[gpui::test]
fn the_bar_is_never_drawn_with_the_busy_line(cx: &mut TestAppContext) {
    let (store, rec) = connect(cx);
    let atlas = agent(&store, cx, "Atlas");
    let (chat, vcx) = open(cx, atlas.room);
    hold(&rec, vcx, &store, atlas.id, Some(limit_hold(0)));
    assert!(drawn(vcx, BAR));

    // A turn streams in the room (its busy line shows) while the hold is still on the agent.
    let held = store.read_with(vcx, |s, _| s.agents[&atlas.id].clone());
    let streaming = Message {
        id: MessageId::new(),
        category: atlas.category,
        room: atlas.room,
        author: Author::Agent(atlas.id),
        created_ms: now_ms(),
        parts: vec![Part::Text { text: "Looking".into() }],
        status: MessageStatus::Streaming,
        place: Default::default(),
    };
    rec.mock.emit(Event::MessageCreated(streaming.clone()));
    rec.mock.emit(Event::AgentUpserted(AgentInfo { state: AgentState::Thinking, ..held.clone() }));
    settle(vcx, &store, |s| s.agents[&atlas.id].state == AgentState::Thinking);
    assert!(chat.read_with(vcx, |c, cx| c.is_streaming(cx)), "the busy line shows");
    assert!(!drawn(vcx, BAR), "never both");
    assert_eq!(chat.read_with(vcx, |c, cx| c.hold_bar_text(cx)), None);
    assert!(!drawn(vcx, HELD), "a running turn wins in the header too");

    // The turn ends; the agent still waits.
    rec.mock.emit(Event::MessageFinished { id: streaming.id, category: atlas.category, room: atlas.room, status: MessageStatus::Complete });
    rec.mock.emit(Event::AgentUpserted(AgentInfo { state: AgentState::Idle, ..held }));
    settle(vcx, &store, |s| s.agents[&atlas.id].state == AgentState::Idle);
    assert!(!chat.read_with(vcx, |c, cx| c.is_streaming(cx)));
    assert!(drawn(vcx, BAR), "the bar is back");
    assert!(drawn(vcx, HELD));
}

/// At its dollar cap the bar offers Raise cap…: a small editor suggests a higher cap, refuses one that is not above
/// what was spent, and saving sets the cap and resumes the agent.
#[gpui::test]
fn raise_cap_sets_a_higher_cap_and_resumes(cx: &mut TestAppContext) {
    let (store, rec) = connect(cx);
    let bolt = agent(&store, cx, "Bolt");
    let (chat, vcx) = open(cx, bolt.room);
    // Bolt has spent $4.62; a $4.00 cap stops it.
    store.update(vcx, |s, cx| s.refresh_usage_status(cx)).detach();
    settle(vcx, &store, |s| s.usage.loaded);
    let task = store.update(vcx, |s, cx| s.set_spend_cap(CapScope::Agent(bolt.id), Some(4_000_000), cx));
    vcx.run_until_parked();
    drop(task);
    settle(vcx, &store, |s| s.cap_of(bolt.id) == Some(4_000_000));
    let mut h = UsageHold::new(ProviderId::Xai, "default", HoldReason::SpendCap, now_ms());
    h.note = Some("Stopped at its $4.00 cap: $4.62 spent".into());
    hold(&rec, vcx, &store, bolt.id, Some(h));
    rec.take();

    assert_eq!(chat.read_with(vcx, |c, cx| c.hold_bar_text(cx)).as_deref(), Some("Stopped at its $4.00 cap ($4.62 spent)"));
    assert!(drawn(vcx, RAISE) && drawn(vcx, CANCEL));
    assert!(!drawn(vcx, RESUME), "Resume now waits for a higher cap");
    let status = chat.read_with(vcx, |c, cx| c.header_status(cx)).unwrap();
    assert_eq!(status, "Bolt · stopped at its $4.00 cap");
    assert!(drawn(vcx, METER), "the header shows its dollars against the cap");

    click(vcx, RAISE);
    assert!(drawn(vcx, EDITOR), "the editor opens under the words");
    let input = |vcx: &mut VisualTestContext, text: &str| {
        let field = chat.read_with(vcx, |c, _| c.cap_input());
        field.update(vcx, |f, cx| f.set_text(text, cx));
        vcx.run_until_parked();
    };
    let field = chat.read_with(vcx, |c, _| c.cap_input());
    assert_eq!(field.read_with(vcx, |f, _| f.text().to_string()), "8.00", "twice the old cap, in whole dollars");

    input(vcx, "4.50");
    click(vcx, SAVE);
    assert_eq!(chat.read_with(vcx, |c, _| c.cap_error()).as_deref(), Some("Pick more than the $4.62 already spent."));
    input(vcx, "lots");
    click(vcx, SAVE);
    assert_eq!(chat.read_with(vcx, |c, _| c.cap_error()).as_deref(), Some("Type an amount in dollars, like 10 or 12.50."));
    assert!(rec.take().is_empty(), "nothing was sent for a refused cap");

    input(vcx, "$12.50");
    click(vcx, SAVE);
    settle(vcx, &store, |s| !s.is_held(bolt.id));
    assert_eq!(rec.take(), [
        Request::SetSpendCap { scope: CapScope::Agent(bolt.id), micro_usd: Some(12_500_000) },
        Request::ResumeHold { agent: Some(bolt.id), provider: None },
    ]);
    assert!(!drawn(vcx, BAR) && !drawn(vcx, EDITOR));
}

/// A text-only model gets a line above the composer for what it cannot open: who describes the image, that the
/// PDF's text is extracted, and the fix when nobody can open the audio. A model that sees images gets none.
#[gpui::test]
fn the_attach_hint_says_who_opens_files_for_a_text_only_agent(cx: &mut TestAppContext) {
    let (store, _rec) = connect(cx);
    let iris = agent(&store, cx, "Iris");
    assert_eq!(iris.spec.model, "echo", "the mock's echo reads text only");
    let (chat, vcx) = open(cx, iris.room);
    let hint = |vcx: &mut VisualTestContext| {
        for _ in 0..200 {
            vcx.run_until_parked();
            refresh(vcx);
            if let Some(h) = chat.read_with(vcx, |c, cx| c.attachment_hint(cx)) {
                return Some(h);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    };
    assert!(!drawn(vcx, HINT));

    chat.update(vcx, |c, cx| c.attach_bytes("shot.png".into(), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec(), cx));
    let text = hint(vcx).expect("a hint for the image");
    assert_eq!(text, "The image will be described by Gemini 3.5 Flash (Google Vertex), the vision helper");
    assert!(drawn(vcx, HINT));

    chat.update(vcx, |c, cx| c.attach_bytes("spec.pdf".into(), b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n".to_vec(), cx));
    vcx.run_until_parked();
    let text = hint(vcx).unwrap();
    assert_eq!(text, "The image will be described by Gemini 3.5 Flash (Google Vertex), the vision helper · Text will be extracted from the PDF");

    // No audio helper: nobody can open the recording, and the line says where to fix it.
    let off = store.update(vcx, |s, cx| s.set_audio_helper(HelperChoice::Off, cx));
    vcx.run_until_parked();
    drop(off);
    chat.update(vcx, |c, cx| c.attach_bytes("memo.mp3".into(), b"ID3\x04\0\0\0\0\0\0".to_vec(), cx));
    let mut text = String::new();
    for _ in 0..200 {
        text = hint(vcx).unwrap();
        if text.contains("audio") {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(text.ends_with("This agent cannot open audio: choose an audio helper in Settings → Models"), "{text}");

    // Atlas's GPT-5 Codex sees images itself: no hint.
    let atlas = agent(&store, cx, "Atlas");
    let (chat, vcx) = open(cx, atlas.room);
    chat.update(vcx, |c, cx| c.attach_bytes("shot.png".into(), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec(), cx));
    for _ in 0..50 {
        vcx.run_until_parked();
        refresh(vcx);
    }
    assert_eq!(chat.read_with(vcx, |c, cx| c.attachment_hint(cx)), None);
    assert!(!drawn(vcx, HINT));
}

/// The hold bar fits every pane the chat can be (its smallest is 352 x 320): inside it, above the composer's box,
/// with both buttons inside the bar; in a narrow pane the buttons go under the words, in a short one it is one line.
#[gpui::test]
fn the_hold_bar_fits_short_and_narrow_windows(cx: &mut TestAppContext) {
    let (store, rec) = connect(cx);
    let atlas = agent(&store, cx, "Atlas");
    // The chat alone, as the review panel's layout test has it: the window is the pane.
    let (_chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(atlas.room, window, cx));
    vcx.simulate_resize(size(px(900.), px(800.)));
    vcx.run_until_parked();
    hold(&rec, vcx, &store, atlas.id, Some(limit_hold(3)));
    for w in [352., 900.] {
        for h in [320., 360., 520., 800., 1400.] {
            vcx.simulate_resize(size(px(w), px(h)));
            vcx.run_until_parked();
            refresh(vcx);
            refresh(vcx);
            let bar = vcx.debug_bounds(BAR).unwrap_or_else(|| panic!("the bar is drawn at {w}x{h}"));
            let composer = vcx.debug_bounds("chat-composer").expect("the composer is drawn");
            let (top, bottom) = (f32::from(bar.origin.y), f32::from(bar.origin.y + bar.size.height));
            assert!(top >= 0. && bottom <= h, "bar {top}..{bottom} inside a window of {h}");
            assert!(f32::from(bar.origin.x) >= 0. && f32::from(bar.origin.x + bar.size.width) <= w + 0.5, "bar inside the width {w}: {bar:?}");
            assert!(f32::from(composer.origin.y + composer.size.height) <= h + 0.5, "the composer stays in the window: {composer:?}");
            for button in [RESUME, CANCEL] {
                let b = vcx.debug_bounds(button).unwrap_or_else(|| panic!("{button} drawn at {w}x{h}"));
                let inside = b.origin.x >= bar.origin.x
                    && b.origin.y >= bar.origin.y
                    && b.origin.x + b.size.width <= bar.origin.x + bar.size.width + px(0.5)
                    && b.origin.y + b.size.height <= bar.origin.y + bar.size.height + px(0.5);
                assert!(inside, "{button} {b:?} inside the bar {bar:?} at {w}x{h}");
            }
            let resume = vcx.debug_bounds(RESUME).unwrap();
            let one_line = h < 410.;
            if one_line {
                assert!(bar.size.height < px(40.), "short: one line, {bar:?} at {w}x{h}");
            } else if w < 530. {
                assert!(resume.origin.y > bar.origin.y + px(20.), "narrow: the buttons go under the words at {w}x{h}");
            } else {
                assert!(resume.origin.y < bar.origin.y + px(20.), "wide: the buttons end the words' line at {w}x{h}");
            }
            assert!(bar.origin.y + bar.size.height <= composer.origin.y + composer.size.height, "the bar is above the box");
        }
    }
}
