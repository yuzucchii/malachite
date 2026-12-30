//! `hosted:google-adk` agents in mlcd (docs/specs/gemini.md Part 2, package P8), end to end with a fake runner.
//!
//! The "venv interpreter" `<data>/adk/venv/bin/python` is a Python script standing in for Malachite's ADK runner: it
//! speaks the runner's line protocol (ready, ADK events, turn_done) and calls tools the way the real runner does, by
//! starting `$MLC_BIN mcp --agent … --socket …` and talking MCP to it. `$MLC_BIN` is a shell script that records its
//! arguments and hands stdin/stdout to this test (over TCP: the sandbox shows no socket but the bridge's), which serves
//! them with the real bridge (`mlc_claude_code::mcp::serve` over `DaemonTools`). No ADK, no Google: the sign-in is a fake ADC file
//! (`MLC_GOOGLE_ADC`) and the token endpoint is a closed local port.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(40);
const FAKE_REFRESH: &str = "fake-refresh-token-adk-p8";
const FAKE_SECRET: &str = "fake-client-secret-adk-p8";

/// One MLC_HOME per test binary, with a fake Google sign-in and a key in the daemon's environment that must never
/// reach the runner.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcadk").tempdir().unwrap().keep().canonicalize().unwrap();
        // Inside `$MLC_HOME/auth`, a credential dir every sandbox profile denies: the sandboxed runner may still read
        // this one file (the daemon's allowance), and nothing else there.
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        std::fs::write(dir.join("auth/other-secret.txt"), "not for the runner").unwrap();
        let adc = dir.join("auth/adc.json");
        std::fs::write(
            &adc,
            json!({
                "type": "authorized_user",
                "client_id": "fake-client.apps.googleusercontent.com",
                "client_secret": FAKE_SECRET,
                "refresh_token": FAKE_REFRESH,
                "quota_project_id": "demo-project-1",
                "account": "",
                "universe_domain": "googleapis.com"
            })
            .to_string(),
        )
        .unwrap();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe {
            std::env::set_var("MLC_HOME", &dir);
            std::env::set_var("MLC_GOOGLE_ADC", &adc);
            // Nothing listens there: a token refresh fails at once, nothing goes to Google.
            std::env::set_var("MLC_GOOGLE_TOKEN_URL", "http://127.0.0.1:9/token");
            std::env::set_var("GEMINI_API_KEY", "fake-gemini-key-in-mlcd-env");
            std::env::set_var("GOOGLE_API_KEY", "fake-google-key-in-mlcd-env");
        }
        dir
    })
}

fn adc_file() -> PathBuf { home().join("auth/adc.json") }

/// The tests take turns: one of them signs out for a moment.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn python3() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")])
        .map(|d| d.join("python3"))
        .find(|p| p.is_file())
        .expect("python3 for the fake ADK runner")
}

/// The fake runner. Its log lines go to its state dir (the parent of `MLC_ADK_DB`), never to the working copy.
const RUNNER: &str = r#"
import json, os, subprocess, sys, uuid

state = os.path.dirname(os.environ["MLC_ADK_DB"])

def log(name, value):
    with open(os.path.join(state, name), "a") as f:
        f.write(json.dumps(value) + "\n")

log("starts.jsonl", {
    "pid": os.getpid(),
    "cwd": os.getcwd(),
    "argv": sys.argv[1:],
    "resume": os.environ.get("MLC_ADK_SESSION"),
    "model": os.environ.get("MLC_ADK_MODEL"),
    "project": os.environ.get("GOOGLE_CLOUD_PROJECT"),
    "location": os.environ.get("GOOGLE_CLOUD_LOCATION"),
    "creds": os.environ.get("GOOGLE_APPLICATION_CREDENTIALS"),
    "vertex": os.environ.get("GOOGLE_GENAI_USE_VERTEXAI"),
    "env_names": sorted(os.environ.keys()),
    "secretish": [k for k, v in os.environ.items() if "KEY" in k or "fake-" in v],
})

sid = os.environ.get("MLC_ADK_SESSION") or ("adk-" + uuid.uuid4().hex[:12])

def out(o):
    sys.stdout.write(json.dumps(o) + "\n")
    sys.stdout.flush()

def event(e):
    e.setdefault("author", "malachite")
    out({"type": "event", "event": e})

out({"type": "ready", "session_id": sid, "adk_version": "2.11.0"})

mcp = None
seq = [0]

def send(msg):
    mcp.stdin.write(json.dumps(msg) + "\n")
    mcp.stdin.flush()

def rpc(method, params):
    global mcp
    if mcp is None:
        mcp = subprocess.Popen(
            [os.environ["MLC_BIN"], "mcp", "--agent", os.environ["MLC_AGENT_ID"], "--socket", os.environ["MLC_DAEMON_SOCKET"]],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        seq[0] += 1
        send({"jsonrpc": "2.0", "id": seq[0], "method": "initialize",
              "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake-adk", "version": "0"}}})
        while json.loads(mcp.stdout.readline()).get("id") != seq[0]:
            pass
        send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    seq[0] += 1
    send({"jsonrpc": "2.0", "id": seq[0], "method": method, "params": params})
    while True:
        msg = json.loads(mcp.stdout.readline())
        if msg.get("id") == seq[0]:
            return msg

def call(name, args, cid):
    event({"content": {"role": "model", "parts": [{"functionCall": {"id": cid, "name": name, "args": args}}]}})
    r = rpc("tools/call", {"name": name, "arguments": args}).get("result", {})
    text = "".join(c.get("text", "") for c in r.get("content", []))
    response = {"error": text} if r.get("isError") else {"result": text}
    event({"content": {"role": "user", "parts": [{"functionResponse": {"id": cid, "name": name, "response": response}}]}})
    return bool(r.get("isError"))

for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("type") == "interrupt":
        out({"type": "turn_done", "error": "interrupted"})
        continue
    if msg.get("type") != "user":
        continue
    text = msg.get("text", "")
    if "ZQTOOLSZQ" in text:
        names = [t["name"] for t in rpc("tools/list", {}).get("result", {}).get("tools", [])]
        log("tools.jsonl", names)
        refused = call("bash", {"command": "rm x.txt"}, "adk-c1")
        failed = call("delete_file", {"path": "y.txt"}, "adk-c2")
        reply = "bash %s, delete_file %s." % ("refused" if refused else "ran", "failed" if failed else "done")
    elif "ZQSANDBOXZQ" in text:
        def can_read(p):
            try:
                with open(p, "rb") as f:
                    f.read(1)
                return "ok"
            except OSError:
                return "denied"
        data = os.path.dirname(os.path.dirname(os.path.dirname(state)))
        auth = os.path.dirname(os.environ["GOOGLE_APPLICATION_CREDENTIALS"])
        reply = "adc:%s db:%s other:%s" % (can_read(os.environ["GOOGLE_APPLICATION_CREDENTIALS"]),
            can_read(os.path.join(data, "malachite.db")), can_read(os.path.join(auth, "other-secret.txt")))
    elif "Task from @" in text and 'task "' in text:
        name = text.split('task "')[1].split('"')[0]
        log("briefs.jsonl", name)
        if name == "broken":
            call("finish_task", {"summary": "FAILED: there is nothing to look at"}, "adk-f")
        else:
            call("write_file", {"path": name + ".txt", "content": "it works\n"}, "adk-w")
            call("finish_task", {"summary": "Wrote " + name + ".txt."}, "adk-f")
        reply = "That was my task."
    elif "ZQPLANZQ" in text:
        task = lambda n: {"name": n, "goal": "The part called %s is finished." % n,
            "task": "Do the part called %s of this project as the notes say, and write it into %s.txt; touch no other file." % (n, n),
            "acceptance": "%s.txt exists and holds the part called %s." % (n, n)}
        failed = call("run_workflow", {"name": "parts", "goal": "Every part of the project is finished.", "review": {"rounds": 0},
            "phases": [{"name": "make", "goal": "The parts are made.", "tasks": [task("one"), task("two"), task("broken")]},
                       {"name": "after", "goal": "The last part is made.", "tasks": [task("three")]}]}, "adk-p")
        reply = "It did not start." if failed else "It runs."
    elif "needs you:" in text:
        failed = call("steer_workflow", {"decide": [{"task": "broken", "do": "skip", "note": "not needed"}]}, "adk-s")
        reply = "Not decided." if failed else "Decided."
    else:
        reply = "Hello from ADK."
    event({"partial": True, "content": {"role": "model", "parts": [{"text": reply}]}})
    event({"content": {"role": "model", "parts": [{"text": reply}]},
           "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 4}})
    out({"type": "turn_done", "error": None})
"#;

async fn bridge_port() -> (tokio::net::TcpListener, u16) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

/// Serves the MCP side of `$MLC_BIN mcp` with the real bridge code, for the agent named in `agent`.
fn serve_bridge(listener: tokio::net::TcpListener, daemon_socket: PathBuf, agent: Arc<Mutex<Option<AgentId>>>) {
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Some(agent) = *agent.lock().unwrap() else { continue };
            let sock = daemon_socket.clone();
            tokio::spawn(async move {
                let client = Client::connect(&sock, "fake-mcp-bridge").await.expect("bridge connects to mlcd");
                let handler = Arc::new(mlc_claude_code::mcp::DaemonTools { client, agent });
                let (rd, wr) = stream.into_split();
                let _ = mlc_claude_code::mcp::serve(handler, tokio::io::BufReader::new(rd), wr).await;
            });
        }
    });
}

fn write_exec(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path).unwrap_or_default().lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

async fn wait_for(rx: &mut broadcast::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(ev) if f(&ev) => return ev,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn adk_state(c: &Client) -> AuthState {
    let Response::AuthStatus(all) = c.call(Request::AuthStatus).await.unwrap() else { panic!() };
    let adk = ProviderId::Hosted(mlc_protocol::providers::GOOGLE_ADK.into());
    let mut rows = all.into_iter().filter(|s| s.provider == adk);
    let s = rows.next().expect("the ADK row is listed");
    assert!(rows.next().is_none(), "listed once");
    s.state
}

async fn send_and_finish(c: &Client, events: &mut broadcast::Receiver<Event>, room: Room, text: &str) -> Message {
    let Response::Message(_) = c.call(Request::SendMessage { room, text: text.into() }).await.unwrap() else { panic!() };
    let ev = wait_for(events, "the ADK agent's answer", |e| matches!(e, Event::MessageFinished { room: r, .. } if *r == room)).await;
    let Event::MessageFinished { id, status, .. } = ev else { unreachable!() };
    assert_eq!(status, MessageStatus::Complete, "{status:?}");
    let Response::Messages(h) = c.call(Request::History { room, before: None, limit: 100 }).await.unwrap() else { panic!() };
    h.into_iter().find(|m| m.id == id).expect("the answer is in the room")
}

fn text_of(m: &Message) -> String {
    m.parts.iter().filter_map(|p| if let Part::Text { text } = p { Some(text.as_str()) } else { None }).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adk_agent_answers_works_through_the_bridge_under_policy_and_resumes_after_an_idle_stop() {
    let _turn = SERIAL.lock().await;
    let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("x.txt"), "keep me\n").unwrap();
    std::fs::write(project.join("y.txt"), "delete me\n").unwrap();

    // `$MLC_BIN`: records how the runner started it, then hands its stdio to this test's bridge.
    let (bridge, port) = bridge_port().await;
    let mlc = dir.join("bin/mlc");
    write_exec(&mlc, &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$MLC_ADK_DB\")/mlc-args.txt\"\nexec /usr/bin/nc 127.0.0.1 {port}\n"));

    let data = dir.join("h");
    let mut cfg = DaemonConfig::with_data_dir(&data);
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.checkpoint_interval = Duration::from_millis(200);
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    cfg.mlc_binary = Some(mlc.clone());
    cfg.agent_options.idle_stop = Some(Duration::from_millis(1500));
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(daemon.socket_path(), "adk-test").await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let mut events = c.events();

    // Signed in but no runtime yet: the row says how to install it.
    match adk_state(&c).await {
        AuthState::External { detail } => assert_eq!(detail, mlc_adk::INSTALL_HINT),
        other => panic!("{other:?}"),
    }
    // `mlc adk install` stand-in: the venv's interpreter is the fake runner.
    write_exec(&data.join("adk/venv/bin/python"), &format!("#!{}\n{RUNNER}", python3().display()));
    match adk_state(&c).await {
        AuthState::SignedIn { account: Some(a), .. } => assert!(a.ends_with("· project demo-project-1"), "{a}"),
        other => panic!("{other:?}"),
    }
    let Response::Providers(list) = c.call(Request::ListProviders { include_non_chat: false }).await.unwrap() else { panic!() };
    let row = list.iter().find(|p| p.id == ProviderId::Hosted("google-adk".into())).expect("the ADK row");
    assert_eq!(row.reach, Reach::Cli);
    assert!(row.note.as_deref().is_some_and(|n| n.starts_with("Signed in as") && n.contains("project demo-project-1")), "{:?}", row.note);
    let refused = c.call(Request::SetKey { provider: row.id.clone(), slot: None, label: None, key: "AQ.fake-key-0123456789".into(), activate: true }).await;
    assert!(refused.as_ref().is_err_and(|e| e.to_string().contains("Google sign-in, not a key") && !e.to_string().contains("AQ.")), "{refused:?}");

    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project.clone() }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "gem".into(),
        provider: ProviderId::Hosted("google-adk".into()),
        model: "gemini-3.5-flash".into(),
        system_prompt: Some("Keep {braces} as they are.".into()),
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) =
        c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap()
    else {
        panic!()
    };
    let bridge_agent = Arc::new(Mutex::new(Some(agent.id)));
    serve_bridge(bridge, daemon.socket_path().to_path_buf(), bridge_agent);
    let state = data.join("adk/agents").join(agent.id.to_string());
    let starts = state.join("starts.jsonl");

    // 1. It answers in its room.
    let m = send_and_finish(&c, &mut events, agent.room, "@gem hello").await;
    assert_eq!(m.author, Author::Agent(agent.id));
    assert_eq!(text_of(&m), "Hello from ADK.", "the final event repeats the partials and is dropped: {:?}", m.parts);
    let s = lines(&starts);
    assert_eq!(s.len(), 1, "{s:?}");
    let first = &s[0];
    // The working copy, never the project root, is the cwd.
    let cwd = PathBuf::from(first["cwd"].as_str().unwrap()).canonicalize().unwrap();
    assert_eq!(cwd, agent.workdir.canonicalize().unwrap());
    assert_ne!(cwd, project.canonicalize().unwrap());
    assert!(cwd.starts_with(data.canonicalize().unwrap()), "{cwd:?}");
    assert!(!agent.workdir.join("starts.jsonl").exists());
    // The Google variables, the runner, and never a key.
    assert_eq!(first["argv"][0], "-I");
    assert!(first["argv"][1].as_str().unwrap().ends_with("adk/runner/malachite_adk_runner.py"));
    assert!(data.join("adk/runner/malachite_adk_runner.py").is_file());
    assert_eq!(first["model"], "gemini-3.5-flash");
    assert_eq!(first["project"], "demo-project-1");
    assert_eq!(first["location"], "global");
    assert_eq!(first["vertex"], "True");
    assert_eq!(first["creds"].as_str().map(PathBuf::from), Some(adc_file()));
    assert_eq!(first["secretish"], json!([]), "no key variable and no fake secret reaches the runner");
    assert!(first["resume"].is_null());
    let instruction = std::fs::read_to_string(state.join("instruction.md")).unwrap();
    assert!(instruction.contains("Keep {braces} as they are."));
    for secret in [FAKE_REFRESH, FAKE_SECRET] {
        assert!(!instruction.contains(secret) && !std::fs::read_to_string(&starts).unwrap().contains(secret));
    }

    // 2. Tools go through `mlc mcp`: `rm` is refused by policy, `delete_file` goes through the VCS.
    let m = send_and_finish(&c, &mut events, agent.room, "@gem ZQTOOLSZQ").await;
    assert_eq!(text_of(&m), "bash refused, delete_file done.", "{:?}", m.parts);
    let args = std::fs::read_to_string(state.join("mlc-args.txt")).unwrap();
    // On Linux every runner is in the sandbox, and the daemon's own socket is not.
    let socket = if cfg!(target_os = "linux") { "/run/malachite/bridge/b.sock".to_string() } else { daemon.socket_path().display().to_string() };
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        ["mcp", "--agent", &agent.id.to_string(), "--socket", &socket],
        "the runner starts the bridge as `mlc mcp`"
    );
    let tools = lines(&state.join("tools.jsonl"));
    let names: Vec<&str> = tools[0].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for t in ["bash", "delete_file", "write_file", "read_file", "post_message"] {
        assert!(names.contains(&t), "the internal tool set is offered: {t} missing from {names:?}");
    }
    let calls: Vec<(&str, &str)> = m.parts.iter().filter_map(|p| if let Part::ToolCall { call_id, name, .. } = p { Some((call_id.as_str(), name.as_str())) } else { None }).collect();
    assert_eq!(calls, [("adk-c1", "bash"), ("adk-c2", "delete_file")]);
    let results: Vec<(&str, bool)> = m.parts.iter().filter_map(|p| if let Part::ToolResult { call_id, is_error, .. } = p { Some((call_id.as_str(), *is_error)) } else { None }).collect();
    assert_eq!(results, [("adk-c1", true), ("adk-c2", false)]);
    assert!(agent.workdir.join("x.txt").is_file(), "rm was not run");
    assert!(!agent.workdir.join("y.txt").exists(), "delete_file removed it from the working copy");
    assert!(project.join("y.txt").is_file() && project.join("x.txt").is_file(), "the project root is untouched");
    // The deletion is a VCS change (undoable): uncommitted, or already in the turn's automatic commit.
    let r = c.call(Request::InvokeTool { agent: agent.id, name: "vcs_status".into(), input: json!({}) }).await.unwrap();
    let Response::ToolOutput(out) = r else { panic!("{r:?}") };
    let committed = m.parts.iter().any(|p| matches!(p, Part::Commit { files_changed, .. } if *files_changed >= 1));
    assert!(committed || out.output.contains("y.txt"), "{:?} / {}", m.parts, out.output);

    // 3. Idle stop after the (shortened) timeout, then resume with the same ADK session.
    let pid = first["pid"].as_i64().unwrap() as i32;
    until("the idle stop", || !runner_is_there(pid, &agent.workdir)).await;
    let m = send_and_finish(&c, &mut events, agent.room, "@gem again").await;
    assert_eq!(text_of(&m), "Hello from ADK.");
    let s = lines(&starts);
    assert_eq!(s.len(), 2, "a new process after the idle stop: {s:?}");
    let sid = s[1]["resume"].as_str().expect("resumed with MLC_ADK_SESSION");
    assert!(sid.starts_with("adk-"), "{sid}");
    // Each sandbox of Linux counts its processes from one.
    if !cfg!(target_os = "linux") {
        assert_ne!(s[1]["pid"], s[0]["pid"]);
    }

    // 4. Signing out turns the row External with the way to sign in; the next start says it too.
    std::fs::rename(adc_file(), adc_file().with_extension("off")).unwrap();
    match adk_state(&c).await {
        AuthState::External { detail } => assert!(detail.contains("agents-cli login -i"), "{detail}"),
        other => panic!("{other:?}"),
    }
    std::fs::rename(adc_file().with_extension("off"), adc_file()).unwrap();
    assert!(matches!(adk_state(&c).await, AuthState::SignedIn { .. }));

    daemon.shutdown().await;
}

/// Is the runner `pid` of the agent that works in `workdir` still there? The sandbox of Linux has numbers of its own, so
/// there it is looked for by what it does.
fn runner_is_there(pid: i32, workdir: &Path) -> bool {
    if cfg!(target_os = "linux") {
        return std::fs::read_dir("/proc").unwrap().flatten().any(|e| {
            let words = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
            words.windows(20).any(|w| w == b"malachite_adk_runner") && std::fs::read_link(e.path().join("cwd")).is_ok_and(|d| d == workdir)
        });
    }
    // SAFETY: signal 0 only checks whether the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Under Seatbelt (G14) and in the sandbox of Linux: the runner reads its ADC file although it sits in a denied credential dir, and nothing else
/// there, and not the daemon's database.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandboxed_runner_reads_its_sign_in_file_and_no_other_secret() {
    if !mlc_policy::sandbox::there_for_a_test() {
        return;
    }
    let _turn = SERIAL.lock().await;
    let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "a\n").unwrap();
    let data = dir.join("h");
    let mut cfg = DaemonConfig::with_data_dir(&data);
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = true;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.checkpoint_interval = Duration::from_millis(200);
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    cfg.mlc_binary = Some(dir.join("no-mlc-here"));
    write_exec(&data.join("adk/venv/bin/python"), &format!("#!{}\n{RUNNER}", python3().display()));
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(daemon.socket_path(), "adk-test").await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let mut events = c.events();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project.clone() }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "boxed".into(),
        provider: ProviderId::Hosted("google-adk".into()),
        model: "gemini-3.5-flash".into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) =
        c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap()
    else {
        panic!()
    };
    assert!(data.join("malachite.db").is_file());
    let m = send_and_finish(&c, &mut events, agent.room, "@boxed ZQSANDBOXZQ").await;
    assert_eq!(text_of(&m), "adc:ok db:denied other:denied", "{:?}", m.parts);
    let s = lines(&data.join("adk/agents").join(agent.id.to_string()).join("starts.jsonl"));
    let cwd = PathBuf::from(s[0]["cwd"].as_str().unwrap()).canonicalize().unwrap();
    assert_eq!(cwd, agent.workdir.canonicalize().unwrap());
    daemon.shutdown().await;
}

/// Like [`serve_bridge`], for many agents: the first line is the id of the agent that `$MLC_BIN` was started for.
fn serve_bridges(listener: tokio::net::TcpListener, daemon_socket: PathBuf) {
    use tokio::io::AsyncBufReadExt;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let sock = daemon_socket.clone();
            tokio::spawn(async move {
                let (rd, wr) = stream.into_split();
                let mut rd = tokio::io::BufReader::new(rd);
                let mut id = String::new();
                rd.read_line(&mut id).await.unwrap();
                let agent: AgentId = id.trim().parse().unwrap_or_else(|_| panic!("no agent id: {id:?}"));
                let client = Client::connect(&sock, "fake-mcp-bridge").await.expect("bridge connects to mlcd");
                let handler = Arc::new(mlc_claude_code::mcp::DaemonTools { client, agent });
                let _ = mlc_claude_code::mcp::serve(handler, rd, wr).await;
            });
        }
    });
}

/// ADK agents run a workflow: the orchestrator starts it and decides about a task that failed with its tools, the workers
/// write, report and are merged, and the report comes back to the orchestrator.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adk_agents_orchestrate_and_work_in_a_workflow() {
    let _turn = SERIAL.lock().await;
    let dir = tempfile::Builder::new().prefix("w").tempdir_in(home()).unwrap().keep();
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), "# demo\n").unwrap();
    let (bridge, port) = bridge_port().await;
    let mlc = dir.join("bin/mlc");
    write_exec(&mlc, &format!("#!/bin/sh\n{{ echo \"$3\"; exec cat; }} | /usr/bin/nc 127.0.0.1 {port}\n"));
    let data = dir.join("h");
    write_exec(&data.join("adk/venv/bin/python"), &format!("#!{}\n{RUNNER}", python3().display()));
    let mut cfg = DaemonConfig::with_data_dir(&data);
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    cfg.mlc_binary = Some(mlc);
    cfg.swarm.gather = Duration::from_millis(300);
    cfg.swarm.apart = Duration::from_millis(50);
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    serve_bridges(bridge, daemon.socket_path().to_path_buf());
    let build = BuildInfo { wants: vec![build::caps::PRAGMA_V1.into()], ..build::current("test") };
    let c = Client::connect_as(daemon.socket_path(), "adk-workflow", Some(build)).await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let mut events = c.events();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
    let adk = ProviderId::Hosted("google-adk".into());
    let spec = AgentSpec {
        name: "boss".into(),
        provider: adk.clone(),
        model: "gemini-3.5-flash".into(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: Some(PRAGMA.into()),
        tuning: Default::default(),
    };
    let Response::Agent(boss) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    let m = send_and_finish(&c, &mut events, boss.room, "@boss ZQPLANZQ").await;
    assert_eq!(text_of(&m), "It runs.", "{:#?}", m.parts);

    let ev = wait_for(&mut events, "the end of the workflow", |e| matches!(e, Event::WorkflowChanged(w) if w.state.is_finished())).await;
    let Event::WorkflowChanged(w) = ev else { unreachable!() };
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 4)), "{w:#?}");
    assert_eq!(w.task("broken").unwrap().state, TaskState::Skipped);
    let Response::Agents(agents) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    let workers: Vec<&AgentInfo> = agents.iter().filter(|a| a.meta.workflow.is_some()).collect();
    assert_eq!(workers.len(), 4, "one agent for each task: {workers:#?}");
    for a in &workers {
        assert_eq!(a.spec.provider, adk);
        assert_eq!(lines(&data.join("adk/agents").join(a.id.to_string()).join("briefs.jsonl")).len(), 1, "@{} had its task once", a.spec.name);
    }
    for n in ["one", "two", "three"] {
        let Response::FileContents(f) = c.call(Request::ReadFile { category: cat.id, path: format!("{n}.txt"), branch: Some(boss.branch.clone()), max_bytes: None }).await.unwrap() else { panic!() };
        assert_eq!(f.text.as_deref(), Some("it works\n"), "{n}");
    }
    // It was told of the question and of the end, once each, and its answer to the end closes the matter.
    wait_for(&mut events, "its answer to the report", |e| matches!(e, Event::MessageFinished { room, .. } if *room == boss.room)).await;
    let Response::Messages(h) = c.call(Request::History { room: boss.room, before: None, limit: 100 }).await.unwrap() else { panic!() };
    let told: Vec<String> = h.iter().filter(|m| m.author == Author::System).map(text_of).collect();
    assert_eq!((told.iter().filter(|t| t.contains("needs you:")).count(), told.iter().filter(|t| t.starts_with("Workflow \"parts\" (")).count()), (1, 1), "{told:#?}");
    daemon.shutdown().await;
}
