//! Domain model shared by daemon, CLI and UI.
//!
//! Discord-like shape, deliberately simplified:
//! ```text
//! Category (= project, owns a root dir, a VCS repo and a code index)
//! ├── # text-channel        ← one agent (or humans) talk here
//! ├── ▤ forum               ← each post is a ForumThread; agents often get one each
//! │   ├── thread "fix flaky test"
//! │   └── thread "port parser"
//! └── ...
//! ```
//! Any agent may *read* every channel/thread of its own category (never other
//! categories). Messages are made of typed [`Part`]s so the UI can render
//! reasoning, tool calls, diffs and permission prompts natively.

use crate::ids::*;
use crate::timeline::Place;
use crate::Millis;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// ───────────────────────────── categories & channels ─────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Category {
    pub id: CategoryId,
    pub name: String,
    /// Absolute path of the project's source directory.
    pub root: PathBuf,
    pub position: u32,
    pub created_ms: Millis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Text,
    Forum,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    pub id: ChannelId,
    pub category: CategoryId,
    pub name: String,
    pub kind: ChannelKind,
    pub topic: Option<String>,
    pub position: u32,
    pub created_ms: Millis,
    /// The icon shown instead of `#`: a name of [`crate::appearance::CHANNEL_ICONS`]. `None` is the
    /// default `#`. Only text channels have one (forums keep theirs). Older daemons never send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// The icon's color: a name of [`crate::appearance::CHANNEL_COLORS`]. `None` is the default tone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_color: Option<String>,
}

/// A post inside a forum channel. Has its own message history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForumThread {
    pub id: ThreadId,
    pub channel: ChannelId,
    pub category: CategoryId,
    pub title: String,
    pub tags: Vec<String>,
    pub created_ms: Millis,
    /// Last activity, for sorting forum posts.
    pub updated_ms: Millis,
}

/// Where a message lives: a text channel, or a thread of a forum channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Room {
    pub channel: ChannelId,
    pub thread: Option<ThreadId>,
}

impl Room {
    pub fn channel(channel: ChannelId) -> Self { Self { channel, thread: None } }
    pub fn thread(channel: ChannelId, thread: ThreadId) -> Self { Self { channel, thread: Some(thread) } }
}

// ───────────────────────────────── messages ──────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "id")]
pub enum Author {
    Human,
    Agent(AgentId),
    System,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum MessageStatus {
    /// Still receiving `Event::MessageDelta`s.
    Streaming,
    Complete,
    Failed { error: String },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub category: CategoryId,
    pub room: Room,
    pub author: Author,
    pub created_ms: Millis,
    pub parts: Vec<Part>,
    pub status: MessageStatus,
    /// Where it stands in its room, and where others' messages cut its turn while it ran ([`crate::timeline`]). The daemon
    /// fills it in when it stores the message; unset before that and from an older mlcd.
    #[serde(default, skip_serializing_if = "Place::is_unset")]
    pub place: Place,
}

impl Message {
    /// Concatenated plain text of all `Part::Text` parts.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for p in &self.parts {
            if let Part::Text { text } = p {
                if !out.is_empty() { out.push('\n'); }
                out.push_str(text);
            }
        }
        out
    }
}

/// One typed block of a message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Part {
    /// Markdown text.
    Text { text: String },
    /// Model reasoning / thinking (rendered collapsed).
    Reasoning { text: String },
    /// The agent invoked a tool.
    ToolCall { call_id: String, name: String, input: serde_json::Value },
    /// Result of a tool call (matched by `call_id`).
    ToolResult { call_id: String, output: String, is_error: bool },
    /// The harness injected context (repo map, channel digest…) into the prompt.
    ContextInjected { summary: String, tokens: u32 },
    /// The agent committed to its VCS branch.
    Commit { changeset: ChangesetId, summary: String, files_changed: u32 },
    /// A permission prompt; resolved state is updated in place.
    Permission { request: PermissionRequest },
    /// Token usage for the turn that produced this message.
    Usage { input_tokens: u64, output_tokens: u64, cached_tokens: u64 },
    /// A file attached by a person or an agent (`crate::attachment`; additive).
    Attachment { attachment: crate::attachment::Attachment },
    /// A card the owner answers: a plan, a form of questions or a skill grant (`crate::decision`; capability
    /// `plan.v1`). The part only points at it: clients show the live state of `decision` from their store and
    /// fall back to `title` when they no longer know it.
    Decision { decision: crate::ids::DecisionId, class: crate::decision::DecisionClass, title: String },
    /// Files one agent sent another (`crate::files_sent`; capability `files.send.v1`): in the sender's message, and in
    /// the one the receiver got.
    FilesSent { sent: crate::files_sent::SentFiles },
}

impl Part {
    /// The files whose content comes with the part.
    pub fn files(&self) -> &[crate::attachment::Attachment] {
        match self {
            Part::Attachment { attachment } => std::slice::from_ref(attachment),
            Part::FilesSent { sent } => &sent.attachments,
            _ => &[],
        }
    }
}

/// Incremental update for a streaming message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum PartDelta {
    /// Append to `Part::Text` at `index` (creating it if `index == parts.len()`).
    Text { index: usize, text: String },
    /// Append to `Part::Reasoning` at `index` (creating it if needed).
    Reasoning { index: usize, text: String },
    /// Push a complete new part.
    Push { part: Part },
    /// Replace the part at `index` (e.g. permission resolved).
    Replace { index: usize, part: Part },
}

impl Message {
    /// Apply a delta in place. Unknown indices are tolerated (push).
    pub fn apply(&mut self, delta: &PartDelta) {
        match delta {
            PartDelta::Text { index, text } => match self.parts.get_mut(*index) {
                Some(Part::Text { text: t }) => t.push_str(text),
                _ => self.parts.push(Part::Text { text: text.clone() }),
            },
            PartDelta::Reasoning { index, text } => match self.parts.get_mut(*index) {
                Some(Part::Reasoning { text: t }) => t.push_str(text),
                _ => self.parts.push(Part::Reasoning { text: text.clone() }),
            },
            PartDelta::Push { part } => self.parts.push(part.clone()),
            PartDelta::Replace { index, part } => {
                if let Some(slot) = self.parts.get_mut(*index) { *slot = part.clone(); } else { self.parts.push(part.clone()); }
            }
        }
    }
}

// ───────────────────────────────── providers ─────────────────────────────────

/// Model backends. All are subscription/OAuth based except where noted.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "name")]
pub enum ProviderId {
    /// ChatGPT subscription via OAuth (Codex sign-in flow) → Responses API.
    OpenAi,
    /// xAI (Grok) via OAuth when available, API key otherwise.
    Xai,
    /// Anthropic models through the official `claude` CLI running headless,
    /// using the user's own Claude subscription login. Malachite never touches
    /// Claude OAuth tokens itself.
    ClaudeCode,
    /// Any other OAuth2 / OpenAI-compatible endpoint configured by the user.
    Custom(String),
    /// OpenRouter: one key, every provider and model it lists (docs/specs/providers.md §3). Model ids are
    /// OpenRouter's (`z-ai/glm-5.2`).
    OpenRouter,
    /// A provider of the catalog ([`crate::providers`]) reached directly with its own API key; the slug is the
    /// catalog's (`z-ai`, `together`, `groq`). Model ids are the provider's own.
    Hosted(String),
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderId::OpenAi => f.write_str("openai"),
            ProviderId::Xai => f.write_str("xai"),
            ProviderId::ClaudeCode => f.write_str("claude-code"),
            ProviderId::Custom(n) => write!(f, "custom:{n}"),
            ProviderId::OpenRouter => f.write_str("openrouter"),
            ProviderId::Hosted(s) => write!(f, "hosted:{s}"),
        }
    }
}

impl std::str::FromStr for ProviderId {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "openai" | "chatgpt" => ProviderId::OpenAi,
            "xai" | "grok" => ProviderId::Xai,
            "claude-code" | "claude" | "anthropic" => ProviderId::ClaudeCode,
            "openrouter" | "or" => ProviderId::OpenRouter,
            other => {
                if let Some(n) = other.strip_prefix("custom:") {
                    if n.is_empty() {
                        return Err("custom providers are named: custom:<name>".to_string());
                    }
                    return Ok(ProviderId::Custom(n.to_string()));
                }
                if let Some(slug) = other.strip_prefix("hosted:") {
                    return if crate::providers::valid_slug(slug) { Ok(ProviderId::from_slug(slug)) } else { Err(format!("`{slug}` is not a provider slug")) };
                }
                // Any provider of the catalog by slug, alias or name (`groq`, `z.ai`, `together`); the ones that
                // collide with a built-in name above are reached as `hosted:<slug>`.
                match crate::providers::find(other) {
                    Some(e) => ProviderId::from_slug(&e.slug),
                    None => return Err(format!("unknown provider `{other}` (openai | xai | claude-code | openrouter | hosted:<slug> | a provider of `mlc providers ls` | custom:<name>)")),
                }
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub provider: ProviderId,
    pub id: String,
    pub display_name: String,
    pub context_window: u32,
    pub supports_reasoning: bool,
    /// What else is known about the model: effort levels, tools, price, intelligence, fast mode.
    #[serde(default)]
    pub caps: crate::reasoning::ModelCaps,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AuthState {
    SignedOut,
    SignedIn { account: Option<String>, expires_ms: Option<Millis> },
    /// Backend is delegated (Claude Code): `detail` explains how to sign in.
    External { detail: String },
    Error { message: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthStatus {
    pub provider: ProviderId,
    pub state: AuthState,
}

// ─────────────────────────────────── agents ──────────────────────────────────

/// How much an agent may do without asking (shown as a chip in the composer).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Read files, search, read channels. No writes, no commands.
    ReadOnly,
    /// Write inside its own workspace; commands checked by policy; risky ones ask.
    #[default]
    WorkspaceWrite,
    /// Everything not hard-locked runs without asking (still sandboxed).
    FullAuto,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSpec {
    pub name: String,
    pub provider: ProviderId,
    pub model: String,
    pub system_prompt: Option<String>,
    pub permission_mode: PermissionMode,
    /// What the chosen model offers (`ModelInfo::caps.reasoning`): `None` = the model's default, `"none"` = thinking
    /// off, `"on"`, or one of its levels (see `crate::reasoning`).
    pub reasoning_effort: Option<String>,
    /// Guardrail preset, speed, compaction, key, routing and spawning choices of this agent.
    #[serde(default)]
    pub tuning: crate::tuning::AgentTuning,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AgentState {
    Idle,
    Thinking,
    RunningTool { name: String },
    AwaitingPermission { request: PermissionId },
    Stopped,
    Failed { error: String },
    /// Task-scoped agent called `finish_task` (or was closed): its process,
    /// working copy and build dir are released; branch and history stay.
    Finished { summary: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub id: AgentId,
    pub category: CategoryId,
    /// The room this agent lives in (its own text channel or forum thread).
    pub room: Room,
    pub spec: AgentSpec,
    pub state: AgentState,
    /// VCS branch (bookmark) owned by this agent.
    pub branch: String,
    /// Materialized working directory of the agent's branch.
    pub workdir: PathBuf,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub created_ms: Millis,
    /// Parent, firing and performance.
    #[serde(default)]
    pub meta: crate::tuning::AgentMeta,
}

/// Where a newly spawned agent should live.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum AgentPlacement {
    /// Create a new text channel named after the agent.
    NewChannel,
    /// Create a new thread in this forum channel.
    NewForumThread { forum: ChannelId, title: String },
    /// Attach to an existing room.
    Existing { room: Room },
}

// ──────────────────────────────── permissions ────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum PermissionSubject {
    /// A shell command line (as the agent wrote it).
    Command { command: String, cwd: PathBuf },
    /// Writing a file outside the agent workspace.
    WriteOutside { path: PathBuf },
    /// Network access to a host.
    Network { host: String },
    /// Any other tool.
    Tool { name: String, input: serde_json::Value },
}

impl PermissionSubject {
    /// The request as an owner has to see it before a yes: nothing in it can hide a part or draw over another (control characters
    /// as their pictures, characters that show nothing or turn the writing around as `<U+202E>`).
    pub fn shown(&self) -> PermissionSubject {
        match self {
            Self::Command { command, cwd } => Self::Command { command: shown(command), cwd: shown(&cwd.display().to_string()).into() },
            Self::WriteOutside { path } => Self::WriteOutside { path: shown(&path.display().to_string()).into() },
            Self::Network { host } => Self::Network { host: shown(host) },
            Self::Tool { name, input } => Self::Tool { name: shown(name), input: shown_value(input) },
        }
    }
}

/// Text an agent wrote, with everything in it to be seen (see [`PermissionSubject::shown`]). Line ends and tabs stay.
pub fn shown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            '\0'..='\x1f' => out.push(char::from_u32(0x2400 + c as u32).unwrap_or('?')),
            '\x7f'..='\u{9f}'
            | '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}' => out.push_str(&format!("<U+{:04X}>", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn shown_value(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::String(s) => Value::String(shown(s)),
        Value::Array(list) => Value::Array(list.iter().map(shown_value).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (shown(k), shown_value(v))).collect()),
        other => other.clone(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionScope {
    /// Only this exact invocation.
    Once,
    /// Same command signature, for this agent, until it stops.
    Agent,
    /// Same command signature, for every agent in this category, persisted.
    Category,
    /// Same command signature everywhere, persisted.
    Global,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum PermissionResolution {
    Pending,
    Allowed { scope: PermissionScope },
    Denied { reason: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub id: PermissionId,
    pub agent: AgentId,
    pub category: CategoryId,
    pub subject: PermissionSubject,
    /// Why the policy did not auto-allow it.
    pub reason: String,
    /// Normalized signature that a persistent approval would be keyed on,
    /// e.g. `cargo test` or `git commit -m *`.
    pub signature: String,
    pub resolution: PermissionResolution,
    pub created_ms: Millis,
    /// When the harness takes [`PermissionRequest::recommended`] if the owner has not answered (autonomy.md §5;
    /// `None`: it waits forever). Set from the `approvals.timeout*` settings, measured from when the setting changed.
    #[serde(default)]
    pub deadline_ms: Option<Millis>,
    /// The option the card highlights and a timeout takes (filled even when no timeout is set).
    #[serde(default)]
    pub recommended: Option<crate::decision::Recommended>,
    /// The resolution was taken by the timeout, not by the owner.
    #[serde(default)]
    pub decided_by_timeout: bool,
}

impl PermissionRequest {
    /// The reason for a place that shows no Markdown: without the marks around code.
    pub fn why(&self) -> String { self.reason.trim().replace('`', "") }

    /// What makes two requests the same one, so that one card answers both: the agent, the signature and exactly what is asked.
    /// Another command of the same signature needs an answer of its own.
    pub fn ask(&self) -> (AgentId, &str, String) {
        (self.agent, self.signature.as_str(), serde_json::to_string(&self.subject).unwrap_or_else(|_| format!("{:?}", self.subject)))
    }
}

/// Result of evaluating a policy without user interaction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision")]
pub enum PolicyDecision {
    Allow,
    /// Needs a human. `signature` is what an approval would be stored under.
    Ask { reason: String, signature: String },
    /// Hard-locked (rm, xkill, sudo…). Never runs, cannot be approved from chat.
    Deny { reason: String },
}

// ─────────────────────────────────── VCS ─────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChangesetInfo {
    pub id: ChangesetId,
    pub parents: Vec<ChangesetId>,
    pub author: Author,
    pub branch: String,
    pub message: String,
    pub created_ms: Millis,
    pub files_changed: u32,
}

/// Who vouches for a changeset: a detached signature of the line
/// `malachite-changeset <id>`, so the changeset itself stays as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub format: SignatureFormat,
    /// Armored, as `ssh-keygen -Y sign -n malachite` or `gpg --detach-sign --armor` print it.
    pub signature: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureFormat {
    Ssh,
    Openpgp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub head: ChangesetId,
    pub owner: Option<AgentId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Added,
    Modified,
    Removed,
    Conflicted,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub kind: FileChangeKind,
    /// Unified diff (may be truncated for huge files).
    pub diff: Option<String>,
}

/// A branch deleted within the history window (op-log retention), so it can
/// still be recovered with `RecoverBranch`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeletedBranch {
    pub name: String,
    pub deleted_ms: Millis,
    pub owner: Option<AgentId>,
    /// The branch's last change; `None` if it had none (deleted right after creation).
    pub last_change: Option<ChangesetInfo>,
}

/// Result of one VCS garbage-collection cycle (`docs/VCS_GC_PLAN.md`).
/// Library-internal: it only reaches `tracing` logs, never a client.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GcReport {
    pub cycle: u64,
    pub dry_run: bool,
    pub objects: u64,
    pub marked: u64,
    pub condemned: u64,
    /// Referenced but absent objects (counted, never fatal).
    pub missing: u64,
    pub segments_in: u32,
    pub segments_out: u32,
    pub bytes_freed: u64,
    pub cruft_bytes: u64,
    /// Op-log entries dropped by retention compaction.
    pub oplog_compacted: u64,
    /// Checkout-cache bytes released.
    pub checkout_bytes_freed: u64,
    pub mark_ms: u64,
    pub total_ms: u64,
    /// The cycle gave up without deleting anything (finalize exceeded its
    /// gate budget, or a porcelain operation needed the repository); retried later.
    #[serde(default)]
    pub abandoned: bool,
}

/// Result of `fsck`: every object reachable from the roots was read and verified.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FsckReport {
    pub reachable: u64,
    pub verified: u64,
    pub missing: Vec<String>,
    pub corrupt: Vec<String>,
}

// ──────────────────────────────── code index ─────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Module,
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Interface,
    Class,
    Type,
    Constant,
    Variable,
    Macro,
    Field,
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SymbolHit {
    pub name: String,
    pub kind: SymbolKind,
    /// Path relative to the category root.
    pub path: String,
    /// 1-based line.
    pub line: u32,
    /// First line of the definition (signature), trimmed.
    pub signature: String,
    /// Enclosing scope, e.g. `impl Foo` / `class Bar`.
    pub scope: Option<String>,
    pub score: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GrepHit {
    pub path: String,
    pub line: u32,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexStats {
    pub files: u64,
    pub symbols: u64,
    pub bytes: u64,
    pub last_indexed_ms: Millis,
}

// ──────────────────────────────────── tools ──────────────────────────────────

/// A tool exposed to agents (also re-exported over MCP to Claude Code).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema of the input object.
    pub input_schema: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub output: String,
    pub is_error: bool,
}
