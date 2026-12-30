//! mlcd ↔ sub-zero: proxy, event forwarding, enforcement notices, leases,
//! `ReleaseOwner`, process tagging, and idle reaping of Claude Code processes.
//!
//! sub-zero is played by a FAKE server (a tokio `UnixListener` speaking
//! `SzClientFrame`/`SzServerFrame` over `mlc_protocol::wire`) inside the temp
//! `MLC_HOME`; the real one is never contacted.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(20);

/// One MLC_HOME (and MLC_SUBZERO_SOCKET) per test binary, set before any daemon starts.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcsz").tempdir().unwrap().keep();
        let dir = dir.canonicalize().unwrap();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe {
            std::env::set_var("MLC_HOME", &dir);
            std::env::set_var("MLC_SUBZERO_SOCKET", dir.join("sz.sock"));
        }
        dir
    })
}

// ───────────────────────────── fake sub-zero ─────────────────────────────

struct FakeSz {
    socket: PathBuf,
    requests: Arc<Mutex<Vec<SzRequest>>>,
    events: broadcast::Sender<SzEvent>,
    task: JoinHandle<()>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl FakeSz {
    fn start(socket: PathBuf) -> FakeSz {
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("bind fake sub-zero");
        let requests: Arc<Mutex<Vec<SzRequest>>> = Arc::default();
        let (events, _) = broadcast::channel(256);
        let (reqs, evs) = (requests.clone(), events.clone());
        let conns: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let conns_a = conns.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                conns_a.lock().push(tokio::spawn(serve(stream, reqs.clone(), evs.clone())));
            }
        });
        FakeSz { socket, requests, events, task, conns }
    }

    fn requests(&self) -> Vec<SzRequest> { self.requests.lock().clone() }

    fn emit(&self, ev: SzEvent) { let _ = self.events.send(ev); }

    async fn wait_request(&self, what: &str, f: impl Fn(&SzRequest) -> bool) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !self.requests.lock().iter().any(&f) {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for sub-zero request {what}: {:?}", self.requests());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_subscribed(&self) { self.wait_request("Subscribe", |r| matches!(r, SzRequest::Subscribe)).await }
}

impl Drop for FakeSz {
    fn drop(&mut self) {
        self.task.abort();
        // Dropping the connections is what a dying sub-zero looks like to mlcd.
        for c in self.conns.lock().drain(..) {
            c.abort();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn serve(stream: tokio::net::UnixStream, reqs: Arc<Mutex<Vec<SzRequest>>>, evs: broadcast::Sender<SzEvent>) {
    let (mut rd, mut wr) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<SzServerFrame>();
    let writer = tokio::spawn(async move {
        while let Some(f) = out_rx.recv().await {
            if wire::write_frame(&mut wr, &f).await.is_err() {
                break;
            }
        }
    });
    let mut pump: Option<JoinHandle<()>> = None;
    while let Ok(Some(frame)) = wire::read_frame::<_, SzClientFrame>(&mut rd).await {
        reqs.lock().push(frame.request.clone());
        let result = match frame.request {
            SzRequest::Hello { .. } => Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fake".into(), build: None }),
            SzRequest::Subscribe => {
                let mut rx = evs.subscribe();
                let out = out_tx.clone();
                pump.get_or_insert_with(|| {
                    tokio::spawn(async move {
                        while let Ok(event) = rx.recv().await {
                            if out.send(SzServerFrame::Event { event }).is_err() {
                                break;
                            }
                        }
                    })
                });
                Ok(SzResponse::Ok)
            }
            SzRequest::Status => Ok(SzResponse::Status(SzStatus {
                version: "fake".into(),
                run: "run-1".into(),
                pid: std::process::id(),
                started_ms: 1,
                launchd: false,
                procs: 3,
                overdue: 0,
                unbounded: 1,
            })),
            SzRequest::Kill { .. } => Err(RpcError::not_found("no such process")),
            _ => Ok(SzResponse::Ok),
        };
        if out_tx.send(SzServerFrame::Response { id: frame.id, result }).is_err() {
            break;
        }
    }
    if let Some(p) = pump {
        p.abort();
    }
    writer.abort();
}

// ───────────────────────────── harness ─────────────────────────────

struct TestEnv {
    dir: PathBuf,
    project: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
        let project = dir.join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        Self { dir, project }
    }

    fn sz_socket(&self) -> PathBuf { self.dir.join("sz.sock") }

    fn config(&self) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg.subzero_socket = Some(self.sz_socket());
        cfg
    }

    async fn start(&self, cfg: DaemonConfig) -> (DaemonHandle, Client) {
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "sz-test").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }

    async fn category(&self, c: &Client) -> Category {
        let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: self.project.clone() }).await.unwrap()
        else {
            panic!()
        };
        cat
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spec(provider: ProviderId) -> AgentSpec {
    AgentSpec {
        name: "worker".into(),
        provider,
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    }
}

async fn spawn(c: &Client, cat: CategoryId, provider: ProviderId) -> AgentInfo {
    let Response::Agent(a) = c
        .call(Request::SpawnAgent { category: cat, spec: spec(provider), placement: AgentPlacement::NewChannel, initial_prompt: None })
        .await
        .unwrap()
    else {
        panic!()
    };
    a
}

async fn wait_for(rx: &mut broadcast::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(ev) if f(&ev) => return ev,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn system_texts(c: &Client, room: Room) -> Vec<String> {
    let Response::Messages(msgs) = c.call(Request::History { room, before: None, limit: 100 }).await.unwrap() else { panic!() };
    msgs.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect()
}

fn proc_key(pid: u32) -> ProcKey { ProcKey { pid, start_us: 42 } }

// ───────────────────────────── tests ─────────────────────────────

/// Without sub-zero the daemon runs normally and the proxy says so.
#[tokio::test]
async fn proxy_without_subzero_is_unavailable() {
    let env = TestEnv::new();
    let (d, c) = env.start(env.config()).await;
    let err = c.call(Request::Subzero { request: SzRequest::Status }).await.unwrap_err();
    assert!(err.to_string().contains("sub-zero is not connected"), "{err}");
    assert!(matches!(c.call(Request::ListCategories).await, Ok(Response::Categories(_))));
    d.shutdown().await;
}

/// The link finds sub-zero through `MLC_SUBZERO_SOCKET` (connecting after the
/// daemon started), proxies requests both ways and forwards events to
/// subscribed clients.
#[tokio::test]
async fn proxy_round_trip_and_event_forwarding() {
    let env = TestEnv::new();
    let mut cfg = env.config();
    cfg.subzero_socket = None; // → paths::subzero_socket() = $MLC_SUBZERO_SOCKET
    let (d, c) = env.start(cfg).await;
    // sub-zero shows up later: the daemon keeps retrying in the background.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sz = FakeSz::start(home().join("sz.sock"));
    sz.wait_subscribed().await;

    let r = c.call(Request::Subzero { request: SzRequest::Status }).await.unwrap();
    let Response::Subzero(SzResponse::Status(st)) = r else { panic!("{r:?}") };
    assert_eq!((st.run.as_str(), st.procs), ("run-1", 3));
    // sub-zero errors come back as they are.
    let err = c.call(Request::Subzero { request: SzRequest::Kill { key: proc_key(1) } }).await.unwrap_err();
    assert!(err.to_string().contains("no such process"), "{err}");
    assert!(sz.requests().iter().any(|r| matches!(r, SzRequest::Hello { client, .. } if client == "mlcd")));

    let mut events = c.events();
    let exited = SzEvent::ProcExited { key: proc_key(77), owner: ProcOwner::Cli, state: ProcState::Exited { code: Some(0), signal: None } };
    sz.emit(exited.clone());
    let ev = wait_for(&mut events, "Event::Subzero", |e| matches!(e, Event::Subzero(_))).await;
    assert_eq!(ev, Event::Subzero(exited));

    // sub-zero goes away: the proxy reports it, the daemon keeps working.
    drop(sz);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        match c.call(Request::Subzero { request: SzRequest::Status }).await {
            Err(e) if e.to_string().contains("not connected") => break,
            _ if tokio::time::Instant::now() > deadline => panic!("proxy still connected"),
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    d.shutdown().await;
}

/// Enforcement on an agent's process becomes one System message per process
/// and state in the agent's room; `StopAgent` releases the agent's processes.
#[tokio::test]
async fn enforcement_notices_and_release_on_stop() {
    let env = TestEnv::new();
    let sz = FakeSz::start(env.sz_socket());
    let (d, c) = env.start(env.config()).await;
    sz.wait_subscribed().await;
    let cat = env.category(&c).await;
    let agent = spawn(&c, cat.id, ProviderId::Custom("mock".into())).await;
    let mut events = c.events();

    let owner = ProcOwner::Agent(agent.id);
    let term = SzEvent::Enforced { key: proc_key(4242), owner: owner.clone(), action: EnforceAction::Term, reason: "memory over budget (3.1 GiB > 2 GiB)".into() };
    sz.emit(term.clone());
    sz.emit(term.clone()); // same process, same state: no second notice
    sz.emit(SzEvent::Enforced { key: proc_key(4242), owner: owner.clone(), action: EnforceAction::Kill, reason: "still running".into() });
    // Events about other owners never reach agent rooms.
    sz.emit(SzEvent::Enforced { key: proc_key(9), owner: ProcOwner::Cli, action: EnforceAction::Kill, reason: "x".into() });
    let info = ProcInfo {
        key: proc_key(5151),
        ppid: 1,
        pgid: 5151,
        owner: owner.clone(),
        argv: vec!["cargo".into(), "watch".into()],
        signature: "cargo watch".into(),
        started_ms: 1,
        lifetime: LifetimeKind::Unbounded,
        estimate: EstimateSource::Unknown,
        deadline_ms: None,
        mem_bytes: 1,
        cpu_cores: 0.0,
        state: ProcState::Running,
        tracked_via: TrackedVia::Tag,
    };
    sz.emit(SzEvent::NeedsAttention(info.clone()));
    sz.emit(SzEvent::NeedsAttention(info));

    let mut kills = 0;
    wait_for(&mut events, "the forwarded Kill events", |e| {
        if matches!(e, Event::Subzero(SzEvent::Enforced { action: EnforceAction::Kill, .. })) {
            kills += 1;
        }
        kills == 2
    })
    .await;
    let deadline = tokio::time::Instant::now() + WAIT;
    let texts = loop {
        let t = system_texts(&c, agent.room).await;
        if t.len() >= 3 || tokio::time::Instant::now() > deadline {
            break t;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // Let a (wrong) duplicate arrive before counting.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let texts_after = system_texts(&c, agent.room).await;
    assert_eq!(texts, texts_after, "no duplicate notices");
    assert_eq!(texts.len(), 3, "{texts:?}");
    assert!(texts[0].contains("SIGTERM") && texts[0].contains("4242") && texts[0].contains("memory over budget"), "{texts:?}");
    assert!(texts[1].contains("killed") && texts[1].contains("4242"), "{texts:?}");
    assert!(texts[2].contains("cargo watch") && texts[2].contains("needs attention"), "{texts:?}");

    c.call(Request::StopAgent { id: agent.id }).await.unwrap();
    sz.wait_request("ReleaseOwner", |r| matches!(r, SzRequest::ReleaseOwner { owner: ProcOwner::Agent(a) } if *a == agent.id)).await;
    d.shutdown().await;
}

/// Agent commands carry the sub-zero tag: owner = the agent, bounded, with a deadline.
#[tokio::test]
async fn agent_commands_are_tagged() {
    let env = TestEnv::new();
    let (d, c) = env.start(env.config()).await;
    let cat = env.category(&c).await;
    let agent = spawn(&c, cat.id, ProviderId::Custom("mock".into())).await;
    let before = now_ms();
    let r = c
        .call(Request::InvokeTool {
            agent: agent.id,
            name: "bash".into(),
            input: json!({"command": "echo \"$MLC_SZ|$MLC_SZ_LIFETIME|$MLC_SZ_DEADLINE_MS|$MLC_SZ_SIG\"", "timeout_secs": 30}),
        })
        .await
        .unwrap();
    let Response::ToolOutput(out) = r else { panic!("{r:?}") };
    let line = out.output.lines().find(|l| l.contains('|')).unwrap_or_else(|| panic!("{out:?}")).trim().to_string();
    let f: Vec<&str> = line.split('|').collect();
    assert_eq!(parse_tag_value(f[0]).map(|(_, o)| o), Some(ProcOwner::Agent(agent.id)), "{line}");
    assert_eq!(f[1], "bounded");
    let deadline: u64 = f[2].parse().unwrap_or_else(|_| panic!("{line}"));
    assert!(deadline > before && deadline <= now_ms() + 600_000, "{line}");
    assert_eq!(f[3], "echo");
    d.shutdown().await;
}

// ─────────────── Claude Code agents: leases and idle reaping ───────────────

/// Fake `claude`: records its pid and argv per start (in the working copy, the one place it can write everywhere), emits a
/// session id, answers turns; `HANG` keeps a turn open until interrupted.
fn fake_claude(dir: &Path) -> PathBuf {
    let script = format!(
        r#"#!/bin/sh
LOG="$PWD/.claude-log"
mkdir -p "$LOG"
echo $$ >> "$LOG/pids"
printf '%s\n' "$@" > "$LOG/args.$(grep -c . "$LOG/pids")"
SID=sess-777
prev=""
for a in "$@"; do
  if [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
echo "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\",\"tools\":[]}}"
while IFS= read -r line; do
  case "$line" in
    *'"control_request"'*)
      rid=$(printf '%s' "$line" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
      echo "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"$rid\"}}}}"
      echo '{{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["aborted"]}}'
      ;;
    *HANG*)
      echo '{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"working"}}}},"parent_tool_use_id":null}}'
      ;;
    *)
      echo '{{"type":"assistant","message":{{"id":"m1","content":[{{"type":"text","text":"done"}}]}},"parent_tool_use_id":null}}'
      echo "{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"session_id\":\"$SID\"}}"
      ;;
  esac
done
"#
    );
    let bin = dir.join("claude");
    std::fs::write(&bin, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn claude_pids(work: &Path) -> Vec<u32> {
    std::fs::read_to_string(work.join(".claude-log/pids")).unwrap_or_default().lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// The arguments of its start number `nth`, from one on.
fn claude_args(work: &Path, nth: usize) -> Vec<String> {
    std::fs::read_to_string(work.join(format!(".claude-log/args.{nth}"))).unwrap_or_default().lines().map(str::to_string).collect()
}

/// Does the `claude` that has the pid `pid` for itself still run in `work`? The sandbox of Linux has numbers of its own:
/// there any program that works in that folder counts.
fn alive(pid: u32, work: &Path) -> bool {
    if cfg!(target_os = "linux") {
        return std::fs::read_dir("/proc").unwrap().flatten().any(|e| std::fs::read_link(e.path().join("cwd")).is_ok_and(|d| d == work));
    }
    std::process::Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().is_ok_and(|o| {
        let stat = String::from_utf8_lossy(&o.stdout);
        o.status.success() && !stat.trim().is_empty() && !stat.trim().starts_with('Z')
    })
}

async fn wait_dead(pid: u32, work: &Path) -> bool {
    let deadline = tokio::time::Instant::now() + WAIT;
    while alive(pid, work) {
        if tokio::time::Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

async fn turn(c: &Client, events: &mut broadcast::Receiver<Event>, room: Room, text: &str) -> MessageStatus {
    c.call(Request::SendMessage { room, text: text.into() }).await.unwrap();
    let ev = wait_for(events, "the agent's reply", |e| matches!(e, Event::MessageFinished { room: r, .. } if *r == room)).await;
    let Event::MessageFinished { status, .. } = ev else { unreachable!() };
    status
}

/// A live agent's lease is renewed (at once, then periodically, idle too) and
/// the agent is released when stopped.
#[tokio::test]
async fn active_agents_renew_their_lease() {
    let env = TestEnv::new();
    let sz = FakeSz::start(env.sz_socket());
    let mut cfg = env.config();
    cfg.claude_binary = Some(fake_claude(&env.dir));
    cfg.lease_interval = Duration::from_millis(100);
    cfg.lease_ms = 5_000;
    let (d, c) = env.start(cfg).await;
    sz.wait_subscribed().await;
    let cat = env.category(&c).await;
    let agent = spawn(&c, cat.id, ProviderId::ClaudeCode).await;
    let mut events = c.events();

    c.call(Request::SendMessage { room: agent.room, text: "please HANG".into() }).await.unwrap();
    let renewals = |sz: &FakeSz| {
        sz.requests()
            .iter()
            .filter(|r| matches!(r, SzRequest::RenewLease { owner: ProcOwner::Agent(a), lease_ms: 5_000 } if *a == agent.id))
            .count()
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    while renewals(&sz) < 3 {
        assert!(tokio::time::Instant::now() < deadline, "lease not renewed: {:?}", sz.requests());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Cancel the hanging turn: the agent goes idle.
    let msg = wait_for(&mut events, "streaming reply", |e| matches!(e, Event::MessageCreated(m) if m.room == agent.room && m.author == Author::Agent(agent.id)))
        .await;
    let Event::MessageCreated(m) = msg else { unreachable!() };
    c.call(Request::CancelMessage { id: m.id }).await.unwrap();
    wait_for(&mut events, "cancelled turn", |e| matches!(e, Event::MessageFinished { room, .. } if *room == agent.room)).await;
    wait_for(&mut events, "idle agent", |e| matches!(e, Event::AgentUpserted(a) if a.id == agent.id && a.state == AgentState::Idle)).await;
    // Idle agents keep their backend process until the idle stop, so the
    // lease keeps being renewed (it lapses only if mlcd itself goes away).
    let n = renewals(&sz);
    let deadline = tokio::time::Instant::now() + WAIT;
    while renewals(&sz) < n + 2 {
        assert!(tokio::time::Instant::now() < deadline, "idle lease not renewed: {:?}", sz.requests());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let pids = claude_pids(&agent.workdir);
    assert!(pids.len() == 1 && alive(pids[0], &agent.workdir), "{pids:?}");
    c.call(Request::StopAgent { id: agent.id }).await.unwrap();
    sz.wait_request("ReleaseOwner", |r| matches!(r, SzRequest::ReleaseOwner { owner: ProcOwner::Agent(a) } if *a == agent.id)).await;
    assert!(wait_dead(pids[0], &agent.workdir).await, "claude {pids:?} outlived its agent");
    d.shutdown().await;
}

/// An idle Claude Code process is stopped after `idle_stop` (sub-zero is
/// asked to end what it left); the agent stays online, and the next message
/// starts a new process that resumes the same session.
#[tokio::test]
async fn idle_claude_is_stopped_and_resumed() {
    let env = TestEnv::new();
    let sz = FakeSz::start(env.sz_socket());
    let mut cfg = env.config();
    cfg.claude_binary = Some(fake_claude(&env.dir));
    cfg.agent_options.idle_stop = Some(Duration::from_millis(300));
    let (d, c) = env.start(cfg).await;
    sz.wait_subscribed().await;
    let cat = env.category(&c).await;
    let agent = spawn(&c, cat.id, ProviderId::ClaudeCode).await;
    let mut events = c.events();

    assert_eq!(turn(&c, &mut events, agent.room, "hello").await, MessageStatus::Complete);
    let pids = claude_pids(&agent.workdir);
    assert_eq!(pids.len(), 1, "{pids:?}");
    assert!(!claude_args(&agent.workdir, 1).contains(&"--resume".to_string()));
    assert!(wait_dead(pids[0], &agent.workdir).await, "idle claude {} was not stopped", pids[0]);
    sz.wait_request("ReleaseOwner after the idle stop", |r| matches!(r, SzRequest::ReleaseOwner { owner: ProcOwner::Agent(a) } if *a == agent.id))
        .await;
    // The agent itself stays (idle, online, not stopped), without a process.
    let Response::Agents(list) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert_eq!(list.iter().find(|a| a.id == agent.id).map(|a| a.state.clone()), Some(AgentState::Idle));
    let Response::AgentStatuses(st) = c.call(Request::AgentStatus { category: Some(cat.id) }).await.unwrap() else { panic!() };
    let row = st.iter().find(|r| r.agent.id == agent.id).unwrap();
    assert!(row.lifecycle == mlc_protocol::lifecycle::Lifecycle::OnlineIdle && !row.resident, "{row:?}");

    assert_eq!(turn(&c, &mut events, agent.room, "again").await, MessageStatus::Complete);
    let pids = claude_pids(&agent.workdir);
    assert_eq!(pids.len(), 2, "a new process for the next message: {pids:?}");
    let args = claude_args(&agent.workdir, 2);
    let resume = args.iter().position(|a| a == "--resume").and_then(|i| args.get(i + 1)).cloned();
    assert_eq!(resume.as_deref(), Some("sess-777"), "{args:?}");

    c.call(Request::StopAgent { id: agent.id }).await.unwrap();
    for pid in pids {
        assert!(wait_dead(pid, &agent.workdir).await, "claude {pid} outlived its agent");
    }
    d.shutdown().await;
}
