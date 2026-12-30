//! What the backend logs never holds a Claude session id or what the model wrote (docs/specs/usage.md §2).
//!
//! One test in its own binary: it installs a global subscriber that keeps every event, at every level.

use futures::StreamExt;
use mlc_claude_code::ClaudeCodeBackend;
use mlc_llm::{AgentBackend, AgentEvent, AgentSessionConfig, LlmResult};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

/// The resumed session: it must reach `--resume` and nothing else.
const SECRET_SID: &str = "5e55c0de-7f3a-4b1e-9c2d-00000000beef";

const FAKE: &str = r#"#!/bin/sh
SID=fresh-session-id-0001
prev=""
for a in "$@"; do
  if [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "$@" > args.txt
echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\",\"tools\":[],\"apiKeySource\":\"none\"}"
while IFS= read -r line; do
  case "$line" in
    *GONE*)
      echo "No conversation found with session ID: $SID" >&2
      exit 1
      ;;
    *)
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"in the turn"}},"parent_tool_use_id":null}'
      echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"in the turn\",\"session_id\":\"$SID\"}"
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"PRIVATE WORDS after the turn"}},"parent_tool_use_id":null}'
      ;;
  esac
done
"#;

/// Keeps every event as "LEVEL target message field=value …".
struct Capture(Arc<Mutex<Vec<String>>>);

struct Line(String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, " {value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
}

impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool { true }
    fn new_span(&self, _: &Attributes<'_>) -> Id { Id::from_u64(1) }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        let mut line = Line(format!("{} {}", meta.level(), meta.target()));
        event.record(&mut line);
        self.0.lock().unwrap().push(line.0);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

fn logs() -> Arc<Mutex<Vec<String>>> {
    static LOGS: std::sync::OnceLock<Arc<Mutex<Vec<String>>>> = std::sync::OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::set_global_default(Capture(logs.clone())).expect("the only subscriber of this test binary");
        logs
    })
    .clone()
}

fn cfg(work: &Path, resume: &str) -> AgentSessionConfig {
    AgentSessionConfig {
        model: "sonnet".into(),
        cwd: work.to_path_buf(),
        system_prompt_append: String::new(),
        resume_session: Some(resume.into()),
        agent_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        daemon_socket: PathBuf::from("/tmp/mlcd-test.sock"),
        mlc_binary: PathBuf::from("/usr/local/bin/mlc"),
        reasoning_effort: None,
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

/// Waits until a kept log line contains `needle`.
async fn logged(logs: &Mutex<Vec<String>>, needle: &str) {
    for _ in 0..400 {
        if logs.lock().unwrap().iter().any(|l| l.contains(needle)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never logged {needle:?}: {:#?}", logs.lock().unwrap());
}

#[tokio::test]
async fn no_log_line_carries_a_session_id_or_the_model_s_words() {
    let logs = logs();
    let home = tempfile::tempdir().unwrap();
    // SAFETY: set once, before the session starts; this binary has no other test.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("claude");
    std::fs::write(&bin, FAKE).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let backend = ClaudeCodeBackend::with_binary(&bin).sandbox(false);
    let session = backend.start(cfg(&work, SECRET_SID)).await.unwrap();
    // The CLI says which session it resumed before any turn: that line is logged by its kind alone.
    logged(&logs, "event outside of a turn: session started").await;
    let args = std::fs::read_to_string(work.join("args.txt")).unwrap();
    assert!(args.lines().any(|a| a == SECRET_SID), "the id still reaches --resume: {args}");

    let ev = collect(session.send("hello".into()).await.unwrap()).await;
    assert_eq!(ev.first(), Some(&AgentEvent::SessionStarted { session_id: SECRET_SID.into() }), "the agent still learns it");
    assert_eq!(ev.last(), Some(&AgentEvent::TurnDone { error: None }));
    // Text after the result has no turn to go to.
    logged(&logs, "event outside of a turn: text").await;

    // A resume the CLI cannot find: its message names the session on stderr.
    let ev = collect(session.send("GONE".into()).await.unwrap()).await;
    let Some(AgentEvent::TurnDone { error: Some(err) }) = ev.last() else { panic!("{ev:?}") };
    assert!(err.contains("No conversation found with session ID: <session>"), "{err}");
    assert!(!err.contains(SECRET_SID), "the failure shown to the owner names no session: {err}");
    logged(&logs, "claude exited").await;

    // The next turn starts claude again, resuming the same session.
    let _ = collect(session.send("again".into()).await.unwrap()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), session.shutdown()).await;

    let logs = logs.lock().unwrap().clone();
    let starts: Vec<&String> = logs.iter().filter(|l| l.contains("starting claude")).collect();
    assert_eq!(starts.len(), 2, "{logs:#?}");
    assert!(starts.iter().all(|l| l.contains("resumed=true")), "{starts:#?}");
    assert!(logs.iter().any(|l| l.contains("claude stderr: No conversation found with session ID: <session>")), "{logs:#?}");
    for line in &logs {
        assert!(!line.contains(SECRET_SID), "a session id was logged: {line}");
        assert!(!line.contains("fresh-session-id"), "a session id was logged: {line}");
        assert!(!line.contains("PRIVATE WORDS"), "the model's words were logged: {line}");
    }
}
