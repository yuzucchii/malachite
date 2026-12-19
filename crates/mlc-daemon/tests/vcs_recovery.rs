//! Recovery expressed as intent (docs/VCS_GC_PLAN.md §3.1) through the
//! daemon: `VcsUndo` (incl. a live agent's working copy following the undo),
//! `DeletedBranches` and `RecoverBranch`, and their user-facing errors.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::json;
use std::sync::Arc;

fn rpc(e: mlc_client::ClientError) -> RpcError {
    match e {
        mlc_client::ClientError::Rpc(e) => e,
        other => panic!("{other}"),
    }
}

async fn call(c: &Client, req: Request) -> Response { c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

async fn log(c: &Client, category: CategoryId, branch: &str) -> Vec<ChangesetInfo> {
    match call(c, Request::Log { category, branch: Some(branch.into()), limit: 50 }).await {
        Response::Log(l) => l,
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
async fn undo_deleted_and_recover() {
    let home = tempfile::Builder::new().prefix("mlcundo").tempdir().unwrap();
    // SAFETY: single-test binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let project = home.path().join("proj");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();

    let mut cfg = DaemonConfig::with_data_dir(home.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.claude_binary = Some(home.path().join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "undo-test").await.unwrap();

    let Response::Category(cat) = call(&c, Request::CreateCategory { name: "undo".into(), root: project.clone() }).await else {
        panic!("category")
    };
    let spec = AgentSpec {
        name: "Mocky".into(),
        provider: "custom:mock".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) =
        call(&c, Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await
    else {
        panic!("agent")
    };

    // Two changes on the agent's branch.
    for (n, text) in [(1, "one"), (2, "two")] {
        let o = tool(&c, agent.id, "write_file", json!({"path": "notes.txt", "content": text})).await;
        assert!(!o.is_error, "{o:?}");
        let o = tool(&c, agent.id, "commit", json!({"message": format!("note {n}")})).await;
        assert!(!o.is_error, "{o:?}");
    }
    let before = log(&c, cat.id, &agent.branch).await;
    assert_eq!(before[0].message, "note 2");

    // A dirty working copy refuses the undo (the undone change would come back on its next commit).
    std::fs::write(agent.workdir.join("scratch.txt"), "wip").unwrap();
    let e = c.call(Request::VcsUndo { category: cat.id, branch: Some(agent.branch.clone()) }).await.map(|_| ()).map_err(rpc).unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict, "{e}");
    assert!(e.message.contains("uncommitted changes"), "{e}");
    std::fs::remove_file(agent.workdir.join("scratch.txt")).unwrap();

    // Clean: the branch goes back one change and the working copy follows.
    let Response::Undone { head } = call(&c, Request::VcsUndo { category: cat.id, branch: Some(agent.branch.clone()) }).await else {
        panic!("undone")
    };
    assert_eq!(head.id, before[1].id);
    assert_eq!(head.message, "note 1");
    assert_eq!(std::fs::read_to_string(agent.workdir.join("notes.txt")).unwrap(), "one");
    let o = tool(&c, agent.id, "vcs_status", json!({})).await;
    assert!(!o.is_error && !o.output.contains("notes.txt"), "the working copy is clean at the new head: {o:?}");

    // main (default branch): undo the merge of the agent's branch.
    let main_before = log(&c, cat.id, "main").await;
    let Response::Merged { head: merged, .. } = call(&c, Request::Merge { category: cat.id, branch: agent.branch.clone(), into: None }).await
    else {
        panic!("merged")
    };
    let Response::Undone { head } = call(&c, Request::VcsUndo { category: cat.id, branch: None }).await else { panic!("undone") };
    assert_ne!(head.id, merged);
    assert_eq!(head.id, main_before[0].id);

    // Unknown branch: a plain message.
    let e = c.call(Request::VcsUndo { category: cat.id, branch: Some("nope".into()) }).await.map(|_| ()).map_err(rpc).unwrap_err();
    assert!(!e.message.to_lowercase().contains("object"), "{e}");

    // Deleted branches: none yet; delete one in-process (no request deletes branches).
    let Response::DeletedBranches(list) = call(&c, Request::DeletedBranches { category: cat.id }).await else { panic!("deleted") };
    assert!(list.is_empty(), "{list:?}");
    let vcs_dir = DaemonConfig::with_data_dir(d.data_dir()).vcs_dir(cat.id);
    let repo = mlc_vcs::Repo::init_or_open(&vcs_dir).unwrap();
    repo.create_branch("experiment", &agent.branch, None).unwrap();
    let exp_head = repo.head("experiment").unwrap();
    repo.delete_branch("experiment").unwrap();

    let Response::DeletedBranches(list) = call(&c, Request::DeletedBranches { category: cat.id }).await else { panic!("deleted") };
    let gone = list.iter().find(|b| b.name == "experiment").unwrap_or_else(|| panic!("listed: {list:?}"));
    assert_eq!(gone.last_change.as_ref().map(|c| c.id), Some(exp_head));

    let Response::BranchRecovered(b) = call(&c, Request::RecoverBranch { category: cat.id, name: " experiment ".into() }).await else {
        panic!("recovered")
    };
    assert_eq!((b.name.as_str(), b.head), ("experiment", exp_head));
    let Response::DeletedBranches(list) = call(&c, Request::DeletedBranches { category: cat.id }).await else { panic!("deleted") };
    assert!(!list.iter().any(|b| b.name == "experiment"), "recovered branches are no longer listed: {list:?}");

    // Errors speak of branches, never of storage.
    let e = c.call(Request::RecoverBranch { category: cat.id, name: "experiment".into() }).await.map(|_| ()).map_err(rpc).unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict, "{e}");
    let e = c.call(Request::RecoverBranch { category: cat.id, name: "never-existed".into() }).await.map(|_| ()).map_err(rpc).unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound, "{e}");
    assert_eq!(e.message, "never-existed can no longer be recovered");
    let e = c.call(Request::RecoverBranch { category: cat.id, name: "  ".into() }).await.map(|_| ()).map_err(rpc).unwrap_err();
    assert_eq!(e.code, ErrorCode::BadRequest, "{e}");

    d.shutdown().await;
}
