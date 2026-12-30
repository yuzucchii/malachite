//! # mlc-claude-code
//!
//! * [`ClaudeCodeBackend`] — an [`mlc_llm::AgentBackend`] that drives the official
//!   `claude` CLI headless: one long-lived `claude -p --input-format stream-json
//!   --output-format stream-json` process per agent, whose output is mapped to
//!   [`mlc_llm::AgentEvent`]s ([`stream::StreamMapper`]). Permission prompts go to
//!   Malachite through `--permission-prompt-tool mcp__malachite__authorize`.
//! * [`mcp`] — the MCP stdio bridge run by `mlc mcp --agent <id>` inside the
//!   Claude Code process tree ([`mcp::serve_stdio`]).
//! * [`oneshot`] — supervised one-shot runs of subscription CLIs (`claude -p`
//!   via [`ClaudeCodeBackend::one_shot`], `codex exec`, `gemini -p`) for the
//!   `delegate` tool: create, wait, delete; only the final answer is kept.
//!
//! Malachite never reads Claude credentials: the user's own `claude` login is used.

pub mod backend;
pub mod bridge;
#[cfg(target_os = "linux")]
mod jail;
mod lines;
pub mod mcp;
pub mod oneshot;
pub mod sandbox;
pub mod stream;

pub use backend::{
    claude_args, locate_claude, mcp_config_json, session_settings_json, user_message_line, ClaudeCodeBackend,
    ClaudeSession, CLAUDE_BIN_ENV, MCP_SERVER_NAME, PERMISSION_MODE, PERMISSION_PROMPT_TOOL,
};
pub use oneshot::{run_supervised, AnswerFormat, ClaudeOneShot, OneShotOutput, Supervised};
pub use bridge::{bridge_request_allowed, BridgeProxy};
pub use sandbox::{claude_profile, login_there, ClaudeSandbox, CLAUDE_SANDBOX_ENV};
pub use stream::{Mapped, StreamMapper};
