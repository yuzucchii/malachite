//! End-to-end tests: the real `mlc` binary against a fake `mlcd` that speaks
//! `mlc_protocol::wire` on a temp Unix socket.

use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::{UnixListener, UnixStream};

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

async fn start_fake(dir: &Path) -> (PathBuf, Arc<World>) {
    let sock = dir.join("mlcd.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let w = Arc::new(world());
    let w2 = w.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve_conn(s, w2.clone()));
        }
    });
    (sock, w)
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

async fn mlc(home: &Path, sock: &Path, args: &[&str]) -> Out {
    let o = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"))
        .arg("--socket")
        .arg(sock)
        .arg("--no-autostart")
        .args(args)
        .env("MLC_HOME", home)
        .env_remove("MLC_SOCKET")
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .unwrap();
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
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
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"))
        .arg("--socket")
        .arg(&sock)
        .args(["--no-autostart", "chat", "demo/#general"])
        .env("MLC_HOME", dir.path())
        .env("NO_COLOR", "1")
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
