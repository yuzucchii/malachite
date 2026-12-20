//! `mlc schedule …`: commands that run on a timetable (docs/specs/agentic-ui.md
//! Part 4). sub-zero keeps the list and runs them; mlcd posts what each run
//! printed to its target. Everything goes through mlcd, which checks targets.
//!
//! Times are typed and shown in English (docs/specs/autonomy.md §1.6): "every weekday at 9:30", "in 2 hours",
//! "tomorrow at 3pm". Cron is still accepted, but only `mlc schedule ls --cron` shows it back.

use crate::commands::Ctx;
use crate::format::ago;
use crate::room::{Directory, locate_room, resolve_agent, resolve_channel};
use crate::style::*;
use crate::{out, out_json};
use anyhow::{Result, anyhow};
use clap::Subcommand;
use mlc_client::Client;
use mlc_protocol::schedule::*;
use mlc_protocol::when;
use mlc_protocol::*;

#[derive(Subcommand, Debug)]
pub enum ScheduleCmd {
    /// Run a shell command on a timetable; what it prints is posted to a channel or agent.
    #[command(after_help = "\
Say when in plain English, in your Mac's time zone, then the command in quotes:
  mlc schedule add every 15 minutes \"uptime\"
  mlc schedule add every weekday at 9:30 \"cargo test\"
  mlc schedule add every month on the 1st at 2am \"backup.sh\"
  mlc schedule add in 2 hours \"echo done\"            (runs once, then is removed)
  mlc schedule add tomorrow at 3pm \"make release\"    (runs once, then is removed)
The command runs with bash in your home folder, at most 30 minutes per run.
If the computer was off or asleep at a time it should have run, it runs once when it is back.")]
    Add {
        /// When to run, in English ("every weekday at 9:30", "in 2 hours"), then the shell command (quote it).
        #[arg(required = true, num_args = 2.., value_name = "WHEN… COMMAND")]
        words: Vec<String>,
        /// Where its output goes: project/#channel, a channel id, @agent or an
        /// agent id. Without it: the #schedules channel of the system project.
        #[arg(long)]
        to: Option<String>,
        /// A short name shown with its output (default: the command).
        #[arg(long)]
        label: Option<String>,
    },
    /// List schedules: when each runs next and how its last run went.
    #[command(alias = "ls")]
    List {
        /// Also show each timetable as cron.
        #[arg(long)]
        cron: bool,
    },
    /// Delete a schedule.
    #[command(alias = "rm")]
    Remove { id: String },
    /// Stop a schedule from running until it is resumed.
    Pause { id: String },
    /// Let a paused schedule run again (from its next time; missed times are skipped).
    Resume { id: String },
}

fn id(s: &str) -> Result<ScheduleId> { s.trim().parse().map_err(|_| anyhow!("`{s}` is not a schedule number (see `mlc schedule list`)")) }

/// `--to` → a target. `@name` or `ag_…` is an agent; anything else a channel.
async fn target(c: &Client, to: Option<&str>) -> Result<ScheduleTarget> {
    let Some(to) = to.map(str::trim).filter(|t| !t.is_empty()) else { return Ok(ScheduleTarget::None) };
    if to.starts_with('@') || to.starts_with("ag_") {
        let a = resolve_agent(c, to).await?;
        return Ok(ScheduleTarget::Agent { agent: AgentRef::Id { id: a.id } });
    }
    let (_, ch) = resolve_channel(c, to).await?;
    Ok(ScheduleTarget::Channel { channel: ch.id })
}

pub async fn run(ctx: &Ctx, c: &Client, cmd: ScheduleCmd) -> Result<i32> {
    let one = match cmd {
        ScheduleCmd::Add { mut words, to, label } => {
            let command = words.pop().unwrap_or_default();
            let when = words.join(" ");
            // Read the time here, so a typo is explained before anything is sent.
            let mut new = NewSchedule::from_when(&when, command, ScheduleTarget::None, "", now_ms()).map_err(|e| anyhow!("invalid schedule: {e}"))?;
            new.label = label.filter(|l| !l.trim().is_empty()).unwrap_or_else(|| new.command.trim().to_string());
            new.validate().map_err(|e| anyhow!("invalid schedule: {e}"))?;
            new.target = target(c, to.as_deref()).await?;
            c.schedule_add(new).await?
        }
        ScheduleCmd::List { cron } => {
            let list = c.schedule_list().await?;
            if ctx.json {
                out_json(&list);
                return Ok(0);
            }
            if list.is_empty() {
                out("No schedules. Add one with `mlc schedule add every weekday at 9:30 \"<command>\"`.\n");
                return Ok(0);
            }
            let mut s = String::new();
            for sch in &list {
                s.push_str(&render(c, sch, cron).await);
            }
            out(&s);
            return Ok(0);
        }
        ScheduleCmd::Remove { id: i } => {
            let i = id(&i)?;
            c.schedule_remove(i).await?;
            if ctx.json {
                out_json(&serde_json::json!({ "removed": i }));
            } else {
                out(&format!("{} schedule {i}\n", red("removed")));
            }
            return Ok(0);
        }
        ScheduleCmd::Pause { id: i } => c.schedule_pause(id(&i)?).await?,
        ScheduleCmd::Resume { id: i } => c.schedule_resume(id(&i)?).await?,
    };
    if ctx.json {
        out_json(&one);
    } else {
        out(&render(c, &one, false).await);
    }
    Ok(0)
}

/// Where a target is, by name: `demo/#ops`, `@coder`, `#schedules`.
async fn target_label<D: Directory>(d: &D, t: &ScheduleTarget) -> String {
    match t {
        ScheduleTarget::None => "#schedules".into(),
        ScheduleTarget::Channel { channel } => match locate_room(d, Room::channel(*channel)).await {
            Ok(r) => r.label(),
            Err(_) => format!("{channel} (deleted)"),
        },
        ScheduleTarget::Agent { agent: AgentRef::Id { id } } => match d.agents(None).await {
            Ok(list) => match list.iter().find(|a| a.id == *id) {
                Some(a) => format!("@{}", mention::handle(&a.spec.name)),
                None => format!("{id} (gone)"),
            },
            Err(_) => id.to_string(),
        },
        ScheduleTarget::Agent { agent: AgentRef::Name { name, .. } } => format!("@{}", mention::handle(name)),
    }
}

fn took(ms: u64) -> String {
    if ms < 1000 { format!("{ms} ms") } else if ms < 60_000 { format!("{:.1} s", ms as f64 / 1000.0) } else { format!("{}m {}s", ms / 60_000, ms / 1000 % 60) }
}

fn last(s: &Schedule, now: Millis) -> String {
    let (Some(at), Some(st)) = (s.last_run_ms, &s.last_status) else { return dim("never ran") };
    let how = match (st.exit_code, st.signal) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(sig)) => format!("stopped by signal {sig}"),
        (None, None) => "did not run".into(),
    };
    let mut line = format!("{how}, {}, {}", took(st.duration_ms), ago(at, now));
    if let Some(e) = &st.error {
        line.push_str(&format!(" ({e})"));
    }
    if st.ok { green(&line) } else { red(&line) }
}

/// `3  every weekday at 9:00 am  nightly  → demo/#ops` + the command + next/last lines. The timetable is always in
/// English; `show_cron` adds the cron after it (`mlc schedule ls --cron`).
fn render_with(s: &Schedule, target: &str, show_cron: bool, now: Millis) -> String {
    let state = if s.enabled { String::new() } else { format!("  {}", yellow("paused")) };
    let next = match s.next_run_ms {
        Some(n) if s.enabled => format!("next: {}", when::at_local(n, now)),
        _ if s.enabled && s.once_at_ms.is_some() && s.last_run_ms.is_some() => "ran once; removed once its output is posted".into(),
        _ => "not running".into(),
    };
    let mut timetable = cyan(&s.describe(now));
    if show_cron {
        timetable.push_str(&dim(&format!("  [{}]", s.cron)));
    }
    format!(
        "{}  {timetable}  {}  → {target}{state}\n    {}\n    {next} · last: {}\n",
        bold(&s.id.to_string()),
        s.label,
        dim(&format!("$ {}", s.command)),
        last(s, now),
    )
}

async fn render(c: &Client, s: &Schedule, show_cron: bool) -> String { render_with(s, &target_label(c, &s.target).await, show_cron, now_ms()) }

#[cfg(test)]
mod tests {
    use super::*;

    fn sched(cron: &str, once_at_ms: Option<Millis>) -> Schedule {
        Schedule {
            id: ScheduleId(3),
            cron: cron.into(),
            command: "cargo test".into(),
            target: ScheduleTarget::None,
            label: "tests".into(),
            enabled: true,
            created_ms: 1,
            last_run_ms: None,
            last_status: None,
            next_run_ms: Some(now_ms() + 3_600_000),
            when_text: None,
            once_at_ms,
        }
    }

    /// `mlc schedule ls` shows no cron, whatever the timetable; `--cron` adds it.
    #[test]
    fn listing_shows_english_not_cron() {
        let now = now_ms();
        for cron in ["*/5 * * * *", "0 9 * * 1-5", "30 2 1 * *", "0 */2 * * *", "0 9-17/2 * * *", "0 9 */2 1-11/2 *", "* * * * *"] {
            let line = render_with(&sched(cron, None), "#schedules", false, now);
            assert!(!line.contains(cron) && !line.contains('*'), "{cron}: {line}");
            assert!(line.contains("next: ") && line.contains("(in "), "{line}");
            assert!(render_with(&sched(cron, None), "#schedules", true, now).contains(&format!("[{cron}]")));
        }
        let line = render_with(&sched("0 9 * * 1-5", None), "#schedules", false, now);
        assert!(line.starts_with("3  every weekday at 9:00 am  tests  → #schedules\n    $ cargo test\n    next: "), "{line}");
        let once = sched("10 10 17 12 *", Some(now + 3_600_000));
        let line = render_with(&once, "#schedules", false, now);
        assert!(line.starts_with("3  once, "), "{line}");
        let mut ran = once.clone();
        (ran.next_run_ms, ran.last_run_ms) = (None, Some(now));
        assert!(render_with(&ran, "#schedules", false, now).contains("ran once; removed once its output is posted"));
    }
}
