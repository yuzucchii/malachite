//! Scheduled bash commands (docs/specs/agentic-ui.md Part 4; contract in
//! [`mlc_protocol::schedule`]).
//!
//! sub-zero owns the store and the loop. No external cron daemon is involved.
//! * **Store:** `$MLC_HOME/subzero/schedules.toml` holds the schedules (one
//!   `[[schedule]]` table each). It is meant to be read and edited by people.
//!   It is written atomically, and edits are picked up while sub-zero runs
//!   (a broken edit keeps the previous schedules, and nothing is written over it
//!   until it is fixed). `subzero/schedule-state.json` holds the outbox of fired
//!   runs mlcd has not acknowledged and the run/id counters (not for editing).
//! * **Loop:** its own thread evaluates the 5-field cron expressions
//!   ([`mlc_protocol::cron`]) in local time against [`ScheduleClock`] (the
//!   system clock; tests drive a [`ManualClock`]).
//! * **Firing:** `/bin/bash -c <command>` as an ordinary supervised process:
//!   tagged `other:schedule:<id>` ([`schedule_owner`]), in its own process group,
//!   registered with the supervisor (budget, attention), stdin closed, working
//!   directory the user's home, with a deadline. The deadline is
//!   [`Config::schedule_run_timeout`](crate::Config) (30 min), or a matching
//!   `rules.toml` rule's timeout × the grace factor. At the deadline the group
//!   gets SIGTERM, then SIGKILL 5 s later. When bash exits, whatever is left in
//!   its group is terminated too, and the owner is released, so a run never
//!   leaves a process behind.
//! * **Output:** the last [`OUTPUT_LIMIT_BYTES`] of stdout and of stderr are
//!   kept. The run is recorded (`last_run_ms`, `last_status`), queued in the
//!   outbox (at most [`OUTBOX_LIMIT`]) and published as `SzEvent::ScheduleFired`;
//!   mlcd posts it and acknowledges it (`ScheduleDelivered`).
//! * **Overlap:** a schedule whose previous run is still going skips that time.
//! * **Catch-up:** a schedule whose next time passed more than a minute ago
//!   (sub-zero was down, or the Mac slept) runs **once**, marked `catch_up`,
//!   however many times were missed; then it continues from the next time after
//!   now. Paused schedules don't catch up, and resuming one doesn't either.
//! * A failing command keeps its schedule: only `ScheduleRemove` deletes one.
//! * Nothing here reads or indexes files beyond the two files above.

use crate::config::Config;
use crate::supervisor::Shared;
use mlc_protocol::cron::{CivilTime, CronExpr};
use mlc_protocol::schedule::*;
use mlc_protocol::subzero::*;
use mlc_protocol::{now_ms, ErrorCode, Millis, RpcError};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::broadcast;

/// File name of the store inside `subzero/` (= `paths::schedules_path()` for the default data dir).
pub const SCHEDULES_FILE: &str = "schedules.toml";
/// Outbox and counters inside `subzero/`.
pub const STATE_FILE: &str = "schedule-state.json";
/// SIGTERM → SIGKILL grace when a run times out or leaves processes behind.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// How long leftovers in a finished run's group get after SIGTERM.
const LEFTOVER_GRACE: Duration = Duration::from_secs(2);
/// How long the output readers may take after the group is gone.
const READER_GRACE: Duration = Duration::from_secs(2);
/// How often the store file is checked for edits.
const RELOAD_EVERY: Duration = Duration::from_secs(1);
/// How often a running command is polled.
const POLL: Duration = Duration::from_millis(20);

const FILE_HEADER: &str = "\
# Malachite schedules, owned by sub-zero (docs/specs/agentic-ui.md, Part 4).
# Each [[schedule]] runs `command` with /bin/bash -c when `cron` matches local time
# (minute hour day-of-month month day-of-week). Edits are picked up while sub-zero runs.
# target: omitted = the system channel; { type = \"channel\", channel = \"<channel id>\" };
#         { type = \"agent\", agent = { type = \"id\", id = \"<agent id>\" } }.
# Missed times (sub-zero was not running) are made up with a single run.
# Prefer `mlc schedule …` or /schedule in the composer: they check everything first.

";

// ───────────────────────────── clock ─────────────────────────────

/// A clock tests move by hand. Local time is UTC plus a fixed offset.
#[derive(Debug)]
pub struct ManualClock {
    ms: AtomicU64,
    offset_secs: AtomicI64,
}

impl ManualClock {
    pub fn new(now_ms: Millis, utc_offset_secs: i64) -> Arc<Self> {
        Arc::new(Self { ms: AtomicU64::new(now_ms), offset_secs: AtomicI64::new(utc_offset_secs) })
    }
    pub fn now_ms(&self) -> Millis { self.ms.load(Ordering::SeqCst) }
    pub fn set(&self, ms: Millis) { self.ms.store(ms, Ordering::SeqCst) }
    pub fn advance(&self, by: Duration) { self.ms.fetch_add(by.as_millis() as u64, Ordering::SeqCst); }
}

/// Time source of the schedule loop.
#[derive(Clone, Debug, Default)]
pub enum ScheduleClock {
    /// Wall clock, local time from the system time zone.
    #[default]
    System,
    /// Driven by a test.
    Manual(Arc<ManualClock>),
}

impl ScheduleClock {
    pub fn now_ms(&self) -> Millis {
        match self {
            ScheduleClock::System => now_ms(),
            ScheduleClock::Manual(c) => c.now_ms(),
        }
    }

    /// UTC offset (seconds) of local time at `at_ms`.
    pub fn utc_offset_secs(&self, at_ms: Millis) -> i64 {
        match self {
            ScheduleClock::System => local_offset_secs(at_ms),
            ScheduleClock::Manual(c) => c.offset_secs.load(Ordering::SeqCst),
        }
    }

    /// First fire time (epoch ms) of `expr` strictly after the minute of `after_ms`.
    pub fn next_fire(&self, expr: &CronExpr, after_ms: Millis) -> Option<Millis> {
        let off = self.utc_offset_secs(after_ms);
        let civil = CivilTime::from_unix((after_ms / 1000) as i64, off);
        let next = expr.next_after(&civil)?;
        let mut secs = next.to_unix(off);
        // Across a DST change the offset at the fire time differs.
        let off2 = self.utc_offset_secs(secs.max(0) as u64 * 1000);
        if off2 != off {
            secs = next.to_unix(off2);
        }
        Some(secs.max(0) as u64 * 1000)
    }
}

fn local_offset_secs(at_ms: Millis) -> i64 {
    let t = (at_ms / 1000) as libc::time_t;
    // SAFETY: localtime_r writes only into `tm`.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() { 0 } else { tm.tm_gmtoff as i64 }
    }
}

// ───────────────────────────── files ─────────────────────────────

/// One `[[schedule]]` as written by a person: everything but `cron` and
/// `command` may be left out.
#[derive(Deserialize)]
struct RawSchedule {
    #[serde(default)]
    id: Option<ScheduleId>,
    cron: String,
    command: String,
    #[serde(default)]
    target: ScheduleTarget,
    #[serde(default)]
    label: String,
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default)]
    created_ms: Millis,
    #[serde(default)]
    last_run_ms: Option<Millis>,
    #[serde(default)]
    last_status: Option<RunStatus>,
    #[serde(default)]
    next_run_ms: Option<Millis>,
}

fn yes() -> bool { true }

#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    schedule: Vec<RawSchedule>,
}

#[derive(Serialize)]
struct FileOut<'a> {
    next_id: u64,
    schedule: Vec<&'a Schedule>,
}

#[derive(Serialize, Deserialize, Default)]
struct StateFile {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    next_seq: u64,
    #[serde(default)]
    outbox: VecDeque<ScheduleRun>,
}

/// Parse the store. Every cron must be valid and ids unique; the error is a
/// sentence. New ids start at `next_id` or above (ids are never reused).
fn parse_store(text: &str, next_id: u64) -> Result<(u64, BTreeMap<ScheduleId, Entry>), String> {
    let f: RawFile = toml::from_str(text).map_err(|e| format!("{SCHEDULES_FILE} is not valid: {e}"))?;
    let mut next_id = f.next_id.max(next_id).max(1);
    let mut out = BTreeMap::new();
    let mut later = Vec::new();
    for r in f.schedule {
        let expr = CronExpr::parse(&r.cron).map_err(|e| format!("{SCHEDULES_FILE}: schedule `{}`: {e}", r.cron))?;
        if r.command.trim().is_empty() {
            return Err(format!("{SCHEDULES_FILE}: a schedule has an empty command"));
        }
        let label = if r.label.trim().is_empty() { r.command.trim().to_string() } else { r.label.trim().to_string() };
        let s = Schedule {
            id: r.id.unwrap_or(ScheduleId(0)),
            cron: expr.as_str().to_string(),
            command: r.command,
            target: r.target,
            label,
            enabled: r.enabled,
            created_ms: r.created_ms,
            last_run_ms: r.last_run_ms,
            last_status: r.last_status,
            next_run_ms: if r.enabled { r.next_run_ms } else { None },
        };
        match r.id {
            Some(id) => {
                if out.insert(id, Entry { s, expr }).is_some() {
                    return Err(format!("{SCHEDULES_FILE}: two schedules have id {id}"));
                }
                next_id = next_id.max(id.0 + 1);
            }
            None => later.push(Entry { s, expr }),
        }
    }
    // Schedules written without an id get fresh ones.
    for mut e in later {
        e.s.id = ScheduleId(next_id);
        next_id += 1;
        out.insert(e.s.id, e);
    }
    Ok((next_id, out))
}

fn render_store(next_id: u64, schedules: &BTreeMap<ScheduleId, Entry>) -> Result<String, String> {
    let f = FileOut { next_id, schedule: schedules.values().map(|e| &e.s).collect() };
    let body = toml::to_string(&f).map_err(|e| format!("encoding {SCHEDULES_FILE}: {e}"))?;
    Ok(format!("{FILE_HEADER}{body}"))
}

fn mtime(p: &Path) -> Option<SystemTime> { std::fs::metadata(p).and_then(|m| m.modified()).ok() }

// ───────────────────────────── the book ─────────────────────────────

#[derive(Debug)]
struct Entry {
    s: Schedule,
    expr: CronExpr,
}

/// A run to start.
#[derive(Clone, Debug)]
pub(crate) struct Job {
    id: ScheduleId,
    label: String,
    command: String,
    target: ScheduleTarget,
    /// Schedule-clock time it fired.
    fired_ms: Millis,
    catch_up: bool,
}

#[derive(Default)]
struct Book {
    schedules: BTreeMap<ScheduleId, Entry>,
    next_id: u64,
    next_seq: u64,
    outbox: VecDeque<ScheduleRun>,
    running: HashSet<ScheduleId>,
    /// mtime of the store as last read or written by us.
    file_mtime: Option<SystemTime>,
    /// Why the store can't be read (a broken edit): nothing is written over it.
    broken: Option<String>,
    /// UTC offset the stored next times were computed with.
    offset: Option<i64>,
}

/// The schedules of one sub-zero.
pub(crate) struct Scheduler {
    book: Mutex<Book>,
    clock: ScheduleClock,
    file: PathBuf,
    state_file: PathBuf,
    data_dir: PathBuf,
    cwd: PathBuf,
    run_timeout: Duration,
    tick: Duration,
    in_flight: AtomicUsize,
}

impl Scheduler {
    pub(crate) fn open(cfg: &Config) -> Self {
        let file = cfg.schedules_toml();
        let state_file = cfg.subzero_dir().join(STATE_FILE);
        let mut book = Book { next_id: 1, next_seq: 1, ..Book::default() };
        match std::fs::read(&state_file) {
            Ok(b) => match serde_json::from_slice::<StateFile>(&b) {
                Ok(s) => {
                    book.next_id = s.next_id.max(1);
                    book.next_seq = s.next_seq.max(1);
                    book.outbox = s.outbox;
                }
                Err(e) => tracing::warn!("{} is not valid ({e}); starting with an empty outbox", state_file.display()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("reading {}: {e}", state_file.display()),
        }
        if let Some(last) = book.outbox.back() {
            book.next_seq = book.next_seq.max(last.seq + 1);
        }
        let sched = Self {
            book: Mutex::new(book),
            clock: cfg.schedule_clock.clone(),
            file,
            state_file,
            data_dir: cfg.data_dir.clone(),
            cwd: cfg.schedule_cwd.clone().or_else(dirs::home_dir).unwrap_or_else(|| cfg.data_dir.clone()),
            run_timeout: cfg.schedule_run_timeout,
            tick: cfg.schedule_tick.max(Duration::from_millis(10)),
            in_flight: AtomicUsize::new(0),
        };
        {
            let mut b = sched.book.lock();
            sched.load(&mut b, true);
        }
        sched
    }

    /// (Re)read the store. A broken file keeps what is in memory.
    fn load(&self, b: &mut Book, initial: bool) -> Vec<SzEvent> {
        let m = mtime(&self.file);
        b.file_mtime = m;
        let text = match std::fs::read_to_string(&self.file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                let msg = format!("cannot read {}: {e}", self.file.display());
                tracing::warn!("{msg}");
                b.broken = Some(msg);
                return Vec::new();
            }
        };
        let (next_id, mut fresh) = match parse_store(&text, b.next_id) {
            Ok(v) => v,
            Err(msg) => {
                tracing::warn!("{msg}; keeping the schedules loaded before, and not writing the file until it is fixed");
                b.broken = Some(msg);
                return Vec::new();
            }
        };
        if b.broken.take().is_some() {
            tracing::info!("{} is valid again", self.file.display());
        }
        let now = self.clock.now_ms();
        let mut events = Vec::new();
        for (id, e) in fresh.iter_mut() {
            let old = b.schedules.get(id);
            if e.s.created_ms == 0 {
                e.s.created_ms = now;
            }
            if e.s.enabled {
                let edited = old.is_some_and(|o| o.s.cron != e.s.cron || !o.s.enabled);
                if initial && e.s.next_run_ms.is_none() {
                    // Written by hand while sub-zero was down: the next time after
                    // its last run, so a time missed meanwhile is still caught up.
                    let from = e.s.last_run_ms.unwrap_or(e.s.created_ms).max(e.s.created_ms);
                    e.s.next_run_ms = self.clock.next_fire(&e.expr, from);
                } else if !initial && (old.is_none() || edited || e.s.next_run_ms.is_none()) {
                    // Added or changed by hand while running: from now on (no catch-up for an edit).
                    e.s.next_run_ms = self.clock.next_fire(&e.expr, now);
                }
            }
            if !initial && old.is_none_or(|o| o.s != e.s) {
                events.push(SzEvent::ScheduleChanged(e.s.clone()));
            }
        }
        for id in b.schedules.keys() {
            if !fresh.contains_key(id) {
                events.push(SzEvent::ScheduleRemoved { id: *id });
            }
        }
        b.schedules = fresh;
        b.next_id = b.next_id.max(next_id);
        b.offset = Some(self.clock.utc_offset_secs(now));
        events
    }

    /// Write the store (unless it is broken) and the state file.
    fn save(&self, b: &mut Book) {
        if b.broken.is_none() {
            match render_store(b.next_id, &b.schedules) {
                Ok(text) => match crate::budget::write_atomic(&self.file, text.as_bytes()) {
                    Ok(()) => b.file_mtime = mtime(&self.file),
                    Err(e) => tracing::warn!("writing {}: {e:#}", self.file.display()),
                },
                Err(e) => tracing::warn!("{e}"),
            }
        }
        self.save_state(b);
    }

    fn save_state(&self, b: &Book) {
        let st = StateFile { next_id: b.next_id, next_seq: b.next_seq, outbox: b.outbox.clone() };
        let res = serde_json::to_vec_pretty(&st)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| crate::budget::write_atomic(&self.state_file, &bytes));
        if let Err(e) = res {
            tracing::warn!("writing {}: {e:#}", self.state_file.display());
        }
    }

    fn writable(b: &Book) -> Result<(), RpcError> {
        match &b.broken {
            Some(why) => Err(RpcError::new(ErrorCode::Unavailable, format!("schedules can't be changed until the file is fixed: {why}"))),
            None => Ok(()),
        }
    }

    fn get(b: &mut Book, id: ScheduleId) -> Result<&mut Entry, RpcError> {
        b.schedules.get_mut(&id).ok_or_else(|| RpcError::not_found(format!("schedule {id}")))
    }

    /// `SzRequest::Schedule*`.
    pub(crate) fn request(&self, req: SzRequest, events: &broadcast::Sender<SzEvent>) -> Result<SzResponse, RpcError> {
        let mut b = self.book.lock();
        let now = self.clock.now_ms();
        let emit = |ev: SzEvent| {
            let _ = events.send(ev);
        };
        match req {
            SzRequest::ScheduleAdd { schedule: mut new } => {
                Self::writable(&b)?;
                let expr = new.validate().map_err(|e| RpcError::bad_request(format!("invalid schedule: {e}")))?;
                new.cron = expr.as_str().to_string();
                new.label = new.label.trim().to_string();
                if let Some(dup) = b.schedules.values().find(|e| e.s.same_job(&new)) {
                    return Err(RpcError::new(
                        ErrorCode::Conflict,
                        format!("schedule {} (\"{}\") already runs this command at these times for the same target", dup.s.id, dup.s.label),
                    ));
                }
                let id = ScheduleId(b.next_id);
                b.next_id += 1;
                let s = Schedule {
                    id,
                    cron: new.cron,
                    command: new.command,
                    target: new.target,
                    label: new.label,
                    enabled: true,
                    created_ms: now,
                    last_run_ms: None,
                    last_status: None,
                    next_run_ms: self.clock.next_fire(&expr, now),
                };
                b.schedules.insert(id, Entry { s: s.clone(), expr });
                self.save(&mut b);
                tracing::info!(schedule = %id, cron = %s.cron, "schedule added: {}", s.label);
                emit(SzEvent::ScheduleChanged(s.clone()));
                Ok(SzResponse::Schedule(s))
            }
            SzRequest::ScheduleList => {
                if let Some(why) = &b.broken {
                    return Err(RpcError::new(ErrorCode::Unavailable, format!("the schedules file needs fixing: {why}")));
                }
                Ok(SzResponse::Schedules(b.schedules.values().map(|e| e.s.clone()).collect()))
            }
            SzRequest::ScheduleRemove { id } => {
                Self::writable(&b)?;
                Self::get(&mut b, id)?;
                b.schedules.remove(&id);
                self.save(&mut b);
                tracing::info!(schedule = %id, "schedule removed");
                emit(SzEvent::ScheduleRemoved { id });
                Ok(SzResponse::Ok)
            }
            SzRequest::SchedulePause { id } => {
                Self::writable(&b)?;
                let e = Self::get(&mut b, id)?;
                e.s.enabled = false;
                e.s.next_run_ms = None;
                let s = e.s.clone();
                self.save(&mut b);
                emit(SzEvent::ScheduleChanged(s.clone()));
                Ok(SzResponse::Schedule(s))
            }
            SzRequest::ScheduleResume { id } => {
                Self::writable(&b)?;
                let clock = self.clock.clone();
                let e = Self::get(&mut b, id)?;
                if !e.s.enabled {
                    e.s.enabled = true;
                    e.s.next_run_ms = clock.next_fire(&e.expr, now);
                }
                let s = e.s.clone();
                self.save(&mut b);
                emit(SzEvent::ScheduleChanged(s.clone()));
                Ok(SzResponse::Schedule(s))
            }
            SzRequest::ScheduleUndelivered => Ok(SzResponse::ScheduleRuns(b.outbox.iter().cloned().collect())),
            SzRequest::ScheduleDelivered { upto } => {
                let before = b.outbox.len();
                b.outbox.retain(|r| r.seq > upto);
                if b.outbox.len() != before {
                    self.save_state(&b);
                }
                Ok(SzResponse::Ok)
            }
            other => Err(RpcError::internal(format!("not a schedule request: {other:?}"))),
        }
    }

    /// Pick up edits of the store file.
    fn reload_if_changed(&self, events: &broadcast::Sender<SzEvent>) {
        let mut b = self.book.lock();
        if mtime(&self.file) == b.file_mtime {
            return;
        }
        tracing::info!("{} changed on disk; reloading", self.file.display());
        for ev in self.load(&mut b, false) {
            let _ = events.send(ev);
        }
    }

    /// Schedules due at `now` (marks them running and moves their next time on).
    fn due(&self, events: &broadcast::Sender<SzEvent>) -> Vec<Job> {
        let mut b = self.book.lock();
        let now = self.clock.now_ms();
        let offset = self.clock.utc_offset_secs(now);
        let shifted = b.offset.is_some_and(|o| o != offset);
        b.offset = Some(offset);
        let mut jobs = Vec::new();
        let mut changed = Vec::new();
        let Book { schedules, running, .. } = &mut *b;
        for e in schedules.values_mut().filter(|e| e.s.enabled) {
            let next = match e.s.next_run_ms {
                // Future times computed before a time zone / DST change move with it.
                Some(n) if n <= now || !shifted => n,
                _ => {
                    e.s.next_run_ms = self.clock.next_fire(&e.expr, now);
                    changed.push(e.s.clone());
                    continue;
                }
            };
            if next > now {
                continue;
            }
            e.s.next_run_ms = self.clock.next_fire(&e.expr, now);
            changed.push(e.s.clone());
            if running.contains(&e.s.id) {
                tracing::info!(schedule = %e.s.id, "previous run still going; skipping this time");
                continue;
            }
            running.insert(e.s.id);
            jobs.push(Job {
                id: e.s.id,
                label: e.s.label.clone(),
                command: e.s.command.clone(),
                target: e.s.target.clone(),
                fired_ms: now,
                // Late by a minute or more: times were missed (down, asleep). One run stands for all.
                catch_up: now.saturating_sub(next) >= 60_000,
            });
        }
        if !changed.is_empty() {
            self.save(&mut b);
            for s in changed {
                let _ = events.send(SzEvent::ScheduleChanged(s));
            }
        }
        jobs
    }

    /// Record a finished run and queue it for delivery.
    fn finish(&self, job: &Job, out: RunOutput, events: &broadcast::Sender<SzEvent>) -> ScheduleRun {
        let mut b = self.book.lock();
        b.running.remove(&job.id);
        let seq = b.next_seq;
        b.next_seq += 1;
        let run = ScheduleRun {
            seq,
            schedule: job.id,
            label: job.label.clone(),
            command: job.command.clone(),
            target: job.target.clone(),
            started_ms: job.fired_ms,
            status: out.status,
            stdout: out.stdout.0,
            stderr: out.stderr.0,
            stdout_truncated: out.stdout.1,
            stderr_truncated: out.stderr.1,
            catch_up: job.catch_up,
        };
        b.outbox.push_back(run.clone());
        while b.outbox.len() > OUTBOX_LIMIT {
            if let Some(old) = b.outbox.pop_front() {
                tracing::warn!(schedule = %old.schedule, seq = old.seq, "schedule outbox full: dropping the oldest undelivered run");
            }
        }
        let changed = b.schedules.get_mut(&job.id).map(|e| {
            e.s.last_run_ms = Some(job.fired_ms);
            e.s.last_status = Some(run.status.clone());
            e.s.clone()
        });
        self.save(&mut b);
        drop(b);
        if let Some(s) = changed {
            let _ = events.send(SzEvent::ScheduleChanged(s));
        }
        let _ = events.send(SzEvent::ScheduleFired(run.clone()));
        run
    }

    /// Wait (bounded) until no run is in progress.
    pub(crate) fn wait_idle(&self, limit: Duration) {
        let end = Instant::now() + limit;
        while self.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

// ───────────────────────────── the loop ─────────────────────────────

/// The schedule thread: reload edits, start due runs, until shutdown.
pub(crate) fn run_loop(shared: Arc<Shared>) {
    let sched = &shared.schedules;
    let mut last_reload = Instant::now();
    while !shared.is_shutting() {
        if last_reload.elapsed() >= RELOAD_EVERY {
            last_reload = Instant::now();
            sched.reload_if_changed(&shared.events);
        }
        for job in sched.due(&shared.events) {
            start_run(&shared, job);
        }
        std::thread::sleep(sched.tick);
    }
}

fn start_run(shared: &Arc<Shared>, job: Job) {
    let sched = &shared.schedules;
    sched.in_flight.fetch_add(1, Ordering::SeqCst);
    let s = shared.clone();
    let j = job.clone();
    let spawned = std::thread::Builder::new().name(format!("subzero-schedule-{}", job.id)).spawn(move || {
        let out = execute(&s, &j);
        s.schedules.finish(&j, out, &s.events);
        s.schedules.in_flight.fetch_sub(1, Ordering::SeqCst);
    });
    if let Err(e) = spawned {
        let out = RunOutput::failed(format!("sub-zero could not start a thread for it: {e}"));
        sched.finish(&job, out, &shared.events);
        sched.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

struct RunOutput {
    status: RunStatus,
    stdout: (String, bool),
    stderr: (String, bool),
}

impl RunOutput {
    fn failed(error: String) -> Self {
        RunOutput {
            status: RunStatus { exit_code: None, signal: None, duration_ms: 0, ok: false, error: Some(error) },
            stdout: (String::new(), false),
            stderr: (String::new(), false),
        }
    }
}

/// Keep the tail of a stream: at most twice the limit is buffered.
fn read_tail(mut r: impl Read, limit: usize) -> (String, bool) {
    let mut buf: Vec<u8> = Vec::new();
    let mut dropped = false;
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 2 * limit {
                    let cut = buf.len() - limit;
                    buf.drain(..cut);
                    dropped = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    if dropped {
        // The drain may have split a character.
        let skip = buf.iter().take_while(|b| **b & 0xC0 == 0x80).count();
        buf.drain(..skip);
    }
    let (text, cut) = capture(&buf, limit);
    (text, cut || dropped)
}

/// Did our child `pid` exit? Doesn't reap it, so its process group stays reserved.
fn peek_exit(pid: u32) -> Option<ProcState> {
    // SAFETY: plain syscall with a zeroed out-parameter.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let r = libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT);
        if r != 0 || info.si_pid != pid as libc::pid_t {
            return None;
        }
        Some(match info.si_code {
            libc::CLD_EXITED => ProcState::Exited { code: Some(info.si_status), signal: None },
            _ => ProcState::Exited { code: None, signal: Some(info.si_status) },
        })
    }
}

/// Any live member besides our (zombie) leader? macOS answers EPERM for a
/// group holding only a zombie, so any error means no.
fn group_alive(pgid: u32) -> bool {
    // SAFETY: signal 0 only probes.
    unsafe { libc::killpg(pgid as libc::pid_t, 0) == 0 }
}

/// Signal the group led by our unreaped child.
fn signal_group(pgid: u32, sig: i32) {
    if pgid > 1 {
        // SAFETY: only called while the leader is our unreaped child.
        unsafe {
            libc::killpg(pgid as libc::pid_t, sig);
        }
    }
}

fn human(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 && s.is_multiple_of(3600) {
        format!("{} h", s / 3600)
    } else if s >= 60 && s.is_multiple_of(60) {
        format!("{} min", s / 60)
    } else if s >= 1 {
        format!("{s} s")
    } else {
        format!("{} ms", d.as_millis())
    }
}

/// Run one fired command to its end.
fn execute(shared: &Arc<Shared>, job: &Job) -> RunOutput {
    let sched = &shared.schedules;
    let owner = schedule_owner(job.id);
    let words: Vec<String> = job.command.split_whitespace().map(str::to_string).collect();
    let timeout = shared.schedule_timeout(&words).unwrap_or(sched.run_timeout);
    let signature = crate::estimate::signature_of(&words);
    let deadline_ms = now_ms().saturating_add(timeout.as_millis() as u64);

    let mut cmd = Command::new("/bin/bash");
    cmd.arg("-c")
        .arg(&job.command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("MLC_HOME", &sched.data_dir)
        .env(ENV_RUN, &shared.run)
        .process_group(0);
    if sched.cwd.is_dir() {
        cmd.current_dir(&sched.cwd);
    }
    for (k, v) in tag_env(&shared.run, &owner, LifetimeKind::Bounded, Some(deadline_ms), Some(&signature)) {
        cmd.env(k, v);
    }
    let start = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return RunOutput::failed(format!("could not start /bin/bash: {e}")),
    };
    let pid = child.id();
    tracing::info!(schedule = %job.id, pid, "schedule fired: {}", job.label);
    // Supervised like any process Malachite starts (bash hides its env tag).
    shared.register_spawn(pid, owner.clone(), deadline_ms, signature);

    let (tx, rx) = std::sync::mpsc::channel::<(bool, (String, bool))>();
    for (is_err, pipe) in [(false, child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>)), (true, child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>))] {
        let tx = tx.clone();
        let Some(pipe) = pipe else { continue };
        let _ = std::thread::Builder::new().name("subzero-schedule-output".into()).spawn(move || {
            let _ = tx.send((is_err, read_tail(pipe, OUTPUT_LIMIT_BYTES)));
        });
    }
    drop(tx);

    let deadline = start + timeout;
    let mut term_at: Option<Instant> = None;
    let mut killed = false;
    let mut why: Option<String> = None;
    let state = loop {
        if let Some(s) = peek_exit(pid) {
            break s;
        }
        let now = Instant::now();
        if term_at.is_none() && (now >= deadline || shared.is_shutting()) {
            why = Some(if now >= deadline {
                format!("timed out after {}; stopped", human(timeout))
            } else {
                "sub-zero stopped while it ran".to_string()
            });
            signal_group(pid, libc::SIGTERM);
            term_at = Some(now);
        }
        if !killed && term_at.is_some_and(|t| now >= t + KILL_GRACE) {
            signal_group(pid, libc::SIGKILL);
            killed = true;
        }
        std::thread::sleep(POLL);
    };
    let duration = start.elapsed();
    // bash is gone; anything it left in its group ends too (the leader is
    // unreaped, so the group id is still ours).
    if group_alive(pid) {
        signal_group(pid, libc::SIGTERM);
        let end = Instant::now() + LEFTOVER_GRACE;
        while group_alive(pid) && Instant::now() < end {
            std::thread::sleep(POLL);
        }
        if group_alive(pid) {
            signal_group(pid, libc::SIGKILL);
        }
    }
    let _ = child.wait();
    // Descendants that left the group (setsid) are tracked by ancestry.
    shared.release(&owner);

    let mut stdout = (String::new(), false);
    let mut stderr = (String::new(), false);
    let end = Instant::now() + READER_GRACE;
    for _ in 0..2 {
        match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok((false, v)) => stdout = v,
            Ok((true, v)) => stderr = v,
            Err(_) => {
                tracing::debug!(schedule = %job.id, "output still open after the run; not waiting for it");
                break;
            }
        }
    }
    let (exit_code, signal) = match state {
        ProcState::Exited { code, signal } => (code, signal),
        _ => (None, None),
    };
    let status = RunStatus {
        exit_code,
        signal,
        duration_ms: duration.as_millis() as u64,
        ok: exit_code == Some(0) && why.is_none(),
        error: why,
    };
    tracing::info!(schedule = %job.id, ?exit_code, ?signal, ms = status.duration_ms, "schedule run ended");
    RunOutput { status, stdout, stderr }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_parses_hand_written_entries() {
        let text = r#"
[[schedule]]
cron = "*/5  * * * *"
command = "echo hi"

[[schedule]]
id = 7
cron = "0 9 * * mon-fri"
command = "date"
label = "morning"
enabled = false
target = { type = "channel", channel = "01JF0000000000000000000000" }
"#;
        let (next, m) = parse_store(text, 1).unwrap();
        assert_eq!(next, 9);
        assert_eq!(m.len(), 2);
        let first = &m[&ScheduleId(8)].s;
        assert_eq!(first.cron, "*/5 * * * *");
        assert_eq!(first.label, "echo hi");
        assert!(first.enabled);
        let second = &m[&ScheduleId(7)].s;
        assert!(!second.enabled && second.label == "morning");
        assert!(matches!(second.target, ScheduleTarget::Channel { .. }));
    }

    #[test]
    fn store_rejects_bad_entries_with_sentences() {
        let e = parse_store("[[schedule]]\ncron = \"* * *\"\ncommand = \"x\"\n", 1).unwrap_err();
        assert!(e.contains("needs 5 fields"), "{e}");
        let e = parse_store("[[schedule]]\nid = 1\ncron = \"* * * * *\"\ncommand = \"x\"\n[[schedule]]\nid = 1\ncron = \"* * * * *\"\ncommand = \"y\"\n", 1).unwrap_err();
        assert!(e.contains("two schedules have id 1"), "{e}");
        assert!(parse_store("not toml [", 1).unwrap_err().contains("not valid"));
    }

    #[test]
    fn store_roundtrips_through_render() {
        let (_, mut m) = parse_store("[[schedule]]\nid = 3\ncron = \"0 * * * *\"\ncommand = \"uptime\"\nlabel = \"up\"\n", 1).unwrap();
        let e = m.get_mut(&ScheduleId(3)).unwrap();
        e.s.last_run_ms = Some(5);
        e.s.last_status = Some(RunStatus { exit_code: Some(2), signal: None, duration_ms: 9, ok: false, error: None });
        e.s.next_run_ms = Some(60_000);
        let text = render_store(4, &m).unwrap();
        assert!(text.starts_with("# Malachite schedules"));
        let (next, again) = parse_store(&text, 1).unwrap();
        assert_eq!(next, 4);
        assert_eq!(again[&ScheduleId(3)].s, m[&ScheduleId(3)].s);
    }

    #[test]
    fn next_fire_uses_local_time() {
        // 2026-12-17 10:00:30 UTC; local = UTC+1 → 11:00 local.
        let t0 = CivilTime::new(2026, 12, 17, 10, 0).to_unix(0) as u64 * 1000 + 30_000;
        let clock = ScheduleClock::Manual(ManualClock::new(t0, 3600));
        let at_noon = CronExpr::parse("0 12 * * *").unwrap();
        // Next local 12:00 = 11:00 UTC.
        assert_eq!(clock.next_fire(&at_noon, t0), Some(CivilTime::new(2026, 12, 17, 11, 0).to_unix(0) as u64 * 1000));
        let every = CronExpr::parse("* * * * *").unwrap();
        assert_eq!(clock.next_fire(&every, t0), Some(t0 - 30_000 + 60_000));
        assert!(local_offset_secs(now_ms()).abs() <= 14 * 3600);
    }

    #[test]
    fn tails_are_bounded() {
        let data = "x".repeat(100) + &"é".repeat(50) + "END";
        let (t, cut) = read_tail(data.as_bytes(), 20);
        assert!(cut && t.ends_with("END") && t.len() <= 20 && !t.contains('\u{FFFD}'), "{t:?}");
        assert_eq!(read_tail(&b"short"[..], 20), ("short".into(), false));
    }
}
