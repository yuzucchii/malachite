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
        self.client.schedule_add(NewSchedule { cron: cron.into(), command: command.into(), target, label: label.into() }).await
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
    std::fs::write(&file, "[[schedule]]\ncron = \"every day\"\ncommand = \"x\"\n").unwrap();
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
    assert!(m.contains("needs fixing") && m.contains("schedules.toml") && m.contains("5 fields"), "{m}");
    let (c, m) = code(s.add("* * * * *", "echo", ScheduleTarget::None, "x").await.unwrap_err());
    assert_eq!(c, ErrorCode::Unavailable);
    assert!(m.contains("fixed"), "{m}");
    assert!(std::fs::read_to_string(&file).unwrap().contains("every day"));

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
