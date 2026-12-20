//! Schedules end to end (docs/specs/agentic-ui.md Part 4): an in-process
//! `SubZero` on a temp `MLC_HOME`, driven through the real socket client, with
//! a hand-driven schedule clock (no real waits for cron times).
//!
//! Fired commands are real `/bin/bash -c` runs in the temp dir. Each runs a few
//! seconds at most by itself, and every sub-zero is shut down before its test
//! returns (which ends any run still going).

use mlc_client::ClientError;
use mlc_client::subzero::SzClient;
use mlc_protocol::cron::CivilTime;
use mlc_protocol::schedule::*;
use mlc_protocol::subzero::*;
use mlc_protocol::{ChannelId, ErrorCode};
use mlc_subzero::{Config, ManualClock, ScheduleClock, SubZero, SubZeroHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(15);

/// 2026-12-17 10:00:30 UTC (local time = UTC in these tests).
fn t0() -> u64 { CivilTime::new(2026, 12, 17, 10, 0).to_unix(0) as u64 * 1000 + 30_000 }

fn at(h: u32, m: u32) -> u64 { CivilTime::new(2026, 12, 17, h, m).to_unix(0) as u64 * 1000 }

struct Sz {
    sz: Option<SubZeroHandle>,
    client: SzClient,
    events: broadcast::Receiver<SzEvent>,
}

impl Sz {
    async fn start(home: &Path, clock: Arc<ManualClock>, tune: impl FnOnce(&mut Config)) -> Self {
        let mut cfg = Config::for_tests(home);
        cfg.schedule_clock = ScheduleClock::Manual(clock.clone());
        cfg.schedule_cwd = Some(home.to_path_buf());
        tune(&mut cfg);
        let sz = SubZero::start(cfg).await.expect("start sub-zero");
        let client = SzClient::connect(sz.socket_path(), "schedules-test").await.expect("connect");
        let events = client.events();
        client.call(SzRequest::Subscribe).await.expect("subscribe");
        Self { sz: Some(sz), client, events }
    }

    async fn add(&self, cron: &str, command: &str, target: ScheduleTarget, label: &str) -> Result<Schedule, ClientError> {
        self.client.schedule_add(NewSchedule { cron: cron.into(), command: command.into(), target, label: label.into(), once_at_ms: None, when_text: None }).await
    }

    async fn list(&self) -> Vec<Schedule> { self.client.schedule_list().await.expect("list") }

    /// Next `ScheduleFired` (other events skipped).
    async fn fired(&mut self) -> ScheduleRun {
        let end = tokio::time::Instant::now() + WAIT;
        loop {
            match tokio::time::timeout_at(end, self.events.recv()).await {
                Ok(Ok(SzEvent::ScheduleFired(r))) => return r,
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(e)) => panic!("event stream ended: {e}"),
                Err(_) => panic!("timed out waiting for a fired schedule"),
            }
        }
    }

    /// No `ScheduleFired` within `d`.
    async fn quiet_for(&mut self, d: Duration) {
        let end = tokio::time::Instant::now() + d;
        loop {
            match tokio::time::timeout_at(end, self.events.recv()).await {
                Ok(Ok(SzEvent::ScheduleFired(r))) => panic!("unexpected run: {r:?}"),
                Ok(_) => {}
                Err(_) => return,
            }
        }
    }

    async fn shutdown(&mut self) {
        if let Some(sz) = self.sz.take() {
            tokio::time::timeout(Duration::from_secs(30), sz.shutdown()).await.expect("shutdown timed out");
        }
    }
}

impl Drop for Sz {
    fn drop(&mut self) {
        self.sz.take();
    }
}

fn home() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().canonicalize().unwrap();
    (tmp, p)
}

fn code(e: ClientError) -> (ErrorCode, String) {
    match e {
        ClientError::Rpc(r) => (r.code, r.message),
        other => panic!("not an RPC error: {other}"),
    }
}

fn alive(pid: u32) -> bool {
    // A zombie of someone else's still answers; good enough for "ended" checks after a wait.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

async fn wait_dead(pid: u32) -> bool {
    let end = Instant::now() + WAIT;
    while Instant::now() < end {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_list_pause_resume_remove_and_persist() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;

    let a = s.add("*/5  * * * *", "echo hi", ScheduleTarget::None, " greet ").await.unwrap();
    assert_eq!((a.id, a.cron.as_str(), a.label.as_str(), a.enabled), (ScheduleId(1), "*/5 * * * *", "greet", true));
    assert_eq!(a.next_run_ms, Some(at(10, 5)));
    let ch = ChannelId::new();
    let b = s.add("0 9 * * mon-fri", "date", ScheduleTarget::Channel { channel: ch }, "clock").await.unwrap();
    assert_eq!(b.id, ScheduleId(2));

    // Malformed cron: a clear sentence, nothing stored.
    let (c, m) = code(s.add("* * * *", "echo", ScheduleTarget::None, "x").await.unwrap_err());
    assert_eq!(c, ErrorCode::BadRequest);
    assert!(m.contains("invalid schedule") && m.contains("needs 5 fields"), "{m}");
    let (_, m) = code(s.add("61 * * * *", "echo", ScheduleTarget::None, "x").await.unwrap_err());
    assert!(m.contains("minute: 61 is out of range 0–59"), "{m}");
    // Duplicate: same cron (after normalizing), command and target; the label doesn't matter.
    let (c, m) = code(s.add("*/5 * * * *", " echo hi ", ScheduleTarget::None, "other").await.unwrap_err());
    assert_eq!(c, ErrorCode::Conflict);
    assert!(m.contains("schedule 1"), "{m}");
    // Another target is not a duplicate.
    let d = s.add("*/5 * * * *", "echo hi", ScheduleTarget::Channel { channel: ch }, "copy").await.unwrap();
    assert_eq!(d.id, ScheduleId(3));
    assert_eq!(s.list().await.iter().map(|x| x.id.0).collect::<Vec<_>>(), [1, 2, 3]);

    let p = s.client.schedule_pause(ScheduleId(1)).await.unwrap();
    assert!(!p.enabled && p.next_run_ms.is_none());
    let r = s.client.schedule_resume(ScheduleId(1)).await.unwrap();
    assert!(r.enabled && r.next_run_ms == Some(at(10, 5)));
    s.client.schedule_remove(ScheduleId(3)).await.unwrap();
    let (c, _) = code(s.client.schedule_remove(ScheduleId(3)).await.unwrap_err());
    assert_eq!(c, ErrorCode::NotFound);
    let (c, _) = code(s.client.schedule_pause(ScheduleId(99)).await.unwrap_err());
    assert_eq!(c, ErrorCode::NotFound);
    s.client.schedule_pause(ScheduleId(2)).await.unwrap();

    // The store is one readable file.
    let text = std::fs::read_to_string(home.join("subzero/schedules.toml")).unwrap();
    assert!(text.starts_with("# Malachite schedules") && text.contains("command = \"echo hi\""), "{text}");
    assert!(!text.contains("copy"), "{text}");

    // Restart: everything is still there, ids are never reused.
    s.shutdown().await;
    let s = Sz::start(&home, clock.clone(), |_| {}).await;
    let l = s.list().await;
    assert_eq!(l.iter().map(|x| (x.id.0, x.enabled)).collect::<Vec<_>>(), [(1, true), (2, false)]);
    let e = s.add("0 0 * * *", "true", ScheduleTarget::None, "new").await.unwrap();
    assert_eq!(e.id, ScheduleId(4));
    drop(s);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fires_on_time_with_output_exit_code_and_duration() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let ch = ChannelId::new();
    let target = ScheduleTarget::Channel { channel: ch };
    let sch = s.add("* * * * *", "echo out; echo err >&2; pwd", target.clone(), "both").await.unwrap();
    s.quiet_for(Duration::from_millis(300)).await;

    clock.set(at(10, 1));
    let run = s.fired().await;
    assert_eq!((run.schedule, run.label.as_str(), &run.target), (sch.id, "both", &target));
    assert_eq!(run.stdout, format!("out\n{}\n", home.display()));
    assert_eq!(run.stderr, "err\n");
    assert_eq!(run.status.exit_code, Some(0));
    assert!(run.status.ok && !run.catch_up && run.status.error.is_none());
    assert!(run.status.duration_ms < 10_000);
    assert_eq!(run.started_ms, at(10, 1));
    assert!(run.render().contains("exit 0 in"), "{}", run.render());

    let l = s.list().await;
    assert_eq!(l[0].last_run_ms, Some(at(10, 1)));
    assert_eq!(l[0].last_status.as_ref().and_then(|x| x.exit_code), Some(0));
    assert_eq!(l[0].next_run_ms, Some(at(10, 2)));

    // Outbox: kept until acknowledged.
    let pending = s.client.schedule_undelivered().await.unwrap();
    assert_eq!(pending.iter().map(|r| r.seq).collect::<Vec<_>>(), [run.seq]);
    s.client.schedule_delivered(run.seq).await.unwrap();
    assert!(s.client.schedule_undelivered().await.unwrap().is_empty());

    // Nothing more until the next minute.
    s.quiet_for(Duration::from_millis(300)).await;
    clock.set(at(10, 2) + 5_000);
    let again = s.fired().await;
    assert!(again.seq > run.seq && !again.catch_up);
    s.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failing_command_reports_exit_code_and_keeps_the_schedule() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let sch = s.add("* * * * *", "echo boom >&2; exit 3", ScheduleTarget::None, "broken").await.unwrap();
    clock.set(at(10, 1));
    let run = s.fired().await;
    assert_eq!(run.status.exit_code, Some(3));
    assert!(!run.status.ok);
    assert_eq!(run.stderr, "boom\n");
    let text = run.render();
    assert!(text.contains("**broken** failed: exit 3 in"), "{text}");
    // Still there, still enabled, and it fires again.
    let l = s.list().await;
    assert_eq!(l.len(), 1);
    assert!(l[0].enabled && l[0].id == sch.id);
    assert_eq!(l[0].last_status.as_ref().map(|x| x.ok), Some(false));
    clock.set(at(10, 2));
    assert_eq!(s.fired().await.status.exit_code, Some(3));
    s.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missed_runs_catch_up_exactly_once() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let hourly = s.add("0 * * * *", "echo caught", ScheduleTarget::None, "hourly").await.unwrap();
    assert_eq!(hourly.next_run_ms, Some(at(11, 0)));
    let paused = s.add("*/10 * * * *", "echo paused", ScheduleTarget::None, "paused").await.unwrap();
    s.client.schedule_pause(paused.id).await.unwrap();
    s.shutdown().await;

    // Down from 10:00 to 15:30: 11, 12, 13, 14 and 15 o'clock were missed.
    clock.set(at(15, 30));
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let run = s.fired().await;
    assert_eq!(run.schedule, hourly.id);
    assert!(run.catch_up && run.status.ok, "{run:?}");
    assert_eq!(run.stdout, "caught\n");
    assert!(run.render().contains("catch-up run"));
    // Once, not five times; the paused one stays quiet.
    s.quiet_for(Duration::from_millis(800)).await;
    let l = s.list().await;
    let h = l.iter().find(|x| x.id == hourly.id).unwrap();
    assert_eq!(h.next_run_ms, Some(at(16, 0)));
    // Resuming doesn't make up for the pause either.
    let r = s.client.schedule_resume(paused.id).await.unwrap();
    assert_eq!(r.next_run_ms, Some(at(15, 40)));
    s.quiet_for(Duration::from_millis(300)).await;
    s.client.schedule_remove(paused.id).await.unwrap();
    // Back on time: an ordinary run.
    clock.set(at(16, 0));
    let next = s.fired().await;
    assert_eq!(next.schedule, hourly.id);
    assert!(!next.catch_up);
    s.shutdown().await;
    drop(s);

    // The run waits in the outbox across a restart until acknowledged.
    let s = Sz::start(&home, clock.clone(), |_| {}).await;
    let pending = s.client.schedule_undelivered().await.unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending[0].seq < pending[1].seq);
    drop(s);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_are_supervised_bounded_and_leave_nothing_behind() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |c| c.schedule_run_timeout = Duration::from_millis(1500)).await;

    // A command that outlives its deadline (and a child in its group).
    let slow = s.add("* * * * *", "sleep 20 & echo $!; sleep 20", ScheduleTarget::None, "slow").await.unwrap();
    clock.set(at(10, 1));
    // While it runs it is a supervised, tagged, bounded process of its own owner.
    let owner = schedule_owner(slow.id);
    let end = Instant::now() + WAIT;
    let procs = loop {
        let SzResponse::Procs(v) = s.client.call(SzRequest::ListProcs { owner: Some(owner.clone()) }).await.unwrap() else { panic!() };
        if !v.is_empty() {
            break v;
        }
        assert!(Instant::now() < end, "fired command never showed up as supervised");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(procs.iter().any(|p| p.lifetime == LifetimeKind::Bounded && p.deadline_ms.is_some()), "{procs:#?}");
    let run = s.fired().await;
    assert_eq!(run.status.signal, Some(libc::SIGTERM));
    assert_eq!(run.status.exit_code, None);
    assert!(!run.status.ok);
    assert!(run.status.error.as_deref().is_some_and(|e| e.contains("timed out after 1 s")), "{:?}", run.status);
    let bg: u32 = run.stdout.trim().parse().expect("background pid");
    assert!(wait_dead(bg).await, "background child of a timed-out run survived");
    assert!(run.render().contains("killed by signal 15"), "{}", run.render());
    s.client.schedule_remove(slow.id).await.unwrap();

    // A command that exits but leaves a background process in its group.
    s.add("* * * * *", "sleep 30 >/dev/null 2>&1 & echo $!", ScheduleTarget::None, "leaver").await.unwrap();
    clock.set(at(10, 2));
    let run = s.fired().await;
    assert!(run.status.ok, "{run:?}");
    let bg: u32 = run.stdout.trim().parse().expect("background pid");
    assert!(wait_dead(bg).await, "a finished run left a process behind");
    s.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_output_keeps_the_tail() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    s.add("* * * * *", "seq 1 20000", ScheduleTarget::None, "loud").await.unwrap();
    clock.set(at(10, 1));
    let run = s.fired().await;
    assert!(run.stdout_truncated && !run.stderr_truncated);
    assert!(run.stdout.len() <= OUTPUT_LIMIT_BYTES);
    assert!(run.stdout.ends_with("19999\n20000\n"));
    assert!(run.render().contains("earlier output not shown"));
    s.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hand_edits_are_picked_up_and_a_broken_file_is_never_overwritten() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    s.add("0 0 * * *", "true", ScheduleTarget::None, "nightly").await.unwrap();
    let file = home.join("subzero/schedules.toml");

    // Broken edit: changes are refused and the file is left as it is.
    std::fs::write(&file, "[[schedule]]\ncron = \"now and then\"\ncommand = \"x\"\n").unwrap();
    let end = Instant::now() + WAIT;
    let m = loop {
        match s.client.schedule_list().await {
            Err(e) => break code(e).1,
            Ok(_) => {
                assert!(Instant::now() < end, "the broken file was never noticed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    };
    assert!(m.contains("needs fixing") && m.contains("schedules.toml") && m.contains("I couldn't read 'now and then'"), "{m}");
    let (c, m) = code(s.add("* * * * *", "echo", ScheduleTarget::None, "x").await.unwrap_err());
    assert_eq!(c, ErrorCode::Unavailable);
    assert!(m.contains("fixed"), "{m}");
    assert!(std::fs::read_to_string(&file).unwrap().contains("now and then"));

    // A fixed file (hand-written, no id) is taken as is and fires.
    std::fs::write(&file, "[[schedule]]\ncron = \"* * * * *\"\ncommand = \"echo by hand\"\n").unwrap();
    let end = Instant::now() + WAIT;
    let l = loop {
        if let Ok(l) = s.client.schedule_list().await
            && l.iter().any(|x| x.command == "echo by hand")
        {
            break l;
        }
        assert!(Instant::now() < end, "the fixed file was never loaded");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(l.len(), 1);
    assert!(l[0].id.0 >= 2, "ids are not reused: {:?}", l[0].id);
    clock.set(at(10, 1));
    let run = s.fired().await;
    assert_eq!(run.stdout, "by hand\n");
    s.shutdown().await;
}

fn utc(y: i32, mo: u32, d: u32, h: u32, m: u32) -> u64 { CivilTime::new(y, mo, d, h, m).to_unix(0) as u64 * 1000 }

/// America/New_York around the 2026 fall-back and the 2027 spring-forward.
fn new_york(now: u64) -> Arc<ManualClock> {
    let c = ManualClock::new(now, -5 * 3600);
    c.set_offset_from(utc(2026, 3, 8, 7, 0), -4 * 3600);
    c.set_offset_from(utc(2026, 11, 1, 6, 0), -5 * 3600);
    c.set_offset_from(utc(2027, 3, 14, 7, 0), -4 * 3600);
    c
}

/// List until `pred` holds (edits are picked up asynchronously).
async fn list_until(s: &Sz, what: &str, pred: impl Fn(&[Schedule]) -> bool) -> Vec<Schedule> {
    let end = Instant::now() + WAIT;
    loop {
        if let Ok(l) = s.client.schedule_list().await
            && pred(&l)
        {
            return l;
        }
        assert!(Instant::now() < end, "never: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Spring forward: jobs due in (or just before) the skipped hour fire once,
/// not on every tick until the hour is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spring_forward_fires_once_not_in_a_loop() {
    let (_tmp, home) = home();
    let clock = new_york(utc(2027, 3, 14, 5, 59) + 30_000); // 00:59:30 EST
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let hourly = s.add("0 * * * *", "echo hourly", ScheduleTarget::None, "hourly").await.unwrap();
    let fixed = s.add("30 2 * * *", "echo two-thirty", ScheduleTarget::None, "two-thirty").await.unwrap();
    assert_eq!(hourly.next_run_ms, Some(utc(2027, 3, 14, 6, 0)));
    assert_eq!(fixed.next_run_ms, Some(utc(2027, 3, 14, 7, 0)), "02:30 doesn't exist today: at the change");

    clock.set(utc(2027, 3, 14, 6, 0)); // 01:00 EST
    assert_eq!(s.fired().await.schedule, hourly.id);
    // The rest of the hour before the change: quiet (this used to re-fire every tick).
    for m in [0, 30, 59] {
        clock.set(utc(2027, 3, 14, 6, m) + 20_000);
        s.quiet_for(Duration::from_millis(300)).await;
    }
    // 03:00 EDT: the hourly run and the skipped 02:30, once each.
    clock.set(utc(2027, 3, 14, 7, 0));
    let mut got = vec![s.fired().await.schedule, s.fired().await.schedule];
    got.sort();
    assert_eq!(got, [hourly.id, fixed.id]);
    s.quiet_for(Duration::from_millis(500)).await;
    let l = s.list().await;
    assert_eq!(l.iter().find(|x| x.id == hourly.id).unwrap().next_run_ms, Some(utc(2027, 3, 14, 8, 0)));
    assert_eq!(l.iter().find(|x| x.id == fixed.id).unwrap().next_run_ms, Some(utc(2027, 3, 15, 6, 30)));
    s.shutdown().await;
}

/// Fall back: a fixed time in the repeated hour runs once, even though the
/// offset change makes sub-zero compute every next time again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fall_back_runs_a_fixed_time_once() {
    let (_tmp, home) = home();
    let clock = new_york(utc(2026, 11, 1, 5, 29) + 30_000); // 01:29:30 EDT
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let job = s.add("30 1 * * *", "echo once", ScheduleTarget::None, "once").await.unwrap();
    assert_eq!(job.next_run_ms, Some(utc(2026, 11, 1, 5, 30)));
    clock.set(utc(2026, 11, 1, 5, 30));
    assert_eq!(s.fired().await.schedule, job.id);
    // 01:00 EST (the offset changes), then 01:30 EST again.
    for (h, m) in [(6, 0), (6, 30), (6, 45)] {
        clock.set(utc(2026, 11, 1, h, m) + 10_000);
        s.quiet_for(Duration::from_millis(300)).await;
    }
    assert_eq!(s.list().await[0].next_run_ms, Some(utc(2026, 11, 2, 6, 30)));
    s.shutdown().await;
}

/// A hand edit made just before sub-zero writes the file is not lost, and
/// comments people write survive sub-zero's own writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hand_edits_survive_writes_and_keep_their_comments() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let first = s.add("* * * * *", "echo first", ScheduleTarget::None, "first").await.unwrap();
    let file = home.join("subzero/schedules.toml");

    // Append by hand, and change the schedules right away (no time to notice the edit first).
    let mut text = std::fs::read_to_string(&file).unwrap();
    text.push_str("\n# my note: added by hand\n[[schedule]]\ncron = \"0 0 * * *\"   # at midnight\ncommand = \"echo hand\"\n");
    std::fs::write(&file, &text).unwrap();
    let second = s.add("0 1 * * *", "echo second", ScheduleTarget::None, "second").await.unwrap();
    let l = s.list().await;
    let hand = l.iter().find(|x| x.command == "echo hand").expect("the hand-added schedule survived the add");
    assert_eq!(l.len(), 3);
    let on_disk = std::fs::read_to_string(&file).unwrap();
    for kept in ["# my note: added by hand", "# at midnight", "echo hand", "echo second"] {
        assert!(on_disk.contains(kept), "lost {kept:?}:\n{on_disk}");
    }
    assert!(has_line(&on_disk, &format!("id = {}", hand.id)), "{on_disk}");

    // The same for every kind of write: remove, pause, and a run being recorded.
    std::fs::write(&file, std::fs::read_to_string(&file).unwrap() + "\n# another note\n").unwrap();
    s.client.schedule_pause(second.id).await.unwrap();
    clock.set(at(10, 1));
    let run = s.fired().await;
    assert_eq!(run.schedule, first.id);
    let l = list_until(&s, "the run recorded", |l| l.iter().any(|x| x.id == first.id && x.last_run_ms.is_some())).await;
    assert_eq!(l.len(), 3);
    let on_disk = std::fs::read_to_string(&file).unwrap();
    for kept in ["# my note: added by hand", "# at midnight", "# another note", &format!("last_run_ms = {}", at(10, 1))] {
        assert!(on_disk.contains(kept), "lost {kept:?}:\n{on_disk}");
    }
    s.shutdown().await;
}

/// An entry written without an id gets one number, written into the file,
/// and keeps it across later edits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ids_given_to_hand_written_entries_stay() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let s = Sz::start(&home, clock.clone(), |_| {}).await;
    s.add("0 0 * * *", "true", ScheduleTarget::None, "nightly").await.unwrap();
    let file = home.join("subzero/schedules.toml");
    std::fs::write(&file, std::fs::read_to_string(&file).unwrap() + "\n[[schedule]]\ncron = \"0 3 * * *\"\ncommand = \"echo by hand\"\n").unwrap();
    let l = list_until(&s, "the hand entry loaded", |l| l.iter().any(|x| x.command == "echo by hand")).await;
    let id = l.iter().find(|x| x.command == "echo by hand").unwrap().id;
    assert!(has_line(&std::fs::read_to_string(&file).unwrap(), &format!("id = {id}")), "the id is written into the file");
    // Touch the file twice more (each edit is re-read): same number every time.
    for note in ["# one", "# two"] {
        std::fs::write(&file, std::fs::read_to_string(&file).unwrap() + note + "\n").unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let l = s.list().await;
        assert_eq!(l.len(), 2);
        assert_eq!(l.iter().find(|x| x.command == "echo by hand").unwrap().id, id, "renumbered after {note}");
    }
    s.client.schedule_remove(id).await.expect("the number people saw still works");
    drop(s);
}

/// Fixing a broken file doesn't bring back the stale run state in it, so
/// nothing runs again as a "catch-up".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixing_a_broken_file_does_not_rerun() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let hourly = s.add("0 * * * *", "echo hourly", ScheduleTarget::None, "hourly").await.unwrap();
    let file = home.join("subzero/schedules.toml");
    let good = std::fs::read_to_string(&file).unwrap();
    assert!(good.contains(&format!("next_run_ms = {}", at(11, 0))));

    std::fs::write(&file, "this is not toml [").unwrap();
    list_until_broken(&s).await;
    // Runs from memory while the file is broken.
    clock.set(at(11, 0));
    let run = s.fired().await;
    assert!(!run.catch_up);
    // Fixed (with the stale times from before) at 11:10.
    clock.set(at(11, 10));
    std::fs::write(&file, &good).unwrap();
    let l = list_until(&s, "the fixed file loaded", |_| true).await;
    s.quiet_for(Duration::from_millis(800)).await;
    let h = l.iter().find(|x| x.id == hourly.id).unwrap();
    assert_eq!(h.last_run_ms, Some(at(11, 0)));
    assert_eq!(h.next_run_ms, Some(at(12, 0)));
    let on_disk = std::fs::read_to_string(&file).unwrap();
    assert!(on_disk.contains(&format!("next_run_ms = {}", at(12, 0))), "{on_disk}");
    s.shutdown().await;
}

fn has_line(text: &str, line: &str) -> bool { text.lines().any(|l| l.trim() == line) }

async fn list_until_broken(s: &Sz) {
    let end = Instant::now() + WAIT;
    while s.client.schedule_list().await.is_ok() {
        assert!(Instant::now() < end, "the broken file was never noticed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Runs are published in `seq` order (mlcd acknowledges cumulatively).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fired_runs_are_published_in_seq_order() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    for i in 0..12 {
        s.add("* * * * *", &format!("true {i}"), ScheduleTarget::None, &format!("n{i}")).await.unwrap();
    }
    clock.set(at(10, 1));
    let mut seqs = Vec::new();
    for _ in 0..12 {
        seqs.push(s.fired().await.seq);
    }
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    s.shutdown().await;
}

/// Same times spelled differently are duplicates too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicates_are_found_by_times_not_text() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let s = Sz::start(&home, clock.clone(), |_| {}).await;
    s.add("0 9 * * 1-5", "echo hi", ScheduleTarget::None, "a").await.unwrap();
    let (c, _) = code(s.add("0 9 * * mon-fri", "echo hi", ScheduleTarget::None, "b").await.unwrap_err());
    assert_eq!(c, ErrorCode::Conflict);
    s.add("* * * * *", "date", ScheduleTarget::None, "c").await.unwrap();
    let (c, _) = code(s.add("*/1 * * * *", "date", ScheduleTarget::None, "d").await.unwrap_err());
    assert_eq!(c, ErrorCode::Conflict);
    drop(s);
}

/// No-index guard (spec TESTS): the schedule path acts on the store file
/// alone. It doesn't walk, scan or index files, and sub-zero has no index or
/// embedding dependency.
#[test]
fn schedule_path_does_no_file_prescan() {
    let src = include_str!("../src/schedules.rs");
    let code: String = src.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
    for banned in ["read_dir", "walkdir", "WalkDir", "mlc_index", "embedding", "glob("] {
        assert!(!code.contains(banned), "schedules.rs uses `{banned}`");
    }
    let manifest = include_str!("../Cargo.toml");
    for dep in ["mlc-index", "mlc-memory", "walkdir", "ignore"] {
        assert!(!manifest.contains(&format!("\n{dep}")), "sub-zero depends on {dep}");
    }
}

// ───────────────────── English and one-time schedules (autonomy.md §1.6) ─────────────────────

/// A store written before English times existed loads as it is: nothing is rewritten, comments stay, and a later
/// write keeps them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_store_loads_unchanged_and_keeps_its_comments() {
    let (_tmp, home) = home();
    let file = home.join("subzero/schedules.toml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let old = format!(
        "# my schedules\nnext_id = 2\n\n# the nightly build\n[[schedule]]\nid = 1\ncron = \"0 2 * * *\"   # at two\ncommand = \"make nightly\"\nlabel = \"nightly\"\nenabled = true\ncreated_ms = {}\nnext_run_ms = {}\n",
        t0() - 86_400_000,
        at(2, 0) + 86_400_000,
    );
    std::fs::write(&file, &old).unwrap();
    let clock = ManualClock::new(t0(), 0);
    let s = Sz::start(&home, clock.clone(), |_| {}).await;
    let l = s.list().await;
    assert_eq!(l.len(), 1);
    assert_eq!((l[0].cron.as_str(), l[0].when_text.as_deref(), l[0].once_at_ms), ("0 2 * * *", None, None));
    assert_eq!(l[0].describe(t0()), "every day at 2:00 am");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), old, "nothing rewrites an old entry");
    // A write for another schedule keeps the old one as it was written.
    s.add("every hour", "uptime", ScheduleTarget::None, "up").await.unwrap();
    let on_disk = std::fs::read_to_string(&file).unwrap();
    for kept in ["# my schedules", "# the nightly build", "cron = \"0 2 * * *\"   # at two", "command = \"make nightly\""] {
        assert!(on_disk.contains(kept), "lost {kept:?}:\n{on_disk}");
    }
    drop(s);
}

/// English goes in (through `ScheduleAdd` or written in the file), the five fields are stored, what was typed is
/// kept beside them, and all of it survives a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn english_round_trips_through_the_file() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let s = Sz::start(&home, clock.clone(), |_| {}).await;
    let a = s.add("every weekday at 9:30", "echo standup", ScheduleTarget::None, "standup").await.unwrap();
    assert_eq!((a.cron.as_str(), a.when_text.as_deref(), a.once_at_ms), ("30 9 * * 1-5", Some("every weekday at 9:30"), None));
    // 2026-12-17 is a Thursday: next is Friday 9:30.
    assert_eq!(a.next_run_ms, Some(at(9, 30) + 86_400_000));
    let (_, m) = code(s.add("every 90 minutes", "x", ScheduleTarget::None, "x").await.unwrap_err());
    assert!(m.contains("invalid schedule") && m.contains("every 1–30 min that divides an hour"), "{m}");
    let (_, m) = code(s.add("whenever", "x", ScheduleTarget::None, "x").await.unwrap_err());
    assert!(m.contains("I couldn't read 'whenever'"), "{m}");

    let file = home.join("subzero/schedules.toml");
    let on_disk = std::fs::read_to_string(&file).unwrap();
    assert!(has_line(&on_disk, "cron = \"30 9 * * 1-5\"") && has_line(&on_disk, "when_text = \"every weekday at 9:30\""), "{on_disk}");

    // Written in English by hand: read, turned into the five fields in place, the comment kept.
    std::fs::write(&file, on_disk + "\n[[schedule]]\ncron = \"every day at 6pm\"   # evening\ncommand = \"echo evening\"\n").unwrap();
    let l = list_until(&s, "the English entry loaded", |l| l.iter().any(|x| x.command == "echo evening")).await;
    let ev = l.iter().find(|x| x.command == "echo evening").unwrap();
    assert_eq!((ev.cron.as_str(), ev.when_text.as_deref(), ev.next_run_ms), ("0 18 * * *", Some("every day at 6pm"), Some(at(18, 0))));
    let on_disk = std::fs::read_to_string(&file).unwrap();
    assert!(on_disk.contains("cron = \"0 18 * * *\"   # evening"), "{on_disk}");
    assert!(has_line(&on_disk, "when_text = \"every day at 6pm\""), "{on_disk}");

    let mut s = s;
    s.shutdown().await;
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let again = s.list().await;
    assert_eq!(again, l, "the same after a restart");
    s.shutdown().await;
}

/// A one-time schedule runs once at its instant, says so in its post, and is removed once mlcd has the run. One
/// missed while the Mac slept runs at wake-up, marked catch-up. A time already passed is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_one_shot_fires_once_and_is_removed() {
    let (_tmp, home) = home();
    let clock = ManualClock::new(t0(), 0);
    let mut s = Sz::start(&home, clock.clone(), |_| {}).await;
    let one = s.add("in 10 minutes", "echo once", ScheduleTarget::None, "once").await.unwrap();
    assert_eq!(one.once_at_ms, Some(t0() + 600_000));
    assert_eq!(one.cron, "10 10 17 12 *", "the yearly cron, for an older sub-zero");
    assert_eq!(one.next_run_ms, one.once_at_ms);
    let late = s.add("in 20 minutes", "echo late", ScheduleTarget::None, "late").await.unwrap();
    let passed = NewSchedule {
        cron: "0 9 17 12 *".into(),
        command: "echo past".into(),
        target: ScheduleTarget::None,
        label: "past".into(),
        once_at_ms: Some(at(9, 0)),
        when_text: None,
    };
    let (c, m) = code(s.client.schedule_add(passed).await.unwrap_err());
    assert_eq!(c, ErrorCode::BadRequest);
    assert!(m.contains("That time has passed"), "{m}");

    clock.set(at(10, 10));
    s.quiet_for(Duration::from_millis(300)).await;
    clock.set(at(10, 10) + 40_000);
    let run = s.fired().await;
    assert_eq!(run.schedule, one.id);
    assert!(run.once && !run.catch_up, "{run:?}");
    assert!(run.render().ends_with(ONCE_REMOVED_NOTE), "{}", run.render());
    // Ran: still listed (the run waits for mlcd), never runs again.
    let l = list_until(&s, "the run recorded", |l| l.iter().any(|x| x.id == one.id && x.last_status.is_some())).await;
    assert_eq!(l.iter().find(|x| x.id == one.id).unwrap().next_run_ms, None);
    clock.set(at(10, 15));
    s.quiet_for(Duration::from_millis(300)).await;

    // Delivered: removed, from the list and from the file.
    s.client.schedule_delivered(run.seq).await.unwrap();
    let l = s.list().await;
    assert_eq!(l.iter().map(|x| x.id).collect::<Vec<_>>(), [late.id]);
    assert!(!std::fs::read_to_string(home.join("subzero/schedules.toml")).unwrap().contains("echo once"));

    // Asleep past its time: runs once at wake-up, as a catch-up.
    clock.set(at(11, 0));
    let run = s.fired().await;
    assert_eq!(run.schedule, late.id);
    assert!(run.once && run.catch_up, "{run:?}");
    clock.set(at(11, 5));
    s.quiet_for(Duration::from_millis(300)).await;
    s.client.schedule_delivered(run.seq).await.unwrap();
    assert!(s.list().await.is_empty());
    s.shutdown().await;
}
