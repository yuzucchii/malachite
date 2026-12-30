//! Who was told, and who waits for the owner.
//!
//! * Under a person's message that names agents, or that a routing rule handed to one: a line with each of them and how far
//!   it is ("@atlas · working"). A click opens that agent's room.
//! * Above the box, one line per agent of the project that waits for the owner in another room, with a button that goes
//!   there. It leaves once the request is answered, here or anywhere else.
//! * In the header of a message an agent wrote in another agent's room: whom it is for.

use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::{mention, routing};
use mlc_ui_kit::layout::row;
use mlc_ui_kit::{Button, ButtonSize, Tooltip};

use super::*;

pub const DELIVERY_SELECTOR: &str = "chat-delivery";
pub const AWAY_SELECTOR: &str = "chat-away";
/// The height of one line of the agents waiting elsewhere.
pub(super) const AWAY_LINE: f32 = 34.;
/// More agents than this are counted, not listed.
const AWAY_MAX: usize = 3;

/// How far an agent is with a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reached {
    /// It has the message and has not begun.
    Received,
    Working,
    /// It works on it and waits for an answer of the owner.
    NeedsYou,
    Answered,
    /// It is off or stopped on an error.
    Offline,
}

impl Reached {
    fn words(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Working => "working",
            Self::NeedsYou => "needs you",
            Self::Answered => "answered",
            Self::Offline => "offline",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Received => icons::OUTBOX,
            Self::Working => icons::PULSE,
            Self::NeedsYou => icons::WARNING,
            Self::Answered => icons::CHECK,
            Self::Offline => icons::PROHIBIT,
        }
    }
}

/// One agent a message went to.
#[derive(Clone, Debug, PartialEq)]
pub struct Recipient {
    /// `@atlas`.
    pub name: String,
    pub room: Room,
    pub reached: Reached,
}

/// An agent that waits for the owner in another room.
#[derive(Clone, Debug, PartialEq)]
pub struct Away {
    pub name: String,
    pub room: Room,
    /// What it asks, on one line.
    pub asks: String,
}

fn at_name(name: &str) -> String { format!("@{}", mention::handle(name)) }

/// Whom the person's message `m` of `room` went to: the agents it names, and `routed`, those a rule chose.
fn recipients(s: &StoreState, room: Room, m: &Message, routed: &[AgentId]) -> Vec<Recipient> {
    if !matches!(m.author, Author::Human) {
        return Vec::new();
    }
    let mut to: Vec<&AgentInfo> = Vec::new();
    for named in mention::find(&m.text()) {
        let handle = mention::handle(&named.name);
        if let Some(a) = s.agents.values().find(|a| a.category == m.category && mention::handle(&a.spec.name) == handle)
            && !to.iter().any(|t| t.id == a.id)
        {
            to.push(a);
        }
    }
    for id in routed {
        if let Some(a) = s.agents.get(id)
            && a.room != room
            && !to.iter().any(|t| t.id == a.id)
        {
            to.push(a);
        }
    }
    // What an agent does now is about the last message; an earlier one was answered or not.
    let messages = s.messages(room);
    let last = !messages.iter().rev().take_while(|n| n.id != m.id).any(|n| matches!(n.author, Author::Human));
    to.into_iter()
        .map(|a| {
            let spoke = |room: Room| s.messages(room).iter().rev().take_while(|n| n.created_ms >= m.created_ms).any(|n| n.author == Author::Agent(a.id));
            // Its own room may not be loaded here: then what is known of it is when something was last said there.
            let unseen = a.room != room && s.messages(a.room).is_empty() && s.room_last_activity(a.room).is_some_and(|at| at > m.created_ms);
            let answered = spoke(room) || spoke(a.room) || unseen;
            let reached = match &a.state {
                AgentState::AwaitingPermission { .. } if last => Reached::NeedsYou,
                state if last && state.lifecycle() == Lifecycle::Busy => Reached::Working,
                _ if answered => Reached::Answered,
                AgentState::Stopped | AgentState::Failed { .. } if last => Reached::Offline,
                _ => Reached::Received,
            };
            Recipient { name: at_name(&a.spec.name), room: a.room, reached }
        })
        .collect()
}

/// The agents of `room`'s project that wait for the owner in another room, the longest wait first, one entry per agent.
fn away(s: &StoreState, room: Room) -> Vec<Away> {
    let Some(category) = s.category_of_room(room) else { return Vec::new() };
    let mut waits: Vec<(Millis, AgentId, String)> = s
        .permissions
        .values()
        .filter(|p| p.category == category && p.resolution == PermissionResolution::Pending)
        .map(|p| (p.created_ms, p.agent, model::permission_subject_summary(&p.subject)))
        .chain(s.pending_decisions(Some(category)).into_iter().map(|d| (d.created_ms, d.agent, "a question for you".to_string())))
        .collect();
    waits.sort_by_key(|(since, agent, _)| (*since, *agent));
    let mut out: Vec<Away> = Vec::new();
    for (_, agent, asks) in waits {
        let Some(a) = s.agents.get(&agent).filter(|a| a.room != room) else { continue };
        if !out.iter().any(|o| o.room == a.room) {
            out.push(Away { name: at_name(&a.spec.name), room: a.room, asks: model::truncate_chars(asks.lines().next().unwrap_or(""), 160) });
        }
    }
    out
}

/// Whom a message that `author` wrote in `room` is for: the agent of the room, when the author lives elsewhere.
pub(super) fn addressed_to(s: &StoreState, room: Room, author: Author) -> Option<String> {
    let Author::Agent(author) = author else { return None };
    if s.agents.get(&author)?.room == room {
        return None;
    }
    s.agents.values().find(|a| a.room == room).map(|a| at_name(&a.spec.name))
}

fn mark(icon: &'static str, color: gpui::Hsla) -> Div {
    div().flex_none().font_family(icons::FONT).text_size(px(14.)).line_height(px(14.)).text_color(color).child(icon)
}

impl ChatWidget {
    /// Whom the message `id` of the room shown went to, and how far they are.
    pub fn message_recipients(&self, id: MessageId, cx: &App) -> Vec<Recipient> {
        let Some(room) = self.room else { return Vec::new() };
        let s = self.store.read(cx);
        let routed = self.routed.get(&id).map_or(&[][..], Vec::as_slice);
        s.message(room, id).map(|m| recipients(s, room, m, routed)).unwrap_or_default()
    }

    /// A rule may have handed the message to an agent that its text does not name.
    pub(super) fn note_route(&mut self, posted: &mention::PostResult) {
        if let routing::RouteOutcome::DefaultAgent { agent, .. } | routing::RouteOutcome::Chordinator { agent } = posted.route {
            self.routed.insert(posted.message.id, vec![agent]);
        }
    }

    /// The agents that wait for the owner in other rooms of this project.
    pub fn waiting_elsewhere(&self, cx: &App) -> Vec<Away> { self.room.map(|room| away(self.store.read(cx), room)).unwrap_or_default() }

    /// The line under a person's message.
    pub(super) fn render_recipients(&self, id: MessageId, cx: &Context<Self>) -> Option<AnyElement> {
        let to = self.message_recipients(id, cx);
        if to.is_empty() {
            return None;
        }
        let t = cx.theme();
        let c = &t.colors;
        let here = self.room;
        Some(
            row()
                .debug_selector(|| DELIVERY_SELECTOR.into())
                .flex_wrap()
                .justify_end()
                .gap(px(4.))
                .text_size(t.metrics.text_xs)
                .children(to.into_iter().enumerate().map(|(ix, r)| {
                    let (color, ink) = match r.reached {
                        Reached::Received => (c.text_faint, c.text_faint),
                        Reached::Working => (c.accent, c.text_muted),
                        Reached::NeedsYou => (c.warning, c.warning),
                        Reached::Answered => (c.success, c.text_faint),
                        Reached::Offline => (c.danger, c.text_muted),
                    };
                    let (hover, room) = (c.hover, r.room);
                    let words = format!("{} · {}", r.name, r.reached.words());
                    row()
                        .id(part_id("delivery", id, ix))
                        .role(gpui::Role::Status)
                        .aria_label(words.clone())
                        .flex_none()
                        .gap(px(5.))
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(t.metrics.radius_sm)
                        .text_color(ink)
                        .child(mark(r.reached.icon(), color))
                        .child(words)
                        .when(here != Some(room), |d| {
                            d.cursor_pointer().hover(move |s| s.bg(hover)).tooltip(Tooltip::text(format!("Open the room of {}", r.name))).on_click(
                                cx.listener(move |this, _, _, cx| this.store.update(cx, |s, cx| s.select_room(Some(room), cx))),
                            )
                        })
                }))
                .into_any_element(),
        )
    }

    /// The lines above the box, and their least height.
    pub(super) fn render_away(&self, column_width: Pixels, cx: &Context<Self>) -> Option<(Div, f32)> {
        let waits = self.waiting_elsewhere(cx);
        if waits.is_empty() {
            return None;
        }
        let t = cx.theme();
        let c = &t.colors;
        let most = if self.compact_height { 1 } else { AWAY_MAX };
        let more = waits.len().saturating_sub(most);
        let lines = column()
            .debug_selector(|| AWAY_SELECTOR.into())
            .flex_none()
            .w_full()
            .max_w(column_width)
            .mt(px(4.))
            .rounded(t.metrics.radius)
            .bg(c.warning.opacity(0.08))
            .children(waits.into_iter().take(most).enumerate().map(|(ix, w)| {
                let room = w.room;
                row()
                    .flex_none()
                    .h(px(AWAY_LINE))
                    .pl(px(10.))
                    .pr(px(4.))
                    .gap(px(8.))
                    .child(mark(icons::WARNING, c.warning))
                    .child(div().flex_none().child(Label::new(format!("{} needs you", w.name)).small().bold()))
                    .child(div().flex_1().min_w_0().child(Label::muted(w.asks).mono().size(t.metrics.text_xs).truncate()))
                    .child(
                        div().debug_selector(move || format!("{AWAY_SELECTOR}-{ix}")).flex_none().child(
                            Button::ghost(("chat-away-open", ix), "Open").size(ButtonSize::Sm).tooltip(format!("Answer in the room of {}", w.name)).on_click(
                                cx.listener(move |this, _, _, cx| this.store.update(cx, |s, cx| s.select_room(Some(room), cx))),
                            ),
                        ),
                    )
            }))
            .when(more > 0, |d| {
                d.child(div().pl(px(32.)).pb(px(8.)).child(Label::faint(format!("and {more} more {} for you", if more == 1 { "waits" } else { "wait" })).size(t.metrics.text_xs)))
            });
        Some((lines, AWAY_LINE))
    }
}
