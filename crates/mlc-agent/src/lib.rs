//! # mlc-agent — agent runtime
//!
//! * [`AgentEnv`]: the capabilities an agent needs (events, files, policy,
//!   permissions, sandboxed exec, index, channels, VCS). The daemon implements it.
//! * [`spawn_agent`] → [`AgentHandle`]: one tokio task per agent with a mailbox
//!   ([`AgentCommand`]: `UserMessage`, `Deliver`, `Cancel`, `Stop`, `SetMode`).
//!   `Deliver` carries a mention or routed message with its `mentioned_by`;
//!   `UserInput::turn_text` renders who, where, why and memory ids above it.
//! * Chat loop (OpenAI / xAI / mock `ChatBackend`): system prompt + repo map +
//!   transcript + tools, streamed into one `Streaming` assistant message per
//!   turn, tool loop until the model ends its turn (max 64 steps), auto-commit,
//!   compaction at 70% of the context window, cancellation.
//! * External loop (Claude Code `AgentBackend`): forwards user text to the
//!   backend session and mirrors its events as message parts.
//! * Tools: [`tool_defs`] (stable names/JSON schemas, also exported over MCP),
//!   [`agent_tool_defs`] (the list one agent is actually offered) and
//!   [`invoke_tool`] (used by the daemon for `Request::InvokeTool`).
//!   [`agent_tool_defs_for`] gives the built-in `@chordinator` only the
//!   [`COORDINATOR_TOOLS`] (carried out by [`AgentEnv::coordinate`]) plus
//!   rooms and memory, with its prompt from [`AgentEnv::coordinator_prompt`]
//!   and no repo map; workers never get those tools.
//!
//! ## Resource discipline
//! * **Persistent agents** (docs/specs/agentic-ui.md, Part 1). An actor
//!   lives until it is stopped (`AgentCommand::Stop`): between tasks it is
//!   `Idle` (online-idle), during a turn busy (`Thinking`, `RunningTool`,
//!   `AwaitingPermission`), after a failed turn `Failed` (error; the daemon
//!   retries with `/agent on`). `finish_task { summary }` commits leftover
//!   work (summary as the message; "nothing to commit" otherwise); after
//!   that turn the actor posts the summary to its room and calls
//!   [`AgentEnv::release_task`] (sandbox tmp, scratchpad code), and the
//!   agent stays `Idle` with its working copy, branch, conversation and
//!   backend session. Claude Code agents call it over MCP
//!   (`mcp__malachite__finish_task` → daemon → [`invoke_tool`], which
//!   commits); the external loop sees the successful call in the backend's
//!   events. An idle external agent releases its backend process after
//!   [`AgentOptions::idle_stop`] (10 min) and tells the env
//!   ([`AgentEnv::process_released`]); the next message resumes it with
//!   `--resume`. [`AgentHandle::current_task`], [`AgentHandle::last_active_ms`]
//!   and [`AgentHandle::is_resident`] feed `/agent status` and the online cap.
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
//! ## Workflows (docs/specs/pragma-engine.md)
//! An agent on Pragma runs swarms with `run_workflow`, `steer_workflow`,
//! `workflow_status` and `cancel_workflow`. The agents of a workflow report
//! with `finish_task` in the form their place needs
//! ([`AgentEnv::task_form`], [`AgentEnv::task_report`]); every word they and
//! the orchestrator read from the engine is made in [`swarm`].
//!
//! ## Merging
//! `merge_branch` brings any branch of the project into the agent's own one,
//! and lands its own branch on `main` (`docs/VCS_FINGERPRINT_PLAN.md` §6).
//! What the merge engine cannot combine the agent settles itself, on its own
//! branch ([`prompt::MERGE_GUIDELINE`]): `merge_conflicts` (versions shown as
//! change, author, message; a file conflict by conflict), `show_version`
//! (whole contents), `resolve_conflict` (per conflict, or a version for the
//! whole file, with a one-line why) and `finish_merge`.

mod actor;
mod asks;
mod capabilities;
mod chat;
mod compaction;
mod env;
mod external;
pub mod guard;
mod guide;
mod inject;
mod limits;
pub mod preset;
pub mod prompt;
mod skill_names;
pub mod swarm;
mod tools;
mod writer;

pub use asks::{has_unfinished, was_going_on};
pub use actor::{spawn_agent, spawn_agent_with, AgentCommand, AgentHandle, AgentOptions};
pub use env::{
    fs, AgentCtx, AgentEnv, BroughtIn, ChannelListing, CoordinatorAction, DelegateOutput, DelegateRequest, DirEntry, ExecOutput, ExecRequest, FinishedMerge,
    GeneratedMedia, HoldRequest, Landed, Landing, LandingPlan, PermissionPeek, PerceiveRequest, Perceived, ReplyState, ToolReply,
};
/// Names of the tools of docs/specs/skills.md (wired into `ALL_TOOLS` / `EXTERNAL_TOOLS` and the defs; each group is
/// offered only where `AgentEnv::{skills,decisions,media}_enabled()` says so).
pub use skill_names::{DECISION_TOOLS, MEDIA_TOOLS, SKILL_TOOLS};
pub use env::CodeQuery;
pub use tools::{
    agent_tool_defs, agent_tool_defs_for, invoke_tool, invoke_tool_full, untrusted_skill_content, ToolInvocation, COORDINATOR_TOOLS, render_memory_record, render_memory_results, tool_defs, truncate as truncate_tool_output,
    ALL_TOOLS, EXTERNAL_TOOLS, LSP_TOOLS, MAX_TOOL_OUTPUT, MEMORY_TOOLS, SCRATCH_CODE_DIR, SCRATCH_DIR,
};
