//! Memory through the daemon (docs/specs/memory-retrieval.md): human and
//! agent writes and their provenance, the per-agent-session dedupe and its
//! end, staleness against the branch the reader works on, project scoping,
//! review, and alias proposals.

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

async fn tool(c: &Client, agent: AgentId, name: &str, input: serde_json::Value) -> ToolOutput {
    match call(c, Request::InvokeTool { agent, name: name.into(), input }).await {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

async fn search(c: &Client, category: CategoryId, q: &str) -> MemoryResultGroup {
    match call(c, Request::MemorySearch { category: Some(category), queries: vec![q.into()], limit: 0, current: None }).await {
        Response::MemoryResults(mut r) => r.groups.remove(0),
        other => panic!("{other:?}"),
    }
}

async fn get(c: &Client, id: MemoryId) -> MemoryRecord {
    match call(c, Request::MemoryGet { id }).await {
        Response::MemoryRecord(r) => r,
        other => panic!("{other:?}"),
    }
}

async fn seen(c: &Client, agent: AgentId) -> Vec<MemoryId> {
    match call(c, Request::MemorySeen { agent }).await {
        Response::MemoryIds(v) => v,
        other => panic!("{other:?}"),
    }
}

fn saved_id(o: &ToolOutput) -> MemoryId {
    assert!(!o.is_error, "{o:?}");
    let id = o.output.split_whitespace().nth(1).expect("Saved <id> …");
    id.parse().unwrap_or_else(|_| panic!("{}", o.output))
}

#[tokio::test]
async fn memory_through_the_daemon() {
    let home = tempfile::Builder::new().prefix("mlcmem").tempdir().unwrap();
    // SAFETY: single-test binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let project = home.path().join("proj");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::create_dir_all(project.join("docs")).unwrap();
    std::fs::write(project.join("src/db.rs"), "pub fn open() {}\n").unwrap();
    std::fs::write(
        project.join("docs/DECISIONS.md"),
        "# Decisions\n\n## 1. Write-ahead log (WAL) for the store\n\nWe use the WAL.\n\n## 2. Plain text exports\n",
    )
    .unwrap();
    let other_project = home.path().join("other");
    std::fs::create_dir_all(&other_project).unwrap();
    std::fs::write(other_project.join("x.txt"), "x\n").unwrap();

    let data = home.path().join("h");
    let mut cfg = DaemonConfig::with_data_dir(&data);
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.claude_binary = Some(home.path().join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "memory-test").await.unwrap();

    let Response::Category(cat) = call(&c, Request::CreateCategory { name: "mem".into(), root: project.clone() }).await else {
        panic!("category")
    };
    let Response::Category(other) = call(&c, Request::CreateCategory { name: "other".into(), root: other_project }).await else {
        panic!("category")
    };
    let spec = AgentSpec {
        name: "Mocky".into(),
        provider: "custom:mock".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
    };
    let Response::Agent(agent) =
        call(&c, Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await
    else {
        panic!("agent")
    };

    // The daemon offers the memory tools.
    let Response::Tools(defs) = call(&c, Request::ListTools { agent: agent.id }).await else { panic!("tools") };
    assert!(defs.iter().any(|d| d.name == "memory_search"), "{:?}", defs.iter().map(|d| &d.name).collect::<Vec<_>>());

    // ── a human writes: reviewed, provenance = main ──
    let human = |category, title: &str, paths: Vec<String>| NewMemory {
        category,
        kind: MemoryKind::Decision,
        title: title.into(),
        body: "The database runs in WAL mode so readers never block the writer.".into(),
        tags: vec!["store".into()],
        paths,
        ..Default::default()
    };
    let Response::MemoryRecord(wal) =
        call(&c, Request::MemoryWrite { record: human(Some(cat.id), "Database journal mode", vec!["src/db.rs".into()]) }).await
    else {
        panic!("write")
    };
    assert!(!wal.needs_review && wal.author == Author::Human);
    assert_eq!(wal.pins.len(), 1);
    assert!(wal.changeset.is_some(), "provenance: the project's current change");
    let Response::MemoryRecord(global) = call(&c, Request::MemoryWrite { record: human(None, "Database backups nightly", vec![]) }).await
    else {
        panic!("write")
    };
    let Response::MemoryRecord(elsewhere) =
        call(&c, Request::MemoryWrite { record: human(Some(other.id), "Database in the other project", vec![]) }).await
    else {
        panic!("write")
    };
    // Global records can't pin project files; unknown paths are refused.
    let e = c.call(Request::MemoryWrite { record: human(None, "x", vec!["src/db.rs".into()]) }).await.map_err(rpc).unwrap_err();
    assert_eq!(e.code, ErrorCode::BadRequest, "{e}");
    let e = c.call(Request::MemoryWrite { record: human(Some(cat.id), "x", vec!["nope.rs".into()]) }).await.map_err(rpc).unwrap_err();
    assert!(e.message.contains("not committed"), "{e}");

    // ── an agent writes: flagged for review, provenance = its branch ──
    let o = tool(
        &c,
        agent.id,
        "memory_write",
        json!({"title": "Open the database once", "body": "Database handle is shared; open() is called at start.", "kind": "constraint",
               "paths": ["src/db.rs"], "depends_on": [format!("{:?}", wal.id)]}),
    )
    .await;
    let mine = get(&c, saved_id(&o)).await;
    assert!(mine.needs_review, "agent writes to the searchable tier are reviewed");
    assert_eq!(mine.author, Author::Agent(agent.id));
    assert_eq!(mine.session, Some(agent.room));
    assert_eq!(mine.depends_on, [wal.id]);
    assert_eq!(mine.pins[0].version, wal.pins[0].version, "same content, same version");
    // Its own write counts as sent in this session.
    assert_eq!(seen(&c, agent.id).await, [mine.id]);

    // Unindexed notes are not flagged and never searched.
    let o = tool(&c, agent.id, "memory_write", json!({"title": "Database scratch notes", "body": "long notes", "tier": "unindexed"})).await;
    let note = get(&c, saved_id(&o)).await;
    assert!(!note.needs_review && note.tier == MemoryTier::Unindexed);

    // Refusals: uncommitted path, a link into another project, another project's scope.
    std::fs::write(agent.workdir.join("src/new.rs"), "x").unwrap();
    let o = tool(&c, agent.id, "memory_write", json!({"title": "t", "paths": ["src/new.rs"]})).await;
    assert!(o.is_error && o.output.contains("not committed"), "{o:?}");
    let o = tool(&c, agent.id, "memory_write", json!({"title": "t", "derived_from": [format!("{:?}", elsewhere.id)]})).await;
    assert!(o.is_error && o.output.contains("another project"), "{o:?}");
    let o = tool(&c, agent.id, "memory_get", json!({"id": format!("{:?}", elsewhere.id)})).await;
    assert!(o.is_error && o.output.contains("not found"), "{o:?}");

    // ── search: project + global; the UI and the agent see the same records ──
    let ui = search(&c, cat.id, "database").await;
    let ids: Vec<MemoryId> = ui.hits.iter().map(|h| h.id).collect();
    assert!(ids.contains(&wal.id) && ids.contains(&global.id) && ids.contains(&mine.id), "{ui:?}");
    assert!(!ids.contains(&elsewhere.id) && !ids.contains(&note.id), "{ui:?}");
    assert!(ui.hits.iter().all(|h| !h.stale), "{ui:?}");
    assert!(ui.already_seen.is_empty(), "a person's search has no session");

    let o = tool(&c, agent.id, "memory_search", json!({"query": "database"})).await;
    assert!(!o.is_error, "{o:?}");
    for id in &ids {
        assert!(o.output.contains(&format!("{id:?}")), "{id:?} in {}", o.output);
    }
    // The agent's own record was already sent: listed by id only.
    assert!(o.output.contains(&format!("already sent this session: {:?}", mine.id)), "{}", o.output);
    // A second identical search sends nothing in full again.
    let o = tool(&c, agent.id, "memory_search", json!({"query": "database"})).await;
    assert!(!o.output.contains("[decision]"), "{}", o.output);
    // Everything it received or wrote (incl. its unindexed note).
    assert_eq!(seen(&c, agent.id).await.len(), ids.len() + 1);

    // ── staleness follows the reader's branch ──
    std::fs::remove_file(agent.workdir.join("src/new.rs")).unwrap();
    assert!(!tool(&c, agent.id, "write_file", json!({"path": "src/db.rs", "content": "pub fn open_once() {}\n"})).await.is_error);
    assert!(!tool(&c, agent.id, "commit", json!({"message": "open once"})).await.is_error);
    // A record pinned on main after the agent changed the file on its branch.
    let Response::MemoryRecord(limit) =
        call(&c, Request::MemoryWrite { record: human(Some(cat.id), "Journal size limit", vec!["src/db.rs".into()]) }).await
    else {
        panic!("write")
    };
    let ui = search(&c, cat.id, "journal").await;
    assert!(ui.hits.iter().any(|h| h.id == limit.id) && ui.hits.iter().all(|h| !h.stale), "main still has it: {ui:?}");
    let o = tool(&c, agent.id, "memory_search", json!({"query": "journal"})).await;
    assert!(o.output.contains(&format!("{:?} [decision] Journal size limit  (STALE: src/db.rs changed since", limit.id)), "{}", o.output);
    // Stale records are still returned (and the full record is one call away).
    let o = tool(&c, agent.id, "memory_get", json!({"id": format!("{:?}", wal.id)})).await;
    assert!(!o.is_error && o.output.contains("about: src/db.rs (version"), "{o:?}");

    // ── review ──
    let Response::MemoryRecord(r) = call(&c, Request::MemoryReview { id: mine.id }).await else { panic!("review") };
    assert!(!r.needs_review);

    // ── alias proposals: a file next to aliases.toml, never aliases.toml ──
    let Response::MemoryAliasProposal { path, entries } = call(&c, Request::MemorySeedAliases { category: Some(cat.id) }).await
    else {
        panic!("seed")
    };
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(entries >= 1 && text.contains("wal"), "{text}");
    let memory_dir = data.join("memory").canonicalize().unwrap();
    assert!(path.canonicalize().unwrap().starts_with(&memory_dir), "{}", path.display());
    assert!(!memory_dir.join("aliases.toml").exists());

    // ── the session ends with the agent ──
    call(&c, Request::StopAgent { id: agent.id }).await;
    assert!(seen(&c, agent.id).await.is_empty());

    d.shutdown().await;
}
