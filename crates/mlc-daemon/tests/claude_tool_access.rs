//! Claude Code agents reach only the tools offered to them over MCP: the
//! internal `bash`/`write_file`/`edit_file` tools would bypass Claude Code's
//! permission flow (and the per-command sandbox decisions made there).
//! `read_file` is offered: it only reads, and it reads what Claude Code's own
//! Read cannot (attachments, audio, office files).

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcta").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

#[tokio::test]
async fn invoke_tool_is_limited_to_the_offered_tools() {
    let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.checkpoint_interval = Duration::from_millis(200);
    cfg.claude_binary = Some(dir.path().join("no-claude-here"));
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(daemon.socket_path(), "t").await.unwrap();

    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project.clone() }).await.unwrap()
    else {
        panic!()
    };
    let spec = AgentSpec {
        name: "cc".into(),
        provider: ProviderId::ClaudeCode,
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) = c
        .call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None })
        .await
        .unwrap()
    else {
        panic!()
    };

    let marker = dir.path().join("pwned");
    for (name, input) in [
        ("bash", json!({"command": format!("touch {}", marker.display())})),
        ("write_file", json!({"path": "x.txt", "content": "x"})),
        ("edit_file", json!({"path": "src/lib.rs", "old_string": "f", "new_string": "g"})),
    ] {
        let r = c.call(Request::InvokeTool { agent: agent.id, name: name.into(), input }).await;
        match r {
            Err(e) => assert!(e.to_string().contains("not available"), "{name}: {e}"),
            Ok(other) => panic!("{name} ran: {other:?}"),
        }
    }
    assert!(!marker.exists());
    // The working copy is as it was: read through the offered read_file.
    let r = c.call(Request::InvokeTool { agent: agent.id, name: "read_file".into(), input: json!({"path": "src/lib.rs"}) }).await.unwrap();
    let Response::ToolOutput(out) = r else { panic!("{r:?}") };
    assert!(!out.is_error && out.output.contains("pub fn f() {}"), "{out:?}");
    let r = c.call(Request::InvokeTool { agent: agent.id, name: "vcs_status".into(), input: json!({}) }).await.unwrap();
    assert!(matches!(r, Response::ToolOutput(_)), "{r:?}");
    daemon.shutdown().await;
}
