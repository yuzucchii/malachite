//! `mlc watch …`: *when this happens to that agent, do this* (docs/specs/autonomy.md §2.2, §3.5).
//!
//! Goals (`mlc goal`, [`crate::goal`]) and nudges (`mlc nudge`, [`crate::nudge`]) are watches too; this module also
//! holds the shared rendering. Everything a person reads is English: events read "is quiet for 30 minutes", timetables
//! "every weekday at 9:30 am", never cron.

use crate::commands::Ctx;
use crate::room::{Directory, resolve_agent, resolve_category, unexpected};
use crate::style::*;
use crate::{out, out_json};
use anyhow::{Result, anyhow, bail};
use clap::{Subcommand, ValueEnum};
use mlc_client::Client;
use mlc_protocol::watch::*;
use mlc_protocol::*;
use std::collections::HashMap;

#[derive(Subcommand, Debug)]
pub enum WatchCmd {
    /// Every watch (goals, nudges, the coordinator's subscriptions and your own), or those of a project or agent.
    #[command(alias = "list")]
    Ls {
        /// Only this project's watches.
        #[arg(long)]
        project: Option<String>,
        /// Only this agent's watches (@name or id).
        #[arg(long)]
        agent: Option<String>,
        /// Also show watches that are over (met or ended).
        #[arg(long)]
        all: bool,
    },
    /// When something happens to an agent, nudge it, tell @chordinator or tell you.
    #[command(after_help = "\
What to watch for (--on):
  idle             it stops working
  silent:30        it has been quiet for 30 minutes (5 or more)
  waiting:10       it has waited 10 minutes for you to answer a card (waiting:0 at once)
  failed           it fails
  out_of_credit    it runs out of credit
  online, offline  it comes online or goes offline
  finished         it finishes a task
  every 2 hours    a timetable in plain English (\"every weekday at 9:30\")
Examples:
  mlc watch add @kitsune --on silent:30 --do notify \"kitsune went quiet\"
  mlc watch add @kitsune --on failed --do coordinator \"hand its work to @layers\"
  mlc watch add @kitsune --on \"every weekday at 9:30\" --do nudge \"post your plan for today\"")]
    Add {
        /// The agent (@name or id).
        agent: String,
        /// What to watch for (see below).
        #[arg(long)]
        on: String,
        /// What to do: nudge the agent, tell @chordinator, or tell you.
        #[arg(long = "do", value_enum, default_value = "notify")]
        action: WatchAction,
        /// The text to send (the nudge, the note for @chordinator, or what you are told).
        text: Option<String>,
        /// When the watch ends, in English ("tomorrow at 6pm", "in 3 hours").
        #[arg(long)]
        until: Option<String>,
    },
    /// Delete a watch.
    #[command(alias = "remove")]
    Rm { id: String },
    /// Stop a watch until it is resumed.
    Pause { id: String },
    /// Let a paused watch fire again.
    Resume { id: String },
}

/// `--do`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum WatchAction {
    /// Send the agent a message (posted as @chordinator).
    Nudge,
    /// Tell the project's coordinator.
    #[value(alias = "tell")]
    Coordinator,
    /// Tell you (the approvals inbox).
    #[value(alias = "owner", alias = "me")]
    Notify,
}

impl WatchAction {
    fn to_do(self, text: Option<String>) -> WatchDo {
        let text = text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        match self {
            WatchAction::Nudge => WatchDo::Nudge { text },
            WatchAction::Coordinator => WatchDo::TellCoordinator { text: text.unwrap_or_default() },
            WatchAction::Notify => WatchDo::NotifyOwner { text: text.unwrap_or_default() },
        }
    }
}

/// Refuse early when mlcd is too old for watches (it would answer "unknown request").
pub fn need_watches(c: &Client) -> Result<()> { need(c, build::caps::WATCH_V1) }

/// Refuse early when mlcd does not provide `cap`: "This mlcd is too old for goals, nudges and watches; …".
pub fn need(c: &Client, cap: &str) -> Result<()> {
    match c.daemon_build() {
        Some(b) if !b.provides(cap) => {
            let what = build::caps::describe(cap).unwrap_or(cap);
            bail!("The running mlcd is too old for {what} ({cap}). Update Malachite (`mlc update status`), then try again.")
        }
        _ => Ok(()),
    }
}

/// `--until` must be one moment ("tomorrow at 6pm"), checked here so a typo is explained before anything is sent.
pub fn check_until(until: Option<String>) -> Result<Option<String>> {
    let Some(u) = until.map(|u| u.trim().to_string()).filter(|u| !u.is_empty()) else { return Ok(None) };
    match when::parse_local(&u, now_ms()) {
        Ok(when::When::Once { .. }) => Ok(Some(u)),
        Ok(_) => bail!("`--until` needs one moment, like \"tomorrow at 6pm\" or \"in 3 hours\", not a repeating time."),
        Err(e) => bail!("{}", e.0),
    }
}

/// An agent's `@handle` by id, for rendering.
pub type Names = HashMap<AgentId, String>;

/// Every agent's `@handle`.
pub async fn names<D: Directory>(d: &D) -> Names {
    match d.agents(None).await {
        Ok(list) => list.into_iter().map(|a| (a.id, format!("@{}", mention::handle(&a.spec.name)))).collect(),
        Err(_) => HashMap::new(),
    }
}

fn name_of(names: &Names, id: AgentId) -> String { names.get(&id).cloned().unwrap_or_else(|| format!("{id} (gone)")) }

/// Who made a watch: "you", "@chordinator", "@kitsune", "Malachite".
pub fn made_by(w: &Watch, names: &Names) -> String {
    match w.made_by {
        Author::Human => "you".into(),
        Author::System => "Malachite".into(),
        Author::Agent(a) if w.by_coordinator => names.get(&a).cloned().unwrap_or_else(|| "@chordinator".into()),
        Author::Agent(a) => name_of(names, a),
    }
}

/// What a watch does, in words: "nudge it", "nudge it: \"check CI\"", "tell @chordinator", "tell you: \"…\"".
pub fn action_words(action: &WatchDo) -> String {
    let with = |head: &str, text: &str| {
        let t = text.trim();
        if t.is_empty() { head.to_string() } else { format!("{head}: \"{t}\"") }
    };
    match action {
        WatchDo::Nudge { text } => with("nudge it", text.as_deref().unwrap_or("")),
        WatchDo::TellCoordinator { text } => with("tell @chordinator", text),
        WatchDo::NotifyOwner { text } => with("tell you", text),
    }
}

/// The headline of a watch, after its number and agent: the chip for goals and nudges, "When it is quiet for 30
/// minutes: tell you" for the others.
pub fn headline(w: &Watch, now: Millis) -> String {
    match w.kind {
        WatchKind::Goal | WatchKind::Nudge => w.chip(now, false),
        WatchKind::Custom | WatchKind::Subscription => {
            let state = match &w.state {
                WatchState::Active => String::new(),
                WatchState::Paused { why } => format!(" · Paused: {why}"),
                WatchState::Met { .. } => " · Met".into(),
                WatchState::Ended { why } => format!(" · Ended: {why}"),
            };
            let when = match &w.on {
                WatchOn::Timetable { .. } => capitalize(&w.on.describe()),
                on => format!("When it {}", on.describe()),
            };
            format!("{when}: {}{state}", action_words(&w.action))
        }
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// The second line: what kind, who made it, until when, next and last time, the evidence of a met goal.
pub fn details(w: &Watch, names: &Names, now: Millis) -> String {
    let kind = match w.kind {
        WatchKind::Goal => "goal",
        WatchKind::Nudge => "nudge",
        WatchKind::Custom => "watch",
        WatchKind::Subscription => "subscription",
    };
    let mut parts = vec![format!("{kind}, set by {} {}", made_by(w, names), when::relative_local(w.created_ms, now))];
    if let Some(u) = w.until_ms {
        parts.push(format!("until {}", when::at_local(u, now)));
    }
    if w.kind != WatchKind::Goal {
        match w.fires {
            0 => parts.push("never fired".into()),
            n => {
                let times = if n == 1 { "once".to_string() } else { format!("{n} times") };
                match w.last_fired_ms {
                    Some(l) => parts.push(format!("fired {times}, last {}", when::relative_local(l, now))),
                    None => parts.push(format!("fired {times}")),
                }
            }
        }
        if w.kind != WatchKind::Nudge
            && w.state.is_active()
            && let Some(n) = w.next_ms
        {
            parts.push(format!("next: {}", when::at_local(n, now)));
        }
    }
    if w.stalls > 0 && w.state.is_live() {
        parts.push(format!("{} without progress", if w.stalls == 1 { "1 nudge".into() } else { format!("{} nudges", w.stalls) }));
    }
    if let WatchState::Met { evidence } = &w.state {
        let e = evidence.trim();
        if !e.is_empty() {
            parts.push(format!("evidence: {e}"));
        }
    }
    parts.join(" · ")
}

/// One watch: `#3  @kitsune  Goal: finish the rig · 4 nudges · last 2 min ago` and a dim details line.
pub fn render(w: &Watch, names: &Names, now: Millis) -> String {
    let head = headline(w, now);
    let head = match w.state {
        WatchState::Active => head,
        WatchState::Paused { .. } => yellow(&head),
        WatchState::Met { .. } => green(&head),
        WatchState::Ended { .. } => dim(&head),
    };
    format!("{}  {}  {head}\n    {}\n", bold(&format!("#{}", w.id)), cyan(&name_of(names, w.agent)), dim(&details(w, names, now)))
}

/// Many watches, oldest first; `empty` when there are none.
pub fn render_list(list: &[Watch], names: &Names, now: Millis, empty: &str) -> String {
    if list.is_empty() {
        return format!("{empty}\n");
    }
    let mut v: Vec<&Watch> = list.iter().collect();
    v.sort_by_key(|w| w.id);
    v.iter().map(|w| render(w, names, now)).collect()
}

/// `WatchList` for a project (by name) and/or an agent.
pub async fn list(c: &Client, project: Option<&str>, agent: Option<&str>) -> Result<Vec<Watch>> {
    let category = match project {
        Some(p) => Some(resolve_category(c, p).await?.id),
        None => None,
    };
    let agent = match agent {
        Some(a) => Some(AgentRef::Id { id: resolve_agent(c, a).await?.id }),
        None => None,
    };
    match c.call(Request::WatchList { category, agent }).await? {
        Response::Watches(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

fn one(r: Response) -> Result<Watch> {
    match r {
        Response::Watch(w) => Ok(w),
        other => Err(unexpected(&other)),
    }
}

/// Print one watch (or its JSON).
pub async fn show_one(ctx: &Ctx, c: &Client, w: &Watch) {
    if ctx.json {
        out_json(w);
    } else {
        out(&render(w, &names(c).await, now_ms()));
    }
}

pub async fn run(ctx: &Ctx, c: &Client, cmd: WatchCmd) -> Result<i32> {
    need_watches(c)?;
    let w = match cmd {
        WatchCmd::Ls { project, agent, all } => {
            let mut v = list(c, project.as_deref(), agent.as_deref()).await?;
            if !all {
                v.retain(|w| w.state.is_live());
            }
            if ctx.json {
                out_json(&v);
            } else {
                out(&render_list(&v, &names(c).await, now_ms(), "No watches. Set a goal with `mlc goal set @agent \"…\"`, or see `mlc watch add --help`."));
            }
            return Ok(0);
        }
        WatchCmd::Add { agent, on, action, text, until } => {
            let on = WatchOn::parse(&on).map_err(|e| anyhow!(e))?;
            let until = check_until(until)?;
            let a = resolve_agent(c, &agent).await?;
            let req = Request::WatchAdd {
                agent: AgentRef::Id { id: a.id },
                on,
                action: action.to_do(text),
                kind: WatchKind::Custom,
                goal: None,
                until,
            };
            one(c.call(req).await?)?
        }
        WatchCmd::Rm { id } => {
            let id: WatchId = id.parse().map_err(|e: String| anyhow!(e))?;
            match c.call(Request::WatchRemove { id }).await? {
                Response::Ok => {}
                other => return Err(unexpected(&other)),
            }
            if ctx.json {
                out_json(&serde_json::json!({ "removed": id }));
            } else {
                out(&format!("{} watch #{id}\n", red("removed")));
            }
            return Ok(0);
        }
        WatchCmd::Pause { id } => {
            let id: WatchId = id.parse().map_err(|e: String| anyhow!(e))?;
            one(c.call(Request::WatchPause { id }).await?)?
        }
        WatchCmd::Resume { id } => {
            let id: WatchId = id.parse().map_err(|e: String| anyhow!(e))?;
            one(c.call(Request::WatchResume { id }).await?)?
        }
    };
    show_one(ctx, c, &w).await;
    Ok(0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const NOW: Millis = 1_800_000_000_000;

    pub(crate) fn watch(kind: WatchKind, agent: AgentId) -> Watch {
        Watch {
            id: WatchId(3),
            kind,
            agent,
            category: CategoryId::new(),
            on: WatchOn::AgentIdle,
            action: WatchDo::Nudge { text: None },
            goal: None,
            until_ms: None,
            made_by: Author::Human,
            created_ms: NOW - 2 * 3_600_000,
            fires: 0,
            last_fired_ms: None,
            next_ms: None,
            stalls: 0,
            state: WatchState::Active,
            by_coordinator: false,
            tied_to: None,
            waited_on: vec![],
        }
    }

    pub(crate) fn names_for(a: AgentId) -> Names { [(a, "@kitsune".to_string())].into_iter().collect() }

    #[test]
    fn a_custom_watch_reads_as_a_sentence() {
        let a = AgentId::new();
        let w = Watch {
            on: WatchOn::AgentSilent { minutes: 30 },
            action: WatchDo::NotifyOwner { text: "kitsune went quiet".into() },
            ..watch(WatchKind::Custom, a)
        };
        let s = render(&w, &names_for(a), NOW);
        assert_eq!(s, "#3  @kitsune  When it is quiet for 30 minutes: tell you: \"kitsune went quiet\"\n    watch, set by you 2 hours ago · never fired\n", "{s}");
        let paused = Watch { state: WatchState::Paused { why: "paused by the owner".into() }, fires: 2, last_fired_ms: Some(NOW - 5 * 60_000), ..w };
        let s = render(&paused, &names_for(a), NOW);
        assert!(s.contains("· Paused: paused by the owner") && s.contains("fired 2 times, last 5 min ago"), "{s}");
    }

    #[test]
    fn subscriptions_and_timetables_never_show_cron() {
        let a = AgentId::new();
        let coord = AgentId::new();
        let mut names = names_for(a);
        names.insert(coord, "@chordinator".into());
        let w = Watch {
            on: WatchOn::AgentWaitingApproval { minutes: 10 },
            action: WatchDo::TellCoordinator { text: String::new() },
            made_by: Author::Agent(coord),
            by_coordinator: true,
            ..watch(WatchKind::Subscription, a)
        };
        let s = render(&w, &names, NOW);
        assert!(s.starts_with("#3  @kitsune  When it waits 10 min for the owner: tell @chordinator\n    subscription, set by @chordinator"), "{s}");
        let t = Watch { on: WatchOn::Timetable { when: "30 9 * * 1-5".into() }, action: WatchDo::Nudge { text: Some("plan".into()) }, ..watch(WatchKind::Custom, a) };
        let s = render(&t, &names, NOW);
        assert!(s.starts_with("#3  @kitsune  Every weekday at 9:30 am: nudge it: \"plan\"\n"), "{s}");
        assert!(!s.contains('*'), "{s}");
    }

    #[test]
    fn an_unknown_agent_still_renders() {
        let w = watch(WatchKind::Custom, AgentId::new());
        assert!(render(&w, &Names::new(), NOW).contains("(gone)"));
        assert_eq!(render_list(&[], &Names::new(), NOW, "No watches."), "No watches.\n");
    }

    #[test]
    fn until_must_be_one_moment() {
        assert_eq!(check_until(None).unwrap(), None);
        assert_eq!(check_until(Some("  ".into())).unwrap(), None);
        assert_eq!(check_until(Some("in 3 hours".into())).unwrap().as_deref(), Some("in 3 hours"));
        assert!(check_until(Some("every 10 minutes".into())).unwrap_err().to_string().contains("one moment"));
        assert!(check_until(Some("whenever".into())).is_err());
    }
}
