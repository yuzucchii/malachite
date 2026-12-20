//! Scheduled bash commands (docs/specs/agentic-ui.md, Part 4).
//!
//! sub-zero owns the store (`$MLC_HOME/subzero/schedules.toml`) and the loop.
//! The requests are `SzRequest::Schedule*` in [`crate::subzero`], also reachable
//! through mlcd as `Request::Subzero`.
//!
//! **How output reaches a room.** sub-zero must not depend on mlcd. mlcd is
//! already subscribed to sub-zero's events, so sub-zero publishes
//! `SzEvent::ScheduleFired(`[`ScheduleRun`]`)` and mlcd posts it to the target
//! ([`ScheduleRun::render`] gives the text). Runs also wait in sub-zero's
//! outbox until mlcd acknowledges them (`SzRequest::ScheduleDelivered`). After
//! connecting, mlcd fetches what it missed with `SzRequest::ScheduleUndelivered`.
//! Delivery is at least once, ordered by [`ScheduleRun::seq`].
//!
//! **Catch-up.** On start, a schedule whose run fell in the downtime runs once
//! (not once per missed run); that run has `catch_up: true` ([`crate::cron::CronExpr::missed`]).

use crate::cron::{CronError, CronExpr};
use crate::ids::ChannelId;
use crate::lifecycle::AgentRef;
use crate::Millis;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Max bytes kept per output stream of a run (the tail is kept).
pub const OUTPUT_LIMIT_BYTES: usize = 16 * 1024;
/// Deadline of a fired command unless sub-zero's rules say otherwise.
pub const DEFAULT_RUN_TIMEOUT_MS: u64 = 30 * 60 * 1000;
/// Max undelivered runs sub-zero keeps (oldest dropped first).
pub const OUTBOX_LIMIT: usize = 200;

/// Short number people type (`/schedule remove 3`). Never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ScheduleId(pub u64);

impl fmt::Display for ScheduleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}", self.0) }
}

impl std::str::FromStr for ScheduleId {
    type Err = String;
    /// `3` or `#3`.
    fn from_str(s: &str) -> Result<Self, String> {
        let t = s.trim();
        t.strip_prefix('#')
            .unwrap_or(t)
            .parse()
            .map(ScheduleId)
            .map_err(|_| format!("`{s}` is not a schedule number (see /schedule list)"))
    }
}

/// Where a run's output goes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ScheduleTarget {
    /// The system channel.
    #[default]
    None,
    /// Posted as a message in this channel.
    Channel { channel: ChannelId },
    /// Delivered to this agent's inbox.
    Agent { agent: AgentRef },
}

/// What `SzRequest::ScheduleAdd` takes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewSchedule {
    /// 5-field cron expression ([`CronExpr`]): the source of truth for repeating timetables. A one-time schedule holds
    /// the matching yearly cron (`M H D Mo *`) so an older sub-zero can still parse the file. Never shown to a person:
    /// see [`describe_when`].
    pub cron: String,
    /// Bash command line (`/bin/bash -c`).
    pub command: String,
    #[serde(default)]
    pub target: ScheduleTarget,
    pub label: String,
    /// What the person typed ("every weekday at 9:30"), kept for reference only; the shown text is always derived
    /// from `cron` / `once_at_ms`, so it can't drift (autonomy.md §1.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_text: Option<String>,
    /// A one-time schedule: runs once at this instant, then sub-zero removes it (caps
    /// [`crate::build::caps::SCHEDULE_ONCE_V1`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub once_at_ms: Option<Millis>,
}

/// Said when a one-time schedule is asked of a sub-zero without [`crate::build::caps::SCHEDULE_ONCE_V1`].
pub const ONCE_NEEDS_UPDATE: &str = "Update Malachite to use one-time schedules.";
/// The last line of a one-time schedule's run post.
pub const ONCE_REMOVED_NOTE: &str = "This was a one-time schedule; it is now removed.";

/// The words for a schedule's timetable: "every weekday at 9:30 am", or "once, tomorrow at 3:00 pm". Never the cron.
pub fn describe_when(cron: &str, once_at_ms: Option<Millis>, now_ms: Millis) -> String {
    match once_at_ms {
        Some(at) => format!("once, {}", crate::when::describe_at(at as i64, &crate::when::local(now_ms))),
        None => crate::when::describe_cron_local(cron, now_ms),
    }
}

/// Is this a valid timetable for a schedule? A gap that doesn't divide an hour or a day is refused (§1.4).
fn schedule_when(text: &str, now_ms: Millis) -> Result<(String, Option<Millis>), CronError> {
    let now = crate::when::local(now_ms);
    let w = crate::when::parse_at(text, &now).map_err(|e| CronError(e.0))?;
    let cron = w.to_cron(&now).map_err(|e| CronError(e.0))?;
    let once = w.once_at_ms().map(|ms| ms.max(0) as Millis);
    Ok((cron, once))
}

impl NewSchedule {
    /// A schedule from English (or cron) as a person typed it: `cron`, `when_text` and `once_at_ms` are filled
    /// (autonomy.md §1.6). Errors are sentences.
    pub fn from_when(when: &str, command: impl Into<String>, target: ScheduleTarget, label: impl Into<String>, now_ms: Millis) -> Result<NewSchedule, CronError> {
        let (cron, once_at_ms) = schedule_when(when, now_ms)?;
        Ok(NewSchedule { cron, command: command.into(), target, label: label.into(), when_text: Some(when.trim().to_string()), once_at_ms })
    }

    /// The words for this schedule's timetable ([`describe_when`]).
    pub fn describe(&self, now_ms: Millis) -> String { describe_when(&self.cron, self.once_at_ms, now_ms) }
}

impl NewSchedule {
    /// Check everything that can be checked without the store: the cron
    /// expression, and that command and label are not empty.
    pub fn validate(&self) -> Result<CronExpr, CronError> {
        let cron = CronExpr::parse(&self.cron)?;
        if self.command.trim().is_empty() {
            return Err(CronError("the command is empty".into()));
        }
        if self.command.contains('\0') {
            return Err(CronError("the command contains a NUL byte".into()));
        }
        if self.label.trim().is_empty() {
            return Err(CronError("the label is empty".into()));
        }
        Ok(cron)
    }

    /// Two schedules are duplicates when they run the same command at the same
    /// times to the same target (labels don't count). Times are compared by what
    /// the expressions fire on ([`CronExpr::same_times`]: `1-5` = `mon-fri`), or
    /// as whitespace-normalized text when one doesn't parse; commands are trimmed.
    /// An agent named in one and given by id in the other is not recognized here
    /// (mlcd resolves names to ids before adding).
    pub fn same_job(&self, cron: &str, command: &str, target: &ScheduleTarget) -> bool {
        let norm = |c: &str| c.split_whitespace().collect::<Vec<_>>().join(" ");
        let same_times = match (CronExpr::parse(&self.cron), CronExpr::parse(cron)) {
            (Ok(a), Ok(b)) => a.same_times(&b),
            _ => norm(&self.cron) == norm(cron),
        };
        same_times && self.command.trim() == command.trim() && self.target == *target
    }
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStatus {
    /// `None` when it was killed by a signal (or could not start).
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    pub duration_ms: u64,
    /// Exit code 0.
    pub ok: bool,
    /// Why it did not run or was stopped (spawn failure, timeout), if so.
    #[serde(default)]
    pub error: Option<String>,
}

/// A stored schedule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub id: ScheduleId,
    pub cron: String,
    pub command: String,
    #[serde(default)]
    pub target: ScheduleTarget,
    pub label: String,
    pub enabled: bool,
    pub created_ms: Millis,
    #[serde(default)]
    pub last_run_ms: Option<Millis>,
    #[serde(default)]
    pub last_status: Option<RunStatus>,
    /// When it fires next (computed by sub-zero; `None` while paused).
    #[serde(default)]
    pub next_run_ms: Option<Millis>,
    /// What the person typed (reference only; see [`NewSchedule::when_text`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_text: Option<String>,
    /// A one-time schedule's instant (see [`NewSchedule::once_at_ms`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub once_at_ms: Option<Millis>,
}

impl Schedule {
    pub fn same_job(&self, other: &NewSchedule) -> bool { other.same_job(&self.cron, &self.command, &self.target) }

    /// The words for this schedule's timetable ([`describe_when`]).
    pub fn describe(&self, now_ms: Millis) -> String { describe_when(&self.cron, self.once_at_ms, now_ms) }

    /// "next: tomorrow at 9:30 am (in 7h 40m) · last: 12 min ago, ok" (§1.5).
    pub fn next_line(&self, now_ms: Millis) -> String {
        crate::when::next_line(self.next_run_ms, self.last_run_ms, self.last_status.as_ref().map(|s| s.ok), &crate::when::local(now_ms))
    }
}

/// One fired run, published as `SzEvent::ScheduleFired`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRun {
    /// Increasing per sub-zero store; acknowledged with `ScheduleDelivered { upto }`.
    pub seq: u64,
    pub schedule: ScheduleId,
    pub label: String,
    pub command: String,
    pub target: ScheduleTarget,
    pub started_ms: Millis,
    pub status: RunStatus,
    /// Tail of stdout, at most [`OUTPUT_LIMIT_BYTES`] ([`capture`]).
    pub stdout: String,
    pub stderr: String,
    #[serde(default)]
    pub stdout_truncated: bool,
    #[serde(default)]
    pub stderr_truncated: bool,
    /// The run that made up for runs missed while sub-zero was down.
    #[serde(default)]
    pub catch_up: bool,
    /// The run of a one-time schedule, which sub-zero removes once the run is delivered ([`ONCE_REMOVED_NOTE`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub once: bool,
}

/// Keep the last `limit` bytes of a stream (on a character boundary), lossily
/// decoded as UTF-8. Returns the text and whether anything was cut.
pub fn capture(bytes: &[u8], limit: usize) -> (String, bool) {
    if bytes.len() <= limit {
        return (String::from_utf8_lossy(bytes).into_owned(), false);
    }
    let mut start = bytes.len() - limit;
    // Skip UTF-8 continuation bytes so the tail starts on a character.
    while start < bytes.len() && bytes[start] & 0xC0 == 0x80 {
        start += 1;
    }
    (String::from_utf8_lossy(&bytes[start..]).into_owned(), true)
}

fn duration(ms: u64) -> String {
    if ms < 1000 { format!("{ms} ms") } else if ms < 60_000 { format!("{:.1} s", ms as f64 / 1000.0) } else { format!("{}m {}s", ms / 60_000, ms / 1000 % 60) }
}

fn fenced(out: &mut String, info: &str, text: &str, cut: bool) {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    out.push_str(&format!("\n{fence}{info}\n"));
    if cut {
        out.push_str("… (earlier output not shown)\n");
    }
    out.push_str(text.trim_end_matches('\n'));
    out.push_str(&format!("\n{fence}"));
}

impl ScheduleRun {
    /// One-line summary: `exit 0 in 1.2 s`, `exit 2 in 340 ms`, `killed by signal 9 after 30m 0s`.
    pub fn summary(&self) -> String {
        let s = &self.status;
        let how = match (s.exit_code, s.signal, &s.error) {
            (Some(c), _, _) => format!("exit {c} in {}", duration(s.duration_ms)),
            (None, Some(sig), _) => format!("killed by signal {sig} after {}", duration(s.duration_ms)),
            (None, None, Some(e)) => format!("did not run: {e}"),
            (None, None, None) => format!("ended after {}", duration(s.duration_ms)),
        };
        match &s.error {
            Some(e) if s.exit_code.is_some() || s.signal.is_some() => format!("{how} ({e})"),
            _ => how,
        }
    }

    /// The message mlcd posts: label, command, outcome (exit code and
    /// duration), then stdout and stderr in code blocks. Failures say so first.
    pub fn render(&self) -> String {
        let verdict = if self.status.ok { "ran" } else { "failed" };
        let catch_up = if self.catch_up { " (catch-up run for missed times)" } else { "" };
        let mut out = format!(
            "Schedule {} **{}** {verdict}: {}{catch_up}\n`{}`",
            self.schedule,
            self.label,
            self.summary(),
            self.command.replace('`', "'")
        );
        if !self.stdout.is_empty() {
            fenced(&mut out, "stdout", &self.stdout, self.stdout_truncated);
        }
        if !self.stderr.is_empty() {
            fenced(&mut out, "stderr", &self.stderr, self.stderr_truncated);
        }
        if self.stdout.is_empty() && self.stderr.is_empty() {
            out.push_str("\n(no output)");
        }
        if self.once {
            out.push_str(&format!("\n\n{ONCE_REMOVED_NOTE}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(ok: bool, code: Option<i32>) -> ScheduleRun {
        ScheduleRun {
            seq: 1,
            schedule: ScheduleId(3),
            label: "nightly".into(),
            command: "cargo test".into(),
            target: ScheduleTarget::None,
            started_ms: 0,
            status: RunStatus { exit_code: code, signal: None, duration_ms: 1234, ok, error: None },
            stdout: "ok\n".into(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            catch_up: false,
            once: false,
        }
    }

    #[test]
    fn validates_and_detects_duplicates() {
        let n = NewSchedule { cron: "*/5 * * * *".into(), command: "echo hi".into(), target: ScheduleTarget::None, label: "hi".into(), ..Default::default() };
        assert!(n.validate().is_ok());
        assert!(NewSchedule { cron: "* * *".into(), ..n.clone() }.validate().unwrap_err().0.contains("5 fields"));
        assert_eq!(NewSchedule { command: "  ".into(), ..n.clone() }.validate().unwrap_err().0, "the command is empty");
        assert_eq!(NewSchedule { label: "".into(), ..n.clone() }.validate().unwrap_err().0, "the label is empty");
        assert!(n.same_job("*/5  *  * * *", " echo hi ", &ScheduleTarget::None));
        assert!(!n.same_job("*/5 * * * *", "echo hi", &ScheduleTarget::Channel { channel: ChannelId::new() }));
        assert!(!n.same_job("*/6 * * * *", "echo hi", &ScheduleTarget::None));
        // Same times, spelled differently.
        assert!(n.same_job("0-59/5 * * * *", "echo hi", &ScheduleTarget::None));
        let weekdays = NewSchedule { cron: "0 9 * * 1-5".into(), ..n.clone() };
        assert!(weekdays.same_job("0 9 * * mon-fri", "echo hi", &ScheduleTarget::None));
        let every = NewSchedule { cron: "*/1 * * * *".into(), ..n.clone() };
        assert!(every.same_job("* * * * *", "echo hi", &ScheduleTarget::None));
    }

    #[test]
    fn english_schedules() {
        let now = crate::now_ms();
        let n = NewSchedule::from_when("every weekday at 9:30", "echo hi", ScheduleTarget::None, "hi", now).unwrap();
        assert_eq!((n.cron.as_str(), n.when_text.as_deref(), n.once_at_ms), ("30 9 * * 1-5", Some("every weekday at 9:30"), None));
        assert!(n.validate().is_ok());
        assert_eq!(n.describe(now), "every weekday at 9:30 am");
        let once = NewSchedule::from_when("in 2 hours", "echo hi", ScheduleTarget::None, "hi", now).unwrap();
        assert!(once.once_at_ms.is_some_and(|at| at >= now + 2 * 3_600_000 - 1000));
        assert!(once.validate().is_ok(), "the yearly cron parses");
        assert!(once.describe(now).starts_with("once, "));
        let e = NewSchedule::from_when("every 90 minutes", "x", ScheduleTarget::None, "y", now).unwrap_err().0;
        assert!(e.contains("every 1–30 min that divides an hour"), "{e}");
        // Old JSON (no when_text / once_at_ms) still loads.
        let old: NewSchedule = serde_json::from_str(r#"{"cron":"0 9 * * *","command":"x","label":"y"}"#).unwrap();
        assert_eq!((old.when_text, old.once_at_ms), (None, None));
    }

    #[test]
    fn ids_parse() {
        assert_eq!("3".parse::<ScheduleId>(), Ok(ScheduleId(3)));
        assert_eq!("#12".parse::<ScheduleId>(), Ok(ScheduleId(12)));
        assert!("x".parse::<ScheduleId>().unwrap_err().contains("not a schedule number"));
        assert_eq!(ScheduleId(7).to_string(), "7");
    }

    #[test]
    fn capture_keeps_the_tail_on_a_char_boundary() {
        assert_eq!(capture(b"hello", 10), ("hello".into(), false));
        assert_eq!(capture(b"hello world", 5), ("world".into(), true));
        let s = "aé".repeat(10); // é is 2 bytes
        let (t, cut) = capture(s.as_bytes(), 5);
        assert!(cut);
        assert!(!t.contains('\u{FFFD}'), "{t:?}");
        assert!(s.ends_with(&t));
    }

    #[test]
    fn render_includes_exit_code_and_duration() {
        let ok = run(true, Some(0)).render();
        assert!(ok.starts_with("Schedule 3 **nightly** ran: exit 0 in 1.2 s"), "{ok}");
        assert!(ok.contains("```stdout\nok\n```"), "{ok}");
        let mut f = run(false, Some(2));
        f.stderr = "boom ``` fence".into();
        f.stderr_truncated = true;
        let r = f.render();
        assert!(r.contains("failed: exit 2 in 1.2 s"), "{r}");
        assert!(r.contains("````stderr\n… (earlier output not shown)\nboom"), "{r}");
        let mut k = run(false, None);
        k.status.signal = Some(9);
        k.status.duration_ms = 1_800_000;
        k.status.error = Some("timed out".into());
        assert_eq!(k.summary(), "killed by signal 9 after 30m 0s (timed out)");
        let mut n = run(false, None);
        n.status.error = Some("bash not found".into());
        assert_eq!(n.summary(), "did not run: bash not found");
        let mut c = run(true, Some(0));
        c.catch_up = true;
        c.stdout.clear();
        assert!(c.render().contains("catch-up run") && c.render().ends_with("(no output)"));
        c.once = true;
        assert!(c.render().ends_with(&format!("(no output)\n\n{ONCE_REMOVED_NOTE}")), "{}", c.render());
        // Old JSON (no `once`) still loads, and a repeating run doesn't write it.
        let j = serde_json::to_string(&run(true, Some(0))).unwrap();
        assert!(!j.contains("once"), "{j}");
        assert!(!serde_json::from_str::<ScheduleRun>(&j).unwrap().once);
    }

    #[test]
    fn schedule_roundtrips_json_and_toml() {
        let s = Schedule {
            id: ScheduleId(1),
            cron: "0 9 * * mon-fri".into(),
            command: "echo hi".into(),
            target: ScheduleTarget::Agent { agent: AgentRef::Id { id: crate::ids::AgentId::new() } },
            label: "hi".into(),
            enabled: true,
            created_ms: 5,
            last_run_ms: Some(6),
            last_status: Some(RunStatus { exit_code: Some(0), signal: None, duration_ms: 3, ok: true, error: None }),
            next_run_ms: None,
            when_text: Some("every weekday at 9".into()),
            once_at_ms: None,
        };
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Schedule>(&j).unwrap(), s);
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct File {
            schedule: Vec<Schedule>,
        }
        let f = File { schedule: vec![s] };
        let t = toml::to_string(&f).unwrap();
        assert_eq!(toml::from_str::<File>(&t).unwrap(), f);
    }
}
