//! A merge that needs a decision through the daemon (docs/VCS_FINGERPRINT_PLAN.md
//! §5): `Merge` answers with the files that wait, the target does not move,
//! and nothing is written into any file.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::json;
use std::sync::Arc;

async fn call(c: &Client, req: Request) -> Response { c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

async fn head(c: &Client, category: CategoryId, branch: &str) -> ChangesetId {
    match call(c, Request::Log { category, branch: Some(branch.into()), limit: 1 }).await {
        Response::Log(l) => l[0].id,
        other => panic!("{other:?}"),
    }
}

async fn tool(c: &Client, agent: AgentId, name: &str, input: serde_json::Value) -> ToolOutput {
    match call(c, Request::InvokeTool { agent, name: name.into(), input }).await {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_conflicting_merge_waits_and_leaves_the_target_alone() {
    let home = tempfile::Builder::new().prefix("mlcmerge").tempdir().unwrap();
    // SAFETY: single-test binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let project = home.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("notes.txt"), "base\n").unwrap();

    let mut cfg = DaemonConfig::with_data_dir(home.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.claude_binary = Some(home.path().join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "merge-test").await.unwrap();

    let Response::Category(cat) = call(&c, Request::CreateCategory { name: "merge".into(), root: project.clone() }).await else {
        panic!("category")
    };
    let mut agents = Vec::new();
    for (name, text) in [("Ann", "ann\n"), ("Bob", "bob\n")] {
        let spec = AgentSpec {
            name: name.into(),
            provider: "custom:mock".parse().unwrap(),
            model: String::new(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let Response::Agent(agent) =
            call(&c, Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None })
                .await
        else {
            panic!("agent")
        };
        let o = tool(&c, agent.id, "write_file", json!({"path": "notes.txt", "content": text})).await;
        assert!(!o.is_error, "{o:?}");
        let o = tool(&c, agent.id, "commit", json!({"message": format!("{name}'s note")})).await;
        assert!(!o.is_error, "{o:?}");
        agents.push(agent);
    }

    let Response::Merged { head: first, conflicts, merge } =
        call(&c, Request::Merge { category: cat.id, branch: agents[0].branch.clone(), into: None }).await
    else {
        panic!("merged")
    };
    assert!(conflicts.is_empty() && merge.is_none());
    assert_eq!(head(&c, cat.id, "main").await, first);

    // Both changed the same line: the merge waits for a decision.
    for _ in 0..2 {
        let Response::Merged { head: h, conflicts, merge } =
            call(&c, Request::Merge { category: cat.id, branch: agents[1].branch.clone(), into: None }).await
        else {
            panic!("merged")
        };
        assert_eq!(conflicts, vec!["notes.txt".to_string()]);
        assert!(merge.is_some(), "the answer names the waiting merge");
        assert_eq!(h, first, "main did not move");
        assert_eq!(head(&c, cat.id, "main").await, first);
    }
    d.shutdown().await;

    // The decision waits on disk; main holds no conflict markers.
    let repo = mlc_vcs::Repo::init_or_open(DaemonConfig::with_data_dir(home.path().join("h")).vcs_dir(cat.id)).unwrap();
    assert_eq!(repo.read_file(&first, "notes.txt").unwrap(), b"ann\n");
    let pending = repo.pending_merges().unwrap();
    assert_eq!(pending.len(), 1, "asking twice does not open a second merge");
    assert_eq!(pending[0].unresolved(), vec!["notes.txt".to_string()]);
}
