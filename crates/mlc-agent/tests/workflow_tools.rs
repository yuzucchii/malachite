//! `run_workflow`, `workflow_status`, `cancel_workflow`: arguments become a `WorkflowSpec` (errors name the field),
//! vague work is refused with the contract's teaching message before it reaches the daemon, and the text a model
//! reads stays small.

use anyhow::Result;
use mlc_agent::*;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Default)]
struct WfEnv {
    started: Mutex<Vec<WorkflowSpec>>,
    cancelled: Mutex<Vec<String>>,
    /// When set, start / cancel are refused with this text.
    refuse: Mutex<Option<String>>,
    listed: Mutex<Vec<WorkflowStatus>>,
}

#[async_trait::async_trait]
impl AgentEnv for WfEnv {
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
    async fn start_workflow(&self, ctx: &AgentCtx, spec: WorkflowSpec) -> Result<WorkflowStatus> {
        if let Some(r) = self.refuse.lock().clone() { anyhow::bail!(r); }
        let st = WorkflowStatus::from_spec("wf_01TEST".into(), ctx.category, Some(ctx.agent), &spec, 1);
        self.started.lock().push(spec);
        Ok(st)
    }
    async fn workflows(&self, _: &AgentCtx) -> Result<Vec<WorkflowStatus>> { Ok(self.listed.lock().clone()) }
    async fn cancel_workflow(&self, _: &AgentCtx, id: &str) -> Result<()> {
        if let Some(r) = self.refuse.lock().clone() { anyhow::bail!(r); }
        self.cancelled.lock().push(id.into());
        Ok(())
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

async fn call(env: &WfEnv, tool: &str, input: Value) -> (bool, String) {
    let out = invoke_tool(env, &ctx(), tool, input).await;
    (out.is_error, out.output)
}

fn task(name: &str, area: &str) -> Value {
    json!({
        "name": name,
        "goal": format!("The {area} module is documented in notes/{name}.md"),
        "task": format!("Read the code under crates/{area}/src and write notes/{name}.md listing every public function with one line on what it does. Do not edit any source file."),
        "acceptance": format!("notes/{name}.md exists and lists each public function of {area}."),
    })
}

fn good() -> Value {
    json!({
        "name": "survey-and-fix",
        "goal": "The auth and billing modules are surveyed and the findings fixed.",
        "phases": [
            {"name": "survey", "goal": "Both modules are documented.", "tasks": [task("auth-notes", "auth"), task("billing-notes", "billing")]},
            {"name": "fix", "goal": "Every finding is fixed.", "pass_results": false, "tasks": [task("fixer", "fixer")]},
        ],
    })
}

#[tokio::test]
async fn a_good_spec_reaches_the_daemon_and_the_answer_lists_the_phases() {
    let env = WfEnv::default();
    let mut input = good();
    input["on_failure"] = json!("Continue");
    input["phases"][0]["tasks"][0]["name"] = json!("@Auth-Notes");
    input["phases"][0]["tasks"][1]["model"] = json!("ollama:llama3:8b");
    input["phases"][0]["tasks"][1]["effort"] = json!("High");
    input["phases"][0]["tasks"][1]["guardrails"] = json!("BASIC");
    let (is_err, text) = call(&env, "run_workflow", input).await;
    assert!(!is_err, "{text}");

    let specs = env.started.lock();
    assert_eq!(specs.len(), 1);
    let s = &specs[0];
    assert_eq!(s.on_failure, OnFailure::Continue);
    assert_eq!(s.phases.len(), 2);
    assert!(s.phases[0].pass_results && !s.phases[1].pass_results);
    assert_eq!(s.phases[0].tasks[0].name, "auth-notes", "a handle is folded to its canonical form");
    let t = &s.phases[0].tasks[1];
    assert_eq!((t.model.as_deref(), t.effort.as_deref(), t.guardrails), (Some("ollama:llama3:8b"), Some("high"), Some(GuardrailPreset::Basic)));

    assert!(text.contains("wf_01TEST"), "{text}");
    assert!(text.contains("Phase 1 \"survey\"") && text.contains("Phase 2 \"fix\""), "{text}");
    assert!(text.contains("auth-notes: The auth module is documented"), "{text}");
    assert!(text.contains("report will arrive") && text.contains("end your turn"), "{text}");
}

#[tokio::test]
async fn malformed_arguments_name_the_field_and_never_reach_the_daemon() {
    let env = WfEnv::default();
    let edit = |f: &dyn Fn(&mut Value)| { let mut v = good(); f(&mut v); v };
    let cases: Vec<(Value, &[&str])> = vec![
        (json!([]), &["object"]),
        (edit(&|v| { v.as_object_mut().unwrap().remove("phases"); }), &["`phases`"]),
        (edit(&|v| v["phases"] = json!("later")), &["`phases`", "array"]),
        (edit(&|v| v["name"] = json!(7)), &["workflow", "`name`", "string"]),
        (edit(&|v| { v.as_object_mut().unwrap().remove("goal"); }), &["workflow", "missing `goal`"]),
        (edit(&|v| v["on_failure"] = json!("explode")), &["`on_failure`", "stop_all"]),
        (edit(&|v| v["parallel"] = json!(3)), &["unknown field `parallel`"]),
        (edit(&|v| v["phases"][0] = json!(5)), &["phase 1", "object"]),
        (edit(&|v| { v["phases"][1].as_object_mut().unwrap().remove("tasks"); }), &["phase 2", "\"fix\"", "`tasks`"]),
        (edit(&|v| v["phases"][1]["pass_results"] = json!("yes")), &["phase 2", "`pass_results`"]),
        (edit(&|v| v["phases"][0]["tasks"][1] = json!("do it")), &["phase 1", "task 2", "object"]),
        (edit(&|v| { v["phases"][0]["tasks"][1].as_object_mut().unwrap().remove("acceptance"); }), &["phase 1", "\"billing-notes\"", "missing `acceptance`", "How to tell"]),
        (edit(&|v| v["phases"][0]["tasks"][1]["task"] = json!(["a", "b"])), &["\"billing-notes\"", "`task` must be a string"]),
        (edit(&|v| v["phases"][0]["tasks"][1]["accept"] = json!("x")), &["\"billing-notes\"", "unknown field `accept`", "`acceptance`"]),
        (edit(&|v| v["phases"][0]["tasks"][0]["model"] = json!("glm-5.2")), &["\"auth-notes\"", "`model`", "provider:model"]),
        (edit(&|v| v["phases"][0]["tasks"][0]["effort"] = json!("ludicrous")), &["`effort`"]),
        (edit(&|v| v["phases"][0]["tasks"][0]["guardrails"] = json!("paranoid")), &["`guardrails`"]),
    ];
    for (input, needles) in cases {
        let (is_err, text) = call(&env, "run_workflow", input.clone()).await;
        assert!(is_err, "{input}: {text}");
        for n in needles {
            assert!(text.contains(n), "{input}: expected {n:?} in: {text}");
        }
        assert!(!text.contains("expected") && !text.contains("line 1 column"), "serde noise: {text}");
    }
    assert!(env.started.lock().is_empty());
}

#[tokio::test]
async fn vague_work_is_refused_with_the_teaching_message_and_never_reaches_the_daemon() {
    let env = WfEnv::default();
    // "work on the backend": a one-line task with no way to tell it is done.
    let mut v = good();
    v["phases"][0]["tasks"][0]["task"] = json!("Work on the backend.");
    let (is_err, text) = call(&env, "run_workflow", v).await;
    assert!(is_err && text.contains("auth-notes") && text.contains("`task`") && text.contains("A good task"), "{text}");

    let mut v = good();
    v["phases"][0]["tasks"][1]["acceptance"] = json!("");
    let (is_err, text) = call(&env, "run_workflow", v).await;
    assert!(is_err && text.contains("`acceptance`") && text.contains("Good acceptance"), "{text}");

    // Two parallel agents with the same instruction.
    let mut v = good();
    let twin = v["phases"][0]["tasks"][0]["task"].clone();
    v["phases"][0]["tasks"][1]["task"] = twin;
    let (is_err, text) = call(&env, "run_workflow", v).await;
    assert!(is_err && text.contains("same instruction"), "{text}");

    // Names are shaped by the contract, not by this tool.
    let mut v = good();
    v["phases"][1]["tasks"][0]["name"] = json!("auth-notes");
    let (is_err, text) = call(&env, "run_workflow", v).await;
    assert!(is_err && text.contains("used twice"), "{text}");

    assert!(env.started.lock().is_empty());
}

#[tokio::test]
async fn daemon_refusals_come_back_with_a_next_step() {
    let env = WfEnv::default();
    *env.refuse.lock() = Some("too many running workflows (limit 4)".into());
    let (is_err, text) = call(&env, "run_workflow", good()).await;
    assert!(is_err && text.contains("limit 4") && text.contains("Wait"), "{text}");
    let (is_err, text) = call(&env, "cancel_workflow", json!({"id": "wf_1"})).await;
    assert!(is_err && text.contains("limit 4") && text.contains("workflow_status"), "{text}");
}

fn status_of(id: &str, name: &str, created: Millis) -> WorkflowStatus {
    let spec: WorkflowSpec = serde_json::from_value(good()).unwrap();
    let mut st = WorkflowStatus::from_spec(id.into(), CategoryId::new(), None, &spec, created);
    st.name = name.into();
    st.phases[0].state = PhaseState::Done;
    st.phases[0].tasks[0].state = TaskState::Done { summary: "Wrote notes/auth-notes.md\nwith 12 functions".into() };
    st.phases[0].tasks[1].state = TaskState::Failed { error: "tests would not compile".into() };
    st.phases[1].state = PhaseState::Running;
    st.phases[1].tasks[0].state = TaskState::Running;
    st.current_phase = 1;
    st
}

#[tokio::test]
async fn status_is_compact_text_with_phases_task_states_and_summaries() {
    let env = WfEnv::default();
    let (is_err, text) = call(&env, "workflow_status", json!({})).await;
    assert!(!is_err && text.contains("not started any"), "{text}");

    env.listed.lock().push(status_of("wf_a", "older", 1));
    env.listed.lock().push(status_of("wf_b", "newer", 9));
    let (is_err, text) = call(&env, "workflow_status", json!({})).await;
    assert!(!is_err, "{text}");
    assert!(text.find("wf_b").unwrap() < text.find("wf_a").unwrap(), "newest first: {text}");
    assert!(text.contains("[running] 2/3 tasks done"), "{text}");
    assert!(text.contains("phase 1 \"survey\" [done]") && text.contains("phase 2 \"fix\" [running] <- now") || text.contains("phase 2 \"fix\" [running]"), "{text}");
    assert!(text.contains("- auth-notes [done]: Wrote notes/auth-notes.md with 12 functions"), "summaries are one line: {text}");
    assert!(text.contains("- billing-notes [failed]: tests would not compile"), "{text}");
    assert!(text.contains("- fixer [running]"), "{text}");

    let (is_err, one) = call(&env, "workflow_status", json!({"id": " wf_a "})).await;
    assert!(!is_err && one.contains("wf_a") && !one.contains("wf_b"), "{one}");
    let (is_err, text) = call(&env, "workflow_status", json!({"id": "wf_zzz"})).await;
    assert!(is_err && text.contains("wf_zzz") && text.contains("wf_a"), "{text}");
    let (is_err, text) = call(&env, "workflow_status", json!({"id": 5})).await;
    assert!(is_err && text.contains("`id`"), "{text}");
}

#[tokio::test]
async fn status_and_start_answers_stay_under_the_size_cap() {
    let env = WfEnv::default();
    // Forty fat tasks: the start text lists goals only and still fits.
    let phases: Vec<Value> = (0..3)
        .map(|p| {
            let tasks: Vec<Value> = (0..13)
                .map(|i| {
                    let mut t = task(&format!("t{p}-{i}"), &format!("area{p}x{i}"));
                    t["goal"] = json!(format!("{} {}", "everything about the area is understood".repeat(8), i));
                    t
                })
                .collect();
            json!({"name": format!("p{p}"), "goal": "g".repeat(400), "tasks": tasks})
        })
        .collect();
    let (is_err, text) = call(&env, "run_workflow", json!({"name": "big", "goal": "Everything is done and checked.", "phases": phases})).await;
    assert!(!is_err, "{text}");
    assert!(text.len() <= 6_000, "{}", text.len());
    assert!(text.ends_with("`cancel_workflow` stops it.") || text.contains("cut"), "{text}");

    // Several workflows with long summaries: well under the cap, the newest keeps its tasks.
    for i in 0..12 {
        let mut st = status_of(&format!("wf_{i:02}"), "w", i);
        st.phases[0].tasks[0].state = TaskState::Done { summary: "s".repeat(5_000) };
        st.report = Some("r".repeat(5_000));
        env.listed.lock().push(st);
    }
    let (is_err, text) = call(&env, "workflow_status", json!({})).await;
    assert!(!is_err && text.len() <= 6_000, "{}", text.len());
    assert!(text.contains("wf_11") && text.contains("- auth-notes [done]"), "newest keeps its tasks");
    let (_, one) = call(&env, "workflow_status", json!({"id": "wf_03"})).await;
    assert!(one.len() <= 6_000 && one.contains("report:"), "{}", one.len());
}

#[tokio::test]
async fn cancel_echoes_the_id_and_checks_the_argument() {
    let env = WfEnv::default();
    let (is_err, text) = call(&env, "cancel_workflow", json!({"id": " wf_01ABC "})).await;
    assert!(!is_err && text.contains("wf_01ABC") && text.contains("Cancelled"), "{text}");
    assert_eq!(*env.cancelled.lock(), vec!["wf_01ABC".to_string()]);
    for bad in [json!({}), json!({"id": "  "}), json!({"id": 3}), json!({"id": "wf 1; drop"}), json!({"id": "w".repeat(200)})] {
        let (is_err, text) = call(&env, "cancel_workflow", bad.clone()).await;
        assert!(is_err && text.contains("`id`"), "{bad}: {text}");
    }
    assert_eq!(env.cancelled.lock().len(), 1);
}

#[test]
fn the_description_teaches_phases_goals_and_ending_the_turn() {
    let d = tool_defs(false).into_iter().find(|d| d.name == "run_workflow").unwrap().description;
    for needle in ["PHASES", "at the same time", "WHOLE previous phase", "ONE role", "ONE goal", "self-contained", "acceptance", "same files", "many targeted agents", "work on the backend", "END YOUR TURN"] {
        assert!(d.contains(needle), "the description must teach {needle:?}");
    }
}
