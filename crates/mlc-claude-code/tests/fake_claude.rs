//! ClaudeCodeBackend against a fake `claude` shell script emitting canned stream-json.

mod common;

use futures::StreamExt;
use mlc_claude_code::{claude_args, ClaudeCodeBackend, ClaudeSession};
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, LlmResult, MediaData, MediaInput, Usage};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

const FAKE: &str = r#"#!/bin/sh
printf '%s\n' "$@" > args.txt
SID=sess-123
prev=""
for a in "$@"; do
  if [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\",\"tools\":[],\"apiKeySource\":\"${FAKE_KEY_SOURCE:-none}\"}"
if [ -f meter-at-start.json ]; then cat meter-at-start.json; fi
noint=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> stdin.txt
  case "$line" in
    *'"control_request"'*)
      if [ "$noint" = 1 ]; then continue; fi
      rid=$(printf '%s' "$line" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
      echo "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$rid\"}}"
      echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["aborted"]}'
      ;;
    *NOINT*)
      noint=1
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"stuck"}},"parent_tool_use_id":null}'
      ;;
    *HANG*)
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"working"}},"parent_tool_use_id":null}'
      ;;
    *DIE*)
      echo "fatal oops" >&2
      exit 3
      ;;
    *METER*)
      echo '{"type":"assistant","message":{"id":"m3","content":[{"type":"text","text":"metered"}]},"parent_tool_use_id":null}'
      echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":4102444800,"rateLimitType":"five_hour","overageStatus":"rejected","isUsingOverage":false,"unifiedWindows":{"five_hour":{"utilization":0.22,"resetsAt":4102444800,"status":"allowed"},"seven_day":{"utilization":0.03,"resetsAt":4102963200,"status":"allowed"}},"usageScopes":{"others":{"scope-0000cccc":{"utilization":0.1,"resets_at":4102444800,"at_limit":false}}}},"session_id":"'"$SID"'","uuid":"00000000-0000-4000-8000-00000000bbbb"}'
      echo '{"type":"result","subtype":"success","is_error":false,"result":"metered","session_id":"'"$SID"'","uuid":"00000000-0000-4000-8000-00000000bbbb","credential_expires_at":"2099-01-01T00:00:00.000Z","total_cost_usd":0.0413,"model_usage_since_last_result":{"claude-opus-5-5":{"inputTokens":3,"outputTokens":5,"cacheReadInputTokens":4,"cacheCreationInputTokens":0,"costUSD":0.0413,"costBasis":"list"}},"usage":{"input_tokens":3,"cache_read_input_tokens":4,"output_tokens":5}}'
      echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":4102444800,"rateLimitType":"five_hour","unifiedWindows":{"five_hour":{"utilization":0.3,"resetsAt":4102444800,"status":"allowed"}}},"session_id":"'"$SID"'","uuid":"00000000-0000-4000-8000-00000000dddd"}'
      ;;
    *LIMIT*)
      echo '{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":4102444800,"rateLimitType":"seven_day","unifiedWindows":{"five_hour":{"utilization":0.3,"resetsAt":4101000000,"status":"allowed"},"seven_day":{"utilization":1.0,"resetsAt":4102444800,"status":"rejected"}}},"session_id":"'"$SID"'"}'
      echo '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"Weekly limit reached"}'
      ;;
    *REFUSED*)
      echo '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"Weekly limit reached"}'
      ;;
    *SPAWNBG*)
      printf '%s\n' "$MLC_SZ" "$MLC_SZ_LIFETIME" > sz.txt
      sh -c 'sleep 60' >/dev/null 2>&1 </dev/null &
      echo $! > bg.pid.tmp; mv bg.pid.tmp bg.pid
      echo '{"type":"result","subtype":"success","is_error":false,"result":"spawned"}'
      ;;
    *)
      echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}},"parent_tool_use_id":null}'
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}},"parent_tool_use_id":null}'
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hi "}},"parent_tool_use_id":null}'
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"there"}},"parent_tool_use_id":null}'
      echo '{"type":"assistant","message":{"id":"m1","content":[{"type":"thinking","thinking":"plan"},{"type":"text","text":"Hi there"},{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"ls"}}]},"parent_tool_use_id":null}'
      echo '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"file.txt","is_error":false}]},"parent_tool_use_id":null}'
      echo 'garbage line that is not json'
      echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Hi there\",\"session_id\":\"$SID\",\"usage\":{\"input_tokens\":3,\"cache_read_input_tokens\":4,\"output_tokens\":5}}"
      ;;
  esac
done
"#;

struct Env {
    _dir: tempfile::TempDir,
    bin: PathBuf,
    work: PathBuf,
}

fn setup() -> Env {
    // Sandboxed sessions compute the default socket / auth paths: keep them in a temp dir.
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let h = tempfile::tempdir().unwrap();
        // SAFETY: set once, before any session starts.
        unsafe { std::env::set_var("MLC_HOME", h.path()) };
        h
    });
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("claude");
    std::fs::write(&bin, FAKE).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    Env { _dir: dir, bin, work }
}

fn cfg(work: &Path, resume: Option<&str>) -> AgentSessionConfig {
    AgentSessionConfig {
        model: "sonnet".into(),
        cwd: work.to_path_buf(),
        system_prompt_append: "You are agent X.".into(),
        resume_session: resume.map(str::to_string),
        agent_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        daemon_socket: PathBuf::from("/tmp/mlcd-test.sock"),
        mlc_binary: PathBuf::from("/usr/local/bin/mlc"),
        reasoning_effort: Some("high".into()),
        env: vec![],
        extra_write_paths: vec![],
        disallowed_tools: vec![],
        tuning: Default::default(),
        extra_read_dirs: vec![],
        project_dirs: vec![],
    }
}

async fn collect(s: futures::stream::BoxStream<'static, LlmResult<AgentEvent>>) -> Vec<AgentEvent> {
    tokio::time::timeout(Duration::from_secs(10), s.map(|e| e.unwrap()).collect::<Vec<_>>())
        .await
        .expect("turn timed out")
}

fn args(work: &Path) -> Vec<String> {
    std::fs::read_to_string(work.join("args.txt")).unwrap().lines().map(str::to_string).collect()
}

fn arg_after(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1).cloned())
}

#[tokio::test]
async fn full_turns_and_flags() {
    let env = setup();
    // Unconfined (but for Linux, where nothing is), so the MCP config points straight at the daemon socket.
    let backend = ClaudeCodeBackend::with_binary(&env.bin).sandbox(false);
    assert!(!backend.models().await.unwrap().is_empty());
    let session = backend.start(cfg(&env.work, None)).await.unwrap();

    let ev = collect(session.send("hello there".into()).await.unwrap()).await;
    assert_eq!(ev, vec![
        AgentEvent::SessionStarted { session_id: "sess-123".into() },
        AgentEvent::ReasoningDelta { text: "plan".into() },
        AgentEvent::TextDelta { text: "Hi ".into() },
        AgentEvent::TextDelta { text: "there".into() },
        AgentEvent::ToolCall { call_id: "tu1".into(), name: "Bash".into(), input: json!({"command":"ls"}) },
        AgentEvent::ToolResult { call_id: "tu1".into(), output: "file.txt".into(), is_error: false },
        AgentEvent::Usage(Usage { input_tokens: 7, output_tokens: 5, cached_tokens: 4 }),
        AgentEvent::TurnDone { error: None },
    ]);

    // Second turn on the same process: no repeated SessionStarted.
    let ev = collect(session.send("again".into()).await.unwrap()).await;
    assert_eq!(ev.first(), Some(&AgentEvent::ReasoningDelta { text: "plan".into() }));
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));

    let a = args(&env.work);
    assert_eq!(a[0], "-p");
    assert_eq!(arg_after(&a, "--input-format").as_deref(), Some("stream-json"));
    assert_eq!(arg_after(&a, "--output-format").as_deref(), Some("stream-json"));
    assert!(a.contains(&"--verbose".to_string()));
    assert!(a.contains(&"--include-partial-messages".to_string()));
    assert_eq!(arg_after(&a, "--model").as_deref(), Some("sonnet"));
    assert_eq!(arg_after(&a, "--append-system-prompt").as_deref(), Some("You are agent X."));
    assert_eq!(arg_after(&a, "--effort").as_deref(), Some("high"));
    assert_eq!(arg_after(&a, "--permission-prompt-tool").as_deref(), Some("mcp__malachite__authorize"));
    assert!(!a.iter().any(|x| x.contains("dangerously")));
    // Workspace settings / .mcp.json are ignored, hooks are off.
    assert_eq!(arg_after(&a, "--setting-sources").as_deref(), Some("user"));
    assert!(a.contains(&"--strict-mcp-config".to_string()));
    assert_eq!(arg_after(&a, "--permission-mode").as_deref(), Some("default"));
    let settings: serde_json::Value = serde_json::from_str(&arg_after(&a, "--settings").unwrap()).unwrap();
    assert_eq!(settings["disableAllHooks"], true);
    assert_eq!(settings["permissions"]["disableBypassPermissionsMode"], "disable");
    assert!(!a.contains(&"--resume".to_string()));
    assert!(!a.contains(&"--disallowedTools".to_string()), "no tool is taken away by default");
    let mcp: serde_json::Value = serde_json::from_str(&arg_after(&a, "--mcp-config").unwrap()).unwrap();
    assert_eq!(mcp["mcpServers"]["malachite"]["command"], "/usr/local/bin/mlc");
    let socket = if cfg!(target_os = "linux") { "/run/malachite/bridge/b.sock" } else { "/tmp/mlcd-test.sock" };
    assert_eq!(mcp["mcpServers"]["malachite"]["args"], json!(["mcp", "--agent", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--socket", socket]));

    let stdin = std::fs::read_to_string(env.work.join("stdin.txt")).unwrap();
    let first: serde_json::Value = serde_json::from_str(stdin.lines().next().unwrap()).unwrap();
    assert_eq!(first["type"], "user");
    assert_eq!(first["message"]["role"], "user");
    assert_eq!(first["message"]["content"][0], json!({"type":"text","text":"hello there"}));

    session.shutdown().await.unwrap();
    assert!(session.send("after shutdown".into()).await.is_err());
}

#[tokio::test]
async fn interrupt_via_control_request() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(&env.bin);
    let session = backend.start_session(cfg(&env.work, None)).await.unwrap();
    let mut s = session.send("please HANG".into()).await.unwrap();
    assert_eq!(s.next().await.unwrap().unwrap(), AgentEvent::SessionStarted { session_id: "sess-123".into() });
    assert_eq!(s.next().await.unwrap().unwrap(), AgentEvent::TextDelta { text: "working".into() });
    assert!(session.is_busy());
    // A second turn while one is running is refused.
    assert!(session.send("x".into()).await.is_err());
    session.interrupt().await.unwrap();
    let rest = collect(s).await;
    assert_eq!(rest, vec![AgentEvent::TurnDone { error: Some("interrupted".into()) }]);
    let stdin = std::fs::read_to_string(env.work.join("stdin.txt")).unwrap();
    assert!(stdin.lines().any(|l| l.contains(r#""subtype":"interrupt""#)));
    // Same process keeps working.
    let pid = session.pid().await;
    let ev = collect(session.send("next".into()).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    assert_eq!(session.pid().await, pid);
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupt_escalates_to_sigint_and_resumes() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(&env.bin).interrupt_grace(Duration::from_millis(200));
    let session = backend.start_session(cfg(&env.work, None)).await.unwrap();
    let mut s = session.send("NOINT please".into()).await.unwrap();
    s.next().await.unwrap().unwrap(); // SessionStarted
    assert_eq!(s.next().await.unwrap().unwrap(), AgentEvent::TextDelta { text: "stuck".into() });
    session.interrupt().await.unwrap();
    let rest = collect(s).await;
    assert_eq!(rest, vec![AgentEvent::TurnDone { error: Some("interrupted".into()) }]);
    assert_eq!(session.session_id().as_deref(), Some("sess-123"));

    // The process died; the next turn respawns it with --resume.
    let ev = collect(session.send("hello".into()).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    assert!(!ev.iter().any(|e| matches!(e, AgentEvent::SessionStarted { .. })), "same session id is not re-announced");
    assert_eq!(arg_after(&args(&env.work), "--resume").as_deref(), Some("sess-123"));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn process_death_reports_error_with_stderr() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(&env.bin);
    let session = backend.start_session(cfg(&env.work, None)).await.unwrap();
    let ev = collect(session.send("DIE now".into()).await.unwrap()).await;
    let Some(AgentEvent::TurnDone { error: Some(err) }) = ev.last() else { panic!("{ev:?}") };
    assert!(err.contains("claude exited"), "{err}");
    assert!(err.contains("fatal oops"), "{err}");
    assert_eq!(session.pid().await, None);
}

#[tokio::test]
async fn resume_from_config() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(&env.bin);
    let session = backend.start(cfg(&env.work, Some("old-session-1"))).await.unwrap();
    let ev = collect(session.send("hi".into()).await.unwrap()).await;
    assert_eq!(ev[0], AgentEvent::SessionStarted { session_id: "old-session-1".into() });
    assert_eq!(arg_after(&args(&env.work), "--resume").as_deref(), Some("old-session-1"));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_binary_and_workdir() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(env.work.join("nope"));
    assert!(backend.start(cfg(&env.work, None)).await.is_err());
    let backend = ClaudeCodeBackend::with_binary(&env.bin);
    assert!(backend.start(cfg(&env.work.join("missing"), None)).await.is_err());
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Kills the test's own background grandchild if an assertion failed before the backend did.
struct KillOnDrop(i32);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if pid_alive(self.0) {
            // SAFETY: the pid is the `sleep` this test's fake claude started moments ago.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }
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

/// The sandbox of Linux has its own numbers for its processes: the one here that has the number `inside` there.
#[cfg(target_os = "linux")]
fn seen_from_here(session: &ClaudeSession, inside: i32) -> i32 {
    // The first number is of this namespace, the last of the innermost one.
    let numbers = |pid: i32| -> Vec<i32> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        status.lines().find_map(|l| l.strip_prefix("NSpid:")).unwrap_or("").split_whitespace().filter_map(|n| n.parse().ok()).collect()
    };
    // The group of the session is that of its first process.
    let group = futures::executor::block_on(session.pid()).unwrap() as i32;
    let all = std::fs::read_dir("/proc").unwrap().flatten().filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok());
    // SAFETY: only asks.
    all.filter(|p| unsafe { libc::getpgid(*p) } == group).find(|p| numbers(*p).len() > 1 && numbers(*p).last() == Some(&inside)).expect("the grandchild")
}

#[cfg(not(target_os = "linux"))]
fn seen_from_here(_: &ClaudeSession, pid: i32) -> i32 { pid }

async fn spawn_bg(session: &ClaudeSession, work: &Path) -> KillOnDrop {
    let ev = collect(session.send("SPAWNBG".into()).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }), "{ev:?}");
    let pid: i32 = std::fs::read_to_string(work.join("bg.pid")).unwrap().trim().parse().unwrap();
    let pid = seen_from_here(session, pid);
    let guard = KillOnDrop(pid);
    assert!(pid_alive(pid), "background grandchild runs");
    guard
}

/// Stopping a session ends claude's whole process group: a grandchild the
/// CLI started in the background does not outlive it. The tree is tagged.
#[tokio::test]
async fn shutdown_kills_background_grandchildren() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(&env.bin).sandbox(false).interrupt_grace(Duration::from_millis(500));
    let session = backend.start_session(cfg(&env.work, None)).await.unwrap();
    let bg = spawn_bg(&session, &env.work).await;
    let sz = std::fs::read_to_string(env.work.join("sz.txt")).unwrap();
    let mut lines = sz.lines();
    let (_, owner) = mlc_protocol::subzero::parse_tag_value(lines.next().unwrap()).expect("MLC_SZ set");
    assert_eq!(owner, mlc_protocol::subzero::ProcOwner::Agent("01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()));
    assert_eq!(lines.next(), Some("lease"));

    tokio::time::timeout(Duration::from_secs(10), session.shutdown()).await.expect("shutdown is bounded").unwrap();
    assert!(wait_dead(bg.0, Duration::from_secs(2)).await, "grandchild {} survived shutdown", bg.0);
}

/// Dropping a session (no explicit shutdown) also ends the group.
#[tokio::test]
async fn drop_kills_background_grandchildren() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(&env.bin).sandbox(false).interrupt_grace(Duration::from_millis(500));
    let session = backend.start_session(cfg(&env.work, None)).await.unwrap();
    let bg = spawn_bg(&session, &env.work).await;
    drop(session);
    assert!(wait_dead(bg.0, Duration::from_secs(5)).await, "grandchild {} survived drop", bg.0);
}

/// A shut-down session's id survives: a new session resumes it.
#[tokio::test]
async fn restart_after_shutdown_resumes() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(&env.bin).sandbox(false);
    let session = backend.start_session(cfg(&env.work, None)).await.unwrap();
    collect(session.send("hi".into()).await.unwrap()).await;
    let sid = session.session_id().unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(session.pid().await, None);
    let session = backend.start(cfg(&env.work, Some(&sid))).await.unwrap();
    collect(session.send("hi again".into()).await.unwrap()).await;
    assert_eq!(arg_after(&args(&env.work), "--resume").as_deref(), Some(sid.as_str()));
    session.shutdown().await.unwrap();
}

/// An image reaches `claude` inside the user line as a base64 image block; a PDF is only named (Read opens it from
/// its path). The inbox is passed with `--add-dir`.
#[tokio::test]
async fn a_message_with_an_image_reaches_stdin_as_an_image_block() {
    let env = setup();
    let inbox = env.work.parent().unwrap().join("inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    let backend = ClaudeCodeBackend::with_binary(&env.bin).sandbox(false);
    let mut c = cfg(&env.work, None);
    c.extra_read_dirs = vec![inbox.clone()];
    let session = backend.start(c).await.unwrap();

    let png = common::solid_png(2, 2, [255, 0, 0]);
    let data = MediaData::from(png.clone()).base64();
    // The fake reacts to words in a line: the image must not carry one by chance.
    assert!(["HANG", "DIE", "NOINT", "SPAWNBG", "control_request"].iter().all(|w| !data.contains(w)));
    let media = vec![
        MediaInput::new("image/png", "red.png", png),
        MediaInput::new("application/pdf", "spec.pdf", b"%PDF-1.7\n".to_vec()),
    ];
    let ev = collect(session.send_with_media("What colour is it?".into(), media).await.unwrap()).await;
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }), "{ev:?}");

    let stdin = std::fs::read_to_string(env.work.join("stdin.txt")).unwrap();
    let line: serde_json::Value = serde_json::from_str(stdin.lines().last().unwrap()).unwrap();
    assert_eq!(line["type"], "user");
    let content = line["message"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 3, "{content:?}");
    assert_eq!(content[0], json!({"type":"text","text":"What colour is it?"}));
    assert_eq!(content[1], json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":data}}));
    let note = content[2]["text"].as_str().unwrap();
    assert!(note.starts_with("[Not attached: spec.pdf (not an image)."), "{note}");

    // Without media the line is the plain text one.
    collect(session.send_with_media("plain".into(), vec![]).await.unwrap()).await;
    let stdin = std::fs::read_to_string(env.work.join("stdin.txt")).unwrap();
    let line: serde_json::Value = serde_json::from_str(stdin.lines().last().unwrap()).unwrap();
    assert_eq!(line["message"]["content"], json!([{"type":"text","text":"plain"}]));

    let a = args(&env.work);
    assert_eq!(arg_after(&a, "--add-dir").as_deref(), inbox.to_str());
    assert!(!a.iter().any(|x| x.contains("dangerously")));
    session.shutdown().await.unwrap();
}

#[test]
fn disallowed_tools_are_passed_on() {
    let mut c = cfg(Path::new("/tmp/w"), None);
    c.disallowed_tools = vec!["Bash".into(), "Edit".into(), "Task".into()];
    let a = claude_args(&c, None, &[]);
    assert_eq!(arg_after(&a, "--disallowedTools").as_deref(), Some("Bash,Edit,Task"));
}

// ── usage meters (docs/specs/usage.md §2) ──

const FAR_RESET_MS: u64 = 4_102_444_800_000;

fn five_hour(fraction: f64) -> mlc_protocol::usage::UsageWindow {
    use mlc_protocol::usage::{pct_from_fraction, LimitStatus, UsageWindow};
    UsageWindow {
        used_pct: pct_from_fraction(fraction),
        resets_at_ms: Some(FAR_RESET_MS),
        window_minutes: Some(300),
        binding: true,
        ..UsageWindow::new("five_hour", LimitStatus::Allowed)
    }
}

fn meters(ev: &[AgentEvent]) -> Vec<mlc_protocol::usage::UsageMeter> {
    ev.iter().filter_map(|e| if let AgentEvent::Meter(m) = e { Some(m.clone()) } else { None }).collect()
}

/// Nothing but `SessionStarted` names the session; no event carries the event uuids or the credential time.
fn assert_no_ids(ev: &[AgentEvent]) {
    for e in ev.iter().filter(|e| !matches!(e, AgentEvent::SessionStarted { .. })) {
        let text = serde_json::to_string(e).unwrap();
        for id in ["sess-123", "00000000-0000-4000-8000-00000000bbbb", "00000000-0000-4000-8000-00000000dddd", "scope-0000cccc", "2099-01-01"] {
            assert!(!text.contains(id), "{id} in {text}");
        }
    }
}

/// A meter sent before the first turn opens that turn, one inside a turn comes in order before `TurnDone`, and one
/// sent after a `result` opens the next turn. On an API key the turn's dollars come too.
#[tokio::test]
async fn usage_meters_reach_the_session_inside_before_and_between_turns() {
    use mlc_protocol::usage::{CostSource, LimitStatus, UsageMeter, UsageWindow};
    let env = setup();
    std::fs::write(
        env.work.join("meter-at-start.json"),
        concat!(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":4102444800,"rateLimitType":"five_hour","#,
            r#""unifiedWindows":{"five_hour":{"utilization":0.1,"resetsAt":4102444800,"status":"allowed"}}},"session_id":"sess-123","#,
            r#""uuid":"00000000-0000-4000-8000-00000000dddd"}"#,
            "\n"
        ),
    )
    .unwrap();
    let backend = ClaudeCodeBackend::with_binary(&env.bin).sandbox(false);
    let mut c = cfg(&env.work, None);
    c.env = vec![("FAKE_KEY_SOURCE".into(), "ANTHROPIC_API_KEY".into())];
    let session = backend.start(c).await.unwrap();
    // The process starts with the session: its first meter comes while no turn is running.
    tokio::time::sleep(Duration::from_millis(400)).await;

    let ev = collect(session.send("METER please".into()).await.unwrap()).await;
    let week = UsageWindow {
        used_pct: mlc_protocol::usage::pct_from_fraction(0.03),
        resets_at_ms: Some(4_102_963_200_000),
        window_minutes: Some(10_080),
        ..UsageWindow::new("seven_day", LimitStatus::Allowed)
    };
    assert_eq!(ev, vec![
        AgentEvent::SessionStarted { session_id: "sess-123".into() },
        AgentEvent::Meter(UsageMeter::Windows { windows: vec![five_hour(0.1)] }),
        AgentEvent::TextDelta { text: "metered".into() },
        AgentEvent::Meter(UsageMeter::Windows { windows: vec![five_hour(0.22), week] }),
        AgentEvent::Usage(Usage { input_tokens: 7, output_tokens: 5, cached_tokens: 4 }),
        AgentEvent::Meter(UsageMeter::Metered {
            input_tokens: 7,
            output_tokens: 5,
            cached_tokens: 4,
            spent_micro_usd: Some(41_300),
            cost_source: CostSource::Provider,
            credits_left_micro_usd: None,
            credit_limit_micro_usd: None,
        }),
        AgentEvent::TurnDone { error: None },
    ]);
    assert_no_ids(&ev);

    // The fake sent one more meter after its result: it opens the next turn.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let ev = collect(session.send("again".into()).await.unwrap()).await;
    assert_eq!(ev.first(), Some(&AgentEvent::Meter(UsageMeter::Windows { windows: vec![five_hour(0.3)] })), "{ev:?}");
    assert_eq!(meters(&ev).len(), 1, "{ev:?}");
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    assert_no_ids(&ev);

    // Malachite's caps stop spending between turns; the CLI's own budget flag is never passed.
    let a = args(&env.work);
    assert!(!a.iter().any(|x| x.contains("max-budget")), "{a:?}");
    session.shutdown().await.unwrap();
}

/// On a subscription login the turn's windows come, its list-price dollars do not.
#[tokio::test]
async fn a_subscription_turn_reports_windows_and_no_dollars() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(&env.bin).sandbox(false);
    let session = backend.start(cfg(&env.work, None)).await.unwrap();
    let ev = collect(session.send("METER please".into()).await.unwrap()).await;
    let ms = meters(&ev);
    assert_eq!(ms.len(), 1, "{ev:?}");
    assert_eq!(ms[0].binding_window(), Some(&five_hour(0.22)));
    assert!(!ev.iter().any(|e| matches!(e, AgentEvent::Meter(mlc_protocol::usage::UsageMeter::Metered { .. }))));
    session.shutdown().await.unwrap();
}

/// A turn refused at the limit carries the rejected windows before its failed `TurnDone`, and so does the next
/// refused turn although the CLI does not send the unchanged windows again.
#[tokio::test]
async fn a_turn_refused_at_the_limit_carries_the_rejected_windows_before_turn_done() {
    let env = setup();
    let backend = ClaudeCodeBackend::with_binary(&env.bin).sandbox(false);
    let session = backend.start(cfg(&env.work, None)).await.unwrap();
    for word in ["LIMIT", "REFUSED"] {
        let ev = collect(session.send(format!("{word} now")).await.unwrap()).await;
        let n = ev.len();
        assert!(n >= 2, "{word}: {ev:?}");
        let AgentEvent::Meter(m) = &ev[n - 2] else { panic!("{word}: no meter before TurnDone: {ev:?}") };
        assert!(m.is_rejected(), "{word}: {m:?}");
        assert_eq!(m.rejected_until_ms(), Some(FAR_RESET_MS));
        assert_eq!(m.binding_window().map(|w| w.label.as_str()), Some("weekly"));
        assert_eq!(ev[n - 1], AgentEvent::TurnDone { error: Some("Weekly limit reached".into()) });
        assert_eq!(meters(&ev).len(), 1, "{word}: {ev:?}");
    }
    session.shutdown().await.unwrap();
}
