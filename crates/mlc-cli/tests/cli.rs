//! End-to-end tests: the real `mlc` binary against a fake `mlcd` and a fake
//! sub-zero, both speaking `mlc_protocol::wire` on temp Unix sockets.
//!
//! Every `mlc` runs with `MLC_HOME` and `HOME` pointed at the test's temp dir,
//! `MLC_SUBZERO=inproc` (the only test escape hatch; it is honoured only with
//! `MLC_HOME`) and `MLC_SUBZERO_SOCKET` at the fake sub-zero. Each child has a
//! timeout and is killed on drop.

use mlc_protocol::subzero::*;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

/// Max run time of one `mlc` child.
const MLC_TIMEOUT: Duration = Duration::from_secs(60);

struct World {
    cat: Category,
    general: Channel,
    tasks: Channel,
    thread: ForumThread,
    agent: AgentInfo,
    history: Vec<Message>,
    perm: std::sync::Mutex<Option<PermissionRequest>>,
}

fn world() -> World {
    let cat = Category {
        id: CategoryId::new(),
        name: "demo".into(),
        root: PathBuf::from("/tmp/demo"),
        position: 0,
        created_ms: now_ms(),
    };
    let general = Channel {
        id: ChannelId::new(),
        category: cat.id,
        name: "general".into(),
        kind: ChannelKind::Text,
        topic: None,
        position: 0,
        created_ms: now_ms(),
    };
    let tasks = Channel {
        id: ChannelId::new(),
        category: cat.id,
        name: "tasks".into(),
        kind: ChannelKind::Forum,
        topic: None,
        position: 1,
        created_ms: now_ms(),
    };
    let thread = ForumThread {
        id: ThreadId::new(),
        channel: tasks.id,
        category: cat.id,
        title: "fix bug".into(),
        tags: vec![],
        created_ms: now_ms(),
        updated_ms: now_ms(),
    };
    let agent = AgentInfo {
        id: AgentId::new(),
        category: cat.id,
        room: Room::channel(general.id),
        spec: AgentSpec {
            name: "coder".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "echo".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
        },
        state: AgentState::Idle,
        branch: "agent/coder-abcd".into(),
        workdir: PathBuf::from("/tmp/w"),
        input_tokens: 10,
        output_tokens: 5,
        created_ms: now_ms(),
    };
    let history = vec![Message {
        id: MessageId::new(),
        category: cat.id,
        room: Room::thread(tasks.id, thread.id),
        author: Author::Human,
        created_ms: now_ms(),
        parts: vec![Part::Text {
            text: "the flaky test is in parser.rs".into(),
        }],
        status: MessageStatus::Complete,
    }];
    World {
        cat,
        general,
        tasks,
        thread,
        agent,
        history,
        perm: Default::default(),
    }
}

async fn send(w: &mut tokio::net::unix::OwnedWriteHalf, f: ServerFrame) {
    write_frame(w, &f).await.unwrap();
}

async fn ev(w: &mut tokio::net::unix::OwnedWriteHalf, subscribed: bool, event: Event) {
    if subscribed {
        send(w, ServerFrame::Event { event }).await;
    }
}

async fn serve_conn(stream: UnixStream, w: Arc<World>) {
    let (mut rd, mut wr) = stream.into_split();
    let mut subscribed = false;
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let id = frame.id;
        let mut after: Vec<Event> = vec![];
        let result: Result<Response, RpcError> = match frame.request {
            Request::Hello { .. } => Ok(Response::Hello {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: "0.1.0-fake".into(),
            }),
            Request::Subscribe { .. } => {
                subscribed = true;
                Ok(Response::Ok)
            }
            Request::ListCategories => Ok(Response::Categories(vec![w.cat.clone()])),
            Request::ListChannels { category } if category == w.cat.id => {
                Ok(Response::Channels(vec![w.general.clone(), w.tasks.clone()]))
            }
            Request::ListChannels { .. } => Ok(Response::Channels(vec![])),
            Request::ListThreads { forum } if forum == w.tasks.id => {
                Ok(Response::Threads(vec![w.thread.clone()]))
            }
            Request::ListThreads { .. } => Ok(Response::Threads(vec![])),
            Request::ListAgents { .. } => Ok(Response::Agents(vec![w.agent.clone()])),
            Request::History { room, .. } => Ok(Response::Messages(
                w.history
                    .iter()
                    .filter(|m| m.room == room)
                    .cloned()
                    .collect(),
            )),
            Request::ListPermissions { .. } => Ok(Response::Permissions(vec![])),
            Request::AuthStatus => Ok(Response::AuthStatus(vec![AuthStatus {
                provider: ProviderId::Xai,
                state: AuthState::SignedOut,
            }])),
            Request::CheckCommand { command, .. } => {
                Ok(Response::Decision(if command.starts_with("rm") {
                    PolicyDecision::Deny {
                        reason: "rm is hard-locked".into(),
                    }
                } else {
                    PolicyDecision::Allow
                }))
            }
            Request::SendMessage { room, text } => {
                let human = Message {
                    id: MessageId::new(),
                    category: w.cat.id,
                    room,
                    author: Author::Human,
                    created_ms: now_ms(),
                    parts: vec![Part::Text { text: text.clone() }],
                    status: MessageStatus::Complete,
                };
                after.push(Event::MessageCreated(human.clone()));
                if text == "deploy" {
                    let req = PermissionRequest {
                        id: PermissionId::new(),
                        agent: w.agent.id,
                        category: w.cat.id,
                        subject: PermissionSubject::Command {
                            command: "./deploy.sh".into(),
                            cwd: "/tmp/w".into(),
                        },
                        reason: "unknown binary".into(),
                        signature: "./deploy.sh".into(),
                        resolution: PermissionResolution::Pending,
                        created_ms: now_ms(),
                    };
                    *w.perm.lock().unwrap() = Some(req.clone());
                    after.push(Event::PermissionRequested(req));
                } else if room == w.agent.room {
                    let reply = Message {
                        id: MessageId::new(),
                        category: w.cat.id,
                        room,
                        author: Author::Agent(w.agent.id),
                        created_ms: now_ms(),
                        parts: vec![],
                        status: MessageStatus::Streaming,
                    };
                    let d = |delta: PartDelta| Event::MessageDelta {
                        id: reply.id,
                        category: w.cat.id,
                        room,
                        delta,
                    };
                    after.push(Event::MessageCreated(reply.clone()));
                    after.push(d(PartDelta::Reasoning {
                        index: 0,
                        text: "pondering".into(),
                    }));
                    after.push(d(PartDelta::Text {
                        index: 1,
                        text: "echo: ".into(),
                    }));
                    after.push(d(PartDelta::Text {
                        index: 1,
                        text: text.clone(),
                    }));
                    after.push(d(PartDelta::Push {
                        part: Part::ToolCall {
                            call_id: "c1".into(),
                            name: "bash".into(),
                            input: serde_json::json!({ "command": "cargo test" }),
                        },
                    }));
                    after.push(Event::MessageFinished {
                        id: reply.id,
                        category: w.cat.id,
                        room,
                        status: MessageStatus::Complete,
                    });
                }
                Ok(Response::Message(human))
            }
            Request::ResolvePermission {
                id,
                allow,
                scope,
                reason,
            } => {
                let req = w.perm.lock().unwrap().take();
                match req {
                    Some(mut req) if req.id == id => {
                        req.resolution = if allow {
                            PermissionResolution::Allowed { scope }
                        } else {
                            PermissionResolution::Denied { reason }
                        };
                        after.push(Event::PermissionResolved(req));
                        after.push(Event::MessageCreated(Message {
                            id: MessageId::new(),
                            category: w.cat.id,
                            room: w.agent.room,
                            author: Author::Agent(w.agent.id),
                            created_ms: now_ms(),
                            parts: vec![Part::Text {
                                text: if allow {
                                    "deployed".into()
                                } else {
                                    "not deploying".into()
                                },
                            }],
                            status: MessageStatus::Complete,
                        }));
                        Ok(Response::Ok)
                    }
                    _ => Err(RpcError::not_found("permission")),
                }
            }
            other => Err(RpcError::bad_request(format!(
                "fake mlcd does not handle {other:?}"
            ))),
        };
        send(&mut wr, ServerFrame::Response { id, result }).await;
        for e in after {
            ev(&mut wr, subscribed, e).await;
        }
    }
}

fn start_fake_mlcd(sock: &Path) -> Arc<World> {
    let listener = UnixListener::bind(sock).unwrap();
    let w = Arc::new(world());
    let w2 = w.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve_conn(s, w2.clone()));
        }
    });
    w
}

/// Fake mlcd plus a fake sub-zero (with the mlcd daemon enabled and running).
async fn start_fake(dir: &Path) -> (PathBuf, Arc<World>) {
    let sock = dir.join("mlcd.sock");
    let w = start_fake_mlcd(&sock);
    start_fake_sz(dir, true);
    (sock, w)
}

// ───────────────────────────── fake sub-zero ─────────────────────────────

struct FakeSz {
    procs: Vec<ProcInfo>,
    /// Enabled flag of the `mlcd` daemon.
    mlcd_enabled: Mutex<bool>,
    /// Where EnableDaemon("mlcd") starts the fake mlcd (when not yet running).
    mlcd_sock: PathBuf,
    mlcd_running: Mutex<bool>,
    /// Every request after Hello.
    log: Mutex<Vec<SzRequest>>,
}

fn sz_proc(
    pid: u32,
    owner: ProcOwner,
    argv: &[&str],
    lifetime: LifetimeKind,
    deadline_ms: Option<Millis>,
    state: ProcState,
) -> ProcInfo {
    ProcInfo {
        key: ProcKey {
            pid,
            start_us: 1_000 + pid as u64,
        },
        ppid: 1,
        pgid: pid,
        owner,
        argv: argv.iter().map(|s| s.to_string()).collect(),
        signature: argv.first().copied().unwrap_or("").to_string(),
        started_ms: now_ms() - 3_600_000,
        lifetime,
        estimate: EstimateSource::Unknown,
        deadline_ms,
        mem_bytes: 64 << 20,
        cpu_cores: 0.25,
        state,
        tracked_via: TrackedVia::Tag,
    }
}

fn fake_procs() -> Vec<ProcInfo> {
    let agent = ProcOwner::Agent(AgentId::new());
    vec![
        sz_proc(
            4101,
            ProcOwner::Daemon("mlcd".into()),
            &["/bin/bash", "mlcd.bash"],
            LifetimeKind::Daemon,
            None,
            ProcState::Running,
        ),
        sz_proc(
            4202,
            agent.clone(),
            &["cargo", "test"],
            LifetimeKind::Bounded,
            Some(now_ms() - 300_000),
            ProcState::Overdue,
        ),
        sz_proc(
            4303,
            agent.clone(),
            &["tail", "-f", "build.log"],
            LifetimeKind::Unbounded,
            None,
            ProcState::Running,
        ),
        sz_proc(
            4404,
            agent,
            &["cargo", "build"],
            LifetimeKind::Bounded,
            Some(now_ms() + 600_000),
            ProcState::Running,
        ),
    ]
}

fn mlcd_daemon(fake: &FakeSz) -> DaemonInfo {
    let running = *fake.mlcd_running.lock().unwrap();
    DaemonInfo {
        name: "mlcd".into(),
        path: PathBuf::from("/tmp/daemons/mlcd.bash"),
        enabled: *fake.mlcd_enabled.lock().unwrap(),
        header: DaemonHeader {
            description: Some("Malachite daemon".into()),
            mem_bytes: None,
            cpu_cores: None,
            restart: RestartPolicy::Always,
        },
        running: running.then_some(ProcKey {
            pid: 4101,
            start_us: 5101,
        }),
        restarts: 0,
        last_exit: None,
    }
}

fn sz_answer(fake: &FakeSz, req: SzRequest) -> Result<SzResponse, RpcError> {
    let start_mlcd = |fake: &FakeSz| {
        let mut running = fake.mlcd_running.lock().unwrap();
        if !*running {
            *running = true;
            start_fake_mlcd(&fake.mlcd_sock);
        }
    };
    Ok(match req {
        SzRequest::Hello { .. } => SzResponse::Hello {
            protocol_version: SUBZERO_PROTOCOL_VERSION,
            version: "0.1.0-fakesz".into(),
        },
        SzRequest::Status => SzResponse::Status(SzStatus {
            version: "0.1.0-fakesz".into(),
            run: "run1".into(),
            pid: 4000,
            started_ms: now_ms() - 7_200_000,
            launchd: false,
            procs: fake.procs.len() as u32,
            overdue: 1,
            unbounded: 1,
        }),
        SzRequest::ListProcs { owner } => SzResponse::Procs(
            fake.procs
                .iter()
                .filter(|p| owner.as_ref().is_none_or(|o| &p.owner == o))
                .cloned()
                .collect(),
        ),
        SzRequest::Budget => {
            let share = Budget {
                cpu_cores: 2.0,
                mem_bytes: 4 << 30,
                gpu_mem_bytes: 12 << 30,
                disk_bytes: None,
            };
            SzResponse::Budget(BudgetUsage {
                hardware: Hardware {
                    cpu_model: "Fake M9".into(),
                    cores: 8,
                    perf_cores: 4,
                    efficiency_cores: 4,
                    mem_bytes: 16 << 30,
                },
                budget: Budget {
                    cpu_cores: 8.0,
                    mem_bytes: 12 << 30,
                    gpu_mem_bytes: 12 << 30,
                    disk_bytes: None,
                },
                cpu_cores: 1.0,
                mem_bytes: 1 << 30,
                per_owner: vec![OwnerUsage {
                    owner: ProcOwner::Daemon("mlcd".into()),
                    share,
                    cpu_cores: 0.5,
                    mem_bytes: 256 << 20,
                    procs: 1,
                }],
            })
        }
        SzRequest::ListDaemons => SzResponse::Daemons(vec![mlcd_daemon(fake)]),
        SzRequest::EnableDaemon { name } if name == "mlcd" => {
            *fake.mlcd_enabled.lock().unwrap() = true;
            start_mlcd(fake);
            SzResponse::Daemon(mlcd_daemon(fake))
        }
        SzRequest::RestartDaemon { name } if name == "mlcd" => {
            start_mlcd(fake);
            SzResponse::Daemon(mlcd_daemon(fake))
        }
        SzRequest::DisableDaemon { name } if name == "mlcd" => {
            *fake.mlcd_enabled.lock().unwrap() = false;
            SzResponse::Daemon(mlcd_daemon(fake))
        }
        SzRequest::EnableDaemon { .. }
        | SzRequest::RestartDaemon { .. }
        | SzRequest::DisableDaemon { .. } => {
            return Err(RpcError::not_found("daemon"));
        }
        SzRequest::Kill { key } | SzRequest::Extend { key, .. } => {
            match fake.procs.iter().find(|p| p.key == key) {
                Some(p) => SzResponse::Proc(p.clone()),
                None => return Err(RpcError::not_found("process")),
            }
        }
        SzRequest::ListUiBuilds => SzResponse::UiBuilds(vec![UiBuild {
            id: "b42".into(),
            path: PathBuf::from("/tmp/ui/builds/b42"),
            created_ms: now_ms() - 60_000,
            status: UiBuildStatus::Good,
            current: true,
            previous: false,
            note: Some("staged by an agent".into()),
        }]),
        other => {
            return Err(RpcError::bad_request(format!(
                "fake sub-zero does not handle {other:?}"
            )));
        }
    })
}

async fn serve_sz(stream: UnixStream, fake: Arc<FakeSz>) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, SzClientFrame>(&mut rd).await {
        if !matches!(frame.request, SzRequest::Hello { .. }) {
            fake.log.lock().unwrap().push(frame.request.clone());
        }
        let result = sz_answer(&fake, frame.request);
        if write_frame(
            &mut wr,
            &SzServerFrame::Response {
                id: frame.id,
                result,
            },
        )
        .await
        .is_err()
        {
            break;
        }
    }
}

/// Fake sub-zero at `<dir>/sz.sock`. `mlcd_up`: mlcd is enabled and running
/// (the caller started the fake mlcd); otherwise EnableDaemon starts it.
fn start_fake_sz(dir: &Path, mlcd_up: bool) -> Arc<FakeSz> {
    let listener = UnixListener::bind(dir.join("sz.sock")).unwrap();
    let fake = Arc::new(FakeSz {
        procs: fake_procs(),
        mlcd_enabled: Mutex::new(mlcd_up),
        mlcd_sock: dir.join("mlcd.sock"),
        mlcd_running: Mutex::new(mlcd_up),
        log: Mutex::new(vec![]),
    });
    let f2 = fake.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve_sz(s, f2.clone()));
        }
    });
    fake
}

// ───────────────────────────── running mlc ─────────────────────────────

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

/// `mlc` confined to the temp dir: MLC_HOME and HOME there, inproc sub-zero at `<home>/sz.sock`.
fn mlc_cmd(home: &Path) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", home)
        .env("HOME", home)
        .env("MLC_SUBZERO", "inproc")
        .env("MLC_SUBZERO_SOCKET", home.join("sz.sock"))
        .env_remove("MLC_SOCKET")
        .env_remove("MLC_NO_AUTOSTART")
        .env_remove("SUBZERO_BIN")
        .env_remove("MLCD_BIN")
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    c
}

async fn run(mut c: tokio::process::Command) -> Out {
    let o = tokio::time::timeout(MLC_TIMEOUT, c.output())
        .await
        .expect("mlc timed out")
        .unwrap();
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

async fn mlc(home: &Path, sock: &Path, args: &[&str]) -> Out {
    let mut c = mlc_cmd(home);
    c.arg("--socket").arg(sock).arg("--no-autostart").args(args);
    run(c).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listings() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;

    let o = mlc(dir.path(), &sock, &["cat", "ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("demo"), "{}", o.stdout);
    assert!(o.stdout.contains(&format!("cat_{}", w.cat.id)));

    let o = mlc(dir.path(), &sock, &["ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("# general"), "{}", o.stdout);
    assert!(o.stdout.contains("▤ tasks"));
    assert!(o.stdout.contains("fix bug"));
    assert!(o.stdout.contains("coder idle"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, &["--json", "agent", "ls"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v[0]["spec"]["name"], "coder");

    let o = mlc(dir.path(), &sock, &["agent", "ls"]).await;
    assert!(o.stdout.contains("demo/#general"), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_and_wait_streams_the_reply() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _w) = start_fake(dir.path()).await;
    let o = mlc(
        dir.path(),
        &sock,
        &["send", "demo/#general", "hello", "world", "--wait"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("coder\n"), "{}", o.stdout);
    assert!(o.stdout.contains("  ┆ pondering\n"), "{}", o.stdout);
    assert!(o.stdout.contains("  echo: hello world\n"), "{}", o.stdout);
    assert!(o.stdout.contains("  ⚙ bash cargo test\n"), "{}", o.stdout);
    assert!(
        !o.stdout.contains(" you\n"),
        "own message echoed: {}",
        o.stdout
    );

    // without --wait: a one-line confirmation
    let o = mlc(dir.path(), &sock, &["send", "@coder", "hi"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.starts_with("sent to demo/#general (msg_"),
        "{}",
        o.stdout
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_policy_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;

    let o = mlc(dir.path(), &sock, &["tail", "demo/tasks/fix"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout
            .contains(" you\n  the flaky test is in parser.rs\n"),
        "{}",
        o.stdout
    );

    let o = mlc(
        dir.path(),
        &sock,
        &["--json", "tail", &format!("th_{}", w.thread.id)],
    )
    .await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);

    let o = mlc(
        dir.path(),
        &sock,
        &["--json", "policy", "check", "demo", "rm", "-rf", "/"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["decision"], "deny");
    let o = mlc(
        dir.path(),
        &sock,
        &["policy", "check", "demo", "cargo test"],
    )
    .await;
    assert_eq!(o.stdout, "allow\n");

    let o = mlc(dir.path(), &sock, &["send", "demo/#nope", "hi"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("no channel named `nope`"), "{}", o.stderr);

    let o = mlc(dir.path(), &sock, &["tail", "demo/#tasks"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("is a forum"), "{}", o.stderr);

    let o = mlc(dir.path(), &sock, &["status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("mlcd 0.1.0-fake"), "{}", o.stdout);
    assert!(
        o.stdout.contains("1 project · 1 agent running"),
        "{}",
        o.stdout
    );

    let o = mlc(dir.path(), &dir.path().join("nothing.sock"), &["status"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stdout.contains("not running"), "{}", o.stdout);

    let o = mlc(dir.path(), &dir.path().join("nothing.sock"), &["cat", "ls"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("cannot connect to mlcd"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_answers_permissions_inline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let (sock, _w) = start_fake(dir.path()).await;
    let mut child = mlc_cmd(dir.path())
        .arg("--socket")
        .arg(&sock)
        .args(["--no-autostart", "chat", "demo/#general"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let buf = Arc::new(tokio::sync::Mutex::new(String::new()));
    let b2 = buf.clone();
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            b2.lock()
                .await
                .push_str(&String::from_utf8_lossy(&chunk[..n]));
        }
    });
    async fn wait_for(buf: &tokio::sync::Mutex<String>, needle: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if buf.lock().await.contains(needle) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {needle:?} in:\n{}",
                buf.lock().await
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    // Wait until the REPL is attached (stdin is read only after subscribing).
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    stdin.write_all(b"hello\n").await.unwrap();
    wait_for(&buf, "echo: hello").await;
    stdin.write_all(b"deploy\n").await.unwrap();
    wait_for(&buf, "[y] once").await;
    assert!(
        buf.lock()
            .await
            .contains("? coder wants to run `./deploy.sh`")
    );
    stdin.write_all(b"a\n").await.unwrap();
    wait_for(&buf, "allowed (category)").await;
    wait_for(&buf, "  deployed").await;
    stdin.write_all(b"/quit\n").await.unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
}

// ───────────────────────────── sub-zero ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_to_run_without_subzero() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _w) = start_fake(dir.path()).await;
    // Real mode (no MLC_SUBZERO), HOME = temp dir: the LaunchAgent plist is absent.
    for args in [
        &["cat", "ls"][..],
        &["status"],
        &["daemon"],
        &["sz", "ps"],
        &["send", "@coder", "hi"],
    ] {
        let mut c = mlc_cmd(dir.path());
        c.env_remove("MLC_SUBZERO")
            .arg("--socket")
            .arg(&sock)
            .args(args);
        let o = run(c).await;
        assert_eq!(o.code, 1, "{args:?}: {}", o.stdout);
        assert!(
            o.stderr.contains("refuses to run without sub-zero"),
            "{args:?}: {}",
            o.stderr
        );
        assert!(o.stderr.contains("mlc subzero install"), "{}", o.stderr);
        assert!(
            o.stderr.contains("dev.malachite.subzero.plist"),
            "{}",
            o.stderr
        );
        assert!(o.stdout.is_empty(), "{args:?} ran anyway: {}", o.stdout);
    }
    // --help never needs sub-zero.
    let mut c = mlc_cmd(dir.path());
    c.env_remove("MLC_SUBZERO").arg("--help");
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("subzero"), "{}", o.stdout);

    // The foreground debug path needs an explicit --unsupervised outside tests.
    let mut c = mlc_cmd(dir.path());
    c.env_remove("MLC_SUBZERO").args(["daemon", "--foreground"]);
    let o = run(c).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("--unsupervised"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_when_subzero_does_not_answer() {
    // Inproc mode skips the plist check, but a socket must still answer.
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("mlcd.sock");
    let _w = start_fake_mlcd(&sock);
    let o = mlc(dir.path(), &sock, &["cat", "ls"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("not answering"), "{}", o.stderr);
    assert!(o.stdout.is_empty(), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sz_commands_against_fake_subzero() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("mlcd.sock");
    let fake = start_fake_sz(dir.path(), true);

    let o = mlc(dir.path(), &sock, &["sz", "ps"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let lines: Vec<&str> = o.stdout.lines().collect();
    assert!(
        lines[0].contains("PID") && lines[0].contains("ENDS"),
        "{}",
        o.stdout
    );
    let row = |pid: &str| {
        lines
            .iter()
            .find(|l| l.contains(pid))
            .copied()
            .unwrap_or_else(|| panic!("no {pid} in {}", o.stdout))
    };
    assert!(row("4202").starts_with('!'), "{}", o.stdout);
    assert!(
        row("4202").contains("OVERDUE") && row("4202").contains("over by 5m"),
        "{}",
        o.stdout
    );
    assert!(
        row("4303").starts_with('∞') && row("4303").contains("∞ unbounded"),
        "{}",
        o.stdout
    );
    assert!(
        row("4101").contains("daemon:mlcd") && row("4101").contains("daemon"),
        "{}",
        o.stdout
    );
    assert!(
        row("4404").contains("in 9m") || row("4404").contains("in 10m"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("4 processes · 1 overdue · 1 unbounded"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("mlc sz extend <pid>"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, &["sz", "ps", "--attention"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("4202") && o.stdout.contains("4303"),
        "{}",
        o.stdout
    );
    assert!(
        !o.stdout.contains("4404") && !o.stdout.contains("4101"),
        "{}",
        o.stdout
    );

    let o = mlc(
        dir.path(),
        &sock,
        &["--json", "sz", "ps", "--owner", "mlcd"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["key"]["pid"], 4101);
    assert!(fake.log.lock().unwrap().iter().any(
        |r| matches!(r, SzRequest::ListProcs { owner: Some(ProcOwner::Daemon(n)) } if n == "mlcd")
    ));

    let o = mlc(dir.path(), &sock, &["sz", "extend", "4202", "--by", "5m"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("extended pid 4202 by 5m"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["sz", "ack", "4303"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["sz", "kill", "4202"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    {
        let log = fake.log.lock().unwrap();
        assert!(log.iter().any(|r| matches!(r, SzRequest::Extend { key, by_ms: Some(300_000) } if key.pid == 4202 && key.start_us == 5202)), "{log:?}");
        assert!(
            log.iter()
                .any(|r| matches!(r, SzRequest::Extend { key, by_ms: None } if key.pid == 4303)),
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|r| matches!(r, SzRequest::Kill { key } if key.pid == 4202)),
            "{log:?}"
        );
    }
    // Unknown pids are refused before anything is sent.
    let before = fake.log.lock().unwrap().len();
    let o = mlc(dir.path(), &sock, &["sz", "kill", "1"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("not a process sub-zero supervises"),
        "{}",
        o.stderr
    );
    assert!(
        !fake.log.lock().unwrap()[before..]
            .iter()
            .any(|r| matches!(r, SzRequest::Kill { .. }))
    );

    let o = mlc(dir.path(), &sock, &["sz", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout
            .contains("sub-zero 0.1.0-fakesz · pid 4000 · run run1"),
        "{}",
        o.stdout
    );
    let o = mlc(dir.path(), &sock, &["sz", "budget"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("Fake M9 · 8 cores (4P + 4E)"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("daemon:mlcd"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["sz", "daemons"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("mlcd") && o.stdout.contains("running (pid 4101)"),
        "{}",
        o.stdout
    );
    let o = mlc(dir.path(), &sock, &["sz", "ui", "builds"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("b42") && o.stdout.contains("current"),
        "{}",
        o.stdout
    );
    let o = mlc(dir.path(), &sock, &["sz", "enable", "nope"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("not found"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_asks_subzero_to_enable_mlcd() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("mlcd.sock");
    let fake = start_fake_sz(dir.path(), false);

    let o = mlc(dir.path(), &sock, &["daemon"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout
            .contains("mlcd 0.1.0-fake enabled and started by sub-zero"),
        "{}",
        o.stdout
    );
    assert!(
        fake.log
            .lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, SzRequest::EnableDaemon { name } if name == "mlcd"))
    );

    let o = mlc(dir.path(), &sock, &["daemon"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("already running"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, &["status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("sub-zero 0.1.0-fakesz"), "{}", o.stdout);
    assert!(o.stdout.contains("mlcd 0.1.0-fake"), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_autostart_mlcd_through_subzero() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("mlcd.sock");
    let fake = start_fake_sz(dir.path(), false);
    let mut c = mlc_cmd(dir.path());
    c.arg("--socket").arg(&sock).args(["cat", "ls"]);
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stderr.contains("asking sub-zero to start it"),
        "{}",
        o.stderr
    );
    assert!(o.stdout.contains("demo"), "{}", o.stdout);
    assert!(
        fake.log
            .lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, SzRequest::EnableDaemon { name } if name == "mlcd"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subzero_install_confirms_and_runs_the_binary() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("subzero");
    std::fs::write(&bin, "#!/bin/sh\necho \"fake subzero $*\"\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = dir.path().join("mlcd.sock");

    // No --yes and no terminal: explain, refuse, run nothing.
    let mut c = mlc_cmd(dir.path());
    c.env("SUBZERO_BIN", &bin)
        .env_remove("MLC_SUBZERO")
        .args(["subzero", "install"]);
    let o = run(c).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr
            .contains("Library/LaunchAgents/dev.malachite.subzero.plist"),
        "{}",
        o.stderr
    );
    assert!(o.stderr.contains("--yes"), "{}", o.stderr);
    assert!(!o.stdout.contains("fake subzero"), "{}", o.stdout);

    let mut c = mlc_cmd(dir.path());
    c.env("SUBZERO_BIN", &bin)
        .env_remove("MLC_SUBZERO")
        .args(["subzero", "install", "--yes"]);
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "fake subzero install\n");

    let mut c = mlc_cmd(dir.path());
    c.env("SUBZERO_BIN", &bin)
        .env_remove("MLC_SUBZERO")
        .args(["subzero", "status"]);
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "fake subzero status\n");

    // --json: the built-in report (no binary needed).
    let _fake = start_fake_sz(dir.path(), true);
    let _w = start_fake_mlcd(&sock);
    let o = mlc(dir.path(), &sock, &["--json", "subzero", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["installed"], false);
    assert_eq!(v["inproc"], true);
    assert_eq!(v["status"]["version"], "0.1.0-fakesz");
}
