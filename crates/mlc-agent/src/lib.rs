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
//! * Tools: [`tool_defs`] (stable names/JSON schemas, also exported over MCP),
//!   [`agent_tool_defs`] (the list one agent is actually offered) and
//!   [`invoke_tool`] (used by the daemon for `Request::InvokeTool`).
//!
//! ## Resource discipline
//! * **Task-scoped agents.** `finish_task { summary }` commits leftover work
//!   (summary as the message; "nothing to commit" otherwise) and returns.
//!   After that turn the actor shuts its backend down, emits `AgentUpserted`
//!   with `AgentState::Finished { summary }`, posts the summary to its room,
//!   calls [`AgentEnv::release_task`] and exits. Messages already queued get
//!   one `Author::System` notice ("finished, spawn a new agent"); after exit,
//!   `AgentHandle::send` returns false and `is_alive()` is false, so the
//!   daemon decides what to tell later senders. Claude Code agents call it
//!   over MCP (`mcp__malachite__finish_task` → daemon → [`invoke_tool`],
//!   which commits); the external loop sees the successful call in the
//!   backend's events and finishes the agent when the turn ends.
//!   [`AgentOptions::persistent`] is the hook for future 24/7 agents.
//! * **Reasoning is never kept.** It streams to the UI as
//!   `PartDelta::Reasoning`, but every `Part::Reasoning` is replaced by an
//!   empty text part before `MessageFinished`, and reasoning items
//!   (including provider-encrypted ones) never enter the transcript, so they
//!   are not re-sent.
//! * **Delegation.** `delegate { task, cli?, timeout_s? }` (only listed when
//!   [`AgentEnv::delegates`] is non-empty) is gated by policy like the
//!   command `delegate <cli>` and runs through [`AgentEnv::delegate`].
//! * **Memory.** `memory_search`, `memory_get` and `memory_write`
//!   (docs/specs/memory-retrieval.md) are offered when [`AgentEnv::has_memory`];
//!   the daemon serves them with `mlc-memory` over the store, on the same
//!   path as its `MemorySearch` request ([`render_memory_results`] is the
//!   tool's text for a result). Unindexed records point at room messages,
//!   which `memory_get` shows inline ([`AgentEnv::memory_messages`]).
//!
//! ## Merges that wait for decisions
//! The agent whose branch a pending merge involves proposes a decision per
//! file (`docs/VCS_FINGERPRINT_PLAN.md` §6, [`prompt::MERGE_GUIDELINE`]):
//! `merge_conflicts` (versions shown as change, author, message),
//! `show_version` (contents on request), `resolve_conflict` (pick a version
//! or a combined version written with the normal sandboxed edit tools, with a
//! one-line why), `ask_about_conflict` (leave it to a person) and
//! `finish_merge` (merges into its own branch only).

mod actor;
mod chat;
mod env;
mod external;
pub mod prompt;
mod tools;
mod writer;

pub use actor::{spawn_agent, spawn_agent_with, AgentCommand, AgentHandle, AgentOptions};
pub use env::{
    fs, AgentCtx, AgentEnv, ChannelListing, DelegateOutput, DelegateRequest, DirEntry, ExecOutput, ExecRequest, FinishedMerge,
};
pub use tools::{
    agent_tool_defs, invoke_tool, render_memory_record, render_memory_results, tool_defs, truncate as truncate_tool_output,
    ALL_TOOLS, EXTERNAL_TOOLS, MAX_TOOL_OUTPUT, MEMORY_TOOLS,
};
