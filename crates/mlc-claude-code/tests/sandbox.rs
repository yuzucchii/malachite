//! The sandboxed `claude` process tree and the MCP bridge proxy.

use mlc_claude_code::{bridge_request_allowed, BridgeProxy, ClaudeCodeBackend};
use mlc_llm::{AgentBackend, AgentSessionConfig};
use mlc_protocol::rpc::{ClientFrame, ErrorCode, Request, Response, ServerFrame};
use mlc_protocol::{wire, AgentId};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

const AGENT: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

fn mlc_home() {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let h = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        // SAFETY: set once, before anything reads MLC_HOME.
        unsafe { std::env::set_var("MLC_HOME", h.path()) };
        h
    });
}

/// A fake daemon answering every request with `Ok` (and `Hello` properly).
async fn fake_daemon(path: &Path) -> tokio::task::JoinHandle<()> {
    let l = UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            tokio::spawn(async move {
                let (mut rd, mut wr) = s.into_split();
                while let Ok(Some(f)) = wire::read_frame::<_, ClientFrame>(&mut rd).await {
                    let result = match f.request {
                        Request::Hello { .. } => Ok(Response::Hello { protocol_version: 1, daemon_version: "t".into(), build: None }),
                        _ => Ok(Response::Ok),
                    };
                    if wire::write_frame(&mut wr, &ServerFrame::Response { id: f.id, result }).await.is_err() {
                        break;
                    }
                }
            });
        }
    })
}

async fn call(s: &mut UnixStream, id: u64, request: Request) -> ServerFrame {
    wire::write_frame(s, &ClientFrame { id, request }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), wire::read_frame::<_, ServerFrame>(s)).await.unwrap().unwrap().unwrap()
}

fn denied(f: &ServerFrame) -> bool {
    matches!(f, ServerFrame::Response { result: Err(e), .. } if e.code == ErrorCode::PermissionDenied)
}

#[test]
fn only_bridge_requests_of_the_agent_pass() {
    let me: AgentId = AGENT.parse().unwrap();
    let other = AgentId::new();
    assert!(bridge_request_allowed(&Request::Hello { protocol_version: 1, client: "x".into(), build: None }, AGENT));
    assert!(bridge_request_allowed(&Request::ListTools { agent: me }, AGENT));
    assert!(bridge_request_allowed(&Request::AuthorizeTool { agent: me, name: "Bash".into(), input: serde_json::json!({}) }, AGENT));
    assert!(!bridge_request_allowed(&Request::ListTools { agent: other }, AGENT));
    assert!(!bridge_request_allowed(&Request::InvokeTool { agent: other, name: "x".into(), input: serde_json::json!({}) }, AGENT));
    assert!(!bridge_request_allowed(&Request::ListAgents { category: None }, AGENT));
    assert!(!bridge_request_allowed(&Request::Subscribe { category: None }, AGENT));
}

#[tokio::test]
async fn proxy_forwards_bridge_requests_and_refuses_the_rest() {
    let dir = tempfile::Builder::new().prefix("p").tempdir_in("/tmp").unwrap();
    let daemon = dir.path().join("d.sock");
    let _d = fake_daemon(&daemon).await;
    let proxy = BridgeProxy::start(daemon.clone(), AGENT.to_string()).unwrap();
    let sock = proxy.socket_path().to_path_buf();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(proxy.dir()).unwrap().permissions().mode() & 0o777, 0o700);

    let mut s = UnixStream::connect(&sock).await.unwrap();
    let r = call(&mut s, 1, Request::Hello { protocol_version: 1, client: "mlc-mcp".into(), build: None }).await;
    assert!(matches!(r, ServerFrame::Response { id: 1, result: Ok(Response::Hello { .. }) }), "{r:?}");
    let me: AgentId = AGENT.parse().unwrap();
    let r = call(&mut s, 2, Request::ListTools { agent: me }).await;
    assert!(matches!(r, ServerFrame::Response { id: 2, result: Ok(Response::Ok) }), "{r:?}");
    let r = call(&mut s, 3, Request::ListTools { agent: AgentId::new() }).await;
    assert!(denied(&r), "{r:?}");
    let r = call(&mut s, 4, Request::ListAgents { category: None }).await;
    assert!(denied(&r), "{r:?}");
    // The connection survives a refusal.
    let r = call(&mut s, 5, Request::InvokeTool { agent: me, name: "web_search".into(), input: serde_json::json!({}) }).await;
    assert!(matches!(r, ServerFrame::Response { id: 5, result: Ok(_) }), "{r:?}");

    let pdir = proxy.dir().to_path_buf();
    drop(proxy);
    assert!(!sock.exists() && !pdir.exists());
}

/// A fake `claude` that probes its confinement, records the results in the
/// workdir, then answers turns minimally.
const PROBE: &str = r#"#!/bin/sh
printf '%s\n' "$@" > args.txt
{
  touch "$HOME/.claude/mlc-cc-probe-$$" 2>/dev/null && echo "home_claude=writable" || echo "home_claude=denied"
  touch "$OUTSIDE/escape" 2>/dev/null && echo "outside=writable" || echo "outside=denied"
  echo inside > inside.txt && echo "workdir=writable" || echo "workdir=denied"
  kill -0 "$VICTIM" 2>/dev/null && echo "signal=allowed" || echo "signal=denied"
  /usr/bin/python3 -c "import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); print('daemon=connected')" "$DAEMON" 2>/dev/null || echo "daemon=refused"
  /usr/bin/python3 -c "import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); print('proxy=connected')" "$PROXY" 2>/dev/null || echo "proxy=refused"
  [ -n "$SECRET_LEAK_TOKEN" ] && echo "env=leaked" || echo "env=withheld"
} > probe.txt
echo '{"type":"system","subtype":"init","session_id":"s1","tools":[]}'
while IFS= read -r line; do
  echo '{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"s1"}'
done
"#;

#[tokio::test]
async fn claude_runs_confined() {
    // On Linux nothing is skipped: the start below fails when there is no sandbox.
    if cfg!(not(target_os = "linux")) && (!Path::new("/usr/bin/sandbox-exec").exists() || !Path::new("/usr/bin/python3").exists()) {
        eprintln!("sandbox-exec or python3 not available; skipping");
        return;
    }
    mlc_home();
    // Not in /tmp: what is there may be out of reach for another reason.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let bin = dir.path().join("claude");
    std::fs::write(&bin, PROBE).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let sdir = tempfile::Builder::new().prefix("d").tempdir_in("/tmp").unwrap();
    let daemon = sdir.path().join("d.sock");
    let _d = fake_daemon(&daemon).await;
    let mut victim = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();

    // The child inherits these through the daemon's environment.
    // SAFETY: single-threaded setup of this test's own variables.
    unsafe {
        std::env::set_var("OUTSIDE", outside.path());
        std::env::set_var("VICTIM", victim.id().to_string());
        std::env::set_var("DAEMON", &daemon);
        std::env::set_var("SECRET_LEAK_TOKEN", "x");
    }
    let backend = ClaudeCodeBackend::with_binary(&bin).sandbox(true);
    let cfg = AgentSessionConfig {
        model: "sonnet".into(),
        cwd: work.clone(),
        system_prompt_append: String::new(),
        resume_session: None,
        agent_id: AGENT.into(),
        daemon_socket: daemon.clone(),
        mlc_binary: PathBuf::from("/usr/local/bin/mlc"),
        reasoning_effort: None,
        env: vec![],
        extra_write_paths: vec![],
        disallowed_tools: vec![],
        tuning: Default::default(),
        extra_read_dirs: vec![],
        project_dirs: vec![],
    };
    // The proxy path is only known from the MCP config: read it from args.txt
    // after start, and re-run the socket probe for it.
    let session = backend.start(cfg).await.unwrap();
    let mut probe = String::new();
    for _ in 0..100 {
        probe = std::fs::read_to_string(work.join("probe.txt")).unwrap_or_default();
        if probe.contains("env=") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let args: Vec<String> = std::fs::read_to_string(work.join("args.txt")).unwrap().lines().map(str::to_string).collect();
    let mcp = args.iter().position(|a| a == "--mcp-config").map(|i| args[i + 1].clone()).unwrap();
    let mcp: serde_json::Value = serde_json::from_str(&mcp).unwrap();
    let bridge_sock = mcp["mcpServers"]["malachite"]["args"][4].as_str().unwrap().to_string();
    assert_ne!(bridge_sock, daemon.to_string_lossy(), "the bridge must not get the daemon socket");

    let _ = victim.kill();
    let _ = victim.wait();
    let probe_home = PathBuf::from(std::env::var("HOME").unwrap()).join(".claude");
    // Clean up a probe file if confinement failed, before asserting.
    if let Ok(rd) = std::fs::read_dir(&probe_home) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("mlc-cc-probe-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    assert!(probe.contains("workdir=writable"), "{probe}");
    assert!(!probe.contains("home_claude=writable"), "{probe}");
    assert!(probe.contains("outside=denied"), "{probe}");
    assert!(probe.contains("signal=denied"), "{probe}");
    assert!(probe.contains("daemon=refused"), "{probe}");
    assert!(probe.contains("env=withheld"), "{probe}");
    assert!(!outside.path().join("escape").exists());
    drop(session);
    #[cfg(not(target_os = "linux"))]
    proxy_is_reachable(work, bridge_sock, daemon).await;
}

/// The proxy socket is reachable from inside the same kind of sandbox. (For Linux: `tests/enclosed.rs`.)
#[cfg(not(target_os = "linux"))]
async fn proxy_is_reachable(work: PathBuf, bridge_sock: String, daemon: PathBuf) {
    let sb = mlc_claude_code::ClaudeSandbox {
        workdir: work.clone(),
        home: std::env::var_os("HOME").map(PathBuf::from),
        bridge_dir: Path::new(&bridge_sock).parent().map(Path::to_path_buf),
        deny_paths: vec![],
        deny_sockets: vec![daemon.clone()],
        extra_write: vec![],
        read: vec![],
    };
    let proxy = BridgeProxy::start(daemon.clone(), AGENT.into()).unwrap();
    let sb = mlc_claude_code::ClaudeSandbox { bridge_dir: Some(proxy.dir().to_path_buf()), ..sb };
    let out = tokio::process::Command::new("/usr/bin/sandbox-exec")
        .arg("-p")
        .arg(mlc_claude_code::claude_profile(&sb))
        .arg("/usr/bin/python3")
        .arg("-c")
        .arg("import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); print('connected')")
        .arg(proxy.socket_path())
        .output()
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("connected"), "{out:?}");
}
