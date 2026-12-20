//! `mlc goal …`: what an agent keeps working toward (docs/specs/autonomy.md §3). Each time the agent stops before the
//! goal is met, @chordinator nudges it at once. The goal ends when the agent calls `goal_done`, when you clear it, when
//! `--until` passes, or when it pauses for lack of progress.

use crate::commands::Ctx;
use crate::room::{resolve_agent, unexpected};
use crate::style::*;
use crate::watch::{Names, check_until, list, names, need_watches, render, render_list, show_one};
use crate::{out, out_json};
use anyhow::{Result, bail};
use clap::Subcommand;
use mlc_client::Client;
use mlc_protocol::watch::*;
use mlc_protocol::*;

#[derive(Subcommand, Debug)]
pub enum GoalCmd {
    /// Give an agent a goal. It is told at once (and turned on if it is off), and nudged each time it stops.
    #[command(after_help = "\
Examples:
  mlc goal set @kitsune finish the Live2D rig and export the model
  mlc goal set @kitsune \"finish the rig\" --until \"tomorrow at 6pm\"
Setting a new goal replaces the old one.")]
    Set {
        /// The agent (@name or id).
        agent: String,
        /// The goal, in words (quotes are optional).
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// When to give up on it, in English ("tomorrow at 6pm", "in 3 hours").
        #[arg(long)]
        until: Option<String>,
    },
    /// An agent's goal: the text, how many nudges so far, the last one.
    Show { agent: String },
    /// End an agent's goal.
    Clear { agent: String },
    /// Every goal (or one project's).
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        project: Option<String>,
        /// Also show goals that were met or ended.
        #[arg(long)]
        all: bool,
    },
}

/// The agent's most recent goal (live first).
pub fn latest(watches: &[Watch]) -> Option<&Watch> {
    let goals = || watches.iter().filter(|w| w.kind == WatchKind::Goal);
    goals().filter(|w| w.state.is_live()).max_by_key(|w| w.id).or_else(|| goals().max_by_key(|w| w.id))
}

/// `mlc goal show`: the watch line, then the goal in full.
pub fn render_show(w: &Watch, names: &Names, now: Millis) -> String {
    let mut s = render(w, names, now);
    if let Some(g) = w.goal.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        s.push_str(&format!("    Goal: {g}\n"));
    }
    s
}

pub async fn run(ctx: &Ctx, c: &Client, cmd: GoalCmd) -> Result<i32> {
    need_watches(c)?;
    match cmd {
        GoalCmd::Set { agent, text, until } => {
            let text = text.join(" ").trim().to_string();
            if text.is_empty() {
                bail!("Say what the goal is: mlc goal set @agent \"finish the rig\"");
            }
            let until = check_until(until)?;
            let a = resolve_agent(c, &agent).await?;
            let w = match c.call(Request::GoalSet { agent: AgentRef::Id { id: a.id }, text, until }).await? {
                Response::Watch(w) => w,
                other => return Err(unexpected(&other)),
            };
            show_one(ctx, c, &w).await;
        }
        GoalCmd::Show { agent } => {
            let a = resolve_agent(c, &agent).await?;
            let v = list(c, None, Some(&a.id.to_string())).await?;
            let handle = format!("@{}", mention::handle(&a.spec.name));
            match latest(&v) {
                Some(w) if ctx.json => out_json(w),
                Some(w) => out(&render_show(w, &names(c).await, now_ms())),
                None if ctx.json => out_json(&serde_json::Value::Null),
                None => out(&format!("{handle} has no goal. Set one with `mlc goal set {handle} \"…\"`.\n")),
            }
        }
        GoalCmd::Clear { agent } => {
            let a = resolve_agent(c, &agent).await?;
            match c.call(Request::GoalClear { agent: AgentRef::Id { id: a.id } }).await? {
                Response::Ok => {}
                other => return Err(unexpected(&other)),
            }
            let handle = format!("@{}", mention::handle(&a.spec.name));
            if ctx.json {
                out_json(&serde_json::json!({ "cleared": handle }));
            } else {
                out(&format!("{} {handle}'s goal\n", red("cleared")));
            }
        }
        GoalCmd::Ls { project, all } => {
            let mut v = list(c, project.as_deref(), None).await?;
            v.retain(|w| w.kind == WatchKind::Goal && (all || w.state.is_live()));
            if ctx.json {
                out_json(&v);
            } else {
                out(&render_list(&v, &names(c).await, now_ms(), "No goals. Set one with `mlc goal set @agent \"…\"`."));
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::tests::{NOW, names_for, watch};

    #[test]
    fn a_goal_reads_in_english() {
        let a = AgentId::new();
        let w = Watch {
            goal: Some("finish the Live2D rig and export the model".into()),
            fires: 4,
            last_fired_ms: Some(NOW - 2 * 60_000),
            ..watch(WatchKind::Goal, a)
        };
        let s = render_show(&w, &names_for(a), NOW);
        assert_eq!(
            s,
            "#3  @kitsune  Goal: finish the Live2D rig and export the model · 4 nudges · last 2 min ago\n    goal, set by you 2 hours ago\n    Goal: finish the Live2D rig and export the model\n",
            "{s}"
        );
        let paused = Watch { stalls: 6, state: WatchState::Paused { why: text::no_progress_why(6) }, ..w.clone() };
        let s = render_show(&paused, &names_for(a), NOW);
        assert!(s.contains("· Paused: no progress after 6 nudges") && s.contains("6 nudges without progress"), "{s}");
        let met = Watch { state: WatchState::Met { evidence: "model exported to out/tenma.model3.json".into() }, ..w };
        let s = render_show(&met, &names_for(a), NOW);
        assert!(s.contains("· Met\n") && s.contains("evidence: model exported to out/tenma.model3.json"), "{s}");
    }

    #[test]
    fn until_shows_as_a_time_of_day() {
        let a = AgentId::new();
        let w = Watch { goal: Some("rig".into()), until_ms: Some(NOW + 3 * 3_600_000), ..watch(WatchKind::Goal, a) };
        let s = render_show(&w, &names_for(a), NOW);
        assert!(s.contains("· until ") && s.contains("(in 3 hours)") && (s.contains(" am") || s.contains(" pm")), "{s}");
    }

    #[test]
    fn the_live_goal_wins_over_an_older_met_one() {
        let a = AgentId::new();
        let old = Watch { id: WatchId(9), state: WatchState::Met { evidence: String::new() }, ..watch(WatchKind::Goal, a) };
        let live = Watch { id: WatchId(4), ..watch(WatchKind::Goal, a) };
        let nudge = Watch { id: WatchId(12), ..watch(WatchKind::Nudge, a) };
        assert_eq!(latest(&[old.clone(), live.clone(), nudge.clone()]).unwrap().id, WatchId(4));
        assert_eq!(latest(&[old, nudge.clone()]).unwrap().id, WatchId(9));
        assert!(latest(&[nudge]).is_none());
    }
}
