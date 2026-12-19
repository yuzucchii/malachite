//! The chat's tab-strip toolbar (`Widget::toolbar`): the channel's topic and the room
//! agent's branch, the agent's status and the Chat / Trajectory toggle. Right-click
//! opens the room menu.
use super::*;
use mlc_ui_kit::{Button, ButtonSize};

/// Debug selector of the topic / branch element (tests only).
pub const ROOM_INFO_SELECTOR: &str = "chat-room-info";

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
    topic: Option<String>,
    branch: Option<String>,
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
            topic,
            branch,
        }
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
        let status = agent.filter(|a| waiting || !matches!(a.state, AgentState::Idle)).map(|a| {
            // Held on a card: the agent is idle and waits for the owner, which is not "Thinking".
            if waiting && matches!(a.state, AgentState::Idle | AgentState::Thinking) {
                return (DotStatus::Waiting, format!("{} · waiting for your answer on a card", a.spec.name), "Waiting");
            }
            let (status, detail) = agent_status(&a.state);
            (status, format!("{} · {detail}", a.spec.name), status_label(&a.state, busy))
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
            .when_some(status, |d, (st, label, short)| {
                let hint = label;
                d.child(
                    div()
                        .id("chat-status")
                        // `chat-status-finished`, `chat-status-working`, … (tests only).
                        .debug_selector(|| format!("chat-status-{}", short.to_lowercase()))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .h(px(30.))
                        .aria_label(hint.clone())
                        .tooltip(mlc_ui_kit::Tooltip::text(hint))
                        .child(StatusDot::new(st).pulse(busy && !waiting && !matches!(st, DotStatus::Waiting)))
                        .when(!compact, |d| d.child(Label::muted(short).small())),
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
