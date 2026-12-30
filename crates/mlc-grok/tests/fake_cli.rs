//! GrokBackend against a fake `grok` (a shell script that answers with the lines the real one, 1.0.106, was seen to send). No
//! Grok, no sign-in, no network.

use futures::StreamExt;
use mlc_grok::{GrokBackend, Login};
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, LlmError, LlmResult, Usage};
use mlc_protocol::usage::{LimitStatus, UsageMeter};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const AGENT: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

/// Its folder has the switches: `signed-out`, `no-load`, `full` (the week is used up), `deaf` (to a stop) and `slow`.
const FAKE: &str = r#"#!/bin/sh
me="$(dirname "$0")"
printf '%s\n' "$@" > "$me/args.txt"
env > "$me/env.txt"
echo $$ >> "$me/pids.txt"
say() { printf '%s\n' "$1"; }
update() { say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":'"$1"'}}'; }
opened='"models":{"currentModelId":"grok-4.6"}'
ready='{"jsonrpc":"2.0","method":"_x.ai/mcp/server_status","params":{"name":"malachite","status":"ready"}}'
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$me/stdin.txt"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  answer() { say '{"jsonrpc":"2.0","id":'"$id"',"result":'"$1"'}'; }
  fail() { say '{"jsonrpc":"2.0","id":'"$id"',"error":'"$1"'}'; }
  case "$line" in
    *'"method":"initialize"'*)
      [ -e "$me/slow" ] && continue
      methods='{"id":"cached_token"},{"id":"grok.com"}'
      [ -e "$me/signed-out" ] && methods='{"id":"grok.com"}'
      answer '{"authMethods":['"$methods"'],"_meta":{"agentVersion":"1.0.106","modelState":{"availableModels":[{"modelId":"grok-4.6","name":"Grok 4.6","_meta":{"totalContextTokens":500000,"reasoningEfforts":[{"id":"high","default":true},{"id":"low"}]}},{"modelId":"grok-9","name":"Grok 9","_meta":{"totalContextTokens":1000}}]}}}'
      ;;
    *'"method":"session/new"'*)
      say "$ready"
      answer '{"sessionId":"s1",'"$opened"'}'
      ;;
    *'"method":"session/load"'*)
      if [ -e "$me/no-load" ]; then fail '{"code":-32603,"message":"Path not found.","data":{"code":"FS_NOT_FOUND"}}'; continue; fi
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"an old answer"}}'
      say "$ready"
      answer '{'"$opened"'}'
      ;;
    *'"method":"session/set_'*) answer '{}' ;;
    *'"method":"_x.ai/billing"'*)
      pct=12.5; [ -e "$me/full" ] && pct=100
      answer '{"config":{"creditUsagePercent":'$pct',"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","start":"2026-12-28T00:00:00Z","end":"2027-01-04T00:00:00Z"}}}'
      ;;
    *'"method":"session/cancel"'*)
      [ -e "$me/deaf" ] && continue
      say '{"jsonrpc":"2.0","id":'"$turn"',"result":{"stopReason":"cancelled","_meta":{"cancellationCategory":"MidTurnAbort"}}}'
      ;;
    *'"method":"session/prompt"'*)
      turn=$id
      case "$line" in
        *HANG*) update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}' ;;
        *DIE*) echo "panicked: it fell over" >&2; exit 3 ;;
        *LIMIT*) fail '{"code":-32003,"message":"Rate limited","data":"API error (status 429 Too Many Requests): You have reached your weekly limit"}' ;;
        *ASK*)
          say '{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{"sessionId":"s1","toolCall":{"toolCallId":"c1","title":"x","rawInput":{"command":"ls"},"_meta":{"x.ai/tool":{"name":"run_terminal_command"}}},"options":[{"optionId":"allow-once","kind":"allow_once"},{"optionId":"reject-once","kind":"reject_once"}]}}'
          IFS= read -r said; printf '%s\n' "$said" >> "$me/stdin.txt"
          answer '{"stopReason":"cancelled","_meta":{"cancellationCategory":"PermissionRejected"}}'
          ;;
        *)
          update '{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"plan"}}'
          update '{"sessionUpdate":"tool_call","toolCallId":"c1","title":"use_tool","rawInput":{"tool_name":"malachite__bash","tool_input":{"command":"ls"}},"_meta":{"x.ai/tool":{"name":"use_tool"}}}'
          update '{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","rawOutput":{"type":"MCP","output":{"OkayOutput":"a.txt"}}}'
          update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hi"}}'
          answer '{"stopReason":"end_turn","_meta":{"usage":{"inputTokens":10,"outputTokens":4,"cachedReadTokens":6}}}'
          ;;
      esac
      ;;
  esac
done
"#;

struct Env {
    dir: tempfile::TempDir,
    work: PathBuf,
}

impl Env {
    fn new() -> Self {
        static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        HOME.get_or_init(|| {
            let h = tempfile::tempdir().unwrap();
            // SAFETY: set once, before any session starts.
            unsafe {
                std::env::set_var("MLC_HOME", h.path());
                std::env::set_var("MLC_SUBZERO", "inproc");
                std::env::set_var("XAI_API_KEY", "fake-key-in-mlcd-env");
            }
            h
        });
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("grok");
        std::fs::write(&bin, FAKE).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.path().join("auth.json"), r#"{"made":"up"}"#).unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        Self { dir, work }
    }

    fn path(&self, name: &str) -> PathBuf { self.dir.path().join(name) }

    fn switch(&self, name: &str) { std::fs::write(self.path(name), "").unwrap() }

    fn read(&self, name: &str) -> String { std::fs::read_to_string(self.path(name)).unwrap() }

    /// What it was told, without the billing questions, whose moment is not fixed.
    fn heard(&self) -> Vec<Value> {
        self.read("stdin.txt").lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|v| v["method"] != "_x.ai/billing").collect()
    }

    fn backend(&self) -> GrokBackend {
        let ms = Duration::from_millis;
        GrokBackend::new(self.path("data")).binary(self.path("grok")).login(Login { dir: self.dir.path().into() }).graces(ms(300), ms(500), ms(500))
    }

    fn cfg(&self, resume: Option<&str>) -> AgentSessionConfig {
        AgentSessionConfig {
            model: "grok-4.6".into(),
            cwd: self.work.clone(),
            system_prompt_append: "You are {name}.".into(),
            resume_session: resume.map(str::to_string),
            agent_id: AGENT.into(),
            daemon_socket: "/tmp/mlcd-test.sock".into(),
            mlc_binary: "/usr/local/bin/mlc".into(),
            reasoning_effort: Some("xhigh".into()),
            env: vec![("CARGO_TARGET_DIR".into(), "/tmp/target-x".into()), ("OPENAI_API_KEY".into(), "fake-key-in-task-env".into())],
            extra_write_paths: vec![],
            disallowed_tools: vec![],
            tuning: Default::default(),
            extra_read_dirs: vec![],
            project_dirs: vec![],
        }
    }
}

/// The events of a turn, the account's windows apart: they come when they come.
async fn turn(s: LlmResult<futures::stream::BoxStream<'static, LlmResult<AgentEvent>>>) -> (Vec<AgentEvent>, Vec<UsageMeter>) {
    let all = tokio::time::timeout(Duration::from_secs(10), s.unwrap().map(|e| e.unwrap()).collect::<Vec<_>>()).await.expect("the turn ends");
    let (meters, events): (Vec<_>, Vec<_>) = all.into_iter().partition(|e| matches!(e, AgentEvent::Meter(_)));
    (events, meters.into_iter().filter_map(|m| if let AgentEvent::Meter(m) = m { Some(m) } else { None }).collect())
}

fn done(error: Option<&str>) -> AgentEvent { AgentEvent::TurnDone { error: error.map(str::to_string) } }

fn started(id: &str) -> AgentEvent { AgentEvent::SessionStarted { session_id: id.into() } }

#[tokio::test]
async fn a_turn_and_what_the_program_is_given() {
    let env = Env::new();
    let backend = env.backend();
    let session = backend.start_session(env.cfg(None)).await.unwrap();
    let (events, _) = turn(session.send("hello".into()).await).await;
    assert_eq!(events, vec![
        started("s1"),
        AgentEvent::ReasoningDelta { text: "plan".into() },
        AgentEvent::ToolCall { call_id: "c1".into(), name: "bash".into(), input: json!({"command": "ls"}) },
        AgentEvent::ToolResult { call_id: "c1".into(), output: "a.txt".into(), is_error: false },
        AgentEvent::TextDelta { text: "Hi".into() },
        AgentEvent::Usage(Usage { input_tokens: 10, output_tokens: 4, cached_tokens: 6 }),
        done(None),
    ]);
    let (events, _) = turn(session.send("again".into()).await).await;
    assert_eq!(events[0], AgentEvent::ReasoningDelta { text: "plan".into() }, "the session is announced once");

    assert_eq!(env.read("args.txt").lines().collect::<Vec<_>>(), ["agent", "--no-leader", "--model", "grok-4.6", "stdio"]);
    let heard = env.heard();
    let new = &heard[1]["params"];
    assert_eq!(new["mcpServers"], json!([{"name": "malachite", "command": "/usr/local/bin/mlc", "args": ["mcp", "--agent", AGENT, "--socket", "/tmp/mlcd-test.sock"], "env": []}]));
    assert_eq!(new["_meta"]["agentProfile"]["tools"], json!(["search_tool", "use_tool"]), "no tool of its own");
    assert!(new["_meta"]["rules"].as_str().unwrap().ends_with("You are {name}."));
    assert_eq!(heard[2]["params"], json!({"sessionId": "s1", "configId": "reasoning_effort", "value": "high"}), "the nearest level the model has");
    assert_eq!(heard[3]["params"], json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "hello"}]}));

    let vars = env.read("env.txt");
    assert!(!vars.contains("fake-key"), "no key reaches it");
    let state = mlc_grok::agent_state(&env.path("data"), AGENT);
    for line in [format!("GROK_HOME={}", state.join("home").display()), format!("GROK_AUTH_PATH={}", env.path("auth.json").display()), "CARGO_TARGET_DIR=/tmp/target-x".into(), "MLC_SZ_SIG=grok".into()] {
        assert!(vars.lines().any(|l| l == line), "{line}");
    }
    assert!(!vars.lines().any(|l| l.starts_with("MLC_HOME=")));
    assert_eq!(backend.models().await.unwrap().iter().map(|m| m.id.clone()).collect::<Vec<_>>(), ["grok-4.6", "grok-9"], "its own list");

    let pid = session.pid().await.unwrap();
    session.shutdown().await.unwrap();
    assert!(!mlc_protocol::process::group_alive(pid));
    assert!(session.send("more".into()).await.is_err());
}

#[tokio::test]
async fn a_session_is_resumed_and_its_history_is_not_said_again() {
    let env = Env::new();
    let session = env.backend().start_session(env.cfg(Some("old"))).await.unwrap();
    let (events, _) = turn(session.send("hi".into()).await).await;
    assert_eq!(events[..2], [started("old"), AgentEvent::ReasoningDelta { text: "plan".into() }]);
    assert_eq!((&env.heard()[1]["method"], &env.heard()[1]["params"]["sessionId"]), (&json!("session/load"), &json!("old")));
    session.shutdown().await.unwrap();

    env.switch("no-load");
    let session = env.backend().start_session(env.cfg(Some("gone"))).await.unwrap();
    let (events, _) = turn(session.send("hi".into()).await).await;
    assert_eq!(events[0], started("s1"), "a lost one is replaced");
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_turn_can_be_stopped_and_the_next_one_runs() {
    let env = Env::new();
    let session = env.backend().start_session(env.cfg(None)).await.unwrap();
    for deaf in [false, true] {
        let mut s = session.send("HANG".into()).await.unwrap();
        while s.next().await.unwrap().unwrap() != (AgentEvent::TextDelta { text: "working".into() }) {}
        assert!(session.send("x".into()).await.is_err(), "one turn at a time");
        if deaf {
            env.switch("deaf");
        }
        session.interrupt().await.unwrap();
        assert_eq!(turn(Ok(s)).await.0, vec![done(Some("interrupted"))]);
    }
    let (events, _) = turn(session.send("hi".into()).await).await;
    assert_eq!(events.last(), Some(&done(None)));
    assert_eq!(env.read("pids.txt").lines().count(), 2, "the one that did not listen was replaced");
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_crash_ends_the_turn_and_three_stop_the_session() {
    let env = Env::new();
    let session = env.backend().start_session(env.cfg(None)).await.unwrap();
    for _ in 0..3 {
        let (events, _) = turn(session.send("DIE".into()).await).await;
        assert_eq!(events.last(), Some(&done(Some("Grok stopped: panicked: it fell over"))));
    }
    assert!(matches!(session.send("hi".into()).await, Err(LlmError::Other(m)) if m.contains("3 times in 10 minutes")));
}

#[tokio::test]
async fn a_tool_of_its_own_is_refused() {
    let env = Env::new();
    let session = env.backend().start_session(env.cfg(None)).await.unwrap();
    let (events, _) = turn(session.send("ASK".into()).await).await;
    assert!(matches!(events.last(), Some(AgentEvent::TurnDone { error: Some(e) }) if e.contains("not one of Malachite's")), "{events:?}");
    let answer = env.heard().into_iter().find(|v| v["id"] == 0).unwrap();
    assert_eq!(answer["result"]["outcome"]["optionId"], "reject-once");
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_limit_names_the_window_that_is_full() {
    let env = Env::new();
    env.switch("full");
    let session = env.backend().start_session(env.cfg(None)).await.unwrap();
    let (events, meters) = turn(session.send("LIMIT".into()).await).await;
    assert!(matches!(events.last(), Some(AgentEvent::TurnDone { error: Some(e) }) if e.contains("You have reached your weekly limit")), "{events:?}");
    let last = &meters.last().unwrap().windows()[0];
    assert_eq!((last.id.as_str(), last.status, last.used_pct), ("weekly", LimitStatus::Rejected, Some(100.0)));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_usage_is_asked_without_an_agent_and_leaves_no_process() {
    let env = Env::new();
    let backend = env.backend();
    let Some(UsageMeter::Windows { windows }) = backend.usage().await.unwrap() else { panic!("no windows") };
    assert_eq!((windows[0].label.as_str(), windows[0].used_pct), ("weekly", Some(12.5)));
    assert!(!env.read("stdin.txt").contains("session/"), "no session is opened");
    let pid = env.read("pids.txt").trim().parse().unwrap();
    assert!(!mlc_protocol::process::group_alive(pid));
}

#[tokio::test]
async fn an_answer_nobody_waits_for_leaves_no_process() {
    let env = Env::new();
    env.switch("slow");
    let backend = env.backend();
    assert!(tokio::time::timeout(Duration::from_millis(400), backend.usage()).await.is_err());
    let pid = env.read("pids.txt").trim().parse().unwrap();
    for _ in 0..100 {
        if !mlc_protocol::process::group_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("it still runs");
}

#[tokio::test]
async fn without_a_program_or_a_sign_in_it_says_what_to_do() {
    let env = Env::new();
    let refused = |b: GrokBackend| {
        let cfg = env.cfg(None);
        async move { b.start(cfg).await.err().expect("refused").to_string() }
    };
    assert!(refused(env.backend().binary("/nonexistent/grok")).await.contains("not installed"));
    let nobody = env.backend().login(Login { dir: Path::new("/nonexistent").into() });
    assert_eq!(nobody.usage().await.unwrap(), None);
    assert!(refused(nobody).await.contains("grok login"));
    // The file is there, but the program does not take it.
    env.switch("signed-out");
    assert!(refused(env.backend()).await.contains("grok login"));
}
