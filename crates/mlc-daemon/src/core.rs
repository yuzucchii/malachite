//! Shared daemon state: store, policy, auth, backends, event bus, live
//! (streaming) messages, category runtimes, agent runtimes, pending permissions.

use crate::config::DaemonConfig;
use mlc_agent::AgentHandle;
use mlc_auth::AuthManager;
use mlc_index::{CodeIndex, IndexWatcher};
use mlc_llm::Backend;
use mlc_policy::Policy;
use mlc_protocol::*;
use mlc_store::Store;
use mlc_vcs::{Repo, VcsError, WorkspaceHandle};
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot, watch};

pub(crate) type RpcResult<T> = Result<T, RpcError>;

/// A message that is still streaming: deltas are applied here and
/// checkpointed to the store periodically.
struct LiveMsg {
    msg: Message,
    dirty: bool,
}

/// Per-category runtime: VCS repo + code index (+ fs watcher).
pub(crate) struct CatRt {
    pub id: CategoryId,
    pub root: PathBuf,
    pub repo: Repo,
    pub index: Option<CodeIndex>,
    pub watcher: Mutex<Option<IndexWatcher>>,
}

impl CatRt {
    pub fn index(&self) -> RpcResult<&CodeIndex> {
        self.index.as_ref().ok_or_else(|| {
            RpcError::new(ErrorCode::Unavailable, format!("the code index of this category is unavailable (is {} still there?)", self.root.display()))
        })
    }
}

/// A running agent actor plus its VCS working copy.
pub(crate) struct AgentRt {
    pub handle: AgentHandle,
    pub ws: WorkspaceHandle,
}

pub(crate) struct Core {
    pub cfg: DaemonConfig,
    pub store: Store,
    pub policy: Policy,
    pub auth: AuthManager,
    pub backends: RwLock<HashMap<ProviderId, Backend>>,
    pub bus: broadcast::Sender<Event>,
    live: Mutex<HashMap<MessageId, LiveMsg>>,
    pub cats: RwLock<HashMap<CategoryId, Arc<CatRt>>>,
    pub agents: RwLock<HashMap<AgentId, Arc<AgentRt>>>,
    pub pending: Mutex<HashMap<PermissionId, oneshot::Sender<PermissionResolution>>>,
    /// Set while shutting down: agent state changes are no longer persisted,
    /// so agents come back on the next start.
    pub shutting_down: AtomicBool,
    pub shutdown_tx: watch::Sender<bool>,
    forwards: Mutex<HashMap<(AgentId, AgentId), VecDeque<Instant>>>,
    /// Serializes agent spawns/stops (keeps room/branch bookkeeping simple).
    pub lifecycle: tokio::sync::Mutex<()>,
    /// Per-agent code indexes of the agents' working copies (lazy, in memory).
    pub agent_indexes: Mutex<HashMap<AgentId, Arc<crate::env::AgentIndex>>>,
    /// Agents whose task is finished (`AgentState::Finished`), with their
    /// summary. A finished agent stays finished: later state reports (e.g.
    /// `Stopped` when its actor exits) are rewritten, it receives no more
    /// messages, and its released working copy is never re-materialized.
    finished: Mutex<HashMap<AgentId, String>>,
    /// Finished agents whose release (process, working copy, build dir) is running.
    pub releasing: Mutex<std::collections::HashSet<AgentId>>,
    /// Memory: per-agent-session dedupe (docs/specs/memory-retrieval.md).
    pub memory: crate::memory::MemoryState,
}

/// Agent → agent forwards allowed per pair within [`FORWARD_WINDOW`].
const FORWARD_MAX: usize = 6;
const FORWARD_WINDOW: Duration = Duration::from_secs(120);

impl Core {
    /// Is `path` (absolute) a credential location or the daemon database —
    /// lexically or once symlinks are resolved? Agents may never read or
    /// write those through the daemon's (unsandboxed) file tools.
    pub fn is_secret(&self, path: &Path) -> bool {
        use mlc_agent::fs::real_path;
        let real = real_path(path);
        if mlc_policy::is_secret_path(path) || mlc_policy::is_secret_path(&real) {
            return true;
        }
        let mut dirs = mlc_policy::secret_dirs();
        dirs.push(self.cfg.auth_dir());
        if dirs.iter().any(|d| real.starts_with(real_path(d))) {
            return true;
        }
        let db = real_path(&self.cfg.db_path());
        let (rs, dbs) = (real.to_string_lossy(), db.to_string_lossy());
        rs == dbs || rs.starts_with(&format!("{dbs}-"))
    }

    pub fn new(cfg: DaemonConfig, store: Store, policy: Policy, auth: AuthManager, backends: HashMap<ProviderId, Backend>) -> Self {
        let (bus, _) = broadcast::channel(cfg.bus_capacity.max(16));
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            cfg,
            store,
            policy,
            auth,
            backends: RwLock::new(backends),
            bus,
            live: Mutex::new(HashMap::new()),
            cats: RwLock::new(HashMap::new()),
            agents: RwLock::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            shutdown_tx,
            forwards: Mutex::new(HashMap::new()),
            lifecycle: tokio::sync::Mutex::new(()),
            agent_indexes: Mutex::new(HashMap::new()),
            finished: Mutex::new(HashMap::new()),
            releasing: Mutex::new(Default::default()),
            memory: Default::default(),
        }
    }

    pub fn is_shutting_down(&self) -> bool { self.shutting_down.load(Ordering::SeqCst) }

    pub fn request_shutdown(&self) { let _ = self.shutdown_tx.send(true); }

    // ───────────────────────────── event bus ─────────────────────────────

    /// Persist what needs persisting, then broadcast. Every event of the
    /// daemon goes through here (agents call it via `AgentEnv::emit`).
    ///
    /// Reasoning is broadcast live but never kept: the stored (and in-memory
    /// live) copy of a message carries no reasoning text (see [`scrub_reasoning`]).
    pub fn publish(&self, mut ev: Event) {
        if let Event::AgentUpserted(info) = &mut ev {
            self.keep_finished(info);
        }
        let mut follow_up = None;
        match &ev {
            Event::MessageCreated(m) => {
                {
                    let mut kept = m.clone();
                    scrub_reasoning(&mut kept);
                    let mut live = self.live.lock();
                    if let Err(e) = self.store.insert_message(&kept) {
                        if e.is_constraint() && self.store.get_message(m.id).ok().flatten().is_some() {
                            if let Err(e) = self.store.upsert_message(&kept) {
                                tracing::warn!("upsert message {:?}: {e}", m.id);
                            }
                        } else {
                            tracing::warn!("insert message {:?}: {e}", m.id);
                        }
                    }
                    if m.status == MessageStatus::Streaming {
                        live.insert(m.id, LiveMsg { msg: kept, dirty: false });
                    }
                }
                if let Some(t) = m.room.thread
                    && let Ok(Some(th)) = self.store.get_thread(t)
                {
                    follow_up = Some(Event::ThreadUpserted(th));
                }
            }
            Event::MessageDelta { id, delta, .. } => {
                let mut live = self.live.lock();
                if let Some(l) = live.get_mut(id) {
                    let parts = l.msg.parts.len();
                    match blank_reasoning_delta(delta) {
                        // Only the part's slot is kept (later deltas address parts by index).
                        Some(blank) => l.msg.apply(&blank),
                        None => l.msg.apply(delta),
                    }
                    l.dirty |= !matches!(delta, PartDelta::Reasoning { .. }) || l.msg.parts.len() != parts;
                }
            }
            Event::MessageFinished { id, status, .. } => {
                let mut live = self.live.lock();
                match live.remove(id) {
                    Some(mut l) => {
                        l.msg.status = status.clone();
                        scrub_reasoning(&mut l.msg);
                        if let Err(e) = self.store.upsert_message(&l.msg) {
                            tracing::warn!("persist finished message {id:?}: {e}");
                        }
                    }
                    None => {
                        let st = status.clone();
                        if let Err(e) = self.store.update_message(*id, move |m| {
                            m.status = st;
                            scrub_reasoning(m);
                        }) && !e.is_not_found()
                        {
                            tracing::warn!("finish message {id:?}: {e}");
                        }
                    }
                }
            }
            Event::AgentUpserted(info) => {
                // While shutting down, states are not persisted (agents come
                // back on the next start), except a finished task.
                if (!self.is_shutting_down() || matches!(info.state, AgentState::Finished { .. }))
                    && let Err(e) = self.store.upsert_agent(info)
                {
                    tracing::debug!("persist agent {:?}: {e}", info.id);
                }
            }
            _ => {}
        }
        let _ = self.bus.send(ev);
        if let Some(f) = follow_up {
            let _ = self.bus.send(f);
        }
    }

    /// Flush dirty streaming messages to the store (blocking).
    pub fn checkpoint_live(&self) {
        let mut live = self.live.lock();
        let dirty: Vec<Message> = live
            .values_mut()
            .filter(|l| l.dirty)
            .map(|l| {
                l.dirty = false;
                l.msg.clone()
            })
            .collect();
        if !dirty.is_empty()
            && let Err(e) = self.store.upsert_messages(&dirty)
        {
            tracing::warn!("checkpoint {} streaming messages: {e}", dirty.len());
        }
    }

    /// Newest-last history with streaming messages overlaid from memory.
    /// Never contains reasoning (rows written before reasoning was dropped
    /// from persistence are scrubbed on the way out).
    pub fn history(&self, room: Room, before: Option<MessageId>, limit: u32) -> RpcResult<Vec<Message>> {
        let mut msgs = self.store.history(room, before, limit)?;
        let live = self.live.lock();
        for m in &mut msgs {
            if let Some(l) = live.get(&m.id) {
                *m = l.msg.clone();
            }
            scrub_reasoning(m);
        }
        Ok(msgs)
    }

    /// Current in-memory version of a streaming message.
    pub fn live_message(&self, id: MessageId) -> Option<Message> { self.live.lock().get(&id).map(|l| l.msg.clone()) }

    // ───────────────────────────── finished tasks ─────────────────────────────

    /// Has this agent finished its task (`finish_task`)?
    pub fn is_finished(&self, id: AgentId) -> bool { self.finished.lock().contains_key(&id) }

    /// Remember a finished agent (its summary), e.g. when restored from the store.
    pub fn mark_finished(&self, id: AgentId, summary: String) { self.finished.lock().insert(id, summary); }

    /// A finished task stays finished: record `Finished` reports and rewrite
    /// any later state of a finished agent back to `Finished`.
    fn keep_finished(&self, info: &mut AgentInfo) {
        let mut finished = self.finished.lock();
        match &info.state {
            AgentState::Finished { summary } => {
                finished.insert(info.id, summary.clone());
            }
            _ => {
                if let Some(summary) = finished.get(&info.id) {
                    info.state = AgentState::Finished { summary: summary.clone() };
                }
            }
        }
    }

    // ───────────────────────────── lookups ─────────────────────────────

    pub fn category(&self, id: CategoryId) -> RpcResult<Category> {
        self.store.get_category(id)?.ok_or_else(|| RpcError::not_found(format!("category {id}")))
    }

    pub fn cat_rt(&self, id: CategoryId) -> RpcResult<Arc<CatRt>> {
        self.cats.read().get(&id).cloned().ok_or_else(|| RpcError::not_found(format!("category {id}")))
    }

    pub fn channel(&self, id: ChannelId) -> RpcResult<Channel> {
        self.store.get_channel(id)?.ok_or_else(|| RpcError::not_found(format!("channel {id}")))
    }

    /// Validate a room and return its category.
    pub fn room_category(&self, room: Room) -> RpcResult<CategoryId> {
        let ch = self.channel(room.channel)?;
        match room.thread {
            Some(t) => {
                let th = self.store.get_thread(t)?.ok_or_else(|| RpcError::not_found(format!("thread {t}")))?;
                if th.channel != ch.id {
                    return Err(RpcError::bad_request("thread does not belong to that channel"));
                }
            }
            None if ch.kind == ChannelKind::Forum => {
                return Err(RpcError::bad_request(format!("#{} is a forum: address one of its threads", ch.name)));
            }
            None => {}
        }
        Ok(ch.category)
    }

    /// Mark an agent's working-copy index stale (its files may have changed).
    pub fn touch_agent_index(&self, id: AgentId) {
        if let Some(ix) = self.agent_indexes.lock().get(&id) {
            ix.mark_dirty();
        }
    }

    /// Drop an agent's working-copy index (agent stopped or removed).
    pub fn drop_agent_index(&self, id: AgentId) { self.agent_indexes.lock().remove(&id); }

    pub fn agent_rt(&self, id: AgentId) -> Option<Arc<AgentRt>> { self.agents.read().get(&id).cloned() }

    /// Live snapshot if the agent runs, else the stored record.
    pub fn agent_info(&self, id: AgentId) -> RpcResult<AgentInfo> {
        if let Some(rt) = self.agent_rt(id) {
            return Ok(rt.handle.info());
        }
        self.store.get_agent(id)?.ok_or_else(|| RpcError::not_found(format!("agent {id}")))
    }

    pub fn list_agents(&self, category: Option<CategoryId>) -> RpcResult<Vec<AgentInfo>> {
        let mut out = self.store.list_agents(category)?;
        let agents = self.agents.read();
        for a in &mut out {
            if let Some(rt) = agents.get(&a.id) {
                *a = rt.handle.info();
            }
        }
        Ok(out)
    }

    /// Live agents living in `room` (a finished agent receives nothing more).
    pub fn live_agents_in_room(&self, room: Room) -> Vec<Arc<AgentRt>> {
        let agents: Vec<Arc<AgentRt>> =
            self.agents.read().values().filter(|rt| rt.handle.is_alive() && rt.handle.info().room == room).cloned().collect();
        agents.into_iter().filter(|rt| !self.is_finished(rt.handle.id())).collect()
    }

    pub fn backend(&self, provider: &ProviderId) -> Option<Backend> { self.backends.read().get(provider).cloned() }

    // ──────────────────────────── permissions ────────────────────────────

    /// Persist + announce a permission request and wait for the human.
    /// Dropping the future marks the request denied ("cancelled").
    pub async fn request_permission(self: &Arc<Self>, req: PermissionRequest) -> PermissionResolution {
        if let Err(e) = self.store.upsert_permission(&req) {
            tracing::warn!("persist permission request: {e}");
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().insert(req.id, tx);
        self.publish(Event::PermissionRequested(req.clone()));
        let mut guard = PendingGuard { core: self.clone(), id: req.id, armed: true };
        let res = rx.await.unwrap_or(PermissionResolution::Denied { reason: Some("the daemon is shutting down".into()) });
        guard.armed = false;
        res
    }

    /// Resolve a permission (human answer). Records approvals for the scope.
    pub fn resolve_permission(&self, id: PermissionId, resolution: PermissionResolution) -> RpcResult<PermissionRequest> {
        let p = self.store.get_permission(id)?.ok_or_else(|| RpcError::not_found(format!("permission {id}")))?;
        if p.resolution != PermissionResolution::Pending {
            return Err(RpcError::new(ErrorCode::Conflict, "permission request is already resolved"));
        }
        if let PermissionResolution::Allowed { scope } = &resolution {
            self.record_approval(*scope, p.agent, p.category, &p.signature);
        }
        let updated = self.store.resolve_permission(id, resolution.clone())?;
        self.publish(Event::PermissionResolved(updated.clone()));
        if let Some(tx) = self.pending.lock().remove(&id) {
            let _ = tx.send(resolution);
        }
        Ok(updated)
    }

    /// Remember an "allow always" in the policy and persist it (Agent,
    /// Category and Global scopes; the store drops agent-scoped approvals
    /// with the agent and category-scoped ones with the category).
    pub fn record_approval(&self, scope: PermissionScope, agent: AgentId, category: CategoryId, signature: &str) {
        for a in self.policy.approve(scope, agent, category, signature) {
            if matches!(a.scope, PermissionScope::Agent | PermissionScope::Category | PermissionScope::Global) {
                let stored = mlc_store::Approval {
                    scope: a.scope,
                    category: a.category,
                    agent: a.agent,
                    signature: a.signature.clone(),
                    created_ms: now_ms(),
                };
                if let Err(e) = self.store.add_approval(&stored) {
                    tracing::warn!("persist approval `{}`: {e}", a.signature);
                }
            }
        }
    }

    /// Mark a pending request as denied without a human (cancel / expiry).
    fn expire_permission(&self, id: PermissionId, reason: &str) {
        self.pending.lock().remove(&id);
        match self.store.get_permission(id) {
            Ok(Some(p)) if p.resolution == PermissionResolution::Pending => {
                match self.store.resolve_permission(id, PermissionResolution::Denied { reason: Some(reason.to_string()) }) {
                    Ok(updated) => self.publish(Event::PermissionResolved(updated)),
                    Err(e) => tracing::warn!("expire permission {id:?}: {e}"),
                }
            }
            _ => {}
        }
    }

    // ───────────────────────────── forwarding ─────────────────────────────

    /// Rate limit agent → agent message forwards (avoids ping-pong loops).
    pub fn may_forward(&self, from: AgentId, to: AgentId) -> bool {
        let now = Instant::now();
        let mut f = self.forwards.lock();
        let q = f.entry((from, to)).or_default();
        while q.front().is_some_and(|t| now.duration_since(*t) > FORWARD_WINDOW) {
            q.pop_front();
        }
        if q.len() >= FORWARD_MAX {
            return false;
        }
        q.push_back(now);
        true
    }
}

struct PendingGuard {
    core: Arc<Core>,
    id: PermissionId,
    armed: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.armed {
            self.core.expire_permission(self.id, "cancelled: the agent's turn ended before an answer");
        }
    }
}

// ───────────────────────────── reasoning ─────────────────────────────

/// Reasoning is never kept. While a message streams its reasoning parts are
/// kept as empty placeholders (deltas address parts by index); once it is
/// finished they are dropped.
pub(crate) fn scrub_reasoning(m: &mut Message) {
    if m.status == MessageStatus::Streaming {
        for p in &mut m.parts {
            if let Part::Reasoning { text } = p {
                text.clear();
                text.shrink_to_fit();
            }
        }
    } else {
        m.parts.retain(|p| !matches!(p, Part::Reasoning { .. }));
    }
}

/// The text-free form of a delta that carries reasoning (`None` for other deltas).
fn blank_reasoning_delta(delta: &PartDelta) -> Option<PartDelta> {
    let blank = || Part::Reasoning { text: String::new() };
    match delta {
        PartDelta::Reasoning { index, .. } => Some(PartDelta::Reasoning { index: *index, text: String::new() }),
        PartDelta::Push { part: Part::Reasoning { .. } } => Some(PartDelta::Push { part: blank() }),
        PartDelta::Replace { index, part: Part::Reasoning { .. } } => Some(PartDelta::Replace { index: *index, part: blank() }),
        _ => None,
    }
}

// ───────────────────────────── error helpers ─────────────────────────────

/// Words that name storage internals (docs/VCS_GC_PLAN.md §0, constraint 3).
/// They may appear in `tracing` logs, never in a message a person reads.
pub(crate) const PLUMBING_TERMS: &[&str] =
    &["epoch", "segment", "pack", "cruft", "unreachable", "mark", "sweep", "ref", "refs", "repack", "gc", "garbage", "object", "blob", "tree"];

/// Does `text` contain a [`PLUMBING_TERMS`] word (case-insensitive; words are
/// split at anything that is not a letter or digit, and at camelCase humps;
/// plurals and `-ed`/`-ing` forms count)?
pub(crate) fn has_plumbing_term(text: &str) -> bool {
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in text.chars() {
        if !c.is_alphanumeric() {
            words.push(std::mem::take(&mut cur));
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower {
            words.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        cur.extend(c.to_lowercase());
    }
    words.push(cur);
    words.iter().filter(|w| !w.is_empty()).any(|w| {
        PLUMBING_TERMS.iter().any(|t| {
            w == t || w.strip_prefix(t).is_some_and(|rest| matches!(rest, "s" | "es" | "ed" | "ing"))
        })
    })
}

/// The message people see when the history store fails internally; the
/// detail goes to `mlcd.log`.
pub(crate) const STORE_PROBLEM: &str = "Malachite's history store reported an internal problem (details in mlcd.log)";

/// The ONE mapping from [`VcsError`] to what a person reads (CLI, UI, agent
/// tool output). No message contains a [`PLUMBING_TERMS`] word: internal
/// details are logged with `tracing` and replaced by user terms.
pub(crate) fn vcs_err(e: VcsError) -> RpcError {
    let internal = |e: &VcsError| {
        tracing::warn!("vcs: {e}");
        RpcError::new(ErrorCode::Internal, STORE_PROBLEM)
    };
    match &e {
        // Store-level misses ("object <id>") are a change that storage upkeep released.
        VcsError::NotFound(what) if has_plumbing_term(what) => {
            tracing::debug!("vcs: {e}");
            RpcError::new(ErrorCode::NotFound, "this change is no longer available")
        }
        VcsError::NotFound(what) => RpcError::new(ErrorCode::NotFound, format!("not found: {what}")),
        VcsError::NoLongerAvailable(_) => {
            tracing::debug!("vcs: {e}");
            RpcError::new(ErrorCode::NotFound, "this change is no longer available")
        }
        VcsError::NoSuchBranch(b) => RpcError::new(ErrorCode::NotFound, format!("no such branch: {b}")),
        VcsError::NotRecoverable(b) => RpcError::new(ErrorCode::NotFound, format!("{b} can no longer be recovered")),
        VcsError::BranchExists(b) => RpcError::new(ErrorCode::Conflict, format!("branch already exists: {b}")),
        VcsError::Stale { branch, .. } => {
            tracing::debug!("vcs: {e}");
            RpcError::new(ErrorCode::Conflict, format!("branch {branch} changed while this was running; try again"))
        }
        VcsError::Dirty => RpcError::new(ErrorCode::Conflict, "the working copy has uncommitted changes"),
        VcsError::NothingToUndo(b) => RpcError::new(ErrorCode::Conflict, format!("nothing more to undo on {b}")),
        VcsError::InvalidBranchName(b) => RpcError::bad_request(format!("invalid branch name: {b}")),
        VcsError::InvalidPath(p) => RpcError::bad_request(format!("invalid path: {p}")),
        VcsError::NotAGitRepo(p) => RpcError::bad_request(format!("not a git repository: {}", p.display())),
        VcsError::ActorClosed => RpcError::new(ErrorCode::Unavailable, "this working copy is closed"),
        VcsError::ActorCrashed => {
            tracing::warn!("vcs: {e}");
            RpcError::new(ErrorCode::Unavailable, "this working copy hit an internal problem and was restarted; try again")
        }
        VcsError::Git(_) => {
            tracing::warn!("vcs: {e}");
            RpcError::new(ErrorCode::Internal, "git reported a problem with the project's repository (details in mlcd.log)")
        }
        VcsError::Io { .. } | VcsError::IoPlain(_) | VcsError::Corrupt(_) => internal(&e),
        // Merges that wait for decisions (docs/VCS_FINGERPRINT_PLAN.md §5).
        VcsError::Unresolved(files) => RpcError::new(
            ErrorCode::Conflict,
            format!("{} file(s) still need a decision: {}", files.len(), files.join(", ")),
        ),
        VcsError::MergePending(_) => {
            RpcError::new(ErrorCode::Conflict, "this working copy's last change is waiting for a merge decision")
        }
        // Free-form: shown when it speaks the user's language, else logged.
        VcsError::Other(msg) if !has_plumbing_term(msg) => RpcError::new(ErrorCode::Internal, msg.clone()),
        VcsError::Other(_) => internal(&e),
    }
}

pub(crate) fn index_err(e: mlc_index::IndexError) -> RpcError {
    match e {
        mlc_index::IndexError::NotFound(p) => RpcError::not_found(format!("file `{p}` in the index")),
        mlc_index::IndexError::Regex(e) => RpcError::bad_request(e.to_string()),
        other => RpcError::internal(other),
    }
}

/// Run blocking work off the async threads.
pub(crate) async fn blocking<T, F>(f: F) -> RpcResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> RpcResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(f).await.map_err(|e| RpcError::internal(format!("task failed: {e}")))?
}

/// `fix-parser`-style slug: lowercase ASCII alphanumerics and dashes.
pub(crate) fn slug(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= max {
            break;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() { "agent".to_string() } else { out }
}

#[cfg(test)]
mod tests {
    use super::{blank_reasoning_delta, has_plumbing_term, scrub_reasoning, slug};
    use mlc_protocol::*;

    #[test]
    fn reasoning_is_blanked_while_streaming_and_dropped_when_finished() {
        let mut m = Message {
            id: MessageId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            author: Author::System,
            created_ms: 0,
            parts: vec![],
            status: MessageStatus::Streaming,
        };
        for d in [
            PartDelta::Reasoning { index: 0, text: "secret".into() },
            PartDelta::Text { index: 1, text: "hello".into() },
            PartDelta::Push { part: Part::Reasoning { text: "more secret".into() } },
            PartDelta::Text { index: 1, text: " world".into() },
        ] {
            m.apply(&blank_reasoning_delta(&d).unwrap_or(d));
        }
        // Indices stay aligned with the agent's copy; no reasoning text is kept.
        assert_eq!(m.parts.len(), 3);
        assert_eq!(m.text(), "hello world");
        assert!(!format!("{m:?}").contains("secret"));
        scrub_reasoning(&mut m);
        assert_eq!(m.parts.len(), 3);
        m.status = MessageStatus::Complete;
        m.parts[0] = Part::Reasoning { text: "old row".into() };
        scrub_reasoning(&mut m);
        assert_eq!(m.parts, vec![Part::Text { text: "hello world".into() }]);
    }

    #[test]
    fn plumbing_terms_are_words() {
        use super::has_plumbing_term as t;
        for bad in ["GC", "run gc", "vcs_gc", "VcsGc", "objects", "Blob", "refs/heads", "the tree", "unreachable", "repacked", "segment 3", "marked", "Garbage"] {
            assert!(t(bad), "{bad}");
        }
        for ok in ["worktree", "subtrees", "package", "marker", "gcc", "remark", "objective", "undo the last change", "no such branch: agent/x-1a2b"] {
            assert!(!t(ok), "{ok}");
        }
    }

    /// Every [`VcsError`] variant, with payloads as plumbing-heavy as the
    /// library produces, maps to a message without a plumbing word.
    #[test]
    fn vcs_errors_never_name_storage_internals() {
        use mlc_vcs::VcsError as E;
        use std::path::PathBuf;
        fn listed(e: &E) {
            // Fails to compile when a variant is added: add it to `all` below.
            match e {
                E::Io { .. }
                | E::IoPlain(_)
                | E::NotFound(_)
                | E::NoSuchBranch(_)
                | E::BranchExists(_)
                | E::InvalidBranchName(_)
                | E::InvalidPath(_)
                | E::Stale { .. }
                | E::Dirty
                | E::Corrupt(_)
                | E::Git(_)
                | E::NotAGitRepo(_)
                | E::ActorClosed
                | E::ActorCrashed
                | E::NoLongerAvailable(_)
                | E::NothingToUndo(_)
                | E::NotRecoverable(_)
                | E::Unresolved(_)
                | E::MergePending(_)
                | E::Other(_) => {}
            }
        }
        let io = || std::io::Error::other("gc: segment seg-x-1 of the object store");
        let all = vec![
            E::Io { path: PathBuf::from("/data/vcs/objects/seg-gc-1-0"), source: io() },
            E::IoPlain(io()),
            E::NotFound(format!("object {}", "ab".repeat(32))),
            E::NotFound("object abc (not in objects/cruft)".into()),
            E::NotFound("revision 1234".into()),
            E::NoSuchBranch("agent/fix-1a2b".into()),
            E::BranchExists("agent/fix-1a2b".into()),
            E::InvalidBranchName("a..b".into()),
            E::InvalidPath("../x".into()),
            E::Stale { branch: "main".into(), expected: "ref a".into(), found: "ref b".into() },
            E::Dirty,
            E::Corrupt("gc: record of blob abc not where the index says (tree, segment, pack)".into()),
            E::Git("refs/heads/malachite/main is a symbolic ref; object missing".into()),
            E::NotAGitRepo(PathBuf::from("/Users/me/proj")),
            E::ActorClosed,
            E::ActorCrashed,
            E::NoLongerAvailable(format!("object {}", "cd".repeat(32))),
            E::NothingToUndo("main".into()),
            E::NotRecoverable("agent/fix-1a2b".into()),
            E::Unresolved(vec!["src/lib.rs".into(), "README.md".into()]),
            E::MergePending("0123456789abcdef".into()),
            E::Other("gc: edge sidecar of seg-1 too large; unreachable epoch mark sweep garbage".into()),
            E::Other("branch main has no changesets to export".into()),
        ];
        for e in all {
            listed(&e);
            let debug = format!("{e:?}");
            let r = super::vcs_err(e);
            assert!(!has_plumbing_term(&r.message), "{debug} -> {:?}", r.message);
            assert!(!has_plumbing_term(&r.to_string()), "{debug} -> {r}");
        }
        let r = super::vcs_err(E::NoLongerAvailable("x".into()));
        assert_eq!((r.code, r.message.as_str()), (ErrorCode::NotFound, "this change is no longer available"));
        let r = super::vcs_err(E::NotFound(format!("object {}", "ab".repeat(32))));
        assert_eq!((r.code, r.message.as_str()), (ErrorCode::NotFound, "this change is no longer available"));
        let r = super::vcs_err(E::NothingToUndo("main".into()));
        assert_eq!((r.code, r.message.as_str()), (ErrorCode::Conflict, "nothing more to undo on main"));
        let r = super::vcs_err(E::NotRecoverable("agent/x".into()));
        assert_eq!((r.code, r.message.as_str()), (ErrorCode::NotFound, "agent/x can no longer be recovered"));
        let r = super::vcs_err(E::Other("branch main has no changesets to export".into()));
        assert_eq!(r.message, "branch main has no changesets to export");
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("Fix the Parser!", 24), "fix-the-parser");
        assert_eq!(slug("  ", 24), "agent");
        assert_eq!(slug("ÄÖ build", 24), "build");
        assert_eq!(slug("a-very-long-name-that-goes-on-and-on", 10), "a-very-lon");
    }
}
