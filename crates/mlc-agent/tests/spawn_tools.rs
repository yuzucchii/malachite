//! `spawn_agent`, `list_children`, `fire_child` (docs/specs/providers.md §8): arguments become a `SpawnChild`,
//! bad arguments never reach the daemon, and results and refusals read well to a model.

use anyhow::Result;
use mlc_agent::*;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Default)]
struct ParentEnv {
    spawned: Mutex<Vec<SpawnChild>>,
    fired: Mutex<Vec<(String, String)>>,
    /// When set, every spawn / fire is refused with this text.
    refuse: Mutex<Option<String>>,
    children: Mutex<Vec<ChildInfo>>,
}

fn child(name: &str, model: &str, status: &str, summary: Option<&str>) -> ChildInfo {
    ChildInfo { agent: AgentId::new(), name: name.into(), provider: "z-ai".into(), model: model.into(), status: status.into(), summary: summary.map(str::to_string) }
}

#[async_trait::async_trait]
impl AgentEnv for ParentEnv {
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

    fn spawn_enabled(&self) -> bool { true }
    async fn spawn_child(&self, _: &AgentCtx, req: SpawnChild) -> Result<ChildInfo> {
        if let Some(r) = self.refuse.lock().clone() { anyhow::bail!(r); }
        let c = child(req.name.as_deref().unwrap_or("worker-1"), "glm-5.2", "working", None);
        self.spawned.lock().push(req);
        Ok(c)
    }
    async fn children(&self, _: &AgentCtx) -> Result<Vec<ChildInfo>> { Ok(self.children.lock().clone()) }
    async fn fire_child(&self, _: &AgentCtx, who: &str, reason: &str) -> Result<ChildInfo> {
        if let Some(r) = self.refuse.lock().clone() { anyhow::bail!(r); }
        self.fired.lock().push((who.into(), reason.into()));
        Ok(child(who.trim_start_matches('@'), "glm-5.2", "working", None))
    }
}

fn ctx() -> AgentCtx {
    AgentCtx {
        agent: AgentId::new(),
        name: "boss".into(),
        category: CategoryId::new(),
        room: Room::channel(ChannelId::new()),
        branch: "agent/boss".into(),
        workdir: PathBuf::from("/w"),
        mode: PermissionMode::WorkspaceWrite,
    }
}

async fn call(env: &ParentEnv, tool: &str, input: Value) -> (bool, String) {
    let out = invoke_tool(env, &ctx(), tool, input).await;
    (out.is_error, out.output)
}

#[tokio::test]
async fn spawn_passes_normalized_arguments_and_tells_the_parent_to_end_its_turn() {
    let env = ParentEnv::default();
    let mem = MemoryId::new();
    let (is_err, text) = call(&env, "spawn_agent", json!({
        "task": "  Write the parser tests.  ",
        "name": "@Parser-Tests",
        "model": "ollama:llama3:8b",
        "effort": "High",
        "guardrails": "BASIC",
        "memory": [format!("{mem:?}")],
    })).await;
    assert!(!is_err, "{text}");
    let spawned = env.spawned.lock();
    assert_eq!(spawned.len(), 1);
    let req = &spawned[0];
    assert_eq!(req.task, "Write the parser tests.");
    assert_eq!(req.name.as_deref(), Some("parser-tests"));
    assert_eq!(req.model.as_deref(), Some("ollama:llama3:8b"));
    assert_eq!(req.effort.as_deref(), Some("high"));
    assert_eq!(req.guardrails, Some(GuardrailPreset::Basic));
    assert_eq!(req.memory, vec![format!("{mem:?}")]);
    assert!(text.contains("@parser-tests") && text.contains("z-ai:glm-5.2"), "{text}");
    assert!(text.contains("end your turn"), "{text}");
}

#[tokio::test]
async fn spawn_with_only_a_task_leaves_everything_else_to_the_daemon() {
    let env = ParentEnv::default();
    let (is_err, _) = call(&env, "spawn_agent", json!({"task": "do it", "name": "", "model": null})).await;
    assert!(!is_err);
    let req = env.spawned.lock()[0].clone();
    assert_eq!((req.name, req.model, req.effort, req.guardrails, req.memory), (None, None, None, None, vec![]));
}

#[tokio::test]
async fn bad_arguments_are_tool_errors_naming_the_argument_and_never_reach_the_daemon() {
    let env = ParentEnv::default();
    let long = "x".repeat(20_001);
    let cases = [
        (json!({}), "task"),
        (json!({"task": "   "}), "task"),
        (json!({"task": 5}), "task"),
        (json!({"task": long}), "task"),
        (json!({"task": "t", "name": "has space"}), "name"),
        (json!({"task": "t", "name": "../etc"}), "name"),
        (json!({"task": "t", "name": 7}), "name"),
        (json!({"task": "t", "model": "glm-5.2"}), "model"),
        (json!({"task": "t", "model": "z-ai:"}), "model"),
        (json!({"task": "t", "model": ":glm"}), "model"),
        (json!({"task": "t", "model": "z ai:glm"}), "model"),
        (json!({"task": "t", "effort": "ludicrous"}), "effort"),
        (json!({"task": "t", "guardrails": "paranoid"}), "guardrails"),
        (json!({"task": "t", "memory": ["not-an-id"]}), "not-an-id"),
        (json!({"task": "t", "memory": 3}), "memory"),
    ];
    for (input, arg) in cases {
        let (is_err, text) = call(&env, "spawn_agent", input.clone()).await;
        assert!(is_err && text.contains(arg), "{input}: {text}");
    }
    let too_many: Vec<String> = (0..17).map(|_| format!("{:?}", MemoryId::new())).collect();
    let (is_err, text) = call(&env, "spawn_agent", json!({"task": "t", "memory": too_many})).await;
    assert!(is_err && text.contains("memory"), "{text}");
    assert!(env.spawned.lock().is_empty());
}

#[tokio::test]
async fn task_length_counts_characters_so_multibyte_text_neither_panics_nor_is_refused_early() {
    let env = ParentEnv::default();
    let at_limit = "é".repeat(20_000);
    assert!(!call(&env, "spawn_agent", json!({"task": at_limit})).await.0);
    let over = "é".repeat(20_001);
    let (is_err, text) = call(&env, "spawn_agent", json!({"task": over})).await;
    assert!(is_err && text.contains("20001"), "{text}");
    // A long bad name is clipped on a character boundary in the error.
    let (is_err, _) = call(&env, "spawn_agent", json!({"task": "t", "name": "é".repeat(200)})).await;
    assert!(is_err);
}

#[tokio::test]
async fn daemon_refusals_come_back_unchanged_with_one_line_of_advice() {
    let env = ParentEnv::default();
    for (refusal, advice) in [
        ("spawn depth 2 reached", "too deep"),
        ("you already have 6 live children (limit 6)", "fire_child"),
        ("spawning is forbidden for this agent", "do the task yourself"),
    ] {
        *env.refuse.lock() = Some(refusal.into());
        let (is_err, text) = call(&env, "spawn_agent", json!({"task": "t"})).await;
        assert!(is_err, "{text}");
        let (first, rest) = text.split_once('\n').expect("a second line");
        assert_eq!(first, refusal);
        assert!(rest.contains(advice) && !rest.contains('\n'), "{rest}");
    }
}

#[tokio::test]
async fn list_children_is_a_compact_table_with_one_line_summaries() {
    let env = ParentEnv::default();
    let (is_err, text) = call(&env, "list_children", json!({})).await;
    assert!(!is_err);
    assert!(text.contains("not spawned any"), "{text}");

    *env.children.lock() = vec![
        child("tests", "glm-5.2", "working", None),
        child("docs", "glm-5.2", "finished", Some("Wrote the guide.\n\nAll\tsections done.")),
        child("big", "glm-5.2", "failed", Some(&"word ".repeat(100))),
    ];
    let (_, text) = call(&env, "list_children", json!({})).await;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert!(lines[0].starts_with("NAME") && lines[0].contains("STATUS"));
    assert!(lines[1].starts_with("@tests") && lines[1].ends_with('-'), "{}", lines[1]);
    assert!(lines[2].contains("Wrote the guide. All sections done."), "{}", lines[2]);
    assert!(lines[3].ends_with("...") && lines[3].chars().count() < 160, "{}", lines[3]);
    // Columns line up.
    let col = |l: &str| l.find("z-ai:glm-5.2").or_else(|| l.find("MODEL"));
    assert_eq!(col(lines[0]), col(lines[1]));
    assert_eq!(col(lines[1]), col(lines[2]));
}

#[tokio::test]
async fn fire_child_needs_a_reason_and_echoes_child_and_reason() {
    let env = ParentEnv::default();
    for input in [json!({"agent": "@tests"}), json!({"agent": "@tests", "reason": "  "}), json!({"reason": "slow"}), json!({"agent": "@", "reason": "slow"})] {
        let (is_err, text) = call(&env, "fire_child", input.clone()).await;
        assert!(is_err && (text.contains("`reason`") || text.contains("`agent`")), "{input}: {text}");
    }
    assert!(env.fired.lock().is_empty());

    let (is_err, text) = call(&env, "fire_child", json!({"agent": "tests", "reason": " loops on the same error "})).await;
    assert!(!is_err, "{text}");
    assert_eq!(env.fired.lock().as_slice(), [("@tests".to_string(), "loops on the same error".to_string())]);
    assert!(text.contains("@tests") && text.contains("loops on the same error") && text.contains("will not be started again"), "{text}");

    *env.refuse.lock() = Some("@tests was not spawned by you".into());
    let (is_err, text) = call(&env, "fire_child", json!({"agent": "@tests", "reason": "x"})).await;
    assert!(is_err && text.starts_with("@tests was not spawned by you\n"), "{text}");
}
