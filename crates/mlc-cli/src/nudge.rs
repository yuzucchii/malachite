//! `mlc nudge …`: a check-in on a timetable (docs/specs/autonomy.md §3.1, §3.5). @chordinator sends it when the time
//! comes; if the agent is busy then, it waits for the next idle moment. Times are typed and shown in English.

use crate::commands::Ctx;
use crate::room::{resolve_agent, unexpected};
use crate::style::*;
use crate::watch::{list, names, need_watches, render_list, show_one};
use crate::{out, out_json};
use anyhow::{Result, bail};
use clap::Subcommand;
use mlc_client::Client;
use mlc_protocol::watch::*;
use mlc_protocol::*;

#[derive(Subcommand, Debug)]
pub enum NudgeCmd {
    /// Check in with an agent on a timetable (default: every 10 minutes).
    #[command(after_help = "\
Say when in plain English, in your Mac's time zone:
  mlc nudge set @kitsune every 10 minutes
  mlc nudge set @kitsune every weekday at 9:30 --message \"post your plan for today\"
The shortest gap is 5 minutes. Setting a new nudge replaces the old one.")]
    Set {
        /// The agent (@name or id).
        agent: String,
        /// When, in English ("every 10 minutes", "every weekday at 9:30"). Default: every 10 minutes.
        #[arg(num_args = 0.., value_name = "WHEN")]
        when: Vec<String>,
        /// What to say (default: a check-in asking it to keep going on its current task).
        #[arg(long)]
        message: Option<String>,
    },
    /// Stop an agent's nudge.
    Off { agent: String },
    /// Every nudge (or one project's).
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        project: Option<String>,
    },
}

/// The words of `mlc nudge set`, checked: `None` for the default, otherwise a repeating time at least
/// [`MIN_NUDGE_MINUTES`] apart. Errors are sentences.
pub fn check_when(words: &[String]) -> Result<Option<String>> {
    let text = words.join(" ").trim().to_string();
    if text.is_empty() {
        return Ok(None);
    }
    match when::parse_local(&text, now_ms()) {
        Ok(when::When::Every(span)) => {
            let unit = when::jiff::SpanTotal::from(when::jiff::Unit::Minute).days_are_24_hours();
            let mins = span.total(unit).unwrap_or(0.0);
            if mins < f64::from(MIN_NUDGE_MINUTES) {
                bail!("A nudge can come at most every {MIN_NUDGE_MINUTES} minutes.");
            }
            Ok(Some(text))
        }
        Ok(when::When::Calendar { .. }) => Ok(Some(text)),
        Ok(when::When::Once { .. }) => bail!("A nudge repeats: say \"every 10 minutes\" or \"every weekday at 9:30\". For one message, use `mlc send`."),
        Err(e) => bail!("{}", e.0),
    }
}

pub async fn run(ctx: &Ctx, c: &Client, cmd: NudgeCmd) -> Result<i32> {
    need_watches(c)?;
    match cmd {
        NudgeCmd::Set { agent, when, message } => {
            let every = check_when(&when)?;
            let message = message.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
            let a = resolve_agent(c, &agent).await?;
            let w = match c.call(Request::NudgeSet { agent: AgentRef::Id { id: a.id }, every, message }).await? {
                Response::Watch(w) => w,
                other => return Err(unexpected(&other)),
            };
            show_one(ctx, c, &w).await;
        }
        NudgeCmd::Off { agent } => {
            let a = resolve_agent(c, &agent).await?;
            match c.call(Request::NudgeOff { agent: AgentRef::Id { id: a.id } }).await? {
                Response::Ok => {}
                other => return Err(unexpected(&other)),
            }
            let handle = format!("@{}", mention::handle(&a.spec.name));
            if ctx.json {
                out_json(&serde_json::json!({ "off": handle }));
            } else {
                out(&format!("{} nudging {handle}\n", red("stopped")));
            }
        }
        NudgeCmd::Ls { project } => {
            let mut v = list(c, project.as_deref(), None).await?;
            v.retain(|w| w.kind == WatchKind::Nudge && w.state.is_live());
            if ctx.json {
                out_json(&v);
            } else {
                out(&render_list(&v, &names(c).await, now_ms(), "No nudges. Add one with `mlc nudge set @agent every 10 minutes`."));
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::render;
    use crate::watch::tests::{NOW, names_for, watch};

    fn words(s: &str) -> Vec<String> { s.split_whitespace().map(String::from).collect() }

    #[test]
    fn nudge_times_are_checked_before_sending() {
        assert_eq!(check_when(&[]).unwrap(), None);
        assert_eq!(check_when(&words("every 10 minutes")).unwrap().as_deref(), Some("every 10 minutes"));
        assert_eq!(check_when(&words("every weekday at 9:30")).unwrap().as_deref(), Some("every weekday at 9:30"));
        assert!(check_when(&words("every 2 minutes")).unwrap_err().to_string().contains("every 5 minutes"));
        assert!(check_when(&words("in 2 hours")).unwrap_err().to_string().contains("A nudge repeats"));
        assert!(check_when(&words("whenever")).unwrap_err().to_string().starts_with("I couldn't read"));
    }

    #[test]
    fn a_nudge_reads_in_english() {
        let a = AgentId::new();
        let w = Watch {
            on: WatchOn::Timetable { when: "every 10 minutes".into() },
            action: WatchDo::Nudge { text: Some("check CI and report".into()) },
            next_ms: Some(NOW + 4 * 60_000),
            fires: 3,
            last_fired_ms: Some(NOW - 6 * 60_000),
            ..watch(WatchKind::Nudge, a)
        };
        let s = render(&w, &names_for(a), NOW);
        assert_eq!(s, "#3  @kitsune  Nudged every 10 min · next in 4 min\n    nudge, set by you 2 hours ago · fired 3 times, last 6 min ago\n", "{s}");
        let cal = Watch { on: WatchOn::Timetable { when: "30 9 * * 1-5".into() }, ..w };
        let s = render(&cal, &names_for(a), NOW);
        assert!(s.contains("Nudged every weekday at 9:30 am") && !s.contains('*'), "{s}");
    }
}
