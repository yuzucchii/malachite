//! Watches: *when this happens to that agent, do this* (docs/specs/autonomy.md §2, §3, §8.1; caps `watch.v1`).
//!
//! Goals (`/goal`), nudges (`/nudge`), the coordinator's subscriptions and the owner's custom watches are all one
//! [`Watch`]. mlcd evaluates them (`mlc-daemon/src/watch.rs`): it computes the [`AgentEvent`]s of §2.1 from the
//! lifecycle, messages and pending cards, fires the matching watches within the storm limits below, and stores each
//! watch as JSON under the settings key [`setting_key`]. Sub-zero never sees them.
//!
//! * The words a person types: [`WatchOn::parse`] (`idle`, `silent:30`, `waiting:10`, `failed`, `out_of_credit`,
//!   `online`, `offline`, `finished`, or a timetable in English).
//! * The words a person reads: [`WatchOn::describe`], [`Watch::chip`], [`subscription_line`] and the templates of
//!   [`text`] (one place for every nudge and notice, §3.4 and §8.1). Schedules are always shown in English.

use crate::ids::{AgentId, CategoryId};
use crate::model::Author;
use crate::Millis;
use serde::{Deserialize, Serialize};
use std::fmt;

// ─────────────────────────────── limits (§2.4) ───────────────────────────────

/// A watch fires at most once a minute.
pub const COOLDOWN_MS: Millis = 60_000;
/// A coordinator-made watch fires at most once every 5 minutes.
pub const COORDINATOR_COOLDOWN_MS: Millis = 5 * 60_000;
/// Nudges to one agent from all watches together, per rolling hour. Past that the watch pauses for the rest of the hour.
pub const MAX_NUDGES_PER_HOUR: u32 = 20;
/// Nudges in a row without progress before the coordinator is told.
pub const NO_PROGRESS_TELL: u32 = 3;
/// Nudges in a row without progress before the watch pauses ("Paused: no progress after 6 nudges").
pub const NO_PROGRESS_PAUSE: u32 = 6;
/// A new message longer than this counts as progress.
pub const PROGRESS_MESSAGE_CHARS: usize = 200;
/// Active watches per category.
pub const MAX_ACTIVE_PER_CATEGORY: usize = 50;
/// `agent_idle` waits this long in OnlineIdle (for the finish post that lands after the Idle state).
pub const IDLE_SETTLE_MS: Millis = 3_000;
/// The smallest N of `agent_silent{minutes}`.
pub const SILENT_MIN_MINUTES: u32 = 5;
/// The evaluator's tick (silence, waiting, timetables).
pub const TICK_MS: Millis = 30_000;
/// `/nudge` with no time.
pub const DEFAULT_NUDGE_MINUTES: u32 = 10;
/// The smallest gap of a `/nudge`.
pub const MIN_NUDGE_MINUTES: u32 = 5;
/// Events for the coordinator within this window are merged into one wake message (§8.1).
pub const DIGEST_WINDOW_MS: Millis = 20_000;
/// The `agent_waiting_approval` minutes of an automatic subscription (§8.1).
pub const AUTO_WAITING_MINUTES: u32 = 10;

/// Settings key of a stored watch: `watch.<id>` (JSON of [`Watch`]).
pub fn setting_key(id: WatchId) -> String { format!("watch.{}", id.0) }
/// Settings key of the id counter (a number; ids are never reused).
pub const NEXT_ID_KEY: &str = "watch.next_id";
/// The settings-key prefix of every stored watch.
pub const SETTING_PREFIX: &str = "watch.";

// ─────────────────────────────── types (§2.2) ───────────────────────────────

/// Short number people type (`mlc watch rm 3`). Never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WatchId(pub u64);

impl fmt::Display for WatchId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}", self.0) }
}

impl std::str::FromStr for WatchId {
    type Err = String;
    /// `3` or `#3`.
    fn from_str(s: &str) -> Result<Self, String> {
        let t = s.trim();
        t.strip_prefix('#').unwrap_or(t).parse().map(WatchId).map_err(|_| format!("`{s}` is not a watch number (see /goals, /nudges or mlc watch ls)"))
    }
}

/// What a watch waits for (the events of §2.1 and §8.1, or a timetable).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum WatchOn {
    /// The agent went from Busy to OnlineIdle and stayed there [`IDLE_SETTLE_MS`] with no pending input or task.
    AgentIdle,
    /// No output from the agent for N minutes while it is online (N ≥ [`SILENT_MIN_MINUTES`]).
    AgentSilent { minutes: u32 },
    /// The oldest pending permission, plan or question card of the agent has waited N minutes (N may be 0).
    AgentWaitingApproval { minutes: u32 },
    /// The lifecycle went to Error.
    AgentFailed,
    /// A usage hold parked the agent, or a provider said the credit or quota ran out.
    AgentOutOfCredit,
    /// The lifecycle went from Offline to online (§8.1).
    AgentOnline,
    /// The lifecycle went to Offline (§8.1).
    AgentOffline,
    /// A `finish_task` post from the agent arrived (§8.1; `agent_idle{finished}` still exists).
    AgentFinished,
    /// A timetable in English (or cron): "every 10 minutes", "every weekday at 9:30". Parsed with
    /// `crate::when::parse_local`; an `Every` gap is measured from the last fire.
    Timetable { when: String },
}

impl WatchOn {
    /// The CLI and tool forms: `idle`, `silent:30`, `waiting:10` (or `waiting`), `failed`, `out_of_credit`, `online`,
    /// `offline`, `finished`; anything else is read as a timetable and checked with `crate::when::parse_local`.
    pub fn parse(text: &str) -> Result<WatchOn, String> {
        let t = text.trim();
        let lower = t.to_lowercase().replace(['-', ' '], "_");
        let (word, arg) = match lower.split_once(':') {
            Some((w, a)) => (w.to_string(), Some(a.trim_start_matches('_').to_string())),
            None => (lower.clone(), None),
        };
        let minutes = |a: Option<String>, default: Option<u32>| -> Result<u32, String> {
            match a {
                None => default.ok_or_else(|| format!("say how many minutes, like `{word}:30`")),
                Some(a) => {
                    let a = a.trim_end_matches("min").trim_end_matches('m').trim_end_matches('_');
                    a.parse::<u32>().map_err(|_| format!("`{a}` is not a number of minutes"))
                }
            }
        };
        Ok(match word.as_str() {
            "idle" | "agent_idle" | "goes_idle" => WatchOn::AgentIdle,
            "silent" | "quiet" | "agent_silent" => {
                let m = minutes(arg, None)?;
                if m < SILENT_MIN_MINUTES {
                    return Err(format!("silence is watched from {SILENT_MIN_MINUTES} minutes up"));
                }
                WatchOn::AgentSilent { minutes: m }
            }
            "waiting" | "waiting_approval" | "agent_waiting_approval" | "approval" => {
                WatchOn::AgentWaitingApproval { minutes: minutes(arg, Some(AUTO_WAITING_MINUTES))? }
            }
            "failed" | "fails" | "error" | "agent_failed" => WatchOn::AgentFailed,
            "out_of_credit" | "credit" | "no_credit" | "agent_out_of_credit" => WatchOn::AgentOutOfCredit,
            "online" | "comes_online" | "agent_online" => WatchOn::AgentOnline,
            "offline" | "goes_offline" | "agent_offline" => WatchOn::AgentOffline,
            "finished" | "finishes" | "finish" | "done" | "agent_finished" => WatchOn::AgentFinished,
            _ => {
                crate::when::parse_local(t, crate::now_ms()).map_err(|e| e.0)?;
                WatchOn::Timetable { when: t.to_string() }
            }
        })
    }

    /// What happens, after the agent's name: "goes idle", "is quiet for 30 minutes", "waits 10 min for the owner",
    /// "fails", "runs out of credit", "comes online", "goes offline", "finishes a task", or the timetable in English.
    pub fn describe(&self) -> String {
        match self {
            WatchOn::AgentIdle => "goes idle".into(),
            WatchOn::AgentSilent { minutes } => format!("is quiet for {minutes} minutes"),
            WatchOn::AgentWaitingApproval { minutes: 0 } => "waits for the owner".into(),
            WatchOn::AgentWaitingApproval { minutes } => format!("waits {minutes} min for the owner"),
            WatchOn::AgentFailed => "fails".into(),
            WatchOn::AgentOutOfCredit => "runs out of credit".into(),
            WatchOn::AgentOnline => "comes online".into(),
            WatchOn::AgentOffline => "goes offline".into(),
            WatchOn::AgentFinished => "finishes a task".into(),
            WatchOn::Timetable { when } => timetable_words(when),
        }
    }

    /// An agent event, not a timetable.
    pub fn is_event(&self) -> bool { !matches!(self, WatchOn::Timetable { .. }) }
}

/// A timetable in English (never the cron).
fn timetable_words(when: &str) -> String {
    let now = crate::when::local(crate::now_ms());
    match crate::when::parse_at(when, &now) {
        Ok(crate::when::When::Calendar { cron }) => crate::when::describe_cron_at(&cron, &now),
        Ok(w) => crate::when::describe(&w, &now),
        Err(_) => when.to_string(),
    }
}

/// What a watch does when it fires.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum WatchDo {
    /// Send the agent a nudge, posted in its room as @chordinator. `text`: the owner's words; `None`: the template of
    /// [`text`] that fits (goal or check-in).
    Nudge {
        #[serde(default)]
        text: Option<String>,
    },
    /// Tell the project's coordinator (merged into its next digest, §8.1). `text`: its own note, may be empty.
    TellCoordinator {
        #[serde(default)]
        text: String,
    },
    /// Tell the owner (the approvals inbox, as a notice).
    NotifyOwner {
        #[serde(default)]
        text: String,
    },
}

/// Who made a watch, and so how the UI and the slash commands show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchKind {
    /// `/goal`: `on: AgentIdle`, `action: Nudge`; one per agent.
    Goal,
    /// `/nudge`: `on: Timetable`, `action: Nudge`; one per agent.
    Nudge,
    /// `mlc watch add` and the RPC.
    Custom,
    /// The coordinator told about an agent (`watch_add`, or automatic when it hands work out; §8.1).
    /// `action` is always `TellCoordinator`.
    Subscription,
}

/// Where a watch stands.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum WatchState {
    #[default]
    Active,
    /// Not firing: "no progress after 6 nudges", "20 nudges this hour", "out of credit", or the owner paused it.
    Paused { why: String },
    /// A goal the agent met (`goal_done`).
    Met { evidence: String },
    /// Over: "time ran out", "cleared by the owner", "the task ended". Kept for the history until removed.
    Ended { why: String },
}

impl WatchState {
    pub fn is_active(&self) -> bool { matches!(self, WatchState::Active) }
    /// Active or Paused: not over.
    pub fn is_live(&self) -> bool { matches!(self, WatchState::Active | WatchState::Paused { .. }) }
    /// One word for a chip: Active, Paused, Met, Ended.
    pub fn word(&self) -> &'static str {
        match self {
            WatchState::Active => "Active",
            WatchState::Paused { .. } => "Paused",
            WatchState::Met { .. } => "Met",
            WatchState::Ended { .. } => "Ended",
        }
    }
}

/// What ends an automatic subscription (§8.1): the task or goal it was made for.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum WatchTie {
    /// Ends when this goal watch is no longer live.
    Goal { watch: WatchId },
    /// Ends when the agent finishes, fails or is given another task (`assign_task`, `spawn_agent`).
    Task {
        #[serde(default)]
        task: String,
    },
}

/// A stored watch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    pub id: WatchId,
    pub kind: WatchKind,
    pub agent: AgentId,
    pub category: CategoryId,
    pub on: WatchOn,
    pub action: WatchDo,
    /// The goal text (kind Goal).
    #[serde(default)]
    pub goal: Option<String>,
    /// "until tomorrow at 6pm": the goal or nudge ends then ("Ended: time ran out").
    #[serde(default)]
    pub until_ms: Option<Millis>,
    pub made_by: Author,
    pub created_ms: Millis,
    #[serde(default)]
    pub fires: u32,
    #[serde(default)]
    pub last_fired_ms: Option<Millis>,
    /// When a timetable fires next (`None` for events).
    #[serde(default)]
    pub next_ms: Option<Millis>,
    /// Nudges in a row without progress (§2.4).
    #[serde(default)]
    pub stalls: u32,
    #[serde(default)]
    pub state: WatchState,
    /// Made by the coordinator (the 5-minute floor applies).
    #[serde(default)]
    pub by_coordinator: bool,
    /// An automatic subscription ends with its task or goal (§8.1).
    #[serde(default)]
    pub tied_to: Option<WatchTie>,
    /// Pending cards already given the "still waiting" text (§3.4: once per card), as `permission:<id>` / `decision:<id>`.
    #[serde(default)]
    pub waited_on: Vec<String>,
}

impl Watch {
    /// The cooldown that applies to this watch.
    pub fn cooldown_ms(&self) -> Millis { if self.by_coordinator { COORDINATOR_COOLDOWN_MS } else { COOLDOWN_MS } }

    /// May it fire at `now` (active, cooled down, not past `until`)?
    pub fn may_fire(&self, now: Millis) -> bool {
        self.state.is_active() && self.until_ms.is_none_or(|u| now < u) && self.last_fired_ms.is_none_or(|l| now >= l + self.cooldown_ms())
    }

    /// The agent header chip: "Goal: finish the rig · 4 nudges · last 2 min ago", "Nudged every 10 min · next in 4 min"
    /// (`busy`: "next when idle"), "Paused: no progress after 6 nudges".
    pub fn chip(&self, now: Millis, busy: bool) -> String {
        let state = match &self.state {
            WatchState::Active => None,
            WatchState::Paused { why } => Some(format!("Paused: {why}")),
            WatchState::Met { .. } => Some("Met".to_string()),
            WatchState::Ended { why } => Some(format!("Ended: {why}")),
        };
        let mut parts: Vec<String> = Vec::new();
        match self.kind {
            WatchKind::Goal => {
                parts.push(format!("Goal: {}", clip(self.goal.as_deref().unwrap_or(""), 60)));
                parts.push(plural(self.fires, "nudge"));
                if let Some(l) = self.last_fired_ms {
                    parts.push(format!("last {}", crate::when::relative_local(l, now)));
                }
            }
            WatchKind::Nudge => {
                let when = match &self.on {
                    WatchOn::Timetable { when } => timetable_words(when),
                    other => other.describe(),
                };
                parts.push(format!("Nudged {}", when.replace("minutes", "min")));
                if self.state.is_active() {
                    match (busy, self.next_ms) {
                        (true, _) => parts.push("next when idle".into()),
                        (false, Some(n)) => parts.push(format!("next {}", crate::when::relative_local(n, now))),
                        _ => {}
                    }
                }
            }
            WatchKind::Custom | WatchKind::Subscription => {
                parts.push(format!("When it {}", self.on.describe()));
            }
        }
        if let Some(s) = state {
            parts.push(s);
        }
        parts.join(" · ")
    }
}

fn plural(n: u32, unit: &str) -> String { if n == 1 { format!("1 {unit}") } else { format!("{n} {unit}s") } }

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max - 1).collect::<String>().trim_end()) }
}

/// The coordinator's `watch_list` line for its subscriptions to one agent: "You are told when @kitsune finishes, fails
/// or waits 10 min for the owner."
pub fn subscription_line(agent_name: &str, ons: &[WatchOn]) -> String {
    let what: Vec<String> = ons.iter().map(|o| o.describe()).collect();
    let list = match what.as_slice() {
        [] => return format!("You are not told about @{agent_name}."),
        [one] => one.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    };
    format!("You are told when @{agent_name} {list}.")
}

// ─────────────────────────────── events (§2.1, §8.1) ───────────────────────────────

/// What happened to an agent, as mlcd computes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum AgentEvent {
    /// `agent_idle{finished}`.
    Idle { finished: bool },
    /// `agent_silent{minutes}`.
    Silent { minutes: u32 },
    /// `agent_waiting_approval{minutes}`; `card`: the oldest card's title.
    WaitingApproval {
        minutes: u32,
        #[serde(default)]
        card: Option<String>,
    },
    /// `agent_failed`; `why`: the error, short.
    Failed {
        #[serde(default)]
        why: Option<String>,
    },
    /// `agent_out_of_credit`; `provider`: whose credit.
    OutOfCredit {
        #[serde(default)]
        provider: Option<String>,
    },
    /// `agent_online`.
    Online,
    /// `agent_offline`.
    Offline,
    /// `agent_finished`; `what`: the finish post's summary, short.
    Finished {
        #[serde(default)]
        what: Option<String>,
    },
}

impl AgentEvent {
    /// Does this event fire a watch waiting `on`? Silence and waiting fire when they reach the watch's minutes.
    pub fn matches(&self, on: &WatchOn) -> bool {
        match (self, on) {
            (AgentEvent::Idle { .. }, WatchOn::AgentIdle) => true,
            (AgentEvent::Silent { minutes }, WatchOn::AgentSilent { minutes: m }) => minutes >= m,
            (AgentEvent::WaitingApproval { minutes, .. }, WatchOn::AgentWaitingApproval { minutes: m }) => minutes >= m,
            (AgentEvent::Failed { .. }, WatchOn::AgentFailed) => true,
            (AgentEvent::OutOfCredit { .. }, WatchOn::AgentOutOfCredit) => true,
            (AgentEvent::Online, WatchOn::AgentOnline) => true,
            (AgentEvent::Offline, WatchOn::AgentOffline) => true,
            (AgentEvent::Finished { .. }, WatchOn::AgentFinished) => true,
            _ => false,
        }
    }

    /// One digest line (§8.1), a template: "@kitsune finished 'face base'", "@layers failed: rate limited",
    /// "@flandre came online".
    pub fn digest_line(&self, agent_name: &str) -> String {
        let a = format!("@{agent_name}");
        match self {
            AgentEvent::Idle { finished: true } => format!("{a} finished and is idle"),
            AgentEvent::Idle { finished: false } => format!("{a} stopped (idle)"),
            AgentEvent::Silent { minutes } => format!("{a} has been quiet for {minutes} min"),
            AgentEvent::WaitingApproval { minutes, card: Some(c) } => format!("{a} has waited {minutes} min for the owner on '{}'", clip(c, 60)),
            AgentEvent::WaitingApproval { minutes, card: None } => format!("{a} has waited {minutes} min for the owner"),
            AgentEvent::Failed { why: Some(w) } => format!("{a} failed: {}", clip(w, 100)),
            AgentEvent::Failed { why: None } => format!("{a} failed"),
            AgentEvent::OutOfCredit { provider: Some(p) } => format!("{a} is out of credit on {p}"),
            AgentEvent::OutOfCredit { provider: None } => format!("{a} is out of credit"),
            AgentEvent::Online => format!("{a} came online"),
            AgentEvent::Offline => format!("{a} went offline"),
            AgentEvent::Finished { what: Some(w) } => format!("{a} finished '{}'", clip(w, 80)),
            AgentEvent::Finished { what: None } => format!("{a} finished a task"),
        }
    }
}

/// The automatic subscriptions of §8.1 (when the coordinator hands work out).
pub fn auto_subscriptions() -> [WatchOn; 4] {
    [WatchOn::AgentFinished, WatchOn::AgentFailed, WatchOn::AgentOutOfCredit, WatchOn::AgentWaitingApproval { minutes: AUTO_WAITING_MINUTES }]
}

// ─────────────────────────────── texts (§3.4, §8.1) ───────────────────────────────

/// Every nudge and notice text, in one place. Tool names are those of the chat-loop route (the daemon rewrites them
/// for Claude Code agents, see `crate::locks::for_claude_code`).
pub mod text {
    /// Delivered at once when a goal is set (§3.2).
    pub fn goal_set(goal: &str) -> String {
        format!(
            "**Goal from the owner:** {goal}. Work toward it until it is met. When it is met, call `goal_done` with the evidence. `finish_task` ends one step, not the goal."
        )
    }
    /// Idle, not finished.
    pub fn idle(goal: &str) -> String {
        format!(
            "Keep going on your goal: *{goal}*. You stopped before it was met. Pick the next step and do it now. If it is met, call `goal_done` with the evidence. If only the owner can unblock you, ask with `ask_user` and keep working on the other parts."
        )
    }
    /// Idle after `finish_task`.
    pub fn step_done(goal: &str) -> String {
        format!("Step done. Your goal is still open: *{goal}*. Start the next step. If the goal is met, call `goal_done` with the evidence.")
    }
    /// Waiting on the owner (sent once per pending card, never more).
    pub fn waiting(card_title: &str, goal: &str) -> String {
        format!(
            "You are still waiting for the owner on: *{card_title}*. Don't ask again; you will get a message when it is answered. Meanwhile keep working on parts of *{goal}* that don't need it. If there are none, end your turn."
        )
    }
    /// A `/nudge` check-in.
    pub fn check_in(message: Option<&str>) -> String {
        match message.map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => "Check-in from @chordinator: keep working on your current task. If you are done, say what you finished and what is next.".into(),
        }
    }
    /// The coordinator is woken after [`super::NO_PROGRESS_TELL`] nudges without progress.
    pub fn no_progress(agent: &str, nudges: u32, goal: &str) -> String {
        format!(
            "@{agent} made no progress after {nudges} nudges toward '{goal}'. Look at its room and either send it a specific next step (`nudge_agent`), reassign the work, or tell the owner."
        )
    }
    /// The owner, when a goal pauses for lack of progress.
    pub fn paused_no_progress(agent: &str, nudges: u32) -> String { format!("@{agent}'s goal is paused: no progress after {nudges} nudges.") }
    /// Why, as stored in `WatchState::Paused`.
    pub fn no_progress_why(nudges: u32) -> String { format!("no progress after {nudges} nudges") }
    /// The owner, when the per-agent cap is hit.
    pub fn capped(agent: &str) -> String {
        format!("@{agent} got {} nudges this hour; its watches pause until the hour is over.", super::MAX_NUDGES_PER_HOUR)
    }
    /// The owner, when an agent with a goal runs out of credit or fails.
    pub fn stopped(agent: &str, why: &str) -> String { format!("@{agent} stopped: {why}; its goal is paused until it can run again.") }
    /// "out of credit on OpenRouter".
    pub fn out_of_credit(provider: Option<&str>) -> String {
        match provider {
            Some(p) => format!("out of credit on {p}"),
            None => "out of credit".into(),
        }
    }
    /// Posted when `goal_done` closes a goal.
    pub fn goal_met(evidence: &str) -> String { format!("**Goal met.** {evidence}") }
    /// The owner, when `until` passes.
    pub fn time_ran_out(agent: &str, goal: &str) -> String { format!("@{agent}'s goal ended: time ran out ('{goal}').") }
    /// Stored in `WatchState::Ended` when `until` passes.
    pub const TIME_RAN_OUT: &str = "time ran out";
    /// Stored in `WatchState::Ended` by `/goal clear` / `/nudge off`.
    pub const CLEARED: &str = "cleared by the owner";
    /// The coordinator's digest (§8.1): "Since 1:40 am: @kitsune finished 'face base'; @layers failed: rate limited".
    pub fn digest(since: &str, lines: &[String]) -> String { format!("Since {since}: {}", lines.join("; ")) }
    /// A coordinator-made watch is announced in the room it targets.
    pub fn announced(what: &str) -> String { format!("@chordinator {what}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_parses_the_cli_words() {
        assert_eq!(WatchOn::parse("idle").unwrap(), WatchOn::AgentIdle);
        assert_eq!(WatchOn::parse("silent:30").unwrap(), WatchOn::AgentSilent { minutes: 30 });
        assert_eq!(WatchOn::parse("silent:30m").unwrap(), WatchOn::AgentSilent { minutes: 30 });
        assert!(WatchOn::parse("silent:2").unwrap_err().contains("5 minutes"));
        assert_eq!(WatchOn::parse("waiting").unwrap(), WatchOn::AgentWaitingApproval { minutes: 10 });
        assert_eq!(WatchOn::parse("waiting:0").unwrap(), WatchOn::AgentWaitingApproval { minutes: 0 });
        assert_eq!(WatchOn::parse("out of credit").unwrap(), WatchOn::AgentOutOfCredit);
        assert_eq!(WatchOn::parse("agent_online").unwrap(), WatchOn::AgentOnline);
        assert_eq!(WatchOn::parse("offline").unwrap(), WatchOn::AgentOffline);
        assert_eq!(WatchOn::parse("finished").unwrap(), WatchOn::AgentFinished);
        assert_eq!(WatchOn::parse("every 10 minutes").unwrap(), WatchOn::Timetable { when: "every 10 minutes".into() });
        assert!(WatchOn::parse("whenever").unwrap_err().starts_with("I couldn't read"));
    }

    #[test]
    fn words_never_show_cron() {
        assert_eq!(WatchOn::Timetable { when: "30 9 * * 1-5".into() }.describe(), "every weekday at 9:30 am");
        assert_eq!(WatchOn::Timetable { when: "every 10 minutes".into() }.describe(), "every 10 minutes");
        assert_eq!(
            subscription_line("kitsune", &[WatchOn::AgentFinished, WatchOn::AgentFailed, WatchOn::AgentWaitingApproval { minutes: 10 }]),
            "You are told when @kitsune finishes a task, fails or waits 10 min for the owner."
        );
    }

    #[test]
    fn events_match_their_watches() {
        assert!(AgentEvent::Silent { minutes: 31 }.matches(&WatchOn::AgentSilent { minutes: 30 }));
        assert!(!AgentEvent::Silent { minutes: 10 }.matches(&WatchOn::AgentSilent { minutes: 30 }));
        assert!(AgentEvent::Idle { finished: true }.matches(&WatchOn::AgentIdle));
        assert!(AgentEvent::Finished { what: None }.matches(&WatchOn::AgentFinished));
        assert!(!AgentEvent::Finished { what: None }.matches(&WatchOn::AgentIdle));
        assert!(AgentEvent::WaitingApproval { minutes: 0, card: None }.matches(&WatchOn::AgentWaitingApproval { minutes: 0 }));
        assert_eq!(AgentEvent::Finished { what: Some("face base".into()) }.digest_line("kitsune"), "@kitsune finished 'face base'");
        assert_eq!(AgentEvent::Failed { why: Some("rate limited".into()) }.digest_line("layers"), "@layers failed: rate limited");
        assert_eq!(text::digest("1:40 am", &[AgentEvent::Online.digest_line("flandre")]), "Since 1:40 am: @flandre came online");
    }

    fn watch() -> Watch {
        Watch {
            id: WatchId(4),
            kind: WatchKind::Goal,
            agent: AgentId::new(),
            category: CategoryId::new(),
            on: WatchOn::AgentIdle,
            action: WatchDo::Nudge { text: None },
            goal: Some("finish the rig".into()),
            until_ms: None,
            made_by: Author::Human,
            created_ms: 1,
            fires: 4,
            last_fired_ms: Some(1_000_000),
            next_ms: None,
            stalls: 0,
            state: WatchState::Active,
            by_coordinator: false,
            tied_to: None,
            waited_on: vec![],
        }
    }

    #[test]
    fn chips_and_cooldowns() {
        let w = watch();
        assert_eq!(w.chip(1_000_000 + 2 * 60_000, false), "Goal: finish the rig · 4 nudges · last 2 min ago");
        assert!(!w.may_fire(1_000_000 + 30_000) && w.may_fire(1_000_000 + COOLDOWN_MS));
        let c = Watch { by_coordinator: true, ..w.clone() };
        assert!(!c.may_fire(1_000_000 + COOLDOWN_MS) && c.may_fire(1_000_000 + COORDINATOR_COOLDOWN_MS));
        let p = Watch { state: WatchState::Paused { why: text::no_progress_why(6) }, ..w.clone() };
        assert!(p.chip(1_000_000, false).ends_with("Paused: no progress after 6 nudges"));
        let n = Watch { kind: WatchKind::Nudge, on: WatchOn::Timetable { when: "every 10 minutes".into() }, next_ms: Some(1_000_000 + 4 * 60_000), ..w };
        assert_eq!(n.chip(1_000_000, false), "Nudged every 10 min · next in 4 min");
        assert_eq!(n.chip(1_000_000, true), "Nudged every 10 min · next when idle");
    }

    #[test]
    fn old_json_without_new_fields_loads() {
        let w = watch();
        let mut v = serde_json::to_value(&w).unwrap();
        for k in ["goal", "until_ms", "fires", "last_fired_ms", "next_ms", "stalls", "state", "by_coordinator", "tied_to", "waited_on"] {
            v.as_object_mut().unwrap().remove(k);
        }
        let back: Watch = serde_json::from_value(v).unwrap();
        assert_eq!(back.state, WatchState::Active);
        assert_eq!(back.fires, 0);
        let again: Watch = serde_json::from_str(&serde_json::to_string(&w).unwrap()).unwrap();
        assert_eq!(again, w);
        assert_eq!(setting_key(WatchId(7)), "watch.7");
    }
}
