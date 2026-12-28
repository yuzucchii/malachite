//! [`MockSource`]: an in-memory implementation of the Malachite protocol so
//! the UI runs (and can be tested) without a daemon.
//!
//! It starts with the data of a [`MockSeed`]: the small demo the tests use
//! (default), the showcase (`malachite --mock`: the demo plus 224 library
//! projects, the symbol catalog and extra models; `mock/seed/library.rs`)
//! or nothing. An agent answers human messages with a fake streamed turn:
//! `ContextInjected` → reasoning (word by word) → a tool call + result →
//! (every Nth turn) a permission request that blocks until
//! `ResolvePermission` → streamed text → a commit → usage. Turns run on a
//! worker thread started when the agent gets its first message and retired
//! when its queue is empty (no idle threads). A queued turn whose prompt was
//! deleted (`DeleteMessage`, `ClearRoom`) does not run.
//!
//! Room and agent management (`RenameThread`, `DeleteThread`,
//! `DeleteMessage`, `ClearRoom`, `UpdateAgent`, `RemoveAgent`, `ForkRoom`)
//! lives in `mock/manage.rs`; the read-only project files (`ListFiles`,
//! `ReadFile`, `Outline`) and `Grep` over them in `mock/files.rs`: every
//! project serves a fixture snapshot (`mock/files/fixture.rs`) chosen by its
//! root folder.
//!
//! Running turns stand below everything newer, like mlcd's (docs/specs/live-turn.md): every message goes through
//! `MockInner::insert_message` and every turn ends in `MockInner::end_turn`, which cut the turns still running with the
//! protocol's `timeline::sink`. The app's `--mock` shows it in `#live-turn` (`mock/live_turn.rs`).
//!
//! It also fakes sub-zero (`Request::Subzero`): a few supervised processes
//! per seeded agent (an agent-backend lease, a bounded `bash`), one unbounded
//! `vite dev` and one overdue `cargo test` that need attention, a budget
//! derived from 10 cores / 16 GiB, the `mlcd` daemon and a staged candidate
//! UI build. Actions mutate that data and emit `Event::Subzero` updates
//! synchronously (no background threads).

use crate::source::{BoxFuture, ConnectionState, DataSource, SourceEvent, Subscribers};
use futures::FutureExt;
use futures::channel::mpsc;
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as smpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;

/// Which data a [`MockSource`] starts with ([`MockSource::with_seed`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MockSeed {
    /// No projects, channels, agents or messages (`malachite --mock --empty`).
    Empty,
    /// The small demo tests rely on: `malachite` and `website`, Atlas, Quill,
    /// Bolt and Iris, one pending permission and supervised processes.
    #[default]
    Demo,
    /// The demo plus the archive's preview data (`malachite --mock`):
    /// `#code-review`, 224 library projects with agents, commits and
    /// history, the symbol catalog in `SearchSymbols`, two extra models and
    /// favorite models. 226 projects, 680 channels, 732 posts, 285 agents
    /// (8 online), 1815 messages; no agent thread starts until a turn runs.
    /// `#skills-lab` (agent Sage: skills, cards, files) comes from `mock/skills.rs`.
    Showcase,
}

/// Options for [`MockSource::with_options`].
#[derive(Clone, Debug)]
pub struct MockOptions {
    /// Delay between streamed words (reasoning uses a third of it).
    pub word_delay: Duration,
    /// Seed demo data.
    pub seed_demo: bool,
    /// Every Nth turn of an agent raises a permission request (0 = never).
    pub permission_every: u32,
}

impl Default for MockOptions {
    fn default() -> Self { Self { word_delay: Duration::from_millis(35), seed_demo: true, permission_every: 3 } }
}

/// In-memory protocol implementation. Cheap to clone.
#[derive(Clone)]
pub struct MockSource {
    inner: Arc<MockInner>,
}

struct MockInner {
    opts: MockOptions,
    seed: MockSeed,
    db: Mutex<Db>,
    subscribers: Subscribers,
}

enum WorkerCmd {
    /// Run a turn on `text`; skipped when `prompt` (room, message) was deleted meanwhile.
    User { prompt: Option<(Room, MessageId)>, text: String },
}

/// The queue of an agent's worker thread (see [`MockInner::queue_turn`]).
struct Worker {
    tx: smpsc::Sender<WorkerCmd>,
    /// Tells a retiring thread whether this entry is still its own.
    generation: u64,
}

#[derive(Default)]
struct Db {
    categories: Vec<Category>,
    channels: Vec<Channel>,
    threads: Vec<ForumThread>,
    /// In the order of `Message::place` (see [`Db::push_message`]).
    messages: HashMap<Room, Vec<Message>>,
    /// `Place::seq` of the newest message.
    last_seq: u64,
    /// The scripted room of `--mock` (`mock/live_turn.rs`).
    live: live_turn::MockLive,
    agents: Vec<AgentInfo>,
    /// Agents with a worker thread (only while they have turns to run).
    workers: HashMap<AgentId, Worker>,
    worker_generation: u64,
    turns: HashMap<AgentId, u32>,
    /// Cancel flag of the turn currently running per agent.
    running: HashMap<AgentId, (MessageId, Arc<AtomicBool>)>,
    /// Pending permission requests only.
    permissions: Vec<PermissionRequest>,
    waiters: HashMap<PermissionId, smpsc::Sender<PermissionResolution>>,
    settings: HashMap<String, Value>,
    auth: Vec<AuthStatus>,
    /// Newest first per category.
    log: HashMap<CategoryId, Vec<ChangesetInfo>>,
    branches: HashMap<CategoryId, Vec<BranchInfo>>,
    /// Deleted branches that can still be recovered, newest first.
    deleted: HashMap<CategoryId, Vec<DeletedBranch>>,
    diffs: HashMap<ChangesetId, Vec<FileChange>>,
    index: HashMap<CategoryId, IndexStats>,
    sz: MockSz,
    /// Agentic UI: activity for the online cap, attachments (C4).
    agentic: agentic::MockAgentic,
    /// The update service and the releases (`mock/updates.rs`).
    updates: updates::MockUpdates,
    /// Skill shelves and owner cards (`mock/skills.rs`).
    skills: skills::MockSkills,
    /// Usage meters, caps and the turns parked on holds (`mock/usage.rs`).
    usage: usage::MockUsage,
    /// What is on the disk (`mock/storage.rs`).
    storage: storage::MockStorage,
    /// Goals, nudges and watches (`mock/watches.rs`).
    watches: watches::MockWatches,
    /// What agents have built (`mock/builds.rs`).
    builds: builds::MockBuilds,
    /// Workflows of agents on Pragma (`mock/workflows.rs`).
    workflows: workflows::MockWorkflows,
    /// MCP servers (`mock/mcp.rs`).
    mcp: Vec<mlc_protocol::McpServerStatus>,
}

/// Fake sub-zero state.
#[derive(Default)]
struct MockSz {
    procs: Vec<ProcInfo>,
    daemons: Vec<DaemonInfo>,
    builds: Vec<UiBuild>,
    overrides: BudgetOverrides,
    next_pid: u32,
    started_ms: Millis,
    schedules: schedules::MockSchedules,
}

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
/// Mock hardware: 10 cores (6P + 4E), 16 GiB.
const MOCK_CORES: u32 = 10;
const MOCK_MEM: u64 = 16 * GIB;
const MOCK_HEADROOM: u64 = 4 * GIB;
const MOCK_GPU: u64 = 12 * GIB;

fn rpc_err(code: ErrorCode, msg: impl Into<String>) -> String { RpcError::new(code, msg).to_string() }
fn not_found(what: impl std::fmt::Display) -> String { RpcError::not_found(what).to_string() }

fn random_changeset() -> ChangesetId {
    let a = MessageId::new().0.to_bytes();
    let b = MessageId::new().0.to_bytes();
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(&a);
    out[16..].copy_from_slice(&b);
    // ULIDs start with a timestamp; mix so short ids differ visibly.
    for i in 0..16 {
        out[i] ^= out[31 - i].rotate_left(3);
    }
    ChangesetId(out)
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() { "agent".into() } else { out }
}

impl Default for MockSource {
    fn default() -> Self { Self::new() }
}

impl MockSource {
    /// Seeded demo source ([`MockSeed::Demo`]) with default timing.
    pub fn new() -> MockSource { Self::with_options(MockOptions::default()) }

    /// [`MockSeed::Demo`] when `opts.seed_demo`, else [`MockSeed::Empty`].
    pub fn with_options(opts: MockOptions) -> MockSource {
        let seed = if opts.seed_demo { MockSeed::Demo } else { MockSeed::Empty };
        Self::with_seed(opts, seed)
    }

    /// The showcase ([`MockSeed::Showcase`]) with default timing (`malachite --mock`), plus `#live-turn`, where one agent
    /// works while two others talk, and the demo workflow of `mock/workflows.rs`, which stands still until
    /// [`MockSource::play_demo`].
    pub fn showcase() -> MockSource {
        let source = Self::with_seed(MockOptions::default(), MockSeed::Showcase);
        live_turn::seed(&source.inner);
        source.seed_workflow();
        source
    }

    /// No data ([`MockSeed::Empty`]) with default timing (`malachite --mock --empty`).
    pub fn empty() -> MockSource { Self::with_seed(MockOptions::default(), MockSeed::Empty) }

    /// Start with `seed`'s data (`opts.seed_demo` is ignored).
    pub fn with_seed(opts: MockOptions, seed: MockSeed) -> MockSource {
        let inner = Arc::new(MockInner { opts, seed, db: Mutex::new(Db::default()), subscribers: Subscribers::default() });
        {
            let mut db = inner.db.lock();
            db.auth = vec![
                AuthStatus { provider: ProviderId::OpenAi, state: AuthState::SignedOut },
                AuthStatus { provider: ProviderId::Xai, state: AuthState::SignedOut },
                AuthStatus {
                    provider: ProviderId::ClaudeCode,
                    state: AuthState::External { detail: "Uses your own `claude` CLI login (run `claude` once to sign in)".into() },
                },
                AuthStatus {
                    provider: ProviderId::Custom("mock".into()),
                    state: AuthState::SignedIn { account: Some("demo".into()), expires_ms: None },
                },
            ];
        }
        inner.db.lock().sz_init();
        match seed {
            MockSeed::Empty => {}
            MockSeed::Demo => seed::seed(&inner),
            MockSeed::Showcase => seed::showcase(&inner),
        }
        usage::seed(&inner, seed);
        MockSource { inner }
    }

    /// The data this source started with.
    pub fn seed(&self) -> MockSeed { self.inner.seed }

    /// Handle a request synchronously (the [`DataSource::call`] future is always ready).
    pub fn handle(&self, request: Request) -> Result<Response, String> { self.inner.handle(&self.inner, request) }

    /// Push `event` to every subscriber as if the daemon had sent it (tests,
    /// demos). The mock's own data is not changed, so a later refetch may
    /// undo its effect on an [`crate::AppStore`].
    pub fn emit(&self, event: Event) { self.inner.emit(event) }
}

impl DataSource for MockSource {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        futures::future::ready(self.handle(request)).boxed()
    }

    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.inner.subscribers.subscribe(ConnectionState::Connected) }

    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }

    fn name(&self) -> &'static str { "mock" }

    /// The mock is a complete daemon: it advertises every capability.
    fn daemon_build(&self) -> Option<BuildInfo> { Some(self.inner.build()) }
}

impl MockInner {
    fn emit(&self, ev: Event) { self.subscribers.event(ev); }

    /// The identity the mock advertises (in `Hello` and as [`DataSource::daemon_build`]): every capability,
    /// today's schema.
    fn build(&self) -> BuildInfo {
        let mut build = mlc_protocol::build::current("mlcd");
        build.store_schema = 4;
        build
    }

    fn handle(&self, this: &Arc<MockInner>, request: Request) -> Result<Response, String> {
        let mut db = self.db.lock();
        let db = &mut *db;
        Ok(match request {
            Request::Hello { .. } => Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "mock".into(), build: Some(self.build()) },
            Request::Quiesce { .. } => Response::Quiesced { busy_agents: 0, waited_ms: 0 },
            Request::Resume => Response::Ok,
            // Usage: meters, holds and caps (docs/specs/usage.md; `mock/usage.rs`).
            req @ (Request::UsageStatus { .. }
            | Request::RefreshUsage { .. }
            | Request::ResumeHold { .. }
            | Request::CancelHold { .. }
            | Request::SetSpendCap { .. }
            | Request::SetPauseOnWarning { .. }) => return self.handle_usage(this, db, req),
            // Goals, nudges, watches and "Wait for me" (docs/specs/autonomy.md; `mock/watches.rs`).
            req @ (Request::WatchAdd { .. }
            | Request::WatchList { .. }
            | Request::WatchRemove { .. }
            | Request::WatchPause { .. }
            | Request::WatchResume { .. }
            | Request::GoalSet { .. }
            | Request::GoalClear { .. }
            | Request::NudgeSet { .. }
            | Request::NudgeOff { .. }
            | Request::WaitForMe { .. }) => return self.handle_watches(db, req),
            // Blocked commands and approvals ahead of time (Settings → Permissions; `mock/policy.rs`).
            req @ (Request::GetPolicy
            | Request::SetBlocks { .. }
            | Request::ListApprovals
            | Request::AddApproval { .. }
            | Request::RevokeApproval { .. }) => return policy::handle(db, req),
            // Capabilities per model (docs/specs/capabilities.md §7; `mock/capabilities.rs`).
            req @ (Request::HarnessServices | Request::ResolveCapabilities { .. }) => self.handle_capabilities(db, req)?,
            // Skills, plan and question cards, media tools (`mock/skills.rs`).
            req @ (Request::SkillList { .. }
            | Request::SkillShow { .. }
            | Request::SkillInstall { .. }
            | Request::SkillLoad { .. }
            | Request::SkillOverride { .. }
            | Request::SkillRemove { .. }
            | Request::SkillCommands { .. }
            | Request::ListDecisions { .. }
            | Request::AnswerDecision { .. }
            | Request::MediaTools) => return self.handle_skills(this, db, req),
            // Providers and keys: a believable catalog and state (`mock/providers.rs`).
            req @ (Request::ListProviders { .. }
            | Request::SetKey { .. }
            | Request::RemoveKey { .. }
            | Request::UseKey { .. }
            | Request::TestKey { .. }
            | Request::SetProviderConfig { .. }
            | Request::ImportDetectedKeys { .. }
            | Request::UseDetectedKey { .. }
            | Request::EnableProviderApi { .. }
            | Request::RefreshCatalog
            | Request::FireAgent { .. }
            | Request::RehireAgent { .. }
            | Request::SummarizeAgent { .. }) => self.handle_providers(db, req)?,
            // Workflows of an agent on Pragma (docs/specs/pragma.md; `mock/workflows.rs`).
            req @ (Request::StartWorkflow { .. } | Request::ListWorkflows { .. } | Request::SteerWorkflow { .. } | Request::CancelWorkflow { .. }) => return self.handle_workflows(db, req),
            // Updates: a believable fake release flow (`mock/updates.rs`).
            req @ (Request::UpdateStatus
            | Request::UpdateCheck
            | Request::UpdateDownload
            | Request::UpdateApply { .. }
            | Request::UpdateRollback
            | Request::UpdateCancel) => self.handle_update(this, db, req)?,
            Request::Subscribe { .. } | Request::Unsubscribe { .. } => Response::Ok,

            // ── categories ──
            Request::ListCategories => Response::Categories(db.categories.clone()),
            Request::CreateCategory { name, root } => {
                if name.trim().is_empty() {
                    return Err(rpc_err(ErrorCode::BadRequest, "category name is empty"));
                }
                let cat = self.add_category(db, name.trim(), root);
                Response::Category(cat)
            }
            Request::RenameCategory { id, name } => {
                let c = db.categories.iter_mut().find(|c| c.id == id).ok_or_else(|| not_found("category"))?;
                c.name = name;
                let c = c.clone();
                self.emit(Event::CategoryUpserted(c.clone()));
                Response::Category(c)
            }
            Request::DeleteCategory { id } => {
                if !db.categories.iter().any(|c| c.id == id) {
                    return Err(not_found("category"));
                }
                let agents: Vec<AgentId> = db.agents.iter().filter(|a| a.category == id).map(|a| a.id).collect();
                for a in agents {
                    self.remove_agent(db, a)?;
                }
                let rooms: Vec<ChannelId> = db.channels.iter().filter(|c| c.category == id).map(|c| c.id).collect();
                db.categories.retain(|c| c.id != id);
                db.channels.retain(|c| c.category != id);
                db.threads.retain(|t| t.category != id);
                db.messages.retain(|r, v| !rooms.contains(&r.channel) && v.first().is_none_or(|m| m.category != id));
                db.permissions.retain(|p| p.category != id);
                for c in db.log.remove(&id).into_iter().flatten() {
                    db.diffs.remove(&c.id);
                }
                db.index.remove(&id);
                db.branches.remove(&id);
                db.deleted.remove(&id);
                self.emit(Event::CategoryDeleted { id });
                Response::Ok
            }

            // ── channels ──
            Request::ListChannels { category } => {
                Response::Channels(db.channels.iter().filter(|c| c.category == category).cloned().collect())
            }
            Request::CreateChannel { category, name, kind, topic } => {
                if !db.categories.iter().any(|c| c.id == category) {
                    return Err(not_found("category"));
                }
                if name.trim().is_empty() {
                    return Err(rpc_err(ErrorCode::BadRequest, "channel name is empty"));
                }
                Response::Channel(self.add_channel(db, category, &name, kind, topic))
            }
            Request::RenameChannel { id, name } => {
                let c = db.channels.iter_mut().find(|c| c.id == id).ok_or_else(|| not_found("channel"))?;
                c.name = name;
                let c = c.clone();
                self.emit(Event::ChannelUpserted(c.clone()));
                Response::Channel(c)
            }
            // Like mlcd: not found, then a forum (keeps its own icon), then an unknown name; a part that
            // is left out stays as it is.
            Request::SetChannelIcon { id, icon, color } => {
                use mlc_protocol::appearance::{check_color, check_icon};
                let c = db.channels.iter_mut().find(|c| c.id == id).ok_or_else(|| not_found("channel"))?;
                if c.kind != ChannelKind::Text {
                    return Err(rpc_err(ErrorCode::BadRequest, "only text channels can have their icon changed: a forum keeps its own"));
                }
                let icon = icon.map(|n| check_icon(n.as_deref())).transpose().map_err(|e| rpc_err(ErrorCode::BadRequest, e))?;
                let color = color.map(|n| check_color(n.as_deref())).transpose().map_err(|e| rpc_err(ErrorCode::BadRequest, e))?;
                if let Some(icon) = icon {
                    c.icon = icon;
                }
                if let Some(color) = color {
                    c.icon_color = color;
                }
                let c = c.clone();
                self.emit(Event::ChannelUpserted(c.clone()));
                Response::Channel(c)
            }
            Request::DeleteChannel { id } => {
                let ch = db.channels.iter().find(|c| c.id == id).cloned().ok_or_else(|| not_found("channel"))?;
                let agents: Vec<AgentId> = db.agents.iter().filter(|a| a.room.channel == id).map(|a| a.id).collect();
                for a in agents {
                    self.remove_agent(db, a)?;
                }
                db.channels.retain(|c| c.id != id);
                db.threads.retain(|t| t.channel != id);
                db.messages.retain(|r, _| r.channel != id);
                self.emit(Event::ChannelDeleted { id, category: ch.category });
                Response::Ok
            }
            Request::ListThreads { forum } => {
                let mut v: Vec<ForumThread> = db.threads.iter().filter(|t| t.channel == forum).cloned().collect();
                v.sort_by_key(|t| std::cmp::Reverse(t.updated_ms));
                Response::Threads(v)
            }
            Request::CreateThread { forum, title, tags } => {
                let ch = db.channels.iter().find(|c| c.id == forum).cloned().ok_or_else(|| not_found("forum"))?;
                if ch.kind != ChannelKind::Forum {
                    return Err(rpc_err(ErrorCode::BadRequest, "not a forum channel"));
                }
                Response::Thread(self.add_thread(db, &ch, &title, tags))
            }

            // ── messages ──
            Request::History { room, before, limit } => {
                let msgs = db.messages.get(&room).map(Vec::as_slice).unwrap_or(&[]);
                let end = match before {
                    Some(id) => msgs.iter().position(|m| m.id == id).unwrap_or(msgs.len()),
                    None => msgs.len(),
                };
                let start = end.saturating_sub(limit as usize);
                Response::Messages(msgs[start..end].to_vec())
            }
            Request::RoomPage { room, before, limit } => {
                let page = RoomPage::of(db.messages.get(&room).map(Vec::as_slice).unwrap_or(&[]), before, limit as usize);
                self.live_turn_viewed(this, db, room);
                Response::RoomPage(page)
            }
            Request::SendMessage { room, text } => {
                let category = Self::room_category(db, room).ok_or_else(|| not_found("room"))?;
                let msg = Message {
                    id: MessageId::new(),
                    category,
                    room,
                    author: Author::Human,
                    created_ms: now_ms(),
                    parts: vec![Part::Text { text: text.clone() }],
                    status: MessageStatus::Complete,
                    place: Default::default(),
                };
                let msg = self.insert_message(db, msg);
                self.live_turn_posted(this, db, room);
                if let Some(agent) = db.agents.iter().find(|a| a.room == room && a.state != AgentState::Stopped).map(|a| a.id) {
                    self.queue_turn(this, db, agent, Some((room, msg.id)), text);
                }
                Response::Message(msg)
            }
            Request::CancelMessage { id } => {
                for (mid, flag) in db.running.values().chain(&db.live.running) {
                    if *mid == id {
                        flag.store(true, Ordering::SeqCst);
                    }
                }
                Response::Ok
            }

            // ── agents ──
            Request::ListAgents { category } => {
                Response::Agents(db.agents.iter().filter(|a| category.is_none_or(|c| a.category == c)).cloned().collect())
            }
            Request::SpawnAgent { category, spec, placement, initial_prompt } => {
                let info = self.spawn_agent(this, db, category, spec, placement)?;
                if let Some(text) = initial_prompt.filter(|t| !t.trim().is_empty()) {
                    let msg = Message {
                        id: MessageId::new(),
                        category,
                        room: info.room,
                        author: Author::Human,
                        created_ms: now_ms(),
                        parts: vec![Part::Text { text: text.clone() }],
                        status: MessageStatus::Complete,
                        place: Default::default(),
                    };
                    let prompt = Some((msg.room, msg.id));
                    self.insert_message(db, msg);
                    self.queue_turn(this, db, info.id, prompt, text);
                }
                Response::Agent(info)
            }
            Request::StopAgent { id } => {
                if !db.agents.iter().any(|a| a.id == id) {
                    return Err(not_found("agent"));
                }
                // The streaming reply ends as Cancelled; its question is withdrawn.
                self.cancel_reply(db, id, "agent stopped");
                Self::stop_worker(db, id);
                let a = db.agents.iter_mut().find(|a| a.id == id).expect("checked");
                a.state = AgentState::Stopped;
                let a = a.clone();
                self.emit(Event::AgentUpserted(a));
                // A stopped agent's processes are released.
                self.sz_release(db, &ProcOwner::Agent(id));
                Response::Ok
            }
            Request::SetPermissionMode { agent, mode } => {
                let a = db.agents.iter_mut().find(|a| a.id == agent).ok_or_else(|| not_found("agent"))?;
                a.spec.permission_mode = mode;
                let a = a.clone();
                self.emit(Event::AgentUpserted(a));
                Response::Ok
            }

            // ── permissions ──
            Request::ListPermissions { category } => Response::Permissions(
                db.permissions.iter().filter(|p| category.is_none_or(|c| p.category == c)).cloned().collect(),
            ),
            Request::ResolvePermission { id, allow, scope, reason } => {
                let resolution = if allow { PermissionResolution::Allowed { scope } } else { PermissionResolution::Denied { reason } };
                self.resolve_permission(db, id, resolution)?;
                Response::Ok
            }
            Request::CheckCommand { command, .. } => Response::Decision(check_command(&command)),

            // ── tools ──
            Request::ListTools { .. } => Response::Tools(
                ["list_channels", "read_channel", "post_message", "search_symbols", "grep", "repo_map", "outline", "commit", "vcs_status", "vcs_diff"]
                    .iter()
                    .map(|n| ToolDef {
                        name: n.to_string(),
                        description: format!("Mock `{n}` tool"),
                        input_schema: json!({"type": "object", "properties": {}}),
                    })
                    .collect(),
            ),
            Request::InvokeTool { name, .. } => {
                Response::ToolOutput(ToolOutput { output: format!("mock output of `{name}`"), is_error: false })
            }
            Request::AuthorizeTool { input, .. } => Response::Authorization { allow: true, message: None, updated_input: Some(input) },

            // ── index ──
            Request::SearchSymbols { query, limit, .. } => {
                Response::Symbols(seed::search_symbols(&query, limit as usize, self.seed == MockSeed::Showcase))
            }
            Request::RepoMap { budget_tokens, focus, .. } => {
                let mut text = seed::REPO_MAP.to_string();
                if let Some(f) = focus {
                    text = format!("# focus: {f}\n{text}");
                }
                let tokens = ((text.len() / 4) as u32).min(budget_tokens.max(1));
                Response::RepoMap { text, tokens }
            }
            Request::IndexStats { category } => Response::IndexStats(Self::index_stats(db, category)),
            Request::Reindex { category } => {
                let mut stats = Self::index_stats(db, category);
                stats.last_indexed_ms = now_ms();
                db.index.insert(category, stats.clone());
                self.emit(Event::IndexUpdated { category, stats });
                Response::Ok
            }

            // ── VCS ──
            Request::Branches { category } => Response::Branches(db.branches.get(&category).cloned().unwrap_or_default()),
            Request::Log { category, branch, limit } => Response::Log(
                db.log
                    .get(&category)
                    .map(|v| {
                        v.iter().filter(|c| branch.as_ref().is_none_or(|b| &c.branch == b)).take(limit as usize).cloned().collect()
                    })
                    .unwrap_or_default(),
            ),
            Request::Diff { changeset, .. } => Response::Diff(db.diffs.get(&changeset).cloned().unwrap_or_else(seed::sample_diff)),
            Request::Merge { category, branch, into } => {
                let into = into.unwrap_or_else(|| "main".into());
                let files = db.log.get(&category).and_then(|l| l.iter().find(|c| c.branch == branch)).map(|c| c.files_changed).unwrap_or(0);
                let info = self.commit(db, category, &into, Author::Human, &format!("Merge {branch} into {into}"), files, None);
                Response::Merged { head: info.id, conflicts: vec![], merge: None }
            }
            Request::VcsUndo { category, branch } => {
                let branch = branch.unwrap_or_else(|| "main".into());
                let head = db
                    .branches
                    .get(&category)
                    .and_then(|bs| bs.iter().find(|b| b.name == branch))
                    .map(|b| b.head)
                    .ok_or_else(|| rpc_err(ErrorCode::NotFound, format!("no such branch: {branch}")))?;
                let log = db.log.get(&category).map(Vec::as_slice).unwrap_or_default();
                let parent = log.iter().find(|c| c.id == head).and_then(|c| c.parents.first().copied());
                let Some(parent) = parent.filter(|p| *p != ChangesetId::NULL) else {
                    return Err(rpc_err(ErrorCode::Conflict, format!("nothing more to undo on {branch}")));
                };
                let info = log.iter().find(|c| c.id == parent).cloned().ok_or_else(|| {
                    rpc_err(ErrorCode::NotFound, "this change is no longer available")
                })?;
                if let Some(b) = db.branches.get_mut(&category).and_then(|bs| bs.iter_mut().find(|b| b.name == branch)) {
                    b.head = parent;
                }
                Response::Undone { head: info }
            }
            Request::DeletedBranches { category } => Response::DeletedBranches(db.deleted.get(&category).cloned().unwrap_or_default()),
            Request::RecoverBranch { category, name } => {
                let name = name.trim().to_string();
                if db.branches.get(&category).is_some_and(|bs| bs.iter().any(|b| b.name == name)) {
                    return Err(rpc_err(ErrorCode::Conflict, format!("branch already exists: {name}")));
                }
                let deleted = db.deleted.entry(category).or_default();
                let Some(pos) = deleted.iter().position(|d| d.name == name) else {
                    return Err(rpc_err(ErrorCode::NotFound, format!("{name} can no longer be recovered")));
                };
                let d = deleted.remove(pos);
                let info = BranchInfo { name, head: d.last_change.map(|c| c.id).unwrap_or(ChangesetId::NULL), owner: d.owner };
                db.branches.entry(category).or_default().push(info.clone());
                Response::BranchRecovered(info)
            }
            Request::VcsStatus { branch, .. } => Response::FolderChanges(FolderChanges { branch: branch.unwrap_or_else(|| "main".into()), ..Default::default() }),
            Request::VcsCommit { branch, .. } => Response::PersonCommitted(PersonCommit { branch: branch.unwrap_or_else(|| "main".into()), ..Default::default() }),
            Request::SyncGit { .. } => Response::GitSynced(GitSync::default()),
            // The mock has no T3 database to read: it imports nothing.
            Request::ImportT3 { dry_run, .. } => Response::T3Imported(mlc_protocol::history::T3ImportReport { dry_run, projects: Vec::new() }),
            req @ (Request::McpServers | Request::McpAdd { .. } | Request::McpRemove { .. } | Request::McpSet { .. } | Request::McpRestart { .. }) => {
                return mcp::handle(db, req);
            }
            Request::ExportGit { branch, .. } => {
                let branch = branch.unwrap_or_else(|| "main".into());
                Response::Exported { sha: "0".repeat(40), git_ref: format!("refs/heads/malachite/{branch}") }
            }
            Request::Remote { .. } => Response::Remote(None),
            Request::HubLogin { .. } | Request::CloneCategory { .. } | Request::Push { .. } | Request::Pull { .. } => {
                return Err(rpc_err(ErrorCode::Unavailable, "the mock has no hub"));
            }

            // ── memory (docs/specs/memory-retrieval.md): the mock has no records ──
            Request::MemorySearch { queries, .. } => Response::MemoryResults(MemorySearchResult {
                groups: queries.into_iter().map(|query| MemoryResultGroup { query, ..Default::default() }).collect(),
                ..Default::default()
            }),
            Request::MemorySeen { .. } => Response::MemoryIds(vec![]),
            Request::MemoryGet { id } => return Err(not_found(format!("memory record {id:?}"))),
            Request::MemoryReview { accept, reject, .. } => match accept.first().or(reject.first()) {
                Some(id) => return Err(not_found(format!("memory record {id:?}"))),
                None => Response::MemoryRecords(vec![]),
            },
            Request::MemoryWrite { .. } | Request::MemorySeedAliases { .. } => {
                return Err(rpc_err(ErrorCode::Unavailable, "memory is not available in the mock"));
            }
            // Disk space and cleaning (`mock/storage.rs`).
            req @ (Request::Storage { .. } | Request::StorageDetail { .. } | Request::PlanCleaning { .. } | Request::CleanStorage { .. }) => {
                self.handle_storage(db, req)?
            }

            // ── auth / models ──
            Request::AuthStatus => Response::AuthStatus(db.auth.clone()),
            Request::Login { provider } => {
                if provider == ProviderId::ClaudeCode {
                    return Err(rpc_err(ErrorCode::BadRequest, "Claude Code uses your own `claude` login; run `claude` in a terminal"));
                }
                let weak = Arc::downgrade(this);
                let url = format!("https://auth.example.invalid/mock-login?provider={provider}");
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(400));
                    if let Some(inner) = weak.upgrade() {
                        let mut db = inner.db.lock();
                        let status = AuthStatus {
                            provider: provider.clone(),
                            state: AuthState::SignedIn { account: Some("demo@example.com".into()), expires_ms: Some(now_ms() + 3_600_000) },
                        };
                        Self::set_auth(&mut db, status.clone());
                        inner.emit(Event::AuthChanged(status));
                    }
                });
                Response::AuthUrl { url }
            }
            Request::SetApiKey { provider, key } => {
                let state = if key.trim().is_empty() {
                    AuthState::SignedOut
                } else {
                    AuthState::SignedIn { account: Some("API key".into()), expires_ms: None }
                };
                let status = AuthStatus { provider, state };
                Self::set_auth(db, status.clone());
                self.emit(Event::AuthChanged(status));
                Response::Ok
            }
            Request::Logout { provider } => {
                let status = AuthStatus { provider, state: AuthState::SignedOut };
                Self::set_auth(db, status.clone());
                self.emit(Event::AuthChanged(status));
                Response::Ok
            }
            Request::ListModels { provider } => {
                let extra = self.seed == MockSeed::Showcase;
                let mut models: Vec<ModelInfo> = seed::models(extra).into_iter().filter(|m| provider.as_ref().is_none_or(|p| &m.provider == p)).collect();
                // OpenRouter's and two direct providers' models: only when asked for by name (the full list is what
                // other crates' tests and the default picker count on).
                models.extend(providers::models(provider.as_ref()));
                Response::Models(models)
            }

            // ── misc ──
            Request::GetSetting { key } => Response::Setting(db.settings.get(&key).cloned()),
            // The helper settings are checked like the daemon checks them (`mock/capabilities.rs`).
            Request::SetSetting { key, value } => {
                let of = |prefix: &str| key.starts_with(prefix);
                let written = Event::SettingChanged { key: key.clone() };
                let done = if of("capabilities.") {
                    self.set_capability_setting(db, key, value)?
                } else if of("storage.clean.") {
                    self.set_storage_setting(db, key, value)?
                } else if of(mlc_protocol::buildstore::SETTINGS_PREFIX) {
                    self.set_builds_setting(db, key, value)?
                } else {
                    db.settings.insert(key, value);
                    Response::Ok
                };
                self.emit(written);
                done
            }
            Request::Builds(what) => return self.handle_builds(db, what),
            // Only `mlc` asks for them.
            Request::Languages(_) => return Err(rpc_err(ErrorCode::Unavailable, "the demo knows no language presets")),
            Request::Shutdown => Response::Ok,
            // ── sub-zero ──
            Request::Subzero { request } => Response::Subzero(self.handle_subzero(db, request)?),

            // ── merges: they are settled by agents and in the terminal, and here none ever waits ──
            Request::PendingMerges { .. } => Response::PendingMerges(vec![]),
            Request::Conflicts { merge, .. }
            | Request::ConflictParts { merge, .. }
            | Request::ResolveFile { merge, .. }
            | Request::ShowVersion { merge, .. }
            | Request::SettleMerge { merge, .. }
            | Request::MergeResult { merge, .. }
            | Request::FinishMerge { merge, .. }
            | Request::AbortMerge { merge, .. } => return Err(not_found(format!("a merge `{merge}` waiting for decisions"))),
            Request::UndoChange { .. } | Request::VersionText { .. } | Request::MergeableBranches { .. } => {
                return Err(rpc_err(ErrorCode::Unavailable, "not in the mock data"));
            }

            // ── agentic UI (C4: mock/agentic.rs) ──
            req @ (Request::AgentOn { .. }
            | Request::AgentOff { .. }
            | Request::AgentStatus { .. }
            | Request::PostMessage { .. }
            | Request::AddAttachment { .. }
            | Request::ReadAttachment { .. }) => self.handle_agentic(this, db, req)?,

            // ── room and agent management (mock/manage.rs) ──
            req @ (Request::RenameThread { .. }
            | Request::DeleteThread { .. }
            | Request::DeleteMessage { .. }
            | Request::ClearRoom { .. }
            | Request::UpdateAgent { .. }
            | Request::RemoveAgent { .. }
            | Request::ForkRoom { .. }) => self.handle_manage(this, db, req)?,

            // ── project files, read-only, and the code search over them (mock/files.rs) ──
            req @ (Request::ListFiles { .. } | Request::ReadFile { .. } | Request::Outline { .. } | Request::Grep { .. }) => files::handle(db, req)?,
        })
    }

    // ── helpers (called with the db lock held) ──

    fn room_category(db: &Db, room: Room) -> Option<CategoryId> {
        let ch = db.channels.iter().find(|c| c.id == room.channel)?;
        if let Some(t) = room.thread {
            db.threads.iter().find(|x| x.id == t && x.channel == ch.id)?;
        }
        Some(ch.category)
    }

    fn set_auth(db: &mut Db, status: AuthStatus) {
        match db.auth.iter_mut().find(|a| a.provider == status.provider) {
            Some(a) => *a = status,
            None => db.auth.push(status),
        }
    }

    fn index_stats(db: &Db, category: CategoryId) -> IndexStats {
        db.index.get(&category).cloned().unwrap_or(IndexStats { files: 214, symbols: 3187, bytes: 1_842_113, last_indexed_ms: now_ms() })
    }

    fn add_category(&self, db: &mut Db, name: &str, root: PathBuf) -> Category {
        let cat = Category {
            id: CategoryId::new(),
            name: name.to_string(),
            root,
            position: db.categories.len() as u32,
            created_ms: now_ms(),
        };
        db.categories.push(cat.clone());
        db.branches.insert(cat.id, vec![]);
        self.emit(Event::CategoryUpserted(cat.clone()));
        self.commit(db, cat.id, "main", Author::System, &format!("Import {name}"), 214, None);
        cat
    }

    fn add_channel(&self, db: &mut Db, category: CategoryId, name: &str, kind: ChannelKind, topic: Option<String>) -> Channel {
        let position = db.channels.iter().filter(|c| c.category == category).count() as u32;
        let ch = Channel { id: ChannelId::new(), category, name: name.trim().to_string(), kind, topic, position, created_ms: now_ms(), icon: None, icon_color: None };
        db.channels.push(ch.clone());
        self.emit(Event::ChannelUpserted(ch.clone()));
        ch
    }

    fn add_thread(&self, db: &mut Db, forum: &Channel, title: &str, tags: Vec<String>) -> ForumThread {
        let now = now_ms();
        let t = ForumThread {
            id: ThreadId::new(),
            channel: forum.id,
            category: forum.category,
            title: title.trim().to_string(),
            tags,
            created_ms: now,
            updated_ms: now,
        };
        db.threads.push(t.clone());
        self.emit(Event::ThreadUpserted(t.clone()));
        t
    }

    /// Post `msg`: it gets its place, running turns of the room go on below it. Returns it as stored.
    fn insert_message(&self, db: &mut Db, msg: Message) -> Message {
        if let Some(tid) = msg.room.thread
            && let Some(t) = db.threads.iter_mut().find(|t| t.id == tid) {
                t.updated_ms = msg.created_ms.max(t.updated_ms);
                let t = t.clone();
                self.emit(Event::ThreadUpserted(t));
            }
        let msg = db.push_message(msg);
        self.sink_running(db, msg.room, msg.id, msg.live_pos(), Some(msg.author));
        self.emit(Event::MessageCreated(msg.clone()));
        msg
    }

    /// The turns running in `room`, except `landed`, go on below `below` (`mlc_protocol::timeline::sink`).
    fn sink_running(&self, db: &mut Db, room: Room, landed: MessageId, below: Pos, by: Option<Author>) {
        let Db { messages, skills, .. } = db;
        let Some(list) = messages.get_mut(&room) else { return };
        let Some(category) = list.first().map(|m| m.category) else { return };
        let mut running: Vec<&mut Message> = list.iter_mut().filter(|m| m.status == MessageStatus::Streaming && m.id != landed).collect();
        let pending = |id: DecisionId| skills.decisions.iter().any(|d| d.id == id && d.state.is_pending());
        for moved in mlc_protocol::timeline::sink(&mut running, below, by, now_ms(), &pending) {
            self.emit(Event::MessageCut { id: moved.id, category, room, keep: moved.keep, cut: moved.cut });
        }
    }

    /// The turn `id` is over (nothing happens if it was already): its reasoning goes, turns still running go on below it.
    fn end_turn(&self, db: &mut Db, room: Room, id: MessageId, status: MessageStatus) {
        let Some(m) = Self::find_message(db, room, id).filter(|m| m.status == MessageStatus::Streaming) else { return };
        m.status = status.clone();
        // Like mlcd: reasoning is streamed, never persisted (decision 25).
        m.drop_reasoning();
        let (category, below) = (m.category, m.live_pos());
        self.emit(Event::MessageFinished { id, category, room, status });
        self.sink_running(db, room, id, below, None);
    }

    fn find_message(db: &mut Db, room: Room, id: MessageId) -> Option<&mut Message> {
        db.messages.get_mut(&room)?.iter_mut().rev().find(|m| m.id == id)
    }

    #[allow(clippy::too_many_arguments)]
    fn commit(
        &self,
        db: &mut Db,
        category: CategoryId,
        branch: &str,
        author: Author,
        message: &str,
        files_changed: u32,
        diff: Option<Vec<FileChange>>,
    ) -> ChangesetInfo {
        let id = random_changeset();
        let branches = db.branches.entry(category).or_default();
        let parent = match branches.iter_mut().find(|b| b.name == branch) {
            Some(b) => {
                let p = b.head;
                b.head = id;
                vec![p]
            }
            None => {
                let owner = match author {
                    Author::Agent(a) => Some(a),
                    _ => None,
                };
                branches.push(BranchInfo { name: branch.to_string(), head: id, owner });
                vec![]
            }
        };
        let info = ChangesetInfo {
            id,
            parents: parent,
            author,
            branch: branch.to_string(),
            message: message.to_string(),
            created_ms: now_ms(),
            files_changed,
        };
        db.log.entry(category).or_default().insert(0, info.clone());
        db.diffs.insert(id, diff.unwrap_or_else(seed::sample_diff));
        self.emit(Event::Committed { category, changeset: info.clone() });
        info
    }

    fn stop_worker(db: &mut Db, agent: AgentId) {
        // Without its entry the worker thread ends after the current turn
        // (which the flag cancels); queued turns are dropped with the sender.
        db.workers.remove(&agent);
        if let Some((_, flag)) = db.running.get(&agent) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Create an agent (its worker thread starts with its first turn, see
    /// [`MockInner::queue_turn`]; `_this` is kept for the seed's call sites).
    fn spawn_agent(
        &self,
        _this: &Arc<MockInner>,
        db: &mut Db,
        category: CategoryId,
        spec: AgentSpec,
        placement: AgentPlacement,
    ) -> Result<AgentInfo, String> {
        if !db.categories.iter().any(|c| c.id == category) {
            return Err(not_found("category"));
        }
        if spec.name.trim().is_empty() {
            return Err(rpc_err(ErrorCode::BadRequest, "agent name is empty"));
        }
        let room = match placement {
            AgentPlacement::NewChannel => {
                let base = slug(&spec.name);
                let mut name = base.clone();
                let mut n = 2;
                while db.channels.iter().any(|c| c.category == category && c.name == name) {
                    name = format!("{base}-{n}");
                    n += 1;
                }
                Room::channel(self.add_channel(db, category, &name, ChannelKind::Text, Some(format!("{} · {}", spec.provider, spec.model))).id)
            }
            AgentPlacement::NewForumThread { forum, title } => {
                let ch = db.channels.iter().find(|c| c.id == forum && c.category == category).cloned().ok_or_else(|| not_found("forum"))?;
                if ch.kind != ChannelKind::Forum {
                    return Err(rpc_err(ErrorCode::BadRequest, "not a forum channel"));
                }
                let title = if title.trim().is_empty() { spec.name.clone() } else { title };
                Room::thread(ch.id, self.add_thread(db, &ch, &title, vec!["agent".into()]).id)
            }
            AgentPlacement::Existing { room } => {
                if Self::room_category(db, room) != Some(category) {
                    return Err(not_found("room"));
                }
                room
            }
        };
        let id = AgentId::new();
        let suffix: String = id.to_string().chars().rev().take(4).collect::<String>().to_lowercase();
        let info = AgentInfo {
            id,
            category,
            room,
            branch: format!("agent/{}-{suffix}", slug(&spec.name)),
            workdir: paths::workdir(category, id),
            spec,
            state: AgentState::Idle,
            input_tokens: 0,
            output_tokens: 0,
            created_ms: now_ms(),
            meta: Default::default(),
        };
        let main_head = db.branches.get(&category).and_then(|b| b.iter().find(|b| b.name == "main")).map(|b| b.head).unwrap_or(ChangesetId::NULL);
        db.branches.entry(category).or_default().push(BranchInfo { name: info.branch.clone(), head: main_head, owner: Some(id) });
        db.agents.push(info.clone());
        self.emit(Event::AgentUpserted(info.clone()));
        Ok(info)
    }

    /// Queue a turn of `agent` on `text`. The worker thread is started on
    /// demand and retires (atomically with respect to new sends, which hold
    /// the db lock too) once its queue is empty.
    fn queue_turn(&self, this: &Arc<MockInner>, db: &mut Db, agent: AgentId, prompt: Option<(Room, MessageId)>, text: String) {
        // A held agent keeps the message for its resume (`mock/usage.rs`).
        let Some((prompt, text)) = self.park_if_held(db, agent, prompt, text) else { return };
        if !db.workers.contains_key(&agent) {
            db.worker_generation += 1;
            let generation = db.worker_generation;
            let (tx, rx) = smpsc::channel();
            let weak = Arc::downgrade(this);
            let spawned = std::thread::Builder::new().name(format!("mock-agent-{agent}")).spawn(move || {
                let mut next = rx.recv().ok();
                while let Some(WorkerCmd::User { prompt, text }) = next {
                    run_turn(&weak, agent, prompt, &text);
                    let Some(inner) = weak.upgrade() else { break };
                    let mut db = inner.db.lock();
                    // Stopped (or stopped and restarted): the queue was dropped.
                    if db.workers.get(&agent).is_none_or(|w| w.generation != generation) {
                        break;
                    }
                    next = rx.try_recv().ok();
                    if next.is_none() {
                        db.workers.remove(&agent);
                    }
                }
            });
            if let Err(e) = spawned {
                tracing::warn!("mock: cannot start a worker for agent {agent}: {e}");
                return;
            }
            db.workers.insert(agent, Worker { tx, generation });
        }
        if let Some(w) = db.workers.get(&agent) {
            let _ = w.tx.send(WorkerCmd::User { prompt, text });
        }
    }

    fn resolve_permission(&self, db: &mut Db, id: PermissionId, resolution: PermissionResolution) -> Result<(), String> {
        let idx = db
            .permissions
            .iter()
            .position(|p| p.id == id)
            .ok_or_else(|| rpc_err(ErrorCode::NotFound, "permission request not found or already resolved"))?;
        let mut req = db.permissions.remove(idx);
        req.resolution = resolution.clone();
        // Update the permission card in place.
        let room = db.agents.iter().find(|a| a.id == req.agent).map(|a| a.room);
        if let Some(room) = room
            && let Some(msgs) = db.messages.get_mut(&room) {
                'outer: for m in msgs.iter_mut().rev() {
                    for (i, p) in m.parts.iter().enumerate() {
                        if matches!(p, Part::Permission { request } if request.id == id) {
                            let delta = PartDelta::Replace { index: i, part: Part::Permission { request: req.clone() } };
                            m.apply(&delta);
                            self.emit(Event::MessageDelta { id: m.id, category: m.category, room, delta });
                            break 'outer;
                        }
                    }
                }
            }
        self.emit(Event::PermissionResolved(req.clone()));
        match db.waiters.remove(&id) {
            Some(tx) => {
                let _ = tx.send(resolution);
            }
            None => {
                // Seeded request without a live turn: just unblock the agent.
                if let Some(a) = db.agents.iter_mut().find(|a| a.id == req.agent)
                    && a.state == (AgentState::AwaitingPermission { request: id }) {
                        a.state = AgentState::Idle;
                        let a = a.clone();
                        self.emit(Event::AgentUpserted(a));
                    }
            }
        }
        Ok(())
    }
}

fn check_command(command: &str) -> PolicyDecision {
    let argv0 = command.split_whitespace().next().unwrap_or("");
    let argv0 = argv0.rsplit('/').next().unwrap_or(argv0);
    const ALLOW: &[&str] = &["ls", "cat", "rg", "grep", "cargo", "git", "npm", "pnpm", "node", "python", "make", "go", "sed", "head", "tail", "wc"];
    if command.contains("| sh") || command.contains("| bash") {
        return PolicyDecision::Deny {
            reason: "running code from a pipe is blocked here. Instead: save the script to a file in your workspace, read it, then run that file.".into(),
        };
    }
    if let Some(lock) = mlc_protocol::locks::default_lock(argv0) {
        PolicyDecision::Deny { reason: mlc_protocol::locks::deny_line(argv0, lock.instead) }
    } else if ALLOW.contains(&argv0) {
        PolicyDecision::Allow
    } else {
        PolicyDecision::Ask { reason: format!("`{argv0}` is not a known tool"), signature: argv0.to_string() }
    }
}

// ───────────────────────────── the fake agent turn ─────────────────────────────

struct Turn<'a> {
    weak: &'a Weak<MockInner>,
    agent: AgentId,
    category: CategoryId,
    room: Room,
    msg: MessageId,
    cancel: Arc<AtomicBool>,
    delay: Duration,
    /// The permission request this turn raised (withdrawn if the turn ends first).
    permission: Cell<Option<PermissionId>>,
}

enum Halt {
    Gone,
    Cancelled,
}

impl Turn<'_> {
    fn live(&self) -> Result<Arc<MockInner>, Halt> {
        let inner = self.weak.upgrade().ok_or(Halt::Gone)?;
        if self.cancel.load(Ordering::SeqCst) {
            return Err(Halt::Cancelled);
        }
        Ok(inner)
    }

    fn sleep(&self, d: Duration) -> Result<(), Halt> {
        if !d.is_zero() {
            std::thread::sleep(d);
        }
        self.live().map(|_| ())
    }

    /// Apply a delta to the streaming message; returns the new parts count.
    fn delta(&self, delta: PartDelta) -> Result<usize, Halt> {
        let inner = self.live()?;
        let mut db = inner.db.lock();
        let m = MockInner::find_message(&mut db, self.room, self.msg).ok_or(Halt::Gone)?;
        m.apply(&delta);
        let len = m.parts.len();
        inner.emit(Event::MessageDelta { id: self.msg, category: self.category, room: self.room, delta });
        Ok(len)
    }

    fn push(&self, part: Part) -> Result<usize, Halt> { self.delta(PartDelta::Push { part }) }

    fn parts_len(&self) -> Result<usize, Halt> {
        let inner = self.live()?;
        let mut db = inner.db.lock();
        Ok(MockInner::find_message(&mut db, self.room, self.msg).map(|m| m.parts.len()).unwrap_or(0))
    }

    fn set_state(&self, state: AgentState) -> Result<(), Halt> {
        let inner = self.live()?;
        let mut db = inner.db.lock();
        if let Some(a) = db.agents.iter_mut().find(|a| a.id == self.agent) {
            if a.state == AgentState::Stopped {
                return Err(Halt::Cancelled);
            }
            a.state = state;
            let a = a.clone();
            inner.emit(Event::AgentUpserted(a));
        }
        Ok(())
    }

    fn stream(&self, text: &str, reasoning: bool) -> Result<(), Halt> {
        let index = self.parts_len()?;
        let delay = if reasoning { self.delay / 3 } else { self.delay };
        for word in text.split_inclusive(' ') {
            let text = word.to_string();
            self.delta(if reasoning { PartDelta::Reasoning { index, text } } else { PartDelta::Text { index, text } })?;
            self.sleep(delay)?;
        }
        Ok(())
    }

    fn await_permission(&self, rx: &smpsc::Receiver<PermissionResolution>) -> Result<PermissionResolution, Halt> {
        loop {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(r) => return Ok(r),
                Err(smpsc::RecvTimeoutError::Timeout) => {
                    self.live()?;
                }
                Err(smpsc::RecvTimeoutError::Disconnected) => return Ok(PermissionResolution::Denied { reason: None }),
            }
        }
    }
}

fn keyword(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| w.len() > 3)
        .max_by_key(|w| w.len())
        .unwrap_or("main")
        .to_string()
}

fn run_turn(weak: &Weak<MockInner>, agent: AgentId, prompt: Option<(Room, MessageId)>, user_text: &str) {
    // ── set up the streaming message ──
    let Some(inner) = weak.upgrade() else { return };
    let cancel = Arc::new(AtomicBool::new(false));
    let (turn_no, info, msg) = {
        let mut db = inner.db.lock();
        let Some(info) = db.agents.iter().find(|a| a.id == agent).cloned() else { return };
        if info.state == AgentState::Stopped {
            return;
        }
        // The prompt was deleted (or its room cleared) while the turn was queued.
        if let Some((room, id)) = prompt
            && !db.messages.get(&room).is_some_and(|l| l.iter().any(|m| m.id == id))
        {
            return;
        }
        let turn_no = {
            let t = db.turns.entry(agent).or_insert(0);
            *t += 1;
            *t
        };
        let msg = Message {
            id: MessageId::new(),
            category: info.category,
            room: info.room,
            author: Author::Agent(agent),
            created_ms: now_ms(),
            parts: vec![],
            status: MessageStatus::Streaming,
            place: Default::default(),
        };
        db.running.insert(agent, (msg.id, cancel.clone()));
        let msg = inner.insert_message(&mut db, msg);
        (turn_no, info, msg)
    };
    let delay = inner.opts.word_delay;
    let every = inner.opts.permission_every;
    drop(inner);

    let turn = Turn { weak, agent, category: info.category, room: info.room, msg: msg.id, cancel: cancel.clone(), delay, permission: Cell::new(None) };
    let result = turn_body(&turn, &info, turn_no, every, user_text);

    // ── finish ──
    let Some(inner) = weak.upgrade() else { return };
    let mut db = inner.db.lock();
    let status = match result {
        Ok(()) => MessageStatus::Complete,
        Err(Halt::Cancelled) => MessageStatus::Cancelled,
        Err(Halt::Gone) => MessageStatus::Failed { error: "agent went away".into() },
    };
    // Withdraw the permission this turn was waiting on, if still pending.
    if let Some(id) = turn.permission.get()
        && db.permissions.iter().any(|p| p.id == id)
    {
        let _ = inner.resolve_permission(&mut db, id, PermissionResolution::Denied { reason: Some("turn cancelled".into()) });
    }
    inner.end_turn(&mut db, info.room, msg.id, status);
    // A newer turn may have started meanwhile (the agent was stopped and
    // restarted): it owns the running slot and the agent's state.
    let ours = db.running.get(&agent).is_some_and(|(id, _)| *id == msg.id);
    if ours {
        db.running.remove(&agent);
    }
    if let Some(a) = db.agents.iter_mut().find(|a| a.id == agent) {
        if ours && a.state != AgentState::Stopped {
            a.state = AgentState::Idle;
        }
        a.input_tokens += 1834 + 40 * user_text.len() as u64;
        a.output_tokens += 220;
        usage::charge_turn(a, 1834 + 40 * user_text.len() as u64, 220);
        let a = a.clone();
        inner.emit(Event::AgentUpserted(a));
    }
    // The provider's meter moves (`mock/usage.rs`).
    inner.usage_after_turn(&mut db, &info, 1834 + 40 * user_text.len() as u64, 220);
}

fn turn_body(t: &Turn<'_>, info: &AgentInfo, turn_no: u32, every: u32, user_text: &str) -> Result<(), Halt> {
    // Prompts about a skill, a plan, a question or a kind of file have their own scripted turn.
    if let Some(done) = skills::scripted_turn(t, info, user_text) {
        return done;
    }
    let kw = keyword(user_text);
    t.set_state(AgentState::Thinking)?;
    t.push(Part::ContextInjected { summary: "Repo map (214 files, focus: request) + channel digest".into(), tokens: 1834 })?;
    t.sleep(t.delay)?;

    let reasoning = format!(
        "The user is asking about \"{}\". I should look at the repo map first, grep for `{kw}` to find the relevant code, \
         then make a focused change in my workspace and commit it on my branch.",
        user_text.chars().take(80).collect::<String>()
    );
    t.stream(&reasoning, true)?;

    t.set_state(AgentState::RunningTool { name: "grep".into() })?;
    let call_id = format!("call_{turn_no}_1");
    t.push(Part::ToolCall { call_id: call_id.clone(), name: "grep".into(), input: json!({ "pattern": kw, "limit": 20 }) })?;
    t.sleep(t.delay * 4)?;
    let hits = seed::signature_grep(&kw, 3);
    let output = if hits.is_empty() {
        format!("crates/mlc-agent/src/lib.rs:42:    // TODO: handle {kw}\ncrates/mlc-daemon/src/lib.rs:118:    let {kw} = ...;")
    } else {
        hits.iter().map(|h| format!("{}:{}: {}", h.path, h.line, h.text)).collect::<Vec<_>>().join("\n")
    };
    t.push(Part::ToolResult { call_id, output, is_error: false })?;

    let mut tests_ran = false;
    if every > 0 && turn_no.is_multiple_of(every) {
        // ── permission request ──
        let inner = t.live()?;
        let (tx, rx) = smpsc::channel();
        let request = PermissionRequest {
            id: PermissionId::new(),
            agent: t.agent,
            category: t.category,
            subject: PermissionSubject::Command { command: "cargo test --workspace -- --nocapture".into(), cwd: info.workdir.clone() },
            reason: "`--nocapture` runs are not on the allow list for workspace-write mode".into(),
            signature: "cargo test --nocapture --workspace".into(),
            resolution: PermissionResolution::Pending,
            created_ms: now_ms(),
            deadline_ms: None,
            decided_by_timeout: false,
            recommended: None,
        };
        {
            let mut db = inner.db.lock();
            // Cancelled meanwhile: raise nothing (the finish block would not see it).
            if t.cancel.load(Ordering::SeqCst) {
                return Err(Halt::Cancelled);
            }
            db.permissions.push(request.clone());
            db.waiters.insert(request.id, tx);
            t.permission.set(Some(request.id));
            // Under the lock: a withdrawal can't overtake the request.
            inner.emit(Event::PermissionRequested(request.clone()));
        }
        drop(inner);
        t.push(Part::Permission { request: request.clone() })?;
        t.set_state(AgentState::AwaitingPermission { request: request.id })?;
        match t.await_permission(&rx)? {
            PermissionResolution::Allowed { .. } => {
                t.set_state(AgentState::RunningTool { name: "bash".into() })?;
                let call_id = format!("call_{turn_no}_2");
                t.push(Part::ToolCall { call_id: call_id.clone(), name: "bash".into(), input: json!({ "command": "cargo test --workspace -- --nocapture" }) })?;
                t.sleep(t.delay * 6)?;
                t.push(Part::ToolResult { call_id, output: "running 42 tests\n...\ntest result: ok. 42 passed; 0 failed; 0 ignored".into(), is_error: false })?;
                tests_ran = true;
            }
            PermissionResolution::Denied { reason } => {
                let why = reason.map(|r| format!(" ({r})")).unwrap_or_default();
                t.push(Part::Text { text: format!("Permission denied{why}; I'll skip the test run.") })?;
            }
            PermissionResolution::Pending => {}
        }
        t.set_state(AgentState::Thinking)?;
    }

    let reply = format!(
        "I looked into **{kw}**. Here's what I did:\n\n\
         1. Read the matching code (see the `grep` call above)\n\
         2. Made a small, focused change in my branch `{branch}`\n\
         3. {tests}\n\n\
         ```rust\nfn {fname}() -> Result<()> {{\n    // updated by {name}\n    Ok(())\n}}\n```\n\n\
         The change is committed. Say *merge* when you want it on `main`.",
        branch = info.branch,
        tests = if tests_ran { "Ran `cargo test` — all green" } else { "Kept the change small enough not to need a full test run" },
        fname = slug(&kw).replace('-', "_"),
        name = info.spec.name,
    );
    t.stream(&reply, false)?;

    // ── commit ──
    let inner = t.live()?;
    let changeset = {
        let mut db = inner.db.lock();
        let file = format!("src/{}.rs", slug(&kw).replace('-', "_"));
        let diff = vec![FileChange {
            path: file.clone(),
            kind: FileChangeKind::Modified,
            diff: Some(format!(
                "--- a/{file}\n+++ b/{file}\n@@ -1,3 +1,4 @@\n fn {f}() -> Result<()> {{\n+    // updated by {n}\n     Ok(())\n }}\n",
                f = slug(&kw).replace('-', "_"),
                n = info.spec.name
            )),
        }];
        if t.cancel.load(Ordering::SeqCst) {
            return Err(Halt::Cancelled);
        }
        inner.commit(&mut db, t.category, &info.branch, Author::Agent(t.agent), &format!("{}: handle {kw}", info.spec.name), 1, Some(diff))
    };
    drop(inner);
    t.push(Part::Commit { changeset: changeset.id, summary: changeset.message.clone(), files_changed: changeset.files_changed })?;
    t.push(Part::Usage { input_tokens: 1834 + 40 * user_text.len() as u64, output_tokens: 220, cached_tokens: 1200 })?;
    Ok(())
}

// ───────────────────────────── fake sub-zero ─────────────────────────────

fn sz_err(code: ErrorCode, msg: impl Into<String>) -> String { rpc_err(code, msg) }

fn signature_of(argv: &[String]) -> String {
    let base = |s: &String| s.rsplit('/').next().unwrap_or(s).to_string();
    let mut it = argv.iter();
    let Some(first) = it.next() else { return String::new() };
    let mut sig = base(first);
    // `node …/vite dev` → `vite dev`
    if sig == "node" && let Some(script) = it.next() {
        sig = base(script);
    }
    if let Some(sub) = it.find(|a| !a.starts_with('-')) {
        sig.push(' ');
        sig.push_str(sub);
    }
    sig
}

/// What a new mock process looks like.
pub(super) struct ProcSpec {
    pub owner: ProcOwner,
    pub argv: Vec<String>,
    pub lifetime: LifetimeKind,
    pub estimate: EstimateSource,
    /// Deadline relative to the start, for bounded processes.
    pub budget_ms: Option<u64>,
    pub started_ago_ms: u64,
    pub mem_bytes: u64,
    pub cpu_cores: f32,
    pub tracked_via: TrackedVia,
}

impl ProcSpec {
    pub(super) fn new(owner: ProcOwner, argv: &[&str], lifetime: LifetimeKind) -> Self {
        ProcSpec {
            owner,
            argv: argv.iter().map(|s| s.to_string()).collect(),
            lifetime,
            estimate: EstimateSource::Unknown,
            budget_ms: None,
            started_ago_ms: 0,
            mem_bytes: 32 * MIB,
            cpu_cores: 0.05,
            tracked_via: TrackedVia::Tag,
        }
    }
}

impl Db {
    /// Store `msg` at the end of its room, with the next place in the store's order. No events: see
    /// [`MockInner::insert_message`].
    fn push_message(&mut self, mut msg: Message) -> Message {
        self.last_seq += 1;
        msg.place = Place { seq: self.last_seq, cuts: Vec::new() };
        self.messages.entry(msg.room).or_default().push(msg.clone());
        msg
    }

    fn sz_init(&mut self) {
        self.sz.next_pid = 40_100;
        self.sz.started_ms = now_ms().saturating_sub(3 * 3_600_000);
        let subzero = ProcSpec {
            mem_bytes: 18 * MIB,
            cpu_cores: 0.02,
            started_ago_ms: 3 * 3_600_000,
            tracked_via: TrackedVia::Launched,
            ..ProcSpec::new(ProcOwner::SubZero, &["subzero", "run"], LifetimeKind::Daemon)
        };
        self.sz_add(subzero);
        let mlcd = self.sz_add(ProcSpec {
            mem_bytes: 142 * MIB,
            cpu_cores: 0.15,
            started_ago_ms: 3 * 3_600_000 - 2_000,
            tracked_via: TrackedVia::Launched,
            ..ProcSpec::new(ProcOwner::Daemon("mlcd".into()), &["mlcd"], LifetimeKind::Daemon)
        });
        self.sz_add(ProcSpec {
            mem_bytes: 380 * MIB,
            cpu_cores: 0.3,
            started_ago_ms: 3 * 3_600_000 - 3_000,
            tracked_via: TrackedVia::Launched,
            ..ProcSpec::new(ProcOwner::Ui, &["malachite-ui"], LifetimeKind::Daemon)
        });
        self.sz.daemons = vec![
            DaemonInfo {
                name: "mlcd".into(),
                path: paths::daemons_dir().join("mlcd.bash"),
                enabled: true,
                header: DaemonHeader {
                    description: Some("Malachite core daemon (agents, VCS, index)".into()),
                    mem_bytes: Some(2 * GIB),
                    cpu_cores: Some(2.0),
                    restart: RestartPolicy::Always,
                },
                running: Some(mlcd.key),
                restarts: 0,
                last_exit: None,
                stale: false,
                binary: None,
            },
            DaemonInfo {
                name: "docs-preview".into(),
                path: paths::daemons_dir().join("docs-preview.bash"),
                enabled: false,
                header: DaemonHeader {
                    description: Some("mdbook serve for the docs site".into()),
                    mem_bytes: Some(256 * MIB),
                    cpu_cores: Some(0.5),
                    restart: RestartPolicy::OnFailure,
                },
                running: None,
                restarts: 0,
                last_exit: Some(ProcState::Exited { code: Some(0), signal: None }),
                stale: false,
                binary: None,
            },
        ];
        let now = now_ms();
        self.sz.builds = vec![
            UiBuild {
                id: "2026-12-17-a41f".into(),
                path: paths::ui_builds_dir().join("2026-12-17-a41f"),
                created_ms: now.saturating_sub(20 * 60_000),
                status: UiBuildStatus::Candidate,
                current: false,
                previous: false,
                note: Some("Quill: denser process rows and a budget meter (staged from #ui)".into()),
                origin: UiOrigin::default(),
                built_against: None,
                release: None,
                behind_release: None,
            },
            UiBuild {
                id: "2026-12-15-7c1e".into(),
                path: paths::ui_builds_dir().join("2026-12-15-7c1e"),
                created_ms: now.saturating_sub(2 * 86_400_000),
                status: UiBuildStatus::Good,
                current: true,
                previous: false,
                note: None,
                origin: UiOrigin::default(),
                built_against: None,
                release: None,
                behind_release: None,
            },
        ];
    }

    /// Add a process (no event).
    pub(super) fn sz_add(&mut self, spec: ProcSpec) -> ProcInfo {
        let now = now_ms();
        let pid = self.sz.next_pid;
        self.sz.next_pid += 7;
        let started_ms = now.saturating_sub(spec.started_ago_ms);
        let deadline_ms = match spec.lifetime {
            LifetimeKind::Bounded => spec.budget_ms.map(|b| started_ms + b),
            _ => None,
        };
        let state = if deadline_ms.is_some_and(|d| d < now) { ProcState::Overdue } else { ProcState::Running };
        let p = ProcInfo {
            key: ProcKey { pid, start_us: started_ms * 1000 + pid as u64 % 1000 },
            ppid: 1,
            pgid: pid,
            signature: signature_of(&spec.argv),
            owner: spec.owner,
            argv: spec.argv,
            started_ms,
            lifetime: spec.lifetime,
            estimate: spec.estimate,
            deadline_ms,
            mem_bytes: spec.mem_bytes,
            cpu_cores: spec.cpu_cores,
            state,
            tracked_via: spec.tracked_via,
        };
        self.sz.procs.push(p.clone());
        p
    }

    fn sz_budget(&self) -> BudgetUsage {
        let o = &self.sz.overrides;
        let budget = Budget {
            cpu_cores: o.cpu_cores.unwrap_or(MOCK_CORES as f32),
            mem_bytes: o.mem_bytes.unwrap_or(MOCK_MEM - o.headroom_bytes.unwrap_or(MOCK_HEADROOM)),
            gpu_mem_bytes: o.gpu_mem_bytes.unwrap_or(MOCK_GPU),
            disk_bytes: o.disk_bytes,
        };
        // mlcd and the UI get a reserve; live agents share the rest equally.
        let reserve = Budget { cpu_cores: 1.0, mem_bytes: GIB, gpu_mem_bytes: GIB, disk_bytes: None };
        let mut owners: Vec<ProcOwner> = Vec::new();
        for p in &self.sz.procs {
            if !owners.contains(&p.owner) {
                owners.push(p.owner.clone());
            }
        }
        let agents = owners.iter().filter(|o| matches!(o, ProcOwner::Agent(_))).count().max(1);
        let agent_share = Budget {
            cpu_cores: ((budget.cpu_cores - 2.0 * reserve.cpu_cores) / agents as f32).max(0.5),
            mem_bytes: budget.mem_bytes.saturating_sub(2 * reserve.mem_bytes) / agents as u64,
            gpu_mem_bytes: budget.gpu_mem_bytes.saturating_sub(2 * reserve.gpu_mem_bytes) / agents as u64,
            disk_bytes: None,
        };
        let per_owner = owners
            .into_iter()
            .map(|owner| {
                let mine = self.sz.procs.iter().filter(|p| p.owner == owner);
                let (cpu, mem, n) = mine.fold((0.0f32, 0u64, 0u32), |(c, m, n), p| (c + p.cpu_cores, m + p.mem_bytes, n + 1));
                let share = if matches!(owner, ProcOwner::Agent(_)) { agent_share.clone() } else { reserve.clone() };
                OwnerUsage { owner, share, cpu_cores: cpu, mem_bytes: mem, procs: n }
            })
            .collect();
        BudgetUsage {
            hardware: Hardware {
                cpu_model: "Apple M2 Pro (mock)".into(),
                cores: MOCK_CORES,
                perf_cores: 6,
                efficiency_cores: 4,
                mem_bytes: MOCK_MEM,
            },
            cpu_cores: self.sz.procs.iter().map(|p| p.cpu_cores).sum(),
            mem_bytes: self.sz.procs.iter().map(|p| p.mem_bytes).sum(),
            budget,
            per_owner,
        }
    }

    fn sz_proc_mut(&mut self, key: ProcKey) -> Result<&mut ProcInfo, String> {
        self.sz.procs.iter_mut().find(|p| p.key == key).ok_or_else(|| not_found("process"))
    }
}

impl MockInner {
    fn sz_emit(&self, ev: SzEvent) { self.emit(Event::Subzero(ev)); }

    fn sz_emit_budget(&self, db: &Db) { self.sz_emit(SzEvent::BudgetUpdated(db.sz_budget())); }

    /// Remove a process and announce its exit.
    fn sz_exit(&self, db: &mut Db, key: ProcKey, state: ProcState) -> Option<ProcInfo> {
        let ix = db.sz.procs.iter().position(|p| p.key == key)?;
        let p = db.sz.procs.remove(ix);
        self.sz_emit(SzEvent::ProcExited { key, owner: p.owner.clone(), state });
        Some(p)
    }

    /// Terminate everything `owner` owns.
    fn sz_release(&self, db: &mut Db, owner: &ProcOwner) {
        let keys: Vec<ProcKey> = db.sz.procs.iter().filter(|p| &p.owner == owner).map(|p| p.key).collect();
        if keys.is_empty() {
            return;
        }
        for key in keys {
            self.sz_exit(db, key, ProcState::Exited { code: None, signal: Some(15) });
        }
        self.sz_emit_budget(db);
    }

    fn sz_start_daemon(&self, db: &mut Db, name: &str) -> ProcKey {
        let argv = if name == "mlcd" { vec!["mlcd".to_string()] } else { vec!["/bin/bash".into(), format!("{name}.bash")] };
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let p = db.sz_add(ProcSpec {
            mem_bytes: 64 * MIB,
            cpu_cores: 0.05,
            tracked_via: TrackedVia::Launched,
            ..ProcSpec::new(ProcOwner::Daemon(name.to_string()), &argv, LifetimeKind::Daemon)
        });
        self.sz_emit(SzEvent::ProcStarted(p.clone()));
        p.key
    }

    fn handle_subzero(&self, db: &mut Db, request: SzRequest) -> Result<SzResponse, String> {
        Ok(match request {
            SzRequest::Hello { .. } => SzResponse::Hello {
                protocol_version: SUBZERO_PROTOCOL_VERSION,
                version: "mock".into(),
                build: Some(mlc_protocol::build::current("subzero")),
            },
            SzRequest::ActivateRelease { .. } | SzRequest::RollbackRelease => {
                return Err(sz_err(ErrorCode::Unavailable, "releases are not available on the mock"));
            }
            SzRequest::RestartUi => SzResponse::Ok,
            SzRequest::ListReleases => SzResponse::Releases(Self::mock_releases(db)),
            SzRequest::Subscribe | SzRequest::RenewLease { .. } | SzRequest::LaunchUi { .. } | SzRequest::Shutdown => SzResponse::Ok,
            SzRequest::Status => {
                SzResponse::Status(SzStatus {
                    version: "mock".into(),
                    run: "mock-run".into(),
                    pid: 40_100,
                    started_ms: db.sz.started_ms,
                    launchd: false,
                    procs: db.sz.procs.len() as u32,
                    overdue: db.sz.procs.iter().filter(|p| p.state == ProcState::Overdue).count() as u32,
                    unbounded: db.sz.procs.iter().filter(|p| p.lifetime == LifetimeKind::Unbounded).count() as u32,
                })
            }
            SzRequest::ListProcs { owner } => {
                SzResponse::Procs(db.sz.procs.iter().filter(|p| owner.as_ref().is_none_or(|o| &p.owner == o)).cloned().collect())
            }
            SzRequest::Register { pid, owner, lifetime, deadline_ms, signature } => {
                let mut spec = ProcSpec::new(owner, &[&format!("pid-{pid}")], lifetime);
                spec.tracked_via = TrackedVia::Registered;
                if let Some(d) = deadline_ms {
                    spec.budget_ms = Some(d.saturating_sub(now_ms()));
                    spec.estimate = EstimateSource::Hint;
                }
                let mut p = db.sz_add(spec);
                if let Some(sig) = signature {
                    p.signature = sig.clone();
                    db.sz_proc_mut(p.key)?.signature = sig;
                }
                self.sz_emit(SzEvent::ProcStarted(p.clone()));
                self.sz_emit_budget(db);
                SzResponse::Proc(p)
            }
            SzRequest::ReleaseOwner { owner } => {
                self.sz_release(db, &owner);
                SzResponse::Ok
            }
            SzRequest::Extend { key, by_ms } => {
                let now = now_ms();
                let p = db.sz_proc_mut(key)?;
                match by_ms {
                    Some(ms) => {
                        if p.lifetime == LifetimeKind::Unbounded {
                            p.lifetime = LifetimeKind::Bounded;
                        }
                        p.estimate = EstimateSource::Hint;
                        p.deadline_ms = Some(p.deadline_ms.unwrap_or(now).max(now) + ms);
                        if p.state == ProcState::Overdue {
                            p.state = ProcState::Running;
                        }
                    }
                    // Acknowledge: stop flagging (an overdue process keeps running).
                    None => {
                        if p.state == ProcState::Overdue {
                            p.state = ProcState::Running;
                        }
                    }
                }
                let p = p.clone();
                self.sz_emit(SzEvent::ProcUpdated(p.clone()));
                SzResponse::Proc(p)
            }
            SzRequest::Kill { key } => {
                if self.sz_exit(db, key, ProcState::Exited { code: None, signal: Some(15) }).is_none() {
                    return Err(not_found("process"));
                }
                self.sz_emit_budget(db);
                SzResponse::Ok
            }
            SzRequest::PromoteToDaemon { key, name } => {
                let name = name.trim().to_string();
                let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if !valid {
                    return Err(sz_err(ErrorCode::BadRequest, "daemon names use letters, digits, '-' and '_'"));
                }
                if db.sz.daemons.iter().any(|d| d.name == name) {
                    return Err(sz_err(ErrorCode::Conflict, format!("daemon `{name}` already exists")));
                }
                let p = db.sz_proc_mut(key)?.clone();
                let d = DaemonInfo {
                    path: paths::daemons_dir().join(format!("{name}.bash")),
                    name,
                    enabled: false,
                    header: DaemonHeader { description: Some(format!("Promoted from `{}`", p.argv.join(" "))), ..DaemonHeader::default() },
                    running: None,
                    restarts: 0,
                    last_exit: None,
                    stale: false,
                    binary: None,
                };
                db.sz.daemons.push(d.clone());
                db.sz.daemons.sort_by(|a, b| a.name.cmp(&b.name));
                self.sz_emit(SzEvent::DaemonChanged(d.clone()));
                SzResponse::Daemon(d)
            }
            SzRequest::Budget => SzResponse::Budget(db.sz_budget()),
            SzRequest::SetBudget { overrides } => {
                db.sz.overrides = overrides;
                let b = db.sz_budget();
                self.sz_emit(SzEvent::BudgetUpdated(b.clone()));
                SzResponse::Budget(b)
            }
            SzRequest::ListDaemons => SzResponse::Daemons(db.sz.daemons.clone()),
            SzRequest::EnableDaemon { name } => {
                let ix = db.sz.daemons.iter().position(|d| d.name == name).ok_or_else(|| not_found("daemon"))?;
                if db.sz.daemons[ix].running.is_none() {
                    let key = self.sz_start_daemon(db, &name);
                    db.sz.daemons[ix].running = Some(key);
                    self.sz_emit_budget(db);
                }
                let d = &mut db.sz.daemons[ix];
                d.enabled = true;
                let d = d.clone();
                self.sz_emit(SzEvent::DaemonChanged(d.clone()));
                SzResponse::Daemon(d)
            }
            SzRequest::DisableDaemon { name } => {
                let ix = db.sz.daemons.iter().position(|d| d.name == name).ok_or_else(|| not_found("daemon"))?;
                let exit = ProcState::Exited { code: None, signal: Some(15) };
                if let Some(key) = db.sz.daemons[ix].running.take() {
                    self.sz_exit(db, key, exit.clone());
                    db.sz.daemons[ix].last_exit = Some(exit);
                    self.sz_emit_budget(db);
                }
                let d = &mut db.sz.daemons[ix];
                d.enabled = false;
                let d = d.clone();
                self.sz_emit(SzEvent::DaemonChanged(d.clone()));
                SzResponse::Daemon(d)
            }
            SzRequest::RestartDaemon { name } => {
                let ix = db.sz.daemons.iter().position(|d| d.name == name).ok_or_else(|| not_found("daemon"))?;
                if !db.sz.daemons[ix].enabled {
                    return Err(sz_err(ErrorCode::BadRequest, format!("daemon `{name}` is not enabled")));
                }
                let exit = ProcState::Exited { code: None, signal: Some(15) };
                if let Some(old) = db.sz.daemons[ix].running.take() {
                    self.sz_exit(db, old, exit.clone());
                }
                let key = self.sz_start_daemon(db, &name);
                let d = &mut db.sz.daemons[ix];
                d.running = Some(key);
                d.restarts += 1;
                d.last_exit = Some(exit);
                let d = d.clone();
                self.sz_emit(SzEvent::DaemonChanged(d.clone()));
                self.sz_emit_budget(db);
                SzResponse::Daemon(d)
            }
            SzRequest::ListUiBuilds => SzResponse::UiBuilds(db.sz.builds.clone()),
            SzRequest::StageUiBuild { binary: _, note } => {
                let now = now_ms();
                let id = format!("mock-{now}-{}", db.sz.builds.len());
                let b = UiBuild {
                    path: paths::ui_builds_dir().join(&id),
                    id,
                    created_ms: now,
                    status: UiBuildStatus::Candidate,
                    current: false,
                    previous: false,
                    note,
                    origin: UiOrigin::default(),
                    built_against: None,
                    release: None,
                    behind_release: None,
                };
                db.sz.builds.insert(0, b.clone());
                self.sz_emit(SzEvent::UiBuildChanged(b.clone()));
                SzResponse::UiBuild(b)
            }
            SzRequest::ApplyUiBuild { id } => {
                let ix = db.sz.builds.iter().position(|b| b.id == id).ok_or_else(|| not_found("UI build"))?;
                if db.sz.builds[ix].status == UiBuildStatus::Bad {
                    return Err(sz_err(ErrorCode::BadRequest, "this build crashed during probation"));
                }
                if db.sz.builds[ix].current {
                    return Ok(SzResponse::UiBuild(db.sz.builds[ix].clone()));
                }
                let mut changed = Vec::new();
                for (i, b) in db.sz.builds.iter_mut().enumerate() {
                    let (cur, prev) = (b.current, b.previous);
                    b.previous = b.current;
                    b.current = i == ix;
                    if b.current {
                        b.previous = false;
                    }
                    if (cur, prev) != (b.current, b.previous) {
                        changed.push(b.clone());
                    }
                }
                // The mock "survives" probation immediately.
                db.sz.builds[ix].status = UiBuildStatus::Good;
                let applied = db.sz.builds[ix].clone();
                for b in changed {
                    let b = if b.id == applied.id { applied.clone() } else { b };
                    self.sz_emit(SzEvent::UiBuildChanged(b));
                }
                SzResponse::UiBuild(applied)
            }
            SzRequest::RollbackUi => {
                let to = db.sz.builds.iter().position(|b| b.previous).ok_or_else(|| sz_err(ErrorCode::BadRequest, "no previous UI build"))?;
                let from = db.sz.builds.iter().position(|b| b.current);
                for (i, b) in db.sz.builds.iter_mut().enumerate() {
                    b.current = i == to;
                    b.previous = Some(i) == from;
                }
                let to_id = db.sz.builds[to].id.clone();
                let from_id = from.map(|f| db.sz.builds[f].id.clone()).unwrap_or_default();
                self.sz_emit(SzEvent::UiRolledBack { from: from_id, to: to_id, reason: "requested by the user".into() });
                let changed: Vec<UiBuild> = db.sz.builds.iter().filter(|b| b.current || b.previous).cloned().collect();
                for b in changed {
                    self.sz_emit(SzEvent::UiBuildChanged(b));
                }
                SzResponse::Ok
            }
            // C3 schedules (mock/schedules.rs).
            req @ (SzRequest::ScheduleAdd { .. }
            | SzRequest::ScheduleList
            | SzRequest::ScheduleRemove { .. }
            | SzRequest::SchedulePause { .. }
            | SzRequest::ScheduleResume { .. }
            | SzRequest::ScheduleUndelivered
            | SzRequest::ScheduleDelivered { .. }) => return self.handle_schedule(db, req),
        })
    }
}

mod agentic;
mod builds;
mod capabilities;
mod files;
mod live_turn;
mod manage;
mod providers;
mod schedules;
mod seed;
mod mcp;
mod policy;
mod skills;
mod storage;
mod updates;
mod usage;
mod watches;
mod workflows;
pub use workflows::{MockBeat, demo_spec};
