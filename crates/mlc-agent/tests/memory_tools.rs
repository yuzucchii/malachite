//! `memory_search`, `memory_get`, `memory_write`: offered only with memory,
//! inputs mapped onto [`AgentEnv`], results rendered compactly.

use anyhow::Result;
use mlc_agent::*;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::json;
use std::path::PathBuf;

/// `memory_search` arguments as received.
type SearchCall = (Vec<String>, u32, Option<MemoryId>);

#[derive(Default)]
struct MemEnv {
    enabled: bool,
    searches: Mutex<Vec<SearchCall>>,
    writes: Mutex<Vec<NewMemory>>,
    result: Mutex<MemorySearchResult>,
    record: Mutex<Option<MemoryRecord>>,
    /// Messages `memory_messages` can return (as if from the agent's project).
    messages: Mutex<Vec<Message>>,
}

#[async_trait::async_trait]
impl AgentEnv for MemEnv {
    fn emit(&self, _: Event) {}
    async fn history(&self, _: &AgentCtx, _: Room, _: u32) -> Result<Vec<Message>> { Ok(self.messages.lock().clone()) }
    async fn check_command(&self, _: &AgentCtx, _: &str) -> PolicyDecision { PolicyDecision::Allow }
    async fn request_permission(&self, _: PermissionRequest) -> PermissionResolution { PermissionResolution::Denied { reason: None } }
    async fn exec(&self, _: &AgentCtx, _: ExecRequest) -> Result<ExecOutput> { unreachable!() }
    async fn search_symbols(&self, _: &AgentCtx, _: &str, _: u32) -> Result<Vec<SymbolHit>> { Ok(vec![]) }
    async fn grep(&self, _: &AgentCtx, _: &str, _: u32) -> Result<Vec<GrepHit>> { Ok(vec![]) }
    async fn repo_map(&self, _: &AgentCtx, _: u32, _: Option<&str>) -> Result<(String, u32)> { Ok((String::new(), 0)) }
    async fn outline(&self, _: &AgentCtx, _: &str) -> Result<Vec<SymbolHit>> { Ok(vec![]) }
    async fn list_channels(&self, _: &AgentCtx) -> Result<Vec<ChannelListing>> { Ok(vec![]) }
    async fn post_message(&self, ctx: &AgentCtx, room: Room, text: &str) -> Result<Message> { Ok(message(ctx, room, text)) }
    async fn vcs_status(&self, _: &AgentCtx) -> Result<Vec<FileChange>> { Ok(vec![]) }
    async fn vcs_diff(&self, _: &AgentCtx, _: Option<&str>) -> Result<Vec<FileChange>> { Ok(vec![]) }
    async fn commit(&self, _: &AgentCtx, _: &str) -> Result<Option<ChangesetInfo>> { Ok(None) }
    async fn delete_file(&self, _: &AgentCtx, _: &str) -> Result<()> { Ok(()) }

    async fn memory_messages(&self, _: &AgentCtx, ids: Vec<MessageId>) -> Result<Vec<Message>> {
        Ok(self.messages.lock().iter().filter(|m| ids.contains(&m.id)).cloned().collect())
    }

    fn has_memory(&self) -> bool { self.enabled }
    async fn memory_search(&self, _: &AgentCtx, q: Vec<String>, limit: u32, current: Option<MemoryId>) -> Result<MemorySearchResult> {
        self.searches.lock().push((q, limit, current));
        Ok(self.result.lock().clone())
    }
    async fn memory_get(&self, _: &AgentCtx, id: MemoryId) -> Result<MemoryRecord> {
        self.record.lock().clone().filter(|r| r.id == id).ok_or_else(|| anyhow::anyhow!("memory record {id} not found"))
    }
    async fn memory_write(&self, ctx: &AgentCtx, n: NewMemory) -> Result<MemoryRecord> {
        self.writes.lock().push(n.clone());
        Ok(record(n.category.or(Some(ctx.category)), &n.title, n.tier != MemoryTier::Unindexed))
    }
}

fn ctx() -> AgentCtx {
    AgentCtx {
        agent: AgentId::new(),
        name: "a".into(),
        category: CategoryId::new(),
        room: Room::channel(ChannelId::new()),
        branch: "agent/a".into(),
        workdir: PathBuf::from("/w"),
        mode: PermissionMode::WorkspaceWrite,
    }
}

fn message(ctx: &AgentCtx, room: Room, text: &str) -> Message {
    Message {
        id: MessageId::new(),
        category: ctx.category,
        room,
        author: Author::Human,
        created_ms: now_ms(),
        parts: vec![Part::Text { text: text.into() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    }
}

fn record(category: Option<CategoryId>, title: &str, needs_review: bool) -> MemoryRecord {
    MemoryRecord {
        id: MemoryId::new(),
        category,
        tier: MemoryTier::Searchable,
        kind: MemoryKind::Decision,
        title: title.into(),
        body: "Because the store is shared.".into(),
        tags: vec!["store".into()],
        author: Author::Human,
        session: None,
        created_ms: now_ms(),
        changeset: Some(ChangesetId([0xab; 32])),
        pins: vec![MemoryPin { path: "src/db.rs".into(), version: "v1".into() }],
        needs_review,
        derived_from: vec![],
        depends_on: vec![],
        messages: vec![],
    }
}

#[test]
fn memory_tools_are_offered_only_with_memory() {
    for name in MEMORY_TOOLS {
        assert!(ALL_TOOLS.contains(name) && EXTERNAL_TOOLS.contains(name), "{name}: Claude Code gets it over MCP too");
    }
    let off = MemEnv::default();
    assert!(agent_tool_defs(&off, false).iter().all(|d| !MEMORY_TOOLS.contains(&d.name.as_str())));
    let on = MemEnv { enabled: true, ..Default::default() };
    for external in [false, true] {
        let defs = agent_tool_defs(&on, external);
        for name in MEMORY_TOOLS {
            assert!(defs.iter().any(|d| d.name == *name), "{name} (external: {external})");
        }
    }
}

#[tokio::test]
async fn without_memory_the_tools_say_so() {
    struct Plain;
    #[async_trait::async_trait]
    impl AgentEnv for Plain {
        fn emit(&self, _: Event) {}
        async fn history(&self, _: &AgentCtx, _: Room, _: u32) -> Result<Vec<Message>> { Ok(vec![]) }
        async fn check_command(&self, _: &AgentCtx, _: &str) -> PolicyDecision { PolicyDecision::Allow }
        async fn request_permission(&self, _: PermissionRequest) -> PermissionResolution { PermissionResolution::Denied { reason: None } }
        async fn exec(&self, _: &AgentCtx, _: ExecRequest) -> Result<ExecOutput> { unreachable!() }
        async fn search_symbols(&self, _: &AgentCtx, _: &str, _: u32) -> Result<Vec<SymbolHit>> { Ok(vec![]) }
        async fn grep(&self, _: &AgentCtx, _: &str, _: u32) -> Result<Vec<GrepHit>> { Ok(vec![]) }
        async fn repo_map(&self, _: &AgentCtx, _: u32, _: Option<&str>) -> Result<(String, u32)> { Ok((String::new(), 0)) }
        async fn outline(&self, _: &AgentCtx, _: &str) -> Result<Vec<SymbolHit>> { Ok(vec![]) }
        async fn list_channels(&self, _: &AgentCtx) -> Result<Vec<ChannelListing>> { Ok(vec![]) }
        async fn post_message(&self, _: &AgentCtx, _: Room, _: &str) -> Result<Message> { unreachable!() }
        async fn vcs_status(&self, _: &AgentCtx) -> Result<Vec<FileChange>> { Ok(vec![]) }
        async fn vcs_diff(&self, _: &AgentCtx, _: Option<&str>) -> Result<Vec<FileChange>> { Ok(vec![]) }
        async fn commit(&self, _: &AgentCtx, _: &str) -> Result<Option<ChangesetInfo>> { Ok(None) }
        async fn delete_file(&self, _: &AgentCtx, _: &str) -> Result<()> { Ok(()) }
    }
    let out = invoke_tool(&Plain, &ctx(), "memory_search", json!({"query": "store"})).await;
    assert!(out.is_error && out.output.contains("not available"), "{}", out.output);
}

#[tokio::test]
async fn search_batches_queries_and_renders_triage_lines() {
    let env = MemEnv { enabled: true, ..Default::default() };
    let c = ctx();
    let mut stale = record(Some(c.category), "Use WAL for the store", true);
    stale.created_ms = now_ms() - 3_600_000;
    let seen = MemoryId::new();
    *env.result.lock() = MemorySearchResult {
        groups: vec![
            MemoryResultGroup {
                query: "wal".into(),
                expanded: vec!["write-ahead log".into()],
                hits: vec![MemoryHit {
                    id: stale.id,
                    kind: MemoryKind::Decision,
                    category: Some(c.category),
                    title: stale.title.clone(),
                    snippet: "Because the store is shared.".into(),
                    score: 1.2,
                    provenance: MemoryProvenance {
                        author: Author::Human,
                        created_ms: stale.created_ms,
                        changeset: stale.changeset,
                        pins: stale.pins.clone(),
                        session: None,
                    },
                    stale: true,
                    stale_paths: vec!["src/db.rs".into()],
                    needs_review: true,
                    low_confidence: false,
                }],
                already_seen: vec![seen],
                already_seen_omitted: 2,
                truncated: true,
                omitted: 4,
                hint: Some("4 more records match `wal`: narrow the query".into()),
                suggestions: vec![],
            },
            MemoryResultGroup { query: "colours".into(), hint: Some("Nothing matches `colours`.".into()), ..Default::default() },
        ],
        ..Default::default()
    };
    let cur = MemoryId::new();
    let out = invoke_tool(
        &env,
        &c,
        "memory_search",
        json!({"query": "wal", "queries": ["colours"], "limit": 99, "current": format!("{cur:?}")}),
    )
    .await;
    assert!(!out.is_error, "{}", out.output);
    assert_eq!(*env.searches.lock(), [(vec!["wal".to_string(), "colours".to_string()], 10, Some(cur))]);
    let o = &out.output;
    assert!(o.contains("## `wal` (also: write-ahead log)"), "{o}");
    assert!(o.contains(&format!("{:?} [decision] Use WAL for the store", stale.id)), "{o}");
    assert!(o.contains("STALE: src/db.rs changed since") && o.contains("unreviewed"), "{o}");
    assert!(o.contains("Because the store is shared."), "{o}");
    assert!(o.contains("by human · 1h ago · change abababababab · about src/db.rs"), "{o}");
    assert!(o.contains(&format!("already sent this session: {seen:?} (and 2 more)\n")), "{o}");
    assert!(o.contains("narrow the query") && o.contains("Nothing matches `colours`."), "{o}");

    let bad = invoke_tool(&env, &c, "memory_search", json!({"query": "x", "current": "nope"})).await;
    assert!(bad.is_error && bad.output.contains("not a memory record id"), "{}", bad.output);
}

#[tokio::test]
async fn get_renders_the_full_record() {
    let env = MemEnv { enabled: true, ..Default::default() };
    let c = ctx();
    let mut r = record(None, "Global rule", false);
    r.derived_from = vec![MemoryId::new()];
    *env.record.lock() = Some(r.clone());
    let out = invoke_tool(&env, &c, "memory_get", json!({"id": r.id.to_string()})).await;
    assert!(!out.is_error, "{}", out.output);
    for want in ["[decision] Global rule", "global · by human", "tags: store", "about: src/db.rs (version v1)", "derived from: mem_", "Because the store is shared."] {
        assert!(out.output.contains(want), "{want}: {}", out.output);
    }
    let missing = invoke_tool(&env, &c, "memory_get", json!({"id": MemoryId::new().to_string()})).await;
    assert!(missing.is_error && missing.output.contains("not found"));
}

#[tokio::test]
async fn write_maps_scope_tier_kind_and_links() {
    let env = MemEnv { enabled: true, ..Default::default() };
    let c = ctx();
    let parent = MemoryId::new();
    let out = invoke_tool(
        &env,
        &c,
        "memory_write",
        json!({
            "title": "Readers are query only",
            "body": "So a reader can never write.",
            "kind": "constraint",
            "tags": ["store"],
            "paths": ["crates/mlc-store/src/lib.rs"],
            "derived_from": [format!("{parent:?}")],
            "scope": "global"
        }),
    )
    .await;
    assert!(!out.is_error, "{}", out.output);
    assert!(out.output.contains("a human will review it"), "{}", out.output);
    let w = env.writes.lock()[0].clone();
    assert_eq!(w.category, None, "scope global");
    assert_eq!((w.kind, w.tier), (MemoryKind::Constraint, MemoryTier::Searchable));
    assert_eq!(w.paths, ["crates/mlc-store/src/lib.rs"]);
    assert_eq!(w.derived_from, [parent]);

    let m = MessageId::new();
    let out = invoke_tool(&env, &c, "memory_write", json!({"title": "note", "tier": "unindexed", "messages": [format!("{m:?}")]})).await;
    assert!(!out.is_error);
    let w = env.writes.lock()[1].clone();
    assert_eq!((w.category, w.tier, w.messages.as_slice()), (Some(c.category), MemoryTier::Unindexed, [m].as_slice()));

    for bad in [
        json!({"title": "t", "kind": "rumour"}),
        json!({"title": "t", "scope": "galaxy"}),
        json!({"body": "no title"}),
        json!({"title": "t", "tier": "unindexed", "messages": ["not-an-id"]}),
    ] {
        let out = invoke_tool(&env, &c, "memory_write", bad.clone()).await;
        assert!(out.is_error, "{bad}: {}", out.output);
    }
}

#[tokio::test]
async fn message_ids_are_reachable_and_get_shows_the_messages() {
    let env = MemEnv { enabled: true, ..Default::default() };
    let c = ctx();
    // post_message names the message it posted; read_channel shows ids on request.
    let out = invoke_tool(&env, &c, "post_message", json!({"text": "the long story"})).await;
    assert!(!out.is_error && out.output.contains("(msg_"), "{}", out.output);
    let kept = message(&c, c.room, "Why the store opens once: the long story, in full.");
    *env.messages.lock() = vec![kept.clone()];
    let plain = invoke_tool(&env, &c, "read_channel", json!({})).await;
    assert!(!plain.output.contains("msg_"), "ids only when asked: {}", plain.output);
    let with_ids = invoke_tool(&env, &c, "read_channel", json!({"ids": true})).await;
    assert!(with_ids.output.contains(&format!("{:?} [", kept.id)), "{}", with_ids.output);

    // memory_get inlines what the record points at; gone ones are named.
    let gone = MessageId::new();
    let mut r = record(Some(c.category), "Store notes", false);
    r.tier = MemoryTier::Unindexed;
    r.messages = vec![kept.id, gone];
    *env.record.lock() = Some(r.clone());
    let out = invoke_tool(&env, &c, "memory_get", json!({"id": format!("{:?}", r.id)})).await;
    assert!(!out.is_error, "{}", out.output);
    for want in ["unindexed", "--- 2 message(s) it points at ---", "the long story, in full.", &format!("{gone:?} (gone, or in another project)")] {
        assert!(out.output.contains(want), "{want}: {}", out.output);
    }
}
