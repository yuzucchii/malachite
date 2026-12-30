//! AdkBackend against a fake runner (a shell script emitting canned protocol lines, like the fake `claude`).
//! No Python, no ADK, no Google: the "interpreter" is the script, called as `<script> -I <runner.py>`.

use futures::StreamExt;
use mlc_adk::{AdkBackend, AdkPaths, GoogleEnv, SandboxPlan};
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, LlmResult, MediaInput, Usage};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const AGENT: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

const FAKE: &str = r#"#!/bin/sh
printf '%s\n' "$@" > args.txt
env > env.txt
ps -o pgid= -p $$ | tr -d ' ' > pgid.txt
echo $$ > pid.txt
SID="${MLC_ADK_SESSION:-adk-sess-1}"
echo "{\"type\":\"ready\",\"session_id\":\"$SID\",\"adk_version\":\"2.11.0\"}"
noint=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> stdin.txt
  case "$line" in
    *'"interrupt"'*)
      if [ "$noint" = 1 ]; then continue; fi
      echo '{"type":"turn_done","error":"interrupted"}'
      ;;
    *HANG*)
      echo '{"type":"event","event":{"author":"malachite","partial":true,"content":{"parts":[{"text":"working"}]}}}'
      ;;
    *NOINT*)
      noint=1
      echo '{"type":"event","event":{"author":"malachite","partial":true,"content":{"parts":[{"text":"stuck"}]}}}'
      ;;
    *DIE*)
      echo "Traceback (most recent call last):" >&2
      echo "RuntimeError: runner fell over" >&2
      exit 3
      ;;
    *FATAL*)
      echo '{"type":"fatal","message":"ModuleNotFoundError: No module named '"'"'google.adk'"'"'"}'
      exit 2
      ;;
    *GARBAGE*)
      echo 'this is not json'
      sleep 30
      ;;
    *TOOLS*)
      echo '{"type":"event","event":{"author":"malachite","partial":true,"content":{"parts":[{"text":"Looking."}]}}}'
      echo '{"type":"event","event":{"author":"malachite","content":{"role":"model","parts":[{"text":"Looking."},{"functionCall":{"id":"adk-1","name":"bash","args":{"command":"rm x"}}}]},"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":5,"cachedContentTokenCount":40}}}'
      echo '{"type":"event","event":{"author":"malachite","content":{"role":"user","parts":[{"functionResponse":{"id":"adk-1","name":"bash","response":{"content":[{"type":"text","text":"Blocked: rm. Use delete_file."}],"is_error":true}}}]}}}'
      echo '{"type":"event","event":{"author":"malachite","content":{"role":"model","parts":[{"text":"It was refused."}]},"usageMetadata":{"promptTokenCount":120,"candidatesTokenCount":7,"thoughtsTokenCount":3}}}'
      echo '{"type":"turn_done","error":null}'
      ;;
    *QUOTA*)
      echo '{"type":"event","event":{"author":"malachite","errorCode":"RESOURCE_EXHAUSTED","errorMessage":"Resource exhausted, please try again later."}}'
      echo '{"type":"turn_done","error":null}'
      ;;
    *RAWQUOTA*)
      echo '{"type":"turn_done","error":"_ResourceExhaustedError: On how to mitigate this issue, please refer to the docs. 429 RESOURCE_EXHAUSTED. Resource exhausted, please try again later."}'
      ;;
    *'rate-limited the last step'*)
      echo '{"type":"event","event":{"author":"malachite","content":{"role":"model","parts":[{"text":"resumed"}]}}}'
      echo '{"type":"turn_done","error":null}'
      ;;
    *SPAWNBG*)
      sh -c 'sleep 60' >/dev/null 2>&1 </dev/null &
      echo $! > bg.pid
      echo '{"type":"turn_done","error":null}'
      ;;
    *)
      echo '{"type":"event","event":{"author":"malachite","partial":true,"content":{"parts":[{"text":"plan","thought":true}]}}}'
      echo '{"type":"event","event":{"author":"malachite","partial":true,"content":{"parts":[{"text":"Hi "}]}}}'
      echo '{"type":"event","event":{"author":"malachite","partial":true,"content":{"parts":[{"text":"there"}]}}}'
      echo '{"type":"event","event":{"author":"malachite","content":{"role":"model","parts":[{"text":"plan","thought":true},{"text":"Hi there"}]},"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"thoughtsTokenCount":2,"cachedContentTokenCount":6},"invocationId":"e-1","actions":{}}}'
      echo '{"type":"turn_done","error":null}'
      ;;
  esac
done
"#;

struct Env {
    dir: tempfile::TempDir,
    bin: PathBuf,
    work: PathBuf,
}

fn setup() -> Env {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let h = tempfile::tempdir().unwrap();
        // SAFETY: set once, before any session starts. A key in mlcd's own environment must never reach the child.
        unsafe {
            std::env::set_var("MLC_HOME", h.path());
            std::env::set_var("MLC_SUBZERO", "inproc");
            std::env::set_var("GEMINI_API_KEY", "fake-gemini-key-in-mlcd-env");
            std::env::set_var("MLC_SZ_RUN", "run-test");
        }
        h
    });
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("python");
    std::fs::write(&bin, FAKE).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    Env { dir, bin, work }
}

fn google() -> GoogleEnv { GoogleEnv { adc_path: Some("/fake/adc.json".into()), project: "demo-1".into(), location: "global".into() } }

fn backend(env: &Env) -> AdkBackend {
    AdkBackend::with_google_env(AdkPaths::from_data_dir(env.dir.path()), google())
        .python(&env.bin)
        .interrupt_grace(Duration::from_millis(300))
        .stop_grace(Duration::from_millis(500), Duration::from_millis(500))
        .rate_waits(vec![])
}

fn cfg(work: &Path, resume: Option<&str>) -> AgentSessionConfig {
    AgentSessionConfig {
        model: "gemini-3.5-flash".into(),
        cwd: work.to_path_buf(),
        system_prompt_append: "You are agent {name}. Keep {braces}.".into(),
        resume_session: resume.map(str::to_string),
        agent_id: AGENT.into(),
        daemon_socket: PathBuf::from("/tmp/mlcd-test.sock"),
        mlc_binary: PathBuf::from("/usr/local/bin/mlc"),
        reasoning_effort: Some("xhigh".into()),
        env: vec![
            ("CARGO_TARGET_DIR".into(), "/tmp/target-x".into()),
            ("GOOGLE_API_KEY".into(), "fake-google-key-in-task-env".into()),
            ("OPENAI_API_KEY".into(), "fake-openai-key".into()),
        ],
        extra_write_paths: vec![],
        disallowed_tools: vec![],
        tuning: Default::default(),
        extra_read_dirs: vec![],
        project_dirs: vec![],
    }
}

async fn collect(s: futures::stream::BoxStream<'static, LlmResult<AgentEvent>>) -> Vec<AgentEvent> {
    tokio::time::timeout(Duration::from_secs(10), s.map(|e| e.unwrap()).collect::<Vec<_>>()).await.expect("turn timed out")
}

fn read_env(work: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(work.join("env.txt"))
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect()
}

fn get(env: &[(String, String)], k: &str) -> Option<String> { env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()) }

fn stdin_lines(work: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(work.join("stdin.txt")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[tokio::test]
async fn a_turn_maps_text_thoughts_and_usage_and_dedupes_the_final_repeat() {
    let env = setup();
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    let ev = collect(session.send("hello {there}".into()).await.unwrap()).await;
    assert_eq!(ev, vec![
        AgentEvent::SessionStarted { session_id: "adk-sess-1".into() },
        AgentEvent::ReasoningDelta { text: "plan".into() },
        AgentEvent::TextDelta { text: "Hi ".into() },
        AgentEvent::TextDelta { text: "there".into() },
        AgentEvent::Usage(Usage { input_tokens: 10, output_tokens: 6, cached_tokens: 6 }),
        AgentEvent::TurnDone { error: None },
    ]);
    assert_eq!(session.adk_version().as_deref(), Some("2.11.0"));
    // Second turn on the same process: no repeated SessionStarted.
    let ev = collect(session.send("again".into()).await.unwrap()).await;
    assert_eq!(ev.first(), Some(&AgentEvent::ReasoningDelta { text: "plan".into() }));
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));

    let lines = stdin_lines(&env.work);
    assert_eq!(lines[0], json!({"type":"user","text":"hello {there}"}));
    // The command: the interpreter isolated, the embedded runner written under <data>/adk/runner.
    let args = std::fs::read_to_string(env.work.join("args.txt")).unwrap();
    let runner = env.dir.path().join("adk/runner/malachite_adk_runner.py");
    assert_eq!(args.lines().collect::<Vec<_>>(), vec!["-I", runner.to_str().unwrap()]);
    assert_eq!(std::fs::read_to_string(&runner).unwrap(), mlc_adk::RUNNER_SOURCE);
    // The instruction goes in a file, braces untouched.
    let state = env.dir.path().join("adk/agents").join(AGENT);
    assert_eq!(std::fs::read_to_string(state.join("instruction.md")).unwrap(), "You are agent {name}. Keep {braces}.");
    session.shutdown().await.unwrap();
    assert!(session.send("after shutdown".into()).await.is_err());
}

#[tokio::test]
async fn tool_calls_results_and_errors_map() {
    let env = setup();
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    let ev = collect(session.send("TOOLS".into()).await.unwrap()).await;
    assert_eq!(ev[1..], [
        AgentEvent::TextDelta { text: "Looking.".into() },
        AgentEvent::ToolCall { call_id: "adk-1".into(), name: "bash".into(), input: json!({"command":"rm x"}) },
        AgentEvent::ToolResult { call_id: "adk-1".into(), output: "Blocked: rm. Use delete_file.".into(), is_error: true },
        AgentEvent::TextDelta { text: "It was refused.".into() },
        AgentEvent::Usage(Usage { input_tokens: 220, output_tokens: 15, cached_tokens: 40 }),
        AgentEvent::TurnDone { error: None },
    ]);
    let ev = collect(session.send("QUOTA".into()).await.unwrap()).await;
    assert_eq!(ev, vec![AgentEvent::TurnDone { error: Some(mlc_adk::stream::RATE_LIMITED.into()) }]);
    // An older runner's raw Python 429 reads the same.
    let ev = collect(session.send("RAWQUOTA".into()).await.unwrap()).await;
    assert_eq!(ev, vec![AgentEvent::TurnDone { error: Some("Google is rate-limiting this project (429); it will retry on the next message.".into()) }]);
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_environment_is_an_allow_list_with_the_google_variables_and_no_key() {
    let env = setup();
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    collect(session.send("hi".into()).await.unwrap()).await;
    let e = read_env(&env.work);
    for (k, _) in &e {
        assert!(!k.contains("API_KEY"), "{k} reached the ADK runner");
    }
    let all = std::fs::read_to_string(env.work.join("env.txt")).unwrap();
    for secret in ["fake-gemini-key-in-mlcd-env", "fake-google-key-in-task-env", "fake-openai-key"] {
        assert!(!all.contains(secret), "{secret}");
    }
    assert_eq!(get(&e, "GOOGLE_APPLICATION_CREDENTIALS").as_deref(), Some("/fake/adc.json"));
    assert_eq!(get(&e, "GOOGLE_CLOUD_PROJECT").as_deref(), Some("demo-1"));
    assert_eq!(get(&e, "GOOGLE_CLOUD_LOCATION").as_deref(), Some("global"));
    assert_eq!(get(&e, "GOOGLE_GENAI_USE_ENTERPRISE").as_deref(), Some("True"));
    assert_eq!(get(&e, "GOOGLE_GENAI_USE_VERTEXAI").as_deref(), Some("True"));
    assert_eq!(get(&e, "MLC_AGENT_ID").as_deref(), Some(AGENT));
    assert_eq!(get(&e, "MLC_DAEMON_SOCKET").as_deref(), Some("/tmp/mlcd-test.sock"));
    assert_eq!(get(&e, "MLC_BIN").as_deref(), Some("/usr/local/bin/mlc"));
    assert_eq!(get(&e, "MLC_ADK_MODEL").as_deref(), Some("gemini-3.5-flash"));
    assert_eq!(get(&e, "MLC_ADK_THINKING").as_deref(), Some("high"));
    let state = env.dir.path().join("adk/agents").join(AGENT);
    assert_eq!(get(&e, "MLC_ADK_DB"), Some(state.join("sessions.db").to_string_lossy().into_owned()));
    assert_eq!(get(&e, "MLC_ADK_SESSION"), None, "a new session");
    assert_eq!(get(&e, "CARGO_TARGET_DIR").as_deref(), Some("/tmp/target-x"));
    assert_eq!(get(&e, "PATH"), std::env::var("PATH").ok());
    assert_eq!(get(&e, "HOME"), std::env::var("HOME").ok());
    // Not on the allow-list: gone.
    assert_eq!(get(&e, "MLC_HOME"), None);
    assert_eq!(get(&e, "MLC_SUBZERO"), None);
    // sub-zero: tagged as the agent's lease, signature adk.
    let (run, owner) = mlc_protocol::subzero::parse_tag_value(&get(&e, "MLC_SZ").unwrap()).unwrap();
    assert_eq!(run, "run-test");
    assert_eq!(owner, mlc_protocol::subzero::ProcOwner::Agent(AGENT.parse().unwrap()));
    assert_eq!(get(&e, "MLC_SZ_LIFETIME").as_deref(), Some("lease"));
    assert_eq!(get(&e, "MLC_SZ_SIG").as_deref(), Some("adk"));
    // Its own process group, led by the runner; cwd is the working copy.
    let pgid = std::fs::read_to_string(env.work.join("pgid.txt")).unwrap();
    let pid = std::fs::read_to_string(env.work.join("pid.txt")).unwrap();
    assert_eq!(pgid.trim(), pid.trim());
    assert_eq!(session.pid().await.map(|p| p.to_string()), Some(pid.trim().to_string()));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_spawn_is_reported_to_sub_zero() {
    let env = setup();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let s2 = seen.clone();
    mlc_protocol::subzero::set_spawn_reporter(Some(Arc::new(move |s| s2.lock().unwrap().push(s))));
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    let pid = session.pid().await.unwrap();
    let found = seen.lock().unwrap().iter().any(|s| {
        s.pid == pid
            && s.lifetime == mlc_protocol::subzero::LifetimeKind::Lease
            && s.signature.as_deref() == Some("adk")
            && s.owner == mlc_protocol::subzero::ProcOwner::Agent(AGENT.parse().unwrap())
    });
    assert!(found, "{:?}", seen.lock().unwrap());
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_passes_the_session_id() {
    let env = setup();
    let b = backend(&env);
    let session = b.start(cfg(&env.work, Some("old-adk-7"))).await.unwrap();
    let ev = collect(session.send("hi".into()).await.unwrap()).await;
    assert_eq!(ev[0], AgentEvent::SessionStarted { session_id: "old-adk-7".into() });
    assert_eq!(get(&read_env(&env.work), "MLC_ADK_SESSION").as_deref(), Some("old-adk-7"));
    session.shutdown().await.unwrap();

    // An idle stop and a new start: the same session comes back.
    let session = b.start_session(cfg(&env.work, None)).await.unwrap();
    collect(session.send("hi".into()).await.unwrap()).await;
    let sid = session.session_id().unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(session.pid().await, None);
    let session = b.start(cfg(&env.work, Some(&sid))).await.unwrap();
    let ev = collect(session.send("hi again".into()).await.unwrap()).await;
    assert_eq!(ev[0], AgentEvent::SessionStarted { session_id: sid.clone() });
    assert_eq!(get(&read_env(&env.work), "MLC_ADK_SESSION"), Some(sid));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupt_by_line() {
    let env = setup();
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    let mut s = session.send("please HANG".into()).await.unwrap();
    assert_eq!(s.next().await.unwrap().unwrap(), AgentEvent::SessionStarted { session_id: "adk-sess-1".into() });
    assert_eq!(s.next().await.unwrap().unwrap(), AgentEvent::TextDelta { text: "working".into() });
    assert!(session.is_busy());
    assert!(session.send("x".into()).await.is_err(), "one turn at a time");
    let pid = session.pid().await;
    session.interrupt().await.unwrap();
    assert_eq!(collect(s).await, vec![AgentEvent::TurnDone { error: Some("interrupted".into()) }]);
    assert!(stdin_lines(&env.work).iter().any(|l| l == &json!({"type":"interrupt"})));
    // Same process keeps working.
    let ev = collect(session.send("next".into()).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    assert_eq!(session.pid().await, pid);
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupt_escalates_to_sigint_and_the_next_turn_resumes() {
    let env = setup();
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    let mut s = session.send("NOINT please".into()).await.unwrap();
    s.next().await.unwrap().unwrap(); // SessionStarted
    assert_eq!(s.next().await.unwrap().unwrap(), AgentEvent::TextDelta { text: "stuck".into() });
    session.interrupt().await.unwrap();
    assert_eq!(collect(s).await, vec![AgentEvent::TurnDone { error: Some("interrupted".into()) }]);
    // The process died of the signal; the next turn starts it again with the session.
    let ev = collect(session.send("hello".into()).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    assert!(!ev.iter().any(|e| matches!(e, AgentEvent::SessionStarted { .. })), "same session id is not re-announced");
    assert_eq!(get(&read_env(&env.work), "MLC_ADK_SESSION").as_deref(), Some("adk-sess-1"));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_crash_ends_the_turn_with_the_last_stderr_line_and_three_stop_the_session() {
    let env = setup();
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    for _ in 0..3 {
        let ev = collect(session.send("DIE now".into()).await.unwrap()).await;
        assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: Some("The ADK runner stopped: RuntimeError: runner fell over".into()) }), "{ev:?}");
    }
    let Err(e) = session.send("once more".into()).await else { panic!("a fourth turn after three crashes") };
    assert!(e.to_string().contains("The ADK runner stopped: RuntimeError: runner fell over"), "{e}");
}

#[tokio::test]
async fn a_fatal_line_names_the_reason() {
    let env = setup();
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    let ev = collect(session.send("FATAL".into()).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: Some("The ADK runner stopped: ModuleNotFoundError: No module named 'google.adk'".into()) }));
}

#[tokio::test]
async fn a_line_that_is_not_json_ends_the_turn_and_stops_the_process() {
    let env = setup();
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    let pid: i32 = session.pid().await.unwrap() as i32;
    let ev = collect(session.send("GARBAGE".into()).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: Some("The ADK runner sent a line that is not JSON.".into()) }));
    assert!(wait_dead(pid, Duration::from_secs(3)).await, "the runner was stopped");
    // Not a crash: the next turn starts a new process.
    let ev = collect(session.send("hi".into()).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn media_goes_inline_in_the_user_line() {
    let env = setup();
    let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
    let png = MediaInput::new("image/png", "red.png", b"\x89PNG\r\n\x1a\nfake".to_vec());
    let ev = collect(session.send_with_media("What colour?".into(), vec![png.clone()]).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    let line = stdin_lines(&env.work).pop().unwrap();
    assert_eq!(line, json!({"type":"user","text":"What colour?","media":[{"mime":"image/png","data":png.data.base64()}]}));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_daemon_sandbox_wraps_the_command_and_may_replace_the_socket() {
    let env = setup();
    let got_state = Arc::new(std::sync::Mutex::new(None));
    let g2 = got_state.clone();
    let b = backend(&env).sandbox(Arc::new(move |cfg: &AgentSessionConfig, state: &Path| {
        *g2.lock().unwrap() = Some((cfg.cwd.clone(), state.to_path_buf()));
        Ok(SandboxPlan {
            prefix: vec!["/usr/bin/env".into(), "MLC_WRAPPED=yes".into()],
            daemon_socket: Some("/tmp/proxy-test.sock".into()),
            guard: Some(Box::new(42u8)),
            ..SandboxPlan::default()
        })
    }));
    let session = b.start_session(cfg(&env.work, None)).await.unwrap();
    collect(session.send("hi".into()).await.unwrap()).await;
    let e = read_env(&env.work);
    assert_eq!(get(&e, "MLC_WRAPPED").as_deref(), Some("yes"));
    assert_eq!(get(&e, "MLC_DAEMON_SOCKET").as_deref(), Some("/tmp/proxy-test.sock"));
    let (cwd, state) = got_state.lock().unwrap().clone().unwrap();
    assert_eq!(cwd, env.work);
    assert_eq!(state, env.dir.path().join("adk/agents").join(AGENT));
    session.shutdown().await.unwrap();
}

/// In the sandbox of Linux the runner has pids of its own, and the first program of the group is not the runner: an
/// interrupt by signal must still reach it and nothing else, and a stop must end what it started.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn in_the_sandbox_of_linux_an_interrupt_and_a_stop_reach_the_runner() {
    if let Err(e) = mlc_jail::ready() {
        panic!("{e}");
    }
    let env = setup();
    let bin = env.bin.clone();
    let b = backend(&env).sandbox(Arc::new(move |cfg: &AgentSessionConfig, state: &Path| {
        let jail = mlc_jail::Jail { cwd: cfg.cwd.clone(), write: vec![cfg.cwd.clone(), state.into()], read: vec![bin.clone()], ..Default::default() };
        Ok(SandboxPlan { jail: Some(jail), ..SandboxPlan::default() })
    }));
    let session = b.start_session(cfg(&env.work, None)).await.unwrap();
    let mut s = session.send("NOINT please".into()).await.unwrap();
    s.next().await.unwrap().unwrap(); // SessionStarted
    assert_eq!(s.next().await.unwrap().unwrap(), AgentEvent::TextDelta { text: "stuck".into() });
    let first = session.pid().await.unwrap() as i32;
    session.interrupt().await.unwrap();
    assert_eq!(collect(s).await, vec![AgentEvent::TurnDone { error: Some("interrupted".into()) }]);
    assert!(wait_dead(first, Duration::from_secs(5)).await);
    let ev = collect(session.send("SPAWNBG".into()).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    assert_eq!(get(&read_env(&env.work), "TMPDIR").as_deref(), Some("/tmp"));
    // SAFETY: only asks, about the group this test started.
    let there = |group: i32| unsafe { libc::kill(-group, 0) } == 0;
    let group = session.pid().await.unwrap() as i32;
    assert!(there(group) && group != first);
    session.shutdown().await.unwrap();
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while there(group) {
        assert!(tokio::time::Instant::now() < end, "something of the runner survived");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn a_signed_out_google_side_or_a_missing_runtime_refuses_the_start() {
    let env = setup();
    let b = AdkBackend::new(AdkPaths::from_data_dir(env.dir.path()), || Err(mlc_llm::LlmError::Unauthorized("Signed out of Google.".into())))
        .python(&env.bin);
    let Err(e) = b.start(cfg(&env.work, None)).await else { panic!("started while signed out") };
    assert!(e.to_string().contains("Signed out of Google."), "{e}");
    let b = AdkBackend::with_google_env(AdkPaths::from_data_dir(env.dir.path()), google());
    assert!(!b.is_installed());
    let Err(e) = b.start(cfg(&env.work, None)).await else { panic!("started without a venv") };
    assert!(e.to_string().contains("mlc adk install"), "{e}");
    let b = backend(&env);
    assert!(b.start(cfg(&env.work.join("missing"), None)).await.is_err());
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

async fn wait_dead(pid: i32, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    !pid_alive(pid)
}

struct KillOnDrop(i32);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if pid_alive(self.0) {
            // SAFETY: the `sleep` this test's fake runner started moments ago.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }
}

#[tokio::test]
async fn shutdown_and_drop_end_the_whole_group() {
    for drop_it in [false, true] {
        let env = setup();
        let session = backend(&env).start_session(cfg(&env.work, None)).await.unwrap();
        let ev = collect(session.send("SPAWNBG".into()).await.unwrap()).await;
        assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
        let bg = KillOnDrop(std::fs::read_to_string(env.work.join("bg.pid")).unwrap().trim().parse().unwrap());
        assert!(pid_alive(bg.0));
        if drop_it {
            drop(session);
        } else {
            tokio::time::timeout(Duration::from_secs(10), session.shutdown()).await.expect("bounded").unwrap();
        }
        assert!(wait_dead(bg.0, Duration::from_secs(5)).await, "grandchild survived (drop: {drop_it})");
    }
}

#[tokio::test]
async fn a_rate_limited_turn_waits_and_continues_by_itself() {
    let env = setup();
    let session = backend(&env).rate_waits(vec![Duration::from_millis(50)]).start_session(cfg(&env.work, None)).await.unwrap();
    let ev = collect(session.send("QUOTA".into()).await.unwrap()).await;
    let text: String = ev.iter().filter_map(|e| if let AgentEvent::TextDelta { text } = e { Some(text.as_str()) } else { None }).collect();
    assert!(text.contains("continuing in 1 s by itself"), "{ev:?}");
    assert!(text.contains("resumed"), "{ev:?}");
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    assert!(stdin_lines(&env.work).iter().any(|l| l.to_string().contains("rate-limited the last step")));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_interrupt_while_waiting_out_a_rate_limit_ends_the_turn_at_once() {
    let env = setup();
    let session = backend(&env).rate_waits(vec![Duration::from_secs(30)]).start_session(cfg(&env.work, None)).await.unwrap();
    let mut s = session.send("QUOTA".into()).await.unwrap();
    loop {
        match s.next().await.unwrap().unwrap() {
            AgentEvent::TextDelta { text } if text.contains("continuing in") => break,
            _ => {}
        }
    }
    let t0 = std::time::Instant::now();
    session.interrupt().await.unwrap();
    assert_eq!(collect(s).await, vec![AgentEvent::TurnDone { error: Some("interrupted".into()) }]);
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(!session.is_busy());
    session.shutdown().await.unwrap();
}
