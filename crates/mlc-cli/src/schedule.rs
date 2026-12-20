//! `mlc schedule …`: commands that run on a timetable (docs/specs/agentic-ui.md
//! Part 4). sub-zero keeps the list and runs them; mlcd posts what each run
//! printed to its target. Everything goes through mlcd, which checks targets.

use crate::commands::Ctx;
use crate::format::ago;
use crate::room::{Directory, locate_room, resolve_agent, resolve_channel};
use crate::style::*;
use crate::{out, out_json};
use anyhow::{Result, anyhow};
use clap::Subcommand;
use mlc_client::Client;
use mlc_protocol::schedule::*;
use mlc_protocol::*;

#[derive(Subcommand, Debug)]
pub enum ScheduleCmd {
    /// Run a shell command on a timetable; what it prints is posted to a channel or agent.
    #[command(after_help = "\
Times use the usual five fields, in local time: minute hour day-of-month month day-of-week.
  \"*/15 * * * *\"   every 15 minutes
  \"0 9 * * 1-5\"    09:00 on weekdays
  \"30 2 1 * *\"     02:30 on the 1st of each month
The command runs with bash in your home folder, at most 30 minutes per run.
If the computer was off or asleep at a time it should have run, it runs once when it is back.")]
    Add {
        /// When to run, e.g. "0 9 * * 1-5" (quote it).
        cron: String,
        /// The shell command (quote it).
        command: String,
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
    List,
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
        ScheduleCmd::Add { cron, command, to, label } => {
            let target = target(c, to.as_deref()).await?;
            let label = label.filter(|l| !l.trim().is_empty()).unwrap_or_else(|| command.trim().to_string());
            let new = NewSchedule { cron, command, target, label, once_at_ms: None, when_text: None };
            // Check here too, so a typo is explained before anything is sent.
            new.validate().map_err(|e| anyhow!("invalid schedule: {e}"))?;
            c.schedule_add(new).await?
        }
        ScheduleCmd::List => {
            let list = c.schedule_list().await?;
            if ctx.json {
                out_json(&list);
                return Ok(0);
            }
            if list.is_empty() {
                out("No schedules. Add one with `mlc schedule add \"<when>\" \"<command>\"`.\n");
                return Ok(0);
            }
            let mut s = String::new();
            for sch in &list {
                s.push_str(&render(c, sch).await);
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
        out(&render(c, &one).await);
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

/// Local date and time: `12-18 09:00`.
fn when(ms: Millis) -> String {
    let secs = (ms / 1000) as libc::time_t;
    // SAFETY: localtime_r only writes into `tm`, which we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm).is_null() } {
        return "?".into();
    }
    format!("{:02}-{:02} {:02}:{:02}", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

fn took(ms: u64) -> String {
    if ms < 1000 { format!("{ms} ms") } else if ms < 60_000 { format!("{:.1} s", ms as f64 / 1000.0) } else { format!("{}m {}s", ms / 60_000, ms / 1000 % 60) }
}

fn last(s: &Schedule) -> String {
    let (Some(at), Some(st)) = (s.last_run_ms, &s.last_status) else { return dim("never ran") };
    let how = match (st.exit_code, st.signal) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(sig)) => format!("stopped by signal {sig}"),
        (None, None) => "did not run".into(),
    };
    let mut line = format!("{how}, {}, {}", took(st.duration_ms), ago(at, now_ms()));
    if let Some(e) = &st.error {
        line.push_str(&format!(" ({e})"));
    }
    if st.ok { green(&line) } else { red(&line) }
}

/// `3  0 9 * * 1-5  nightly  → demo/#ops` + the command + next/last lines.
async fn render(c: &Client, s: &Schedule) -> String {
    let state = if s.enabled { String::new() } else { format!("  {}", yellow("paused")) };
    let next = match s.next_run_ms {
        Some(n) if s.enabled => format!("next {}", when(n)),
        _ => "not running".into(),
    };
    format!(
        "{}  {}  {}  → {}{state}\n    {}\n    {next} · last: {}\n",
        bold(&s.id.to_string()),
        cyan(&s.cron),
        s.label,
        target_label(c, &s.target).await,
        dim(&format!("$ {}", s.command)),
        last(s),
    )
}
