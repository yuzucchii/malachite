//! sub-zero end to end: an in-process `SubZero` (temp `MLC_HOME`, its own
//! socket) supervising real processes, driven through the real socket client.
//!
//! Processes are copies of this test binary in helper mode (see [`helper`]):
//! macOS hides the environment of Apple platform binaries, so only an
//! ad-hoc-signed binary shows its `MLC_SZ` tag. `/bin/sleep` and
//! `/usr/bin/tail` are used where the test needs a process found only through
//! ancestry or registration.
//!
//! Hygiene: every process a test starts runs ≤ 30 s by itself, lives in its own
//! process group, and is killed + reaped by a [`Guard`] at the end (also on
//! panic). Grandchildren are signalled only after an identity (pid + start
//! time) check. No test signals anything it did not start, touches the real
//! data dir or runs launchctl. Every sub-zero is shut down before its test returns.

use mlc_client::subzero::SzClient;
use mlc_protocol::subzero::*;
use mlc_protocol::{now_ms, ErrorCode};
use mlc_subzero::enforce::EnforceConfig;
use mlc_subzero::proc::system;
use mlc_subzero::{Config, SubZero, SubZeroHandle};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(15);

// ───────────────────────────── helper process ─────────────────────────────

/// Not a real test: the body of the helper processes (`SZ_E2E_ROLE` set).
// The setsid grandchild must outlive the helper (that is what is tested), so it is not waited on.
#[allow(clippy::zombie_processes)]
#[test]
fn helper() {
    let Ok(role) = std::env::var("SZ_E2E_ROLE") else { return };
    let nap = || std::thread::sleep(Duration::from_secs(30));
    match role.as_str() {
        "sleep" => nap(),
        "ignore_term" => {
            unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
            nap();
        }
        "hog" => {
            unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
            let mut v = vec![0u8; 96 << 20];
            for i in (0..v.len()).step_by(4096) {
                v[i] = 1;
            }
            std::hint::black_box(&v);
            nap();
        }
        "spawn_sleep_setsid" => {
            // A grandchild in its own session, whose env says nothing (macOS hides that of /bin/sleep, elsewhere it has
            // none): only ancestry can attribute it.
            let mut c = Command::new("/bin/sleep");
            c.arg("30").env_clear().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            unsafe {
                c.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            let child = c.spawn().expect("spawn grandchild");
            let pidfile = std::env::var("SZ_E2E_PIDFILE").expect("pidfile");
            std::fs::write(format!("{pidfile}.tmp"), child.id().to_string()).unwrap();
            std::fs::rename(format!("{pidfile}.tmp"), &pidfile).unwrap();
            nap();
        }
        other => panic!("unknown role {other}"),
    }
}

// ───────────────────────────── fixtures ─────────────────────────────

/// Kills and reaps everything a test started.
#[derive(Default)]
struct Guard {
    kids: Vec<Child>,
    /// Grandchildren (pid, start_us): killed only if the identity still matches.
    extra: Vec<(u32, u64)>,
}

impl Guard {
    fn spawn(&mut self, cmd: &mut Command) -> u32 {
        let c = cmd.spawn().expect("spawn");
        let pid = c.id();
        self.kids.push(c);
        pid
    }
    fn kid(&mut self, pid: u32) -> &mut Child { self.kids.iter_mut().find(|c| c.id() == pid).expect("our child") }
    /// Wait (≤ `WAIT`) for our child to exit; reaps it.
    fn wait_exit(&mut self, pid: u32) -> Option<ExitStatus> {
        let end = Instant::now() + WAIT;
        let c = self.kid(pid);
        while Instant::now() < end {
            if let Ok(Some(st)) = c.try_wait() {
                return Some(st);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
    fn running(&mut self, pid: u32) -> bool { matches!(self.kid(pid).try_wait(), Ok(None)) }
    fn track_grandchild(&mut self, pid: u32) -> u64 {
        let start = system::bsd_info(pid).expect("grandchild alive").start_us;
        self.extra.push((pid, start));
        start
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        for &(pid, start) in &self.extra {
            if system::bsd_info(pid).is_some_and(|b| b.start_us == start) {
                let _ = system::signal(pid, libc::SIGKILL);
            }
        }
        for c in &mut self.kids {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Is (pid, start) still a live, non-zombie process?
fn alive(pid: u32, start_us: u64) -> bool {
    system::bsd_info_ext(pid).is_some_and(|(b, zombie)| b.start_us == start_us && zombie.is_none())
}

fn wait_dead(pid: u32, start_us: u64) -> bool {
    let end = Instant::now() + WAIT;
    while Instant::now() < end {
        if !alive(pid, start_us) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

struct Sz {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    sz: Option<SubZeroHandle>,
    client: SzClient,
    events: broadcast::Receiver<SzEvent>,
    /// Unique owner for this test's processes.
    owner: ProcOwner,
}

impl Sz {
    async fn start(tune: impl FnOnce(&mut Config)) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let mut cfg = Config::for_tests(&home);
        cfg.scan_interval = Duration::from_millis(100);
        tune(&mut cfg);
        let sz = SubZero::start(cfg).await.expect("start sub-zero");
        let client = SzClient::connect(sz.socket_path(), "e2e").await.expect("connect");
        let events = client.events();
        client.call(SzRequest::Subscribe).await.expect("subscribe");
        let owner = ProcOwner::Other(format!("e2e-{}", ulid::Ulid::new()));
        Self { _tmp: tmp, home, sz: Some(sz), client, events, owner }
    }

    fn handle(&self) -> &SubZeroHandle { self.sz.as_ref().unwrap() }
    fn run(&self) -> String { self.handle().run_id().to_string() }

    /// A helper process with `MLC_HOME` = our home and the given extra env.
    fn helper(&self, role: &str, env: &[(String, String)]) -> Command { helper_cmd(&self.home, role, env) }

    /// Tag env for our owner, current run.
    fn tag(&self, lifetime: LifetimeKind, deadline: Option<u64>) -> Vec<(String, String)> {
        tag_env(&self.run(), &self.owner, lifetime, deadline, Some("e2e helper"))
    }

    async fn call(&self, req: SzRequest) -> SzResponse {
        tokio::time::timeout(Duration::from_secs(30), self.client.call(req.clone()))
            .await
            .unwrap_or_else(|_| panic!("{req:?} timed out"))
            .unwrap_or_else(|e| panic!("{req:?}: {e}"))
    }

    async fn procs(&self) -> Vec<ProcInfo> {
        match self.call(SzRequest::ListProcs { owner: None }).await {
            SzResponse::Procs(v) => v,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Poll ListProcs until a process with `pid` satisfies `f`.
    async fn wait_proc(&self, pid: u32, what: &str, f: impl Fn(&ProcInfo) -> bool) -> ProcInfo {
        let end = Instant::now() + WAIT;
        loop {
            let procs = self.procs().await;
            if let Some(p) = procs.iter().find(|p| p.key.pid == pid && f(p)) {
                return p.clone();
            }
            assert!(Instant::now() < end, "timed out waiting for pid {pid}: {what}; procs: {procs:#?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Next event matching `f` (others are skipped).
    async fn event(&mut self, what: &str, f: impl Fn(&SzEvent) -> bool) -> SzEvent {
        let end = tokio::time::Instant::now() + WAIT;
        loop {
            match tokio::time::timeout_at(end, self.events.recv()).await {
                Ok(Ok(ev)) if f(&ev) => return ev,
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(e)) => panic!("event stream ended while waiting for {what}: {e}"),
                Err(_) => panic!("timed out waiting for event: {what}"),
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
        // Panicking test: dropping the handle starts the shutdown sequence.
        self.sz.take();
    }
}

fn helper_cmd(home: &Path, role: &str, env: &[(String, String)]) -> Command {
    let mut c = Command::new(std::env::current_exe().expect("current exe"));
    c.args(["--exact", "helper", "--test-threads=1", "--nocapture", "-q"])
        .env("SZ_E2E_ROLE", role)
        .env("MLC_HOME", home)
        .env_remove(ENV_TAG)
        .env_remove(ENV_LIFETIME)
        .env_remove(ENV_DEADLINE)
        .env_remove(ENV_SIG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    c.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    c
}

fn wait_file(p: &Path) -> String {
    let end = Instant::now() + WAIT;
    loop {
        if let Ok(s) = std::fs::read_to_string(p) {
            return s;
        }
        assert!(Instant::now() < end, "timed out waiting for {}", p.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn is_proc(ev: &SzEvent, kind: &str, pid: u32) -> bool {
    match (kind, ev) {
        ("started", SzEvent::ProcStarted(p)) | ("attention", SzEvent::NeedsAttention(p)) | ("updated", SzEvent::ProcUpdated(p)) => {
            p.key.pid == pid
        }
        ("exited", SzEvent::ProcExited { key, .. }) | ("enforced", SzEvent::Enforced { key, .. }) => key.pid == pid,
        _ => false,
    }
}

// ───────────────────────────── tests ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tag_discovery_kill_and_socket() {
    let mut s = Sz::start(|_| {}).await;
    let mut g = Guard::default();

    // Socket: 0600, and a second sub-zero on the same socket is refused.
    let mode = std::fs::metadata(s.handle().socket_path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let err = SubZero::start(Config::for_tests(&s.home)).await.err().expect("second sub-zero must be refused");
    assert!(format!("{err:#}").contains("already running"), "{err:#}");

    match s.call(SzRequest::Status).await {
        SzResponse::Status(st) => {
            assert_eq!(st.run, s.run());
            assert_eq!(st.pid, std::process::id());
            assert!(!st.launchd);
        }
        other => panic!("{other:?}"),
    }

    let deadline = now_ms() + 600_000;
    let pid = g.spawn(&mut s.helper("sleep", &s.tag(LifetimeKind::Bounded, Some(deadline))));
    let ev = s.event("ProcStarted", |e| is_proc(e, "started", pid)).await;
    let SzEvent::ProcStarted(p) = ev else { unreachable!() };
    assert_eq!(p.owner, s.owner);
    assert_eq!(p.tracked_via, TrackedVia::Tag);
    assert_eq!(p.lifetime, LifetimeKind::Bounded);
    assert_eq!(p.deadline_ms, Some(deadline));
    assert_eq!(p.estimate, EstimateSource::Hint);
    assert_eq!(p.signature, "e2e helper");

    let listed = match s.call(SzRequest::ListProcs { owner: Some(s.owner.clone()) }).await {
        SzResponse::Procs(v) => v,
        other => panic!("{other:?}"),
    };
    assert_eq!(listed.iter().map(|p| p.key.pid).collect::<Vec<_>>(), vec![pid]);

    // Kill: graduated TERM (the helper dies of it).
    let key = p.key;
    match s.call(SzRequest::Kill { key }).await {
        SzResponse::Proc(p) => assert_eq!(p.state, ProcState::Terminating),
        other => panic!("{other:?}"),
    }
    let ev = s.event("Enforced Term", |e| is_proc(e, "enforced", pid)).await;
    assert!(matches!(ev, SzEvent::Enforced { action: EnforceAction::Term, .. }), "{ev:?}");
    let st = g.wait_exit(pid).expect("killed helper exits");
    assert_eq!(st.signal(), Some(libc::SIGTERM));
    let ev = s.event("ProcExited", |e| is_proc(e, "exited", pid)).await;
    assert!(matches!(ev, SzEvent::ProcExited { ref owner, .. } if *owner == s.owner), "{ev:?}");

    // Unknown process → NotFound.
    let err = s.client.call(SzRequest::Kill { key }).await.unwrap_err();
    assert!(matches!(err, mlc_client::ClientError::Rpc(ref e) if e.code == ErrorCode::NotFound), "{err:?}");

    s.shutdown().await;
    assert!(!s.home.join("subzero.sock").exists(), "socket removed on shutdown");
    assert!(s.home.join("subzero/state.json").is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setsid_grandchild_tracked_by_ancestry_after_reparenting() {
    let mut s = Sz::start(|_| {}).await;
    let mut g = Guard::default();
    let pidfile = s.home.join("grandchild.pid");
    let mut cmd = s.helper("spawn_sleep_setsid", &s.tag(LifetimeKind::Bounded, Some(now_ms() + 600_000)));
    cmd.env("SZ_E2E_PIDFILE", &pidfile);
    let parent = g.spawn(&mut cmd);
    let gc: u32 = wait_file(&pidfile).trim().parse().unwrap();
    let gc_start = g.track_grandchild(gc);

    let p = s.wait_proc(gc, "grandchild tracked", |_| true).await;
    assert_eq!(p.owner, s.owner);
    assert_eq!(p.tracked_via, TrackedVia::Ancestry);
    assert_eq!(p.key.start_us, gc_start);
    assert!(p.argv.first().is_some_and(|a| a.ends_with("sleep")), "{:?}", p.argv);

    // The intermediate dies; the grandchild is reparented to launchd and stays tracked.
    unsafe { libc::kill(parent as i32, libc::SIGKILL) };
    g.wait_exit(parent).expect("parent exits");
    s.event("parent exit", |e| is_proc(e, "exited", parent)).await;
    let p = s.wait_proc(gc, "reparented to launchd", |p| p.ppid == 1).await;
    assert_eq!(p.owner, s.owner);
    assert!(!matches!(p.state, ProcState::Exited { .. }));
    assert!(alive(gc, gc_start));

    s.shutdown().await;
    assert!(wait_dead(gc, gc_start), "shutdown terminated the reparented grandchild");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_owner_kills_the_whole_tree() {
    let mut s = Sz::start(|c| {
        c.enforce = EnforceConfig {
            deprioritized_grace: Duration::from_millis(300),
            term_grace: Duration::from_millis(500),
            release_grace: Duration::from_millis(500),
        }
    })
    .await;
    let mut g = Guard::default();
    let pidfile = s.home.join("gc.pid");
    let mut cmd = s.helper("spawn_sleep_setsid", &s.tag(LifetimeKind::Lease, None));
    cmd.env("SZ_E2E_PIDFILE", &pidfile);
    let parent = g.spawn(&mut cmd);
    let gc: u32 = wait_file(&pidfile).trim().parse().unwrap();
    let gc_start = g.track_grandchild(gc);
    let p = s.wait_proc(gc, "grandchild tracked", |_| true).await;
    assert_eq!(p.lifetime, LifetimeKind::Lease, "descendants inherit the lifetime");
    // Another owner's process must survive the release.
    let other = ProcOwner::Other(format!("e2e-other-{}", ulid::Ulid::new()));
    let bystander =
        g.spawn(&mut s.helper("sleep", &tag_env(&s.run(), &other, LifetimeKind::Bounded, Some(now_ms() + 600_000), None)));
    s.wait_proc(bystander, "bystander tracked", |_| true).await;
    s.wait_proc(parent, "parent tracked", |_| true).await;

    assert_eq!(s.call(SzRequest::ReleaseOwner { owner: s.owner.clone() }).await, SzResponse::Ok);
    let st = g.wait_exit(parent).expect("released parent exits");
    assert_eq!(st.signal(), Some(libc::SIGTERM));
    assert!(wait_dead(gc, gc_start), "released grandchild (own session) terminated");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(g.running(bystander), "another owner's process is untouched");
    let left = s.procs().await;
    assert!(!left.iter().any(|p| p.owner == s.owner), "nothing of the released owner left: {left:#?}");

    s.shutdown().await;
    assert!(g.wait_exit(bystander).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unbounded_needs_attention_and_is_never_killed() {
    let mut s = Sz::start(|_| {}).await;
    let mut g = Guard::default();
    let mut tail = Command::new("/usr/bin/tail");
    tail.args(["-f", "/dev/null"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    let pid = g.spawn(&mut tail);

    // /usr/bin/tail's env is invisible: register it, sub-zero estimates from argv.
    let reg = SzRequest::Register {
        pid,
        owner: s.owner.clone(),
        lifetime: LifetimeKind::Bounded,
        deadline_ms: None,
        signature: None,
    };
    let p = match s.call(reg).await {
        SzResponse::Proc(p) => p,
        other => panic!("{other:?}"),
    };
    assert_eq!(p.tracked_via, TrackedVia::Registered);
    assert_eq!(p.lifetime, LifetimeKind::Unbounded, "tail -f has no end: {p:?}");
    assert_eq!(p.deadline_ms, None);
    assert!(matches!(p.estimate, EstimateSource::Rule { ref pattern } if pattern == "builtin:follow"), "{:?}", p.estimate);

    let ev = s.event("NeedsAttention", |e| is_proc(e, "attention", pid)).await;
    let SzEvent::NeedsAttention(a) = ev else { unreachable!() };
    assert_eq!(a.lifetime, LifetimeKind::Unbounded);
    match s.call(SzRequest::Status).await {
        SzResponse::Status(st) => assert_eq!(st.unbounded, 1),
        other => panic!("{other:?}"),
    }

    // Never auto-closed.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(g.running(pid), "unbounded process must not be killed");

    // Acknowledge: not flagged again.
    s.call(SzRequest::Extend { key: p.key, by_ms: None }).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    while let Ok(ev) = s.events.try_recv() {
        assert!(!is_proc(&ev, "attention", pid), "flagged again after acknowledge");
    }
    assert!(g.running(pid));

    s.shutdown().await;
    assert!(g.wait_exit(pid).is_some(), "shutdown terminates even unbounded processes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bounded_past_grace_is_overdue_not_killed() {
    let mut s = Sz::start(|c| c.grace_factor = 2.0).await;
    let mut g = Guard::default();
    let pid = g.spawn(&mut s.helper("sleep", &s.tag(LifetimeKind::Bounded, Some(now_ms() + 700))));
    let started = s.event("started", |e| is_proc(e, "started", pid)).await;
    let SzEvent::ProcStarted(p) = started else { unreachable!() };
    assert_eq!(p.state, ProcState::Running);

    let ev = s.event("NeedsAttention (overdue)", |e| is_proc(e, "attention", pid)).await;
    let SzEvent::NeedsAttention(a) = ev else { unreachable!() };
    assert_eq!(a.state, ProcState::Overdue);
    let elapsed = now_ms().saturating_sub(a.started_ms);
    assert!(elapsed >= 1_300, "flagged after deadline × grace, not before ({elapsed} ms)");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(g.running(pid), "overdue processes are not killed");
    match s.call(SzRequest::Status).await {
        SzResponse::Status(st) => assert_eq!(st.overdue, 1),
        other => panic!("{other:?}"),
    }

    // Extend: back to running, deadline pushed out.
    let before = now_ms();
    match s.call(SzRequest::Extend { key: a.key, by_ms: Some(60_000) }).await {
        SzResponse::Proc(p) => {
            assert_eq!(p.state, ProcState::Running);
            assert!(p.deadline_ms.is_some_and(|d| d >= before + 60_000));
        }
        other => panic!("{other:?}"),
    }
    s.shutdown().await;
    assert!(g.wait_exit(pid).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lapsed_lease_is_overdue_until_renewed() {
    let mut s = Sz::start(|c| c.default_lease = Duration::from_millis(400)).await;
    let mut g = Guard::default();
    let pid = g.spawn(&mut s.helper("sleep", &s.tag(LifetimeKind::Lease, None)));
    let ev = s.event("lease lapsed", |e| is_proc(e, "attention", pid)).await;
    let SzEvent::NeedsAttention(a) = ev else { unreachable!() };
    assert_eq!(a.state, ProcState::Overdue);
    assert_eq!(a.lifetime, LifetimeKind::Lease);

    s.call(SzRequest::RenewLease { owner: s.owner.clone(), lease_ms: 60_000 }).await;
    s.wait_proc(pid, "running again after renewal", |p| p.state == ProcState::Running).await;
    assert!(g.running(pid));
    s.shutdown().await;
    assert!(g.wait_exit(pid).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_hog_is_deprioritized_then_terminated_then_killed() {
    let mut s = Sz::start(|c| {
        c.enforce = EnforceConfig {
            deprioritized_grace: Duration::from_millis(400),
            term_grace: Duration::from_millis(400),
            release_grace: Duration::from_millis(400),
        }
    })
    .await;
    let mut g = Guard::default();
    let pid = g.spawn(&mut s.helper("hog", &s.tag(LifetimeKind::Bounded, Some(now_ms() + 600_000))));
    let hog = s.wait_proc(pid, "hog uses its memory", |p| p.mem_bytes > 64 << 20).await;

    // Safety: the tiny budget below must only ever hit this test's processes.
    let procs = s.procs().await;
    assert!(procs.iter().all(|p| p.owner == s.owner), "foreign processes tracked: {procs:#?}");

    let ov = BudgetOverrides { mem_bytes: Some(16 << 20), ..Default::default() };
    match s.call(SzRequest::SetBudget { overrides: ov.clone() }).await {
        SzResponse::Budget(b) => assert_eq!(b.budget.mem_bytes, 16 << 20),
        other => panic!("{other:?}"),
    }
    assert!(std::fs::read_to_string(s.home.join("subzero/config.toml")).unwrap().contains("mem"), "overrides persisted");

    let mut actions = Vec::new();
    while actions.last() != Some(&EnforceAction::Kill) {
        let ev = s.event("enforcement step", |e| is_proc(e, "enforced", pid)).await;
        let SzEvent::Enforced { key, owner, action, reason } = ev else { unreachable!() };
        assert_eq!(key, hog.key);
        assert_eq!(owner, s.owner);
        assert!(reason.contains("memory"), "{reason}");
        actions.push(action);
    }
    assert_eq!(actions, vec![EnforceAction::Deprioritize, EnforceAction::Term, EnforceAction::Kill]);
    let st = g.wait_exit(pid).expect("hog killed");
    assert_eq!(st.signal(), Some(libc::SIGKILL), "the hog ignores SIGTERM, so SIGKILL ended it");
    s.event("hog exited", |e| is_proc(e, "exited", pid)).await;

    match s.call(SzRequest::Budget).await {
        SzResponse::Budget(b) => assert_eq!(b.budget.mem_bytes, 16 << 20),
        other => panic!("{other:?}"),
    }
    s.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_reaps_previous_run_only_of_this_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let other_tmp = tempfile::tempdir().unwrap();
    let other_home = other_tmp.path().canonicalize().unwrap();
    let mut g = Guard::default();
    let owner = ProcOwner::Other(format!("e2e-{}", ulid::Ulid::new()));
    let old = tag_env("old-run-01", &owner, LifetimeKind::Bounded, Some(now_ms() + 600_000), None);
    let orphan = g.spawn(&mut helper_cmd(&home, "sleep", &old));
    // Same old run, but another Malachite instance's data dir: never touched.
    let foreign = g.spawn(&mut helper_cmd(&other_home, "sleep", &old));
    // Give both processes time to exec (so their env is readable).
    std::thread::sleep(Duration::from_millis(300));

    let sz = SubZero::start(Config::for_tests(&home)).await.expect("start");
    let st = g.wait_exit(orphan).expect("orphan of the previous run reaped");
    assert_eq!(st.signal(), Some(libc::SIGTERM));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(g.running(foreign), "another instance's process must not be reaped");
    let procs = match sz.request(SzRequest::ListProcs { owner: None }).await.unwrap() {
        SzResponse::Procs(v) => v,
        other => panic!("{other:?}"),
    };
    assert!(!procs.iter().any(|p| p.key.pid == foreign), "foreign instance not even tracked");
    tokio::time::timeout(Duration::from_secs(30), sz.shutdown()).await.unwrap();
    assert!(g.running(foreign), "shutdown leaves other instances alone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_leaves_no_tagged_process_alive() {
    let mut s = Sz::start(|_| {}).await;
    let mut g = Guard::default();
    let tag = s.tag(LifetimeKind::Bounded, Some(now_ms() + 600_000));
    let a = g.spawn(&mut s.helper("sleep", &tag));
    let b = g.spawn(&mut s.helper("ignore_term", &tag));
    let pidfile = s.home.join("gc.pid");
    let mut cmd = s.helper("spawn_sleep_setsid", &tag);
    cmd.env("SZ_E2E_PIDFILE", &pidfile);
    let c = g.spawn(&mut cmd);
    let gc: u32 = wait_file(&pidfile).trim().parse().unwrap();
    let gc_start = g.track_grandchild(gc);
    let mut tail = Command::new("/usr/bin/tail");
    tail.args(["-f", "/dev/null"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    let t = g.spawn(&mut tail);
    s.call(SzRequest::Register { pid: t, owner: s.owner.clone(), lifetime: LifetimeKind::Bounded, deadline_ms: None, signature: None })
        .await;
    for pid in [a, b, c, gc, t] {
        s.wait_proc(pid, "tracked", |_| true).await;
    }

    // Shutdown over the socket, like `mlc subzero uninstall` would.
    assert_eq!(s.call(SzRequest::Shutdown).await, SzResponse::Ok);
    let sz = s.sz.take().unwrap();
    tokio::time::timeout(Duration::from_secs(30), sz.wait()).await.expect("shutdown completes");
    assert!(!s.home.join("subzero.sock").exists(), "socket removed");

    for pid in [a, b, c, t] {
        assert!(g.wait_exit(pid).is_some(), "pid {pid} ended by shutdown");
    }
    assert_eq!(g.kid(b).try_wait().unwrap().and_then(|s| s.signal()), Some(libc::SIGKILL), "TERM-ignoring helper killed");
    assert!(wait_dead(gc, gc_start), "grandchild in its own session ended");

    // Nothing carrying this test's tag is alive anywhere.
    let needle = format!("/{}", s.owner.tag());
    let left: Vec<u32> = system::list_pids()
        .into_iter()
        .filter(|&pid| system::bsd_info_ext(pid).is_some_and(|(_, z)| z.is_none()))
        .filter(|&pid| system::proc_args(pid).is_some_and(|a| a.env_get(ENV_TAG).is_some_and(|v| v.ends_with(&needle))))
        .collect();
    assert!(left.is_empty(), "tagged processes left after shutdown: {left:?}");

    // The client sees the connection close.
    tokio::time::timeout(Duration::from_secs(10), s.client.closed()).await.expect("client disconnected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemons_and_promotion_under_supervision() {
    let mut s = Sz::start(|c| c.run_daemons = true).await;
    let mut g = Guard::default();
    let daemons = s.home.join("daemons");
    std::fs::create_dir_all(&daemons).unwrap();
    std::fs::write(
        daemons.join("napper.bash"),
        "#!/usr/bin/env bash\n# mlc: description=\"e2e napper\" restart=on-failure\nsleep 25 &\nexec sleep 25\n",
    )
    .unwrap();

    match s.call(SzRequest::EnableDaemon { name: "napper".into() }).await {
        SzResponse::Daemon(d) => {
            assert!(d.enabled);
            assert_eq!(d.header.description.as_deref(), Some("e2e napper"));
        }
        other => panic!("{other:?}"),
    }
    let owner = ProcOwner::Daemon("napper".into());
    let ev = s
        .event("daemon leader started", |e| matches!(e, SzEvent::ProcStarted(p) if p.owner == owner && p.tracked_via == TrackedVia::Launched))
        .await;
    let SzEvent::ProcStarted(leader) = ev else { unreachable!() };
    assert_eq!(leader.lifetime, LifetimeKind::Daemon);
    assert_eq!(leader.pgid, leader.key.pid, "daemons lead their own process group");
    // The background `sleep` is attributed to the daemon: through ancestry where its tag is hidden (macOS).
    let bg = s
        .event("daemon background child", |e| matches!(e, SzEvent::ProcStarted(p) if p.owner == owner && p.key.pid != leader.key.pid))
        .await;
    let SzEvent::ProcStarted(bg) = bg else { unreachable!() };
    assert!(bg.tracked_via == TrackedVia::Ancestry || (cfg!(target_os = "linux") && bg.tracked_via == TrackedVia::Tag), "{bg:?}");
    match s.call(SzRequest::ListDaemons).await {
        SzResponse::Daemons(v) => {
            let d = v.iter().find(|d| d.name == "napper").expect("listed");
            assert_eq!(d.running, Some(leader.key));
        }
        other => panic!("{other:?}"),
    }
    // Daemons never need attention.
    tokio::time::sleep(Duration::from_millis(400)).await;
    while let Ok(ev) = s.events.try_recv() {
        assert!(!matches!(ev, SzEvent::NeedsAttention(ref p) if p.owner == owner), "{ev:?}");
    }

    // Disable stops the daemon and its background child.
    s.call(SzRequest::DisableDaemon { name: "napper".into() }).await;
    s.event("daemon leader exited", |e| is_proc(e, "exited", leader.key.pid)).await;
    assert!(wait_dead(bg.key.pid, bg.key.start_us), "background child of a disabled daemon ended");

    // Promote a running process to a (disabled) daemon script.
    let mut tail = Command::new("/usr/bin/tail");
    tail.args(["-f", "/dev/null"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    let t = g.spawn(&mut tail);
    let p = match s
        .call(SzRequest::Register { pid: t, owner: s.owner.clone(), lifetime: LifetimeKind::Bounded, deadline_ms: None, signature: None })
        .await
    {
        SzResponse::Proc(p) => p,
        other => panic!("{other:?}"),
    };
    match s.call(SzRequest::PromoteToDaemon { key: p.key, name: "tailer".into() }).await {
        SzResponse::Daemon(d) => {
            assert!(!d.enabled, "promoted daemons are not enabled");
            let script = std::fs::read_to_string(&d.path).unwrap();
            assert!(script.contains("exec /usr/bin/tail -f /dev/null"), "{script}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!daemons.join("enabled/tailer").exists());

    // This sub-zero does not own the UI.
    let err = s.client.call(SzRequest::LaunchUi { args: vec![] }).await.unwrap_err();
    assert!(matches!(err, mlc_client::ClientError::Rpc(ref e) if e.code == ErrorCode::Unavailable), "{err:?}");

    // Re-enable, then shutdown stops it again.
    s.call(SzRequest::EnableDaemon { name: "napper".into() }).await;
    let ev = s
        .event("daemon restarted", |e| matches!(e, SzEvent::ProcStarted(p) if p.owner == owner && p.tracked_via == TrackedVia::Launched))
        .await;
    let SzEvent::ProcStarted(leader2) = ev else { unreachable!() };
    s.shutdown().await;
    assert!(!alive(leader2.key.pid, leader2.key.start_us), "daemon stopped on shutdown");
    assert!(g.wait_exit(t).is_some());
}

/// Where no system service can start it, a person runs `subzero run`, and `mlc` works with that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sub_zero_started_by_hand_counts_on_linux() {
    let mut s = Sz::start(|_| {}).await;
    let (socket, service) = (s.home.join("subzero.sock"), s.home.join("no-such-service"));
    let ask = || mlc_client::subzero::require_at("e2e", Duration::from_secs(5), &socket, &service, false);
    assert_eq!(ask().await.is_ok(), cfg!(target_os = "linux"));
    s.shutdown().await;
    let asked = Instant::now();
    let e = ask().await.err().expect("nobody answers any more");
    assert!(matches!(e, mlc_client::subzero::SubzeroMissing::NotInstalled { .. }), "{e}");
    assert!(e.to_string().contains("mlc subzero install") && e.to_string().contains("no-such-service"), "{e}");
    assert!(asked.elapsed() < Duration::from_secs(4), "nothing will start it, so there is nothing to wait for");
}
