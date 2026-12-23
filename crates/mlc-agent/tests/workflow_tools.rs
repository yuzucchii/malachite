//! `run_workflow`, `steer_workflow`, `workflow_status`, `cancel_workflow`: arguments become the contract's types (errors
//! name the field), vague work is refused with the contract's teaching message before it reaches the daemon, and the text a
//! model reads stays small. `finish_task` of a workflow's agent: the fields its place needs, checked before a commit.

use anyhow::Result;
use mlc_agent::*;
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Backend, LlmResult};
use mlc_protocol::workflow::review::{Severity, Verdict};
use mlc_protocol::workflow::steer::Act;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Default)]
struct WfEnv {
    started: Mutex<Vec<WorkflowSpec>>,
    cancelled: Mutex<Vec<String>>,
    steered: Mutex<Vec<Steer>>,
    /// What `steer_workflow` finds running, and the workflow it is.
    running: Mutex<Option<(WorkflowSpec, WorkflowStatus)>>,
    /// The agent is one of a workflow, and what it was given to answer.
    form: Mutex<Option<TaskForm>>,
    given: Mutex<Vec<LedgerItem>>,
    reports: Mutex<Vec<TaskReport>>,
    commits: Mutex<u32>,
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
    async fn commit(&self, _: &AgentCtx, _: &str) -> Result<Option<ChangesetInfo>> {
        *self.commits.lock() += 1;
        Ok(None)
    }
    async fn delete_file(&self, _: &AgentCtx, _: &str) -> Result<()> { Ok(()) }

    fn spawn_enabled(&self) -> bool { true }
    async fn start_workflow(&self, ctx: &AgentCtx, spec: WorkflowSpec) -> Result<WorkflowStatus> {
        if let Some(r) = self.refuse.lock().clone() { anyhow::bail!(r); }
        let st = WorkflowStatus::from_spec("wf_01TEST".into(), ctx.category, Some(ctx.agent), &spec, 1);
        self.started.lock().push(spec);
        Ok(st)
    }
    async fn steer_workflow(&self, _: &AgentCtx, _: Option<&str>, steer: Steer) -> Result<WorkflowStatus> {
        self.steered.lock().push(steer.clone());
        let mut running = self.running.lock();
        let Some((spec, st)) = running.as_mut() else { anyhow::bail!("you have no running workflow") };
        steer.apply(spec, st, "@boss", 9).map_err(|e| anyhow::anyhow!(e))?;
        workflow::graph::settle(spec, st);
        Ok(st.clone())
    }
    fn task_form(&self, _: &AgentCtx) -> Option<TaskForm> { *self.form.lock() }
    async fn task_report(&self, _: &AgentCtx, report: &TaskReport) -> Result<()> {
        let form = self.form.lock().expect("only asked with a form");
        form.check(&self.given.lock().iter().collect::<Vec<_>>(), report).map_err(|e| anyhow::anyhow!(e))?;
        self.reports.lock().push(report.clone());
        Ok(())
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
    assert!(text.contains("messages will arrive here") && text.contains("end your turn"), "{text}");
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
        (edit(&|v| { v["phases"][0].as_object_mut().unwrap().remove("tasks"); }), &["phase 1", "\"survey\"", "at least one task"]),
        (edit(&|v| v["phases"][1]["tasks"] = json!({"name": "x"})), &["phase 2", "\"fix\"", "`tasks` must be an array"]),
        (edit(&|v| v["phases"][1]["tasks"] = json!("[{\"name\": ")), &["phase 2", "not a complete JSON array"]),
        (edit(&|v| v["phases"][0]["tasks"][0]["writes"] = json!(["a.rs", 5])), &["\"auth-notes\"", "every entry of `writes` must be a string"]),
        (edit(&|v| v["phases"][0]["tasks"][0]["each"] = json!([])), &["\"auth-notes\"", "`each` is an empty list"]),
        (edit(&|v| v["phases"][0]["review"] = json!({"angle": "x"})), &["phase 1", "`review`", "unknown field `angle`", "`angles`"]),
        (edit(&|v| v["review"] = json!({"rounds": "many"})), &["`rounds` must be a whole number"]),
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
    assert!(text.contains("[running] 1/3 tasks done"), "{text}");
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
fn the_descriptions_teach_how_a_workflow_behaves_and_fit_claude_code() {
    let all = tool_defs(true);
    let d = |n: &str| all.iter().find(|d| d.name == n).unwrap();
    for needle in ["PHASES", "at the same time", "every earlier phase", "`needs`", "`commit` first", "nothing of this conversation", "`each`", "same file", "Work on the backend", "leave `tasks` out", "at most 20 phases and 200 agents", "END YOUR TURN"] {
        assert!(d("run_workflow").description.contains(needle), "the description must teach {needle:?}");
    }
    for needle in ["EVERY phase that has not started", "the cause", "END YOUR TURN"] {
        assert!(d("steer_workflow").description.contains(needle), "{needle:?}");
    }
    for n in ["run_workflow", "steer_workflow", "workflow_status", "cancel_workflow"] {
        assert!(d(n).description.len() <= 2_048, "Claude Code cuts it: {n} is {} bytes", d(n).description.len());
    }
    // What a model has to think about is required; what the owner or the engine decides is not offered.
    let task = &d("run_workflow").input_schema["properties"]["phases"]["items"]["properties"]["tasks"]["items"];
    assert_eq!(task["required"], json!(["name", "goal", "task", "acceptance", "writes", "effort"]));
    for hidden in ["model", "guardrails"] {
        assert!(task["properties"].get(hidden).is_none(), "{hidden}");
    }
    assert!(d("run_workflow").input_schema["properties"].get("on_failure").is_none());
    let size = serde_json::to_string(&d("run_workflow").input_schema).unwrap().len() + serde_json::to_string(&d("steer_workflow").input_schema).unwrap().len();
    assert!(size <= 9_500, "the two schemas are sent with every request: {size} bytes");
}

// ───────────────────────────────── the new shapes ─────────────────────────────────

#[tokio::test]
async fn lists_reviews_and_open_phases_reach_the_daemon_as_plain_tasks() {
    let env = WfEnv::default();
    let input = json!({
        "name": "check-routes",
        "goal": "Every route checks who asks before it writes.",
        "requirements": ["No route writes without a login.", " ", "Say which ones did."],
        "context": "  Routes live in src/routes/. `cargo test -p routes` passes today.  ",
        "review": ["Call every route as a guest and with an expired token."],
        "phases": [
            {"name": "fix", "goal": "Every route calls check().", "review": true, "tasks": [{
                "name": "@Handler", "goal": "{item} calls check() before every write.",
                "task": "In {item} call check() from src/auth/check.rs before every write, and add a test for it next to the others.",
                "acceptance": "The tests of {item} pass.", "writes": "{item}", "check": "`cargo test -p routes`", "effort": "Low",
                "each": ["src/routes/users.rs", "src/routes/orders.rs"]
            }]},
            {"name": "find", "goal": "What was missed is known.", "tasks": serde_json::to_string(&json!([{
                "name": "look", "goal": "What is still open is listed.", "task": "Read every route in src/routes/ and list each write that happens before a check() call, with file and line.",
                "acceptance": "Every route was read.", "writes": [], "effort": "high", "needs": "handler"
            }])).unwrap()},
            {"name": "again", "goal": "What was missed is fixed."},
        ],
    });
    let (is_err, text) = call(&env, "run_workflow", input).await;
    assert!(!is_err, "{text}");
    let s = env.started.lock()[0].clone();
    assert_eq!(s.requirements, ["No route writes without a login.", "Say which ones did."]);
    assert!(s.context.starts_with("Routes live") && s.context.ends_with("today."));
    assert_eq!(s.on_failure, OnFailure::Ask, "a model does not have to know about it");
    assert_eq!(s.review.as_ref().map(|r| (r.angles.len(), r.rounds)), Some((1, 3)));
    assert_eq!(s.phases[0].review, Some(ReviewSpec::default()));
    assert_eq!(s.phases[0].tasks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["handler-users", "handler-orders"]);
    let t = &s.phases[0].tasks[1];
    assert_eq!((t.writes.as_deref(), t.check.as_deref(), t.effort.as_deref()), (Some(&["src/routes/orders.rs".to_string()][..]), Some("cargo test -p routes"), Some("low")));
    assert_eq!((s.phases[1].tasks[0].needs.as_deref(), s.phases[1].tasks[0].reports_only()), (Some(&["handler".to_string()][..]), true));
    assert!(s.phases[2].tasks.is_empty());
    s.validate().unwrap();

    for needle in ["3 agents in 3 phases", "- handler (2 agents):", "each looked at by fresh agents", "Phase 3 \"again\" (you write its tasks when the phases before are done)", "prove the whole result wrong"] {
        assert!(text.contains(needle), "{needle:?} missing: {text}");
    }
    assert!(!text.contains("`requirements`"), "nothing to remind of: {text}");
    // Without the owner's words it starts all the same, and says so.
    let (is_err, text) = call(&env, "run_workflow", good()).await;
    assert!(!is_err && text.contains("you gave no `requirements`"), "{text}");
}

#[tokio::test]
async fn everything_to_fix_comes_in_one_answer() {
    let env = WfEnv::default();
    let mut v = good();
    v["phases"][0]["tasks"][0]["task"] = json!("Fix it.");
    v["phases"][0]["tasks"][0]["writes"] = json!(["src/lib.rs"]);
    v["phases"][0]["tasks"][1]["writes"] = json!(["src/lib.rs"]);
    v["phases"][1]["tasks"][0]["needs"] = json!(["auth"]);
    let (is_err, text) = call(&env, "run_workflow", v).await;
    assert!(is_err && text.starts_with("3 things to fix, then call again with the whole plan:"), "{text}");
    for needle in ["`task` is 7 characters", "`src/lib.rs` belongs to both", "`needs` names `auth`"] {
        assert!(text.contains(needle), "{needle:?}: {text}");
    }
    assert!(env.started.lock().is_empty());
}

fn running() -> (WorkflowSpec, WorkflowStatus) {
    let mut v = good();
    v["on_failure"] = json!("ask");
    let spec: WorkflowSpec = serde_json::from_value(v).unwrap();
    let mut st = WorkflowStatus::from_spec("wf_01TEST".into(), CategoryId::new(), None, &spec, 1);
    st.phases[0].tasks[0].state = TaskState::Done { summary: "ok".into() };
    st.phases[0].tasks[1].agent = Some(AgentId::new());
    workflow::steer::ask(&mut st, "billing-notes", TaskFault::CheckFailed, "`cargo test` fails", false, 5);
    workflow::graph::settle(&spec, &mut st);
    (spec, st)
}

#[tokio::test]
async fn an_answer_to_a_waiting_workflow_is_checked_and_says_what_comes() {
    let env = WfEnv::default();
    *env.running.lock() = Some(running());
    // Again, with words; the rest as planned.
    let (is_err, text) = call(&env, "steer_workflow", json!({"decide": {"task": "@billing-notes", "do": "Retry", "note": "The table is in db/billing.sql, not in the code.", "effort": "max"}, "context": "Use db/ for tables."})).await;
    assert!(!is_err, "{text}");
    let s = env.steered.lock()[0].clone();
    assert_eq!((s.tasks[0].task.as_str(), s.tasks[0].act, s.tasks[0].effort.as_deref()), ("billing-notes", Act::Retry, Some("max")));
    assert!(s.phases.is_none() && s.context.as_deref() == Some("Use db/ for tables."));
    assert!(text.contains("billing-notes: a fresh agent does it again") && text.contains("Next: \"fix\" (1 task).") && text.contains("End your turn now"), "{text}");
    // New phases, and what still waits.
    *env.running.lock() = Some(running());
    let (is_err, text) = call(&env, "steer_workflow", json!({"phases": [{"name": "other", "goal": "Another way.", "tasks": [task("write-it", "auth")]}, {"name": "last", "goal": "The rest."}]})).await;
    assert!(!is_err && text.contains("Still waiting for a decision: billing-notes.") && text.contains("Next: \"other\" (1 task), then \"last\" (you write its tasks then)."), "{text}");
    *env.running.lock() = Some(running());
    let (is_err, text) = call(&env, "steer_workflow", json!({"phases": [], "decisions": [{"task": "billing-notes", "do": "skip", "note": "Not needed."}]})).await;
    assert!(!is_err && text.contains("Nothing more is planned"), "{text}");
    // Only the task is decided, and a phase is due: that is still its own to write.
    let (mut spec, mut st) = running();
    spec.phases.truncate(1);
    spec.phases.push(PhaseSpec { name: "last".into(), goal: "The rest.".into(), ..Default::default() });
    workflow::graph::follow(&spec, &mut st);
    *env.running.lock() = Some((spec, st));
    let (is_err, text) = call(&env, "steer_workflow", json!({"decide": {"task": "billing-notes", "do": "skip", "note": "Not needed."}})).await;
    assert!(!is_err && text.contains("Phase \"last\" is still yours to write") && !text.contains("End your turn now"), "{text}");

    let before = env.steered.lock().len();
    let bad: Vec<(Value, &[&str])> = vec![
        (json!({"decide": [{"task": "billing-notes", "do": "retry", "note": "again"}]}), &["`decide` 1 (\"billing-notes\")", "at least 20 characters", "fails the same way"]),
        (json!({"decide": [{"task": "billing-notes", "do": "redo", "note": "x"}]}), &["retry, accept or skip"]),
        (json!({"tasks": [task("new-one", "auth")]}), &["looks like a new task", "`phases`"]),
        (json!({"decide": [{"do": "skip"}]}), &["missing `task`"]),
        (json!({"task": "billing-notes"}), &["unknown field `task`", "`decide`"]),
        (json!({"phases": "later"}), &["`phases` must be an array"]),
    ];
    for (input, needles) in bad {
        let (is_err, text) = call(&env, "steer_workflow", input.clone()).await;
        assert!(is_err, "{input}: {text}");
        for n in needles {
            assert!(text.contains(n), "{input}: {n:?} in {text}");
        }
    }
    assert_eq!(env.steered.lock().len(), before, "nothing of it reached the daemon");
    let (is_err, text) = call(&env, "steer_workflow", json!({"decide": [{"task": "auth-notes", "do": "skip", "note": "x"}]})).await;
    assert!(is_err && text.contains("is done and merged") && text.contains("Nothing was changed"), "{text}");
}

#[tokio::test]
async fn status_says_who_decides_and_what_reviews_found() {
    let env = WfEnv::default();
    let (_, mut st) = running();
    st.requirements = vec![RequirementLine { text: "Import CSV.".into(), state: RequirementState::Met }, RequirementLine { text: "Export.".into(), state: RequirementState::Open }];
    st.findings = vec![FindingLine { id: "F1".into(), title: "An empty body returns 500".into(), place: "src/api.rs:88".into(), severity: Severity::Blocker, state: FindingState::Open, task: None }];
    st.pace = Some("18 of 40 at once: this Mac has no memory for more.".into());
    st.spend = WorkflowSpend { agents: 7, tokens: 120_000, micro_usd: 3_100_000, estimated: false };
    env.listed.lock().push(st);
    let (_, text) = call(&env, "workflow_status", json!({})).await;
    for needle in ["- billing-notes [needs a decision]: YOU decide, reported done, but its check fails", "F1 src/api.rs:88: An empty body returns 500", "requirements: 1 met, 1 not met, 0 not checked yet", "pace: 18 of 40", "used: 7 agents, 120000 tokens, $3.10"] {
        assert!(text.contains(needle), "{needle:?} missing: {text}");
    }
    // A big one: what is open stays readable, what is done is counted.
    let mut big = env.listed.lock()[0].clone();
    big.phases[0].tasks.extend((0..150).map(|i| TaskStatus { name: format!("part-{i}"), state: TaskState::Done { summary: "It is done and all its tests pass.".into() }, ..Default::default() }));
    *env.listed.lock() = vec![big];
    let (_, text) = call(&env, "workflow_status", json!({})).await;
    assert!(text.len() <= 6_000 && text.contains("needs a decision") && text.contains("(151 more: done or not started)") && text.contains("phase 2"), "{text}");
}

// ───────────────────────────────── finish_task ─────────────────────────────────

const PROOF: &str = "curl -d '' localhost/api prints 500; src/api.rs:88 unwraps the body";

#[tokio::test]
async fn who_looks_reports_findings_as_data_and_a_thin_report_is_not_a_finish() {
    let env = WfEnv::default();
    *env.form.lock() = Some(TaskForm { role: TaskRole::Checker, items: false });
    *env.given.lock() = vec![LedgerItem { id: "F1".into(), title: "x".into(), ..Default::default() }];
    let d = agent_tool_defs_for(&env, &ctx(), true).into_iter().find(|d| d.name == "finish_task").unwrap();
    assert_eq!(d.input_schema["required"], json!(["summary", "findings"]));
    assert!(d.input_schema["properties"].get("replan").is_none() && d.description.len() < 2_048);

    let good = json!({"summary": "I ran it with every kind of input.", "findings": [{"title": "An empty body returns 500", "where": "src/api.rs:88", "evidence": PROOF, "severity": "critical"}], "answers": [{"id": "f1", "status": "still open", "evidence": PROOF}]});
    for (f, needle) in [
        (&(|v: &mut Value| { v.as_object_mut().unwrap().remove("findings"); }) as &dyn Fn(&mut Value), "`findings` is missing"),
        (&|v| v["findings"][0]["evidence"] = json!("It breaks."), "show how you know"),
        (&|v| v["findings"][0]["severity"] = json!("spicy"), "`severity` must be blocker or minor"),
        (&|v| v["answers"] = json!([]), "did not answer F1"),
        (&|v| v["answers"][0]["status"] = json!("dunno"), "F1: `status` must be fixed, refuted or open"),
        (&|v| v["summary"] = json!(" "), "summary is empty"),
    ] {
        let mut v = good.clone();
        f(&mut v);
        let (is_err, text) = call(&env, "finish_task", v).await;
        assert!(is_err && text.contains(needle), "{needle:?}: {text}");
    }
    assert_eq!((*env.commits.lock(), env.reports.lock().len()), (0, 0), "nothing was committed, nothing is finished");
    let (is_err, text) = call(&env, "finish_task", good).await;
    assert!(!is_err && text.contains("Task finished"), "{text}");
    let r = env.reports.lock()[0].clone();
    assert_eq!((r.findings.as_ref().unwrap()[0].severity, r.answers[0].id.as_str(), r.answers[0].status), (Severity::Blocker, "F1", Verdict::Open));
    // "It could not be looked at" needs no form.
    let (is_err, _) = call(&env, "finish_task", json!({"summary": "FAILED: it does not build here."})).await;
    assert!(!is_err);
}

#[tokio::test]
async fn who_works_reports_lists_and_a_wrong_plan_and_everybody_else_is_asked_for_nothing_new() {
    let env = WfEnv::default();
    *env.form.lock() = Some(TaskForm { role: TaskRole::Worker, items: true });
    let d = agent_tool_defs_for(&env, &ctx(), false).into_iter().find(|d| d.name == "finish_task").unwrap();
    assert_eq!(d.input_schema["required"], json!(["summary", "items"]));
    let (is_err, text) = call(&env, "finish_task", json!({"summary": "Found three."})).await;
    assert!(is_err && text.contains("`items` is missing"), "{text}");
    let (is_err, text) = call(&env, "finish_task", json!({"summary": "Found two.", "items": ["src/a.rs: no check", " src/b.rs: no check "], "replan": "None."})).await;
    assert!(!is_err, "{text}");
    let r = env.reports.lock()[0].clone();
    assert_eq!((r.items.unwrap(), r.replan), (vec!["src/a.rs: no check".to_string(), "src/b.rs: no check".into()], None), "a field filled in for nothing says nothing");
    let (is_err, _) = call(&env, "finish_task", json!({"summary": "Found none.", "items": [], "replan": "The routes are generated: change the generator instead."})).await;
    assert!(!is_err && env.reports.lock()[1].replan.as_deref() == Some("The routes are generated: change the generator instead."));

    *env.form.lock() = None;
    let d = agent_tool_defs_for(&env, &ctx(), false).into_iter().find(|d| d.name == "finish_task").unwrap();
    assert_eq!(d, tool_defs(false).into_iter().find(|d| d.name == "finish_task").unwrap());
    let (is_err, _) = call(&env, "finish_task", json!({"summary": "Done."})).await;
    assert!(!is_err && env.reports.lock().len() == 2, "no workflow, no report");
}

/// Remembers what its sessions were started with.
#[derive(Default)]
struct Claude(Mutex<Vec<AgentSessionConfig>>);

struct Answers;

#[async_trait::async_trait]
impl AgentBackend for Claude {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        self.0.lock().push(cfg);
        Ok(Box::new(Answers))
    }
}

#[async_trait::async_trait]
impl AgentSession for Answers {
    async fn send(&self, _: String) -> LlmResult<futures::stream::BoxStream<'static, LlmResult<AgentEvent>>> { Ok(Box::pin(futures::stream::iter([Ok(AgentEvent::TurnDone { error: None })]))) }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

/// Claude Code's own ways to start agents are closed to the agents of a workflow: no limit would count those, and nobody
/// would see them.
#[tokio::test]
async fn an_agent_of_a_workflow_has_no_agents_of_its_own() {
    let own = async |form: Option<TaskForm>| {
        let (env, backend, me) = (std::sync::Arc::new(WfEnv::default()), std::sync::Arc::new(Claude::default()), ctx());
        *env.form.lock() = form;
        let spec = AgentSpec { name: me.name, provider: ProviderId::ClaudeCode, model: "opus".into(), system_prompt: None, permission_mode: me.mode, reasoning_effort: None, tuning: Default::default() };
        let info = AgentInfo { id: me.agent, category: me.category, room: me.room, spec, state: AgentState::Idle, branch: me.branch, workdir: me.workdir, input_tokens: 0, output_tokens: 0, created_ms: 0, meta: Default::default() };
        let agent = spawn_agent(info, Backend::Agent(backend.clone()), env);
        agent.user_message("hi");
        while backend.0.lock().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        agent.stop().await;
        let off = backend.0.lock()[0].disallowed_tools.clone();
        ["Task", "Agent", "Workflow"].iter().filter(|t| !off.iter().any(|o| o == *t)).count()
    };
    assert_eq!(own(Some(TaskForm { role: TaskRole::Worker, items: false })).await, 0);
    assert_eq!(own(None).await, 3, "everybody else keeps them");
}
