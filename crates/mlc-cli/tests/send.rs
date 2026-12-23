//! `mlc send` against a real daemon: it says who did not get the message, and its exit code tells scripts.
//!
//! Everything lives in a temp dir (`MLC_HOME`, `HOME`), sub-zero is a fake that says hello, and the daemon runs in this
//! process, without sandbox and network. One test function: `MLC_HOME` is process-wide.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(60);

fn fake_subzero(sock: PathBuf) {
    use mlc_protocol::subzero::*;
    let listener = tokio::net::UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut rd, mut wr) = s.into_split();
                while let Ok(Some(f)) = wire::read_frame::<_, SzClientFrame>(&mut rd).await {
                    let result = match f.request {
                        SzRequest::Hello { .. } => Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fake".into(), build: None }),
                        _ => Ok(SzResponse::Ok),
                    };
                    if wire::write_frame(&mut wr, &SzServerFrame::Response { id: f.id, result }).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
}

/// (exit code, stdout, stderr)
async fn mlc(home: &Path, socket: &Path, args: &[&str]) -> (i32, String, String) {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.current_dir(home).env("MLC_HOME", home).env("HOME", home).env("NO_COLOR", "1").env("MLC_SUBZERO", "inproc");
    c.env("MLC_SUBZERO_SOCKET", home.join("sz.sock")).env_remove("MLC_SOCKET").arg("--socket").arg(socket).args(args).kill_on_drop(true);
    let o = tokio::time::timeout(WAIT, c.output()).await.expect("mlc ends").unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

async fn agent(c: &Client, category: CategoryId, name: &str) -> AgentInfo {
    let spec = AgentSpec {
        name: name.into(),
        provider: "custom:mock".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    match c.call(Request::SpawnAgent { category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_to_an_agent_that_is_off_is_not_called_sent() {
    let dir = tempfile::Builder::new().prefix("mlcsend").tempdir().unwrap();
    let home = dir.path();
    // SAFETY: the only test of this binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.join("h")) };
    let root = home.join("proj");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    fake_subzero(home.join("sz.sock"));
    let mut cfg = DaemonConfig::with_data_dir(home.join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.claude_binary = Some(home.join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "send-test").await.unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root }).await.unwrap() else { panic!() };
    let (_ann, bob) = (agent(&c, cat.id, "ann").await, agent(&c, cat.id, "bob").await);
    let socket = d.socket_path().to_path_buf();
    let send = |args: &'static [&'static str]| mlc(home, &socket, args);

    let (code, out, err) = send(&["send", "@bob", "hello"]).await;
    assert!(code == 0 && out.starts_with("sent to demo/#bob (msg_") && err.is_empty(), "{code} {out} {err}");

    c.agent_off(bob.id, true).await.unwrap();
    let (code, out, err) = send(&["send", "@bob", "are you there?"]).await;
    assert_eq!(code, 3, "{out} {err}");
    assert!(out.starts_with("not delivered, only kept in demo/#bob (msg_") && !out.contains("sent"), "{out}");
    for say in ["bob is offline and did not get this message", "`mlc agent on @bob`", "send it again"] {
        assert!(err.contains(say), "{say}: {err}");
    }
    // There is no reply to wait for; for scripts it is in the JSON as well.
    let (code, out, _) = send(&["--json", "send", "@bob", "--wait", "and now?"]).await;
    let v: Value = serde_json::from_str(&out).unwrap();
    assert!(code == 3 && v["delivered"] == false && v["message"]["id"].is_string() && v["route"]["type"] == "unavailable", "{code} {v}");
    // Of two, the one that is off is named, and the other one has it.
    let (code, out, err) = send(&["send", "demo/#general", "@ann @bob look at this"]).await;
    assert!(code == 3 && out.starts_with("sent to demo/#general") && err.contains("bob is offline"), "{code} {out} {err}");
    assert!(!err.contains("ann is offline") && err.contains("ann got this message and answers in its own room: mlc tail -f @ann"), "{err}");
    // Nobody has that name, and nobody lives there.
    let (code, _, err) = send(&["send", "demo/#general", "@bbo thanks"]).await;
    assert!(code == 3 && err.contains("No agent called @bbo in demo"), "{code} {err}");
    // A note for nobody is a note.
    let (code, out, err) = send(&["send", "demo/#general", "lunch was good"]).await;
    assert!(code == 0 && out.starts_with("sent to demo/#general") && err.is_empty(), "{code} {out} {err}");

    // What it said to do works.
    let (code, ..) = send(&["agent", "on", "@bob"]).await;
    assert_eq!(code, 0);
    let (code, out, err) = send(&["send", "@bob", "are you there?"]).await;
    assert!(code == 0 && out.starts_with("sent to demo/#bob") && err.is_empty(), "{code} {out} {err}");
    // A name in the text sends it to that agent alone, also out of another agent's room. Both are said, and nothing waits
    // for an answer that cannot come (it waited for ten minutes).
    let (code, out, err) = send(&["send", "@bob", "--wait", "give your notes to @ann"]).await;
    assert!(code == 0 && out.starts_with("sent to demo/#bob (msg_"), "{code} {out} {err}");
    assert!(err.contains("ann got this message and answers in its own room"), "{err}");
    assert!(err.contains("bob did not") && err.contains("without the @"), "{err}");
    // With both named, the one who lives there answers there.
    let (code, out, err) = send(&["send", "@bob", "--wait", "@bob @ann hello"]).await;
    assert!(code == 0 && out.contains("echo:") && err.contains("ann got this message") && !err.contains("bob did not"), "{code} {out} {err}");
    // One that was let go does not come back that way.
    c.call(Request::FireAgent { agent: bob.id, reason: None }).await.unwrap();
    let (code, _, err) = send(&["send", "demo/#general", "@bob come back"]).await;
    assert!(code == 3 && err.contains("`mlc agent rehire @bob`") && !err.contains("agent on"), "{code} {err}");
}
