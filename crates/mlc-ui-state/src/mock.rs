//! [`MockSource`]: an in-memory implementation of the Malachite protocol so
//! the UI runs (and can be tested) without a daemon.
//!
//! It is seeded with demo categories, channels, forum threads, messages and
//! agents. Every agent has a worker thread that answers human messages with a
//! fake streamed turn: `ContextInjected` → reasoning (word by word) → a tool
//! call + result → (every Nth turn) a permission request that blocks until
//! `ResolvePermission` → streamed text → a commit → usage.

use crate::source::{BoxFuture, ConnectionState, DataSource, SourceEvent, Subscribers};
use futures::FutureExt;
use futures::channel::mpsc;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as smpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;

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
    db: Mutex<Db>,
    subscribers: Subscribers,
}

enum WorkerCmd {
    User { text: String },
}

#[derive(Default)]
struct Db {
    categories: Vec<Category>,
    channels: Vec<Channel>,
    threads: Vec<ForumThread>,
    messages: HashMap<Room, Vec<Message>>,
    agents: Vec<AgentInfo>,
    workers: HashMap<AgentId, smpsc::Sender<WorkerCmd>>,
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
    diffs: HashMap<ChangesetId, Vec<FileChange>>,
    index: HashMap<CategoryId, IndexStats>,
}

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
    /// Seeded demo source with default timing.
    pub fn new() -> MockSource { Self::with_options(MockOptions::default()) }

    pub fn with_options(opts: MockOptions) -> MockSource {
        let seed = opts.seed_demo;
        let inner = Arc::new(MockInner { opts, db: Mutex::new(Db::default()), subscribers: Subscribers::default() });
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
        let src = MockSource { inner };
        if seed {
            src.seed_demo();
        }
        src
    }

    /// Handle a request synchronously (the [`DataSource::call`] future is always ready).
    pub fn handle(&self, request: Request) -> Result<Response, String> { self.inner.handle(&self.inner, request) }

    /// Push `event` to every subscriber as if the daemon had sent it (tests,
    /// demos). The mock's own data is not changed, so a later refetch may
    /// undo its effect on an [`crate::AppStore`].
    pub fn emit(&self, event: Event) { self.inner.emit(event) }

    fn seed_demo(&self) {
        seed::seed(&self.inner);
    }
}

impl DataSource for MockSource {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        futures::future::ready(self.handle(request)).boxed()
    }

    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.inner.subscribers.subscribe(ConnectionState::Connected) }

    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }

    fn name(&self) -> &'static str { "mock" }
}

impl MockInner {
    fn emit(&self, ev: Event) { self.subscribers.event(ev); }

    fn handle(&self, this: &Arc<MockInner>, request: Request) -> Result<Response, String> {
        let mut db = self.db.lock();
        let db = &mut *db;
        Ok(match request {
            Request::Hello { .. } => Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "mock".into() },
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
                    Self::stop_worker(db, a);
                }
                db.categories.retain(|c| c.id != id);
                db.channels.retain(|c| c.category != id);
                db.threads.retain(|t| t.category != id);
                db.messages.retain(|_, v| v.first().is_none_or(|m| m.category != id));
                db.agents.retain(|a| a.category != id);
                db.permissions.retain(|p| p.category != id);
                db.log.remove(&id);
                db.branches.remove(&id);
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
            Request::DeleteChannel { id } => {
                let ch = db.channels.iter().find(|c| c.id == id).cloned().ok_or_else(|| not_found("channel"))?;
                let agents: Vec<AgentId> = db.agents.iter().filter(|a| a.room.channel == id).map(|a| a.id).collect();
                for a in &agents {
                    Self::stop_worker(db, *a);
                }
                db.agents.retain(|a| a.room.channel != id);
                for a in agents {
                    self.emit(Event::AgentRemoved { id: a, category: ch.category });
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
                };
                self.insert_message(db, msg.clone());
                if let Some(agent) = db.agents.iter().find(|a| a.room == room && a.state != AgentState::Stopped)
                    && let Some(w) = db.workers.get(&agent.id) {
                        let _ = w.send(WorkerCmd::User { text });
                    }
                Response::Message(msg)
            }
            Request::CancelMessage { id } => {
                for (mid, flag) in db.running.values() {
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
                    };
                    self.insert_message(db, msg);
                    if let Some(w) = db.workers.get(&info.id) {
                        let _ = w.send(WorkerCmd::User { text });
                    }
                }
                Response::Agent(info)
            }
            Request::StopAgent { id } => {
                if !db.agents.iter().any(|a| a.id == id) {
                    return Err(not_found("agent"));
                }
                Self::stop_worker(db, id);
                let a = db.agents.iter_mut().find(|a| a.id == id).expect("checked");
                a.state = AgentState::Stopped;
                let a = a.clone();
                self.emit(Event::AgentUpserted(a));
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
            Request::SearchSymbols { query, limit, .. } => Response::Symbols(seed::search_symbols(&query, limit as usize)),
            Request::Grep { pattern, limit, .. } => Response::GrepHits(seed::grep(&pattern, limit as usize)),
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
                Response::Merged { head: info.id, conflicts: vec![] }
            }
            Request::ExportGit { branch, .. } => {
                let branch = branch.unwrap_or_else(|| "main".into());
                Response::Exported { sha: "0".repeat(40), git_ref: format!("refs/heads/malachite/{branch}") }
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
                Response::Models(seed::models().into_iter().filter(|m| provider.as_ref().is_none_or(|p| &m.provider == p)).collect())
            }

            // ── misc ──
            Request::GetSetting { key } => Response::Setting(db.settings.get(&key).cloned()),
            Request::SetSetting { key, value } => {
                db.settings.insert(key, value);
                Response::Ok
            }
            Request::Shutdown => Response::Ok,
            // ── VCS GC / sub-zero (mock: inert) ──
            Request::VcsGc { dry_run, .. } => Response::Gc(GcReport { dry_run, ..GcReport::default() }),
            Request::VcsGcRecover { .. } => Response::Ok,
            Request::VcsFsck { .. } => Response::Fsck(FsckReport::default()),
            Request::Subzero { .. } => Response::Subzero(mlc_protocol::subzero::SzResponse::Ok),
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
        let ch = Channel { id: ChannelId::new(), category, name: name.trim().to_string(), kind, topic, position, created_ms: now_ms() };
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

    fn insert_message(&self, db: &mut Db, msg: Message) {
        if let Some(tid) = msg.room.thread
            && let Some(t) = db.threads.iter_mut().find(|t| t.id == tid) {
                t.updated_ms = msg.created_ms.max(t.updated_ms);
                let t = t.clone();
                self.emit(Event::ThreadUpserted(t));
            }
        db.messages.entry(msg.room).or_default().push(msg.clone());
        self.emit(Event::MessageCreated(msg));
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
        // Dropping the sender ends the worker loop after the current turn.
        db.workers.remove(&agent);
        if let Some((_, flag)) = db.running.get(&agent) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    fn spawn_agent(
        &self,
        this: &Arc<MockInner>,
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
        };
        let main_head = db.branches.get(&category).and_then(|b| b.iter().find(|b| b.name == "main")).map(|b| b.head).unwrap_or(ChangesetId::NULL);
        db.branches.entry(category).or_default().push(BranchInfo { name: info.branch.clone(), head: main_head, owner: Some(id) });
        db.agents.push(info.clone());
        self.start_worker(this, db, id);
        self.emit(Event::AgentUpserted(info.clone()));
        Ok(info)
    }

    fn start_worker(&self, this: &Arc<MockInner>, db: &mut Db, agent: AgentId) {
        let (tx, rx) = smpsc::channel();
        db.workers.insert(agent, tx);
        let weak = Arc::downgrade(this);
        let _ = std::thread::Builder::new().name(format!("mock-agent-{agent}")).spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    WorkerCmd::User { text } => run_turn(&weak, agent, &text),
                }
            }
        });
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
    const DENY: &[&str] = &["rm", "unlink", "shred", "rmdir", "sudo", "su", "kill", "killall", "pkill", "xkill", "dd", "shutdown", "reboot", "chown"];
    const ALLOW: &[&str] = &["ls", "cat", "rg", "grep", "cargo", "git", "npm", "pnpm", "node", "python", "make", "go", "sed", "head", "tail", "wc"];
    if command.contains("| sh") || command.contains("| bash") {
        return PolicyDecision::Deny { reason: "piping into a shell interpreter is hard-locked".into() };
    }
    if DENY.contains(&argv0) {
        PolicyDecision::Deny { reason: format!("`{argv0}` is hard-locked; delete files with the VCS `delete_file` tool") }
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

fn run_turn(weak: &Weak<MockInner>, agent: AgentId, user_text: &str) {
    // ── set up the streaming message ──
    let Some(inner) = weak.upgrade() else { return };
    let cancel = Arc::new(AtomicBool::new(false));
    let (turn_no, info, msg) = {
        let mut db = inner.db.lock();
        let Some(info) = db.agents.iter().find(|a| a.id == agent).cloned() else { return };
        if info.state == AgentState::Stopped {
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
        };
        db.running.insert(agent, (msg.id, cancel.clone()));
        inner.insert_message(&mut db, msg.clone());
        (turn_no, info, msg)
    };
    let delay = inner.opts.word_delay;
    let every = inner.opts.permission_every;
    drop(inner);

    let turn = Turn { weak, agent, category: info.category, room: info.room, msg: msg.id, cancel: cancel.clone(), delay };
    let result = turn_body(&turn, &info, turn_no, every, user_text);

    // ── finish ──
    let Some(inner) = weak.upgrade() else { return };
    let mut db = inner.db.lock();
    let status = match result {
        Ok(()) => MessageStatus::Complete,
        Err(Halt::Cancelled) => MessageStatus::Cancelled,
        Err(Halt::Gone) => MessageStatus::Failed { error: "agent went away".into() },
    };
    // Withdraw any permission this turn was waiting on.
    let pending: Vec<PermissionId> = db.permissions.iter().filter(|p| p.agent == agent && db.waiters.contains_key(&p.id)).map(|p| p.id).collect();
    for id in pending {
        let _ = inner.resolve_permission(&mut db, id, PermissionResolution::Denied { reason: Some("turn cancelled".into()) });
    }
    if let Some(m) = MockInner::find_message(&mut db, info.room, msg.id) {
        m.status = status.clone();
        inner.emit(Event::MessageFinished { id: msg.id, category: info.category, room: info.room, status });
    }
    db.running.remove(&agent);
    if let Some(a) = db.agents.iter_mut().find(|a| a.id == agent) {
        if a.state != AgentState::Stopped {
            a.state = AgentState::Idle;
        }
        a.input_tokens += 1834 + 40 * user_text.len() as u64;
        a.output_tokens += 220;
        let a = a.clone();
        inner.emit(Event::AgentUpserted(a));
    }
}

fn turn_body(t: &Turn<'_>, info: &AgentInfo, turn_no: u32, every: u32, user_text: &str) -> Result<(), Halt> {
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
    let hits = seed::grep(&kw, 3);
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
        };
        {
            let mut db = inner.db.lock();
            db.permissions.push(request.clone());
            db.waiters.insert(request.id, tx);
        }
        drop(inner);
        t.push(Part::Permission { request: request.clone() })?;
        {
            let inner = t.live()?;
            inner.emit(Event::PermissionRequested(request.clone()));
        }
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
        inner.commit(&mut db, t.category, &info.branch, Author::Agent(t.agent), &format!("{}: handle {kw}", info.spec.name), 1, Some(diff))
    };
    drop(inner);
    t.push(Part::Commit { changeset: changeset.id, summary: changeset.message.clone(), files_changed: changeset.files_changed })?;
    t.push(Part::Usage { input_tokens: 1834 + 40 * user_text.len() as u64, output_tokens: 220, cached_tokens: 1200 })?;
    Ok(())
}

mod seed;
