//! One live check against the real `claude` CLI and the owner's own login (never in CI): an image sent as a
//! stream-json image block reaches the model, and `--add-dir` is accepted. Opt in from a terminal:
//!
//! ```sh
//! MLC_LIVE_CLAUDE=1 cargo test -p mlc-claude-code --test live_claude -- --ignored --nocapture
//! ```
//!
//! It runs `haiku` in a temp workdir under a temp `MLC_HOME`, sandboxed like an agent and never with
//! skip-permissions; a stand-in for `mlc mcp` refuses every tool use. It prints only whether the image was taken and
//! the answer (never the session id or the usage).

mod common;

use futures::StreamExt;
use mlc_claude_code::{locate_claude, ClaudeCodeBackend};
use mlc_llm::{AgentBackend, AgentEvent, AgentSessionConfig, MediaInput};
use std::time::Duration;

/// Stands in for `mlc mcp`: serves only the permission tool, which refuses every tool use.
const MCP: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"method":"initialize"'*)
      v=$(printf '%s' "$line" | sed -n 's/.*"protocolVersion":"\([^"]*\)".*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"malachite","version":"0"}}}\n' "$id" "${v:-2025-06-18}" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"authorize","description":"Permission prompt","inputSchema":{"type":"object","properties":{"tool_name":{"type":"string"},"input":{"type":"object"}},"required":["tool_name","input"]}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"{\\"behavior\\":\\"deny\\",\\"message\\":\\"No tools in this check.\\"}"}]}}\n' "$id" ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"method not found"}}\n' "$id" ;;
  esac
done
"#;

#[tokio::test]
#[ignore = "talks to Anthropic through the owner's claude login: MLC_LIVE_CLAUDE=1 and --ignored"]
async fn an_image_block_reaches_the_model() {
    if std::env::var("MLC_LIVE_CLAUDE").as_deref() != Ok("1") {
        eprintln!("skipped: set MLC_LIVE_CLAUDE=1 to run the live check");
        return;
    }
    let Some(claude) = locate_claude() else {
        eprintln!("skipped: no claude CLI found");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    // SAFETY: set before any session starts; this test binary runs nothing else at the same time.
    unsafe {
        std::env::set_var("MLC_HOME", home.path());
        // Run like an agent of the daemon, not as a child of the Claude Code session this may be started from.
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy().to_string();
            if k == "CLAUDECODE" || k.starts_with("CLAUDE_") {
                std::env::remove_var(&k);
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let inbox = dir.path().join("inbox");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&inbox).unwrap();
    let mcp = dir.path().join("mcp.sh");
    std::fs::write(&mcp, MCP).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&mcp, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = AgentSessionConfig {
        model: "haiku".into(),
        cwd: work,
        system_prompt_append: String::new(),
        resume_session: None,
        agent_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        daemon_socket: home.path().join("mlcd.sock"),
        mlc_binary: mcp,
        reasoning_effort: None,
        env: vec![],
        extra_write_paths: vec![],
        disallowed_tools: vec![],
        tuning: Default::default(),
        extra_read_dirs: vec![inbox],
        project_dirs: vec![],
    };
    let session = ClaudeCodeBackend::with_binary(claude).start(cfg).await.expect("claude starts");
    let png = common::solid_png(16, 16, [255, 0, 0]);
    let turn = session
        .send_with_media(
            "What colour is this image? Answer with one word.".into(),
            vec![MediaInput::new("image/png", "swatch.png", png)],
        )
        .await
        .expect("the message is written");
    let events = tokio::time::timeout(Duration::from_secs(180), turn.collect::<Vec<_>>()).await.expect("the turn ends");
    session.shutdown().await.unwrap();

    let (mut answer, mut error, mut tools) = (String::new(), None, Vec::new());
    for ev in events {
        match ev {
            Ok(AgentEvent::TextDelta { text }) => answer.push_str(&text),
            Ok(AgentEvent::ToolCall { name, .. }) => tools.push(name),
            Ok(AgentEvent::TurnDone { error: e }) => error = e,
            Err(e) => error = Some(e.to_string()),
            _ => {}
        }
    }
    println!("image block accepted: {}", if error.is_none() { "yes" } else { "no" });
    if let Some(e) = &error {
        println!("error: {e}");
    }
    println!("answer: {}", answer.trim());
    if !tools.is_empty() {
        println!("tools it tried: {}", tools.join(", "));
    }
    assert_eq!(error, None, "the turn failed");
    assert!(answer.to_lowercase().contains("red"), "answer: {answer}");
}
