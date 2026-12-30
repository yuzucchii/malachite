//! # mlc-protocol — the Malachite contract
//!
//! Every other crate depends on this one; it depends on nothing internal.
//! It defines:
//! * [`ids`]   — strongly typed ULID ids.
//! * [`model`] — the domain: categories (= projects), text channels, forums,
//!   forum threads, messages made of [`model::Part`]s, agents, permissions,
//!   VCS and index summaries.
//! * [`rpc`]   — `Request` / `Response` / `Event` exchanged between the daemon
//!   (`mlcd`) and clients (CLI, GPUI app, MCP bridge).
//! * [`wire`]  — length‑prefixed JSON framing over a Unix socket.
//! * [`paths`] — on-disk locations (data dir, socket path).
//! * [`subzero`] — the sub-zero init system protocol (process supervision).
//! * [`memory`] — memory records and retrieval results.
//! * [`merge`] — merges waiting for decisions (per-file versions, who and why).
//! * Agentic UI (docs/specs/agentic-ui.md): [`lifecycle`] (online/offline
//!   agents), [`mention`] (`@name` parsing and delivery), [`routing`]
//!   (`routing.toml`), [`schedule`] + [`cron`] (sub-zero schedules),
//!   [`attachment`] (files on messages) and [`slash`] (composer commands).
//! * GUI port: [`manage`] (posts, messages, clearing, editing / removing and
//!   forking) and [`files`] (read-only project files for the explorer).
//! * [`appearance`] — the icons and colors a text channel can take instead of `#`
//!   (`Request::SetChannelIcon`).
//! * Updates (docs/specs/updates.md): [`build`] (what a binary is, capabilities, compatibility, the
//!   identity embedded in the file) and [`update`] (status types of the update service).
//!
//! * Providers and agent tuning (docs/specs/providers.md): [`providers`] (the catalog of about 135 providers),
//!   [`keys`] (API key slots), [`reasoning`] (model capabilities and effort levels), [`tuning`] (guardrail presets,
//!   fast mode, compaction, spawning, firing) and [`web`] (search and fetch for agents).
//! * Skills, plans and media (docs/specs/skills.md): [`skills`] (per-agent shelves of `SKILL.md` directories, scan
//!   results, grants, the hold texts), [`decision`] (plan / form / skill-grant cards the owner answers) and [`media`]
//!   (files, audio, video and images agents put into the chat, and the converter rules).
//! * Workflows: [`workflow`] (phases of focused tasks, one agent each, validated for clarity).
//! * Capabilities per model (docs/specs/capabilities.md): [`capability`] (what a model reads, makes and does, where
//!   each fact came from, what Malachite provides, and how each capability resolves for an agent).
//! * Autonomy (docs/specs/autonomy.md): [`when`] (plain-English times, re-exporting `mlc-when`), [`watch`] (goals,
//!   nudges, watches and the coordinator's subscriptions) and [`locks`] (blocked commands and what to do instead).
//! * Running turns (docs/specs/live-turn.md): [`timeline`] (where messages stand in a room, where a turn was cut by others'
//!   messages, and the one projection every view draws them with).
//! * The system underneath: [`process`] (does a process group still run?) and, on Linux, `machine` (how much memory
//!   there is for us).
//! * Disk space: [`storage`] (how much of what, the largest things, what may be cleaned).
//! * Usage (docs/specs/usage.md): [`usage`] (limit windows, tokens and dollars per provider account, spend per agent,
//!   holds until a limit resets, dollar caps).
//!
//! Changing anything here is a cross-team change: keep it additive.

pub mod appearance;
pub mod attachment;
pub mod build;
pub mod buildstore;
pub mod languages;
pub mod capability;
pub mod cron;
pub mod decision;
pub mod files;
pub mod files_sent;
pub mod history;
pub mod ids;
pub mod keys;
pub mod locks;
pub mod lifecycle;
#[cfg(target_os = "linux")]
pub mod machine;
pub mod manage;
pub mod media;
pub mod memory;
pub mod mcp;
pub mod mention;
pub mod merge;
pub mod model;
pub mod paths;
pub mod pragma;
#[cfg(unix)]
pub mod process;
pub mod providers;
pub mod reasoning;
pub mod routing;
pub mod rpc;
pub mod schedule;
#[cfg(target_os = "linux")]
pub mod service;
pub mod skills;
pub mod slash;
pub mod storage;
pub mod subzero;
pub mod timeline;
pub mod tuning;
pub mod update;
pub mod usage;
pub mod watch;
pub mod web;
pub mod when;
pub mod wire;
pub mod workflow;

pub use ids::*;
pub use memory::*;
pub use merge::*;
pub use model::*;
pub use rpc::*;
// Types named by `Request` / `Response` (the modules' functions stay qualified).
pub use attachment::{Attachment, AttachmentId, AttachmentKind, AttachmentSource};
pub use files::{FileContents, FileEntry};
pub use files_sent::{SendFilesInput, SentFiles};
pub use decision::{
    AnswerValue, Decision, DecisionAnswer, DecisionClass, DecisionKind, DecisionState, Form, FormAnswer, FormTier, PlanInput, PlanStep, Question, QuestionKind,
    SkillGrantCard,
};
pub use media::{
    ConvertInput, CutFile, MediaClass, MediaEngine, MediaTool, MediaTools, Region, RemoveBackgroundInput, RemoveBackgroundReport, SendMediaInput, Subject,
    SubjectPick,
};
pub use skills::{
    SkillCommand, SkillCommandInfo, SkillCommandKind, SkillDetail, SkillEntry, SkillFile, SkillFinding, SkillGrants, SkillInvocation, SkillOrigin, SkillRecord,
    SkillRisk, SkillScan, SkillSource, SkillState, SkillTransition,
};
pub use lifecycle::{AgentRef, AgentStatusEntry, AgentSwitch, Lifecycle, SwitchOutcome};
pub use build::{BuildInfo, Compat};
pub use languages::{LanguageCache, LanguageFolder, LanguagePreset, Languages, LanguagesRequest, PresetOrigin};
pub use buildstore::{AgentBuild, BuildEstimate, BuildLevel, BuildPolicy, BuildRule, BuildState, BuildStoreSettings, BuildsRequest, BuildsStatus};
pub use capability::{
    CapGroup, Capability, Carries, FactSource, HarnessServices, HelperChoice, HelperModel, NativeFact, NativeFacts, Resolution, ResolvedCap,
    ResolvedCapabilities,
};
pub use manage::{AgentPatch, ForkResult};
pub use keys::{CatalogSource, CatalogStatus, DetectedKey, ImportReport, KeyCheck, KeyId, KeySlot, KeySource, ProviderKeys, ProviderState, Reach};
pub use pragma::{PRAGMA, PragmaSettings, PragmaTurn, WorkflowRole, is_pragma};
pub use providers::{ProviderEntry, ProviderKind};
pub use reasoning::{FastCaps, FastKind, ModelCaps, ModelPrice, ReasoningCaps};
pub use tuning::{
    AgentMeta, AgentStats, AgentTuning, AskChild, ChildInfo, ChildReport, CompactTuning, CompactionPolicy, EffectiveTuning, Fired, GuardrailPreset, PresetSource,
    RoutePin, SavedFile, SpawnChild, SpawnLimits, Speed, StoredSummary, WebAvail,
};
pub use workflow::faults::{TaskAsk, TaskFault, TaskTry};
// (`Finding`, `Severity`, `Answer`, `Verdict` and `Act` stay in their modules: other crates have types of these names.)
pub use workflow::review::{FindingLine, FindingState, Ledger, LedgerItem, RequirementLine, RequirementState, ReviewState, TaskForm, TaskReport, TaskReview};
pub use workflow::steer::{PausedBy, Steer, TaskDecision, WorkflowAction, WorkflowPause};
pub use workflow::{
    OnFailure, PhaseSpec, PhaseState, PhaseStatus, ReviewSpec, TaskChange, TaskCheck, TaskRole, TaskSpec, TaskState, TaskStatus, TaskStep, WaitKind, WorkflowId, WorkflowSpec, WorkflowSpend,
    WorkflowState, WorkflowStatus, WorkflowWait,
};
pub use web::{FetchRequest, FetchedPage, SearchHit, SearchQuery, SearchResults, WebSource};
pub use mcp::{McpServer, McpServerStatus, McpState, McpToolInfo, McpTransport, valid_mcp_name};
pub use mention::{MentionOutcome, MentionedBy, PostResult};
pub use routing::RouteOutcome;
pub use storage::{
    AdviceAction, AutoClean, CleanItem, CleanPlan, CleanReport, CleanWhat, DiskSpace, KeptItem, KindSize, StorageAdvice, StorageCounting, StorageItem, StorageKind,
    StorageProject, StorageShare, StorageStatus,
};
pub use timeline::{Cut, Place, Pos, RoomPage};
pub use update::{ApplyWhen, ReleaseSummary, UpdateOutcome, UpdatePhase, UpdateSettings, UpdateStatus};
pub use usage::{
    AgentSpend, AgentUsage, CapScope, CostSource, HoldReason, LimitStatus, MeterSource, SpendCaps, UsageHold, UsageMeter, UsageReport, UsageStatus, UsageWindow,
};

/// Bumped on any incompatible wire change. Checked in `Request::Hello`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Milliseconds since the Unix epoch.
pub type Millis = u64;

/// Current time in [`Millis`].
pub fn now_ms() -> Millis {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A count with its word: `1 file`, `3 files`.
pub fn plural(n: usize, one: &str) -> String { if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") } }
