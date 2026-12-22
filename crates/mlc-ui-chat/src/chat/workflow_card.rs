//! The workflow of an agent on Pragma, in its own chat (docs/specs/pragma.md §8): a card above the box with the phases,
//! one line per task, what it waits for and Cancel. A worker's chat has one line that says whom it works for.
//!
//! The card is one of the parts that wait above the box (`ChatWidget::render_waiting`): in a short pane it gives way and
//! scrolls with them, and its list of tasks scrolls inside itself. It stays a moment after the end (a failed one until it
//! is dismissed), and only when the end was seen here: an old workflow never comes back with the chat.

use std::collections::HashMap;
use std::time::Duration;

use gpui::{AnyElement, App, Context, Div, Pixels, div, prelude::*, px, relative};
use mlc_protocol::*;
use mlc_ui_kit::layout::{column, row};
use mlc_ui_kit::{Button, ButtonSize, IconButton, Label, LabelColor, ScrollExt, Tooltip, elapsed_text, icons};
use mlc_ui_theme::ActiveTheme;

use super::ChatWidget;

pub const WORKFLOW_CARD_SELECTOR: &str = "chat-workflow";
pub const WORKFLOW_CANCEL_SELECTOR: &str = "chat-workflow-cancel";
pub const WORKFLOW_STOP_SELECTOR: &str = "chat-workflow-stop";
pub const WORKFLOW_WORKS_FOR_SELECTOR: &str = "chat-works-for";

/// How long a workflow that ended (done or cancelled) stays on screen.
const LINGER_MS: u64 = 15_000;
/// The list of tasks takes at most this much, and at most this share of the pane.
const LIST_MAX: f32 = 220.;
const LIST_SHARE: f32 = 0.3;
const HEAD: f32 = 36.;
const LINE: f32 = 26.;
const WORKS_FOR: f32 = 28.;
const ABOVE: f32 = 4.;

/// What the card remembers between frames.
#[derive(Default)]
pub(super) struct WorkflowUi {
    /// The workflow on screen and the agent that runs it.
    shown: Option<(AgentId, WorkflowId)>,
    /// When its end was first seen here.
    ended_ms: Option<Millis>,
    /// The owner opened or closed the list; `None`: open, except in a short pane.
    open: Option<bool>,
    /// Phases the owner opened or closed; the others show their tasks only while they are the current one.
    phases: HashMap<usize, bool>,
    /// "Stop the workflow?" is asked.
    confirm: bool,
    /// `CancelWorkflow` was sent.
    cancelling: bool,
    /// The clock runs.
    ticking: bool,
}

impl WorkflowUi {
    fn show(&mut self, agent: AgentId, id: &str) {
        if self.shown.as_ref().is_some_and(|(a, w)| *a == agent && w == id) {
            return;
        }
        self.shown = Some((agent, id.to_string()));
        self.ended_ms = None;
        self.phases.clear();
        self.confirm = false;
        self.cancelling = false;
    }
}

fn glyph(icon: &'static str) -> Div { div().flex_none().font_family(icons::FONT).text_size(px(14.)).child(icon) }

/// The first line that says something.
fn first_line(s: &str) -> String { s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().chars().take(200).collect() }

/// Glyph, word and colour of a task's state: never the colour alone.
fn look(state: &TaskState) -> (&'static str, &'static str, LabelColor) {
    match state {
        TaskState::Waiting => (icons::CLOCK, "Waiting", LabelColor::Faint),
        TaskState::Running => (icons::PLAY, "Running", LabelColor::Accent),
        TaskState::Done { .. } => (icons::CHECK, "Done", LabelColor::Success),
        TaskState::Failed { .. } => (icons::CLOSE, "Failed", LabelColor::Danger),
        TaskState::Skipped => (icons::MINUS, "Skipped", LabelColor::Faint),
        TaskState::Cancelled => (icons::MINUS, "Cancelled", LabelColor::Faint),
    }
}

/// "4 done, 1 failed", or how many wait.
fn phase_words(p: &PhaseStatus) -> (String, LabelColor) {
    let count = |f: fn(&TaskState) -> bool| p.tasks.iter().filter(|t| f(&t.state)).count();
    let parts = [
        (count(|s| *s == TaskState::Running), "running"),
        (count(|s| matches!(s, TaskState::Done { .. })), "done"),
        (count(|s| matches!(s, TaskState::Failed { .. })), "failed"),
        (count(|s| *s == TaskState::Waiting), "waiting"),
        (count(|s| *s == TaskState::Skipped), "skipped"),
        (count(|s| *s == TaskState::Cancelled), "cancelled"),
    ];
    let words: Vec<String> = parts.iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{n} {what}")).collect();
    (words.join(", "), if parts[2].0 > 0 { LabelColor::Danger } else { LabelColor::Faint })
}

impl ChatWidget {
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
    fn keep_workflow_clock(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.workflow.ticking, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let on = this.update(cx, |this, cx| {
                    let ui = &mut this.workflow;
                    let failed = |id: &str, cx: &App| this.store.read(cx).workflow(id).is_some_and(|w| w.state == WorkflowState::Failed);
                    ui.ticking = ui.shown.as_ref().is_some_and(|(_, id)| !failed(id, cx));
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

    /// The card, or the line of a worker's chat, with the least height that says what it is about (`budget::Shown`).
    pub(super) fn render_workflow(&mut self, column_width: Pixels, pane_height: Pixels, cx: &mut Context<Self>) -> Option<(AnyElement, f32)> {
        let now = now_ms();
        let Some(w) = self.shown_workflow(now, cx) else { return self.render_works_for(column_width, cx) };
        self.keep_workflow_clock(cx);
        let running = !w.state.is_finished();
        let open = self.workflow.open.unwrap_or(!self.compact_height);
        let waiting = w.waiting.clone().filter(|_| running);
        let confirm = self.workflow.confirm && running;

        let (radius, small) = (cx.theme().metrics.radius, cx.theme().metrics.text_xs);
        let c = &cx.theme().colors;
        let (surface, border, accent, warning) = (c.surface, c.border, c.accent, c.warning);
        let edge = match w.state {
            _ if waiting.is_some() => warning.opacity(0.5),
            WorkflowState::Failed => c.danger.opacity(0.5),
            _ => c.border_strong,
        };
        let (done, all) = w.progress();
        let head = self.workflow_head(&w, now, open, (done, all), cx);
        let part = if all == 0 { 0. } else { done as f32 / all as f32 };
        let bar = div().flex_none().w_full().h(px(2.)).bg(border).child(div().h_full().w(relative(part)).bg(accent));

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
                        div().flex_none().child(Button::ghost("chat-workflow-keep", "Keep going").size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| {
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
        if let Some(wait) = &waiting {
            // A merge is decided in this chat, in its card above; the rest in the worker's room.
            let room = if wait.kind == WaitKind::Merge { None } else { self.other_room(wait.agent, cx) };
            let icon = match wait.kind {
                WaitKind::Merge => icons::BRANCH,
                WaitKind::Limit | WaitKind::Room | WaitKind::Provider | WaitKind::Plan => icons::CLOCK,
                WaitKind::Owner | WaitKind::Paused | WaitKind::Other => icons::WARNING,
            };
            card = card.child(
                row()
                    .id("chat-workflow-waiting")
                    .debug_selector(|| "chat-workflow-waiting".into())
                    .flex_none()
                    .gap(px(8.))
                    .min_h(px(LINE))
                    .px(px(10.))
                    .py(px(4.))
                    .bg(warning.opacity(0.08))
                    .child(glyph(icon).text_color(warning))
                    .child(div().flex_1().min_w_0().child(wait.text.clone()))
                    .child(Label::faint(elapsed_text(now.saturating_sub(wait.since_ms))).size(small))
                    .when_some(room, |d, room| {
                        d.cursor_pointer()
                            .hover(move |d| d.bg(warning.opacity(0.14)))
                            .tooltip(Tooltip::text("Open the agent's room"))
                            .on_click(cx.listener(move |this, _, _, cx| this.open_agent_room(room, cx)))
                    }),
            );
        }
        if open {
            let mut list = div()
                .debug_selector(|| "chat-workflow-tasks".into())
                .flex_none()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .max_h((pane_height * LIST_SHARE).min(px(LIST_MAX)))
                .scroll_y("chat-workflow-tasks")
                .py(px(4.));
            for (pi, p) in w.phases.iter().enumerate() {
                let shown = self.workflow.phases.get(&pi).copied().unwrap_or(pi == w.current_phase);
                list = list.child(self.workflow_phase(pi, p, shown, cx));
                if shown {
                    for (ti, t) in p.tasks.iter().enumerate() {
                        list = list.child(self.workflow_task(pi * mlc_protocol::workflow::MAX_TASKS_PER_PHASE + ti, t, now, cx));
                    }
                }
            }
            card = card.child(list);
        }
        let floor = ABOVE + HEAD + if confirm || waiting.is_some() { LINE } else { 0. };
        Some((div().flex_none().w_full().max_w(column_width).pt(px(ABOVE)).child(card).into_any_element(), floor))
    }

    fn workflow_head(&self, w: &WorkflowStatus, now: Millis, open: bool, (done, all): (usize, usize), cx: &mut Context<Self>) -> Div {
        let small = cx.theme().metrics.text_xs;
        let (hover, accent, muted) = (cx.theme().colors.hover, cx.theme().colors.accent, cx.theme().colors.text_muted);
        let running = !w.state.is_finished();
        let narrow = self.compact_header;
        let (words, color) = match w.state {
            WorkflowState::Running => {
                let n = (w.current_phase + 1).min(w.phases.len());
                let name = w.phases.get(w.current_phase).filter(|_| !narrow).map(|p| format!(": {}", p.name)).unwrap_or_default();
                (format!("Phase {n} of {}{name}", w.phases.len()), LabelColor::Muted)
            }
            WorkflowState::Done => ("Done".into(), LabelColor::Success),
            WorkflowState::Failed => ("Failed".into(), LabelColor::Danger),
            WorkflowState::Cancelled => ("Cancelled".into(), LabelColor::Muted),
        };
        let count = if narrow { format!("{done}/{all}") } else { format!("{done} of {all} tasks") };
        let time = elapsed_text(w.finished_ms.unwrap_or(now).saturating_sub(w.created_ms));
        let end = if running {
            let stopping = self.workflow.cancelling;
            div().flex_none().debug_selector(|| WORKFLOW_CANCEL_SELECTOR.into()).child(
                Button::ghost(WORKFLOW_CANCEL_SELECTOR, if stopping { "Cancelling…" } else { "Cancel" })
                    .size(ButtonSize::Sm)
                    .disabled(stopping || self.workflow.confirm)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.workflow.confirm = true;
                        cx.notify();
                    })),
            )
        } else {
            div().flex_none().child(IconButton::new("chat-workflow-dismiss", icons::CLOSE).size(ButtonSize::Sm).tooltip("Dismiss").on_click(cx.listener(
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
                    .flex_1()
                    .h_full()
                    .pl(px(10.))
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(move |d| d.bg(hover))
                    .tooltip(Tooltip::text(w.goal.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.workflow.open = Some(!open);
                        cx.notify();
                    }))
                    .child(glyph(if open { icons::CARET_DOWN } else { icons::CARET_RIGHT }).text_color(muted))
                    .child(glyph(icons::SPAWN).text_color(accent))
                    .child(div().flex_none().max_w(relative(0.4)).min_w_0().child(Label::new(w.name.clone()).bold().small().truncate()))
                    .child(div().flex_1().min_w_0().child(Label::new(words).color(color).size(small).truncate()))
                    .child(div().flex_none().child(Label::muted(count).size(small)))
                    .child(div().flex_none().child(Label::faint(time).size(small))),
            )
            .child(end)
    }

    fn workflow_phase(&self, pi: usize, p: &PhaseStatus, shown: bool, cx: &mut Context<Self>) -> AnyElement {
        let small = cx.theme().metrics.text_xs;
        let (hover, muted) = (cx.theme().colors.hover, cx.theme().colors.text_muted);
        let (words, color) = phase_words(p);
        row()
            .id(("chat-workflow-phase", pi))
            .flex_none()
            .w_full()
            .h(px(LINE))
            .px(px(10.))
            .gap(px(8.))
            .cursor_pointer()
            .hover(move |d| d.bg(hover))
            .tooltip(Tooltip::text(p.goal.clone()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.workflow.phases.insert(pi, !shown);
                cx.notify();
            }))
            .child(glyph(if shown { icons::CARET_DOWN } else { icons::CARET_RIGHT }).text_color(muted))
            .child(div().flex_1().min_w_0().child(Label::muted(format!("{}. {}", pi + 1, p.name)).bold().size(small).truncate()))
            .child(div().flex_none().child(Label::new(words).color(color).size(small)))
            .into_any_element()
    }

    fn workflow_task(&self, ix: usize, t: &TaskStatus, now: Millis, cx: &mut Context<Self>) -> AnyElement {
        let small = cx.theme().metrics.text_xs;
        let c = &cx.theme().colors;
        let hover = c.hover;
        let (icon, word, color) = look(&t.state);
        let tint = match color {
            LabelColor::Accent => c.accent,
            LabelColor::Success => c.success,
            LabelColor::Danger => c.danger,
            _ => c.text_faint,
        };
        // What came out of it, or what it is for.
        let (about, about_color) = match &t.state {
            TaskState::Done { summary } => (first_line(summary), LabelColor::Muted),
            TaskState::Failed { error } => (first_line(error), LabelColor::Danger),
            _ => (String::new(), LabelColor::Faint),
        };
        let about = if about.is_empty() { first_line(&t.goal) } else { about };
        let time = match (&t.state, t.started_ms) {
            (TaskState::Running, Some(from)) => format!("{word} {}", elapsed_text(now.saturating_sub(from))),
            (TaskState::Done { .. } | TaskState::Failed { .. }, Some(from)) => {
                format!("{word} {}", elapsed_text(t.finished_ms.unwrap_or(from).saturating_sub(from)))
            }
            _ => word.to_string(),
        };
        let room = self.other_room(t.agent, cx);
        let tip = if room.is_some() { format!("{about}\nClick to open the agent's room.") } else { about.clone() };
        let narrow = self.compact_header;
        let name = Label::new(t.name.clone()).size(small).truncate();
        row()
            .id(("chat-workflow-task", ix))
            .debug_selector(move || format!("chat-workflow-task-{ix}"))
            .flex_none()
            .w_full()
            .h(px(LINE))
            .pl(px(32.))
            .pr(px(10.))
            .gap(px(8.))
            .tooltip(Tooltip::text(tip))
            .when_some(room, |d, room| {
                d.cursor_pointer().hover(move |d| d.bg(hover)).on_click(cx.listener(move |this, _, _, cx| this.open_agent_room(room, cx)))
            })
            .child(glyph(icon).text_color(tint))
            .map(|d| {
                if narrow {
                    d.child(div().flex_1().min_w_0().child(name))
                } else {
                    d.child(div().flex_none().max_w(relative(0.4)).min_w_0().child(name))
                        .child(div().flex_1().min_w_0().child(Label::new(about).color(about_color).size(small).truncate()))
                        .children(t.effort.clone().map(|e| div().flex_none().child(Label::faint(e).size(small))))
                }
            })
            .child(div().flex_none().child(Label::new(time).color(color).size(small)))
            .into_any_element()
    }

    /// In a worker's chat: whom it works for, with the way back.
    fn render_works_for(&self, column_width: Pixels, cx: &mut Context<Self>) -> Option<(AnyElement, f32)> {
        let me = self.agent(cx)?.id;
        let s = self.store.read(cx);
        let (w, task) = s
            .workflows
            .list
            .iter()
            .filter(|w| !w.state.is_finished())
            .find_map(|w| w.phases.iter().flat_map(|p| &p.tasks).find(|t| t.agent == Some(me)).map(|t| (w, t)))?;
        let owner = w.owner.and_then(|o| s.agents.get(&o))?;
        let words = format!("Works for @{}: {}, {}", owner.spec.name, w.name, task.name);
        let room = self.other_room(w.owner, cx);
        let t = cx.theme();
        let (small, hover, muted) = (t.metrics.text_xs, t.colors.hover, t.colors.text_muted);
        let line = column().flex_none().w_full().max_w(column_width).pt(px(ABOVE)).child(
            row()
                .id(WORKFLOW_WORKS_FOR_SELECTOR)
                .debug_selector(|| WORKFLOW_WORKS_FOR_SELECTOR.into())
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
