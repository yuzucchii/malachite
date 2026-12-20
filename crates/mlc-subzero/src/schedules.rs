//! Scheduled bash commands (docs/specs/agentic-ui.md Part 4; contract in
//! [`mlc_protocol::schedule`]).
//!
//! sub-zero owns the store and the loop. No external cron daemon is involved.
//! * **Store:** `$MLC_HOME/subzero/schedules.toml` holds the schedules (one
//!   `[[schedule]]` table each). It is meant to be read and edited by people.
//!   It is written atomically and updated in place, so comments and keys
//!   people add survive (`render_store`). Before every read or write of the
//!   schedules (each loop tick, each request, each finished run) a changed file
//!   (mtime, size, inode) is re-read, so sub-zero never writes over an edit it
//!   hasn't seen. A broken edit keeps the previous schedules, and nothing is
//!   written over it until it is fixed; the run state recorded meanwhile wins
//!   over the stale one in the fixed file. Entries written without an `id` get
//!   one, written back at once. `subzero/schedule-state.json` holds the outbox
//!   of fired runs mlcd has not acknowledged and the run/id counters (not for
//!   editing).
//! * **Loop:** its own thread evaluates the 5-field cron expressions
//!   ([`mlc_protocol::cron`]) in local time against [`ScheduleClock`] (the
//!   system clock; tests drive a [`ManualClock`]). Daylight-saving changes are
//!   handled as in Vixie cron ([`ScheduleClock::next_fire`]).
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
//!   outbox (at most [`OUTBOX_LIMIT`]) and published as `SzEvent::ScheduleFired`
//!   (under the book lock, so in `seq` order); mlcd posts it and acknowledges it
//!   (`ScheduleDelivered`).
//! * **Overlap:** a schedule whose previous run is still going skips that time.
//! * **Catch-up:** a schedule whose next time passed more than a minute ago
//!   (sub-zero was down, or the Mac slept) runs **once**, marked `catch_up`,
//!   however many times were missed; then it continues from the next time after
//!   now. Paused schedules don't catch up, and resuming one doesn't either.
//! * A failing command keeps its schedule: only `ScheduleRemove` deletes one.
//! * **English** (docs/specs/autonomy.md §1.6): `cron` may be written in English, in the file or in
//!   `ScheduleAdd` ("every weekday at 9:30", "tomorrow at 3pm"). It is read with [`mlc_protocol::when`] and
//!   stored as the 5-field cron, with what was typed kept in `when_text`. The cron stays the only thing evaluated.
//! * **One-time schedules** (`once_at_ms`, caps `schedule.once.v1`): `cron` holds the matching yearly cron so an
//!   older sub-zero can still read the file, but the run is at `once_at_ms`, once (missed while asleep: at
//!   wake-up, marked catch-up). The run says so ([`ScheduleRun::once`]), and once mlcd has acknowledged it the
//!   schedule is removed.
//! * Nothing here reads or indexes files beyond the two files above.

use crate::config::Config;
use crate::supervisor::Shared;
use mlc_protocol::cron::CronExpr;
#[cfg(test)]
use mlc_protocol::cron::CivilTime;
use mlc_protocol::schedule::*;
use mlc_protocol::subzero::*;
use mlc_protocol::when::{self, jiff};
use mlc_protocol::{now_ms, ErrorCode, Millis, RpcError};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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
/// How often a running command is polled.
const POLL: Duration = Duration::from_millis(20);

const FILE_HEADER: &str = "\
# Malachite schedules, owned by sub-zero (docs/specs/agentic-ui.md, Part 4).
# Each [[schedule]] runs `command` with /bin/bash -c when `cron` matches local time
# (minute hour day-of-month month day-of-week). `cron` may also be written in English
# (\"every weekday at 9:30\", \"tomorrow at 3pm\"); sub-zero turns it into the five fields and
# keeps what you wrote in `when_text`. `once_at_ms` marks a one-time schedule: it runs once
# at that instant and is then removed. Edits are picked up while sub-zero runs.
# target: omitted = the system channel; { type = \"channel\", channel = \"<channel id>\" };
#         { type = \"agent\", agent = { type = \"id\", id = \"<agent id>\" } }.
# Missed times (sub-zero was not running) are made up with a single run.
# Prefer `mlc schedule …` or /schedule in the composer: they check everything first.

";

// ───────────────────────────── clock ─────────────────────────────

/// A clock tests move by hand. Local time is UTC plus an offset that tests may
/// change from a given instant on (a daylight-saving change, a move to another
/// time zone).
#[derive(Debug)]
pub struct ManualClock {
    ms: AtomicU64,
    /// `(from_ms, utc_offset_secs)`, sorted; the first starts at 0.
    zone: Mutex<Vec<(Millis, i64)>>,
}

impl ManualClock {
    pub fn new(now_ms: Millis, utc_offset_secs: i64) -> Arc<Self> {
        Arc::new(Self { ms: AtomicU64::new(now_ms), zone: Mutex::new(vec![(0, utc_offset_secs)]) })
    }
    pub fn now_ms(&self) -> Millis { self.ms.load(Ordering::SeqCst) }
    pub fn set(&self, ms: Millis) { self.ms.store(ms, Ordering::SeqCst) }
    pub fn advance(&self, by: Duration) { self.ms.fetch_add(by.as_millis() as u64, Ordering::SeqCst); }
    /// From `from_ms` on, local time is UTC + `utc_offset_secs`.
    pub fn set_offset_from(&self, from_ms: Millis, utc_offset_secs: i64) {
        let mut z = self.zone.lock();
        z.retain(|(at, _)| *at != from_ms);
        z.push((from_ms, utc_offset_secs));
        z.sort_by_key(|(at, _)| *at);
    }
    /// UTC offset of local time at `at_ms`.
    pub fn offset_at(&self, at_ms: Millis) -> i64 {
        let z = self.zone.lock();
        z.iter().take_while(|(from, _)| *from <= at_ms).last().or(z.first()).map_or(0, |(_, o)| *o)
    }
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
            ScheduleClock::Manual(c) => c.offset_at(at_ms),
        }
    }

    /// `at_ms` as a time in this clock's zone, for reading English times (the Mac's zone; a fixed offset for a
    /// test clock).
    pub fn zoned(&self, at_ms: Millis) -> jiff::Zoned {
        match self {
            ScheduleClock::System => when::local(at_ms),
            ScheduleClock::Manual(c) => {
                let off = jiff::tz::Offset::from_seconds(c.offset_at(at_ms) as i32).unwrap_or(jiff::tz::Offset::UTC);
                when::in_zone(at_ms, jiff::tz::TimeZone::fixed(off))
            }
        }
    }

    /// First fire time (epoch ms) of `expr` strictly after the minute of `after_ms`, in local time with daylight
    /// saving handled as Vixie cron does ([`CronExpr::next_fire_with`], the one evaluator mlcd uses too):
    /// * Clocks go forward (a local hour is skipped): a fixed-time job ([`CronExpr::wildcard_time`] false) due in
    ///   the skipped hour runs once at the change; a wildcard job (`*` minute or hour) skips those times.
    /// * Clocks go back (a local hour repeats): a fixed-time job runs at the first occurrence only; a wildcard job
    ///   runs at both.
    pub fn next_fire(&self, expr: &CronExpr, after_ms: Millis) -> Option<Millis> {
        expr.next_fire_with(after_ms, |ms| self.utc_offset_secs(ms))
    }
}

/// When a schedule runs next, after `after_ms`: a one-time schedule at its instant until it has run, then never.
fn next_time(clock: &ScheduleClock, e: &Entry, after_ms: Millis) -> Option<Millis> {
    match e.s.once_at_ms {
        Some(at) => e.s.last_run_ms.is_none().then_some(at),
        None => clock.next_fire(&e.expr, after_ms),
    }
}

/// A timetable as written: a 5-field cron, or English read in the zone of `now` ([`when::parse_at`]). Gives the
/// cron, the instant of a one-time schedule, and whether it was English. The error is a sentence.
fn read_when(text: &str, now: &jiff::Zoned) -> Result<(CronExpr, Option<Millis>, bool), String> {
    let cron_err = match CronExpr::parse(text) {
        Ok(e) => return Ok((e, None, false)),
        Err(e) => e.0,
    };
    let english = when::parse_at(text, now).and_then(|w| Ok((w.to_cron(now)?, w.once_at_ms())));
    match english {
        Ok((cron, once)) => {
            let e = CronExpr::parse(&cron).map_err(|e| e.0)?;
            Ok((e, once.map(|at| at.max(0) as Millis), true))
        }
        // Five fields, or a `*`: it was meant as cron, so the cron sentence says what is wrong.
        Err(_) if text.split_whitespace().count() == 5 || text.contains('*') => Err(cron_err),
        Err(e) => Err(e.0),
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
    #[serde(default)]
    when_text: Option<String>,
    #[serde(default)]
    once_at_ms: Option<Millis>,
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

/// A parsed store.
#[derive(Debug)]
struct Parsed {
    next_id: u64,
    schedules: BTreeMap<ScheduleId, Entry>,
    /// Ids given to entries written without one, in file order.
    assigned: Vec<ScheduleId>,
    /// Some `cron` was written in English: the file is written back with the five fields.
    rewritten: bool,
}

/// Parse the store. Every timetable must be valid and ids unique; the error is a
/// sentence. New ids start at `next_id` or above (ids are never reused). English
/// timetables are read in the zone of `now`.
fn parse_store(text: &str, next_id: u64, now: &jiff::Zoned) -> Result<Parsed, String> {
    let f: RawFile = toml::from_str(text).map_err(|e| format!("{SCHEDULES_FILE} is not valid: {e}"))?;
    let mut next_id = f.next_id.max(next_id).max(1);
    let mut out = BTreeMap::new();
    let mut later = Vec::new();
    let mut rewritten = false;
    for r in f.schedule {
        if r.command.trim().is_empty() {
            return Err(format!("{SCHEDULES_FILE}: a schedule has an empty command"));
        }
        let label = if r.label.trim().is_empty() { r.command.trim().to_string() } else { r.label.trim().to_string() };
        let name = match r.id {
            Some(id) => format!("{id} ({label})"),
            None => format!("\"{label}\""),
        };
        let (expr, once, english) = read_when(&r.cron, now).map_err(|e| format!("{SCHEDULES_FILE}: schedule {name}: {e}"))?;
        let when_text = if english {
            rewritten = true;
            r.when_text.or_else(|| Some(r.cron.trim().to_string()))
        } else {
            r.when_text
        };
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
            once_at_ms: r.once_at_ms.or(once),
            when_text,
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
    // Schedules written without an id get fresh ones (written back right away,
    // so the number people see stays).
    let mut assigned = Vec::new();
    for mut e in later {
        e.s.id = ScheduleId(next_id);
        next_id += 1;
        assigned.push(e.s.id);
        out.insert(e.s.id, e);
    }
    Ok(Parsed { next_id, schedules: out, assigned, rewritten })
}

/// Keys of a `[[schedule]]` that sub-zero writes. Others are left alone.
const SCHEDULE_KEYS: [&str; 12] = [
    "id",
    "cron",
    "command",
    "target",
    "label",
    "enabled",
    "created_ms",
    "last_run_ms",
    "last_status",
    "next_run_ms",
    "when_text",
    "once_at_ms",
];

/// The store as TOML. With the previous text it is updated in place, so
/// comments, key order and unknown keys people wrote survive: an entry is
/// matched by its `id` (entries written without one by `assigned`, in order),
/// changed values replace old ones (keeping a trailing comment), removed
/// schedules are dropped and new ones appended. Without it (or if it doesn't
/// parse) the file is written from scratch with a header.
fn render_store(prev: Option<&str>, assigned: &[ScheduleId], next_id: u64, schedules: &BTreeMap<ScheduleId, Entry>) -> Result<String, String> {
    let f = FileOut { next_id, schedule: schedules.values().map(|e| &e.s).collect() };
    let body = toml::to_string(&f).map_err(|e| format!("encoding {SCHEDULES_FILE}: {e}"))?;
    let fresh_doc: toml_edit::DocumentMut = body.parse().map_err(|e| format!("encoding {SCHEDULES_FILE}: {e}"))?;
    let mut fresh: BTreeMap<u64, toml_edit::Table> = BTreeMap::new();
    if let Some(aot) = fresh_doc.get("schedule").and_then(|i| i.as_array_of_tables()) {
        for t in aot.iter() {
            let mut t = t.clone();
            // Nested tables (target, last_status) inline, one entry per block.
            let nested: Vec<String> = t.iter().filter(|(_, i)| i.is_table()).map(|(k, _)| k.to_string()).collect();
            for k in nested {
                if let Some(mut item) = t.remove(&k) {
                    item.make_value();
                    t.insert(&k, item);
                }
            }
            t.set_position(None);
            let id = t.get("id").and_then(|i| i.as_integer()).unwrap_or(0) as u64;
            fresh.insert(id, t);
        }
    }
    let prev_doc = prev.filter(|t| !t.trim().is_empty()).and_then(|t| t.parse::<toml_edit::DocumentMut>().ok());
    let Some(mut doc) = prev_doc else {
        let mut doc = toml_edit::DocumentMut::new();
        doc.insert("next_id", toml_edit::value(next_id as i64));
        let mut aot = toml_edit::ArrayOfTables::new();
        for (_, t) in fresh {
            aot.push(t);
        }
        if !aot.is_empty() {
            doc.insert("schedule", toml_edit::Item::ArrayOfTables(aot));
        }
        return Ok(format!("{FILE_HEADER}{doc}"));
    };
    // The counter also lives in the state file; only update it where people kept it.
    if let Some(item) = doc.get_mut("next_id") {
        replace_value(item, toml_edit::value(next_id as i64));
    }
    let old = doc.remove("schedule").and_then(|i| i.into_array_of_tables().ok()).unwrap_or_default();
    let mut pending = assigned.iter();
    let mut out = toml_edit::ArrayOfTables::new();
    for mut t in old {
        let id = match t.get("id") {
            Some(i) => i.as_integer().map(|i| i as u64),
            None => pending.next().map(|i| i.0),
        };
        let Some(id) = id else {
            // Not ours to place (yet): leave it as written.
            out.push(t);
            continue;
        };
        let Some(new) = fresh.remove(&id) else { continue }; // removed
        merge_entry(&mut t, new);
        out.push(t);
    }
    for (_, t) in fresh {
        out.push(t);
    }
    if !out.is_empty() {
        doc.insert("schedule", toml_edit::Item::ArrayOfTables(out));
    }
    Ok(doc.to_string())
}

/// Bring a written `[[schedule]]` up to date with `new`, touching only what changed.
fn merge_entry(old: &mut toml_edit::Table, new: toml_edit::Table) {
    let present: HashSet<String> = new.iter().map(|(k, _)| k.to_string()).collect();
    for (k, v) in new {
        match old.get_mut(&k) {
            Some(o) if same_item(&k, o, &v) => {}
            Some(o) => replace_value(o, v),
            None => {
                old.insert(&k, v);
            }
        }
    }
    for k in SCHEDULE_KEYS {
        if !present.contains(k) {
            old.remove(k);
        }
    }
}

/// Replace a value, keeping the old one's surrounding whitespace and comment.
fn replace_value(old: &mut toml_edit::Item, mut new: toml_edit::Item) {
    if let (Some(o), Some(n)) = (old.as_value(), new.as_value_mut()) {
        *n.decor_mut() = o.decor().clone();
    }
    *old = new;
}

/// Same value, however it is written (inline or not, spacing, key order)?
fn same_item(key: &str, a: &toml_edit::Item, b: &toml_edit::Item) -> bool {
    fn plain(i: &toml_edit::Item) -> Option<toml::Value> {
        let mut i = i.clone();
        i.make_value();
        let mut v = i.into_value().ok()?;
        v.decor_mut().clear();
        toml::from_str::<toml::Table>(&format!("v = {v}")).ok()?.remove("v")
    }
    if key == "cron" {
        let norm = |i: &toml_edit::Item| i.as_str().map(|c| c.split_whitespace().collect::<Vec<_>>().join(" "));
        return norm(a).is_some() && norm(a) == norm(b);
    }
    matches!((plain(a), plain(b)), (Some(x), Some(y)) if x == y)
}

/// What identifies a version of the store file on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    mtime: SystemTime,
    len: u64,
    ino: u64,
}

fn stamp(p: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    Some(Stamp { mtime: m.modified().ok()?, len: m.len(), ino: m.ino() })
}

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
    /// A one-time schedule's run.
    once: bool,
}

#[derive(Default)]
struct Book {
    schedules: BTreeMap<ScheduleId, Entry>,
    next_id: u64,
    next_seq: u64,
    outbox: VecDeque<ScheduleRun>,
    running: HashSet<ScheduleId>,
    /// The store file as last read or written by us (a different stamp = edited).
    file_stamp: Option<Stamp>,
    /// Its text then (when it parsed): updated in place on the next write.
    file_text: Option<String>,
    /// Ids given to entries of `file_text` written without one, in file order.
    assigned: Vec<ScheduleId>,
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

    /// (Re)read the store. A broken file keeps what is in memory. Writes the
    /// file back when it lacked something sub-zero keeps there (ids of entries
    /// written without one, next times, run state recorded while it was broken).
    fn load(&self, b: &mut Book, initial: bool) -> Vec<SzEvent> {
        b.file_stamp = stamp(&self.file);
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
        let now = self.clock.now_ms();
        let Parsed { next_id, schedules: mut fresh, assigned, rewritten } = match parse_store(&text, b.next_id, &self.clock.zoned(now)) {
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
        let mut dirty = !assigned.is_empty() || rewritten;
        let mut events = Vec::new();
        for (id, e) in fresh.iter_mut() {
            let old = b.schedules.get(id);
            if e.s.created_ms == 0 {
                e.s.created_ms = old.map_or(now, |o| o.s.created_ms);
                dirty = true;
            }
            let edited = old.is_some_and(|o| o.s.cron != e.s.cron || o.s.once_at_ms != e.s.once_at_ms || (e.s.enabled && !o.s.enabled));
            if let Some(o) = old.filter(|_| !initial) {
                // Run state is sub-zero's: what it recorded wins over the file's
                // (which is stale after a broken spell, when nothing was written).
                if o.s.last_run_ms > e.s.last_run_ms {
                    e.s.last_run_ms = o.s.last_run_ms;
                    e.s.last_status = o.s.last_status.clone();
                    dirty = true;
                }
                if e.s.enabled && !edited && o.s.next_run_ms.is_some() && e.s.next_run_ms != o.s.next_run_ms {
                    e.s.next_run_ms = o.s.next_run_ms;
                    dirty = true;
                }
            }
            if e.s.enabled {
                if initial && e.s.next_run_ms.is_none() {
                    // Written by hand while sub-zero was down: the next time after
                    // its last run, so a time missed meanwhile is still caught up.
                    let from = e.s.last_run_ms.unwrap_or(e.s.created_ms).max(e.s.created_ms);
                    e.s.next_run_ms = next_time(&self.clock, e, from);
                    dirty = true;
                } else if !initial && (old.is_none() || edited || e.s.next_run_ms.is_none()) {
                    // Added or changed by hand while running: from now on (no catch-up for an edit).
                    let next = next_time(&self.clock, e, now);
                    dirty |= next != e.s.next_run_ms;
                    e.s.next_run_ms = next;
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
        // Duplicates written by hand are allowed (the file stays valid), but said.
        let all: Vec<&Schedule> = fresh.values().map(|e| &e.s).collect();
        for (i, a) in all.iter().enumerate() {
            let job = NewSchedule { cron: a.cron.clone(), command: a.command.clone(), target: a.target.clone(), ..Default::default() };
            for d in all[i + 1..].iter().filter(|d| d.same_job(&job)) {
                tracing::warn!("{SCHEDULES_FILE}: schedules {} and {} run the same command at the same times for the same target", a.id, d.id);
            }
        }
        b.schedules = fresh;
        b.next_id = b.next_id.max(next_id);
        b.offset = Some(self.clock.utc_offset_secs(now));
        b.file_text = Some(text);
        b.assigned = assigned;
        if dirty {
            self.save(b);
        }
        events
    }

    /// Pick up edits of the store file made since we last read or wrote it.
    /// Called before anything that reads or writes the book, so a write never
    /// covers an edit it hasn't seen.
    fn sync(&self, b: &mut Book) -> Vec<SzEvent> {
        if stamp(&self.file) == b.file_stamp {
            return Vec::new();
        }
        tracing::info!("{} changed on disk; reloading", self.file.display());
        self.load(b, false)
    }

    /// Write the store (unless it is broken) and the state file.
    fn save(&self, b: &mut Book) {
        if b.broken.is_none() {
            match render_store(b.file_text.as_deref(), &b.assigned, b.next_id, &b.schedules) {
                Ok(text) if b.file_text.as_deref() == Some(text.as_str()) && b.file_stamp.is_some() => {}
                Ok(text) => match crate::budget::write_atomic(&self.file, text.as_bytes()) {
                    Ok(()) => {
                        b.file_stamp = stamp(&self.file);
                        b.file_text = Some(text);
                        b.assigned.clear();
                    }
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

    /// One-time schedules that ran and whose run is no longer waiting for delivery (or was dropped from a full
    /// outbox): they are done.
    fn finished_once(b: &Book) -> Vec<ScheduleId> {
        b.schedules
            .values()
            .filter(|e| e.s.once_at_ms.is_some() && e.s.last_run_ms.is_some() && !b.running.contains(&e.s.id))
            .filter(|e| !b.outbox.iter().any(|r| r.schedule == e.s.id))
            .map(|e| e.s.id)
            .collect()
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
        if !matches!(req, SzRequest::ScheduleUndelivered | SzRequest::ScheduleDelivered { .. }) {
            for ev in self.sync(&mut b) {
                emit(ev);
            }
        }
        match req {
            SzRequest::ScheduleAdd { schedule: mut new } => {
                Self::writable(&b)?;
                let invalid = |e: String| RpcError::bad_request(format!("invalid schedule: {e}"));
                // English in `cron` ("every weekday at 9:30") becomes the five fields; what was typed is kept.
                if CronExpr::parse(&new.cron).is_err() {
                    let (expr, once, _) = read_when(&new.cron, &self.clock.zoned(now)).map_err(invalid)?;
                    new.when_text = new.when_text.or_else(|| Some(new.cron.trim().to_string()));
                    new.once_at_ms = new.once_at_ms.or(once);
                    new.cron = expr.as_str().to_string();
                }
                let expr = new.validate().map_err(|e| invalid(e.0))?;
                if new.once_at_ms.is_some_and(|at| at.saturating_add(60_000) <= now) {
                    return Err(invalid("That time has passed.".into()));
                }
                new.cron = expr.as_str().to_string();
                new.label = new.label.trim().to_string();
                new.when_text = new.when_text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
                if let Some(dup) = b.schedules.values().find(|e| e.s.same_job(&new)) {
                    return Err(RpcError::new(
                        ErrorCode::Conflict,
                        format!("schedule {} (\"{}\") already runs this command at these times for the same target", dup.s.id, dup.s.label),
                    ));
                }
                let id = ScheduleId(b.next_id);
                b.next_id += 1;
                let next_run_ms = match new.once_at_ms {
                    Some(at) => Some(at),
                    None => self.clock.next_fire(&expr, now),
                };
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
                    next_run_ms,
                    once_at_ms: new.once_at_ms,
                    when_text: new.when_text,
                };
                b.schedules.insert(id, Entry { s: s.clone(), expr });
                self.save(&mut b);
                tracing::info!(schedule = %id, "schedule added: {} ({})", s.label, s.describe(now_ms()));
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
                    // A one-time schedule whose time passed while it was paused runs at once.
                    e.s.next_run_ms = next_time(&clock, e, now);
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
                    let gone = Self::finished_once(&b);
                    if gone.is_empty() {
                        self.save_state(&b);
                    } else {
                        for id in &gone {
                            b.schedules.remove(id);
                            tracing::info!(schedule = %id, "one-time schedule ran and was delivered; removed");
                        }
                        self.save(&mut b);
                        for id in gone {
                            emit(SzEvent::ScheduleRemoved { id });
                        }
                    }
                }
                Ok(SzResponse::Ok)
            }
            other => Err(RpcError::internal(format!("not a schedule request: {other:?}"))),
        }
    }

    /// Schedules due at `now` (marks them running and moves their next time on).
    fn due(&self, events: &broadcast::Sender<SzEvent>) -> Vec<Job> {
        let mut b = self.book.lock();
        for ev in self.sync(&mut b) {
            let _ = events.send(ev);
        }
        let now = self.clock.now_ms();
        let offset = self.clock.utc_offset_secs(now);
        let shifted = b.offset.is_some_and(|o| o != offset);
        b.offset = Some(offset);
        let mut jobs = Vec::new();
        let mut changed = Vec::new();
        let Book { schedules, running, .. } = &mut *b;
        for e in schedules.values_mut().filter(|e| e.s.enabled) {
            let next = match e.s.next_run_ms {
                // Future times computed before the offset changed are computed again:
                // a move to another time zone moves them. (For a daylight-saving
                // change they come out the same: next_fire knows the zone's rules.)
                Some(n) if n <= now || !shifted => n,
                _ => {
                    let next = next_time(&self.clock, e, now);
                    if next != e.s.next_run_ms {
                        e.s.next_run_ms = next;
                        changed.push(e.s.clone());
                    }
                    continue;
                }
            };
            if next > now {
                continue;
            }
            let once = e.s.once_at_ms.is_some();
            if once {
                // Ran: never again, even if sub-zero stops before the run is recorded.
                e.s.last_run_ms = Some(now);
            }
            e.s.next_run_ms = next_time(&self.clock, e, now);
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
                once,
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
        for ev in self.sync(&mut b) {
            let _ = events.send(ev);
        }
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
            once: job.once,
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
        if let Some(s) = changed {
            let _ = events.send(SzEvent::ScheduleChanged(s));
        }
        // Published under the lock, so runs go out in `seq` order (mlcd's
        // acknowledgement is cumulative).
        let _ = events.send(SzEvent::ScheduleFired(run.clone()));
        drop(b);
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
    while !shared.is_shutting() {
        // `due` picks up edits of the store first.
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

    /// 2026-12-17 10:00 in a UTC+0 test zone.
    fn z() -> jiff::Zoned {
        let t = CivilTime::new(2026, 12, 17, 10, 0).to_unix(0) as u64 * 1000;
        ScheduleClock::Manual(ManualClock::new(t, 0)).zoned(t)
    }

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
        let Parsed { next_id: next, schedules: m, assigned, .. } = parse_store(text, 1, &z()).unwrap();
        assert_eq!(next, 9);
        assert_eq!(assigned, [ScheduleId(8)]);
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
    fn store_reads_english_and_one_time_entries() {
        let text = "[[schedule]]\nid = 1\ncron = \"every weekday at 9:30\"\ncommand = \"x\"\n\
                    [[schedule]]\nid = 2\ncron = \"10 10 17 12 *\"\nonce_at_ms = 5\nwhen_text = \"in 10 minutes\"\ncommand = \"y\"\n";
        let p = parse_store(text, 1, &z()).unwrap();
        assert!(p.rewritten, "English is written back as cron");
        let a = &p.schedules[&ScheduleId(1)].s;
        assert_eq!((a.cron.as_str(), a.when_text.as_deref(), a.once_at_ms), ("30 9 * * 1-5", Some("every weekday at 9:30"), None));
        let b = &p.schedules[&ScheduleId(2)].s;
        assert_eq!((b.cron.as_str(), b.when_text.as_deref(), b.once_at_ms), ("10 10 17 12 *", Some("in 10 minutes"), Some(5)));
        assert!(!parse_store("[[schedule]]\ncron = \"0 9 * * *\"\ncommand = \"x\"\n", 1, &z()).unwrap().rewritten);
        // The error names the schedule, not its cron.
        let e = parse_store("[[schedule]]\nid = 4\ncron = \"whenever\"\ncommand = \"x\"\nlabel = \"nightly\"\n", 1, &z()).unwrap_err();
        assert!(e.contains("schedule 4 (nightly)") && e.contains("I couldn't read 'whenever'"), "{e}");
    }

    #[test]
    fn store_rejects_bad_entries_with_sentences() {
        let e = parse_store("[[schedule]]\ncron = \"* * *\"\ncommand = \"x\"\n", 1, &z()).unwrap_err();
        assert!(e.contains("needs 5 fields"), "{e}");
        let e = parse_store("[[schedule]]\nid = 1\ncron = \"* * * * *\"\ncommand = \"x\"\n[[schedule]]\nid = 1\ncron = \"* * * * *\"\ncommand = \"y\"\n", 1, &z()).unwrap_err();
        assert!(e.contains("two schedules have id 1"), "{e}");
        assert!(parse_store("not toml [", 1, &z()).unwrap_err().contains("not valid"));
    }

    #[test]
    fn store_roundtrips_through_render() {
        let mut m = parse_store("[[schedule]]\nid = 3\ncron = \"0 * * * *\"\ncommand = \"uptime\"\nlabel = \"up\"\n", 1, &z()).unwrap().schedules;
        let e = m.get_mut(&ScheduleId(3)).unwrap();
        e.s.last_run_ms = Some(5);
        e.s.last_status = Some(RunStatus { exit_code: Some(2), signal: None, duration_ms: 9, ok: false, error: None });
        e.s.next_run_ms = Some(60_000);
        let text = render_store(None, &[], 4, &m).unwrap();
        assert!(text.starts_with("# Malachite schedules"));
        assert!(text.contains("last_status = {"), "nested tables are inline: {text}");
        let again = parse_store(&text, 1, &z()).unwrap();
        assert_eq!(again.next_id, 4);
        assert_eq!(again.schedules[&ScheduleId(3)].s, m[&ScheduleId(3)].s);
        // Rendering over its own output changes nothing.
        assert_eq!(render_store(Some(&text), &[], 4, &m).unwrap(), text);
    }

    #[test]
    fn render_updates_the_file_in_place() {
        let prev = r#"# my notes about these
next_id = 5

# the backup
[[schedule]]
id = 3
cron = "0  2 * * *"   # at two
command = "backup.sh"
owner = "me"          # not a key sub-zero knows
next_run_ms = 1

[[schedule]]
id = 4
cron = "* * * * *"
command = "gone"

# written by hand, no id
[[schedule]]
cron = "*/5 * * * *"
command = "echo by hand"
target = { type = "none" }
"#;
        let mut m = parse_store(prev, 1, &z()).unwrap();
        assert_eq!(m.assigned, [ScheduleId(5)]);
        m.schedules.remove(&ScheduleId(4));
        let e = m.schedules.get_mut(&ScheduleId(3)).unwrap();
        e.s.next_run_ms = Some(120_000);
        e.s.last_run_ms = Some(60_000);
        e.s.last_status = Some(RunStatus { exit_code: Some(0), signal: None, duration_ms: 9, ok: true, error: None });
        let (_, extra) = {
            let p = parse_store("[[schedule]]\nid = 7\ncron = \"0 0 * * *\"\ncommand = \"new\"\n", 1, &z()).unwrap();
            p.schedules.into_iter().next().unwrap()
        };
        m.schedules.insert(ScheduleId(7), extra);
        let text = render_store(Some(prev), &m.assigned, 8, &m.schedules).unwrap();
        for kept in ["# my notes about these", "# the backup", "# at two", "owner = \"me\"", "# not a key sub-zero knows", "# written by hand, no id", "cron = \"0  2 * * *\""] {
            assert!(text.contains(kept), "lost {kept:?}:\n{text}");
        }
        assert!(!text.contains("gone"), "{text}");
        assert!(text.contains("next_id = 8"), "{text}");
        assert!(text.contains("next_run_ms = 120000") && text.contains("last_run_ms = 60000"), "{text}");
        let again = parse_store(&text, 1, &z()).unwrap();
        assert!(again.assigned.is_empty(), "the hand-written entry got its id: {text}");
        let ids: Vec<u64> = again.schedules.keys().map(|i| i.0).collect();
        assert_eq!(ids, [3, 5, 7]);
        assert_eq!(again.schedules[&ScheduleId(5)].s.command, "echo by hand");
        assert_eq!(again.schedules[&ScheduleId(3)].s, m.schedules[&ScheduleId(3)].s);
        // The hand-written entry keeps its place (before the appended one).
        assert!(text.find("echo by hand").unwrap() < text.find("\"new\"").unwrap());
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

    const EST: i64 = -5 * 3600;
    const EDT: i64 = -4 * 3600;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> Millis { CivilTime::new(y, mo, d, h, mi).to_unix(0) as u64 * 1000 }

    /// America/New_York around the 2026 fall-back and the 2027 spring-forward.
    fn new_york() -> ScheduleClock {
        let c = ManualClock::new(0, EST);
        c.set_offset_from(utc(2026, 3, 8, 7, 0), EDT);
        c.set_offset_from(utc(2026, 11, 1, 6, 0), EST);
        c.set_offset_from(utc(2027, 3, 14, 7, 0), EDT);
        ScheduleClock::Manual(c)
    }

    /// The DST rules, checked against any clock that is in New York's time zone.
    fn check_new_york(clock: &ScheduleClock) {
        let e = |s: &str| CronExpr::parse(s).unwrap();
        let next = |cron: &str, at: Millis| clock.next_fire(&e(cron), at).unwrap();
        // Spring forward, 2027-03-14 07:00Z: 02:00 EST → 03:00 EDT.
        // Never at or before the time it is asked from (this used to fire over and over).
        for cron in ["0 * * * *", "0 2 * * *", "30 2 * * *", "*/5 * * * *", "* * * * *", "45 1 * * *", "59 2 * * *"] {
            for m in 0..60 {
                let now = utc(2027, 3, 14, 6, m) + 30_000;
                assert!(next(cron, now) > now, "{cron} from 06:{m:02}:30Z");
            }
        }
        // Fixed times in the skipped hour run once, at the change.
        assert_eq!(next("30 2 * * *", utc(2027, 3, 13, 12, 0)), utc(2027, 3, 14, 7, 0));
        assert_eq!(next("30 2 * * *", utc(2027, 3, 14, 6, 59)), utc(2027, 3, 14, 7, 0));
        assert_eq!(next("30 2 * * *", utc(2027, 3, 14, 7, 0)), utc(2027, 3, 15, 6, 30));
        // Wildcard times follow the clock: 01:00 EST, then 03:00 EDT.
        assert_eq!(next("0 * * * *", utc(2027, 3, 14, 5, 30)), utc(2027, 3, 14, 6, 0));
        assert_eq!(next("0 * * * *", utc(2027, 3, 14, 6, 0)), utc(2027, 3, 14, 7, 0));
        assert_eq!(next("0 * * * *", utc(2027, 3, 14, 7, 0)), utc(2027, 3, 14, 8, 0));
        assert_eq!(next("*/5 * * * *", utc(2027, 3, 14, 6, 55)), utc(2027, 3, 14, 7, 0));
        assert_eq!(next("*/5 * * * *", utc(2027, 3, 14, 7, 0)), utc(2027, 3, 14, 7, 5));
        assert_eq!(next("* 2 * * *", utc(2027, 3, 14, 6, 59)), utc(2027, 3, 15, 6, 0));
        // Fall back, 2026-11-01 06:00Z: 02:00 EDT → 01:00 EST.
        // A fixed time in the repeated hour runs once (the first time).
        assert_eq!(next("30 1 * * *", utc(2026, 10, 31, 12, 0)), utc(2026, 11, 1, 5, 30));
        assert_eq!(next("30 1 * * *", utc(2026, 11, 1, 5, 30)), utc(2026, 11, 2, 6, 30));
        assert_eq!(next("30 1 * * *", utc(2026, 11, 1, 6, 0)), utc(2026, 11, 2, 6, 30), "not again at 01:30 EST");
        assert_eq!(next("30 1 * * *", utc(2026, 11, 1, 6, 15)), utc(2026, 11, 2, 6, 30));
        // Wildcard times run in both: 01:00 EDT, 01:30 EDT, 01:00 EST, 01:30 EST, 02:00 EST.
        assert_eq!(next("*/30 * * * *", utc(2026, 11, 1, 5, 0)), utc(2026, 11, 1, 5, 30));
        assert_eq!(next("*/30 * * * *", utc(2026, 11, 1, 5, 30)), utc(2026, 11, 1, 6, 0));
        assert_eq!(next("*/30 * * * *", utc(2026, 11, 1, 6, 0)), utc(2026, 11, 1, 6, 30));
        assert_eq!(next("*/30 * * * *", utc(2026, 11, 1, 6, 30)), utc(2026, 11, 1, 7, 0));
        assert_eq!(next("0 * * * *", utc(2026, 11, 1, 5, 0)), utc(2026, 11, 1, 6, 0));
        assert_eq!(next("* * * * *", utc(2026, 11, 1, 5, 59)), utc(2026, 11, 1, 6, 0));
        // Ordinary days are untouched.
        assert_eq!(next("0 9 * * *", utc(2026, 12, 17, 10, 0)), utc(2026, 12, 17, 14, 0));
        assert_eq!(next("0 9 * * *", utc(2026, 7, 1, 10, 0)), utc(2026, 7, 1, 13, 0));
    }

    #[test]
    fn next_fire_handles_daylight_saving_changes() { check_new_york(&new_york()); }

    /// The same rules through the system clock (`localtime_r`), in a child
    /// process of this test binary with `TZ=America/New_York`.
    #[test]
    fn system_clock_handles_daylight_saving_changes() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "schedules::tests::system_clock_new_york_child", "--ignored", "--nocapture", "--test-threads=1"])
            .env("TZ", "America/New_York")
            .env("MLC_SCHEDULES_TZ_CHILD", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run the child");
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    #[test]
    #[ignore = "run by system_clock_handles_daylight_saving_changes with TZ set"]
    fn system_clock_new_york_child() {
        if std::env::var_os("MLC_SCHEDULES_TZ_CHILD").is_none() {
            return;
        }
        assert_eq!(local_offset_secs(utc(2027, 1, 1, 0, 0)), EST, "TZ was not applied");
        assert_eq!(local_offset_secs(utc(2027, 7, 1, 0, 0)), EDT);
        check_new_york(&ScheduleClock::System);
    }

    #[test]
    fn tails_are_bounded() {
        let data = "x".repeat(100) + &"é".repeat(50) + "END";
        let (t, cut) = read_tail(data.as_bytes(), 20);
        assert!(cut && t.ends_with("END") && t.len() <= 20 && !t.contains('\u{FFFD}'), "{t:?}");
        assert_eq!(read_tail(&b"short"[..], 20), ("short".into(), false));
    }
}
