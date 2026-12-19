//! A soul is stored clean and capped, and an agent starts without one (docs/specs/providers.md, souls).

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::manage::AgentPatch;
use mlc_protocol::tuning::{AgentTuning, SOUL_MAX_CHARS};
use mlc_protocol::*;
use std::sync::OnceLock;

fn home() -> &'static std::path::Path {
    static HOME: OnceLock<std::path::PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcsoul").tempdir().unwrap().keep().canonicalize().unwrap();
        // SAFETY: set once, before any daemon of this test binary starts.
        unsafe {
            std::env::set_var("MLC_HOME", dir.join("mlc"));
            std::env::set_var("MLC_SHELL_HOME", &dir);
            std::env::set_var("HOME", &dir);
        }
        dir
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_soul_is_cleaned_and_capped_when_stored_and_a_new_agent_has_none() {
    let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
    cfg.token_store = Some(std::sync::Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.claude_binary = Some(dir.path().join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "soul").await.expect("client connects");

    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "poet".into(),
        provider: ProviderId::Custom("mock".into()),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(a) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    assert_eq!(a.spec.tuning.soul, None, "no default soul");

    // 5000 characters, with a bell and an escape sequence inside, behind blanks.
    let dirty = format!("   Dry wit.\u{0007}\u{001b}[31m{}  ", "x".repeat(5000));
    let patch = AgentPatch { tuning: Some(AgentTuning { soul: Some(dirty), ..Default::default() }), ..Default::default() };
    let Response::Agent(a) = c.call(Request::UpdateAgent { id: a.id, patch }).await.unwrap() else { panic!() };
    let soul = a.spec.tuning.soul.expect("stored");
    assert_eq!(soul.chars().count(), SOUL_MAX_CHARS);
    assert!(soul.starts_with("Dry wit.[31m") && !soul.chars().any(|ch| ch.is_control() && ch != '\n' && ch != '\t'));

    // Blank means none.
    let patch = AgentPatch { tuning: Some(AgentTuning { soul: Some(" \n\t ".into()), ..Default::default() }), ..Default::default() };
    let Response::Agent(a) = c.call(Request::UpdateAgent { id: a.id, patch }).await.unwrap() else { panic!() };
    assert_eq!(a.spec.tuning.soul, None);
}
