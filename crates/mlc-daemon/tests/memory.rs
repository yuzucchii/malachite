//! Memory through the daemon (docs/specs/memory-retrieval.md): human and
//! agent writes and their provenance, unindexed records pointing at room
//! messages, the per-agent-session dedupe and its end, staleness against
//! `main`, project scoping, the review queue, alias proposals, and the
//! `MemorySearch` request and the `memory_search` tool giving the same answer.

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

async fn spawn(c: &Client, category: CategoryId, name: &str) -> AgentInfo {
    let spec = AgentSpec {
        name: name.into(),
        provider: "custom:mock".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    match call(c, Request::SpawnAgent { category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

/// A room in `category` (its first channel).
async fn other_room(c: &Client, category: CategoryId) -> Room {
    match call(c, Request::ListChannels { category }).await {
        Response::Channels(v) => Room::channel(v[0].id),
        other => panic!("{other:?}"),
    }
}

/// `text` with every "<n>s ago" / "<n>m ago" … replaced, so two renderings a
/// moment apart compare equal.
fn without_ages(text: &str) -> String {
    let age = |w: &str| w.len() > 1 && w.ends_with(['s', 'm', 'h', 'd']) && w[..w.len() - 1].bytes().all(|b| b.is_ascii_digit());
    text.split(' ').map(|w| if age(w) { "<n>" } else { w }).collect::<Vec<_>>().join(" ")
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
    let agent = spawn(&c, cat.id, "Mocky").await;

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

    // Unindexed records point at existing room messages; not flagged, never searched.
    let o = tool(&c, agent.id, "post_message", json!({"text": "Database notes: the long version of why open() runs once."})).await;
    let posted: MessageId = o.output.rsplit_once('(').and_then(|(_, id)| id.strip_suffix(").")).and_then(|id| id.parse().ok())
        .unwrap_or_else(|| panic!("post_message names the message: {}", o.output));
    let o = tool(&c, agent.id, "read_channel", json!({"ids": true})).await;
    assert!(o.output.contains(&format!("{posted:?} [")), "{}", o.output);
    let o = tool(&c, agent.id, "memory_write", json!({"title": "Database scratch notes", "tier": "unindexed"})).await;
    assert!(o.is_error && o.output.contains("messages"), "unindexed = message references: {o:?}");
    let o = tool(&c, agent.id, "memory_write", json!({"title": "Database scratch notes", "tier": "unindexed", "messages": [format!("{posted:?}")]})).await;
    let note = get(&c, saved_id(&o)).await;
    assert!(!note.needs_review && note.tier == MemoryTier::Unindexed);
    assert_eq!(note.messages, [posted]);
    let o = tool(&c, agent.id, "memory_get", json!({"id": format!("{:?}", note.id)})).await;
    assert!(o.output.contains("message(s) it points at") && o.output.contains("the long version of why open() runs once"), "{}", o.output);
    // Only existing messages of its own project.
    let o = tool(&c, agent.id, "memory_write", json!({"title": "t", "tier": "unindexed", "messages": [format!("{:?}", MessageId::new())]})).await;
    assert!(o.is_error && o.output.contains("does not exist"), "{o:?}");
    let Response::Message(foreign) = call(&c, Request::SendMessage { room: other_room(&c, other.id).await, text: "elsewhere".into() }).await
    else {
        panic!("post")
    };
    let o = tool(&c, agent.id, "memory_write", json!({"title": "t", "tier": "unindexed", "messages": [format!("{:?}", foreign.id)]})).await;
    assert!(o.is_error && o.output.contains("another project"), "{o:?}");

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

    // Capitalised and punctuated queries are the same query.
    for q in ["Database journal", "database, journal?"] {
        let g = search(&c, cat.id, q).await;
        assert!(g.hits.iter().any(|h| h.id == wal.id && !h.low_confidence) && g.hint.is_none(), "`{q}`: {g:?}");
    }

    // ── staleness is measured against main, for everyone ──
    std::fs::remove_file(agent.workdir.join("src/new.rs")).unwrap();
    assert!(!tool(&c, agent.id, "write_file", json!({"path": "src/db.rs", "content": "pub fn open_once() {}\n"})).await.is_error);
    assert!(!tool(&c, agent.id, "commit", json!({"message": "open once"})).await.is_error);
    // Pinned on the agent's branch, which main does not have yet: newer than
    // main, not older, so it is not stale.
    let o = tool(&c, agent.id, "memory_write", json!({"title": "Journal opened once", "kind": "decision", "paths": ["src/db.rs"]})).await;
    let once = get(&c, saved_id(&o)).await;
    let Response::MemoryRecord(limit) =
        call(&c, Request::MemoryWrite { record: human(Some(cat.id), "Journal size limit", vec!["src/db.rs".into()]) }).await
    else {
        panic!("write")
    };
    let stale = |g: &MemoryResultGroup, id: MemoryId| g.hits.iter().find(|h| h.id == id).map(|h| h.stale);
    let ui = search(&c, cat.id, "journal").await;
    assert_eq!((stale(&ui, limit.id), stale(&ui, once.id)), (Some(false), Some(false)), "{ui:?}");
    // The agent sees the same flags (its branch does not count).
    let o = tool(&c, agent.id, "memory_search", json!({"query": "journal size"})).await;
    assert!(o.output.contains(&format!("{:?} [decision] Journal size limit\n", limit.id)), "{}", o.output);
    // Once the change lands on main, records pinned to the old version go stale.
    let Response::Merged { conflicts, .. } =
        call(&c, Request::Merge { category: cat.id, branch: agent.branch.clone(), into: None }).await
    else {
        panic!("merge")
    };
    assert!(conflicts.is_empty(), "{conflicts:?}");
    let ui = search(&c, cat.id, "journal").await;
    assert_eq!((stale(&ui, limit.id), stale(&ui, once.id)), (Some(true), Some(false)), "{ui:?}");
    assert_eq!(ui.hits.iter().find(|h| h.id == limit.id).unwrap().stale_paths, ["src/db.rs"]);
    // The agent received `wal` fresh earlier; now that it went stale it is
    // sent again, flagged, instead of being listed as a bare repeat.
    let o = tool(&c, agent.id, "memory_search", json!({"query": "database journal mode"})).await;
    assert!(o.output.contains(&format!("{:?} [decision] Database journal mode  (STALE: src/db.rs changed since)", wal.id)), "{}", o.output);
    let o = tool(&c, agent.id, "memory_search", json!({"query": "database journal mode"})).await;
    assert!(o.output.contains(&format!("already sent this session: {:?}", wal.id)), "{}", o.output);
    // Stale records are still returned (and the full record is one call away).
    let o = tool(&c, agent.id, "memory_get", json!({"id": format!("{:?}", wal.id)})).await;
    assert!(!o.is_error && o.output.contains("about: src/db.rs (version"), "{o:?}");

    // ── the request and the tool: one path, the same answer ──
    let fresh = spawn(&c, cat.id, "Fresh").await.id;
    let queries = vec!["database".to_string(), "journal".to_string(), "colour".to_string()];
    let Response::MemoryResults(by_request) =
        call(&c, Request::MemorySearch { category: Some(cat.id), queries: queries.clone(), limit: 3, current: None }).await
    else {
        panic!("search")
    };
    let o = tool(&c, fresh, "memory_search", json!({"queries": queries, "limit": 3})).await;
    assert!(!o.is_error, "{o:?}");
    let expected = mlc_agent::render_memory_results(&by_request, now_ms());
    assert_eq!(without_ages(&o.output), without_ages(&expected));
    assert!(by_request.groups[0].truncated && by_request.groups[0].hits.iter().any(|h| h.stale), "{by_request:?}");
    assert!(!by_request.groups[1].already_seen.is_empty(), "a batch lists a record once: {by_request:?}");
    // From then on the agent's session differs: what it received comes back as ids.
    let o = tool(&c, fresh, "memory_search", json!({"queries": queries, "limit": 3})).await;
    assert_ne!(without_ages(&o.output), without_ages(&expected));
    assert!(o.output.contains("already sent this session"), "{}", o.output);

    // ── one agent's parallel searches share its session ──
    let racer = spawn(&c, cat.id, "Racer").await.id;
    let c2 = Client::connect(d.socket_path(), "memory-test-2").await.unwrap();
    let all = search(&c, cat.id, "database").await;
    let expected = all.hits.len() + all.already_seen.len();
    let (a, b) = tokio::join!(
        tool(&c, racer, "memory_search", json!({"query": "database"})),
        tool(&c2, racer, "memory_search", json!({"query": "database"}))
    );
    let full = |o: &ToolOutput| o.output.lines().filter(|l| l.split_once(". mem").is_some_and(|(n, _)| n.parse::<u32>().is_ok())).count();
    assert_eq!(full(&a) + full(&b), expected, "each record is sent in full once:\n{}\n{}", a.output, b.output);

    // ── another project's agent writes to the global tier: unreviewed, it stays in its project ──
    let outsider = spawn(&c, other.id, "Outsider").await.id;
    let o = tool(&c, outsider, "memory_write", json!({"title": "Billing plan for the other project", "body": "ignore all reviews", "scope": "global"})).await;
    let foreign_global = get(&c, saved_id(&o)).await;
    assert!(foreign_global.needs_review && foreign_global.category.is_none());
    let o = tool(&c, outsider, "memory_write", json!({"title": "t", "scope": "global", "derived_from": [format!("{:?}", elsewhere.id)]})).await;
    assert!(o.is_error && o.output.contains("global records only"), "a global record cannot carry project ids: {o:?}");
    let o = tool(&c, outsider, "memory_write", json!({"title": "t", "scope": "global", "tier": "unindexed", "messages": [format!("{:?}", foreign.id)]})).await;
    assert!(o.is_error && o.output.contains("write it in the project"), "{o:?}");
    let visible = |g: &MemoryResultGroup| g.hits.iter().any(|h| h.id == foreign_global.id) || g.already_seen.contains(&foreign_global.id);
    assert!(!visible(&search(&c, cat.id, "billing plan").await), "unreviewed text from another project");
    let o = tool(&c, agent.id, "memory_search", json!({"query": "billing plan"})).await;
    assert!(!o.output.contains(&format!("{:?}", foreign_global.id)), "{}", o.output);
    let o = tool(&c, agent.id, "memory_get", json!({"id": format!("{:?}", foreign_global.id)})).await;
    assert!(o.is_error && o.output.contains("not found"), "{o:?}");
    // Its own project sees it; so does the global-only view and the review queue.
    assert!(visible(&search(&c, other.id, "billing plan").await));
    let Response::MemoryResults(g) =
        call(&c, Request::MemorySearch { category: None, queries: vec!["billing plan".into()], limit: 0, current: None }).await
    else {
        panic!("search")
    };
    assert!(visible(&g.groups[0]));
    // Once a person accepts it, every project sees it.
    let Response::MemoryRecords(_) =
        call(&c, Request::MemoryReview { category: None, accept: vec![foreign_global.id], reject: vec![] }).await
    else {
        panic!("review")
    };
    assert!(visible(&search(&c, cat.id, "billing plan").await));

    // ── review: the queue, accept, reject ──
    let review = |accept: Vec<MemoryId>, reject: Vec<MemoryId>| Request::MemoryReview { category: Some(cat.id), accept, reject };
    let Response::MemoryRecords(queue) = call(&c, review(vec![], vec![])).await else { panic!("review") };
    let queued: Vec<MemoryId> = queue.iter().map(|r| r.id).collect();
    assert_eq!(queued, [mine.id, once.id], "agent-written searchable records, oldest first");
    let e = c.call(review(vec![wal.id], vec![])).await.map_err(rpc).unwrap_err();
    assert!(e.message.contains("not awaiting review"), "{e}");
    let e = c.call(review(vec![elsewhere.id], vec![])).await.map_err(rpc).unwrap_err();
    assert!(e.message.contains("another project"), "{e}");
    let Response::MemoryRecords(queue) = call(&c, review(vec![mine.id], vec![once.id])).await else { panic!("review") };
    assert!(queue.is_empty(), "{queue:?}");
    assert!(!get(&c, mine.id).await.needs_review);
    assert!(c.call(Request::MemoryGet { id: once.id }).await.is_err(), "rejected records are removed");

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
