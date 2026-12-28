//! RPC between `mlcd` and its clients.
//!
//! Client → server: [`ClientFrame`] `{ id, request }`.
//! Server → client: [`ServerFrame::Response`] `{ id, result }` for each request,
//! and [`ServerFrame::Event`] pushed for every subscription the client holds.
//! Ids are chosen by the client and only need to be unique per connection.
//!
//! Responses not obvious from the variant names: `StopAgent`,
//! `SetPermissionMode`, `ResolvePermission`, `DeleteCategory`,
//! `DeleteChannel`, `CancelMessage`, `Logout`, `SetApiKey`, `SetSetting`,
//! `Unsubscribe` and `Shutdown` answer [`Response::Ok`]; `Reindex` answers
//! [`Response::IndexStats`]; `ExportGit` answers [`Response::Exported`]
//! (daemons older than that answer `Ok`). `GetSetting` for an unknown key
//! answers `Setting(None)`, which makes it a cheap liveness probe.

use crate::attachment::*;
use crate::ids::*;
use crate::lifecycle::*;
use crate::memory::*;
use crate::build::BuildInfo;
use crate::capability::{HarnessServices, ResolvedCapabilities};
use crate::keys::{CatalogStatus, ImportReport, KeyCheck, KeyId, ProviderState};
use crate::mention::PostResult;
use crate::update::{ApplyWhen, UpdateStatus};
use crate::usage::{CapScope, UsageReport, UsageStatus};
use crate::workflow::steer::WorkflowAction;
use crate::workflow::{WorkflowId, WorkflowSpec, WorkflowStatus};
use crate::merge::*;
use crate::media::MediaTools;
use crate::skills::{SkillCommandInfo, SkillDetail, SkillEntry};
use crate::storage::{CleanPlan, CleanReport, CleanWhat, StorageKind, StorageShare, StorageStatus};
use crate::model::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum Request {
    /// Must be the first request on a connection.
    Hello {
        protocol_version: u32,
        client: String,
        /// The client's identity (docs/specs/updates.md §3.4). Older clients leave it out.
        #[serde(default)]
        build: Option<BuildInfo>,
    },

    // ── subscriptions ──
    /// Receive `Event`s. `None` = all categories.
    Subscribe { category: Option<CategoryId> },
    Unsubscribe { category: Option<CategoryId> },

    // ── categories (projects) ──
    ListCategories,
    /// `root` must exist; the daemon creates the VCS repo + index for it.
    /// If `root` is a git repo, its HEAD is imported into the VCS.
    CreateCategory { name: String, root: PathBuf },
    RenameCategory { id: CategoryId, name: String },
    DeleteCategory { id: CategoryId },

    // ── channels / forums ──
    ListChannels { category: CategoryId },
    CreateChannel { category: CategoryId, name: String, kind: ChannelKind, topic: Option<String> },
    RenameChannel { id: ChannelId, name: String },
    /// Change the icon and/or the color of a text channel. A part left out (`None`) stays as it is,
    /// `Some(None)` brings back its default (the `#`, no color) and `Some(Some(name))` sets it, so a
    /// client sends only what its person changed. Names come from [`crate::appearance`]; only the names
    /// sent are checked (trimmed and lower-cased, blank = default), so a stored name this build doesn't
    /// know survives a change of the other part. A forum refuses: it keeps its own icon. Answers
    /// [`Response::Channel`] and publishes [`Event::ChannelUpserted`].
    SetChannelIcon {
        id: ChannelId,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "crate::manage::double_option")]
        icon: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "crate::manage::double_option")]
        color: Option<Option<String>>,
    },
    DeleteChannel { id: ChannelId },
    ListThreads { forum: ChannelId },
    CreateThread { forum: ChannelId, title: String, tags: Vec<String> },

    // ── messages ──
    /// Newest-last page of history. `before` = exclusive cursor.
    History { room: Room, before: Option<MessageId>, limit: u32 },
    /// A page with the turns that reach into it (docs/specs/live-turn.md §5; capability `live-turn.v1`). `before` = the
    /// [`crate::timeline::RoomPage::floor`] of the page after it, `None` = the newest page. Answers [`Response::RoomPage`].
    RoomPage { room: Room, before: Option<u64>, limit: u32 },
    /// Post as the human. If an agent lives in `room`, it receives the message.
    SendMessage { room: Room, text: String },
    /// Cancel the agent turn producing this message.
    CancelMessage { id: MessageId },

    // ── agents ──
    ListAgents { category: Option<CategoryId> },
    SpawnAgent { category: CategoryId, spec: AgentSpec, placement: AgentPlacement, initial_prompt: Option<String> },
    StopAgent { id: AgentId },
    SetPermissionMode { agent: AgentId, mode: PermissionMode },

    // ── permissions ──
    /// Pending (unresolved) permission requests only.
    ListPermissions { category: Option<CategoryId> },
    ResolvePermission { id: PermissionId, allow: bool, scope: PermissionScope, reason: Option<String> },
    /// Dry-run the policy for a command (CLI `mlc policy check`).
    CheckCommand { category: CategoryId, command: String },

    // ── tools (used by the MCP bridge for Claude Code agents) ──
    ListTools { agent: AgentId },
    InvokeTool { agent: AgentId, name: String, input: serde_json::Value },
    /// Claude Code `--permission-prompt-tool` bridge: may block until a human answers.
    AuthorizeTool { agent: AgentId, name: String, input: serde_json::Value },

    // ── code index ──
    SearchSymbols { category: CategoryId, query: String, limit: u32 },
    Grep { category: CategoryId, pattern: String, limit: u32 },
    RepoMap { category: CategoryId, budget_tokens: u32, focus: Option<String> },
    IndexStats { category: CategoryId },
    Reindex { category: CategoryId },

    // ── VCS ──
    Branches { category: CategoryId },
    Log { category: CategoryId, branch: Option<String>, limit: u32 },
    Diff { category: CategoryId, changeset: ChangesetId },
    /// Merge `branch` into `into` (default: "main"). Files that need a decision are
    /// listed in [`Response::Merged`]`::conflicts`; `into` does not move until they are decided.
    Merge { category: CategoryId, branch: String, into: Option<String> },
    /// Write `branch` (default "main") to the category root's git repo as a git commit
    /// on `malachite/<branch>`. Answers [`Response::Exported`].
    ExportGit { category: CategoryId, branch: Option<String> },

    // ── MCP servers (`crate::mcp`; capability `mcp.v1`; additive) ──
    /// Answers `McpServers`.
    McpServers,
    /// Add a server, or replace the one of that name, and connect. Answers `McpServers`.
    McpAdd { server: crate::mcp::McpServer },
    /// Answers `McpServers`.
    McpRemove { name: String },
    /// Switch a server on or off, or trust it. Answers `McpServers`.
    McpSet {
        name: String,
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        trust: Option<bool>,
    },
    /// Connect again and read the tools anew. Answers `McpServers`.
    McpRestart { name: String },

    // ── history import ──
    /// Copy the projects, threads and turns of a T3 Code database (`statev2.sqlite`, read only) into Malachite
    /// (`crate::history`). Answers [`Response::T3Imported`]. Capability `import.t3`.
    ImportT3 {
        source: PathBuf,
        #[serde(default)]
        path_map: Vec<crate::history::PathMap>,
        /// Create a project for a T3 root that no project has yet (when the directory exists).
        #[serde(default)]
        create_projects: bool,
        /// Only these T3 projects (by title, case-insensitive); empty = all.
        #[serde(default)]
        only: Vec<String>,
        /// Report what would be imported without writing anything.
        #[serde(default)]
        dry_run: bool,
    },
    /// Undo the last change on `branch` (default "main"). Answers [`Response::Undone`].
    /// Storage upkeep is automatic and has no request (docs/VCS_GC_PLAN.md §0).
    VcsUndo { category: CategoryId, branch: Option<String> },
    /// Branches deleted recently enough to be recovered. Answers [`Response::DeletedBranches`].
    DeletedBranches { category: CategoryId },
    /// Recreate a deleted branch at its last change. Answers [`Response::BranchRecovered`].
    RecoverBranch { category: CategoryId, name: String },
    /// What a commit by the person would contain: the files of the project folder that differ from what the
    /// person last committed, as added, modified and deleted. `branch` (default "main") is the branch it would
    /// go on. Reads the folder, never writes it. Answers [`Response::FolderChanges`].
    VcsStatus { category: CategoryId, branch: Option<String> },
    /// Commit the person's own changes in the project folder onto `branch` (default "main"), authored by the
    /// person, with `message`. `paths` (relative to the project folder, a folder stands for the files under it)
    /// limit what is committed; empty means every change. Only the person's own changes are recorded: what agents
    /// merged meanwhile is kept, and a file both sides changed waits for a decision instead of being overwritten.
    /// Reads the folder, never writes it. Answers [`Response::PersonCommitted`]; publishes [`Event::Committed`].
    VcsCommit { category: CategoryId, branch: Option<String>, message: String, paths: Vec<String> },
    /// Bring `main` and the git branch that goes with it to the same state now, and say where they stand
    /// (docs/specs/git-sync.md). mlcd does it by itself when one of them moves. `follow` says which git branch goes
    /// with `main` from now on. Answers [`Response::GitSynced`].
    SyncGit {
        category: CategoryId,
        #[serde(default)]
        follow: Option<GitFollow>,
    },

    // ── a hub (docs/specs/remotes.md): a project can belong to one at `https://<hub>/<owner>/<project>` ──
    /// Keep the access token for the hub at `url`; an empty one forgets it. It is never readable back. Answers `Ok`.
    HubLogin { url: String, token: String },
    /// Get the project at `url` into the new or empty folder `root`, which becomes a git repository whose branch goes
    /// with `main` ([`Request::SyncGit`]). Answers [`Response::Category`].
    CloneCategory { url: String, root: PathBuf },
    /// The project on a hub that `category` belongs to. `url`: from now on this one, `""` none. Answers
    /// [`Response::Remote`].
    Remote {
        category: CategoryId,
        #[serde(default)]
        url: Option<String>,
    },
    /// Move `branch` on the hub to `changeset`. Without `force` nothing is dropped that the hub has, and nothing comes
    /// back that somebody dropped there ([`ErrorCode::Dropped`]). When it is there already only the `signature` is new.
    /// Answers [`Response::Pushed`].
    Push {
        category: CategoryId,
        branch: String,
        changeset: ChangesetId,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        signature: Option<Signature>,
    },
    /// Get `branch` of the hub, which is `hub/<branch>` here, and merge it into the one of the same name. Refused with
    /// [`ErrorCode::Dropped`] when the hub has dropped history that is still here. With `force` ours becomes what the
    /// hub has. Answers [`Response::Pulled`].
    Pull {
        category: CategoryId,
        branch: String,
        #[serde(default)]
        force: bool,
    },

    // ── auth / models ──
    AuthStatus,
    /// Starts an OAuth flow. Returns `Response::AuthUrl`; completion is pushed
    /// as `Event::AuthChanged`.
    Login { provider: ProviderId },
    Logout { provider: ProviderId },
    /// Store an API key for a provider without subscription OAuth (xAI, custom
    /// OpenAI-compatible providers). An empty `key` removes it. Answers `Ok`;
    /// the new state is pushed as `Event::AuthChanged`. Keys are never
    /// readable back. (Older daemons accept the same thing as
    /// `SetSetting { key: "auth.api_key.<provider>", value: "<key>" }`.)
    SetApiKey { provider: ProviderId, key: String },
    ListModels { provider: Option<ProviderId> },

    // ── providers, keys and the catalog (docs/specs/providers.md §3–§6) ──
    /// Every provider of the catalog (about 135) plus the gateway, the search providers, the ChatGPT sign-in, the
    /// claude CLI and custom endpoints, each with its key slots and how it is reached. Providers that only make
    /// images, audio or video are left out unless `include_non_chat`. Answers [`Response::Providers`].
    ListProviders {
        #[serde(default)]
        include_non_chat: bool,
    },
    /// Store an API key as a slot of `provider`. `slot` `None` creates one named from `label` (the first key of a
    /// provider is `default`); an existing slot is replaced. `activate` makes it the active slot (the first key always
    /// is). Answers `Ok`; the new state is pushed as [`Event::ProviderChanged`]. The key is never readable back.
    SetKey {
        provider: ProviderId,
        #[serde(default)]
        slot: Option<KeyId>,
        #[serde(default)]
        label: Option<String>,
        key: String,
        #[serde(default)]
        activate: bool,
    },
    /// Delete a slot (stored keys only; environment and shell-file keys are not Malachite's to delete).
    RemoveKey { provider: ProviderId, slot: KeyId },
    /// Make a slot the one requests use. Answers `Ok`.
    UseKey { provider: ProviderId, slot: KeyId },
    /// Ask the provider whether the key works (a cheap authenticated call: OpenRouter `/key`, `/models` elsewhere).
    /// `slot` `None`: the active one. Answers [`Response::KeyChecked`] and records the result on the slot.
    TestKey {
        provider: ProviderId,
        #[serde(default)]
        slot: Option<KeyId>,
    },
    /// Another API root for a provider (`Some(None)` clears it).
    SetProviderConfig {
        provider: ProviderId,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "crate::manage::double_option")]
        base_url: Option<Option<String>>,
    },
    /// Copy keys found in the environment or the user's shell files into Malachite's store. Empty `vars`: all of them.
    /// Answers [`Response::Imported`].
    ImportDetectedKeys {
        #[serde(default)]
        vars: Vec<String>,
    },
    /// Switch the use of a key found in the environment or a shell file on or off for one provider (`providers.<slug>.use_shell_key`).
    /// Answers `Ok`; the new state is pushed as [`Event::ProviderChanged`].
    UseDetectedKey { provider: ProviderId, enabled: bool },
    /// Fetch OpenRouter's provider and model lists now (public, anonymous). Answers [`Response::Catalog`].
    RefreshCatalog,

    // ── agents: letting go, summaries (docs/specs/providers.md §8, §9, §11) ──
    /// Let an agent go: it stops, its room and history stay readable, its branch stays, and it cannot be brought
    /// online until [`Request::RehireAgent`]. Answers `Ok`; the agent is pushed as [`Event::AgentUpserted`] with
    /// `meta.fired` set.
    FireAgent {
        agent: AgentId,
        #[serde(default)]
        reason: Option<String>,
    },
    RehireAgent { agent: AgentId },
    /// Summarize this agent's earlier conversation now (the same as automatic compaction at its threshold; the
    /// conversation itself is never deleted). Named for what it does to the model's view, not for storage upkeep.
    SummarizeAgent { agent: AgentId },

    // ── workflows: phases of focused tasks ──
    /// Start a workflow in a project: the spec is validated (`WorkflowSpec::validate`, a vague one is refused with a
    /// message that says what a good one looks like), the first phase's agents start, the next phase starts when
    /// every task of the previous one has finished. `owner` is the agent that asked (`None`: a person). Answers
    /// [`Response::Workflow`]; progress is pushed as [`Event::WorkflowChanged`].
    StartWorkflow {
        category: CategoryId,
        spec: WorkflowSpec,
        #[serde(default)]
        owner: Option<AgentId>,
    },
    /// Workflows of one project, or of all. Answers [`Response::Workflows`].
    ListWorkflows {
        #[serde(default)]
        category: Option<CategoryId>,
    },
    /// Stop a running workflow: its running tasks are cancelled and later phases never start. Answers `Ok`.
    CancelWorkflow { id: WorkflowId },
    /// Pause, resume, limit a running workflow, or decide one of its tasks. Answers [`Response::Workflow`].
    SteerWorkflow { id: WorkflowId, action: WorkflowAction },

    // ── sub-zero (proxied by mlcd to the init system) ──
    /// Forwarded verbatim to sub-zero. Answers [`Response::Subzero`].
    Subzero { request: crate::subzero::SzRequest },

    // ── misc ──
    /// Opaque UI state blob persisted by the daemon (widget layout etc.).
    GetSetting { key: String },
    SetSetting { key: String, value: serde_json::Value },
    Shutdown,

    // ── memory (docs/specs/memory-retrieval.md; additive) ──
    /// Fuzzy search over the searchable tier of `category` (if any) plus the
    /// global tier. One result group per query; at most `limit` (0 = 10, max 10)
    /// hits each. `current` is the record the caller works from (graph
    /// proximity and ancestry rank higher). Answers [`Response::MemoryResults`].
    MemorySearch { category: Option<CategoryId>, queries: Vec<String>, limit: u32, current: Option<MemoryId> },
    /// The full record. Answers [`Response::MemoryRecord`].
    MemoryGet { id: MemoryId },
    /// Write a record as the human (no review needed). Answers [`Response::MemoryRecord`].
    MemoryWrite { record: NewMemory },
    /// The review queue of `category` plus the global tier (`None` = the global
    /// tier only): agent-written searchable records not yet accepted. First
    /// accepts `accept` (clears `needs_review`) and rejects `reject` (deletes
    /// them; only records still awaiting review can be rejected). Answers
    /// [`Response::MemoryRecords`] with what is still waiting, oldest first.
    MemoryReview { category: Option<CategoryId>, accept: Vec<MemoryId>, reject: Vec<MemoryId> },
    /// Propose alias-map entries from decision titles and change messages of
    /// `category` (or every project). Writes `memory/aliases.proposed.toml`
    /// for the user to merge; never touches `aliases.toml`. Answers
    /// [`Response::MemoryAliasProposal`].
    MemorySeedAliases { category: Option<CategoryId> },
    /// Records an agent's current session has already received. Answers [`Response::MemoryIds`].
    MemorySeen { agent: AgentId },
    // ── merge decisions (docs/VCS_FINGERPRINT_PLAN.md §6; see `crate::merge`) ──
    /// Merges of the category waiting for decisions, oldest first. Answers [`Response::PendingMerges`].
    PendingMerges { category: CategoryId },
    /// One pending merge with its files. Answers [`Response::PendingMerge`].
    Conflicts { category: CategoryId, merge: String },
    /// Decide a file of a pending merge (or take the decision back), recording why.
    /// Answers [`Response::PendingMerge`] and publishes [`Event::MergeResolved`].
    ResolveFile { category: CategoryId, merge: String, path: String, pick: ConflictChoice, why: String },
    /// The contents of one version of a conflicted file ("show code"; the only request that
    /// returns contents for a conflict). Answers [`Response::VersionContents`].
    ShowVersion { category: CategoryId, merge: String, path: String, candidate: CandidateRef },
    /// Land a merge whose files are all decided. Answers [`Response::Merged`]; if the target
    /// moved meanwhile, the result may wait again (`Merged::merge`).
    FinishMerge { category: CategoryId, merge: String },
    /// Abandon a pending merge; the target branch is untouched. Answers `Ok`.
    AbortMerge { category: CategoryId, merge: String },
    /// One conflicted file, conflict by conflict (settle them with `ConflictChoice::Parts`). Answers
    /// [`Response::ConflictParts`]. Needs `caps::MERGE_SETTLE_V1`, like the next two.
    ConflictParts { category: CategoryId, merge: String, path: String },
    /// Leave a pending merge to an agent: it decides what is still open (decisions already taken stay) and lands it.
    /// `agent`: one that works on either branch of the merge; `None` picks it. Answers [`Response::MergeSettling`].
    SettleMerge { category: CategoryId, merge: String, agent: Option<AgentRef> },
    /// A version's text from byte `offset` on, up to `MAX_VERSION_PIECE`: nothing of a long file is out of reach.
    /// `truncated` says that more follows (go on at `offset` + the length of the text). Answers
    /// [`Response::VersionContents`].
    VersionText { category: CategoryId, merge: String, path: String, candidate: CandidateRef, offset: u64 },
    /// What a pending merge changes on its target in the files both sides changed: those decided so far, and those
    /// combined on their own. Answers [`Response::Diff`].
    MergeResult { category: CategoryId, merge: String },
    /// Branches with work that `into` (default `main`) does not have, newest first, and how merging each would go.
    /// Nothing moves. `branch`: only this one, or what the waiting merge with this id brings. An empty list when `into`
    /// has all of it and there is no more to say (`note`, `settling`). Answers [`Response::MergeableBranches`].
    MergeableBranches { category: CategoryId, into: Option<String>, branch: Option<String> },
    /// Undo the one step that brought `branch` (default `main`) to `change` (an id or a unique prefix) with a new change
    /// that takes it out again, also when more landed since. Answers [`Response::Undone`].
    UndoChange { category: CategoryId, branch: Option<String>, change: String },

    // ── agentic UI (docs/specs/agentic-ui.md; additive) ──
    /// Bring an agent online (start it if offline, retry if in error). `deliver`: a
    /// message that mentioned it while it was offline, delivered once it is online
    /// (the "Bring online" button). Answers [`Response::AgentSwitched`].
    AgentOn {
        agent: AgentRef,
        #[serde(default)]
        deliver: Option<MessageId>,
    },
    /// Take an agent offline; its record, working copy and branch stay. A busy agent
    /// is only stopped with `confirm_busy` (else `SwitchOutcome::NeedsConfirm`, nothing
    /// changes); `@chordinator` is refused. Answers [`Response::AgentSwitched`].
    AgentOff {
        agent: AgentRef,
        #[serde(default)]
        confirm_busy: bool,
    },
    /// Every agent of `category` (`None` = all) with lifecycle state and current task,
    /// busy first. Answers [`Response::AgentStatuses`].
    AgentStatus { category: Option<CategoryId> },
    /// Post as the human: mentions are routed (or the routing rule applies) and
    /// `attachments` (from `AddAttachment`) are added as parts. The message is kept
    /// whatever happens to its mentions. Answers [`Response::Posted`].
    PostMessage {
        room: Room,
        text: String,
        #[serde(default)]
        attachments: Vec<AttachmentId>,
    },
    /// Store a file to attach (size limit: setting `attachments.max_bytes`).
    /// Answers [`Response::Attachment`].
    AddAttachment { category: CategoryId, source: AttachmentSource },
    /// Where a stored attachment's content is, for rendering or saving. Answers
    /// [`Response::AttachmentFile`].
    ReadAttachment { id: AttachmentId },

    // ── room and agent management (GUI port; additive) ──
    /// Rename a forum post. Answers [`Response::Thread`]; publishes `ThreadUpserted`.
    RenameThread { id: ThreadId, title: String },
    /// Delete a forum post with its messages and the agents that live in it (stopped,
    /// records and working copies removed, branches kept). Answers `Ok`; publishes
    /// `AgentRemoved` for each agent, then `ThreadDeleted`.
    DeleteThread { id: ThreadId },
    /// Delete one message. A streaming message is cancelled first; permission requests
    /// it raised are denied. Agents' backend context is not rewritten. Answers `Ok`;
    /// publishes `MessageDeleted`.
    DeleteMessage { id: MessageId },
    /// Delete every message of a room. Running turns of the room's agents are cancelled,
    /// their pending permissions denied and their backend sessions reset, so the next
    /// turn starts from an empty conversation. Answers `Ok`; publishes `RoomCleared`.
    ClearRoom { room: Room },
    /// Change an agent's name, provider, model or reasoning effort. Refused while it is
    /// busy (`Conflict`). A resident agent is restarted on the new spec; its record,
    /// working copy, branch and history stay. Changing the provider resets the backend
    /// session. `@chordinator` can't be renamed; names are unique per project by
    /// `mention::handle`. Answers [`Response::Agent`]; publishes `AgentUpserted`.
    UpdateAgent { id: AgentId, patch: crate::manage::AgentPatch },
    /// Remove an agent: stop it, delete its record and working copy. Its branch stays.
    /// `@chordinator` is refused. Answers `Ok`; publishes `AgentRemoved`.
    RemoveAgent { id: AgentId },
    /// Copy a conversation: messages up to and including `through` (all when `None`)
    /// get new ids in `into` (an existing room) or in a new sibling room named
    /// `<name>-fork` / `<title> (fork)`. With `agents`, the room's agents (or only
    /// `only_agent`) are copied too (same spec, unique names) and authorship is
    /// remapped to the copies. Reasoning and pending permission cards are dropped,
    /// streaming messages are copied as complete. Answers [`Response::Forked`].
    ForkRoom {
        room: Room,
        #[serde(default)]
        through: Option<MessageId>,
        #[serde(default)]
        into: Option<Room>,
        #[serde(default = "default_true")]
        agents: bool,
        #[serde(default)]
        only_agent: Option<AgentId>,
    },

    // ── project files, read-only (GUI port; additive) ──
    /// Every file of the project on `branch` (`None` = `main`), sorted by path.
    /// Answers [`Response::Files`].
    ListFiles {
        category: CategoryId,
        #[serde(default)]
        branch: Option<String>,
    },
    /// One file (see [`crate::files::contents_from_bytes`] for the binary / cap rules).
    /// `path` is project-relative; absolute paths, `..` and secret locations are
    /// refused. Answers [`Response::FileContents`].
    ReadFile {
        category: CategoryId,
        path: String,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        max_bytes: Option<u64>,
    },
    /// Symbols defined in one file, in source order. Answers [`Response::Symbols`].
    Outline { category: CategoryId, path: String },

    // ── updates and restarts (docs/specs/updates.md §7.3, §8; capability `updates.v1` / `quiesce`) ──
    /// Where the update service is. Answers [`Response::Update`].
    UpdateStatus,
    /// Ask the feed now. Answers [`Response::Update`]; `Unavailable` when no feed is configured.
    UpdateCheck,
    /// Download and verify the available release. Answers [`Response::Update`].
    UpdateDownload,
    /// Switch to the staged release (sub-zero does the work; see `SzRequest::ActivateRelease`). Answers
    /// [`Response::Update`] with phase `Applying`.
    UpdateApply { when: ApplyWhen },
    /// Go back to the previous release. Answers [`Response::Update`].
    UpdateRollback,
    /// Stop a running check or download. Answers [`Response::Update`].
    UpdateCancel,
    /// Stop accepting new human sends, agent turns and scheduled deliveries (refused with `Unavailable`), and
    /// wait until no agent turn runs or `deadline_ms` passes. Answers [`Response::Quiesced`].
    Quiesce { deadline_ms: u64 },
    /// Leave the quiesced state. Answers `Ok`.
    Resume,

    // ── skills, plans and media (docs/specs/skills.md; capabilities `skills.v1`, `plan.v1`, `media.v1`; additive) ──
    /// An agent's shelf, in name order. Answers [`Response::Skills`].
    SkillList { agent: AgentId },
    /// One skill with its scan, body, files, plan and history. Answers [`Response::SkillDetail`].
    SkillShow { agent: AgentId, name: String },
    /// Copy skills from a git URL / `owner/repo` / a folder of the agent's working copy onto its shelf and scan
    /// them (nothing runs). `subdir` picks one directory of a repository (default: every `SKILL.md` found, at most
    /// `skills::MAX_SKILLS_PER_SOURCE`). With `load`, a load is requested for each result that is not blocked
    /// (same as `SkillLoad`). Long: the daemon runs it detached. Answers [`Response::Skills`] (the new entries);
    /// publishes `SkillsChanged`.
    SkillInstall {
        agent: AgentId,
        source: String,
        #[serde(default)]
        subdir: Option<String>,
        #[serde(default)]
        load: bool,
    },
    /// Ask for the skill to be loaded: `Scanned -> Proposed` (or `Denied -> Proposed`: the owner starts it again).
    /// The agent is told to `submit_plan`. Loading is irreversible once the plan is approved. Refused (`Conflict`)
    /// when the skill is blocked, held or loaded. Answers [`Response::Skill`].
    SkillLoad { agent: AgentId, name: String },
    /// Override the block of a harmful skill: `typed` must equal the skill's name exactly (the UI asks the owner to
    /// type it). Logged on the record. Moves `Blocked -> Scanned`; the load still needs a plan and an owner card.
    /// Answers [`Response::Skill`].
    SkillOverride { agent: AgentId, name: String, typed: String },
    /// Take a skill off the shelf (files too). Refused (`Conflict`) for a loaded skill: it cannot be unloaded, make a
    /// new agent. A pending card of the skill expires. Answers `Ok`; publishes `SkillsChanged`.
    SkillRemove { agent: AgentId, name: String },
    /// Commands of the agent's loaded skills (the composer's `/skill:command` list). Answers [`Response::SkillCommands`].
    SkillCommands { agent: AgentId },
    /// Cards (plans, forms, skill grants) of `agent`, or of `category`, or all (`None`/`None`), newest last.
    /// Answers [`Response::OwnerDecisions`].
    ListDecisions {
        #[serde(default)]
        category: Option<CategoryId>,
        #[serde(default)]
        agent: Option<AgentId>,
        #[serde(default)]
        pending_only: bool,
    },
    /// Answer a card. A pending card only (`Conflict` otherwise); a form's answers are checked
    /// (`Form::check_answers`, `BadRequest` with the message); a skill grant can only narrow its request. The agent
    /// receives the outcome as a system input and resumes. Answers [`Response::OwnerDecision`]; publishes
    /// `DecisionChanged` (and `SkillsChanged` for a skill grant).
    AnswerDecision { id: DecisionId, answer: crate::decision::DecisionAnswer },
    /// Which converters (ImageMagick, sips, ffmpeg) this machine has. Answers [`Response::MediaTools`].
    MediaTools,

    // ── capabilities per model (docs/specs/capabilities.md §7; capability `capabilities.v1`; additive) ──
    /// What Malachite itself can provide right now (search, helpers, PDF text, image maker, browser, spawning).
    /// Answers [`Response::HarnessServices`].
    HarnessServices,
    /// Resolve the capabilities of `model` of `provider`. With `agent`, the daemon applies that agent's route
    /// adjustments (disallowed backend tools, browser, spawning). Answers [`Response::Capabilities`].
    ResolveCapabilities {
        provider: ProviderId,
        model: String,
        #[serde(default)]
        agent: Option<AgentId>,
    },

    // ── usage (docs/specs/usage.md §3; capability `usage.v1`; additive) ──
    /// Limits per provider account, spend, holds and caps. With `agent`, `agents` lists only that agent.
    /// Answers [`Response::Usage`].
    UsageStatus {
        #[serde(default)]
        agent: Option<AgentId>,
    },
    /// Ask the providers for fresh numbers where they offer them (OpenRouter `/key`): all, or one. Answers
    /// [`Response::Usage`].
    RefreshUsage {
        #[serde(default)]
        provider: Option<ProviderId>,
    },
    /// End a hold now and continue: `agent`'s, or every hold of `provider`'s account. A provider that still refuses
    /// holds it again. Answers `Ok`.
    ResumeHold {
        #[serde(default)]
        agent: Option<AgentId>,
        #[serde(default)]
        provider: Option<ProviderId>,
    },
    /// End a hold without continuing (same targets as `ResumeHold`): queued messages stay posted but are not
    /// delivered. Answers `Ok`.
    CancelHold {
        #[serde(default)]
        agent: Option<AgentId>,
        #[serde(default)]
        provider: Option<ProviderId>,
    },
    /// Set a dollar cap, or clear it (`None`). Answers `Ok`.
    SetSpendCap {
        scope: CapScope,
        #[serde(default)]
        micro_usd: Option<u64>,
    },
    /// Pause subscription agents when a window reaches its warning, or `at_pct` percent when set. Answers `Ok`.
    SetPauseOnWarning {
        on: bool,
        #[serde(default)]
        at_pct: Option<u8>,
    },

    // ── watches, goals and nudges (docs/specs/autonomy.md §2.2, §3; capability `watch.v1`; additive) ──
    /// Add a watch. `until`: when it ends, in English ("tomorrow at 6pm"). A Goal or Nudge replaces the agent's old
    /// one. Answers `Watch`.
    WatchAdd {
        agent: AgentRef,
        on: crate::watch::WatchOn,
        action: crate::watch::WatchDo,
        kind: crate::watch::WatchKind,
        #[serde(default)]
        goal: Option<String>,
        #[serde(default)]
        until: Option<String>,
    },
    /// Watches of a project or of one agent (both `None`: every watch). Answers `Watches`.
    WatchList {
        #[serde(default)]
        category: Option<CategoryId>,
        #[serde(default)]
        agent: Option<AgentRef>,
    },
    /// Answers `Ok`.
    WatchRemove { id: crate::watch::WatchId },
    /// Answers `Watch`.
    WatchPause { id: crate::watch::WatchId },
    /// Answers `Watch` (a goal paused for no progress starts again with its stall count at 0).
    WatchResume { id: crate::watch::WatchId },
    /// `/goal @agent <text> [until <when>]`: store the goal, deliver it at once, turn the agent on. Answers `Watch`.
    GoalSet {
        agent: AgentRef,
        text: String,
        #[serde(default)]
        until: Option<String>,
    },
    /// `/goal clear @agent`. Answers `Ok` (also when there was none).
    GoalClear { agent: AgentRef },
    /// `/nudge @agent <when> ["message"]`: `every` in English (`None`: every 10 minutes). Answers `Watch`.
    NudgeSet {
        agent: AgentRef,
        #[serde(default)]
        every: Option<String>,
        #[serde(default)]
        message: Option<String>,
    },
    /// `/nudge @agent off`. Answers `Ok`.
    NudgeOff { agent: AgentRef },

    // ── blocked commands and pre-approvals (autonomy.md §4.4; capability `policy.edit.v1`; additive) ──
    /// Answers `Policy`.
    GetPolicy,
    /// Replace the owner's `[[block]]` tables and `[defaults] unblocked` (validated; written to `policy.toml` with
    /// comments kept; takes effect at once). Answers `Policy`.
    SetBlocks { blocks: Vec<crate::locks::Block>, unblocked: Vec<String> },
    /// Answers `Approvals`.
    ListApprovals,
    /// Approve a command signature ahead of time. Answers `Approvals`.
    AddApproval {
        scope: PermissionScope,
        #[serde(default)]
        agent: Option<AgentRef>,
        #[serde(default)]
        category: Option<CategoryId>,
        signature: String,
    },
    /// Answers `Approvals`.
    RevokeApproval { approval: crate::locks::ApprovalEntry },

    // ── approval timeouts (autonomy.md §5; capability `approvals.timeout.v1`; additive) ──
    /// "Wait for me": remove the deadline of one prompt. Answers `Ok`.
    WaitForMe { prompt: crate::decision::PromptRef },

    // ── Google: turning an API on (docs/specs/gemini.md §17; capability `google-enable-api.v1`; additive) ──
    /// The owner asks to turn the Vertex AI API on in the signed-in row's project, with their own Google sign-in
    /// (Service Usage `services.enable`, then the operation is followed for up to about 2 minutes). Only
    /// `hosted:google-cloud` (and `hosted:google-adk`, which uses its sign-in). Never sent for an agent. Answers
    /// [`Response::ApiEnabled`].
    EnableProviderApi { provider: ProviderId },

    // ── disk space (`crate::storage`; capability `storage.v1`; additive) ──
    /// How much disk space Malachite uses and what for. Answers at once with what is known ([`Response::Storage`]) and
    /// looks at what changed in the background; `StorageChanged` says how far it is. With `refresh`, also when the last
    /// look was a moment ago.
    Storage {
        #[serde(default)]
        refresh: bool,
    },
    /// Who holds it: each agent's and project's share with the largest things, of one kind or of all, in one project or
    /// in all. From the last look. Answers [`Response::StorageShares`].
    StorageDetail {
        #[serde(default)]
        kind: Option<StorageKind>,
        #[serde(default)]
        category: Option<CategoryId>,
    },
    /// The list of what would go and how much it frees (nothing goes). `agents` empty: everybody's. Answers
    /// [`Response::CleanPlan`].
    PlanCleaning {
        what: Vec<CleanWhat>,
        #[serde(default)]
        agents: Vec<AgentId>,
    },
    /// The owner said yes to a list: remove these items of it (`items` empty: all). Each is checked again right before it
    /// goes. Answers [`Response::Cleaned`].
    CleanStorage {
        plan: String,
        #[serde(default)]
        items: Vec<u32>,
    },
    // ── the builds of agents on the disk (docs/specs/build-store.md; capability `builds.v1`; additive) ──
    /// Answers [`Response::Builds`]. The settings are written with `SetSetting` (`storage.builds.*`).
    Builds(crate::buildstore::BuildsRequest),
    /// Answers [`Response::Languages`].
    Languages(crate::languages::LanguagesRequest),
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "data")]
// `Update` carries a whole `UpdateStatus` (an answer to rare requests, never in a hot path): boxing it would touch
// every consumer for no gain.
#[allow(clippy::large_enum_variant)]
pub enum Response {
    Ok,
    Hello {
        protocol_version: u32,
        daemon_version: String,
        /// The daemon's identity, with `caps` and `store_schema` filled. Older daemons leave it out.
        #[serde(default)]
        build: Option<BuildInfo>,
    },
    Categories(Vec<Category>),
    Category(Category),
    Channels(Vec<Channel>),
    Channel(Channel),
    /// Answer to the update requests.
    Update(UpdateStatus),
    /// Answer to `Quiesce`: agents still busy when it returned, and how long it waited.
    Quiesced { busy_agents: u32, waited_ms: u64 },
    Threads(Vec<ForumThread>),
    Thread(ForumThread),
    Messages(Vec<Message>),
    Message(Message),
    Agents(Vec<AgentInfo>),
    Agent(AgentInfo),
    Permissions(Vec<PermissionRequest>),
    Decision(PolicyDecision),
    Tools(Vec<ToolDef>),
    ToolOutput(ToolOutput),
    /// Answer to `AuthorizeTool`. `updated_input` lets the harness rewrite input.
    Authorization { allow: bool, message: Option<String>, updated_input: Option<serde_json::Value> },
    Symbols(Vec<SymbolHit>),
    GrepHits(Vec<GrepHit>),
    RepoMap { text: String, tokens: u32 },
    IndexStats(IndexStats),
    Branches(Vec<BranchInfo>),
    Log(Vec<ChangesetInfo>),
    Diff(Vec<FileChange>),
    /// `head`: the target's head (unchanged while `conflicts`, the files waiting for a
    /// decision, is non-empty). `merge`: the pending merge holding them (`Conflicts`).
    Merged {
        head: ChangesetId,
        conflicts: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge: Option<String>,
    },
    /// Answer to `ExportGit`: the git commit sha and the ref it was written to
    /// (e.g. `refs/heads/malachite/main`).
    Exported { sha: String, git_ref: String },
    McpServers(Vec<crate::mcp::McpServerStatus>),
    /// Answer to `ImportT3`.
    T3Imported(crate::history::T3ImportReport),
    AuthStatus(Vec<AuthStatus>),
    AuthUrl { url: String },
    Models(Vec<ModelInfo>),
    Providers(Vec<ProviderState>),
    Workflow(WorkflowStatus),
    Workflows(Vec<WorkflowStatus>),
    KeyChecked(KeyCheck),
    Imported(ImportReport),
    Catalog(CatalogStatus),
    Setting(Option<serde_json::Value>),
    /// Answer to `VcsUndo`: the branch's head after the undo.
    Undone { head: ChangesetInfo },
    DeletedBranches(Vec<DeletedBranch>),
    BranchRecovered(BranchInfo),
    /// Answer to `VcsStatus`.
    FolderChanges(FolderChanges),
    /// Answer to `VcsCommit`.
    PersonCommitted(PersonCommit),
    /// Answer to `SyncGit`.
    GitSynced(GitSync),
    /// Answer to `Remote`: the address of the project on its hub.
    Remote(Option<String>),
    /// Answer to `Push`: the hub's branch went from `old` to `new`, and `changes` were sent.
    Pushed {
        old: ChangesetId,
        new: ChangesetId,
        changes: u32,
        /// What only the hub had is gone there.
        dropped: bool,
        /// The hub did not accept the signature: it does not know the key, for example.
        unverified: bool,
    },
    /// Answer to `Pull`: our branch went from `old` to `new`, and `changes` came. Ours lost `dropped` that only it had.
    /// `conflicts` and `merge` are as in `Merged`: it waits for decisions, and nothing has moved.
    Pulled {
        old: ChangesetId,
        new: ChangesetId,
        changes: u32,
        dropped: u32,
        conflicts: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge: Option<String>,
    },
    Subzero(crate::subzero::SzResponse),

    // ── memory (additive) ──
    MemoryResults(MemorySearchResult),
    MemoryRecord(MemoryRecord),
    /// `path` of the written proposal and how many entries it proposes.
    MemoryAliasProposal { path: PathBuf, entries: u32 },
    MemoryIds(Vec<MemoryId>),
    MemoryRecords(Vec<MemoryRecord>),
    // ── merge decisions ──
    PendingMerges(Vec<PendingMerge>),
    PendingMerge(PendingMerge),
    VersionContents(VersionContents),
    ConflictParts(ConflictParts),
    MergeSettling(MergeSettling),
    MergeableBranches(Vec<MergeableBranch>),
    // ── agentic UI ──
    AgentSwitched(AgentSwitch),
    AgentStatuses(Vec<AgentStatusEntry>),
    Posted(PostResult),
    Attachment(Attachment),
    /// The stored file (on this machine) and its size.
    AttachmentFile { path: PathBuf, size: u64 },
    // ── GUI port ──
    Forked(crate::manage::ForkResult),
    Files(Vec<crate::files::FileEntry>),
    FileContents(crate::files::FileContents),
    /// Skills (docs/specs/skills.md; additive).
    Skills(Vec<SkillEntry>),
    Skill(SkillEntry),
    SkillDetail(Box<SkillDetail>),
    SkillCommands(Vec<SkillCommandInfo>),
    /// A card the owner answers (plan, form, skill grant). Not `Decision`: that one is the policy's.
    OwnerDecision(crate::decision::Decision),
    OwnerDecisions(Vec<crate::decision::Decision>),
    MediaTools(MediaTools),
    /// Answer to `HarnessServices` (docs/specs/capabilities.md §2.2).
    HarnessServices(HarnessServices),
    /// Answer to `ResolveCapabilities`: one item per capability, in display order.
    Capabilities(ResolvedCapabilities),
    /// Answer to `UsageStatus` and `RefreshUsage` (docs/specs/usage.md §3).
    Usage(UsageStatus),
    // ── autonomy (docs/specs/autonomy.md; additive) ──
    Watch(crate::watch::Watch),
    Watches(Vec<crate::watch::Watch>),
    Policy(crate::locks::PolicyView),
    Approvals(Vec<crate::locks::ApprovalEntry>),
    /// Answer to `EnableProviderApi`.
    ApiEnabled(crate::keys::ApiEnable),
    /// Answer to `Request::RoomPage`.
    RoomPage(crate::timeline::RoomPage),
    // ── disk space (additive) ──
    Storage(StorageStatus),
    StorageShares(Vec<StorageShare>),
    CleanPlan(CleanPlan),
    Cleaned(CleanReport),
    /// Answer to `Request::Builds`.
    Builds(crate::buildstore::BuildsStatus),
    /// Answer to `Request::Languages`.
    Languages(crate::languages::Languages),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "event", content = "data")]
// `UpdateChanged` carries a whole `UpdateStatus` (it is rare and never in a hot path): boxing it would touch every
// consumer for no gain.
#[allow(clippy::large_enum_variant)]
pub enum Event {
    CategoryUpserted(Category),
    CategoryDeleted { id: CategoryId },
    ChannelUpserted(Channel),
    ChannelDeleted { id: ChannelId, category: CategoryId },
    ThreadUpserted(ForumThread),

    /// A new message (possibly `Streaming`).
    MessageCreated(Message),
    MessageDelta { id: MessageId, category: CategoryId, room: Room, delta: PartDelta },
    MessageFinished { id: MessageId, category: CategoryId, room: Room, status: MessageStatus },

    AgentUpserted(AgentInfo),
    AgentRemoved { id: AgentId, category: CategoryId },

    PermissionRequested(PermissionRequest),
    PermissionResolved(PermissionRequest),

    Committed { category: CategoryId, changeset: ChangesetInfo },
    IndexUpdated { category: CategoryId, stats: IndexStats },
    AuthChanged(AuthStatus),
    /// A provider's keys, routing or reachability changed (the whole new state).
    ProviderChanged(ProviderState),
    /// The OpenRouter provider/model lists were refreshed.
    CatalogChanged(CatalogStatus),

    /// Forwarded from sub-zero (process lifecycle, enforcement, budget, UI builds).
    Subzero(crate::subzero::SzEvent),

    /// A workflow started, moved to its next phase, had a task change or finished (the whole new status).
    WorkflowChanged(WorkflowStatus),

    /// The update service changed (check, download, staged, applying, outcome). Global, not per category.
    UpdateChanged(UpdateStatus),

    /// The server dropped events for this client because it was too slow;
    /// the client should refetch state.
    Lagged { skipped: u64 },

    // ── merge decisions ──
    /// A merge started waiting for decisions, or a question was asked about one of its files.
    MergePending { category: CategoryId, merge: PendingMerge },
    /// A file of a pending merge was decided (or its decision taken back).
    MergeResolved { category: CategoryId, merge: PendingMerge, path: String },
    /// A pending merge is over: `landed` is the target's new head, `None` when it was
    /// abandoned or superseded (a new `MergePending` follows then).
    MergeFinished { category: CategoryId, merge: String, into: String, landed: Option<ChangesetInfo> },

    // ── room management (GUI port) ──
    /// A forum post and its messages are gone.
    ThreadDeleted { id: ThreadId, forum: ChannelId, category: CategoryId },
    /// One message is gone.
    MessageDeleted { id: MessageId, category: CategoryId, room: Room },
    /// Every message of a room is gone (the room itself stays).
    RoomCleared { category: CategoryId, room: Room },

    // ── skills, plans and media (additive) ──
    /// An agent's whole shelf changed (install, scan, plan, hold, load, remove). Replaces what a client knows.
    SkillsChanged { agent: AgentId, category: CategoryId, skills: Vec<SkillEntry> },
    /// A card was created, answered, or expired (the whole card). Cards are per agent; see `Part::Decision`.
    DecisionChanged(crate::decision::Decision),

    // ── usage (docs/specs/usage.md §3; additive) ──
    /// A provider account's meter changed. Global (no category). Sent only to clients whose `Hello` lists `usage.v1`:
    /// an older client would drop the connection on a variant it does not know.
    UsageChanged(UsageReport),

    // ── watches (docs/specs/autonomy.md §2.2; additive) ──
    // Sent only to clients whose `Hello` lists `watch.v1`.
    /// A watch was added or changed (the whole watch).
    WatchChanged(crate::watch::Watch),
    WatchRemoved { id: crate::watch::WatchId, category: CategoryId },
    /// A watch fired: `what` says what it did, in English ("nudged @kitsune: Step done…").
    WatchFired { id: crate::watch::WatchId, agent: AgentId, category: CategoryId, what: String },

    // ── running turns (docs/specs/live-turn.md; additive) ──
    /// The running turn `id` goes on below another message: apply with [`crate::timeline::Place::apply_cut`]. Sent only to
    /// clients whose `Hello` lists `live-turn.v1`: before the `MessageCreated` of the message it makes way for, or after
    /// the `MessageFinished` of the turn it moves under.
    MessageCut { id: MessageId, category: CategoryId, room: Room, keep: usize, cut: crate::timeline::Cut },

    // ── disk space (`crate::storage`; additive) ──
    /// The numbers changed, also while they are being counted. Global. Sent only to clients whose `Hello` lists
    /// `storage.v1`.
    StorageChanged(StorageStatus),

    // ── settings (additive) ──
    /// Somebody wrote this setting (`Request::SetSetting`: the app, the terminal, another window). Who shows it asks for it;
    /// the value is not said. Global. Sent only to clients whose `Hello` lists `setting-changed.v1`. Never of an API key,
    /// which is `AuthChanged`.
    SettingChanged { key: String },
}

impl Event {
    /// Category this event belongs to, for subscription filtering.
    pub fn category(&self) -> Option<CategoryId> {
        Some(match self {
            Event::CategoryUpserted(c) => c.id,
            Event::CategoryDeleted { id } => *id,
            Event::ChannelUpserted(c) => c.category,
            Event::ChannelDeleted { category, .. } => *category,
            Event::ThreadUpserted(t) => t.category,
            Event::MessageCreated(m) => m.category,
            Event::MessageDelta { category, .. } => *category,
            Event::MessageFinished { category, .. } | Event::MessageCut { category, .. } => *category,
            Event::AgentUpserted(a) => a.category,
            Event::AgentRemoved { category, .. } => *category,
            Event::PermissionRequested(p) | Event::PermissionResolved(p) => p.category,
            Event::Committed { category, .. } => *category,
            Event::IndexUpdated { category, .. } => *category,
            Event::MergePending { category, .. }
            | Event::MergeResolved { category, .. }
            | Event::MergeFinished { category, .. } => *category,
            Event::ThreadDeleted { category, .. }
            | Event::MessageDeleted { category, .. }
            | Event::RoomCleared { category, .. } => *category,
            Event::WorkflowChanged(w) => w.category,
            Event::SkillsChanged { category, .. } => *category,
            Event::DecisionChanged(d) => d.category,
            Event::AuthChanged(_) | Event::ProviderChanged(_) | Event::CatalogChanged(_) | Event::Subzero(_) | Event::Lagged { .. } | Event::UpdateChanged(_) => return None,
            Event::UsageChanged(_) | Event::StorageChanged(_) | Event::SettingChanged { .. } => return None,
            Event::WatchChanged(w) => w.category,
            Event::WatchRemoved { category, .. } | Event::WatchFired { category, .. } => *category,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    NotFound,
    Conflict,
    /// The hub has dropped history of a branch that ours still has. Only a `Push` or a `Pull` with `force` goes on.
    Dropped,
    Unauthorized,
    PermissionDenied,
    Unavailable,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
}

impl RpcError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self { Self { code, message: message.into() } }
    pub fn not_found(what: impl std::fmt::Display) -> Self { Self::new(ErrorCode::NotFound, format!("{what} not found")) }
    pub fn bad_request(m: impl Into<String>) -> Self { Self::new(ErrorCode::BadRequest, m) }
    pub fn internal(m: impl std::fmt::Display) -> Self { Self::new(ErrorCode::Internal, m.to_string()) }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClientFrame {
    pub id: u64,
    pub request: Request,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ServerFrame {
    Response { id: u64, result: Result<Response, RpcError> },
    Event { event: Event },
}

/// Most paths `FolderChanges` lists per kind; the counts are always exact.
pub const FOLDER_CHANGES_LISTED: usize = 1000;
/// Longest commit message `VcsCommit` accepts, in bytes.
pub const COMMIT_MESSAGE_MAX: usize = 20_000;

/// What a commit by the person would contain (`Request::VcsStatus`): the project folder against what the person
/// last committed. The lists hold at most [`FOLDER_CHANGES_LISTED`] sorted paths each, the counts are exact.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FolderChanges {
    /// The branch a commit would go on.
    pub branch: String,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub added_count: u32,
    pub modified_count: u32,
    pub deleted_count: u32,
    /// A list was cut at [`FOLDER_CHANGES_LISTED`].
    #[serde(default)]
    pub truncated: bool,
    /// Changed in the folder, and also changed on the branch since the person's last commit: the two sides are
    /// combined where they can be, and wait for a decision otherwise. Cut like the other lists.
    #[serde(default)]
    pub shared: Vec<String>,
    /// Files left out of the comparison because they are too large or cannot be read.
    #[serde(default)]
    pub skipped: u32,
    /// An earlier commit of the person is not on the branch (it waits for a decision, or was undone).
    #[serde(default)]
    pub earlier_missing: bool,
    /// The merge that holds that earlier commit back, when one waits (`mlc vcs conflicts`).
    #[serde(default)]
    pub waiting_merge: Option<String>,
}

impl FolderChanges {
    pub fn total(&self) -> u32 {
        self.added_count.saturating_add(self.modified_count).saturating_add(self.deleted_count)
    }
}

/// The outcome of `Request::VcsCommit`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PersonCommit {
    pub branch: String,
    /// The person's changes were recorded. `false`: the folder had nothing new to commit.
    pub committed: bool,
    /// The change now at the head of `branch`. `None` when nothing was committed, or when files wait for a decision.
    #[serde(default)]
    pub landed: Option<ChangesetInfo>,
    /// What the person committed, by kind of change.
    pub added: u32,
    pub modified: u32,
    pub deleted: u32,
    /// Files the person and someone else both changed that need a decision; while any waits, nothing reached `branch`.
    #[serde(default)]
    pub waiting: Vec<String>,
    /// The waiting merge (`mlc vcs conflicts`).
    #[serde(default)]
    pub merge: Option<String>,
}

/// Which branch of the project's git repository goes with `main` (`Request::SyncGit`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GitFollow {
    /// The one that did, else the one that was checked out when the project was made.
    On,
    Branch { name: String },
    /// None: git and `main` go their own ways.
    Off,
}

/// Where `main` and the project's git repository stand.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitSync {
    /// The git branch that goes with `main`. None: the folder is no git repository, or the person switched it off.
    pub branch: Option<String>,
    /// Why one of them does not have what is new on the other yet, in words for the person. None: they are the same.
    #[serde(default)]
    pub waits: Option<String>,
    /// Commits in git clash with `main`: this merge has to be settled first.
    #[serde(default)]
    pub merge: Option<String>,
}

#[cfg(test)]
mod additive_tests {
    use super::*;
    use crate::mention::MentionOutcome;
    use crate::routing::RouteOutcome;
    use crate::subzero::*;

    #[test]
    fn subzero_proxy_roundtrips() {
        let f = ClientFrame { id: 3, request: Request::Subzero { request: SzRequest::ListProcs { owner: Some(ProcOwner::Ui) } } };
        let j = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<ClientFrame>(&j).unwrap(), f);
        let r = ServerFrame::Response { id: 3, result: Ok(Response::Subzero(SzResponse::Ok)) };
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<ServerFrame>(&j).unwrap(), r);
        let r = ServerFrame::Response {
            id: 4,
            result: Ok(Response::DeletedBranches(vec![DeletedBranch {
                name: "agent/x".into(),
                deleted_ms: 1,
                owner: None,
                last_change: None,
            }])),
        };
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<ServerFrame>(&j).unwrap(), r);
    }

    #[test]
    fn merge_requests_are_additive() {
        // Older daemons answer `Merged` without `merge`; it reads as `None`.
        let mut v = serde_json::to_value(Response::Merged { head: ChangesetId::NULL, conflicts: vec![], merge: Some("m".into()) }).unwrap();
        v["data"].as_object_mut().unwrap().remove("merge");
        let Response::Merged { merge, .. } = serde_json::from_value::<Response>(v).unwrap() else { panic!("not Merged") };
        assert_eq!(merge, None);
        // A landed merge serializes exactly as before.
        let r = Response::Merged { head: ChangesetId::NULL, conflicts: vec![], merge: None };
        assert!(serde_json::to_value(&r).unwrap()["data"].get("merge").is_none());
        let f = ClientFrame {
            id: 2,
            request: Request::ResolveFile {
                category: CategoryId::new(),
                merge: "0123456789abcdef".into(),
                path: "src/a.rs".into(),
                pick: ConflictChoice::Change { change: "ab12".into() },
                why: "theirs supersedes".into(),
            },
        };
        let j = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<ClientFrame>(&j).unwrap(), f);
        let e = Event::MergeFinished { category: CategoryId::new(), merge: "x".into(), into: "main".into(), landed: None };
        assert!(e.category().is_some());
    }

    #[test]
    fn agentic_ui_requests_are_additive() {
        // Optional fields may be left out by older senders.
        let r: Request = serde_json::from_value(serde_json::json!({
            "op": "agent_on", "agent": { "type": "id", "id": AgentId::new() }
        }))
        .unwrap();
        assert!(matches!(r, Request::AgentOn { deliver: None, .. }));
        let r: Request = serde_json::from_value(serde_json::json!({
            "op": "agent_off", "agent": { "type": "name", "category": CategoryId::new(), "name": "planner" }
        }))
        .unwrap();
        assert!(matches!(r, Request::AgentOff { confirm_busy: false, .. }));
        let room = Room::channel(ChannelId::new());
        let r: Request = serde_json::from_value(serde_json::json!({ "op": "post_message", "room": room, "text": "hi" })).unwrap();
        assert!(matches!(r, Request::PostMessage { ref attachments, .. } if attachments.is_empty()));
        for req in [
            Request::AgentStatus { category: None },
            Request::AddAttachment { category: CategoryId::new(), source: AttachmentSource::Path { path: "/tmp/a.png".into() } },
            Request::ReadAttachment { id: AttachmentId::parse(&"0f".repeat(32)).unwrap() },
            Request::Subzero { request: SzRequest::ScheduleDelivered { upto: 4 } },
        ] {
            let f = ClientFrame { id: 9, request: req };
            let j = serde_json::to_string(&f).unwrap();
            assert_eq!(serde_json::from_str::<ClientFrame>(&j).unwrap(), f);
        }
        let msg = Message {
            id: MessageId::new(),
            category: CategoryId::new(),
            room,
            author: Author::Human,
            created_ms: 1,
            parts: vec![Part::Attachment {
                attachment: Attachment {
                    id: AttachmentId::parse(&"0f".repeat(32)).unwrap(),
                    name: "shot.png".into(),
                    size: 3,
                    mime: "image/png".into(),
                    kind: AttachmentKind::Image,
                    language: None,
                },
            }],
            status: MessageStatus::Complete,
            place: Default::default(),
        };
        let posted = Response::Posted(PostResult {
            message: msg,
            mentions: vec![
                MentionOutcome::Unknown { name: "nobody".into(), error: "no agent named @nobody in this project".into() },
            ],
            route: RouteOutcome::Addressed,
        });
        let f = ServerFrame::Response { id: 9, result: Ok(posted) };
        let j = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<ServerFrame>(&j).unwrap(), f);
    }

    #[test]
    fn gui_port_requests_are_additive() {
        use crate::files::{FileContents, FileEntry};
        use crate::manage::{AgentPatch, ForkResult};
        let room = Room::channel(ChannelId::new());
        // Optional fields may be left out.
        let r: Request = serde_json::from_value(serde_json::json!({ "op": "fork_room", "room": room })).unwrap();
        assert!(matches!(r, Request::ForkRoom { through: None, into: None, agents: true, only_agent: None, .. }));
        let cat = CategoryId::new();
        let r: Request = serde_json::from_value(serde_json::json!({ "op": "list_files", "category": cat })).unwrap();
        assert!(matches!(r, Request::ListFiles { branch: None, .. }));
        let r: Request = serde_json::from_value(serde_json::json!({ "op": "read_file", "category": cat, "path": "a.rs" })).unwrap();
        assert!(matches!(r, Request::ReadFile { branch: None, max_bytes: None, .. }));
        for req in [
            Request::RenameThread { id: ThreadId::new(), title: "t".into() },
            Request::DeleteThread { id: ThreadId::new() },
            Request::DeleteMessage { id: MessageId::new() },
            Request::ClearRoom { room },
            Request::UpdateAgent {
                id: AgentId::new(),
                patch: AgentPatch { model: Some("m".into()), reasoning_effort: Some(None), ..Default::default() },
            },
            Request::RemoveAgent { id: AgentId::new() },
            Request::ForkRoom { room, through: Some(MessageId::new()), into: None, agents: false, only_agent: None },
            Request::ListFiles { category: cat, branch: Some("agent/x".into()) },
            Request::ReadFile { category: cat, path: "src/a.rs".into(), branch: None, max_bytes: Some(10) },
            Request::Outline { category: cat, path: "src/a.rs".into() },
        ] {
            let f = ClientFrame { id: 5, request: req };
            let j = serde_json::to_string(&f).unwrap();
            assert_eq!(serde_json::from_str::<ClientFrame>(&j).unwrap(), f);
        }
        for resp in [
            Response::Forked(ForkResult { room, agents: vec![(AgentId::new(), AgentId::new())], copied: 3 }),
            Response::Files(vec![FileEntry { path: "a.rs".into(), size: Some(1) }, FileEntry { path: "b".into(), size: None }]),
            Response::FileContents(FileContents { path: "a.rs".into(), branch: None, text: Some("x".into()), size: 1, truncated: false }),
        ] {
            let f = ServerFrame::Response { id: 5, result: Ok(resp) };
            let j = serde_json::to_string(&f).unwrap();
            assert_eq!(serde_json::from_str::<ServerFrame>(&j).unwrap(), f);
        }
        for ev in [
            Event::ThreadDeleted { id: ThreadId::new(), forum: ChannelId::new(), category: cat },
            Event::MessageDeleted { id: MessageId::new(), category: cat, room },
            Event::RoomCleared { category: cat, room },
        ] {
            assert_eq!(ev.category(), Some(cat));
            let f = ServerFrame::Event { event: ev };
            let j = serde_json::to_string(&f).unwrap();
            assert_eq!(serde_json::from_str::<ServerFrame>(&j).unwrap(), f);
        }
    }

    #[test]
    fn channel_icons_are_additive() {
        let cat = CategoryId::new();
        let mut ch = Channel {
            id: ChannelId::new(),
            category: cat,
            name: "general".into(),
            kind: ChannelKind::Text,
            topic: None,
            position: 0,
            created_ms: 1,
            icon: None,
            icon_color: None,
        };
        // A default channel serializes exactly as before the fields existed...
        let mut v = serde_json::to_value(&ch).unwrap();
        assert!(v.get("icon").is_none() && v.get("icon_color").is_none(), "{v}");
        // ...and an older daemon's channel (no such fields) reads as the default.
        assert_eq!(serde_json::from_value::<Channel>(v.clone()).unwrap(), ch);
        ch.icon = Some("rocket-launch".into());
        ch.icon_color = Some("teal".into());
        v = serde_json::to_value(&ch).unwrap();
        assert_eq!(v["icon"], "rocket-launch");
        assert_eq!(v["icon_color"], "teal");
        assert_eq!(serde_json::from_value::<Channel>(v).unwrap(), ch);
        // The request is a patch: left out = keep, `null` = back to the default, a name = set. The three
        // must stay apart on the wire and survive a round trip.
        let keep = serde_json::json!({ "op": "set_channel_icon", "id": ch.id });
        let r: Request = serde_json::from_value(keep.clone()).unwrap();
        assert_eq!(r, Request::SetChannelIcon { id: ch.id, icon: None, color: None });
        assert_eq!(serde_json::to_value(&r).unwrap(), keep, "nothing to say is not sent");
        let reset = serde_json::json!({ "op": "set_channel_icon", "id": ch.id, "icon": null, "color": "teal" });
        let r: Request = serde_json::from_value(reset.clone()).unwrap();
        assert_eq!(r, Request::SetChannelIcon { id: ch.id, icon: Some(None), color: Some(Some("teal".into())) });
        assert_eq!(serde_json::to_value(&r).unwrap(), reset, "a reset is a `null`, not a missing field");
        for req in [
            Request::SetChannelIcon { id: ch.id, icon: Some(Some("bug".into())), color: Some(Some("red".into())) },
            Request::SetChannelIcon { id: ch.id, icon: Some(None), color: Some(None) },
            Request::SetChannelIcon { id: ch.id, icon: None, color: Some(None) },
            Request::SetChannelIcon { id: ch.id, icon: Some(Some("star".into())), color: None },
        ] {
            let f = ClientFrame { id: 6, request: req };
            let j = serde_json::to_string(&f).unwrap();
            assert_eq!(serde_json::from_str::<ClientFrame>(&j).unwrap(), f);
        }
        let f = ServerFrame::Event { event: Event::ChannelUpserted(ch.clone()) };
        let j = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<ServerFrame>(&j).unwrap(), f);
    }
}
