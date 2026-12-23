//! The workflow of an agent on Pragma, in its own chat (docs/specs/pragma-engine.md §12): a card above the box with what
//! needs the owner, why fewer agents run than allowed, the phases, findings and requirements, for 3 tasks and for 200. A
//! worker's chat has one line that says whom it works for. Which lines there are, their order and their words come from
//! `mlc_protocol::workflow::show`.
//!
//! The card is one of the parts that wait above the box (`ChatWidget::render_waiting`): in a short pane it gives way and
//! scrolls with them, and its list of tasks scrolls inside itself. Rows are built only for what is open. It stays a moment
//! after the end (a failed one until it is dismissed), and only when the end was seen here: an old workflow never comes
//! back with the chat.

use std::collections::HashMap;
use std::time::Duration;

use gpui::{AnyElement, App, Context, Div, Entity, KeyDownEvent, Modifiers, Pixels, SharedString, Subscription, Window, div, prelude::*, px, relative};
use mlc_protocol::usage::format_usd;
use mlc_protocol::workflow::show::{self, Entry, Line};
use mlc_protocol::workflow::steer::{Act, PausedBy, TaskDecision, WorkflowAction};
use mlc_protocol::*;
use mlc_ui_kit::layout::{column, row};
use mlc_ui_kit::{Button, ButtonSize, IconButton, InputEvent, Label, LabelColor, ScrollExt, TextInput, Tooltip, elapsed_text, icons, select};
use mlc_ui_theme::ActiveTheme;

use super::ChatWidget;

pub const WORKFLOW_CARD_SELECTOR: &str = "chat-workflow";
pub const WORKFLOW_CANCEL_SELECTOR: &str = "chat-workflow-cancel";
pub const WORKFLOW_STOP_SELECTOR: &str = "chat-workflow-stop";
pub const WORKFLOW_WORKS_FOR_SELECTOR: &str = "chat-works-for";

/// How long a workflow that ended (done or cancelled) stays on screen.
const LINGER_MS: u64 = 15_000;
/// The list of tasks takes at most this much, and at most this share of the pane.
const LIST_MAX: f32 = 260.;
const LIST_SHARE: f32 = 0.3;
/// Questions to the owner, before they scroll.
const ASKS_SHARE: f32 = 0.25;
const HEAD: f32 = 36.;
const LINE: f32 = 26.;
const WORKS_FOR: f32 = 28.;
const ABOVE: f32 = 4.;
/// One click more for a workflow that has cost what it may.
const RAISE_MICRO_USD: u64 = 50_000_000;
/// Questions shown at once: the others follow when these are answered.
const MAX_ASKS: usize = 10;

/// What the card remembers between frames.
#[derive(Default)]
pub(super) struct WorkflowUi {
    /// The workflow on screen and the agent that runs it.
    shown: Option<(AgentId, WorkflowId)>,
    /// When its end was first seen here.
    ended_ms: Option<Millis>,
    /// The owner opened or closed the list; `None`: open, except in a short pane.
    open: Option<bool>,
    /// What the owner opened or closed, by [`key`]: phases, lists, the checkers of a task, findings. The others follow
    /// their state (`show::is_open`).
    folds: HashMap<String, bool>,
    /// A task (or several with the same trouble) the owner is deciding about.
    deciding: Option<Deciding>,
    /// "Stop the workflow?" is asked.
    confirm: bool,
    /// `CancelWorkflow` was sent.
    cancelling: bool,
    /// `SteerWorkflow` was sent.
    steering: bool,
    /// The clock runs.
    ticking: bool,
    /// `WorkflowsState::revision` last seen, and whether this chat showed anything of a workflow then.
    seen: (u64, bool),
}

struct Deciding {
    tasks: Vec<String>,
    /// `None`: the three answers are offered.
    act: Option<Act>,
    /// The line for the next agent.
    note: Entity<TextInput>,
    _submit: Subscription,
}

impl WorkflowUi {
    fn show(&mut self, agent: AgentId, id: &str) {
        if self.shown.as_ref().is_some_and(|(a, w)| *a == agent && w == id) {
            return;
        }
        *self = Self { shown: Some((agent, id.to_string())), open: self.open, ticking: self.ticking, seen: self.seen, ..Default::default() };
    }

    fn unfolded(&self, key: &str, by_itself: bool) -> bool { self.folds.get(key).copied().unwrap_or(by_itself) }
}

/// Names of phases, lists and tasks can be the same.
fn key(kind: &str, name: &str) -> String { format!("{kind}/{name}") }

fn glyph(icon: &'static str) -> Div { div().flex_none().font_family(icons::FONT).text_size(px(14.)).child(icon) }

/// Glyph and colour of a task's state; the word is `show::state_word`: never the colour alone.
fn look(t: &TaskStatus) -> (&'static str, LabelColor) {
    match &t.state {
        _ if t.ask.as_ref().is_some_and(|a| a.owner) => (icons::WARNING, LabelColor::Warning),
        _ if t.ask.is_some() => (icons::CLOCK, LabelColor::Muted),
        TaskState::Waiting => (icons::CLOCK, LabelColor::Faint),
        // It has work and no place yet (`TaskStatus::queued`).
        TaskState::Running if t.queued => (icons::CLOCK, LabelColor::Faint),
        TaskState::Running => (icons::PLAY, LabelColor::Accent),
        TaskState::Done { .. } => (icons::CHECK, LabelColor::Success),
        TaskState::Failed { .. } => (icons::CLOSE, LabelColor::Danger),
        TaskState::Skipped | TaskState::Cancelled => (icons::MINUS, LabelColor::Faint),
    }
}

/// The three answers: button, the question asked in place, the button that sends it.
fn answer_words(act: Act) -> (&'static str, &'static str, &'static str) {
    match act {
        Act::Retry => ("Try again", "", "Try again"),
        Act::Accept => ("Take it as it is", "Its work is used as it is.", "Take it"),
        Act::Skip => ("Go on without it", "Its work is left out, and what needs it starts anyway.", "Go on"),
    }
}

fn act_slug(act: Act) -> &'static str {
    match act {
        Act::Retry => "retry",
        Act::Accept => "accept",
        Act::Skip => "skip",
    }
}

/// The time in the card moves: not while it is paused, nor for a failed one that stays.
fn ticks(w: &WorkflowStatus) -> bool { w.state != WorkflowState::Failed && (w.state.is_finished() || w.paused.is_none()) }

impl ChatWidget {
    /// Whether a workflow changed that this chat shows, or showed until now. The clock alone does not draw it: it stands
    /// still while the workflow is paused. `other`: the room or its agent may be another one than at the last look.
    pub(super) fn sync_workflow(&mut self, other: bool, cx: &App) -> bool {
        let s = self.store.read(cx);
        let (revision, showed) = self.workflow.seen;
        if s.workflows.revision == revision && !other {
            return false;
        }
        let shows = self.agent(cx).is_some_and(|a| self.workflow.shown.as_ref().is_some_and(|(of, _)| *of == a.id) || s.running_workflow(a.id).is_some() || s.works_for(a.id).is_some());
        self.workflow.seen = (s.workflows.revision, shows);
        shows || showed
    }

    /// The workflow to show in this room: the one its agent runs, or the one that ended here a moment ago.
    fn shown_workflow(&mut self, now: Millis, cx: &App) -> Option<WorkflowStatus> {
        let Some(agent) = self.agent(cx).map(|a| a.id) else {
            self.workflow.shown = None;
            return None;
        };
        let s = self.store.read(cx);
        if let Some(w) = s.running_workflow(agent) {
            self.workflow.show(agent, &w.id);
            self.workflow.ended_ms = None;
            return Some(w.clone());
        }
        let ended = self.workflow.shown.as_ref().filter(|(a, _)| *a == agent).and_then(|(_, id)| s.workflow(id)).cloned();
        let Some(w) = ended else {
            self.workflow.shown = None;
            return None;
        };
        let since = *self.workflow.ended_ms.get_or_insert(now);
        if w.state != WorkflowState::Failed && now.saturating_sub(since) >= LINGER_MS {
            self.workflow.shown = None;
            return None;
        }
        Some(w)
    }

    /// Redraw once a second while a card is shown and something in it depends on the time.
    fn keep_workflow_clock(&mut self, w: &WorkflowStatus, cx: &mut Context<Self>) {
        if !ticks(w) || std::mem::replace(&mut self.workflow.ticking, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let on = this.update(cx, |this, cx| {
                    let ui = &mut this.workflow;
                    ui.ticking = ui.shown.as_ref().and_then(|(_, id)| this.store.read(cx).workflow(id)).is_some_and(ticks);
                    if ui.ticking {
                        cx.notify();
                    }
                    ui.ticking
                });
                if !matches!(on, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Open an agent's room where this chat is: a pinned chat moves its pin, else the selection moves.
    fn open_agent_room(&mut self, room: Room, cx: &mut Context<Self>) {
        if self.pinned.is_some() {
            self.set_pinned_room(Some(room), cx);
        } else {
            self.store.update(cx, |s, cx| s.select_room(Some(room), cx));
        }
        cx.notify();
    }

    /// The room of `agent`, unless it is the one on screen.
    fn other_room(&self, agent: Option<AgentId>, cx: &App) -> Option<Room> {
        let room = self.store.read(cx).agents.get(&agent?)?.room;
        (Some(room) != self.room).then_some(room)
    }

    fn stop_workflow(&mut self, id: WorkflowId, cx: &mut Context<Self>) {
        self.workflow.confirm = false;
        if std::mem::replace(&mut self.workflow.cancelling, true) {
            return;
        }
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.cancel_workflow(id.clone(), cx));
        cx.spawn(async move |this, cx| {
            // On success the card says so until the workflow's last status arrives.
            if let Err(e) = task.await {
                let _ = this.update(cx, |this, cx| {
                    if this.workflow.shown.as_ref().is_some_and(|(_, w)| *w == id) {
                        this.workflow.cancelling = false;
                    }
                    this.error = Some(format!("Could not cancel the workflow: {e}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Send what the owner decided about the workflow on screen. `what`: "pause the workflow", for the error.
    fn steer_workflow(&mut self, action: WorkflowAction, what: &'static str, cx: &mut Context<Self>) {
        let Some((_, id)) = self.workflow.shown.clone() else { return };
        if std::mem::replace(&mut self.workflow.steering, true) {
            return;
        }
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.steer_workflow(id.clone(), action, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.workflow.shown.as_ref().is_some_and(|(_, w)| *w == id) {
                    this.workflow.steering = false;
                    if res.is_ok() {
                        this.workflow.deciding = None;
                    }
                }
                if let Err(e) = res {
                    this.error = Some(format!("Could not {what}: {e}"));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Offer the three answers for `tasks`, or go on with one of them.
    fn decide_about(&mut self, tasks: Vec<String>, act: Option<Act>, window: &mut Window, cx: &mut Context<Self>) {
        let note = cx.new(|cx| TextInput::single_line(cx).field("For the next agent").placeholder("What the next agent should know (optional)"));
        let submit = cx.subscribe(&note, |this: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Submit(_)) {
                this.send_decision(cx);
            }
        });
        if act == Some(Act::Retry) {
            note.update(cx, |n, cx| n.focus(window, cx));
        }
        self.workflow.deciding = Some(Deciding { tasks, act, note, _submit: submit });
        cx.notify();
    }

    fn send_decision(&mut self, cx: &mut Context<Self>) {
        let Some(d) = &self.workflow.deciding else { return };
        let Some(act) = d.act else { return };
        // Several tasks can be one question, and one of them can be answered meanwhile: it is not decided again.
        let s = self.store.read(cx);
        let w = self.workflow.shown.as_ref().and_then(|(_, id)| s.workflow(id));
        let open = |t: &&String| w.and_then(|w| w.task(t)).is_some_and(|t| t.ask.is_some());
        let note = if act == Act::Retry { d.note.read(cx).text().trim().to_string() } else { String::new() };
        let tasks = d.tasks.iter().filter(open).map(|t| TaskDecision { task: t.clone(), act, note: note.clone(), effort: None }).collect();
        self.steer_workflow(WorkflowAction::Decide { tasks }, "decide about the task", cx);
    }

    /// The three answers, or the one that was clicked with its question.
    fn workflow_answers(&self, tasks: &[&TaskStatus], cx: &mut Context<Self>) -> Div {
        let names: Vec<String> = tasks.iter().map(|t| t.name.clone()).collect();
        let first = names[0].clone();
        let steering = self.workflow.steering;
        let line = row().flex_wrap().w_full().min_w_0().gap(px(6.));
        let chosen = self.workflow.deciding.as_ref().filter(|d| d.tasks.iter().any(|t| names.contains(t))).and_then(|d| d.act.map(|a| (a, d.note.clone())));
        let Some((act, note)) = chosen else {
            return line.children([Act::Retry, Act::Accept, Act::Skip].into_iter().filter(|a| *a != Act::Accept || show::may_accept(tasks[0])).map(|act| {
                let id = SharedString::from(format!("chat-workflow-{}-{first}", act_slug(act)));
                let (selector, names) = (id.to_string(), names.clone());
                let button = if act == Act::Retry { Button::subtle(id, answer_words(act).0) } else { Button::ghost(id, answer_words(act).0) };
                div()
                    .flex_none()
                    .debug_selector(move || selector)
                    .child(button.size(ButtonSize::Sm).disabled(steering).on_click(cx.listener(move |this, _, window, cx| this.decide_about(names.clone(), Some(act), window, cx))))
            }));
        };
        let (_, question, yes) = answer_words(act);
        line.on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
            if ev.keystroke.key == "escape" && ev.keystroke.modifiers == Modifiers::default() {
                this.workflow.deciding = None;
                cx.notify();
                cx.stop_propagation();
            }
        }))
        .child(match act {
            Act::Retry => div().flex_1().min_w(px(160.)).debug_selector(|| "chat-workflow-note".into()).child(note),
            _ => div().flex_1().min_w(px(160.)).child(question),
        })
        .child(div().flex_none().debug_selector(|| "chat-workflow-back".into()).child(Button::ghost("chat-workflow-back", "Back").size(ButtonSize::Sm).disabled(steering).on_click(cx.listener(|this, _, _, cx| {
            this.workflow.deciding = None;
            cx.notify();
        }))))
        .child(
            div().flex_none().debug_selector(|| "chat-workflow-decide".into()).child(
                Button::primary("chat-workflow-decide", if steering { "Sending…" } else { yes })
                    .size(ButtonSize::Sm)
                    .disabled(steering)
                    .on_click(cx.listener(|this, _, _, cx| this.send_decision(cx))),
            ),
        )
    }

    /// What waits for the owner: what happened, and the three answers.
    fn workflow_asks(&self, w: &WorkflowStatus, now: Millis, pane_height: Pixels, cx: &mut Context<Self>) -> Option<AnyElement> {
        let asks = show::owner_asks(w);
        if asks.is_empty() {
            return None;
        }
        let small = cx.theme().metrics.text_xs;
        let warning = cx.theme().colors.warning;
        let more = asks.len().saturating_sub(MAX_ASKS);
        let mut list = div()
            .debug_selector(|| "chat-workflow-asks".into())
            .flex_none()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .max_h((pane_height * ASKS_SHARE).max(px(84.)))
            .scroll_y("chat-workflow-asks")
            .bg(warning.opacity(0.08));
        for tasks in asks.iter().take(MAX_ASKS) {
            let t = tasks[0];
            let Some(ask) = &t.ask else { continue };
            let title = if tasks.len() == 1 { format!("{} {}.", t.name, ask.fault.words()) } else { format!("{} failed for the same reason.", show::names(tasks)) };
            let room = self.other_room(t.agent, cx);
            let open = SharedString::from(format!("chat-workflow-ask-room-{}", t.name));
            list = list.child(
                column()
                    .flex_none()
                    .w_full()
                    .gap(px(4.))
                    .px(px(10.))
                    .py(px(5.))
                    .child(
                        row()
                            .w_full()
                            .gap(px(8.))
                            .child(glyph(icons::WARNING).text_color(warning))
                            .child(div().flex_1().min_w_0().child(Label::new(title).bold().size(small)))
                            .child(Label::faint(elapsed_text(now.saturating_sub(ask.since_ms))).size(small))
                            .when_some(room, |d, room| {
                                d.child(
                                    IconButton::new(open, icons::EXTERNAL)
                                        .size(ButtonSize::Sm)
                                        .tooltip("Open the agent's room")
                                        .on_click(cx.listener(move |this, _, _, cx| this.open_agent_room(room, cx))),
                                )
                            }),
                    )
                    .when(!ask.why.trim().is_empty(), |d| d.child(div().w_full().min_w_0().pl(px(22.)).line_clamp(3).child(Label::muted(ask.why.trim().to_string()).size(small))))
                    .child(self.workflow_answers(tasks, cx).pl(px(22.))),
            );
        }
        if more > 0 {
            list = list.child(div().flex_none().px(px(32.)).py(px(4.)).child(Label::muted(format!("{more} more when these are answered.")).size(small)));
        }
        Some(list.into_any_element())
    }

    /// One line with a glyph: why nothing moves, why it is paused, why fewer run.
    fn workflow_line(&self, name: &'static str, icon: &'static str, warn: bool, text: String, since: Option<String>, cx: &App) -> gpui::Stateful<Div> {
        let t = cx.theme();
        let (small, tint) = (t.metrics.text_xs, if warn { t.colors.warning } else { t.colors.text_muted });
        row()
            .id(name)
            .debug_selector(move || name.into())
            .flex_none()
            .flex_wrap()
            .w_full()
            .gap(px(8.))
            .min_h(px(LINE))
            .px(px(10.))
            .py(px(4.))
            .when(warn, |d| d.bg(tint.opacity(0.08)))
            .child(glyph(icon).text_color(tint))
            .child(div().flex_1().min_w(px(120.)).when(!warn, |d| d.text_color(tint)).child(select::words("text", text)))
            .children(since.map(|s| Label::faint(s).size(small)))
    }

    fn workflow_paused(&self, w: &WorkflowStatus, now: Millis, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = w.paused.as_ref()?;
        let since = Some(elapsed_text(now.saturating_sub(p.since_ms)));
        let steering = self.workflow.steering;
        let line = self.workflow_line("chat-workflow-paused", icons::PAUSE, true, p.why.clone(), since, cx);
        if p.by != PausedBy::Budget {
            return Some(line.into_any_element());
        }
        // What it has cost can be over the budget by more than one step: a raise that changes nothing would be a riddle.
        let budget = w.budget_micro_usd.unwrap_or(w.spend.micro_usd);
        let raised = if budget + RAISE_MICRO_USD > w.spend.micro_usd { budget } else { w.spend.micro_usd } + RAISE_MICRO_USD;
        let button = |id: &'static str, label: &'static str, to: Option<u64>, tip: String, cx: &mut Context<Self>| {
            div().flex_none().debug_selector(move || id.into()).child(Button::subtle(id, label).size(ButtonSize::Sm).disabled(steering).tooltip(tip).on_click(cx.listener(move |this, _, _, cx| {
                this.steer_workflow(WorkflowAction::Limits { max_parallel: None, budget_micro_usd: Some(to) }, "change the budget", cx);
            })))
        };
        let raise = button("chat-workflow-raise", "Raise by $50", Some(raised), format!("It may cost {} and goes on", format_usd(raised)), cx);
        let unlimited = button("chat-workflow-no-limit", "No limit", None, "It goes on and never pauses for its cost".into(), cx);
        // Both or none of them go below the words in a narrow pane.
        Some(line.child(row().flex_none().ml_auto().gap(px(8.)).child(raise).child(unlimited)).into_any_element())
    }

    fn workflow_waiting(&self, w: &WorkflowStatus, now: Millis, cx: &mut Context<Self>) -> Option<AnyElement> {
        let wait = w.waiting.as_ref()?;
        // Said by the lines of their own: a pause, and a task the owner has to decide.
        let asked = |a: Option<AgentId>| w.tasks().any(|t| t.ask.as_ref().is_some_and(|x| x.owner) && (a.is_none() || t.agent == a));
        if wait.kind == WaitKind::Paused && w.paused.is_some() || wait.kind == WaitKind::Owner && wait.merge.is_none() && asked(wait.agent) {
            return None;
        }
        // A merge is settled by the agent of this chat (or, left undecided, by the owner); the rest is in the worker's room.
        let room = if wait.kind == WaitKind::Merge || wait.merge.is_some() { None } else { self.other_room(wait.agent, cx) };
        let (icon, warn) = match wait.kind {
            WaitKind::Merge => (icons::BRANCH, false),
            WaitKind::Plan | WaitKind::Room => (icons::CLOCK, false),
            WaitKind::Limit | WaitKind::Provider => (icons::CLOCK, true),
            WaitKind::Owner | WaitKind::Paused | WaitKind::Other => (icons::WARNING, true),
        };
        let hover = cx.theme().colors.hover;
        let line = self.workflow_line("chat-workflow-waiting", icon, warn, wait.text.clone(), Some(elapsed_text(now.saturating_sub(wait.since_ms))), cx);
        Some(
            line.when_some(room, |d, room| {
                d.cursor_pointer()
                    .hover(move |d| d.bg(hover))
                    .tooltip(Tooltip::text("Open the agent's room"))
                    .on_click(cx.listener(move |this, _, _, cx| this.open_agent_room(room, cx)))
            })
            .into_any_element(),
        )
    }

    /// The card, or the line of a worker's chat, with the least height that says what it is about (`budget::Shown`).
    pub(super) fn render_workflow(&mut self, column_width: Pixels, pane_height: Pixels, cx: &mut Context<Self>) -> Option<(AnyElement, f32)> {
        let now = now_ms();
        let Some(w) = self.shown_workflow(now, cx) else { return self.render_works_for(column_width, cx) };
        self.keep_workflow_clock(&w, cx);
        let running = !w.state.is_finished();
        let open = self.workflow.open.unwrap_or(!self.compact_height);
        let confirm = self.workflow.confirm && running;
        // A question that is answered (here, by the orchestrator, by its end) is not asked any more.
        if self.workflow.deciding.as_ref().is_some_and(|d| !running || !d.tasks.iter().any(|t| w.task(t).is_some_and(|t| t.ask.is_some()))) {
            self.workflow.deciding = None;
        }
        let asks = self.workflow_asks(&w, now, pane_height, cx);
        let paused = if running { self.workflow_paused(&w, now, cx) } else { None };
        let waiting = if running { self.workflow_waiting(&w, now, cx) } else { None };
        let pace = w.pace.clone().filter(|_| running && w.paused.is_none());
        let pace = pace.map(|p| self.workflow_line("chat-workflow-pace", icons::GAUGE, false, p, None, cx).into_any_element());

        let (radius, small) = (cx.theme().metrics.radius, cx.theme().metrics.text_xs);
        let c = &cx.theme().colors;
        let (surface, border, accent) = (c.surface, c.border, c.accent);
        let calm = |k: WaitKind| matches!(k, WaitKind::Plan | WaitKind::Room | WaitKind::Merge);
        let edge = match w.state {
            _ if asks.is_some() || paused.is_some() || w.waiting.as_ref().is_some_and(|x| running && !calm(x.kind)) => c.warning.opacity(0.5),
            WorkflowState::Failed => c.danger.opacity(0.5),
            _ => c.border_strong,
        };
        let (done, all) = w.progress();
        let head = self.workflow_head(&w, now, open, (done, all), cx);
        let part = if all == 0 { 0. } else { done as f32 / all as f32 };
        let bar = div().flex_none().w_full().h(px(2.)).bg(border).child(div().h_full().w(relative(part)).bg(accent));
        let more = confirm || asks.is_some() || paused.is_some() || waiting.is_some();

        let mut card = div()
            .id(WORKFLOW_CARD_SELECTOR)
            .debug_selector(|| WORKFLOW_CARD_SELECTOR.into())
            .flex_none()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .rounded(radius)
            .border_1()
            .border_color(edge)
            .bg(surface)
            .overflow_hidden()
            .text_size(small)
            .child(head)
            .child(bar);
        if confirm {
            let id = w.id.clone();
            card = card.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .min_w_0()
                    .px(px(10.))
                    .py(px(5.))
                    .child(div().flex_1().min_w(px(160.)).child("Stop the workflow? Its agents stop; what they committed stays."))
                    .child(
                        div().flex_none().debug_selector(|| "chat-workflow-keep".into()).child(Button::ghost("chat-workflow-keep", "Keep going").size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| {
                            this.workflow.confirm = false;
                            cx.notify();
                        }))),
                    )
                    .child(
                        div().flex_none().debug_selector(|| WORKFLOW_STOP_SELECTOR.into()).child(
                            Button::danger(WORKFLOW_STOP_SELECTOR, "Stop")
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |this, _, _, cx| this.stop_workflow(id.clone(), cx))),
                        ),
                    ),
            );
        }
        card = card.children(asks).children(paused).children(waiting).children(pace);
        if open {
            card = card.child(self.workflow_list(&w, now, pane_height, cx));
        }
        let floor = ABOVE + HEAD + if more { LINE } else { 0. };
        Some((div().flex_none().w_full().max_w(column_width).pt(px(ABOVE)).child(card).into_any_element(), floor))
    }

    /// Phases with their tasks, then what reviews found and which demands are met. Only what is open is built.
    fn workflow_list(&self, w: &WorkflowStatus, now: Millis, pane_height: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let by = w.owner.and_then(|o| self.store.read(cx).agents.get(&o)).map_or_else(|| "The orchestrator".to_string(), |a| format!("@{}", a.spec.name));
        let to_write = show::to_write(w);
        let ui = &self.workflow;
        let mut rows: Vec<AnyElement> = Vec::new();
        for (pi, p) in w.phases.iter().enumerate() {
            let fold = key("phase", &p.name);
            let shown = !p.tasks.is_empty() && ui.unfolded(&fold, show::is_open(p) && !w.state.is_finished());
            let (words, bad) = show::phase_words(p, to_write == Some(pi), &by);
            let title = format!("{}. {}", pi + 1, p.name);
            rows.push(self.workflow_fold(("chat-workflow-phase", &p.name), fold, shown, !p.tasks.is_empty(), 10., title, words, if bad { LabelColor::Danger } else { LabelColor::Faint }, &p.goal, cx));
            if !shown {
                continue;
            }
            for line in show::lines(p) {
                match line {
                    Line::Task(e) => self.workflow_entry(&mut rows, &e, &by, now, 24., cx),
                    Line::List { name, tasks } => {
                        let fold = key("list", name);
                        let shown = ui.unfolded(&fold, false);
                        let (words, bad) = show::count(tasks.iter().map(|e| e.task));
                        rows.push(self.workflow_fold(("chat-workflow-list", name), fold, shown, true, 24., name.to_string(), words, if bad { LabelColor::Danger } else { LabelColor::Muted }, "One agent per entry of a list", cx));
                        // Closed, it still shows what somebody has to decide.
                        for e in tasks.iter().filter(|e| shown || e.task.ask.is_some()) {
                            self.workflow_entry(&mut rows, e, &by, now, 40., cx);
                        }
                    }
                }
            }
        }
        let tint = |bad: bool| if bad { LabelColor::Warning } else { LabelColor::Faint };
        if let Some((words, open)) = show::findings_words(w) {
            let fold = key("part", "findings");
            let shown = ui.unfolded(&fold, false);
            rows.push(self.workflow_fold(("chat-workflow-part", "findings"), fold, shown, true, 10., words, String::new(), LabelColor::Faint, "What agents that did not do the work have shown to be wrong", cx));
            for f in w.findings.iter().filter(|_| shown) {
                let open = open && matches!(f.state, mlc_protocol::workflow::review::FindingState::Open);
                let about = [Some(f.place.as_str()), f.task.as_deref()].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
                rows.push(self.workflow_fact(format!("{}. {}", f.id, f.title), about, show::finding_word(f.state), tint(open), cx));
            }
        }
        if let Some((words, _)) = show::requirements_words(w) {
            let fold = key("part", "requirements");
            let shown = ui.unfolded(&fold, false);
            rows.push(self.workflow_fold(("chat-workflow-part", "requirements"), fold, shown, true, 10., words, String::new(), LabelColor::Faint, "What you asked for, looked at one by one", cx));
            for (i, r) in w.requirements.iter().enumerate().filter(|_| shown) {
                let open = r.state == mlc_protocol::workflow::review::RequirementState::Open;
                rows.push(self.workflow_fact(format!("R{}. {}", i + 1, r.text), String::new(), show::requirement_word(r.state), tint(open), cx));
            }
        }
        if !w.notes.is_empty() {
            let fold = key("part", "notes");
            let shown = ui.unfolded(&fold, false);
            let words = if w.notes.len() == 1 { "1 note".to_string() } else { format!("{} notes", w.notes.len()) };
            rows.push(self.workflow_fold(("chat-workflow-part", "notes"), fold, shown, true, 10., words, String::new(), LabelColor::Faint, "What was done differently from the plan", cx));
            let small = cx.theme().metrics.text_xs;
            rows.extend(w.notes.iter().filter(|_| shown).map(|n| div().flex_none().w_full().min_w_0().pl(px(32.)).pr(px(10.)).py(px(3.)).child(Label::muted(n.clone()).size(small).selectable(SharedString::from(n.clone()))).into_any_element()));
        }
        div()
            .debug_selector(|| "chat-workflow-tasks".into())
            .flex_none()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .max_h((pane_height * LIST_SHARE).min(px(LIST_MAX)))
            .scroll_y("chat-workflow-tasks")
            .py(px(4.))
            .children(rows)
            .into_any_element()
    }

    fn workflow_head(&self, w: &WorkflowStatus, now: Millis, open: bool, (done, all): (usize, usize), cx: &mut Context<Self>) -> Div {
        let small = cx.theme().metrics.text_xs;
        let (hover, accent, muted) = (cx.theme().colors.hover, cx.theme().colors.accent, cx.theme().colors.text_muted);
        let running = !w.state.is_finished();
        let narrow = self.compact_header;
        let color = match w.state {
            WorkflowState::Done => LabelColor::Success,
            WorkflowState::Failed => LabelColor::Danger,
            WorkflowState::Running | WorkflowState::Cancelled => LabelColor::Muted,
        };
        let words = show::progress_words(w, !narrow);
        let count = if narrow { format!("{done}/{all}") } else { format!("{done} of {all}") };
        let time = elapsed_text(w.finished_ms.unwrap_or(now).saturating_sub(w.created_ms));
        let cost = show::cost_words(w, false).filter(|_| !narrow);
        let mut tip = format!("{}\n{done} of {all} tasks done, {}{}.", w.goal, mlc_protocol::plural(w.spend.agents as usize, "agent"), if w.state.is_finished() { "" } else { " so far" });
        if let Some(c) = show::cost_words(w, true) {
            tip.push_str(&format!(" {c}."));
        }
        let end = if running {
            let stopping = self.workflow.cancelling;
            row()
                .flex_none()
                .gap(px(2.))
                .children(self.workflow_pause_button(w, narrow, cx))
                .child(
                    div().flex_none().debug_selector(|| WORKFLOW_CANCEL_SELECTOR.into()).child(
                        Button::ghost(WORKFLOW_CANCEL_SELECTOR, if stopping { "Cancelling…" } else { "Cancel" })
                            .size(ButtonSize::Sm)
                            .disabled(stopping || self.workflow.confirm)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.workflow.confirm = true;
                                cx.notify();
                            })),
                    ),
                )
        } else {
            div().flex_none().debug_selector(|| "chat-workflow-dismiss".into()).child(IconButton::new("chat-workflow-dismiss", icons::CLOSE).size(ButtonSize::Sm).tooltip("Dismiss").on_click(cx.listener(
                |this, _, _, cx| {
                    this.workflow.shown = None;
                    cx.notify();
                },
            )))
        };
        row()
            .flex_none()
            .w_full()
            .h(px(HEAD - 2.))
            .pr(px(6.))
            .gap(px(6.))
            .child(
                row()
                    .id("chat-workflow-head")
                    .debug_selector(|| "chat-workflow-head".into())
                    .flex_1()
                    .h_full()
                    .pl(px(10.))
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(move |d| d.bg(hover))
                    .tooltip(Tooltip::text(tip))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.workflow.open = Some(!open);
                        cx.notify();
                    }))
                    .child(glyph(if open { icons::CARET_DOWN } else { icons::CARET_RIGHT }).text_color(muted))
                    .child(glyph(icons::SPAWN).text_color(accent))
                    // In a narrow pane the phase would be three letters: the name takes its place, and the list says it. Where
                    // not all fits, the name gives way: the numbers and the buttons are always there.
                    .map(|d| {
                        let name = Label::new(w.name.clone()).bold().small().truncate();
                        if narrow && running {
                            return d.child(div().flex_1().min_w_0().child(name));
                        }
                        d.child(div().max_w(relative(0.4)).min_w_0().child(name))
                            .child(div().flex_1().min_w_0().child(Label::new(words).color(color).size(small).truncate()))
                    })
                    .child(div().flex_none().child(Label::muted(count).size(small)))
                    .child(div().flex_none().child(Label::faint(time).size(small)))
                    .children(cost.map(|c| div().flex_none().debug_selector(|| "chat-workflow-cost".into()).child(Label::faint(c).size(small)))),
            )
            .child(end)
    }

    /// Pause, or Resume. None while the budget holds it: only more money (the line below) lets it go on.
    fn workflow_pause_button(&self, w: &WorkflowStatus, narrow: bool, cx: &mut Context<Self>) -> Option<Div> {
        let (selector, label, icon, tip, action, what) = match &w.paused {
            None => ("chat-workflow-pause", "Pause", icons::PAUSE, "Every agent stops where it is; nothing is lost", WorkflowAction::Pause, "pause the workflow"),
            Some(p) if p.by == PausedBy::Budget => return None,
            Some(_) => ("chat-workflow-resume", "Resume", icons::PLAY, "Every agent goes on where it stopped", WorkflowAction::Resume, "resume the workflow"),
        };
        let off = self.workflow.steering || self.workflow.cancelling;
        let click = cx.listener(move |this, _: &gpui::ClickEvent, _, cx| this.steer_workflow(action.clone(), what, cx));
        let button = div().flex_none().debug_selector(move || selector.into());
        Some(if narrow {
            button.child(IconButton::new(selector, icon).size(ButtonSize::Sm).disabled(off).tooltip(label).on_click(click))
        } else {
            button.child(Button::ghost(selector, label).size(ButtonSize::Sm).disabled(off).tooltip(tip).on_click(click))
        })
    }

    /// A line that opens: a phase, a list, the findings. `id`: its kind and its name, so that it stays the same line when
    /// others come before it.
    #[allow(clippy::too_many_arguments)]
    fn workflow_fold(&self, id: (&'static str, &str), fold: String, shown: bool, opens: bool, left: f32, title: String, words: String, color: LabelColor, tip: &str, cx: &mut Context<Self>) -> AnyElement {
        let small = cx.theme().metrics.text_xs;
        let (hover, muted) = (cx.theme().colors.hover, cx.theme().colors.text_muted);
        let id = SharedString::from(format!("{}-{}", id.0, id.1));
        let selector = id.to_string();
        row()
            .id(id)
            .debug_selector(move || selector)
            .flex_none()
            .w_full()
            .h(px(LINE))
            .pl(px(left))
            .pr(px(10.))
            .gap(px(8.))
            .tooltip(Tooltip::text(tip.to_string()))
            .child(glyph(if !opens { icons::CLOCK } else if shown { icons::CARET_DOWN } else { icons::CARET_RIGHT }).text_color(muted))
            .child(div().flex_1().min_w_0().child(Label::muted(title).bold().size(small).truncate()))
            .when(!words.is_empty(), |d| d.child(div().flex_none().max_w(relative(0.6)).min_w_0().child(Label::new(words).color(color).size(small).truncate())))
            .when(opens, |d| {
                d.cursor_pointer().hover(move |d| d.bg(hover)).on_click(cx.listener(move |this, _, _, cx| {
                    this.workflow.folds.insert(fold.clone(), !shown);
                    cx.notify();
                }))
            })
            .into_any_element()
    }

    /// A finding or a requirement.
    fn workflow_fact(&self, text: String, about: String, word: &'static str, color: LabelColor, cx: &App) -> AnyElement {
        let small = cx.theme().metrics.text_xs;
        row()
            .flex_none()
            .w_full()
            .items_start()
            .gap(px(8.))
            .pl(px(32.))
            .pr(px(10.))
            .py(px(3.))
            .child(
                column()
                    .flex_1()
                    .child(div().w_full().min_w_0().child(Label::muted(text.clone()).size(small).selectable(SharedString::from(text))))
                    .when(!about.is_empty(), |d| d.child(div().w_full().min_w_0().child(Label::faint(about).size(small).truncate()))),
            )
            .child(div().flex_none().max_w(relative(0.4)).child(Label::new(word).color(color).size(small)))
            .into_any_element()
    }

    /// A task, below it the answers when its menu is open, and the agents that check it when they are.
    fn workflow_entry(&self, rows: &mut Vec<AnyElement>, e: &Entry, by: &str, now: Millis, left: f32, cx: &mut Context<Self>) {
        let fold = key("checks", &e.task.name);
        let shown = !e.checkers.is_empty() && self.workflow.unfolded(&fold, false);
        rows.push(self.workflow_task(e, by, now, left, shown, cx));
        // What waits for the owner has its answers at the top of the card.
        let orchestrator = e.task.ask.as_ref().is_some_and(|a| !a.owner);
        if orchestrator && self.workflow.deciding.as_ref().is_some_and(|d| d.tasks[..] == [e.task.name.clone()]) {
            rows.push(div().flex_none().w_full().min_w_0().pl(px(left + 22.)).pr(px(10.)).py(px(4.)).child(self.workflow_answers(&[e.task], cx)).into_any_element());
        }
        if shown {
            for c in &e.checkers {
                rows.push(self.workflow_task(&Entry { task: c, checkers: Vec::new() }, by, now, left + 22., false, cx));
            }
        }
    }

    fn workflow_task(&self, e: &Entry, by: &str, now: Millis, left: f32, checks_shown: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = e.task;
        let small = cx.theme().metrics.text_xs;
        let c = &cx.theme().colors;
        let hover = c.hover;
        let (icon, color) = look(t);
        let tint = match color {
            LabelColor::Accent => c.accent,
            LabelColor::Success => c.success,
            LabelColor::Danger => c.danger,
            LabelColor::Warning => c.warning,
            _ => c.text_faint,
        };
        let word = match &t.ask {
            Some(a) if a.owner => "waits for you".to_string(),
            Some(_) => format!("{by} decides"),
            None => show::state_word(t).to_string(),
        };
        let about = show::about(t);
        let time = match (&t.state, t.started_ms) {
            _ if t.ask.is_some() => word,
            (TaskState::Running, Some(from)) if !t.queued => format!("{word} {}", elapsed_text(now.saturating_sub(from))),
            (TaskState::Done { .. } | TaskState::Failed { .. }, Some(from)) => {
                format!("{word} {}", elapsed_text(t.finished_ms.unwrap_or(from).saturating_sub(from)))
            }
            _ => word,
        };
        let room = self.other_room(t.agent, cx);
        let mut tip = vec![t.goal.clone()];
        if about != t.goal {
            tip.push(about.clone());
        }
        if let Some(outside) = t.changed.as_ref().map(|c| c.outside.join(", ")).filter(|o| !o.is_empty()) {
            tip.push(format!("It also changed files that are not its own: {outside}"));
        }
        if room.is_some() {
            tip.push("Click to open the agent's room.".into());
        }
        let narrow = self.compact_header;
        let name = Label::new(t.name.clone()).size(small).truncate();
        let marks = show::marks(t).join(" · ");
        let id = SharedString::from(format!("chat-workflow-task-{}", t.name));
        let selector = id.to_string();
        let menu = t.ask.as_ref().filter(|a| !a.owner).map(|_| {
            let (id, task) = (SharedString::from(format!("chat-workflow-menu-{}", t.name)), t.name.clone());
            let selector = id.to_string();
            let open = self.workflow.deciding.as_ref().is_some_and(|d| d.tasks[..] == [t.name.clone()]);
            div().flex_none().debug_selector(move || selector).child(IconButton::new(id, icons::MORE).size(ButtonSize::Sm).selected(open).tooltip("Decide it yourself").on_click(cx.listener(
                move |this, _, window, cx| {
                    if open {
                        this.workflow.deciding = None;
                        cx.notify();
                    } else {
                        this.decide_about(vec![task.clone()], None, window, cx);
                    }
                },
            )))
        });
        let checks = (!e.checkers.is_empty()).then(|| {
            let (id, fold) = (SharedString::from(format!("chat-workflow-checks-{}", t.name)), key("checks", &t.name));
            let (selector, n) = (id.to_string(), e.checkers.len());
            row()
                .id(id)
                .debug_selector(move || selector)
                .flex_none()
                .gap(px(2.))
                .cursor_pointer()
                .hover(move |d| d.bg(hover))
                .tooltip(Tooltip::text("The agents that checked it"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.workflow.folds.insert(fold.clone(), !checks_shown);
                    cx.notify();
                }))
                .child(Label::faint(if n == 1 { "1 look".into() } else { format!("{n} looks") }).size(small))
                .child(glyph(if checks_shown { icons::CARET_DOWN } else { icons::CARET_RIGHT }).text_color(cx.theme().colors.text_faint))
        });
        row()
            .id(id)
            .debug_selector(move || selector)
            .flex_none()
            .w_full()
            .h(px(LINE))
            .pl(px(left))
            .pr(px(10.))
            .gap(px(8.))
            .tooltip(Tooltip::text(tip.join("\n")))
            .when_some(room, |d, room| {
                d.cursor_pointer().hover(move |d| d.bg(hover)).on_click(cx.listener(move |this, _, _, cx| this.open_agent_room(room, cx)))
            })
            .child(glyph(icon).text_color(tint))
            .map(|d| {
                if narrow {
                    d.child(div().flex_1().min_w_0().child(name)).children(checks)
                } else {
                    let about_color = if matches!(t.state, TaskState::Failed { .. }) && t.ask.is_none() { LabelColor::Danger } else { LabelColor::Muted };
                    // The words give way to what can be pressed.
                    d.child(div().max_w(relative(0.35)).min_w_0().child(name))
                        .child(div().flex_1().min_w_0().child(Label::new(about).color(about_color).size(small).truncate()))
                        .when(!marks.is_empty(), |d| d.child(div().min_w_0().child(Label::faint(marks).size(small).truncate())))
                        .children(checks)
                }
            })
            .child(div().max_w(relative(0.5)).min_w_0().child(Label::new(time).color(color).size(small).truncate()))
            .children(menu)
            .into_any_element()
    }

    /// In a worker's chat: whom it works for, with the way back.
    fn render_works_for(&self, column_width: Pixels, cx: &mut Context<Self>) -> Option<(AnyElement, f32)> {
        let me = self.agent(cx)?.id;
        let s = self.store.read(cx);
        let (w, task) = s.works_for(me)?;
        let owner = w.owner.and_then(|o| s.agents.get(&o))?;
        let words = show::works_for(w, task, &format!("@{}", owner.spec.name));
        let room = self.other_room(w.owner, cx);
        let t = cx.theme();
        let (small, hover, muted) = (t.metrics.text_xs, t.colors.hover, t.colors.text_muted);
        let line = column().flex_none().w_full().max_w(column_width).pt(px(ABOVE)).child(
            row()
                .id(WORKFLOW_WORKS_FOR_SELECTOR)
                .debug_selector(|| WORKFLOW_WORKS_FOR_SELECTOR.into())
                .role(gpui::Role::Link)
                .aria_label(SharedString::from(words.clone()))
                .flex_none()
                .w_full()
                .h(px(WORKS_FOR))
                .px(px(10.))
                .gap(px(8.))
                .rounded(t.metrics.radius)
                .child(glyph(icons::REPLY).text_color(muted))
                .child(div().flex_1().min_w_0().child(Label::muted(words).size(small).truncate()))
                .when_some(room, |d, room| {
                    d.cursor_pointer()
                        .hover(move |d| d.bg(hover))
                        .tooltip(Tooltip::text("Go to the agent that runs the workflow"))
                        .on_click(cx.listener(move |this, _, _, cx| this.open_agent_room(room, cx)))
                }),
        );
        Some((line.into_any_element(), ABOVE + WORKS_FOR))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app offers no merging, so no answer may sound like it.
    #[test]
    fn the_answers_do_not_speak_of_merging() {
        for act in [Act::Retry, Act::Accept, Act::Skip] {
            let (button, question, yes) = answer_words(act);
            assert!(![button, question, yes].concat().to_lowercase().contains("merg"), "{question}");
        }
    }
}
