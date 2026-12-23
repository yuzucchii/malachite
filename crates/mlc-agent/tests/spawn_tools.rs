//! `spawn_agent`, `list_children`, `fire_child` (docs/specs/providers.md §8): arguments become a `SpawnChild`,
//! bad arguments never reach the daemon, and results and refusals read well to a model. `ask_child` sends a child its
//! next request with files, and its report names every saved file with its size and transparency.

use anyhow::Result;
use mlc_agent::*;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::{json, Value};
use mlc_llm::estimate_tokens;
use std::path::PathBuf;

#[derive(Default)]
struct ParentEnv {
    spawned: Mutex<Vec<SpawnChild>>,
    fired: Mutex<Vec<(String, String)>>,
    /// When set, every spawn / fire is refused with this text.
    refuse: Mutex<Option<String>>,
    children: Mutex<Vec<ChildInfo>>,
    asked: Mutex<Vec<AskChild>>,
    /// What `ask_child` answers (default: a finished one-file report).
    report: Mutex<Option<ChildReport>>,
    /// The model of the next spawned child.
    spawn_model: Mutex<Option<(String, Option<String>)>>,
}

fn child(name: &str, model: &str, status: &str, summary: Option<&str>) -> ChildInfo {
    ChildInfo { agent: AgentId::new(), name: name.into(), provider: "z-ai".into(), model: model.into(), status: status.into(), summary: summary.map(str::to_string), note: None }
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
        let (model, summary) = self.spawn_model.lock().clone().unwrap_or(("glm-5.2".into(), None));
        let c = child(req.name.as_deref().unwrap_or("worker-1"), &model, "working", summary.as_deref());
        self.spawned.lock().push(req);
        Ok(c)
    }
    async fn children(&self, _: &AgentCtx) -> Result<Vec<ChildInfo>> { Ok(self.children.lock().clone()) }
    async fn ask_child(&self, _: &AgentCtx, req: AskChild) -> Result<ChildReport> {
        if let Some(r) = self.refuse.lock().clone() { anyhow::bail!(r); }
        self.asked.lock().push(req);
        Ok(self.report.lock().clone().unwrap_or_else(|| report(true, vec![png("generated/painter/001.png", Some(false))], vec![], "")))
    }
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

// ───────────────────────────────── ask_child ──────────────────────────────────

fn png(path: &str, alpha: Option<bool>) -> SavedFile {
    SavedFile { path: path.into(), mime: "image/png".into(), size: 1_153_434, width: 864, height: 1184, alpha, raw_path: None }
}

fn report(complete: bool, files: Vec<SavedFile>, failed: Vec<&str>, words: &str) -> ChildReport {
    let mut c = child("painter", "gemini-3.1-flash-image", "idle", None);
    c.provider = "google-vertex".into();
    ChildReport { child: c, request: 3, complete, files, failed: failed.into_iter().map(str::to_string).collect(), words: words.into(), attachments: vec![], pending: 0, worker: false }
}

#[tokio::test]
async fn ask_child_passes_normalized_arguments() {
    let env = ParentEnv::default();
    let (is_err, text) = call(&env, "ask_child", json!({
        "agent": "Painter",
        "text": "  Same eye, but half closed.  ",
        "files": ["./refs/master.png", "/w/out/eye.png", "refs/master.png"],
        "save_as": "/w/out/split/eye_half.png",
        "variants": "3",
        "wait": "true",
        "timeout_s": 99_999,
        "remove_background": true,
    })).await;
    assert!(!is_err, "{text}");
    let asked = env.asked.lock()[0].clone();
    assert_eq!(asked.agent, "@painter");
    assert_eq!(asked.text, "Same eye, but half closed.");
    assert_eq!(asked.files, vec!["refs/master.png".to_string(), "out/eye.png".to_string()], "relative, duplicates dropped");
    assert_eq!(asked.save_as.as_deref(), Some("out/split/eye_half.png"));
    assert_eq!((asked.variants, asked.wait, asked.timeout_s, asked.remove_background), (Some(3), Some(true), Some(1800), Some(true)));

    // Only the two required ones: everything else is the daemon's default.
    call(&env, "ask_child", json!({"agent": "@painter", "text": "a fox", "files": [], "save_as": ""})).await;
    let min = env.asked.lock()[1].clone();
    assert_eq!(min, AskChild { agent: "@painter".into(), text: "a fox".into(), ..Default::default() });
    // A single file as a plain string is taken too.
    call(&env, "ask_child", json!({"agent": "@painter", "text": "a fox", "files": "refs/a.png"})).await;
    assert_eq!(env.asked.lock()[2].files, vec!["refs/a.png".to_string()]);
}

#[tokio::test]
async fn ask_child_bad_arguments_never_reach_the_daemon() {
    let env = ParentEnv::default();
    let nine: Vec<String> = (0..9).map(|i| format!("refs/{i}.png")).collect();
    let cases = [
        (json!({"text": "x"}), "agent"),
        (json!({"agent": "@", "text": "x"}), "agent"),
        (json!({"agent": "two words", "text": "x"}), "agent"),
        (json!({"agent": "@painter"}), "text"),
        (json!({"agent": "@painter", "text": "   "}), "text"),
        (json!({"agent": "@painter", "text": "x".repeat(20_001)}), "text"),
        (json!({"agent": "@painter", "text": "x", "files": nine}), "at most 8"),
        (json!({"agent": "@painter", "text": "x", "files": 3}), "files"),
        (json!({"agent": "@painter", "text": "x", "files": [3]}), "files"),
        (json!({"agent": "@painter", "text": "x", "files": ["/etc/passwd"]}), "outside your workspace"),
        (json!({"agent": "@painter", "text": "x", "files": ["../other/a.png"]}), "outside your workspace"),
        (json!({"agent": "@painter", "text": "x", "files": ["attachment:att_3f9a12bc45de"]}), "attachment"),
        (json!({"agent": "@painter", "text": "x", "save_as": "art/"}), "folder"),
        (json!({"agent": "@painter", "text": "x", "save_as": "../a.png"}), "outside"),
        (json!({"agent": "@painter", "text": "x", "variants": 0}), "variants"),
        (json!({"agent": "@painter", "text": "x", "variants": 5}), "variants"),
        (json!({"agent": "@painter", "text": "x", "variants": 1.5}), "variants"),
        (json!({"agent": "@painter", "text": "x", "variants": "many"}), "variants"),
        (json!({"agent": "@painter", "text": "x", "wait": "maybe"}), "wait"),
    ];
    for (input, needle) in cases {
        let (is_err, text) = call(&env, "ask_child", input.clone()).await;
        assert!(is_err && text.contains(needle), "{input}: {text}");
    }
    assert!(env.asked.lock().is_empty());
}

#[tokio::test]
async fn a_finished_report_lists_each_file_with_size_and_transparency_and_says_how_to_pick() {
    let env = ParentEnv::default();
    let mut cut = png("out/eye-v1.png", Some(true));
    cut.raw_path = Some("out/eye-v1-raw.png".into());
    let jpg = SavedFile { path: "out/eye-v2.jpg".into(), mime: "image/jpeg".into(), size: 900, width: 1024, height: 1024, alpha: None, raw_path: None };
    *env.report.lock() = Some(report(true, vec![cut, png("out/eye-v3.png", Some(false)), jpg], vec![], "Here are three."));
    let (is_err, text) = call(&env, "ask_child", json!({"agent": "@painter", "text": "eyes", "variants": 3})).await;
    assert!(!is_err, "{text}");
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].contains("@painter") && lines[0].contains("request 3") && lines[0].contains("3 files"), "{text}");
    assert_eq!(lines[1], "- out/eye-v1.png (PNG 864x1184, transparent, 1.1 MB; uncut: out/eye-v1-raw.png)");
    assert_eq!(lines[2], "- out/eye-v3.png (PNG 864x1184, no transparency, 1.1 MB)");
    assert_eq!(lines[3], "- out/eye-v2.jpg (JPEG 1024x1024, 900 B)");
    assert!(text.contains("@painter said: Here are three."), "{text}");
    // invoke_tool has no model turn to show images in: the parent is told to read_file them.
    assert!(text.contains("read_file") && text.contains("Pick one by copying it to its final name"), "{text}");
    assert!(!text.contains("End your turn"), "{text}");
}

#[tokio::test]
async fn an_unfinished_report_tells_the_parent_to_end_its_turn() {
    let env = ParentEnv::default();
    // Nothing yet (no wait, or the wait ran out).
    *env.report.lock() = Some(report(false, vec![], vec![], ""));
    let (is_err, text) = call(&env, "ask_child", json!({"agent": "@painter", "text": "eyes", "wait": false})).await;
    assert!(!is_err && text.contains("Request 3 went to @painter") && text.contains("End your turn now"), "{text}");
    // One of three in, two still coming.
    *env.report.lock() = Some(ChildReport { pending: 2, ..report(false, vec![png("out/a-v1.png", Some(false))], vec![], "") });
    let (_, text) = call(&env, "ask_child", json!({"agent": "@painter", "text": "eyes", "variants": 3})).await;
    assert!(text.contains("out/a-v1.png") && text.contains("Not finished") && text.contains("End your turn now"), "{text}");
    // Two versions, one saved and one whose file could not be saved: final, nothing more is coming.
    *env.report.lock() = Some(report(false, vec![png("out/a-v1.png", Some(false))], vec!["version 2: a.png was not saved (read-only)"], ""));
    let (_, text) = call(&env, "ask_child", json!({"agent": "@painter", "text": "eyes", "variants": 2})).await;
    assert!(text.contains("Failed: version 2") && !text.contains("Not finished") && !text.contains("End your turn"), "{text}");
    // The only variant failed: nothing is coming, so no "end your turn".
    *env.report.lock() = Some(report(false, vec![], vec!["variant 1: the model refused (safety)"], ""));
    let (_, text) = call(&env, "ask_child", json!({"agent": "@painter", "text": "eyes"})).await;
    assert!(text.contains("Failed: variant 1: the model refused (safety)") && !text.contains("End your turn"), "{text}");
    // Words but no image.
    *env.report.lock() = Some(report(true, vec![], vec![], "I can describe it instead."));
    let (_, text) = call(&env, "ask_child", json!({"agent": "@painter", "text": "eyes"})).await;
    assert!(text.contains("without a file") && text.contains("you want an image"), "{text}");
}

#[tokio::test]
async fn a_workers_answer_is_its_summary_without_image_advice() {
    let env = ParentEnv::default();
    let mut c = child("scout", "mock", "finished", None);
    c.provider = "custom:mock".into();
    let worker = |complete: bool, words: &str, pending: u8| ChildReport { child: c.clone(), request: 2, complete, files: vec![], failed: vec![], words: words.into(), attachments: vec![], pending, worker: true };
    *env.report.lock() = Some(worker(true, "Found 3 crates.", 0));
    let (is_err, text) = call(&env, "ask_child", json!({"agent": "@scout", "text": "count"})).await;
    assert!(!is_err && text.starts_with("@scout answered request 2:\nFound 3 crates."), "{text}");
    assert!(!text.contains("without a file") && !text.contains("image"), "{text}");
    // The wait ran out: the summary comes later.
    *env.report.lock() = Some(worker(false, "", 1));
    let (_, text) = call(&env, "ask_child", json!({"agent": "@scout", "text": "count", "wait": true})).await;
    assert!(text.contains("not here yet") && text.contains("End your turn now") && !text.contains("without a file"), "{text}");
}

#[tokio::test]
async fn ask_child_refusals_say_what_to_do() {
    let env = ParentEnv::default();
    for (refusal, advice) in [
        ("@painter was let go (fired): it will not be started again", "spawn a new one"),
        ("@stranger is not your child", "list_children"),
        ("refs/a.png is not a file of your working copy", "files"),
    ] {
        *env.refuse.lock() = Some(refusal.into());
        let (is_err, text) = call(&env, "ask_child", json!({"agent": "@painter", "text": "x"})).await;
        let (first, rest) = text.split_once('\n').expect("a second line");
        assert!(is_err && first == refusal && rest.contains(advice), "{text}");
    }
}

#[tokio::test]
async fn spawn_carries_the_request_options_and_an_image_child_is_handed_more_work_with_ask_child() {
    let env = ParentEnv::default();
    *env.spawn_model.lock() = Some(("gemini-3.1-flash-image".into(), None));
    let (is_err, text) = call(&env, "spawn_agent", json!({
        "task": "Draw the master sheet.",
        "name": "painter",
        "model": "google-vertex:gemini-3.1-flash-image",
        "files": ["refs/front.png"],
        "save_as": "art/master.png",
        "variants": 2,
        "wait": false,
        "remove_background": "yes",
    })).await;
    assert!(!is_err, "{text}");
    let req = env.spawned.lock()[0].clone();
    assert_eq!(req.files, vec!["refs/front.png".to_string()]);
    assert_eq!((req.save_as.as_deref(), req.variants, req.wait, req.remove_background), (Some("art/master.png"), Some(2), Some(false), Some(true)));
    assert!(text.contains("ask_child") && text.contains("agent=\"@painter\"") && text.contains("end your turn"), "{text}");
    assert!(!text.contains("finish_task"), "an image model never calls finish_task: {text}");

    // It waited: the answer is the result.
    *env.spawn_model.lock() = Some(("gemini-3.1-flash-image".into(), Some("Saved art/master.png (PNG 1024x1024).".into())));
    let (_, text) = call(&env, "spawn_agent", json!({"task": "Draw it.", "name": "painter", "model": "google-vertex:gemini-3.1-flash-image"})).await;
    assert!(text.contains("answered") && text.contains("art/master.png") && text.contains("ask_child") && !text.contains("end your turn"), "{text}");

    for (input, needle) in [
        (json!({"task": "t", "variants": 9}), "variants"),
        (json!({"task": "t", "files": ["/tmp/x.png"]}), "outside your workspace"),
        (json!({"task": "t", "save_as": "../x.png"}), "save_as"),
    ] {
        let (is_err, text) = call(&env, "spawn_agent", input.clone()).await;
        assert!(is_err && text.contains(needle), "{input}: {text}");
    }
    assert_eq!(env.spawned.lock().len(), 2);
}

#[tokio::test]
async fn list_children_marks_image_children() {
    let env = ParentEnv::default();
    *env.children.lock() = vec![child("tests", "glm-5.2", "working", None), child("painter", "gemini-3.1-flash-image", "idle", None)];
    let (_, text) = call(&env, "list_children", json!({})).await;
    let lines: Vec<&str> = text.lines().collect();
    assert!(!lines[1].contains("ask_child"), "{text}");
    assert!(lines[2].starts_with("@painter") && lines[2].contains("image: use ask_child"), "{text}");
}

#[test]
fn ask_child_is_offered_wherever_spawning_is() {
    assert!(ALL_TOOLS.contains(&"ask_child") && EXTERNAL_TOOLS.contains(&"ask_child"));
    assert!(mlc_agent::guard::CORE_TOOLS.contains(&"ask_child"), "every preset keeps it");
    let defs = tool_defs(false);
    let d = defs.iter().find(|d| d.name == "ask_child").unwrap();
    assert_eq!(d.input_schema["required"], json!(["agent", "text"]));
    assert!(estimate_tokens(&d.description) <= 90, "{} tokens", estimate_tokens(&d.description));
    let spawn = defs.iter().find(|d| d.name == "spawn_agent").unwrap();
    for k in ["files", "save_as", "variants", "wait", "remove_background"] {
        assert!(spawn.input_schema["properties"].get(k).is_some(), "{k}");
    }
}
