//! [`AgentEnv`]: everything an agent needs from the outside world.
//!
//! `mlc-agent` never talks to the store, the policy engine, the VCS or the
//! index directly. The daemon implements this trait and wires those crates in.
//! The trait is object safe; agents hold an `Arc<dyn AgentEnv>`.

use anyhow::Result;
use mlc_protocol::{
    AgentId, AgentInfo, CategoryId, Channel, ChangesetInfo, Event, FileChange, ForumThread, GrepHit, Message,
    PermissionMode, PermissionRequest, PermissionResolution, PermissionSubject, PolicyDecision, Room, SymbolHit,
};
use mlc_protocol::{MemoryId, MemoryRecord, MemorySearchResult, MessageId, NewMemory};
use mlc_protocol::{Steer, TaskForm, TaskReport, WorkflowSpec, WorkflowStatus};
use mlc_protocol::{AskChild, ChildReport, RemoveBackgroundInput, RemoveBackgroundReport};
use mlc_protocol::{AgentStats, ChildInfo, EffectiveTuning, FetchRequest, FetchedPage, SearchQuery, SearchResults, SpawnChild, StoredSummary, WebAvail};
use mlc_protocol::subzero::UiBuild;
use mlc_protocol::{Attachment, ConvertInput, MediaTools, PermissionId, PlanInput, SendMediaInput, SkillEntry, SkillInvocation};
use mlc_protocol::decision::Form;
use mlc_protocol::{CandidateRef, ConflictChoice, ConflictParts, PendingMerge, VersionContents};
use mlc_llm::{MediaData, MediaInput};
use mlc_protocol::usage::{HoldReason, UsageMeter};
use mlc_protocol::ProviderId;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Identity and situation of one agent, passed to every [`AgentEnv`] call.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentCtx {
    pub agent: AgentId,
    pub name: String,
    pub category: CategoryId,
    /// The agent's own room.
    pub room: Room,
    /// The agent's VCS branch.
    pub branch: String,
    /// Materialized working copy of the branch. All relative tool paths resolve here.
    pub workdir: PathBuf,
    /// Current permission mode (changes with `SetMode`).
    pub mode: PermissionMode,
}

impl AgentCtx {
    pub fn from_info(info: &AgentInfo) -> Self {
        Self {
            agent: info.id,
            name: info.spec.name.clone(),
            category: info.category,
            room: info.room,
            branch: info.branch.clone(),
            workdir: info.workdir.clone(),
            mode: info.spec.permission_mode,
        }
    }
}


/// A sub-task for [`AgentEnv::delegate`].
#[derive(Clone, Debug, PartialEq)]
pub struct DelegateRequest {
    /// Which CLI (one of [`AgentEnv::delegates`]); `None` = the first available.
    pub cli: Option<String>,
    /// The complete, self-contained task prompt.
    pub prompt: String,
    /// Working directory (absolute, inside the agent's workdir).
    pub cwd: PathBuf,
    pub timeout: Duration,
}

/// Result of [`AgentEnv::delegate`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DelegateOutput {
    pub cli: String,
    /// The CLI's final answer (reasoning and tool chatter dropped).
    pub text: String,
    pub exit_code: i32,
    pub timed_out: bool,
}

/// How a skill, plan, ask or media tool ended, for the tool result and the guard (docs/specs/skills.md section 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyState {
    /// Done: `text` is the result.
    Done,
    /// A failure of the tool itself (bad input, missing converter): `is_error` result.
    Error,
    /// Inert until the owner decides (a card is posted). The result starts with `HELD:`, it is not an error, and it
    /// counts toward the retry stop.
    Held,
    /// The owner said no to this earlier. The result starts with `DENIED:`; it counts toward the retry stop.
    Denied,
}

/// What the skill, plan, ask and media methods of [`AgentEnv`] answer. The tool layer turns it into a `ToolOutput`
/// (`Error` is `is_error`), keeps `attachments` for the turn's message and feeds `state` to the guard.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolReply {
    pub text: String,
    pub state: ReplyState,
    /// Files to show in the chat with this result (`send_media`, `convert_media`): the tool layer pushes them as
    /// `Part::Attachment`s of the turn's message (chat loop) or the daemon posts them (Claude Code route).
    pub attachments: Vec<Attachment>,
    /// Other parts for the turn's message, in order (`Part::Decision` of a card the call created). The chat loop pushes
    /// them through the writer after the tool result; on the Claude Code route the daemon posts them itself.
    pub parts: Vec<mlc_protocol::Part>,
    /// Files for the model to read natively after this result (docs/specs/capabilities.md §5): the chat loop adds them
    /// as `Content::Media` of a user turn when the model's route carries them.
    pub media: Vec<MediaInput>,
}

impl ToolReply {
    fn with_state(text: impl Into<String>, state: ReplyState) -> Self {
        Self { text: text.into(), state, attachments: Vec::new(), parts: Vec::new(), media: Vec::new() }
    }
    pub fn done(text: impl Into<String>) -> Self { Self::with_state(text, ReplyState::Done) }
    pub fn error(text: impl Into<String>) -> Self { Self::with_state(text, ReplyState::Error) }
    /// `text` should come from `mlc_protocol::skills::hold::held_message`.
    pub fn held(text: impl Into<String>) -> Self { Self::with_state(text, ReplyState::Held) }
    /// `text` should come from `mlc_protocol::skills::hold::denied_message`.
    pub fn denied(text: impl Into<String>) -> Self { Self::with_state(text, ReplyState::Denied) }
    pub fn with_attachments(mut self, a: Vec<Attachment>) -> Self { self.attachments = a; self }
    pub fn with_parts(mut self, p: Vec<mlc_protocol::Part>) -> Self { self.parts = p; self }
    pub fn with_media(mut self, m: Vec<MediaInput>) -> Self { self.media = m; self }
    pub fn is_blocked(&self) -> bool { matches!(self.state, ReplyState::Held | ReplyState::Denied) }
}

/// What [`AgentEnv::peek_permission`] says before a card is pushed into the message.
#[derive(Clone, Debug, PartialEq)]
pub enum PermissionPeek {
    /// Nothing known: raise the request as usual.
    Fresh,
    /// The owner denied this signature earlier (remembered): answer the tool with `denied_message(reason)` at once,
    /// no card, no wait.
    Denied(Option<String>),
    /// The same signature is already waiting on this card: show no second card; call `request_permission` anyway
    /// (it joins the pending one) and wait.
    Pending(PermissionId),
}

/// A file for a helper to look at ([`AgentEnv::perceive`]): describe an image, extract a PDF's or office file's text,
/// transcribe audio (docs/specs/capabilities.md §5).
#[derive(Clone, Debug, PartialEq)]
pub struct PerceiveRequest {
    pub name: String,
    pub mime: String,
    pub data: MediaData,
    /// What the agent wants to know about it ("what does the error dialog say?"); `None`: a general description.
    pub question: Option<String>,
    /// Pages of a PDF ("1-5", "3"); `None`: from the start.
    pub pages: Option<String>,
}

/// What a helper made of a file ([`AgentEnv::perceive`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Perceived {
    /// The description, extracted text or transcript (untrusted content: the tool layer fences it).
    pub text: String,
    /// Who made it, for the answer ("Gemini 3.5 Flash (vision helper)", "macOS PDFKit").
    pub route: String,
    /// Estimated tokens of `text`.
    pub tokens: u32,
    /// Answered from the cache (same file, route and question).
    pub cached: bool,
}

/// A provider's limit stopped the agent ([`AgentEnv::limit_reached`]; docs/specs/usage.md §4): the daemon holds it,
/// and every agent on the same account, until `until_ms`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldRequest {
    pub provider: ProviderId,
    /// When the limit resets (Unix ms). `None`: the provider gave no time; only the owner's Resume continues.
    pub until_ms: Option<u64>,
    /// The window's label ("5-hour", "weekly").
    pub window: Option<String>,
    pub reason: HoldReason,
    /// What happened when it was no limit ("the provider broke off (connection reset)"): it says nothing about the
    /// account, so nobody else has to wait.
    pub note: Option<String>,
}

/// A file a model produced, to be stored and shown (`ChatEvent::Media`).
#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedMedia {
    pub mime: String,
    pub name: Option<String>,
    pub data: Vec<u8>,
}

/// A shell command to run (already approved by policy / the human).
#[derive(Clone, Debug, PartialEq)]
pub struct ExecRequest {
    pub command: String,
    /// Directory to run in (inside the workdir).
    pub cwd: PathBuf,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ExecOutput {
    /// Process exit code; `-1` when killed / unknown.
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// Output was cut (the tail is kept).
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// A channel of the agent's category plus, for forums, its threads.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelListing {
    pub channel: Channel,
    /// Forum posts (empty for text channels).
    pub threads: Vec<ForumThread>,
}

/// What is asked of a language server about one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodeQuery {
    Diagnostics,
    Definition { line: u32, symbol: String },
    References { line: u32, symbol: String },
    Hover { line: u32, symbol: String },
}

/// Capabilities the daemon provides to agents.
///
/// Conventions:
/// * Every method is scoped to `ctx.category`; implementations must never let
///   an agent read or post outside its own category.
/// * Paths given to `fs_*` and `check_write` are absolute (already resolved
///   against `ctx.workdir` by the agent). VCS paths are workdir-relative with `/`.
/// * Methods with default bodies have a sensible local implementation; the
///   daemon may override them.
#[async_trait::async_trait]
pub trait AgentEnv: Send + Sync + 'static {
    // ── events & persistence ──

    /// Publish an event on the daemon bus. The daemon persists messages from
    /// these events: insert on `MessageCreated`, apply `MessageDelta`s, upsert
    /// on `MessageFinished`. Agents also emit `AgentUpserted` on state changes
    /// and `Committed` after each successful commit.
    fn emit(&self, event: Event);

    /// Newest-last history of a room of `ctx.category` (at most `limit` messages).
    async fn history(&self, ctx: &AgentCtx, room: Room, limit: u32) -> Result<Vec<Message>>;

    /// The same messages with the turns that began earlier and go on among them (the running ones too), to be shown in
    /// the order people see them ([`mlc_protocol::timeline::project`]).
    async fn room_page(&self, ctx: &AgentCtx, room: Room, limit: u32) -> Result<mlc_protocol::RoomPage> {
        Ok(mlc_protocol::RoomPage { messages: self.history(ctx, room, limit).await?, ..Default::default() })
    }

    /// Remember the external backend session id (Claude Code) so it can resume.
    async fn save_backend_session(&self, _ctx: &AgentCtx, _session: &str) -> Result<()> { Ok(()) }

    /// Previously saved backend session id, if any.
    async fn load_backend_session(&self, _ctx: &AgentCtx) -> Result<Option<String>> { Ok(None) }

    // ── files (local defaults) ──

    async fn fs_read(&self, _ctx: &AgentCtx, path: &Path) -> Result<Vec<u8>> { fs::read(path).await }
    /// The size of the file `path` resolves to, without reading it (`None`: not a file, or unknown). `read_file`
    /// refuses a file over `mlc_protocol::media::HARD_MAX_BYTES` before reading it; reading still goes through
    /// [`Self::fs_read`].
    async fn fs_size(&self, _ctx: &AgentCtx, path: &Path) -> Option<u64> { fs::size(path).await }
    /// `path` is the place that was judged, without links in it ([`fs::real_path`]): one that is there now is not followed.
    async fn fs_write(&self, _ctx: &AgentCtx, path: &Path, data: &[u8]) -> Result<()> { fs::write_exact(path, data).await }
    async fn fs_list(&self, _ctx: &AgentCtx, path: &Path) -> Result<Vec<DirEntry>> { fs::list(path).await }

    // ── policy & permissions ──

    /// Evaluate a shell command line for this agent (mode, approvals, hard locks).
    async fn check_command(&self, ctx: &AgentCtx, command: &str) -> PolicyDecision;

    /// Evaluate a shell command line that runs in `cwd` (relative paths in it
    /// resolve there, not in the workdir). Default: [`Self::check_command`]
    /// when `cwd` is the workdir; anything else is only allowed if the command
    /// is also fine from the workdir *and* `cwd` resolves inside it.
    async fn check_command_in(&self, ctx: &AgentCtx, cwd: &Path, command: &str) -> PolicyDecision {
        let decision = self.check_command(ctx, command).await;
        if fs::real_path(cwd) == fs::real_path(&ctx.workdir) || !matches!(decision, PolicyDecision::Allow) {
            return decision;
        }
        if fs::real_path(cwd).starts_with(fs::real_path(&ctx.workdir)) {
            decision
        } else {
            PolicyDecision::Ask {
                reason: format!("runs in {}, outside the workspace", cwd.display()),
                signature: format!("cd {} && {command}", cwd.display()),
            }
        }
    }

    /// Evaluate a file write at an absolute path. Default: inside the workdir
    /// is allowed, anything else asks.
    async fn check_write(&self, ctx: &AgentCtx, path: &Path) -> PolicyDecision {
        // Compare resolved paths: a symlink in the workdir must not grant
        // writes outside it.
        let real = fs::real_path(path);
        if real.starts_with(fs::real_path(&ctx.workdir)) {
            PolicyDecision::Allow
        } else {
            PolicyDecision::Ask {
                reason: "write outside the agent workspace".into(),
                signature: format!("write {}", real.display()),
            }
        }
    }

    /// Raise a permission request and wait for the human. The daemon persists
    /// it, emits `PermissionRequested`, records approvals for the chosen scope,
    /// emits `PermissionResolved` and returns the resolution. The future may be
    /// dropped if the agent's turn is cancelled; the daemon should then treat
    /// the request as denied/expired.
    async fn request_permission(&self, request: PermissionRequest) -> PermissionResolution;

    /// Run an (already authorized) shell command through the sandbox.
    async fn exec(&self, ctx: &AgentCtx, req: ExecRequest) -> Result<ExecOutput>;

    // ── code index (of the category) ──

    async fn search_symbols(&self, ctx: &AgentCtx, query: &str, limit: u32) -> Result<Vec<SymbolHit>>;
    async fn grep(&self, ctx: &AgentCtx, pattern: &str, limit: u32) -> Result<Vec<GrepHit>>;
    /// Token-budgeted project outline. Returns `(text, tokens)`.
    async fn repo_map(&self, ctx: &AgentCtx, budget_tokens: u32, focus: Option<&str>) -> Result<(String, u32)>;
    /// Symbols of one file (path relative to the project root).
    async fn outline(&self, ctx: &AgentCtx, path: &str) -> Result<Vec<SymbolHit>>;

    // ── collaboration (within ctx.category only) ──

    async fn list_channels(&self, ctx: &AgentCtx) -> Result<Vec<ChannelListing>>;
    /// Agents of the category (to show who lives where). Default: none.
    async fn list_agents(&self, _ctx: &AgentCtx) -> Result<Vec<AgentInfo>> { Ok(vec![]) }
    /// Post a complete message authored by `Author::Agent(ctx.agent)` into a
    /// room of the category. The daemon persists and broadcasts it and decides
    /// whether an agent living in that room receives it.
    async fn post_message(&self, ctx: &AgentCtx, room: Room, text: &str) -> Result<Message>;

    // ── VCS (the agent's branch / working copy) ──

    /// Uncommitted changes of the working copy (`diff` may be `None`).
    async fn vcs_status(&self, ctx: &AgentCtx) -> Result<Vec<FileChange>>;
    /// Uncommitted changes with unified diffs, optionally for one path.
    async fn vcs_diff(&self, ctx: &AgentCtx, path: Option<&str>) -> Result<Vec<FileChange>>;
    /// Commit the working copy to `ctx.branch`. `Ok(None)` when nothing changed.
    /// Must not emit `Event::Committed` itself (the agent does).
    async fn commit(&self, ctx: &AgentCtx, message: &str) -> Result<Option<ChangesetInfo>>;
    /// Delete a file through the VCS (undoable). Path is workdir-relative.
    async fn delete_file(&self, ctx: &AgentCtx, path: &str) -> Result<()>;

    // ── Malachite UI (sub-zero) ──

    /// Stage a built Malachite UI binary as a candidate build
    /// (`SzRequest::StageUiBuild`). `binary` is absolute (already resolved
    /// against `ctx.workdir`); implementations must check it lies inside the
    /// agent's workdir or its per-task cargo target dir. Nothing goes live
    /// until the human clicks Apply. Default: not supported.
    async fn stage_ui_build(&self, _ctx: &AgentCtx, _binary: &Path, _note: Option<&str>) -> Result<UiBuild> {
        Err(anyhow::anyhow!("stage_ui_build is not supported here (no sub-zero connection)"))
    }

    // ── task lifecycle & delegation (resource discipline) ──

    /// Per-task build environment and extra writable dirs for an external
    /// backend process (Claude Code), the same the daemon applies to `exec`.
    /// Default: none.
    async fn session_env(&self, _ctx: &AgentCtx) -> (Vec<(String, String)>, Vec<PathBuf>) { (Vec::new(), Vec::new()) }

    /// The agent called `finish_task` and its turn is over: release what the
    /// task held (per-task cargo target dir, sandbox `$TMPDIR`). The agent
    /// stays online and idle: its working copy, branch, history and backend
    /// session stay. Default: nothing to release.
    async fn release_task(&self, _ctx: &AgentCtx) -> Result<()> { Ok(()) }

    /// The idle agent's backend process was stopped (idle release; the next
    /// message resumes it). The implementation ends whatever that process
    /// tree left behind (e.g. through sub-zero). Awaited before the agent
    /// takes its next message. Default: nothing.
    async fn process_released(&self, _ctx: &AgentCtx) {}

    /// The actor stopped with these messages still waiting (queued, or in its
    /// mailbox): no turn took them. The daemon forgets that they reached the
    /// agent, so bringing it back with one of them delivers it. Default: nothing.
    fn inputs_dropped(&self, _ctx: &AgentCtx, _messages: &[MessageId]) {}

    /// A turn begins on a message of the system itself (a workflow's report, a merge that waits, "continue where you
    /// stopped"): the agent's model gets `text`. Most system messages of a room are only shown to people; remembering
    /// the ones an agent was given is what lets [`Self::notices_taken`] tell them apart when its conversation is built
    /// again from the room. Called before the turn asks its model anything. Default: nothing.
    fn notice_taken(&self, _ctx: &AgentCtx, _message: MessageId, _text: &str) {}

    /// The system messages of the agent's room that were an input of its turns and read as the room shows them
    /// ([`Self::notice_taken`]). Default: none.
    async fn notices_taken(&self, _ctx: &AgentCtx) -> Vec<MessageId> { Vec::new() }

    /// Keep what a chat agent was asked and what became of it (its own JSON, whole each time), for
    /// [`Self::load_requests`] after a restart. Default: nothing.
    async fn save_requests(&self, _ctx: &AgentCtx, _requests: String) {}
    /// What [`Self::save_requests`] was last given. Default: nothing (the agent then reads its room).
    async fn load_requests(&self, _ctx: &AgentCtx) -> Option<String> { None }
    /// Keep the messages that wait behind the running turn of a chat agent (its own JSON, whole each time; `None`:
    /// nothing waits). A stop writes them into its requests; after a crash this is all that tells of them.
    /// Default: nothing.
    async fn save_waiting(&self, _ctx: &AgentCtx, _waiting: Option<String>) {}
    /// What [`Self::save_waiting`] was last given. Default: nothing.
    async fn load_waiting(&self, _ctx: &AgentCtx) -> Option<String> { None }
    /// Was this message deleted? (Its files are then not sent again.) Default: no.
    async fn message_deleted(&self, _ctx: &AgentCtx, _message: MessageId) -> bool { false }
    /// Was whoever sent the request `message` told that it is not done? (Then nothing goes on with it.) Default: no.
    async fn request_withdrawn(&self, _ctx: &AgentCtx, _message: MessageId) -> bool { false }

    /// Is the file `rel` (relative to the working copy) one no commit records, because the project ignores it? What an
    /// agent writes there reaches nobody. Default: no.
    async fn is_unrecorded(&self, _ctx: &AgentCtx, _rel: &str) -> bool { false }

    /// Subscription CLIs available for [`Self::delegate`] (e.g. `["claude"]`),
    /// auto-detected by the implementation. Default: none.
    fn delegates(&self) -> Vec<String> { Vec::new() }

    /// Offer the language server tools (`code_tools::LSP_TOOLS`)? Answered without waiting. Default: no.
    fn language_servers(&self, _ctx: &AgentCtx) -> bool { false }

    /// Ask the language server of `path` (a file of the working copy).
    async fn code_query(&self, _ctx: &AgentCtx, _path: &Path, _query: CodeQuery) -> anyhow::Result<String> {
        anyhow::bail!("there is no language server here")
    }

    /// Tools of the owner's MCP servers that `ctx.agent` gets (docs/specs/mcp.md), named `<server>__<tool>`.
    /// Answered without waiting. Default: none.
    fn external_tools(&self, _ctx: &AgentCtx) -> Vec<mlc_protocol::ToolDef> { Vec::new() }

    /// May `ctx.agent` call this external tool now?
    fn check_external_tool(&self, _ctx: &AgentCtx, name: &str) -> PolicyDecision {
        PolicyDecision::Deny { reason: format!("unknown tool `{name}`") }
    }

    /// Call an external tool.
    async fn call_external_tool(&self, _ctx: &AgentCtx, name: &str, _input: serde_json::Value) -> anyhow::Result<mlc_protocol::ToolOutput> {
        anyhow::bail!("unknown tool `{name}`")
    }

    /// Run one self-contained sub-task on a subscription CLI as a supervised,
    /// create-wait-delete child (tagged for sub-zero, own process group,
    /// killed at `req.timeout`). Never used for code search (that stays on the
    /// index tools). Default: not supported.
    async fn delegate(&self, _ctx: &AgentCtx, _req: DelegateRequest) -> Result<DelegateOutput> {
        Err(anyhow::anyhow!("delegation is not supported here"))
    }

    // ── external agents (Claude Code) ──

    /// Daemon socket passed to the MCP bridge.
    fn daemon_socket(&self) -> PathBuf { mlc_protocol::paths::socket_path() }
    /// Absolute path of the `mlc` binary providing `mlc mcp`.
    fn mlc_binary(&self) -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("mlc")))
            .unwrap_or_else(|| PathBuf::from("mlc"))
    }

    // ── memory (docs/specs/memory-retrieval.md) ──

    /// Whether the `memory_*` tools are offered. Default: no memory here.
    fn has_memory(&self) -> bool { false }

    /// Fuzzy search over `ctx.category`'s searchable memory plus the global
    /// tier: one group per query, at most `limit` (0 = 10, max 10) hits each.
    /// `current`: the record the agent works from (`None` lets the
    /// implementation pick, e.g. the record it last fetched). Records already
    /// sent in this agent session come back as ids only.
    async fn memory_search(
        &self,
        _ctx: &AgentCtx,
        _queries: Vec<String>,
        _limit: u32,
        _current: Option<MemoryId>,
    ) -> Result<MemorySearchResult> {
        Err(anyhow::anyhow!("memory is not available here"))
    }

    /// The full record (it must be in `ctx.category` or the global tier).
    async fn memory_get(&self, _ctx: &AgentCtx, _id: MemoryId) -> Result<MemoryRecord> {
        Err(anyhow::anyhow!("memory is not available here"))
    }

    /// Write a record as the agent. Searchable records carry provenance (the
    /// agent's current change and the pinned paths' versions) and are flagged
    /// for human review.
    async fn memory_write(&self, _ctx: &AgentCtx, _record: NewMemory) -> Result<MemoryRecord> {
        Err(anyhow::anyhow!("memory is not available here"))
    }

    /// The room messages among `ids` the agent may read (its own category's),
    /// in order; missing ones are left out. `memory_get` shows them inline
    /// for records that point at messages. Default: none.
    async fn memory_messages(&self, _ctx: &AgentCtx, _ids: Vec<MessageId>) -> Result<Vec<Message>> { Ok(Vec::new()) }
    // ── merges waiting for decisions (docs/VCS_FINGERPRINT_PLAN.md §6) ──
    // Scoped to merges into `ctx.branch`: whoever brings another branch in settles the two there.
    // Every decision records the agent as its author. Defaults: none / not supported.

    /// Pending merges into the agent's branch.
    async fn pending_merges(&self, _ctx: &AgentCtx) -> Result<Vec<PendingMerge>> { Ok(Vec::new()) }
    /// The contents of one version of a conflicted file ("show code").
    async fn show_version(&self, _ctx: &AgentCtx, _merge: &str, _path: &str, _candidate: CandidateRef) -> Result<VersionContents> {
        Err(anyhow::anyhow!("merge decisions are not supported here"))
    }
    /// Decide a conflicted file (a candidate, or combined contents) with a one-line why.
    async fn resolve_conflict(&self, _ctx: &AgentCtx, _merge: &str, _path: &str, _pick: ConflictChoice, _why: &str) -> Result<PendingMerge> {
        Err(anyhow::anyhow!("merge decisions are not supported here"))
    }
    /// A conflicted file, conflict by conflict.
    async fn conflict_parts(&self, _ctx: &AgentCtx, _merge: &str, _path: &str) -> Result<ConflictParts> {
        Err(anyhow::anyhow!("merge decisions are not supported here"))
    }
    /// Land a merge into the agent's own branch once every file is decided.
    async fn finish_merge(&self, _ctx: &AgentCtx, _merge: &str) -> Result<FinishedMerge> {
        Err(anyhow::anyhow!("merge decisions are not supported here"))
    }

    // ── bringing branches in and landing ──

    /// Merge a branch of the project (`main`, a branch name, `@agent`) into the agent's own branch and its working copy.
    /// Uncommitted edits are committed first.
    async fn bring_branch(&self, _ctx: &AgentCtx, _branch: &str) -> Result<BroughtIn> { Err(anyhow::anyhow!("merging is not supported here")) }
    /// What it takes to put the agent's own branch on `into`. Brings `into` in first; moves nothing on it.
    async fn plan_landing(&self, _ctx: &AgentCtx, _into: &str) -> Result<LandingPlan> { Err(anyhow::anyhow!("merging is not supported here")) }
    /// Put the agent's own branch on `into` (allowed by now, see [`Landing::decision`]).
    async fn land(&self, _ctx: &AgentCtx, _into: &str) -> Result<Landed> { Err(anyhow::anyhow!("merging is not supported here")) }

    // ── the Chordinator (docs/specs/agentic-ui.md, Part 2) ──
    // Only the built-in coordinator ([`crate::prompt::is_coordinator`]) is offered
    // these tools; the daemon checks again.

    /// The Chordinator's role prompt: the user-editable `agents/chordinator.md`.
    /// Default: the built-in text.
    async fn coordinator_prompt(&self, _ctx: &AgentCtx) -> String { crate::prompt::DEFAULT_COORDINATOR_PROMPT.to_string() }

    /// Carry out a coordination request and answer the text the tool returns.
    async fn coordinate(&self, _ctx: &AgentCtx, _action: CoordinatorAction) -> Result<String> {
        Err(anyhow::anyhow!("coordination is not available here"))
    }

    /// `stop_process{pid}`: end a program this agent started and that still runs; without `pid`, list them. Answers the
    /// text the tool returns.
    async fn stop_process(&self, _ctx: &AgentCtx, _pid: Option<u32>) -> Result<String> { Err(anyhow::anyhow!("stop_process is not available here")) }

    // ── goals (docs/specs/autonomy.md §3) ──

    /// The agent's active goal, if it has one. `goal_done` is offered only then.
    async fn active_goal(&self, _ctx: &AgentCtx) -> Option<String> { None }

    /// `goal_done{evidence}`: mark the agent's goal Met, post "**Goal met.** {evidence}" and tell the owner. Answers the
    /// text the tool returns. `finish_task` never ends a goal; only this, the owner, `until` or a pause does.
    async fn goal_done(&self, _ctx: &AgentCtx, _evidence: &str) -> Result<String> { Err(anyhow::anyhow!("goals are not available here")) }

    // ── tuning, spawning, web, summaries (docs/specs/providers.md) ──

    /// What the daemon resolved for this agent's next turn: guardrail preset, speed, compaction policy, spawn
    /// limits, web tools, the model's window. Called once per turn. The default is a free agent with nothing
    /// extra, which is what the tests of this crate expect.
    async fn effective(&self, _ctx: &AgentCtx) -> EffectiveTuning { EffectiveTuning::default() }

    /// Can agents spawn agents at all here? (Lists `spawn_agent` and friends.)
    fn spawn_enabled(&self) -> bool { false }

    /// Create a child of `ctx.agent` (docs/specs/providers.md §8). Limits are the daemon's to enforce.
    async fn spawn_child(&self, _ctx: &AgentCtx, _req: SpawnChild) -> Result<ChildInfo> { Err(anyhow::anyhow!("spawning agents is not available here")) }

    /// Send a new request, with files, to a live child of `ctx.agent` (`ask_child`). Waits for the report when asked.
    async fn ask_child(&self, _ctx: &AgentCtx, _req: AskChild) -> Result<ChildReport> { Err(anyhow::anyhow!("asking a helper agent is not available here")) }

    /// Cut the subjects of an image in `ctx.agent`'s working copy out onto transparency (`remove_background`).
    async fn remove_background(&self, _ctx: &AgentCtx, _req: RemoveBackgroundInput) -> Result<RemoveBackgroundReport> {
        Err(anyhow::anyhow!("background removal is not available here"))
    }

    /// The agents `ctx.agent` spawned.
    async fn children(&self, _ctx: &AgentCtx) -> Result<Vec<ChildInfo>> { Ok(Vec::new()) }

    /// Let go of a child (`child` is `@name`). Only the parent may.
    async fn fire_child(&self, _ctx: &AgentCtx, _child: &str, _reason: &str) -> Result<ChildInfo> { Err(anyhow::anyhow!("firing agents is not available here")) }

    /// Offer the workflow tools to `ctx.agent`? The daemon says yes while the agent is on Pragma, and while a workflow
    /// it started still runs (so that it can look at it and stop it). Answered without waiting. Default: no.
    fn workflows_offered(&self, _ctx: &AgentCtx) -> bool { false }

    /// Start a workflow in `ctx.agent`'s project (`run_workflow`): phases of focused tasks, one agent each. The daemon
    /// validates the spec ([`WorkflowSpec::validate`]) and enforces the limits. Lists (`each`) are expanded already
    /// ([`WorkflowSpec::expand`]).
    async fn start_workflow(&self, _ctx: &AgentCtx, _spec: WorkflowSpec) -> Result<WorkflowStatus> { Err(anyhow::anyhow!("workflows are not available here")) }

    /// The workflows `ctx.agent` started.
    async fn workflows(&self, _ctx: &AgentCtx) -> Result<Vec<WorkflowStatus>> { Ok(Vec::new()) }

    /// Cancel a workflow `ctx.agent` started.
    async fn cancel_workflow(&self, _ctx: &AgentCtx, _id: &str) -> Result<()> { Err(anyhow::anyhow!("workflows are not available here")) }

    /// Change a running workflow `ctx.agent` started (`steer_workflow`; `id` `None`: the one that runs): what becomes of
    /// failed tasks, the phases from here on, words for later agents ([`Steer::apply`]). Answers the new status.
    async fn steer_workflow(&self, _ctx: &AgentCtx, _id: Option<&str>, _steer: Steer) -> Result<WorkflowStatus> {
        Err(anyhow::anyhow!("a running workflow cannot be changed here: wait for its report, or stop it with cancel_workflow"))
    }

    /// What `finish_task` asks of `ctx.agent` besides its summary: `Some` for the agents of a workflow. Answered without
    /// waiting, and the same for the agent's whole life (a Claude Code session reads its tools once). Default: none.
    fn task_form(&self, _ctx: &AgentCtx) -> Option<TaskForm> { None }

    /// `finish_task` of a workflow's agent, before anything is committed: check the report ([`TaskForm::check`] with what
    /// the agent was given) and keep it until its turn ends; a second one in the same turn replaces it. The error is for
    /// the agent, which can still look and call again.
    async fn task_report(&self, _ctx: &AgentCtx, _report: &TaskReport) -> Result<()> { Ok(()) }

    /// Which web tools are configured (a search key and/or a page reader).
    fn web_tools(&self) -> WebAvail { WebAvail::default() }

    async fn web_search(&self, _ctx: &AgentCtx, _query: SearchQuery) -> Result<SearchResults> { Err(anyhow::anyhow!("web search is not configured")) }

    async fn web_fetch(&self, _ctx: &AgentCtx, _req: FetchRequest) -> Result<FetchedPage> { Err(anyhow::anyhow!("web fetch is not available")) }

    /// The persisted rolling summary of this agent's earlier conversation, if any.
    async fn load_summary(&self, _ctx: &AgentCtx) -> Result<Option<StoredSummary>> { Ok(None) }

    async fn save_summary(&self, _ctx: &AgentCtx, _summary: StoredSummary) -> Result<()> { Ok(()) }

    /// Add one turn's numbers to the agent's statistics (the Fire button's evidence).
    async fn record_stats(&self, _ctx: &AgentCtx, _delta: AgentStats) {}

    // ── skills, plans, forms and media (docs/specs/skills.md; all default to "not available") ──

    /// Where the project lives on the owner's disk (the category root). The agent works in a private copy of it and is
    /// told so, so a path the owner names resolves to its workspace instead of a hunt through the disk.
    async fn project_root(&self, _ctx: &AgentCtx) -> Option<std::path::PathBuf> { None }

    /// Offer the skill tools (`skill_install`, `skill_list`, `skill_load`, `skill_run`)?
    fn skills_enabled(&self) -> bool { false }
    /// Offer `submit_plan` and `ask_user`?
    fn decisions_enabled(&self) -> bool { false }
    /// Offer `send_media` and `convert_media`?
    fn media_enabled(&self) -> bool { false }

    /// `skill_install`: from a git URL, `owner/repo` or a folder of the working copy. Copies, scans, answers a
    /// summary (name, risk, findings, commands, state). Never runs the skill.
    async fn skill_install(&self, _ctx: &AgentCtx, _source: &str, _subdir: Option<&str>) -> Result<ToolReply> { Ok(ToolReply::error("skills are not available here")) }
    /// `skill_list`: the shelf of this agent, as text for the model.
    async fn skill_list(&self, _ctx: &AgentCtx) -> Result<ToolReply> { Ok(ToolReply::error("skills are not available here")) }
    /// `skill_load`: request the load (`Scanned -> Proposed`). The answer carries the scan summary and the skill's
    /// text as untrusted content and tells the agent to `submit_plan` with `skill`. A skill that is already held,
    /// denied, blocked or loaded answers with its state (`Held` / `Denied` replies for the first two).
    async fn skill_load(&self, _ctx: &AgentCtx, _name: &str) -> Result<ToolReply> { Ok(ToolReply::error("skills are not available here")) }
    /// `skill_run`: one command of a LOADED skill (script, prompt or reference). Held or proposed skills answer
    /// `Held`; scripts run in the sandbox with the approved grants only (network, paths).
    async fn skill_run(&self, _ctx: &AgentCtx, _run: SkillInvocation) -> Result<ToolReply> { Ok(ToolReply::error("skills are not available here")) }
    /// `submit_plan`: validated by the tool layer (`PlanInput::from_tool_input`). With `plan.skill` it completes a
    /// pending skill load (auto-approved for a harmless skill with no grants, else a card and `Held`). Without it, a
    /// general plan card. Never blocks: a pending card answers `Held`.
    async fn submit_plan(&self, _ctx: &AgentCtx, _plan: PlanInput) -> Result<ToolReply> { Ok(ToolReply::error("plans are not available here")) }
    /// [`AgentEnv::submit_plan`] with the agent's `if_no_answer` (what an approval timeout takes for a general plan,
    /// docs/specs/autonomy.md §5.2). The default ignores it.
    async fn submit_plan_with(&self, ctx: &AgentCtx, plan: PlanInput, _if_no_answer: mlc_protocol::decision::IfNoAnswer) -> Result<ToolReply> {
        self.submit_plan(ctx, plan).await
    }
    /// `ask_user`: a validated [`Form`]; posts the card and answers `Held` at once. The answers arrive later as a
    /// system input.
    async fn ask_user(&self, _ctx: &AgentCtx, _form: Form) -> Result<ToolReply> { Ok(ToolReply::error("questions are not available here")) }
    /// The form tier this agent's model may use (`Standard` for mid models, `Open` for strong ones).
    fn form_tier(&self) -> mlc_protocol::FormTier { mlc_protocol::FormTier::Open }
    /// The text of the loaded skills for the system prompt (the daemon verifies the pins first; `None` when there is
    /// none or a skill's files no longer match). Read once per turn and on every Claude Code (re)start.
    async fn loaded_skills_prompt(&self, _ctx: &AgentCtx) -> Option<String> { None }
    /// Shelf entries for the Claude Code route's change detection (a load changes the prompt).
    async fn loaded_skills(&self, _ctx: &AgentCtx) -> Vec<SkillEntry> { Vec::new() }

    /// Before a permission card is shown: is this signature denied, or exactly this (`subject`) already pending? (Anti-loop,
    /// section 7.)
    async fn peek_permission(&self, _ctx: &AgentCtx, _signature: &str, _subject: &PermissionSubject) -> PermissionPeek { PermissionPeek::Fresh }

    /// `send_files`: copy files and folders into the inbox of another agent of the project and tell it. Answers the line
    /// for the sender's chat in `ToolReply::parts`.
    async fn send_files(&self, _ctx: &AgentCtx, _req: mlc_protocol::SendFilesInput) -> Result<ToolReply> { Ok(ToolReply::error("sending files is not available here")) }
    /// `send_media`: validate (inside the working copy, not a secret, size cap), sniff and store the file; answers
    /// the attachment in `ToolReply::attachments`. Does not post a message.
    async fn send_media(&self, _ctx: &AgentCtx, _req: SendMediaInput) -> Result<ToolReply> { Ok(ToolReply::error("media is not available here")) }
    /// `convert_media`: ImageMagick, else sips, else ffmpeg; the result is stored like `send_media` and answered in
    /// `attachments`.
    async fn convert_media(&self, _ctx: &AgentCtx, _req: ConvertInput) -> Result<ToolReply> { Ok(ToolReply::error("media is not available here")) }
    /// Which converters exist (for the tool description and error texts).
    async fn media_tools(&self) -> MediaTools { MediaTools::default() }
    /// Store a file a model produced (`ChatEvent::Media`) and answer its attachment. The chat loop pushes it into
    /// the turn's message.
    async fn store_media(&self, _ctx: &AgentCtx, _media: GeneratedMedia) -> Result<Attachment> { Err(anyhow::anyhow!("media is not available here")) }

    // ── media in (docs/specs/capabilities.md §5) ──

    /// An attachment of the agent's category, ready for the model to read natively (converted and sized to the
    /// `mlc_protocol::media::MAX_INPUT_*` limits, `tokens` estimated).
    async fn attachment_media(&self, _ctx: &AgentCtx, _attachment: &Attachment) -> Result<MediaInput> {
        Err(anyhow::anyhow!("reading attachments is not available here"))
    }
    /// A file's bytes (`read_file` of an image, PDF or audio file), ready for the model like [`Self::attachment_media`].
    async fn prepare_media(&self, _ctx: &AgentCtx, _name: &str, _data: Vec<u8>) -> Result<MediaInput> {
        Err(anyhow::anyhow!("sending files to the model is not available here"))
    }
    /// Have a helper look at a file the model cannot read itself: the vision helper describes an image, PDF and office
    /// text is extracted, the audio helper transcribes.
    async fn perceive(&self, _ctx: &AgentCtx, _req: PerceiveRequest) -> Result<Perceived> {
        Err(anyhow::anyhow!("no helper can look at files here"))
    }
    /// The attachment behind a handle (`attachment:att_<12hex>`) of the agent's category, with its bytes.
    async fn attachment_by_handle(&self, _ctx: &AgentCtx, _handle: &str) -> Result<(Attachment, Vec<u8>)> {
        Err(anyhow::anyhow!("reading attachments is not available here"))
    }
    /// The attachment as a file the agent's backend can open (Claude Code's Read), under its inbox outside the
    /// working copy.
    async fn attachment_file(&self, _ctx: &AgentCtx, _attachment: &Attachment) -> Result<PathBuf> {
        Err(anyhow::anyhow!("reading attachments is not available here"))
    }
    /// Directories outside the working copy the agent's backend may read (its attachment inbox).
    async fn read_dirs(&self, _ctx: &AgentCtx) -> Vec<PathBuf> { Vec::new() }

    // ── usage (docs/specs/usage.md §3, §4) ──

    /// A meter the backend reported during a turn (`ChatEvent::Meter`, `AgentEvent::Meter`): the daemon books it for
    /// the agent's provider account and its spend.
    async fn record_meter(&self, _ctx: &AgentCtx, _meter: UsageMeter) {}
    /// A provider's limit was reached and the turn ended with a notice: the daemon holds the agent (and its account)
    /// until the reset, parks new messages and continues by itself.
    async fn limit_reached(&self, _ctx: &AgentCtx, _req: HoldRequest) {}
    /// Asked before each model step. `Some(notice)`: the agent's spend reached a cap; the step does not run and the
    /// turn ends with the notice ("Stopped at its $5.00 cap: $5.03 spent").
    async fn spend_check(&self, _ctx: &AgentCtx) -> Option<String> { None }
}

/// What the Chordinator asks of the harness ([`AgentEnv::coordinate`]).
/// Agents are named as people type them (`@name` or `name`).
#[derive(Clone, Debug, PartialEq)]
pub enum CoordinatorAction {
    /// Every agent of the project with its state and current task.
    Status,
    /// Bring an agent online (`/agent on`); `deliver`: a message of the
    /// project to hand it once online (each agent gets a message at most once).
    AgentOn { agent: String, deliver: Option<MessageId> },
    /// Hand the request being answered to a worker: `task` is the complete
    /// instruction, `memory` the records it should read first.
    Assign { agent: String, task: String, memory: Vec<MemoryId> },
    /// Add a schedule. `target`: `#channel`, `@agent` or `None` (system channel).
    ScheduleAdd { cron: String, command: String, target: Option<String>, label: String },
    ScheduleList,
    ScheduleRemove { id: u64 },
    // ── goals, nudges and subscriptions (docs/specs/autonomy.md §3.3, §8.1). No owner approval: they only send
    // messages, and the daemon rate-limits them (5-minute floor for coordinator-made watches). ──
    /// `goal_set{agent, goal, until?}`: give an agent a goal (turns it on); `until` in English.
    GoalSet { agent: String, goal: String, until: Option<String> },
    /// `goal_clear{agent}`.
    GoalClear { agent: String },
    /// `nudge_set{agent, every, message?}`: a check-in on a timetable (`every` in English, at least 5 minutes apart).
    NudgeSet { agent: String, every: String, message: Option<String> },
    /// `nudge_off{agent}`.
    NudgeOff { agent: String },
    /// `watch_list{agent?}`: goals, nudges and the coordinator's own subscriptions, in English.
    WatchList { agent: Option<String> },
    /// `nudge_agent{agent, text}`: a one-off tailored nudge, posted in the agent's room as @chordinator.
    NudgeAgent { agent: String, text: String },
    /// `watch_add{agent, on, note?}`: subscribe the coordinator itself to an event of an agent of its project
    /// (`WatchDo::TellCoordinator`).
    WatchAdd { agent: String, on: mlc_protocol::watch::WatchOn, note: Option<String> },
    /// `watch_rm{id}`.
    WatchRemove { id: u64 },
}

/// Result of [`AgentEnv::finish_merge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishedMerge {
    /// The branch's head afterwards.
    pub head: mlc_protocol::ChangesetId,
    /// The branch moved meanwhile and the result waits again: the new merge.
    pub waiting: Option<String>,
    /// Files of `waiting` that need a decision.
    pub conflicts: Vec<String>,
    /// The owner left this merge to the agent: the branch it lands on once it is finished and checked.
    pub land_on: Option<String>,
}

/// Result of [`AgentEnv::bring_branch`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BroughtIn {
    /// The branch that was merged in.
    pub from: String,
    /// The agent's uncommitted edits, committed first.
    pub saved: Option<ChangesetInfo>,
    /// The agent's branch had all of it already.
    pub up_to_date: bool,
    /// Files that are new or different in the working copy now, and files that are gone.
    pub files: Vec<String>,
    pub removed: Vec<String>,
    /// Files both sides had changed, combined line by line.
    pub combined: Vec<String>,
    /// The newest changes that came with it.
    pub changes: Vec<ChangesetInfo>,
    /// Nothing moved yet: files need a decision.
    pub waiting: Option<PendingMerge>,
    /// What the agent of that branch has not put on it yet.
    pub note: Option<String>,
}

/// Result of [`AgentEnv::plan_landing`].
#[derive(Clone, Debug, PartialEq)]
pub enum LandingPlan {
    /// The target has all of it already.
    Nothing,
    /// The target had moved, and what came from it needs the agent first: a decision, or a check of files that were
    /// combined line by line.
    First(Box<BroughtIn>),
    Ready(Landing),
}

/// The agent's branch, ready to land.
#[derive(Clone, Debug, PartialEq)]
pub struct Landing {
    pub branch: String,
    pub into: String,
    /// Files the target gets, and files that go from it.
    pub files: Vec<String>,
    pub removed: Vec<String>,
    pub decision: PolicyDecision,
}

/// Result of [`AgentEnv::land`].
#[derive(Clone, Debug, PartialEq)]
pub enum Landed {
    Done {
        change: ChangesetInfo,
        /// The command that takes it back.
        undo: String,
        /// How it gets into the owner's own folder.
        folder: String,
    },
    /// The target moved meanwhile: like [`LandingPlan::First`].
    First(Box<BroughtIn>),
}

/// Helper used by tools: a permission subject + policy answer → request.
pub(crate) fn new_permission_request(
    ctx: &AgentCtx,
    subject: PermissionSubject,
    reason: String,
    signature: String,
) -> PermissionRequest {
    PermissionRequest {
        id: mlc_protocol::PermissionId::new(),
        agent: ctx.agent,
        category: ctx.category,
        subject,
        reason,
        signature,
        resolution: PermissionResolution::Pending,
        created_ms: mlc_protocol::now_ms(),
        deadline_ms: None,
        recommended: None,
        decided_by_timeout: false,
    }
}

/// Local filesystem helpers backing the default `fs_*` methods.
///
/// Every helper resolves symlinks first ([`real_path`]) and opens the final,
/// resolved path with `O_NOFOLLOW`, so the file that is checked is the file
/// that is touched: a symlink planted in the workdir cannot redirect a read
/// or write to somewhere the caller did not authorize.
pub mod fs {
    use super::DirEntry;
    use anyhow::{Context, Result, bail};
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::path::{Component, Path, PathBuf};

    /// Maximum number of symlinks followed while resolving one path.
    const MAX_SYMLINK_HOPS: u32 = 40;

    /// Like `realpath(3)`, but the path does not have to exist: every existing
    /// prefix has its symlinks resolved, `.`/`..` are applied to the resolved
    /// path, and the missing tail is appended as-is. Relative paths are taken
    /// relative to the current directory. A symlink loop leaves the rest of
    /// the path unresolved.
    pub fn real_path(path: &Path) -> PathBuf {
        let start = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
        };
        let mut queue: VecDeque<OsString> = VecDeque::new();
        let mut out = PathBuf::from("/");
        push_components(&mut queue, &start, false);
        let mut hops = 0u32;
        let mut exists = true;
        while let Some(c) = queue.pop_front() {
            if c == "." {
                continue;
            }
            if c == ".." {
                out.pop();
                continue;
            }
            let cand = out.join(&c);
            if exists {
                match std::fs::symlink_metadata(&cand) {
                    Ok(m) if m.file_type().is_symlink() && hops < MAX_SYMLINK_HOPS => {
                        hops += 1;
                        if let Ok(target) = std::fs::read_link(&cand) {
                            if target.is_absolute() {
                                out = PathBuf::from("/");
                            }
                            push_components(&mut queue, &target, true);
                            continue;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => exists = false,
                }
            }
            out = cand;
        }
        out
    }

    fn push_components(queue: &mut VecDeque<OsString>, p: &Path, front: bool) {
        let parts: Vec<OsString> = p
            .components()
            .filter_map(|c| match c {
                Component::Normal(n) => Some(n.to_os_string()),
                Component::ParentDir => Some(OsString::from("..")),
                Component::CurDir => Some(OsString::from(".")),
                Component::RootDir | Component::Prefix(_) => None,
            })
            .collect();
        if front {
            for part in parts.into_iter().rev() {
                queue.push_front(part);
            }
        } else {
            queue.extend(parts);
        }
    }

    /// Open `real`, a path without links ([`real_path`]), and fail where a link has taken the place of one of its folders or of
    /// the file since: what was judged is what is opened. A new file needs its folders ([`make_parents`]).
    pub fn open_exact(real: &Path, write: bool) -> std::io::Result<std::fs::File> {
        // (Not to wait for the other end of a pipe that has the name of a file.)
        let flags = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK | if write { libc::O_WRONLY | libc::O_CREAT } else { libc::O_RDONLY };
        let file = open_at(real, flags)?;
        // Cut only now that it is known to be a file.
        if write && file.metadata()?.is_file() {
            file.set_len(0)?;
        }
        Ok(file)
    }

    #[cfg(target_os = "macos")]
    fn open_at(real: &Path, flags: libc::c_int) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        /// `<sys/fcntl.h>`: no link anywhere in the path.
        const O_NOFOLLOW_ANY: libc::c_int = 0x2000_0000;
        let write = flags & libc::O_WRONLY != 0;
        std::fs::OpenOptions::new().read(!write).write(write).create(write).truncate(false).custom_flags((flags & (libc::O_CLOEXEC | libc::O_NONBLOCK)) | O_NOFOLLOW_ANY).open(real)
    }

    /// Folder by folder: Linux has no such flag that every kernel and container knows.
    #[cfg(not(target_os = "macos"))]
    fn open_at(real: &Path, flags: libc::c_int) -> std::io::Result<std::fs::File> {
        let (dir, name) = parent_at(real, false)?;
        at(&dir, &name, flags)
    }

    #[cfg(not(target_os = "macos"))]
    fn at(dir: &std::fs::File, name: &std::ffi::OsStr, flags: libc::c_int) -> std::io::Result<std::fs::File> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(name.as_bytes())?;
        // SAFETY: `dir` is open and `name` ends with a zero byte; the descriptor that comes back belongs to nobody else.
        unsafe {
            match libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o666 as libc::c_uint) {
                -1 => Err(std::io::Error::last_os_error()),
                fd => Ok(std::fs::File::from_raw_fd(fd)),
            }
        }
    }

    /// The open folder `real` lies in, and its name there. `make`: a folder that is missing is made.
    #[cfg(not(target_os = "macos"))]
    fn parent_at(real: &Path, make: bool) -> std::io::Result<(std::fs::File, OsString)> {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        const FOLDER: libc::c_int = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not the full path of a file");
        let mut names: Vec<&std::ffi::OsStr> = Vec::new();
        for c in real.components() {
            match c {
                Component::RootDir => {}
                Component::Normal(n) => names.push(n),
                _ => return Err(invalid()),
            }
        }
        let last = names.pop().filter(|_| real.is_absolute()).ok_or_else(invalid)?.to_os_string();
        let mut dir = std::fs::OpenOptions::new().read(true).custom_flags(FOLDER).open("/")?;
        for name in names {
            dir = match at(&dir, name, FOLDER) {
                Err(e) if make && e.kind() == std::io::ErrorKind::NotFound => {
                    let c = std::ffi::CString::new(name.as_bytes())?;
                    // SAFETY: as in `at`. That another made it in the meantime is as good; the next line looks at what is there.
                    unsafe { libc::mkdirat(dir.as_raw_fd(), c.as_ptr(), 0o777) };
                    at(&dir, name, FOLDER)?
                }
                other => other?,
            };
        }
        Ok((dir, last))
    }

    /// Make the folders `real` lies in, through no link.
    fn make_parents(real: &Path) -> std::io::Result<()> {
        #[cfg(target_os = "macos")]
        return real.parent().map_or(Ok(()), std::fs::create_dir_all);
        #[cfg(not(target_os = "macos"))]
        parent_at(real, true).map(drop)
    }

    /// Read the file `path` resolves to.
    pub async fn read(path: &Path) -> Result<Vec<u8>> { read_exact(path, real_path(path)).await }

    /// Read the file at `real`, which `path` was found to lead to; an error when a link took its place since.
    pub async fn read_exact(path: &Path, real: PathBuf) -> Result<Vec<u8>> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            use std::io::Read;
            let mut f = open_exact(&real, false).with_context(|| format!("read {}", path.display()))?;
            let kind = f.metadata()?.file_type();
            if kind.is_dir() {
                bail!("read {}: is a directory", path.display());
            }
            // A pipe or a device (`/dev/zero`) has no end.
            if !kind.is_file() {
                bail!("read {}: is not a regular file", path.display());
            }
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).with_context(|| format!("read {}", path.display()))?;
            Ok(buf)
        })
        .await?
    }

    /// The size of the regular file `path` resolves to; `None` when there is none or it cannot be looked at.
    pub async fn size(path: &Path) -> Option<u64> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || std::fs::metadata(real_path(&path)).ok().filter(|m| m.is_file()).map(|m| m.len())).await.ok().flatten()
    }

    /// Write (create or truncate) the file `path` resolves to, creating parent dirs first.
    pub async fn write(path: &Path, data: &[u8]) -> Result<()> { write_exact(&real_path(path), data).await }

    /// Write (create or truncate) the file at `real`, a path without links, creating parent dirs first. Fails instead of
    /// following a symlink that was swapped in since the path was resolved and judged.
    pub async fn write_exact(real: &Path, data: &[u8]) -> Result<()> {
        let real = real.to_path_buf();
        let data = data.to_vec();
        tokio::task::spawn_blocking(move || -> Result<()> {
            use std::io::Write;
            make_parents(&real).with_context(|| format!("create the folder of {}", real.display()))?;
            let mut f = open_exact(&real, true).with_context(|| format!("write {}", real.display()))?;
            if !f.metadata()?.is_file() {
                bail!("write {}: is not a regular file", real.display());
            }
            f.write_all(&data).with_context(|| format!("write {}", real.display()))?;
            Ok(())
        })
        .await?
    }

    /// Sorted entries of the directory `path` resolves to (directories first).
    pub async fn list(path: &Path) -> Result<Vec<DirEntry>> {
        let real = real_path(path);
        let mut rd = tokio::fs::read_dir(&real).await.with_context(|| format!("list {}", path.display()))?;
        let mut out = Vec::new();
        while let Some(e) = rd.next_entry().await? {
            let meta = match e.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            out.push(DirEntry { name: e.file_name().to_string_lossy().into_owned(), is_dir: meta.is_dir(), size: meta.len() });
        }
        out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn local_fs_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a/b/c.txt");
        super::fs::write(&f, b"hi").await.unwrap();
        assert_eq!(super::fs::read(&f).await.unwrap(), b"hi");
        super::fs::write(&dir.path().join("z.txt"), b"z").await.unwrap();
        let entries = super::fs::list(dir.path()).await.unwrap();
        let names: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
        assert_eq!(names, [("a", true), ("z.txt", false)]);
        assert!(super::fs::read(&dir.path().join("missing")).await.is_err());
    }

    /// A folder that is swapped for a link after the path was judged leads nowhere.
    #[tokio::test]
    async fn a_link_swapped_in_after_the_check_is_not_followed() {
        use super::fs::{read_exact, real_path, write_exact};
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (work, out) = (base.join("work"), base.join("out"));
        std::fs::create_dir_all(work.join("a/b")).unwrap();
        std::fs::create_dir_all(out.join("b")).unwrap();
        std::fs::write(work.join("a/b/f"), "mine").unwrap();
        std::fs::write(out.join("b/f"), "theirs").unwrap();
        let (judged, new) = (real_path(&work.join("a/b/f")), real_path(&work.join("a/c/d/new")));
        // What a program of the agent does while the person looks at the card.
        std::fs::rename(work.join("a"), work.join("old")).unwrap();
        std::os::unix::fs::symlink(&out, work.join("a")).unwrap();
        assert!(write_exact(&judged, b"x").await.is_err());
        assert!(read_exact(&judged, judged.clone()).await.is_err());
        assert!(write_exact(&new, b"x").await.is_err());
        assert_eq!(std::fs::read_to_string(out.join("b/f")).unwrap(), "theirs");
        assert!(!out.join("c").exists(), "no folder is made there either");
        // The file itself, swapped.
        let one = work.join("one");
        std::os::unix::fs::symlink(out.join("b/f"), &one).unwrap();
        assert!(write_exact(&one, b"x").await.is_err());
        assert_eq!(std::fs::read_to_string(out.join("b/f")).unwrap(), "theirs");
    }

    /// The daemon reads for the agent: something without an end would fill its memory, or never answer.
    #[tokio::test]
    async fn only_regular_files_are_read_and_written() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        for p in [pipe.as_path(), std::path::Path::new("/dev/zero")] {
            let read = tokio::time::timeout(std::time::Duration::from_secs(5), super::fs::read(p)).await.expect("it waits for the other end");
            assert!(read.unwrap_err().to_string().contains("not a regular file"), "{p:?}");
        }
        let write = tokio::time::timeout(std::time::Duration::from_secs(5), super::fs::write(&pipe, b"x")).await.expect("it waits for the other end");
        assert!(write.is_err());
    }

    #[tokio::test]
    async fn the_size_of_a_file_is_known_without_reading_it() {
        use super::fs::size;
        let dir = tempfile::tempdir().unwrap();
        // A sparse file: big on paper, nothing on the disk.
        let big = dir.path().join("take1.mov");
        std::fs::File::create(&big).unwrap().set_len(350 * 1024 * 1024).unwrap();
        assert_eq!(size(&big).await, Some(350 * 1024 * 1024));
        std::os::unix::fs::symlink(&big, dir.path().join("link.mov")).unwrap();
        assert_eq!(size(&dir.path().join("link.mov")).await, Some(350 * 1024 * 1024), "through a link");
        assert_eq!(size(dir.path()).await, None, "a directory is not a file");
        assert_eq!(size(&dir.path().join("missing")).await, None);
    }

    #[test]
    fn real_path_resolves_symlinks_in_existing_prefixes() {
        use super::fs::real_path;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(base.join("outside/sub")).unwrap();
        std::fs::create_dir_all(base.join("work")).unwrap();
        std::os::unix::fs::symlink(base.join("outside"), base.join("work/k")).unwrap();
        std::os::unix::fs::symlink("../outside/sub/new.txt", base.join("work/dangling")).unwrap();
        // existing dir link + missing tail
        assert_eq!(real_path(&base.join("work/k/sub/x.txt")), base.join("outside/sub/x.txt"));
        // dangling link resolves to its (missing) target
        assert_eq!(real_path(&base.join("work/dangling")), base.join("outside/sub/new.txt"));
        // `..` after a link applies to the resolved path
        assert_eq!(real_path(&base.join("work/k/sub/../y")), base.join("outside/y"));
        // a non-canonical prefix (e.g. /var → /private/var on macOS) is resolved
        assert_eq!(real_path(dir.path()), base);
        // loops terminate
        std::os::unix::fs::symlink(base.join("work/loop"), base.join("work/loop")).unwrap();
        let _ = real_path(&base.join("work/loop/x"));
    }

    #[tokio::test]
    async fn default_check_write_and_fs_follow_resolved_paths() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(base.join("outside.txt"), "original").unwrap();
        std::os::unix::fs::symlink(base.join("outside.txt"), work.join("w")).unwrap();
        std::fs::write(work.join("real.txt"), "r").unwrap();
        std::os::unix::fs::symlink(work.join("real.txt"), work.join("inner")).unwrap();

        struct Nop;
        #[async_trait::async_trait]
        impl super::AgentEnv for Nop {
            fn emit(&self, _: mlc_protocol::Event) {}
            async fn history(&self, _: &super::AgentCtx, _: mlc_protocol::Room, _: u32) -> anyhow::Result<Vec<mlc_protocol::Message>> { Ok(vec![]) }
            async fn check_command(&self, _: &super::AgentCtx, _: &str) -> mlc_protocol::PolicyDecision { mlc_protocol::PolicyDecision::Allow }
            async fn request_permission(&self, _: mlc_protocol::PermissionRequest) -> mlc_protocol::PermissionResolution {
                mlc_protocol::PermissionResolution::Denied { reason: None }
            }
            async fn exec(&self, _: &super::AgentCtx, _: super::ExecRequest) -> anyhow::Result<super::ExecOutput> { unreachable!() }
            async fn search_symbols(&self, _: &super::AgentCtx, _: &str, _: u32) -> anyhow::Result<Vec<mlc_protocol::SymbolHit>> { Ok(vec![]) }
            async fn grep(&self, _: &super::AgentCtx, _: &str, _: u32) -> anyhow::Result<Vec<mlc_protocol::GrepHit>> { Ok(vec![]) }
            async fn repo_map(&self, _: &super::AgentCtx, _: u32, _: Option<&str>) -> anyhow::Result<(String, u32)> { Ok((String::new(), 0)) }
            async fn outline(&self, _: &super::AgentCtx, _: &str) -> anyhow::Result<Vec<mlc_protocol::SymbolHit>> { Ok(vec![]) }
            async fn list_channels(&self, _: &super::AgentCtx) -> anyhow::Result<Vec<super::ChannelListing>> { Ok(vec![]) }
            async fn post_message(&self, _: &super::AgentCtx, _: mlc_protocol::Room, _: &str) -> anyhow::Result<mlc_protocol::Message> { unreachable!() }
            async fn vcs_status(&self, _: &super::AgentCtx) -> anyhow::Result<Vec<mlc_protocol::FileChange>> { Ok(vec![]) }
            async fn vcs_diff(&self, _: &super::AgentCtx, _: Option<&str>) -> anyhow::Result<Vec<mlc_protocol::FileChange>> { Ok(vec![]) }
            async fn commit(&self, _: &super::AgentCtx, _: &str) -> anyhow::Result<Option<mlc_protocol::ChangesetInfo>> { Ok(None) }
            async fn delete_file(&self, _: &super::AgentCtx, _: &str) -> anyhow::Result<()> { Ok(()) }
        }
        let ctx = super::AgentCtx {
            agent: mlc_protocol::AgentId::new(),
            name: "a".into(),
            category: mlc_protocol::CategoryId::new(),
            room: mlc_protocol::Room::channel(mlc_protocol::ChannelId::new()),
            branch: "agent/a".into(),
            workdir: work.clone(),
            mode: mlc_protocol::PermissionMode::WorkspaceWrite,
        };
        use super::AgentEnv;
        // the link leaves the workdir: asks, and names the real target
        match Nop.check_write(&ctx, &work.join("w")).await {
            mlc_protocol::PolicyDecision::Ask { signature, .. } => assert!(signature.ends_with("outside.txt"), "{signature}"),
            d => panic!("expected Ask, got {d:?}"),
        }
        assert_eq!(Nop.check_write(&ctx, &work.join("inner")).await, mlc_protocol::PolicyDecision::Allow);
        assert_eq!(Nop.check_write(&ctx, &work.join("new/file.rs")).await, mlc_protocol::PolicyDecision::Allow);
        // writes through an in-workdir link update the target, keeping the link
        super::fs::write(&work.join("inner"), b"updated").await.unwrap();
        assert_eq!(std::fs::read_to_string(work.join("real.txt")).unwrap(), "updated");
        assert!(std::fs::symlink_metadata(work.join("inner")).unwrap().file_type().is_symlink());
        assert_eq!(super::fs::read(&work.join("inner")).await.unwrap(), b"updated");

        // bash `cwd`: judged where the command runs. A directory link out of
        // the workdir is not the workdir.
        std::fs::create_dir_all(base.join("elsewhere")).unwrap();
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), work.join("away")).unwrap();
        assert_eq!(Nop.check_command_in(&ctx, &work, "touch x").await, mlc_protocol::PolicyDecision::Allow);
        assert_eq!(Nop.check_command_in(&ctx, &work.join("sub"), "touch x").await, mlc_protocol::PolicyDecision::Allow);
        assert!(matches!(
            Nop.check_command_in(&ctx, &work.join("away"), "touch x").await,
            mlc_protocol::PolicyDecision::Ask { .. }
        ));
    }
}
