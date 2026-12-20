//! The chat's tab-strip toolbar (`Widget::toolbar`): the channel's topic and the room
//! agent's branch, the agent's status and the Chat / Trajectory toggle. Right-click
//! opens the room menu.
//!
//! An agent that waits on a usage hold (docs/specs/usage.md §5) reads "<name> · waiting for Claude's 5-hour limit ·
//! resumes at 2:00 pm" with the Waiting dot, its short state ("Waiting until 2:00 pm") and a small meter chip
//! ("5-hour 100%", "$5.03 of $5.00").
use super::*;
use mlc_protocol::usage::{HoldReason, UsageHold};
use mlc_ui_kit::{Button, ButtonSize};

/// Debug selector of the topic / branch element (tests only).
pub const ROOM_INFO_SELECTOR: &str = "chat-room-info";
/// Debug selector of the agent's status while it waits on a usage hold (tests only).
pub const HELD_STATUS_SELECTOR: &str = "chat-status-held";
/// Debug selector of the meter chip next to a held agent's status (tests only).
pub const HOLD_METER_SELECTOR: &str = "chat-hold-meter";

/// Lives in the tab strip and observes only its own conversation. The chat
/// notifies for many reasons (streaming, scrolling); the toolbar re-renders
/// only when what it shows changed.
pub(super) struct ChatToolbar {
    chat: gpui::WeakEntity<ChatWidget>,
    shown: Option<ToolbarKey>,
    _watch: Subscription,
}

/// Everything the toolbar displays.
#[derive(PartialEq)]
struct ToolbarKey {
    room: Option<Room>,
    tab: ChatTab,
    compact: bool,
    steps: usize,
    busy: bool,
    agent: Option<(String, AgentState)>,
    /// Cards of the room's agent waiting for the owner (a held agent shows "Waiting for you", never "Thinking").
    waiting: usize,
    /// The usage hold the agent waits on, in the words shown (they change with the clock).
    hold: Option<HeldStatus>,
    topic: Option<String>,
    branch: Option<String>,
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
            compact: chat.compact_header,
            steps: chat.activity.step_count(),
            busy: chat.is_busy(cx),
            agent: chat.agent(cx).map(|a| (a.spec.name, a.state)),
            waiting: chat.agent_waiting(cx),
            hold: chat.held_status(now_ms(), cx),
            topic,
            branch,
        }
    }
}

impl ChatWidget {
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
        Self { chat: owner.downgrade(), shown: None, _watch: watch }
    }
}

impl Render for ChatToolbar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner) = self.chat.upgrade() else {
            return div().into_any_element();
        };
        let chat = owner.read(cx);
        let Some(room) = chat.room else {
            return div().into_any_element();
        };
        let agent = chat.agent(cx);
        let compact = chat.compact_header;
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
