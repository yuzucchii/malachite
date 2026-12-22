//! The chat's tab-strip toolbar (`Widget::toolbar`): the channel's topic and the room
//! agent's branch, the agent's status and the Chat / Trajectory toggle. Right-click
//! opens the room menu.
//!
//! An agent that waits on a usage hold (docs/specs/usage.md §5) reads "<name> · waiting for Claude's 5-hour limit ·
//! resumes at 2:00 pm" with the Waiting dot, its short state ("Waiting until 2:00 pm") and a small meter chip
//! ("5-hour 100%", "$5.03 of $5.00").
//!
//! An agent with a goal or a timed nudge (docs/specs/autonomy.md §3.7) shows a chip for each: "Goal: finish the rig ·
//! 4 nudges · last 2 min ago", "Nudged every 10 min · next in 4 min". Clicking one opens its card: the goal in full,
//! the last nudges, Pause or Resume, and Clear goal or Stop nudging.
use super::*;
use gpui::{Anchor, AnchoredPositionMode, ClickEvent, Point, Task, anchored, deferred};
use mlc_protocol::watch::{WatchId, WatchKind};
use mlc_ui_state::AutonomyChip;
use mlc_protocol::usage::{HoldReason, UsageHold};
use mlc_ui_kit::{Button, ButtonSize};

/// Debug selector of the topic / branch element (tests only).
pub const ROOM_INFO_SELECTOR: &str = "chat-room-info";
/// Debug selector of the agent's status while it waits on a usage hold (tests only).
pub const HELD_STATUS_SELECTOR: &str = "chat-status-held";
/// Debug selector of the meter chip next to a held agent's status (tests only).
pub const HOLD_METER_SELECTOR: &str = "chat-hold-meter";
/// Debug selector of the goal chip of the room's agent.
pub const GOAL_CHIP_SELECTOR: &str = "chat-goal-chip";
/// Debug selector of the nudge chip of the room's agent.
pub const NUDGE_CHIP_SELECTOR: &str = "chat-nudge-chip";
/// Debug selector of the card a goal or nudge chip opens.
pub const AUTONOMY_CARD_SELECTOR: &str = "chat-autonomy-card";
/// Debug selector of the card's Pause / Resume button.
pub const AUTONOMY_PAUSE_SELECTOR: &str = "chat-autonomy-pause";
/// Longest a header chip gets before it is cut (its tooltip has the whole text).
const AUTONOMY_CHIP_MAX_W: f32 = 260.;

/// Lives in the tab strip and observes only its own conversation. The chat
/// notifies for many reasons (streaming, scrolling); the toolbar re-renders
/// only when what it shows changed.
pub(super) struct ChatToolbar {
    chat: gpui::WeakEntity<ChatWidget>,
    shown: Option<ToolbarKey>,
    /// The goal or nudge whose card is open, and where it was clicked.
    open: Option<(WatchId, Point<Pixels>)>,
    /// The last Pause, Resume or Clear that failed, shown on the card.
    error: Option<String>,
    _watch: Subscription,
}

/// Everything the toolbar displays.
#[derive(PartialEq)]
struct ToolbarKey {
    room: Option<Room>,
    tab: ChatTab,
    steps: usize,
    busy: bool,
    agent: Option<(String, AgentState)>,
    /// Cards of the room's agent waiting for the owner (a held agent shows "Waiting for you", never "Thinking").
    waiting: usize,
    /// The usage hold the agent waits on, in the words shown (they change with the clock).
    hold: Option<HeldStatus>,
    topic: Option<String>,
    branch: Option<String>,
    /// The goal and nudge chips, in the words shown (they change with the clock).
    autonomy: Vec<AutonomyChip>,
}

/// How the header shows an agent that waits on a usage hold.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct HeldStatus {
    /// After the name: "waiting for Claude's 5-hour limit · resumes at 2:00 pm".
    pub status: String,
    /// Next to the dot: "Waiting until 2:00 pm", "Paused until Fri 2:00 pm", "Stopped at its cap".
    pub short: String,
    /// The meter chip ("5-hour 100%", "$5.03 of $5.00 (est.)") and its tooltip (every meter of the provider).
    pub meter: Option<(String, String)>,
}

/// The hold `agent` waits on, as the header shows it at `now`; `None` while it is not held, while it works (a turn
/// that is still running wins), or with an mlcd without usage.v1.
pub(super) fn held_status(s: &StoreState, agent: &AgentInfo, now: Millis) -> Option<HeldStatus> {
    if matches!(agent.state, AgentState::Thinking | AgentState::RunningTool { .. }) {
        return None;
    }
    let hold = s.hold_of(agent.id)?;
    let status = s.hold_status(agent.id, now)?;
    let label = s.hold_label(agent.id, now).unwrap_or_else(|| "waiting".into());
    let mut short = label;
    if let Some(first) = short.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    Some(HeldStatus { status, short, meter: hold_meter(s, agent.id, hold, now) })
}

/// The small meter chip of a held agent: the window it waits for ("5-hour 100%"), or its dollars against the cap
/// ("$5.03 of $5.00"). The tooltip lists every meter of the provider.
fn hold_meter(s: &StoreState, agent: AgentId, h: &UsageHold, now: Millis) -> Option<(String, String)> {
    let text = match h.reason {
        HoldReason::SpendCap => s.spend_text(agent)?,
        HoldReason::LimitReached | HoldReason::PauseOnWarning | HoldReason::Other => {
            let report = s.usage_report(&h.provider, &h.account).or_else(|| s.report_for(&h.provider))?;
            let windows = report.meter.windows();
            let named = h.window.as_deref().map(str::trim).filter(|w| !w.is_empty());
            let w = windows
                .iter()
                .find(|w| named.is_some_and(|n| n == w.label || n == w.id))
                .or_else(|| windows.iter().find(|w| w.status.is_rejected()))
                .or_else(|| report.meter.binding_window())?;
            let pct = w.used_pct?.clamp(0.0, 100.0).round() as u32;
            format!("{} {pct}%", w.label)
        }
    };
    let lines = s.meter_lines(&h.provider, now);
    let tip = if lines.is_empty() { text.clone() } else { lines.join("\n") };
    Some((text, tip))
}

/// The channel's topic (channels only; posts have their title) and the room
/// agent's branch: `(topic, "{agent} on branch {branch}")`.
pub(super) fn room_info(chat: &ChatWidget, cx: &App) -> (Option<String>, Option<String>) {
    let Some(room) = chat.room else { return (None, None) };
    let s = chat.store.read(cx);
    let topic = room.thread.is_none().then(|| s.channel(room.channel).and_then(|ch| ch.topic.clone())).flatten().filter(|t| !t.trim().is_empty());
    let branch = s.agent_in_room(room).filter(|a| !a.branch.is_empty()).map(|a| format!("{} on branch {}", a.spec.name, a.branch));
    (topic, branch)
}

impl ToolbarKey {
    fn of(chat: &ChatWidget, cx: &App) -> Self {
        let room = chat.room;
        let (topic, branch) = room_info(chat, cx);
        Self {
            room,
            tab: chat.tab,
            steps: chat.activity.step_count(),
            busy: chat.is_busy(cx),
            agent: chat.agent(cx).map(|a| (a.spec.name, a.state)),
            waiting: chat.agent_waiting(cx),
            hold: chat.held_status(now_ms(), cx),
            topic,
            branch,
            autonomy: chat.autonomy_chips(now_ms(), cx),
        }
    }
}

impl ChatWidget {
    /// The goal and nudge chips of the room's agent (goal first; none in a room without an agent).
    pub fn autonomy_chips(&self, now: Millis, cx: &App) -> Vec<AutonomyChip> {
        let Some(room) = self.room else { return Vec::new() };
        let s = self.store.read(cx);
        s.agent_in_room(room).map(|a| s.autonomy_chips(a.id, now)).unwrap_or_default()
    }

    /// The room agent's usage hold as the header shows it (`None` when it does not wait on one).
    pub(super) fn held_status(&self, now: Millis, cx: &App) -> Option<HeldStatus> {
        let room = self.room?;
        let s = self.store.read(cx);
        held_status(s, s.agent_in_room(room)?, now)
    }

    /// What the header says about the room's agent after its name, as its tooltip and screen readers read it:
    /// "Atlas · waiting for Claude's 5-hour limit · resumes at 2:00 pm", "Quill · Thinking"; `None` for an idle agent
    /// (no status is shown) or a room without one.
    pub fn header_status(&self, cx: &App) -> Option<String> {
        let agent = self.agent(cx)?;
        if let Some(h) = self.held_status(now_ms(), cx) {
            return Some(format!("{} · {}", agent.spec.name, h.status));
        }
        let waiting = self.agent_waiting(cx) > 0;
        if waiting && matches!(agent.state, AgentState::Idle | AgentState::Thinking) {
            return Some(format!("{} · waiting for your answer on a card", agent.spec.name));
        }
        if !waiting && matches!(agent.state, AgentState::Idle) {
            return None;
        }
        Some(format!("{} · {}", agent.spec.name, agent_status(&agent.state).1))
    }
}

impl ChatToolbar {
    pub(super) fn new(owner: &Entity<ChatWidget>, cx: &mut Context<Self>) -> Self {
        let watch = cx.observe(owner, |this: &mut Self, chat, cx| {
            let key = ToolbarKey::of(chat.read(cx), cx);
            if this.shown.as_ref() != Some(&key) {
                this.shown = Some(key);
                cx.notify();
            }
        });
        Self { chat: owner.downgrade(), shown: None, open: None, error: None, _watch: watch }
    }

    /// Pause, Resume, or Clear goal / Stop nudging from a chip's card.
    fn act(&mut self, chip: &AutonomyChip, action: CardAction, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.upgrade() else { return };
        let store = chat.read(cx).store.clone();
        let id = chip.watch;
        let agent = store.read(cx).watch(id).map(|w| w.agent);
        let kind = chip.kind;
        let task: Task<Result<(), String>> = store.update(cx, |s, cx| match action {
            CardAction::Pause => {
                let t = s.watch_pause(id, cx);
                cx.background_spawn(async move { t.await.map(|_| ()) })
            }
            CardAction::Resume => {
                let t = s.watch_resume(id, cx);
                cx.background_spawn(async move { t.await.map(|_| ()) })
            }
            CardAction::Clear => match (kind, agent) {
                (WatchKind::Goal, Some(a)) => s.goal_clear(a, cx),
                (WatchKind::Nudge, Some(a)) => s.nudge_off(a, cx),
                _ => s.watch_remove(id, cx),
            },
        });
        self.error = None;
        if matches!(action, CardAction::Clear) {
            self.open = None;
        }
        cx.spawn(async move |this, cx| {
            if let Err(e) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(e);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    /// The card of an open chip: the goal or message in full, its state, the last nudges and its buttons.
    fn autonomy_card(&self, chip: &AutonomyChip, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let t = &theme;
        let c = &t.colors;
        let now = now_ms();
        let (fires, title) = {
            let Some(chat) = self.chat.upgrade() else { return div().into_any_element() };
            let s = chat.read(cx).store.read(cx);
            let fires: Vec<String> = s
                .watch_fires(chip.watch)
                .iter()
                .rev()
                .take(5)
                .map(|f| format!("{} · {}", mlc_protocol::when::relative_local(f.at_ms, now), model::first_line(&f.what)))
                .collect();
            let title = match chip.kind {
                WatchKind::Goal => "Goal",
                WatchKind::Nudge => "Timed nudge",
                _ => "Watch",
            };
            (fires, title)
        };
        let state = match &chip.why {
            Some(why) => format!("{}: {why}", chip.state),
            None => chip.state.to_string(),
        };
        let clear = if chip.kind == WatchKind::Goal { "Clear goal" } else { "Stop nudging" };
        let paused = chip.is_paused();
        let (a, b) = (chip.clone(), chip.clone());
        div()
            .id("chat-autonomy-card")
            .debug_selector(|| AUTONOMY_CARD_SELECTOR.into())
            .occlude()
            .flex()
            .flex_col()
            .gap(px(8.))
            .w(px(340.))
            .p(px(12.))
            .rounded(t.metrics.radius_lg)
            .border_1()
            .border_color(c.border)
            .bg(c.elevated)
            .shadow_lg()
            .text_size(t.metrics.text_sm)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.open = None;
                cx.notify();
            }))
            .child(Label::new(title).small().bold())
            .when_some(chip.detail.clone(), |d, detail| d.child(div().min_w_0().text_color(c.text).child(detail)))
            .child(Label::muted(state).small())
            .child(Label::muted(chip.text.clone()).small())
            .when(!fires.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(Label::muted("Last nudges").small().bold())
                        .children(fires.into_iter().map(|f| div().min_w_0().truncate().text_color(c.text_muted).child(f))),
                )
            })
            .when_some(self.error.clone(), |d, e| d.child(div().text_color(c.danger).child(mlc_ui_kit::select::words("autonomy-error", e))))
            .when(chip.is_live(), |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().debug_selector(|| AUTONOMY_PAUSE_SELECTOR.into()).child(
                            Button::new("autonomy-pause", if paused { "Resume" } else { "Pause" })
                                .variant(mlc_ui_kit::ButtonVariant::Outline)
                                .size(ButtonSize::Sm)
                                .icon(if paused { icons::PLAY } else { icons::PAUSE })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.act(&a, if paused { CardAction::Resume } else { CardAction::Pause }, cx)
                                })),
                        ))
                        .child(div().flex_1())
                        .child(
                            Button::ghost("autonomy-clear", clear)
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |this, _, _, cx| this.act(&b, CardAction::Clear, cx))),
                        ),
                )
            })
            .into_any_element()
    }
}

#[derive(Clone, Copy)]
enum CardAction {
    Pause,
    Resume,
    Clear,
}

/// One goal or nudge chip of the header (paused ones are muted, a met goal is green).
fn autonomy_chip(chip: &AutonomyChip, compact: bool, cx: &mut Context<ChatToolbar>) -> AnyElement {
    let c = &cx.theme().colors;
    let (selector, icon) = match chip.kind {
        WatchKind::Goal => (GOAL_CHIP_SELECTOR, icons::STAR),
        _ => (NUDGE_CHIP_SELECTOR, icons::BELL),
    };
    let color = match chip.state {
        "Met" => c.success,
        "Paused" | "Ended" => c.text_faint,
        _ => c.text_muted,
    };
    let text = if compact {
        match chip.kind {
            WatchKind::Goal => "Goal".to_string(),
            _ => "Nudge".to_string(),
        }
    } else {
        chip.text.clone()
    };
    let tip = match (&chip.detail, &chip.why) {
        (Some(d), Some(w)) => format!("{}\n{d}\n{}: {w}", chip.text, chip.state),
        (Some(d), None) => format!("{}\n{d}", chip.text),
        (None, Some(w)) => format!("{}\n{}: {w}", chip.text, chip.state),
        (None, None) => chip.text.clone(),
    };
    let id = chip.watch;
    div()
        .id(SharedString::from(format!("{selector}-{}", id.0)))
        .debug_selector(move || selector.into())
        .flex_none()
        .min_w_0()
        .max_w(px(AUTONOMY_CHIP_MAX_W))
        .overflow_hidden()
        .cursor_pointer()
        .aria_label(chip.text.clone())
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
            this.open = if this.open.is_some_and(|(w, _)| w == id) { None } else { Some((id, ev.position())) };
            this.error = None;
            cx.notify();
        }))
        .child(Chip::new(text).icon(icon).color(color).tooltip(tip))
        .into_any_element()
}

/// Whether the pane whose header the toolbar is drawn in is narrow (`COMPACT_WIDTH`), in the frame being drawn. The dock lays
/// the header out before the chat under it, so the chat could only say how wide it was in the frame before: the tools
/// would be too long for the header of a pane that just got narrow, and be left out of it for a frame. The header is as
/// wide as its pane, which clips it.
fn narrow(window: &Window) -> bool { window.content_mask().bounds.size.width < px(COMPACT_WIDTH) }

impl Render for ChatToolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner) = self.chat.upgrade() else {
            return div().into_any_element();
        };
        let chat = owner.read(cx);
        let Some(room) = chat.room else {
            return div().into_any_element();
        };
        let agent = chat.agent(cx);
        let compact = narrow(window);
        let busy = chat.is_busy(cx);
        let (topic, branch) = room_info(chat, cx);
        let info: Vec<String> = topic.iter().chain(branch.iter()).cloned().collect();
        let info = (!info.is_empty()).then(|| info.join(" · "));
        let weak = self.chat.clone();
        let showing_steps = chat.tab == ChatTab::Trajectory;
        let steps = chat.activity.step_count();
        let waiting = chat.agent_waiting(cx) > 0;
        // Waiting on a usage hold wins over the agent's own state: it is idle until the limit resets.
        let held = chat.held_status(now_ms(), cx);
        let held_shown = held.is_some();
        let meter = held.as_ref().and_then(|h| h.meter.clone());
        let chips = chat.autonomy_chips(now_ms(), cx);
        if self.open.is_some_and(|(id, _)| !chips.iter().any(|c| c.watch == id)) {
            self.open = None;
        }
        let card = self.open.and_then(|(id, at)| chips.iter().find(|c| c.watch == id).map(|c| (c.clone(), at)));
        let chip_els: Vec<AnyElement> = chips.iter().map(|c| autonomy_chip(c, compact, cx)).collect();
        let card = card.map(|(chip, at)| {
            deferred(anchored().position_mode(AnchoredPositionMode::Window).anchor(Anchor::TopRight).position(at).snap_to_window_with_margin(px(10.)).child(self.autonomy_card(&chip, cx)))
                .priority(8)
        });
        let status = agent.filter(|a| held_shown || waiting || !matches!(a.state, AgentState::Idle)).map(|a| {
            if let Some(h) = held {
                return (DotStatus::Waiting, format!("{} · {}", a.spec.name, h.status), SharedString::from(h.short), HELD_STATUS_SELECTOR.to_string());
            }
            // Held on a card: the agent is idle and waits for the owner, which is not "Thinking".
            if waiting && matches!(a.state, AgentState::Idle | AgentState::Thinking) {
                return (DotStatus::Waiting, format!("{} · waiting for your answer on a card", a.spec.name), "Waiting".into(), "chat-status-waiting".into());
            }
            let (status, detail) = agent_status(&a.state);
            let short = status_label(&a.state, busy);
            (status, format!("{} · {detail}", a.spec.name), short.into(), format!("chat-status-{}", short.to_lowercase()))
        });

        div()
            .flex_none()
            .flex()
            .items_center()
            .ml(px(8.))
            .mr(px(if compact { 6. } else { 10. }))
            .gap(px(if compact { 8. } else { 12. }))
            .on_mouse_down(gpui::MouseButton::Right, move |ev, w, cx| {
                mlc_ui_state::show_menu(mlc_ui_state::Surface::Room(room), ev.position, w, cx)
            })
            .when_some(info, |d, info| {
                let t = cx.theme();
                let c = &t.colors;
                // Always there: the topic as a faint caption (a glyph when narrow
                // or without a topic), the topic and branch in the tooltip.
                d.child(
                    div()
                        .id(ROOM_INFO_SELECTOR)
                        .debug_selector(|| ROOM_INFO_SELECTOR.into())
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .min_w_0()
                        .max_w(px(240.))
                        .h(px(30.))
                        .text_color(c.text_faint)
                        .text_size(t.metrics.text_sm)
                        .aria_label(info.clone())
                        .tooltip(mlc_ui_kit::Tooltip::text(info))
                        .map(|d| match topic.filter(|_| !compact) {
                            Some(topic) => d.child(div().min_w_0().truncate().child(topic)),
                            None => d.child(div().font_family(icons::FONT).text_size(px(14.)).child(if branch.is_some() { icons::BRANCH } else { icons::INFO })),
                        }),
                )
            })
            .when_some(status, |d, (st, label, short, selector)| {
                let hint = label;
                d.child(
                    div()
                        .id("chat-status")
                        // `chat-status-finished`, `chat-status-working`, `chat-status-held`, … (tests only).
                        .debug_selector(move || selector)
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .h(px(30.))
                        .aria_label(hint.clone())
                        .tooltip(mlc_ui_kit::Tooltip::text(hint))
                        .child(StatusDot::new(st).pulse(busy && !waiting && !held_shown && !matches!(st, DotStatus::Waiting)))
                        .when(!compact, |d| d.child(div().min_w_0().max_w(px(200.)).child(Label::muted(short).small().truncate()))),
                )
            })
            .children(chip_els)
            .children(card)
            .when_some(meter.filter(|_| !compact), |d, (text, tip)| {
                d.child(
                    div()
                        .flex_none()
                        .debug_selector(|| HOLD_METER_SELECTOR.into())
                        .child(Chip::new(text).id("chat-hold-meter").icon(icons::GAUGE).tooltip(tip)),
                )
            })
            .when(showing_steps || steps > 0, |bar| {
                bar.child(
                    Button::ghost(
                        "chat-view",
                        if showing_steps && compact {
                            "Chat"
                        } else if showing_steps {
                            "Back to chat"
                        } else if compact {
                            "Steps"
                        } else {
                            "Trajectory"
                        },
                    )
                    .icon(if showing_steps { icons::CHEVRON_LEFT } else { icons::PULSE })
                    .size(ButtonSize::Sm)
                    .tooltip(if showing_steps {
                        format!("Show messages · {}", keys::label("escape"))
                    } else {
                        format!("Show trajectory · {steps} steps")
                    })
                    .on_click(move |_, window, cx| {
                        let tab = if showing_steps { ChatTab::Chat } else { ChatTab::Trajectory };
                        let _ = weak.update(cx, |this, cx| {
                            this.set_tab(tab, cx);
                            window.focus(&this.composer.focus_handle(cx), cx);
                        });
                    }),
                )
            })
            .into_any_element()
    }
}

/// Status dot and tooltip detail for an agent state.
pub(super) fn agent_status(state: &AgentState) -> (DotStatus, &'static str) {
    match state {
        AgentState::Idle => (DotStatus::Idle, "Idle"),
        AgentState::Thinking => (DotStatus::Busy, "Thinking"),
        AgentState::RunningTool { .. } => (DotStatus::Busy, "Running a tool"),
        AgentState::AwaitingPermission { .. } => (DotStatus::Waiting, "Needs approval"),
        AgentState::Stopped => (DotStatus::Offline, "Stopped"),
        AgentState::Failed { .. } => (DotStatus::Error, "Failed"),
        AgentState::Finished { .. } => (DotStatus::Offline, "Finished"),
    }
}

/// The short label next to the dot (`busy`: the room has a turn streaming).
pub(super) fn status_label(state: &AgentState, busy: bool) -> &'static str {
    let (dot, _) = agent_status(state);
    if busy && dot != DotStatus::Waiting {
        return "Working";
    }
    match (state, dot) {
        (AgentState::Finished { .. }, _) => "Finished",
        (_, DotStatus::Idle) => "Idle",
        (_, DotStatus::Busy) => "Working",
        (_, DotStatus::Waiting) => "Review",
        (_, DotStatus::Error) => "Error",
        _ => "Offline",
    }
}
