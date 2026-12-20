//! Composer support for the agentic UI (docs/specs/agentic-ui.md): `@`
//! autocomplete, `/` command suggestions, and turning answers into the inline
//! notices the composer shows. Pure and gpui-free; the requests themselves are
//! [`crate::AppStore`] actions (`post_message`, `run_slash`, `agent_on`,
//! `agent_off`, `add_attachment`, …).
//!
//! * [`StoreState::mention_candidates`]: online agents first (busy, then
//!   idle), then offline / in error; `@chordinator` is always offered, even
//!   before the project's Chordinator is known to the store.
//! * [`slash_suggestions`]: the commands of [`mlc_protocol::slash::COMMANDS`]
//!   matching what is typed after `/`.
//! * [`describe_reply`]: the answer to a slash command as lines to show, or a
//!   question (`/agent off` on a busy agent).
//! * [`post_notices`]: per-mention outcomes of a posted message ("Bring
//!   online" for offline agents, an inline error for unknown names).

use crate::state::StoreState;
use mlc_protocol::lifecycle::CHORDINATOR;
use mlc_protocol::mention::handle;
use mlc_protocol::schedule::{Schedule, ScheduleTarget};
use mlc_protocol::slash::{COMMANDS, SlashCommand, SlashHelp};
use mlc_protocol::subzero::SzResponse;
use mlc_protocol::watch::{Watch, WatchDo, WatchKind, WatchState};
use mlc_protocol::*;

/// One entry of the `@` autocomplete list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionCandidate {
    /// The agent's name as shown.
    pub name: String,
    /// What gets inserted after `@` ([`handle`] of the name).
    pub handle: String,
    /// `None` for the Chordinator before the store knows it.
    pub agent: Option<AgentId>,
    pub lifecycle: Lifecycle,
    /// The built-in `@chordinator`.
    pub builtin: bool,
}

impl MentionCandidate {
    pub fn is_online(&self) -> bool { self.lifecycle.is_online() }
}

/// How well `query` (a handle) matches `handle`: lower is better, `None` = no match.
fn match_rank(handle: &str, query: &str) -> Option<u8> {
    if query.is_empty() || handle.starts_with(query) {
        return Some(0);
    }
    if handle.split(['-', '_', '.']).skip(1).any(|w| w.starts_with(query)) {
        return Some(1);
    }
    if handle.contains(query) {
        return Some(2);
    }
    let mut it = handle.chars();
    query.chars().all(|q| it.any(|c| c == q)).then_some(3)
}

impl StoreState {
    /// The agent of `category` that `name` mentions (by [`handle`]); a live
    /// one is preferred over a stopped one with the same name.
    pub fn agent_by_handle(&self, category: CategoryId, name: &str) -> Option<&AgentInfo> {
        let h = handle(name);
        self.agents
            .values()
            .filter(|a| a.category == category && handle(&a.spec.name) == h)
            .min_by_key(|a| (a.state.lifecycle() == Lifecycle::Offline, std::cmp::Reverse(a.created_ms), a.id))
    }

    /// `@` autocomplete for `category`: agents whose name matches `query`
    /// (typed after `@`), online first, then offline. Within a group, better
    /// matches first, then the Chordinator, then by name. `@chordinator` is
    /// always listed when it matches, even if the store has no such agent yet
    /// (one is installed in every project).
    pub fn mention_candidates(&self, category: CategoryId, query: &str) -> Vec<MentionCandidate> {
        let q = handle(query);
        let mut out: Vec<(u8, MentionCandidate)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut agents: Vec<&AgentInfo> = self.agents.values().filter(|a| a.category == category && a.meta.fired.is_none()).collect();
        // Live agents before stopped namesakes, so a name is listed once with its live state.
        agents.sort_by_key(|a| (a.state.lifecycle() == Lifecycle::Offline, std::cmp::Reverse(a.created_ms), a.id));
        for a in agents {
            let h = handle(&a.spec.name);
            if h.is_empty() || !seen.insert(h.clone()) {
                continue;
            }
            let Some(rank) = match_rank(&h, &q) else { continue };
            let builtin = h == CHORDINATOR;
            out.push((rank, MentionCandidate { name: a.spec.name.clone(), handle: h, agent: Some(a.id), lifecycle: a.state.lifecycle(), builtin }));
        }
        if !seen.contains(CHORDINATOR)
            && let Some(rank) = match_rank(CHORDINATOR, &q)
        {
            out.push((
                rank,
                MentionCandidate { name: CHORDINATOR.into(), handle: CHORDINATOR.into(), agent: None, lifecycle: Lifecycle::OnlineIdle, builtin: true },
            ));
        }
        out.sort_by(|(ra, a), (rb, b)| {
            (!a.is_online(), *ra, !a.builtin, a.lifecycle, &a.handle).cmp(&(!b.is_online(), *rb, !b.builtin, b.lifecycle, &b.handle))
        });
        out.into_iter().map(|(_, c)| c).collect()
    }

    /// Display name of a schedule target, for `/schedule list`.
    pub fn schedule_target_label(&self, target: &ScheduleTarget) -> String {
        match target {
            ScheduleTarget::None => "system channel".into(),
            ScheduleTarget::Channel { channel } => match self.channel(*channel) {
                Some(c) => format!("#{}", c.name),
                None => "a deleted channel".into(),
            },
            ScheduleTarget::Agent { agent: AgentRef::Name { name, .. } } => format!("@{name}"),
            ScheduleTarget::Agent { agent: AgentRef::Id { id } } => match self.agents.get(id) {
                Some(a) => format!("@{}", handle(&a.spec.name)),
                None => "a removed agent".into(),
            },
        }
    }
}

// ───────────────────────────── slash commands ─────────────────────────────

/// One `/` suggestion: the command words to insert and its help line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashSuggestion {
    /// `/agent on`, `/schedule add`, …: what selecting it puts in the composer (plus a space).
    pub command: &'static str,
    pub help: SlashHelp,
}

/// The literal words of a usage line (`/agent on @name` → `/agent on`).
fn command_words(usage: &'static str) -> &'static str {
    let end = usage.match_indices(' ').map(|(i, _)| i).find(|&i| usage[i + 1..].starts_with(['@', '<', '[', '"'])).unwrap_or(usage.len());
    &usage[..end]
}

/// Suggestions for a composer whose text is `input`: shown while a single
/// line starts with `/` and is a prefix of a command (`/ag`, `/agent o`) or
/// a command with its arguments being typed (`/agent on @a`). Empty otherwise.
pub fn slash_suggestions(input: &str) -> Vec<SlashSuggestion> {
    let typed = input.trim_start();
    if !typed.starts_with('/') || typed.contains('\n') {
        return Vec::new();
    }
    let typed = typed.to_lowercase();
    let squeezed = typed.split_whitespace().collect::<Vec<_>>().join(" ");
    let all: Vec<SlashSuggestion> = COMMANDS.iter().map(|h| SlashSuggestion { command: command_words(h.usage), help: *h }).collect();
    // A complete command (followed by a space or arguments): only that one.
    if let Some(s) = all.iter().find(|s| (squeezed == s.command && typed.ends_with(' ')) || squeezed.starts_with(&format!("{} ", s.command))) {
        return vec![*s];
    }
    all.into_iter().filter(|s| s.command.starts_with(squeezed.as_str())).collect()
}

/// What a slash command answered, ready to show under the composer.
#[derive(Clone, Debug, PartialEq)]
pub enum CommandReply {
    /// A short title and lines (agent status, schedule list, "Atlas is online").
    Info { title: String, lines: Vec<String> },
    /// `/agent off` on a busy agent: nothing changed. Ask, then send
    /// `AgentOff { agent, confirm_busy: true }`.
    NeedsConfirm { agent: AgentRef, name: String, reason: String },
    /// Not allowed (e.g. turning off `@chordinator`); nothing changed.
    Refused { reason: String },
}

/// `2m ago`, `3h ago`, `5d ago` (`now_ms` is the reference).
fn ago(then: Millis, now_ms: Millis) -> String {
    let s = now_ms.saturating_sub(then) / 1000;
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86_399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

fn status_line(e: &AgentStatusEntry, now_ms: Millis) -> String {
    let mut line = format!("@{} · {}", handle(&e.agent.spec.name), e.lifecycle.label());
    if e.builtin {
        line.push_str(" · coordinator");
    }
    match (&e.agent.state, &e.current_task) {
        (AgentState::Failed { error }, _) => line.push_str(&format!(" · {}", first_line(error))),
        (_, Some(task)) if !task.trim().is_empty() => line.push_str(&format!(" · {}", first_line(task))),
        _ => {}
    }
    if e.lifecycle == Lifecycle::OnlineIdle && !e.resident && !e.builtin {
        line.push_str(" · resting (resumes on the next mention)");
    }
    if e.last_active_ms > 0 && !e.lifecycle.is_online() {
        line.push_str(&format!(" · last active {}", ago(e.last_active_ms, now_ms)));
    }
    line
}

fn first_line(s: &str) -> String {
    let l = s.lines().next().unwrap_or("").trim();
    if l.chars().count() > 80 { format!("{}…", l.chars().take(79).collect::<String>()) } else { l.to_string() }
}

/// One schedule in English (autonomy.md §1.5; never the cron): `#3 tests · every weekday at 9:30 am · "cargo test" →
/// #general · next: tomorrow at 9:30 am (in 7h 40m) · last: 12 min ago, ok`.
fn schedule_line(state: &StoreState, s: &Schedule, now_ms: Millis) -> String {
    let mut line = format!("#{} {} · {} · \"{}\" → {}", s.id, s.label, s.describe(now_ms), first_line(&s.command), state.schedule_target_label(&s.target));
    if !s.enabled {
        line.push_str(" · paused");
    }
    let failed = s.last_status.as_ref().filter(|st| !st.ok).map(|st| match (&st.error, st.exit_code) {
        (Some(e), _) => first_line(e),
        (None, Some(code)) => format!("failed (exit {code})"),
        (None, None) => "failed".to_string(),
    });
    let next = if s.enabled { s.next_line(now_ms) } else { mlc_protocol::when::next_line(None, s.last_run_ms, s.last_status.as_ref().map(|st| st.ok), &mlc_protocol::when::local(now_ms)) };
    if !next.is_empty() {
        line.push_str(&format!(" · {next}"));
    }
    if let Some(f) = failed {
        line.push_str(&format!(" ({f})"));
    }
    if s.last_run_ms.is_none() {
        line.push_str(" · not run yet");
    }
    line
}

/// One goal, nudge or watch for `/goal @a`, `/goals` and `/nudges`: "@kitsune · Goal: finish the rig · 4 nudges · last
/// 2 min ago", with "until …" and why it is paused or how it ended.
fn watch_line(state: &StoreState, w: &Watch, now_ms: Millis) -> String {
    let busy = state.agents.get(&w.agent).is_some_and(|a| a.state.lifecycle() == Lifecycle::Busy);
    let mut line = format!("{} · {}", state.at_agent(w.agent), w.chip(now_ms, busy));
    if let (Some(u), true) = (w.until_ms, w.state.is_live()) {
        line.push_str(&format!(" · until {}", mlc_protocol::when::at_local(u, now_ms)));
    }
    if let WatchState::Met { evidence } = &w.state
        && !evidence.trim().is_empty()
    {
        line.push_str(&format!(": {}", first_line(evidence)));
    }
    if w.kind == WatchKind::Nudge
        && let WatchDo::Nudge { text: Some(t) } = &w.action
        && !t.trim().is_empty()
    {
        line.push_str(&format!(" · \"{}\"", first_line(t)));
    }
    line
}

/// The `/goal @a` answer: its goal in full, the nudges so far and the last one.
fn goal_detail(state: &StoreState, w: &Watch, now_ms: Millis) -> Vec<String> {
    let mut lines = vec![format!("Goal: {}", w.goal.as_deref().unwrap_or("").trim())];
    let state_line = match &w.state {
        WatchState::Active => "Active".to_string(),
        WatchState::Paused { why } => format!("Paused: {why}"),
        WatchState::Met { evidence } if evidence.trim().is_empty() => "Met".to_string(),
        WatchState::Met { evidence } => format!("Met: {}", first_line(evidence)),
        WatchState::Ended { why } => format!("Ended: {why}"),
    };
    lines.push(state_line);
    let nudges = if w.fires == 1 { "1 nudge so far".to_string() } else { format!("{} nudges so far", w.fires) };
    lines.push(match w.last_fired_ms {
        Some(l) => format!("{nudges} · last {}", mlc_protocol::when::relative_local(l, now_ms)),
        None => nudges,
    });
    if let Some(u) = w.until_ms {
        lines.push(format!("Until {}", mlc_protocol::when::at_local(u, now_ms)));
    }
    if let Some(last) = state.watch_fires(w.id).last() {
        lines.push(format!("Last: {}", first_line(&last.what)));
    }
    lines
}

fn agent_name(e: &AgentStatusEntry) -> String { format!("@{}", handle(&e.agent.spec.name)) }

/// Turn the answer to `command` into what the composer shows.
pub fn describe_reply(state: &StoreState, command: &SlashCommand, response: &Response, now_ms: Millis) -> Result<CommandReply, String> {
    let info = |title: String, lines: Vec<String>| Ok(CommandReply::Info { title, lines });
    match (command, response) {
        (SlashCommand::AgentStatus, Response::AgentStatuses(v)) => {
            let mut v: Vec<&AgentStatusEntry> = v.iter().collect();
            v.sort_by_key(|a| (a.lifecycle, !a.builtin, handle(&a.agent.spec.name)));
            let online = v.iter().filter(|e| e.lifecycle.is_online()).count();
            let title = if v.is_empty() { "No agents in this project".into() } else { format!("Agents: {online} online of {}", v.len()) };
            info(title, v.iter().map(|e| status_line(e, now_ms)).collect())
        }
        (SlashCommand::AgentOn { .. } | SlashCommand::AgentOff { .. }, Response::AgentSwitched(sw)) => {
            let name = agent_name(&sw.status);
            let on = matches!(command, SlashCommand::AgentOn { .. });
            match &sw.outcome {
                SwitchOutcome::Done { evicted } => {
                    let mut lines = Vec::new();
                    if !evicted.is_empty() {
                        let names: Vec<String> =
                            evicted.iter().map(|id| state.agents.get(id).map(|a| format!("@{}", handle(&a.spec.name))).unwrap_or_else(|| "an agent".into())).collect();
                        lines.push(format!("Turned off to stay within the online limit: {}", names.join(", ")));
                    }
                    info(if on { format!("{name} is online") } else { format!("{name} is offline (its history and work are kept)") }, lines)
                }
                SwitchOutcome::Unchanged => info(if on { format!("{name} was already online") } else { format!("{name} was already offline") }, vec![]),
                SwitchOutcome::NeedsConfirm { reason } => Ok(CommandReply::NeedsConfirm {
                    agent: AgentRef::Id { id: sw.status.agent.id },
                    name,
                    reason: reason.clone(),
                }),
                SwitchOutcome::Refused { reason } => Ok(CommandReply::Refused { reason: reason.clone() }),
            }
        }
        (SlashCommand::ScheduleList, Response::Subzero(SzResponse::Schedules(v))) => {
            let title = if v.is_empty() { "No schedules".into() } else { format!("Schedules ({})", v.len()) };
            info(title, v.iter().map(|s| schedule_line(state, s, now_ms)).collect())
        }
        (SlashCommand::ScheduleAdd { .. }, Response::Subzero(SzResponse::Schedule(s))) => {
            info(format!("Added schedule #{} \"{}\"", s.id, s.label), vec![schedule_line(state, s, now_ms)])
        }
        (SlashCommand::SchedulePause { .. }, Response::Subzero(SzResponse::Schedule(s))) => {
            info(format!("Paused schedule #{} \"{}\"", s.id, s.label), vec![])
        }
        (SlashCommand::ScheduleResume { .. }, Response::Subzero(SzResponse::Schedule(s))) => {
            info(format!("Resumed schedule #{} \"{}\"", s.id, s.label), vec![])
        }
        (SlashCommand::ScheduleRemove { id }, Response::Subzero(SzResponse::Ok)) => info(format!("Removed schedule #{id}"), vec![]),
        // Goals and nudges (docs/specs/autonomy.md §3.1).
        (SlashCommand::GoalSet { .. }, Response::Watch(w)) => {
            let mut lines = vec![watch_line(state, w, now_ms)];
            lines.push("It has the goal now and is nudged each time it stops before the goal is met.".into());
            info(format!("Goal set for {}", state.at_agent(w.agent)), lines)
        }
        (SlashCommand::GoalShow { name }, Response::Watches(v)) => {
            let goal = v.iter().filter(|w| w.kind == WatchKind::Goal).max_by_key(|w| (w.state.is_live(), w.id));
            match goal {
                Some(w) => info(format!("{}'s goal", state.at_agent(w.agent)), goal_detail(state, w, now_ms)),
                None => info(format!("@{} has no goal", handle(name)), vec![format!("Set one with /goal @{} <goal>", handle(name))]),
            }
        }
        (SlashCommand::GoalClear { name }, Response::Ok) => info(format!("Cleared @{}'s goal", handle(name)), vec![]),
        (SlashCommand::Goals, Response::Watches(v)) => {
            let goals: Vec<&Watch> = sorted(state, v, WatchKind::Goal);
            let live = goals.iter().filter(|w| w.state.is_live()).count();
            let title = if goals.is_empty() { "No goals in this project".to_string() } else { format!("Goals: {live} open of {}", goals.len()) };
            info(title, goals.iter().map(|w| watch_line(state, w, now_ms)).collect())
        }
        (SlashCommand::NudgeSet { .. }, Response::Watch(w)) => {
            let when = w.on.describe();
            info(format!("Nudging {} {when}", state.at_agent(w.agent)), vec![watch_line(state, w, now_ms)])
        }
        (SlashCommand::NudgeOff { name }, Response::Ok) => info(format!("Stopped nudging @{}", handle(name)), vec![]),
        (SlashCommand::Nudges, Response::Watches(v)) => {
            let nudges: Vec<&Watch> = sorted(state, v, WatchKind::Nudge).into_iter().filter(|w| w.state.is_live()).collect();
            let title = if nudges.is_empty() { "No nudges in this project".to_string() } else { format!("Nudges ({})", nudges.len()) };
            info(title, nudges.iter().map(|w| watch_line(state, w, now_ms)).collect())
        }
        (_, other) => Err(format!("unexpected answer: {other:?}")),
    }
}

/// Watches of `kind`, live ones first, then by agent.
fn sorted<'a>(state: &StoreState, v: &'a [Watch], kind: WatchKind) -> Vec<&'a Watch> {
    let mut out: Vec<&Watch> = v.iter().filter(|w| w.kind == kind).collect();
    out.sort_by_key(|w| (!w.state.is_live(), state.at_agent(w.agent), w.id));
    out
}

// ───────────────────────────── posting ─────────────────────────────

/// Something to show under the composer after posting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostNotice {
    /// A mentioned agent is offline / in error: offer "Bring online", which
    /// sends `AgentOn { agent, deliver: Some(message) }`.
    BringOnline { agent: AgentId, name: String, lifecycle: Lifecycle, message: MessageId },
    /// No agent has that name. The message was posted anyway.
    Unknown { name: String, error: String },
    /// The routing rule picked an agent that can't take it; the message stays as chat.
    NotRouted { reason: String },
}

/// The notices a posted message needs (nothing when every mention was routed).
pub fn post_notices(r: &PostResult) -> Vec<PostNotice> {
    let mut out: Vec<PostNotice> = r
        .mentions
        .iter()
        .filter_map(|m| match m {
            MentionOutcome::Routed { .. } => None,
            MentionOutcome::Offline { agent, name, lifecycle } => {
                Some(PostNotice::BringOnline { agent: *agent, name: name.clone(), lifecycle: *lifecycle, message: r.message.id })
            }
            MentionOutcome::Unknown { name, error } => Some(PostNotice::Unknown { name: name.clone(), error: error.clone() }),
        })
        .collect();
    if let RouteOutcome::Unavailable { reason } = &r.route {
        out.push(PostNotice::NotRouted { reason: reason.clone() });
    }
    out
}

/// The message of an action error, without the RPC code prefix
/// (`"BadRequest: x is 30 MB; …"` → `"x is 30 MB; …"`).
pub fn error_text(e: &str) -> &str {
    for code in ["BadRequest", "NotFound", "Conflict", "Unauthorized", "PermissionDenied", "Unavailable", "Internal"] {
        if let Some(rest) = e.strip_prefix(code).and_then(|r| r.strip_prefix(": ")) {
            return rest;
        }
    }
    e
}

/// The `/` or `@` token the cursor is in, for the composer's suggestion list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerToken {
    /// The text is a single line starting with `/` (cursor anywhere in it).
    Slash,
    /// `@query` ends at the cursor; `start` is the byte offset of `@`.
    Mention { start: usize, query: String },
}

/// What the cursor (a byte offset into `text`) is typing: an `@name` being
/// typed wins over the line's `/` command (`/agent on @at|`).
pub fn composer_token(text: &str, cursor: usize) -> Option<ComposerToken> {
    let cursor = cursor.min(text.len());
    if !text.is_char_boundary(cursor) {
        return None;
    }
    let before = &text[..cursor];
    if let Some(start) = before.rfind('@') {
        let query = &before[start + 1..];
        // Same rules as the mention parser (not in a word, an email, a path or
        // code): with a name character appended, a mention starts at `@`.
        let typing = query.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
            && mlc_protocol::mention::find(&format!("{before}x")).iter().any(|m| m.span.start == start);
        if typing {
            return Some(ComposerToken::Mention { start, query: query.to_string() });
        }
    }
    (!slash_suggestions(text).is_empty()).then_some(ComposerToken::Slash)
}

/// Replace the `@query` token at `start..cursor` with `@handle ` and return
/// the new text and cursor.
pub fn complete_mention(text: &str, start: usize, cursor: usize, handle: &str) -> (String, usize) {
    let cursor = cursor.min(text.len()).max(start);
    let rest = &text[cursor..];
    // Swallow the rest of a partially typed name after the cursor.
    let tail = rest.chars().take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')).map(char::len_utf8).sum::<usize>();
    let rest = &rest[tail..];
    let space = if rest.starts_with(char::is_whitespace) { "" } else { " " };
    let out = format!("{}@{handle}{space}{rest}", &text[..start]);
    let at = start + 1 + handle.len() + space.len();
    (out, at)
}

// ───────────────────────────── store actions ─────────────────────────────

use crate::store::AppStore;
use gpui::{Context, Task};
use mlc_protocol::attachment::{AttachmentSource, DEFAULT_MAX_BYTES, MAX_BYTES_SETTING};
use std::path::PathBuf;

/// The daemon (or a part of it) does not implement a request yet.
fn not_available(e: &str) -> bool { e.contains("not available yet") }

impl AppStore {
    /// Send `req`, apply the answer with `f` (notifying on change) and return
    /// its result. Errors are returned to the caller only (shown inline by the
    /// composer), not raised as the store's error.
    fn quiet<T: 'static>(
        &self,
        req: Request,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut StoreState, Response) -> Result<T, String> + 'static,
    ) -> Task<Result<T, String>> {
        let fut = self.source.call(req);
        cx.spawn(async move |this, cx| {
            let resp = fut.await?;
            this.update(cx, |s, cx| {
                let before = s.state.revision;
                let out = f(&mut s.state, resp);
                if s.state.revision != before {
                    cx.notify();
                }
                out
            })
            .map_err(|e| e.to_string())?
        })
    }

    /// Post `text` (and attachments from [`AppStore::add_attachment`]) as the
    /// human. mlcd routes the mentions (or applies the routing rule) and
    /// answers what happened to each; the message is kept whatever happens to
    /// them. A daemon without `PostMessage` gets `SendMessage` (no mention
    /// outcomes) when nothing is attached.
    pub fn post_message(&mut self, room: Room, text: String, attachments: Vec<AttachmentId>, cx: &mut Context<Self>) -> Task<Result<PostResult, String>> {
        self.ensure_history(room, cx);
        let src = self.source.clone();
        let post = src.call(Request::PostMessage { room, text: text.clone(), attachments: attachments.clone() });
        cx.spawn(async move |this, cx| {
            let res = match post.await {
                Ok(Response::Posted(p)) => Ok(p),
                Ok(other) => Err(format!("unexpected response: {other:?}")),
                Err(e) if not_available(&e) && attachments.is_empty() => match src.call(Request::SendMessage { room, text }).await {
                    Ok(Response::Message(message)) => Ok(PostResult { message, mentions: vec![], route: RouteOutcome::Chat }),
                    Ok(other) => Err(format!("unexpected response: {other:?}")),
                    Err(e) => Err(e),
                },
                Err(e) if not_available(&e) => Err("this mlcd can't post attachments yet; update it".into()),
                Err(e) => Err(e),
            };
            let _ = this.update(cx, |s, cx| match &res {
                Ok(p) => {
                    let before = s.state.revision;
                    s.state.upsert_message(p.message.clone());
                    if s.state.revision != before {
                        cx.notify();
                    }
                }
                Err(e) => s.report_error(e.clone(), cx),
            });
            res
        })
    }

    /// Bring an agent online (start it if offline, retry if in error);
    /// `deliver` hands it the message that mentioned it while it was offline.
    pub fn agent_on(&mut self, agent: AgentRef, deliver: Option<MessageId>, cx: &mut Context<Self>) -> Task<Result<AgentSwitch, String>> {
        self.quiet(Request::AgentOn { agent, deliver }, cx, apply_switch)
    }

    /// Take an agent offline. A busy agent answers [`SwitchOutcome::NeedsConfirm`]
    /// unless `confirm_busy`.
    pub fn agent_off(&mut self, agent: AgentRef, confirm_busy: bool, cx: &mut Context<Self>) -> Task<Result<AgentSwitch, String>> {
        self.quiet(Request::AgentOff { agent, confirm_busy }, cx, apply_switch)
    }

    /// Agents with lifecycle state and current task (`None` = every project).
    pub fn agent_status(&mut self, category: Option<CategoryId>, cx: &mut Context<Self>) -> Task<Result<Vec<AgentStatusEntry>, String>> {
        self.quiet(Request::AgentStatus { category }, cx, |s, r| match r {
            Response::AgentStatuses(v) => {
                for e in &v {
                    s.upsert_agent(e.agent.clone());
                }
                Ok(v)
            }
            other => Err(format!("unexpected response: {other:?}")),
        })
    }

    /// Carry out a slash command typed in a room of `category` and describe
    /// the answer ([`describe_reply`]). Errors are returned for the composer
    /// to show inline.
    pub fn run_slash(&mut self, command: SlashCommand, category: CategoryId, cx: &mut Context<Self>) -> Task<Result<CommandReply, String>> {
        let channels: Vec<(String, ChannelId)> = self.state.channels_of(category).iter().map(|c| (c.name.to_lowercase(), c.id)).collect();
        let req = match command.clone().into_request(category, |name| {
            let name = name.trim_start_matches('#').to_lowercase();
            channels.iter().find(|(n, _)| *n == name).map(|(_, id)| *id)
        }) {
            Ok(r) => r,
            Err(e) => return Task::ready(Err(e.0)),
        };
        self.quiet(req, cx, move |s, r| {
            match &r {
                Response::AgentSwitched(sw) => s.upsert_agent(sw.status.agent.clone()),
                Response::AgentStatuses(v) => {
                    for e in v {
                        s.upsert_agent(e.agent.clone());
                    }
                }
                Response::Watch(w) => {
                    s.apply_watch(w.clone());
                }
                Response::Watches(v) => match &command {
                    SlashCommand::Goals | SlashCommand::Nudges => {
                        s.set_watches(Some(category), None, v.clone());
                    }
                    _ => {
                        for w in v {
                            s.apply_watch(w.clone());
                        }
                    }
                },
                _ => {}
            }
            describe_reply(s, &command, &r, now_ms())
        })
    }

    /// Store a file (or pasted bytes) to attach to the next message. Errors
    /// (e.g. over the size limit) are returned, not raised.
    pub fn add_attachment(&mut self, category: CategoryId, source: AttachmentSource, cx: &mut Context<Self>) -> Task<Result<Attachment, String>> {
        self.quiet(Request::AddAttachment { category, source }, cx, |_, r| match r {
            Response::Attachment(a) => Ok(a),
            other => Err(format!("unexpected response: {other:?}")),
        })
    }

    /// Where a stored attachment's content is (this machine), and its size.
    pub fn read_attachment(&mut self, id: AttachmentId, cx: &mut Context<Self>) -> Task<Result<(PathBuf, u64), String>> {
        self.quiet(Request::ReadAttachment { id }, cx, |_, r| match r {
            Response::AttachmentFile { path, size } => Ok((path, size)),
            other => Err(format!("unexpected response: {other:?}")),
        })
    }

    /// The attachment size limit (setting `attachments.max_bytes`, else the default).
    pub fn attachment_max_bytes(&mut self, cx: &mut Context<Self>) -> Task<u64> {
        let fut = self.source.call(Request::GetSetting { key: MAX_BYTES_SETTING.into() });
        cx.spawn(async move |_, _| match fut.await {
            Ok(Response::Setting(Some(v))) => v.as_u64().filter(|n| *n > 0).unwrap_or(DEFAULT_MAX_BYTES),
            _ => DEFAULT_MAX_BYTES,
        })
    }
}

fn apply_switch(s: &mut StoreState, r: Response) -> Result<AgentSwitch, String> {
    match r {
        Response::AgentSwitched(sw) => {
            s.upsert_agent(sw.status.agent.clone());
            Ok(sw)
        }
        other => Err(format!("unexpected response: {other:?}")),
    }
}
