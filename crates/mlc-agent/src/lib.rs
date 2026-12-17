//! # mlc-agent — agent runtime
//!
//! * [`AgentEnv`]: the capabilities an agent needs (events, files, policy,
//!   permissions, sandboxed exec, index, channels, VCS). The daemon implements it.
//! * [`spawn_agent`] → [`AgentHandle`]: one tokio task per agent with a mailbox
//!   ([`AgentCommand`]: `UserMessage`, `Cancel`, `Stop`, `SetMode`).
//! * Chat loop (OpenAI / xAI / mock `ChatBackend`): system prompt + repo map +
//!   transcript + tools, streamed into one `Streaming` assistant message per
//!   turn, tool loop until the model ends its turn (max 64 steps), auto-commit,
//!   compaction at 70% of the context window, cancellation.
//! * External loop (Claude Code `AgentBackend`): forwards user text to the
//!   backend session and mirrors its events as message parts.
//! * Tools: [`tool_defs`] (stable names/JSON schemas, also exported over MCP)
//!   and [`invoke_tool`] (used by the daemon for `Request::InvokeTool`).

mod actor;
mod chat;
mod env;
mod external;
pub mod prompt;
mod tools;
mod writer;

pub use actor::{spawn_agent, spawn_agent_with, AgentCommand, AgentHandle, AgentOptions};
pub use env::{fs, AgentCtx, AgentEnv, ChannelListing, DelegateOutput, DelegateRequest, DirEntry, ExecOutput, ExecRequest};
pub use tools::{invoke_tool, tool_defs, truncate as truncate_tool_output, ALL_TOOLS, EXTERNAL_TOOLS, MAX_TOOL_OUTPUT};
