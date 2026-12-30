//! The layout of the chat at every pane size: its parts stay in order, apart and inside the pane, in the FIRST frame drawn
//! at a new size as well as once the frames have settled, and the composer is never pushed out of the pane.

use gpui::{TestAppContext, WeakEntity};
use mlc_protocol::usage::{HoldReason, SUBSCRIPTION, UsageHold};
use mlc_ui_kit::sweep::{Findings, Region, Rig, TOL, mount_pane, sizes};
use mlc_ui_kit::test_scene::{a11y_on, pause, wheel};

use super::scroll_tests::{decision, lines, plan, request, row_in_view};
use super::toolbar::{HELD_STATUS_SELECTOR, HOLD_METER_SELECTOR};
use super::*;
use crate::test_stage::{Script, Stage, across, agent, compare_frames, controls, flick, leak, pump, start, start_with_a_line, text};

const WIDTHS: [f32; 9] = [1400., 1000., 700., 540., 520., 440., 400., 352., 320.];
const HEIGHTS: [f32; 9] = [900., 700., 500., 420., 400., 330., 270., 230., 200.];

/// What is on screen besides a transcript of thirty messages.
#[derive(Clone, Copy, Debug, Default)]
struct Look {
    /// Plans that wait for the owner.
    cards: usize,
    /// Permission requests that no message shows, each with a long command.
    asks: usize,
    /// A merge of the agent's branch, whose name is long, waits while the agent is at rest.
    merge: bool,
    /// Lines of the draft.
    draft: usize,
    /// Attached files with long names, the last one refused.
    files: usize,
    /// An error, a long answer to a command and the notices of a posted message.
    said: bool,
    /// The agent waits for its usage limit.
    hold: bool,
    /// The agent stands at its dollar cap, and the editor to raise it is open.
    cap: bool,
    /// The answer to a command asks for one more click.
    confirm: bool,
    /// "Show in chat" is on: next steps above the box.
    steps: bool,
    /// The room's delivery queue is paused.
    queue: bool,
    /// The Trajectory tab.
    trajectory: bool,
    /// The agent runs a model without facts, with its thinking turned off: the longest the model button says.
    thinking: bool,
    /// The connection to the daemon is lost.
    offline: bool,
}

/// A merge of `a`'s branch into another one, that waits.
fn pending_merge(a: &AgentInfo) -> PendingMerge {
    PendingMerge {
        id: "4d2c".into(),
        into: "agent/another-one-with-a-long-name".into(),
        from: Some(a.branch.clone()),
        ours: ChangesetId([1; 32]),
        theirs: ChangesetId([2; 32]),
        author: Author::Human,
        message: "merge".into(),
        created_ms: 0,
        files: vec![ConflictFile { path: "a.rs".into(), candidates: vec![], decision: None, question: None }],
        combined: vec![],
    }
}

/// A stage with everything a [`Look`] needs; [`Set::mount`] shows it.
struct Set {
    store: Entity<AppStore>,
    stage: Arc<Stage>,
    agent: AgentInfo,
    look: Look,
    /// Keeps the room's history when a chat goes: the store would announce that it let go of it, and the window would draw
    /// once more after the one frame a test wants to look at.
    _interest: RoomInterest,
}

impl Set {
    fn new(cx: &mut TestAppContext, look: Look) -> Self {
        let (store, stage) = if look.offline { start_with_a_line(cx) } else { start(cx) };
        // The seeded project: Bolt has spent $4.62.
        let a = agent(&store, cx, if look.cap { "Bolt" } else { "Atlas" });
        let mut s = Script::new(a.category, a.room);
        s.chatter(30);
        s.say(Author::Agent(a.id), text("Done: the parser handles `xargs` wrappers now."));
        stage.history(a.room, s.messages);
        Self::stage(&stage, &store, &a, look);
        store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
        for i in 0..look.asks {
            stage.mock.emit(Event::PermissionRequested(PermissionRequest { signature: format!("bash {i}"), ..request(a.id, a.category, format!("echo {i}\n{}", lines(14))) }));
        }
        if look.cap {
            store.update(cx, |s, cx| s.refresh_usage_status(cx)).detach();
            store.update(cx, |s, cx| s.set_spend_cap(mlc_protocol::usage::CapScope::Agent(a.id), Some(4_000_000), cx)).detach();
            stage.mock.set_hold(a.id, Some(UsageHold::new(ProviderId::Xai, "default", HoldReason::SpendCap, now_ms())));
            pump(cx, |cx| store.read_with(cx, |s, _| s.usage.loaded && s.cap_of(a.id) == Some(4_000_000)));
        }
        if look.thinking {
            let spec = AgentSpec { model: "a-model-that-no-list-knows".into(), reasoning_effort: Some("none".into()), ..a.spec.clone() };
            stage.mock.emit(Event::AgentUpserted(AgentInfo { spec, ..a.clone() }));
            pump(cx, |cx| store.read_with(cx, |s, _| s.agents[&a.id].spec.reasoning_effort.is_some()));
        }
        if look.merge {
            stage.mock.emit(Event::MergePending { category: a.category, merge: pending_merge(&a) });
            pump(cx, |cx| store.read_with(cx, |s, _| s.merges_for_room(a.room).len() == 1));
        }
        if look.hold {
            let mut h = UsageHold::new(ProviderId::OpenAi, SUBSCRIPTION, HoldReason::LimitReached, now_ms());
            h.window = Some("5-hour".into());
            h.until_ms = Some(now_ms() + 7_230_000);
            h.queued = vec![MessageId::new(); 3];
            stage.mock.set_hold(a.id, Some(h));
        }
        pump(cx, |cx| {
            store.read_with(cx, |s, _| s.pending_decisions_in(a.room).len() == look.cards && s.is_held(a.id) == (look.hold || look.cap) && s.permissions.values().filter(|p| p.agent == a.id).count() >= look.asks)
        });
        let interest = store.update(cx, |s, cx| s.watch_room(a.room, cx));
        Self { store, stage, agent: a, look, _interest: interest }
    }

    /// What the daemon answers.
    fn stage(stage: &Stage, _store: &Entity<AppStore>, a: &AgentInfo, look: Look) {
        let cards: Vec<Decision> = (0..look.cards).map(|i| decision(a, DecisionKind::Plan { plan: plan(&format!("rewrite the parser, part {i}, with a goal that is a good deal longer than the bar is wide")) }, i as u64)).collect();
        stage.answer(move |r| matches!(r, Request::ListDecisions { .. }).then(|| Ok(Response::OwnerDecisions(cards.clone()))));
        if look.steps {
            stage.answer(|r| matches!(r, Request::GetSetting { key } if key == "ui.show_next_steps").then(|| Ok(Response::Setting(Some(json!(true))))));
        }
        let switch = lifecycle::AgentSwitch {
            status: AgentStatusEntry { agent: a.clone(), lifecycle: Lifecycle::Busy, current_task: None, last_active_ms: 1, resident: true, builtin: false },
            outcome: lifecycle::SwitchOutcome::NeedsConfirm { reason: "It is in the middle of a turn: what it is doing now would be lost.".into() },
        };
        stage.answer(move |r| matches!(r, Request::AgentOff { .. }).then(|| Ok(Response::AgentSwitched(switch.clone()))));
        let entry = AgentStatusEntry { agent: a.clone(), lifecycle: Lifecycle::OnlineIdle, current_task: None, last_active_ms: 1, resident: false, builtin: false };
        stage.answer(move |r| matches!(r, Request::AgentStatus { .. }).then(|| Ok(Response::AgentStatuses(vec![entry.clone(); 30]))));
        let message = Message { id: MessageId::new(), category: a.category, room: a.room, author: Author::Human, created_ms: 1, parts: text("hi"), status: MessageStatus::Complete, place: Default::default() };
        let mentions = vec![
            mention::MentionOutcome::Unknown { name: "nobody".into(), error: "no agent of this project is called @nobody".into() },
            mention::MentionOutcome::Offline { agent: a.id, name: a.spec.name.clone(), lifecycle: Lifecycle::Offline },
        ];
        stage.answer(move |r| {
            matches!(r, Request::PostMessage { .. }).then(|| Ok(Response::Posted(mention::PostResult { message: message.clone(), mentions: mentions.clone(), route: routing::RouteOutcome::Addressed })))
        });
    }

    /// The chat in a pane of 1000 by 700, cached as the dock does it.
    fn mount<'a>(&self, cx: &'a mut TestAppContext) -> (Rig<'a>, WeakEntity<ChatWidget>) {
        let (room, look) = (self.agent.room, self.look);
        let (mut rig, chat) = mount_pane(cx, true, |window, cx| cx.new(|cx| ChatWidget::for_room(room, window, cx)));
        rig.resize(1000., 700.);
        // Paused only once everything is said: a paused queue keeps messages to itself.
        self.store.update(rig.cx, |s, cx| s.pause_queue(room, false, cx));
        pump(rig.cx, |cx| self.store.read_with(cx, |s, _| s.history(room).is_some_and(|h| h.load == LoadState::Loaded)));
        if look.said {
            chat.update(rig.cx, |c, cx| {
                c.submit_composer("hello @nobody".into(), cx);
                c.submit_composer("/agent status".into(), cx);
            })
            .unwrap();
            pump(rig.cx, |cx| chat.read_with(cx, |c, _| c.notices().len() == 2 && matches!(c.command_outcome(), Some(o) if matches!(o.status, CommandStatus::Done(_)))).unwrap());
        }
        if look.confirm {
            chat.update(rig.cx, |c, cx| c.submit_composer(format!("/agent off @{}", self.agent.spec.name.to_lowercase()), cx)).unwrap();
            pump(rig.cx, |cx| chat.read_with(cx, |c, _| matches!(c.command_outcome(), Some(o) if matches!(o.status, CommandStatus::Done(_)))).unwrap());
        }
        if look.cap {
            chat.update_in(rig.cx, |c, window, cx| c.open_cap_editor(window, cx)).unwrap();
            // The focus must not go with the chat: the window would draw once more without it.
            rig.cx.update(|window, cx| window.blur(cx));
        }
        self.store.update(rig.cx, |s, cx| s.pause_queue(room, look.queue, cx));
        chat.update(rig.cx, |c, cx| {
            if look.said {
                c.error = Some("Could not change the model: the provider refused it, and said why at some length, as providers do".into());
            }
            for i in 0..look.files {
                if i + 1 == look.files {
                    c.attach_paths(vec!["/nowhere/a-file-that-is-gone-and-had-a-long-name-while-it-was-there.txt".into()], cx);
                } else {
                    c.attach_bytes(format!("the-report-of-the-day-with-everything-in-it-{i}.txt"), b"hello".to_vec(), cx);
                }
            }
            if look.draft > 0 {
                c.composer.update(cx, |c, cx| {
                    c.set_text(lines(look.draft), cx);
                    c.move_cursor_to_end(cx);
                });
            }
            if look.trajectory {
                c.set_tab(ChatTab::Trajectory, cx);
            }
            cx.notify();
        })
        .unwrap();
        pump(rig.cx, |cx| chat.read_with(cx, |c, _| !c.pending_attachments().iter().any(|a| a.state == AttachmentState::Uploading)).unwrap());
        if look.offline {
            self.stage.cut();
            pump(rig.cx, |cx| self.store.read_with(cx, |s, _| !s.connection.is_connected()));
        }
        a11y_on(rig.cx);
        rig.resize(1001., 700.);
        rig.resize(1000., 700.);
        (rig, chat)
    }
}

/// The parts of the page, top to bottom, and what the one with the waiting things holds (it scrolls).
const SECTIONS: [&str; 4] = [TRANSCRIPT, "chat-waiting", "chat-notes", "chat-composer"];
const TRANSCRIPT: &str = "chat-transcript";
const WAITING: [&str; 4] = [PENDING_CARDS_SELECTOR, "chat-loose", MERGE_SELECTOR, AWAY_SELECTOR];
/// The controls under the text, left to right.
const CONTROLS: [&str; 9] = ["chat-attach", "prompt-button", "chat-mode", "chat-tokens", "chat-offline", "chat-effort", "chat-effort-chip", "model-picker", "chat-send"];
/// What the model button holds, left to right.
const MODEL: [&str; 4] = ["model-icon", "model-name", "model-effort", "model-account"];

/// Everything that has a name, in the last frame.
fn parts(rig: &mut Rig) -> Vec<Region> {
    let mut names: Vec<&'static str> = SECTIONS.iter().chain(&WAITING).chain(&CONTROLS).chain(&MODEL).copied().collect();
    names.extend(["chat-hold-bar", "chat-hold-resume", "chat-hold-cancel", "chat-error", "chat-command", "chat-attach-hint", "outbox-status", "queue-toggle-quick"]);
    names.extend(["chat-box", "chat-files", "chat-field", "chat-controls", "activity-panel", "activity-controls"]);
    for (prefix, n) in [("chat-notice", 3), ("next-step", 3), ("chat-file", 8)] {
        names.extend((0..n).map(|i| leak(format!("{prefix}-{i}"))));
    }
    rig.regions(&names)
}

/// What has to hold in any frame of any size.
fn check(rig: &mut Rig, case: &str, found: &mut Findings) {
    let Some(root) = rig.region("chat-root") else { return found.push("root", format!("{case}: the chat is not drawn")) };
    let sections = rig.regions(&SECTIONS);
    found.stacked(case, &sections);
    for s in &sections {
        found.inside(case, s, &root);
        found.check("height", s.height() >= 20., || format!("{case}: {} has no room for a line ({:.1} px)", s.describe(), s.height()));
    }
    let waiting = rig.regions(&WAITING);
    assert_eq!(waiting.is_empty(), rig.region("chat-waiting").is_none(), "{case}: what waits is in its part of the page");
    found.stacked(case, &waiting);
    if let (Some(first), Some(all)) = (waiting.first(), rig.region("chat-waiting")) {
        found.check("scrolled", (first.top() - all.top()).abs() < 12., || format!("{case}: {} starts where {} does", first.describe(), all.describe()));
        for part in &waiting {
            across(found, case, part, &all);
        }
    }
    let get = |rig: &mut Rig, name: &str| rig.region(name).unwrap_or_else(|| panic!("{case}: `{name}` is not drawn"));
    let transcript = get(rig, TRANSCRIPT);
    found.check("transcript", transcript.height() >= (root.height() * 0.15).min(60.) - TOL, || format!("{case}: only {:.1} px are left for {}", transcript.height(), transcript.describe()));

    // The box: files, text, controls, in this order and in it.
    let (composer, card) = (get(rig, "chat-composer"), get(rig, "chat-box"));
    found.inside(case, &card, &composer);
    let inner = rig.regions(&["chat-files", "chat-field", "chat-controls"]);
    found.stacked(case, &inner);
    for part in &inner {
        found.inside(case, part, &card);
        found.check("height", part.height() >= 20., || format!("{case}: {} has no room for a line ({:.1} px)", part.describe(), part.height()));
    }
    let short = root.height() < COMPACT_HEIGHT;
    let field = get(rig, "chat-field");
    found.check("field", field.height() >= if short { 24. } else { 42. } - TOL, || format!("{case}: {} is low ({:.1} px)", field.describe(), field.height()));
    let under = composer.bottom() - card.bottom();
    found.check("box", (under - if short { 8. } else { 20. }).abs() <= TOL, || format!("{case}: {under:.1} px are left under {}", card.describe()));

    // The row of controls, and what the model button holds.
    let under = get(rig, "chat-controls");
    let row = rig.regions(&CONTROLS);
    found.beside(case, &row);
    for r in &row {
        found.inside(case, r, &under);
    }
    if let Some(button) = rig.region("model-picker") {
        let model = rig.regions(&MODEL);
        found.beside(case, &model);
        for r in &model {
            across(found, case, r, &button);
        }
        let name = get(rig, "model-name");
        found.check("name", name.width() >= 20., || format!("{case}: {} shows nothing of the name", name.describe()));
    }

    let editor = rig.regions(&["chat-cap-field", "chat-cap-save", "chat-cap-close"]);
    found.disjoint(case, &editor);
    found.disjoint(case, &rig.regions(&["chat-confirm-off", "chat-confirm-cancel"]));

    // Nothing one can press is wider than the column, in a card, a line or the box.
    for control in controls(rig) {
        across(found, case, &control, &composer);
    }

    // Lines above the box, chips in it and cards: as wide as there is room.
    let lines = ["chat-hold-bar", "chat-error", "chat-command", "chat-attach-hint", "outbox-status", "queue-toggle-quick", "chat-notice-0", "chat-notice-1", "next-step-0", "next-step-1", "next-step-2"];
    for line in rig.regions(&lines) {
        across(found, case, &line, &composer);
    }
    found.beside(case, &rig.regions(&["next-step-0", "next-step-1", "next-step-2"]));
    found.beside(case, &rig.regions(&["outbox-status", "queue-toggle-quick"]));
    if let Some(bar) = rig.region("chat-hold-bar") {
        for button in rig.regions(&["chat-hold-resume", "chat-hold-cancel"]) {
            found.inside(case, &button, &bar);
        }
    }
    if let Some(files) = rig.region("chat-files") {
        for chip in rig.indexed("chat-file-", 8) {
            across(found, case, &chip, &files);
        }
    }
    let review = leak(review_selector("plan"));
    if let (Some(button), Some(cards)) = (rig.region(review), rig.region(PENDING_CARDS_SELECTOR)) {
        across(found, case, &button, &cards);
    }
}

const PLAIN: Look = Look {
    cards: 0,
    asks: 0,
    merge: false,
    draft: 0,
    files: 0,
    said: false,
    hold: false,
    cap: false,
    confirm: false,
    steps: false,
    queue: false,
    trajectory: false,
    thinking: false,
    offline: false,
};

fn looks() -> Vec<(&'static str, Look)> {
    vec![
        ("plain", PLAIN),
        ("a long draft", Look { draft: 16, ..PLAIN }),
        ("cards", Look { cards: 5, ..PLAIN }),
        ("permissions", Look { asks: 2, ..PLAIN }),
        ("a merge", Look { merge: true, ..PLAIN }),
        ("all that waits", Look { cards: 5, asks: 2, merge: true, ..PLAIN }),
        ("files", Look { files: 6, ..PLAIN }),
        ("answers", Look { said: true, ..PLAIN }),
        ("a hold", Look { hold: true, steps: true, queue: true, ..PLAIN }),
        ("a cap", Look { cap: true, ..PLAIN }),
        ("a question", Look { confirm: true, ..PLAIN }),
        ("steps", Look { steps: true, ..PLAIN }),
        ("everything", Look { cards: 5, asks: 2, merge: true, draft: 16, files: 6, said: true, hold: true, steps: true, queue: true, ..PLAIN }),
        ("trajectory", Look { trajectory: true, ..PLAIN }),
        ("thinking", Look { thinking: true, ..PLAIN }),
        ("offline", Look { offline: true, ..PLAIN }),
    ]
}

/// The settled frame of every size, with everything the chat can show and at both ends of the text size.
#[gpui::test]
fn the_parts_of_the_chat_stay_apart_and_in_the_pane_at_every_size(cx: &mut TestAppContext) {
    let mut found = Findings::default();
    for zoom in [0, 4] {
        for (name, look) in looks() {
            let set = Set::new(cx, look);
            cx.set_global(mlc_ui_theme::Theme::desktop(zoom, false));
            let (mut rig, _chat) = set.mount(cx);
            for (shown, part) in [(look.cap, "chat-cap-field"), (look.confirm, "chat-confirm-off"), (look.offline, "chat-offline"), (look.files > 0, "chat-files"), (look.thinking, "model-effort")] {
                assert!(!shown || rig.region(part).is_some(), "{name}: it shows `{part}`");
            }
            for (w, h) in sizes(&WIDTHS, &HEIGHTS) {
                rig.resize(w, h);
                check(&mut rig, &format!("{name} zoom {zoom} {w}x{h}"), &mut found);
            }
        }
    }
    found.assert_clean("the chat, settled");
}

/// The FIRST frame of a new size is the frame the size settles at: nothing waits for a measurement.
#[gpui::test]
fn the_first_frame_of_a_new_size_is_already_right(cx: &mut TestAppContext) {
    let mut found = Findings::default();
    for (name, look) in looks() {
        let set = Set::new(cx, look);
        for (w, h) in [(700., 700.), (520., 700.), (400., 700.), (352., 270.), (1000., 400.), (1000., 330.), (400., 300.)] {
            let case = format!("{name} 1000x700 -> {w}x{h}");
            let settled = {
                let (mut rig, _chat) = set.mount(cx);
                rig.resize(w, h);
                parts(&mut rig)
            };
            let (mut rig, _) = set.mount(cx);
            rig.resize_first_frame(w, h);
            check(&mut rig, &case, &mut found);
            compare_frames(&case, &settled, &parts(&mut rig), &mut found);
        }
        // And back up again: from the smallest pane to a wide one.
        let case = format!("{name} 352x270 -> 1000x700");
        let settled = {
            let (mut rig, _chat) = set.mount(cx);
            parts(&mut rig)
        };
        let (mut rig, _) = set.mount(cx);
        rig.resize(352., 270.);
        rig.resize_first_frame(1000., 700.);
        check(&mut rig, &case, &mut found);
        compare_frames(&case, &settled, &parts(&mut rig), &mut found);
    }
    found.assert_clean("the chat, first frame");
}

/// A resize is not a reason for the chat to draw itself once more: what depends on the size is decided while drawing.
#[gpui::test]
fn resizing_never_makes_the_chat_notify_itself(cx: &mut TestAppContext) {
    let set = Set::new(cx, Look { cards: 2, steps: true, ..PLAIN });
    let (mut rig, chat) = set.mount(cx);
    let entity = chat.upgrade().unwrap();
    let count = Rc::new(std::cell::Cell::new(0));
    let seen = count.clone();
    let _watch = rig.cx.update(|_, cx| cx.observe(&entity, move |_, _| seen.set(seen.get() + 1)));
    for (w, h) in sizes(&[1400., 520., 352., 700.], &[900., 330., 200., 500.]) {
        rig.resize(w, h);
        assert_eq!(count.get(), 0, "at {w}x{h}");
    }
}

/// The Trajectory tab: the panel of the agent gives way (it scrolls), the filters and the steps keep their place, and none of
/// them is painted over the box.
#[gpui::test]
fn the_steps_keep_their_place_under_the_agents_panel(cx: &mut TestAppContext) {
    let mut found = Findings::default();
    let set = Set::new(cx, Look { trajectory: true, ..PLAIN });
    let (mut rig, chat) = set.mount(cx);
    for (w, h) in sizes(&WIDTHS, &HEIGHTS) {
        rig.resize(w, h);
        let case = format!("{w}x{h}");
        let area = rig.region(TRANSCRIPT).unwrap();
        let mut stack = rig.regions(&["activity-panel", "activity-controls"]);
        assert_eq!(stack.len(), 2, "{case}: the panel and the filters are drawn");
        stack.push(Region { name: "the steps".into(), bounds: chat.read_with(rig.cx, |c, _| c.traj_list.viewport_bounds()).unwrap() });
        found.stacked(&case, &stack);
        for part in &stack {
            found.inside(&case, part, &area);
        }
        let steps = stack[2].height();
        found.check("steps", steps >= (area.height() * 0.3).min(120.), || format!("{case}: {steps:.1} px for the steps in {}", area.describe()));
    }
    found.assert_clean("the Trajectory tab");
}

/// Next steps are offered while the end of the transcript is in view, and they take height from it. That must not decide
/// whether they are offered: the two chased each other forever when the transcript was scrolled up a little.
#[gpui::test]
fn the_next_steps_do_not_chase_the_end_of_the_transcript(cx: &mut TestAppContext) {
    let set = Set::new(cx, Look { steps: true, ..PLAIN });
    let (mut rig, chat) = set.mount(cx);
    let entity = chat.upgrade().unwrap();
    let count = Rc::new(std::cell::Cell::new(0));
    let seen = count.clone();
    let _watch = rig.cx.update(|_, cx| {
        cx.observe(&entity, move |_, _| {
            seen.set(seen.get() + 1);
            assert!(seen.get() < 50, "the chat notifies itself forever");
        })
    });
    let y = |rig: &mut Rig, row: usize| rig.region(&format!("{ROW_SELECTOR}-{row}")).expect("the row is in view").top();
    assert!(rig.region("next-step-0").is_some(), "they are offered at the end");
    // Up in steps of every size, and back down to the end: each step moves the transcript by exactly that much.
    for step in [3., 7., 10., 6., 2., 9., 45.] {
        for up in [step, step, step, -step, -step] {
            count.set(0);
            pause(rig.cx);
            let row = row_in_view(&entity, rig.cx);
            let before = y(&mut rig, row);
            rig.cx.simulate_event(wheel(500., 200., up));
            rig.cx.run_until_parked();
            assert_eq!(y(&mut rig, row) - before, up, "a scroll by {up} px in steps of {step}");
            assert!(count.get() <= 3, "{} notifications for one event", count.get());
        }
        pause(rig.cx);
        rig.cx.simulate_event(wheel(500., 200., -5000.));
        rig.cx.run_until_parked();
        assert!(rig.region("next-step-0").is_some(), "back at the end they are offered again");
        assert!(chat.read_with(rig.cx, |c, _| c.list.is_following_tail()).unwrap());
    }
    // Far from the end they go away, and the way back is offered.
    pause(rig.cx);
    rig.cx.simulate_event(wheel(500., 200., 400.));
    rig.cx.run_until_parked();
    assert!(rig.region("next-step-0").is_none() && rig.region(JUMP_SELECTOR).is_some());
}

/// What the row of controls gives up as the pane gets narrower: the token count, the name of the mode, the slider of the
/// effort (then the level's name on its chip, then the chip), and only then "Not connected" is cut. Where the model button
/// says the effort, the model's name is down to its first letters before that is cut.
#[gpui::test]
fn the_row_of_controls_gives_up_what_matters_least_first(cx: &mut TestAppContext) {
    for (look, part) in [(Look { offline: true, ..PLAIN }, "chat-offline"), (Look { thinking: true, ..PLAIN }, "model-effort")] {
        let set = Set::new(cx, look);
        let (mut rig, _chat) = set.mount(cx);
        let width = |rig: &mut Rig, part: &str| rig.region(part).map_or(0., |r| r.width());
        let icon_alone = 50.;
        rig.resize(1000., 700.);
        assert!(width(&mut rig, part) > 60., "{look:?}: a pane with room for it");
        // The mode is named too, but where "Not connected" and the slider of the effort take its place.
        assert!(look.offline || width(&mut rig, "chat-mode") > icon_alone, "{look:?}: a pane with room for all of it");
        assert_eq!(rig.region("chat-effort").is_some(), look.offline, "{look:?}: the slider, where the model's levels are known");
        rig.resize(COMPACT_WIDTH - 1., 700.);
        let whole = width(&mut rig, part);
        let mut cut = 0;
        for w in (320..COMPACT_WIDTH as i32).step_by(4) {
            rig.resize(w as f32, 700.);
            let (shown, mode, name) = (width(&mut rig, part), width(&mut rig, "chat-mode"), width(&mut rig, "model-name"));
            if shown < whole - TOL {
                cut += 1;
                assert!(mode < icon_alone && rig.region("chat-tokens").is_none(), "{w}: `{part}` has {shown} of {whole} px next to a mode of {mode}");
                assert!(rig.region("chat-effort").is_none() && rig.region("chat-effort-chip").is_none(), "{w}: `{part}` has {shown} of {whole} px next to the effort");
                assert!(look.offline || name < 27., "{w}: `{part}` has {shown} of {whole} px next to a name of {name}");
            }
        }
        assert!(cut > 0, "{look:?}: it is cut in the narrowest panes");
    }
}

/// Where the effort stands in that order. From the widest pane to the narrowest it only ever gets smaller (slider, chip with
/// the level's name, its icon, nothing), the model button keeps what it needs beside it, and the slider goes only when the
/// name of the mode and the token count are gone.
#[gpui::test]
fn the_effort_gives_way_after_the_mode_and_before_the_model(cx: &mut TestAppContext) {
    for look in [PLAIN, Look { offline: true, ..PLAIN }] {
        let set = Set::new(cx, look);
        let (mut rig, _chat) = set.mount(cx);
        let mut seen = std::collections::BTreeSet::new();
        // A compact pane has other gaps and paddings: each range has its own steps.
        for range in [320..COMPACT_WIDTH as i32, COMPACT_WIDTH as i32..1000] {
            // The form of the pane before (3: the slider), and whether the mode or the tokens were named in it.
            let mut wider: Option<(i32, bool)> = None;
            for w in range.rev() {
                rig.resize(w as f32, 700.);
                let chip = rig.region("chat-effort-chip").map(|r| r.width());
                let form = if rig.region("chat-effort").is_some() { 3 } else { chip.map_or(0, |w| if w > 33. { 2 } else { 1 }) };
                let named = rig.region("chat-mode").unwrap().width() > 50. || rig.region("chat-tokens").is_some();
                if let Some((before, was_named)) = wider {
                    assert!(form <= before, "{look:?} {w}: form {form} in a narrower pane than form {before}");
                    assert!(form == before || !was_named, "{look:?} {w}: form {before} became {form} next to the mode's name");
                }
                assert!(form >= 2 || !named, "{look:?} {w}: the mode is named and the effort is not");
                let (button, name) = (rig.region("model-picker").unwrap(), rig.region("model-name").unwrap());
                assert!(name.right() <= button.right() + TOL && name.width() >= 20., "{look:?} {w}: {} in {}", name.describe(), button.describe());
                seen.insert(form);
                wider = Some((form, named));
            }
        }
        // Connected, the icon always has room; next to "Not connected" the effort (it cannot be changed then) goes entirely.
        assert_eq!(seen.into_iter().collect::<Vec<_>>(), if look.offline { vec![0, 1, 2, 3] } else { vec![1, 2, 3] }, "{look:?}");
    }
}

/// What waits for the owner and what was said give way in a short pane, and what is out of view is a flick of the wheel
/// away: the last card can be opened, the last line of a long answer be read.
#[gpui::test]
fn what_gives_way_can_be_scrolled_to(cx: &mut TestAppContext) {
    let set = Set::new(cx, Look { cards: 3, asks: 1, said: true, ..PLAIN });
    let (mut rig, chat) = set.mount(cx);
    rig.resize(500., 420.);
    let (transcript, composer) = (rig.region(TRANSCRIPT).unwrap(), rig.region("chat-composer").unwrap());

    // The answer lists thirty agents.
    let (notes, answer) = (rig.region("chat-notes").unwrap(), rig.region("chat-command").unwrap());
    assert!(answer.bottom() > notes.bottom() + 300., "{} is longer than {}", answer.describe(), notes.describe());
    flick(&mut rig, "chat-notes", -5000.);
    let last = rig.region("chat-notice-1").unwrap();
    assert!(last.top() >= notes.top() - TOL && last.bottom() <= notes.bottom() + TOL, "its end and what is under it are in view: {} in {}", last.describe(), notes.describe());

    // The bars of the cards, over the permission request.
    let waiting = rig.region("chat-waiting").unwrap();
    let loose = rig.region("chat-loose").unwrap();
    assert!(loose.bottom() > waiting.bottom() + 20., "{} does not fit {}", loose.describe(), waiting.describe());
    flick(&mut rig, "chat-waiting", -5000.);
    // The seeded project has agents that wait in other rooms: their line is the last.
    let end = rig.region(AWAY_SELECTOR).unwrap();
    assert!((end.bottom() - waiting.bottom()).abs() <= TOL, "{} ends where {} does", end.describe(), waiting.describe());
    // Back up to the third bar.
    let review = leak(review_selector("plan"));
    let up = waiting.bounds.center().y - rig.region(review).unwrap().bounds.center().y;
    flick(&mut rig, "chat-waiting", f32::from(up));
    let review = rig.region(review).unwrap();
    assert!(waiting.bounds.contains(&review.bounds.center()), "{} in {}", review.describe(), waiting.describe());
    rig.cx.simulate_click(review.bounds.center(), gpui::Modifiers::none());
    rig.cx.run_until_parked();
    assert!(chat.read_with(rig.cx, |c, _| c.review_open()).unwrap().is_some(), "the card opens");
    assert_eq!((rig.region(TRANSCRIPT).unwrap().bounds, rig.region("chat-composer").unwrap().bounds), (transcript.bounds, composer.bounds), "and nothing of this moved the page");
}

/// Without a room, and with a room that is gone, the transcript's place holds a few centered words. They stay in it, and the
/// button among them can be scrolled to.
#[gpui::test]
fn the_words_without_a_conversation_stay_in_the_transcripts_place(cx: &mut TestAppContext) {
    let (store, _stage) = start(cx);
    let mut found = Findings::default();
    for (name, state) in [("chat-no-room", Value::Null), ("chat-deleted", json!({ "room": Room::channel(ChannelId::new()) }))] {
        let (mut rig, _chat) = mount_pane(cx, true, |window, cx| cx.new(|cx| ChatWidget::new(state, window, cx)));
        for (w, h) in sizes(&WIDTHS, &HEIGHTS) {
            rig.resize(w, h);
            let case = format!("{name} {w}x{h}");
            let sections = rig.regions(&SECTIONS);
            found.stacked(&case, &sections);
            let (words, place) = (rig.region(name).expect("the words are drawn"), rig.region(TRANSCRIPT).unwrap());
            across(&mut found, &case, &words, &place);
            found.check("centered", words.height() >= place.height() - TOL && (words.top() - place.top()).abs() <= TOL, || format!("{case}: {} in {}", words.describe(), place.describe()));
            for part in [&place, &rig.region("chat-composer").unwrap()] {
                found.inside(&case, part, &rig.region("chat-root").unwrap());
            }
            if let Some(button) = rig.region(UNPIN_SELECTOR) {
                found.check("reach", button.bottom() <= words.bottom() + TOL && button.top() >= words.top(), || format!("{case}: {} in {}", button.describe(), words.describe()));
                let middle = (place.left() + place.right()) / 2.;
                found.check("centered", ((button.left() + button.right()) / 2. - middle).abs() <= 1., || format!("{case}: {} in {}", button.describe(), place.describe()));
            }
        }
    }
    drop(store);
    found.assert_clean("the chat without a conversation");
}

// ── the box at work ──

/// In the smallest panes, with everything on, the controls of the box work: they are where the pointer finds them.
#[gpui::test]
fn the_send_button_can_be_pressed_in_the_smallest_pane(cx: &mut TestAppContext) {
    for (w, h) in [(352., 270.), (320., 200.), (1000., 270.)] {
        let set = Set::new(cx, Look { cards: 5, asks: 2, draft: 40, hold: true, ..PLAIN });
        let (mut rig, chat) = set.mount(cx);
        rig.resize(w, h);
        let send = rig.region("chat-send").unwrap().bounds.center();
        rig.cx.simulate_click(send, gpui::Modifiers::none());
        rig.cx.run_until_parked();
        assert_eq!(chat.read_with(rig.cx, |c, cx| c.composer.read(cx).text().to_string()).unwrap(), "", "{w}x{h}: the message went out");
    }
}

/// A draft that is longer than the box in a short pane scrolls in it, and the line that is typed in is in view.
#[gpui::test]
fn a_long_draft_in_a_short_pane_shows_the_line_that_is_typed_in(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler as _;
    let set = Set::new(cx, Look { draft: 40, ..PLAIN });
    let (mut rig, chat) = set.mount(cx);
    let draft = chat.read_with(rig.cx, |c, _| c.composer.clone()).unwrap();
    rig.resize(400., 270.);
    draft.update(rig.cx, |c, cx| c.insert("x", cx));
    rig.cx.run_until_parked();
    let field = rig.region("chat-field").unwrap();
    assert!(field.height() > 60. && field.height() < 160., "several lines, not all of them: {}", field.describe());
    let caret = draft
        .update_in(rig.cx, |c, window, cx| {
            let end = c.cursor_offset();
            c.bounds_for_range(end..end, gpui::Bounds::default(), window, cx)
        })
        .expect("the text is laid out");
    assert!(caret.top() >= field.bounds.top() && caret.bottom() <= field.bounds.bottom() + px(1.), "{caret:?} in {}", field.describe());
}

// ── what hangs from the box ──

/// The popup `panel` opened with `keys`: in the first frame of a new size it hangs from `anchor`'s corner of that frame,
/// slid into the window where it does not fit, and what it dims ends where it did.
fn assert_it_hangs_from_the_frame(cx: &mut TestAppContext, keys: &str, panel: &str, spot: impl Fn(&mut Rig) -> (gpui::Point<Pixels>, bool)) {
    let mut found = Findings::default();
    let set = Set::new(cx, PLAIN);
    for (w, h) in [(700., 700.), (1200., 700.), (520., 640.), (1000., 460.), (420., 420.)] {
        for first in [true, false] {
            let (mut rig, chat) = set.mount(cx);
            let composer = chat.read_with(rig.cx, |c, cx| c.composer.focus_handle(cx)).unwrap();
            rig.cx.update(|window, cx| window.focus(&composer, cx));
            rig.cx.run_until_parked();
            rig.cx.simulate_keystrokes(keys);
            rig.cx.run_until_parked();
            assert!(rig.region(panel).is_some(), "`{keys}` opens {panel}");
            // The focus must not go with the view: the window would draw once more without it.
            let elsewhere = rig.cx.update(|window, cx| {
                let elsewhere = cx.focus_handle();
                window.focus(&elsewhere, cx);
                elsewhere
            });
            rig.cx.run_until_parked();
            if first { rig.resize_first_frame(w, h) } else { rig.resize(w, h) }
            let case = format!("1000x700 -> {w}x{h} {}", if first { "first frame" } else { "settled" });
            let (popup, (spot, from_right)) = (rig.region(panel).unwrap(), spot(&mut rig));
            // Its corner on the spot, then into the window with 10 px around it: right and bottom first, left and top win.
            let into = |start: f32, size: f32, limit: f32| {
                let start = if start + size > limit { limit - size - 10. } else { start };
                if start < 0. { 10. } else { start }
            };
            let x = into(if from_right { f32::from(spot.x) - popup.width() } else { f32::from(spot.x) }, popup.width(), w);
            let y = into(f32::from(spot.y) - popup.height(), popup.height(), h);
            let off = (popup.left() - x).abs().max((popup.top() - y).abs());
            found.check("hangs", off <= 1., || format!("{case}: {} should start at ({x:.1}, {y:.1})", popup.describe()));
            drop(elsewhere);
        }
    }
    found.assert_clean(panel);
}

fn box_top(rig: &mut Rig) -> (gpui::Point<Pixels>, bool) { (rig.region("chat-box").unwrap().bounds.origin - gpui::point(px(0.), px(8.)), false) }

#[gpui::test]
fn the_prompt_library_hangs_from_the_box_of_its_own_frame(cx: &mut TestAppContext) {
    assert_it_hangs_from_the_frame(cx, "secondary-/", "composer-popover", |rig| {
        let spot = box_top(rig);
        assert_eq!(rig.region("popover-dim").unwrap().bottom(), f32::from(spot.0.y), "the box itself is not dimmed");
        spot
    });
}

#[gpui::test]
fn the_delivery_panel_hangs_from_the_box_of_its_own_frame(cx: &mut TestAppContext) {
    assert_it_hangs_from_the_frame(cx, "secondary-shift-d", "composer-popover", box_top);
}

#[gpui::test]
fn the_model_picker_hangs_from_its_button_of_its_own_frame(cx: &mut TestAppContext) {
    assert_it_hangs_from_the_frame(cx, "secondary-shift-m", "model-panel", |rig| {
        (rig.region("model-picker").unwrap().bounds.top_right() - gpui::point(px(0.), px(7.)), true)
    });
}

/// The suggestions stand on the box, as wide as it lets them and no higher than the pane: the highlighted one is in view
/// also in the smallest pane, and what they dim ends at the box.
#[gpui::test]
fn the_suggestions_fit_between_the_box_and_the_edge_of_the_pane(cx: &mut TestAppContext) {
    let mut found = Findings::default();
    let set = Set::new(cx, PLAIN);
    for (w, h) in [(1100., 700.), (700., 460.), (400., 700.), (352., 270.), (1000., 330.), (320., 200.)] {
        for first in [true, false] {
            let (mut rig, chat) = set.mount(cx);
            chat.update(rig.cx, |c, cx| {
                c.composer.update(cx, |c, cx| {
                    c.set_text("/", cx);
                    c.move_cursor_to_end(cx);
                });
            })
            .unwrap();
            rig.cx.run_until_parked();
            if first { rig.resize_first_frame(w, h) } else { rig.resize(w, h) }
            let case = format!("{w}x{h} {}", if first { "first frame" } else { "settled" });
            let (root, card) = (rig.region("chat-root").unwrap(), rig.region("chat-box").unwrap());
            let panel = rig.region("chat-suggestions-panel").expect("the panel is drawn");
            found.inside(&case, &panel, &root);
            found.stacked(&case, &[panel.clone(), card.clone()]);
            across(&mut found, &case, &panel, &card);
            // The highlighted command is in view: what is over and under the list leaves it room for a line.
            let (line, list) = (rig.region("chat-suggestion-0").expect("the first command is drawn"), rig.region("chat-suggestions-list").unwrap());
            found.inside(&case, &line, &list);
            found.inside(&case, &list, &panel);
            let dim = rig.region("suggestions-dim").expect("the transcript is dimmed");
            found.check("dim", (dim.bottom() - card.top()).abs() <= 1.5 && dim.top() <= 0. && dim.left() <= 0. && dim.right() >= w, || format!("{case}: {} over {}", dim.describe(), card.describe()));
        }
    }
    found.assert_clean("the suggestions");
}

// ── in the dock ──

/// The dock as a view of its own, so that a test can drop it, with everything in it, after one frame.
struct Page(Entity<mlc_ui_workspace::Dock>);

impl Render for Page {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement { div().size_full().child(self.0.clone()) }
}

/// The chat beside another view in a real dock, in a window of 1400 by 700 of which it has `share`.
fn mount_beside<'a>(cx: &'a mut TestAppContext, set: &Set, share: f32) -> (Rig<'a>, WeakEntity<Page>) {
    use mlc_ui_workspace::{Axis, Dock, LayoutSnapshot, TreeSnapshot, WidgetSnapshot};
    let room = set.agent.room;
    let (mut rig, page) = mount_pane(cx, false, |window, cx| {
        let chat = TreeSnapshot::tabs(vec![WidgetSnapshot::new(crate::CHAT_KIND, json!({ "room": room }))]);
        let other = TreeSnapshot::tabs(vec![WidgetSnapshot::kind(crate::SYMBOLS_KIND)]);
        let layout = LayoutSnapshot::new(TreeSnapshot::split(Axis::Horizontal, vec![(share, chat), (1. - share, other)]));
        cx.new(|cx| Page(cx.new(|cx| Dock::from_snapshot(layout, window, cx))))
    });
    rig.resize(1400., 700.);
    pump(rig.cx, |cx| set.store.read_with(cx, |s, _| s.history(room).is_some_and(|h| h.load == LoadState::Loaded)));
    rig.resize(1401., 700.);
    rig.resize(1400., 700.);
    (rig, page)
}

/// The chat's tools in the header of its pane: they take their short form in the very frame the pane gets narrow.
#[gpui::test]
fn the_tools_in_the_header_follow_the_width_in_the_same_frame(cx: &mut TestAppContext) {
    let set = Set::new(cx, Look { hold: true, ..PLAIN });
    let tools = |rig: &mut Rig| rig.regions(&[ROOM_INFO_SELECTOR, HELD_STATUS_SELECTOR, HOLD_METER_SELECTOR, "chat-root"]);
    let mut found = Findings::default();
    for (from, to) in [(1400., 900.), (900., 1400.), (1400., 760.)] {
        let settled = {
            let (mut rig, _) = mount_beside(cx, &set, 0.6);
            rig.resize(from, 700.);
            rig.resize(to, 700.);
            // A glyph in a narrow pane; words, and the meter, in a wide one. (In between the words do not fit the header and
            // the dock leaves all of it out.)
            let (pane, info, meter) = (rig.region("chat-root").unwrap().width(), rig.region(ROOM_INFO_SELECTOR).map(|r| r.width()), rig.region(HOLD_METER_SELECTOR).is_some());
            assert!(if pane < COMPACT_WIDTH { info.is_some_and(|w| w < 20.) && !meter } else { pane < 800. || info.is_some_and(|w| w > 60.) && meter }, "{pane}: {info:?} {meter}");
            tools(&mut rig)
        };
        let (mut rig, _) = mount_beside(cx, &set, 0.6);
        rig.resize(from, 700.);
        rig.resize_first_frame(to, 700.);
        compare_frames(&format!("{from} -> {to}"), &settled, &tools(&mut rig), &mut found);
    }
    found.assert_clean("the chat's tools");
}

/// A pane that is narrower than the window: what stands on the box is not cut off at the edge of the pane.
#[gpui::test]
fn the_suggestions_are_not_cut_off_by_a_narrow_pane(cx: &mut TestAppContext) {
    let set = Set::new(cx, PLAIN);
    let (mut rig, page) = mount_beside(cx, &set, 0.3);
    let chat = page.read_with(rig.cx, |p, cx| p.0.read(cx).find_widget_by_kind(crate::CHAT_KIND, cx)).unwrap().and_then(|w| w.downcast::<ChatWidget>()).unwrap();
    chat.update(rig.cx, |c, cx| {
        c.composer.update(cx, |c, cx| {
            c.set_text("/", cx);
            c.move_cursor_to_end(cx);
        });
    });
    rig.cx.run_until_parked();
    let (pane, panel) = (rig.region("chat-root").unwrap(), rig.region("chat-suggestions-panel").unwrap());
    assert!(pane.width() < 430., "{}", pane.describe());
    let mut found = Findings::default();
    found.inside("a narrow pane", &panel, &pane);
    found.assert_clean("the suggestions");
}

/// A merge that waits is no card, no question and no badge: one line with the command for the terminal, which it copies,
/// and none while the agent is at work (it settles the merge itself).
#[gpui::test]
fn a_merge_that_waits_is_one_quiet_line_with_its_command(cx: &mut TestAppContext) {
    let set = Set::new(cx, Look { merge: true, ..PLAIN });
    let (mut rig, _chat) = set.mount(cx);
    let line = rig.region(MERGE_SELECTOR).expect("the line");
    assert_eq!(line.height(), merge::LINE);
    assert!(!set.store.read_with(rig.cx, |s, _| s.room_needs_attention(set.agent.room)), "nobody has to come");

    let copy = rig.region(merge::COPY_SELECTOR).expect("the button").bounds.center();
    rig.cx.simulate_click(copy, gpui::Modifiers::default());
    let copied = rig.cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied, Some(format!("mlc merge {} --into agent/another-one-with-a-long-name", set.agent.branch)));

    let working = |state| Event::AgentUpserted(AgentInfo { state, ..set.agent.clone() });
    for (state, shown) in [(AgentState::Thinking, false), (AgentState::Idle, true)] {
        set.stage.mock.emit(working(state.clone()));
        pump(rig.cx, |cx| set.store.read_with(cx, |s, _| s.agents[&set.agent.id].state == state));
        rig.resize(1001., 700.);
        rig.resize(1000., 700.);
        assert_eq!(rig.region(MERGE_SELECTOR).is_some(), shown, "{state:?}");
    }
    set.stage.mock.emit(Event::MergeFinished { category: set.agent.category, merge: "4d2c".into(), into: "main".into(), landed: None });
    pump(rig.cx, |cx| set.store.read_with(cx, |s, _| s.merges_for_room(set.agent.room).is_empty()));
    rig.resize(1001., 700.);
    assert!(rig.region(MERGE_SELECTOR).is_none());
}
