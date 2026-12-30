//! Shared daemon state: store, policy, auth, backends, event bus, live
//! (streaming) messages, category runtimes, agent runtimes, pending permissions.

use crate::config::DaemonConfig;
use mlc_agent::AgentHandle;
use mlc_auth::AuthManager;
use mlc_index::{CodeIndex, IndexWatcher};
use mlc_llm::Backend;
use mlc_policy::Policy;
use mlc_protocol::timeline::{Call, Moved, sink, sink_below};
use mlc_protocol::*;
use mlc_store::Store;
use mlc_vcs::{Repo, VcsError, WorkspaceHandle};
use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};

pub(crate) type RpcResult<T> = Result<T, RpcError>;

/// A message that is still streaming: deltas are applied here and
/// checkpointed to the store periodically.
struct LiveMsg {
    msg: Message,
    /// Its parts that are not stored yet, or not as they are now (their place in the message).
    changed: BTreeSet<usize>,
    /// How it is stored now.
    stored: Stored,
    /// When a word of it last went to [`Core::signals`].
    told: Option<Instant>,
}

/// How a running message stands in the store.
#[derive(Clone, Copy, PartialEq)]
enum Stored {
    Whole,
    /// Written whole, and what came since by parts (`Store::save_parts`).
    ByParts,
    /// The last write failed: the next one writes it whole.
    Behind,
}

impl LiveMsg {
    fn new(msg: Message) -> Self { Self { msg, changed: BTreeSet::new(), stored: Stored::Whole, told: None } }
}

/// How often the daemon's own listeners hear that a message goes on.
const SIGN_OF_LIFE: Duration = Duration::from_millis(250);

/// Per-category runtime: VCS repo + code index (+ fs watcher).
pub(crate) struct CatRt {
    pub id: CategoryId,
    pub root: PathBuf,
    pub repo: Repo,
    pub index: Option<CodeIndex>,
    pub watcher: Mutex<Option<IndexWatcher>>,
    /// Held while something is exchanged with the hub: one at a time (`crate::remote`).
    pub exchange: Arc<tokio::sync::Mutex<()>>,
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

tokio::task_local! {
    /// The tool call an agent outside of `mlc-agent` (Claude Code, ADK) is having done by this task: name and input.
    static CALL: (String, serde_json::Value);
}

/// Run a tool call of an agent. What it posts in the agent's room is known to come from this call, so that of several open
/// calls the right one stays above the post ([`Core::publish`]).
pub(crate) async fn as_call<F: Future>(name: &str, input: &serde_json::Value, f: F) -> F::Output { CALL.scope((name.to_string(), input.clone()), f).await }

pub(crate) struct Core {
    /// This very daemon, for work that goes on in a task of its own ([`Core::shared`]).
    me: std::sync::Weak<Core>,
    pub cfg: DaemonConfig,
    pub store: Store,
    pub policy: Policy,
    pub auth: AuthManager,
    pub backends: RwLock<HashMap<ProviderId, Backend>>,
    /// Every event, for the clients. A receiver costs a copy and a task to wake for each word an agent writes.
    pub bus: broadcast::Sender<Event>,
    /// The same events in the same order for the daemon's own listeners, but not every word: of a message that streams
    /// they hear at most one [`Event::MessageDelta`] per [`SIGN_OF_LIFE`]: that somebody writes there, not what.
    pub signals: broadcast::Sender<Event>,
    live: Mutex<HashMap<MessageId, LiveMsg>>,
    pub cats: RwLock<HashMap<CategoryId, Arc<CatRt>>>,
    pub agents: RwLock<HashMap<AgentId, Arc<AgentRt>>>,
    /// The permission gate: dedupe, deny memo, retry stop (`crate::gate`).
    pub gate: crate::gate::Gate,
    /// Skills, plans and cards (`crate::skills`, `crate::plans`).
    pub skills: crate::skills::State,
    /// Set while shutting down: agent state changes are no longer persisted,
    /// so agents come back on the next start.
    pub shutting_down: AtomicBool,
    pub shutdown_tx: watch::Sender<bool>,
    forwards: Mutex<HashMap<(AgentId, AgentId), VecDeque<Instant>>>,
    /// Serializes agent spawns/stops (keeps room/branch bookkeeping simple).
    pub lifecycle: tokio::sync::Mutex<()>,
    /// Per-agent code indexes of the agents' working copies (lazy, in memory).
    pub agent_indexes: Mutex<HashMap<AgentId, Arc<crate::env::AgentIndex>>>,
    /// When each agent last started or ended a turn: the LRU order of the
    /// online cap (`crate::lifecycle`).
    pub activity: crate::lifecycle::Activity,
    /// Memory: per-agent-session dedupe (docs/specs/memory-retrieval.md).
    pub memory: crate::memory::MemoryState,
    // ── C2: mentions + Chordinator (crate::routing, crate::chordinator) ──
    /// Which agents each recent message reached (each at most once).
    pub dispatched: crate::routing::Dispatched,
    /// Turn in which each agent last called `memory_search`.
    pub searched: Mutex<HashMap<AgentId, u64>>,
    /// Serializes creating/bringing back `@chordinator`s.
    pub provisioning: tokio::sync::Mutex<()>,
    /// GUI port: copied external-loop agents still owed their fork context (`crate::fork`).
    pub fork_notes: crate::fork::ForkNotes,
    /// Updates (docs/specs/updates.md): quiescing before a restart (§7.3; work package D) ...
    #[allow(dead_code)] // read once packages D and K use them
    pub quiesce: crate::quiesce::State,
    /// ... and the update service's state machine (§8; work package K).
    #[allow(dead_code)]
    pub updates: crate::updates::State,
    /// Usage (docs/specs/usage.md): the book of meters, agents' spend, holds and their timer (`crate::usage`).
    pub usage: crate::usage::State,
    /// Disk space: the last look, and the lists of what would be cleaned (`crate::storage`).
    pub storage: crate::storage::State,
    /// The builds of agents on the disk (`crate::builds`).
    pub builds: crate::builds::State,
    /// The owner's MCP servers and the connections to them (`crate::mcp_servers`).
    pub mcp: crate::mcp_servers::State,
    /// Language servers running for agents (`crate::lsp`).
    pub lsp: crate::lsp::State,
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
        // The skill shelves: an agent reaches a skill only through skill_list, skill_load and skill_run.
        dirs.push(self.cfg.skills_dir());
        if dirs.iter().any(|d| real.starts_with(real_path(d))) {
            return true;
        }
        let db = real_path(&self.cfg.db_path());
        let (rs, dbs) = (real.to_string_lossy(), db.to_string_lossy());
        rs == dbs || rs.starts_with(&format!("{dbs}-"))
    }

    pub fn new(mut cfg: DaemonConfig, store: Store, policy: Policy, auth: AuthManager, backends: HashMap<ProviderId, Backend>) -> Self {
        let (bus, _) = broadcast::channel(cfg.bus_capacity.max(16));
        let (signals, _) = broadcast::channel(cfg.bus_capacity.max(16));
        let (shutdown_tx, _) = watch::channel(false);
        // Everything that asks for it further down then knows that there is no other way on Linux.
        cfg.sandbox |= cfg!(target_os = "linux");
        policy.set_enclosed(cfg.enclosed());
        Self {
            me: Default::default(),
            cfg,
            store,
            policy,
            auth,
            backends: RwLock::new(backends),
            bus,
            signals,
            live: Mutex::new(HashMap::new()),
            cats: RwLock::new(HashMap::new()),
            agents: RwLock::new(HashMap::new()),
            gate: Default::default(),
            skills: Default::default(),
            shutting_down: AtomicBool::new(false),
            shutdown_tx,
            forwards: Mutex::new(HashMap::new()),
            lifecycle: tokio::sync::Mutex::new(()),
            agent_indexes: Mutex::new(HashMap::new()),
            activity: Default::default(),
            memory: Default::default(),
            dispatched: Default::default(),
            searched: Mutex::new(HashMap::new()),
            provisioning: tokio::sync::Mutex::new(()),
            fork_notes: Default::default(),
            quiesce: Default::default(),
            updates: Default::default(),
            usage: Default::default(),
            storage: Default::default(),
            builds: Default::default(),
            mcp: Default::default(),
            lsp: Default::default(),
        }
    }

    /// The core as every part of the daemon holds it, which knows itself ([`Core::handle`]).
    pub fn shared(self) -> Arc<Self> { Arc::new_cyclic(|me| Self { me: me.clone(), ..self }) }

    /// This very daemon, for work that goes on in a task of its own. None while it is being dropped.
    pub fn handle(&self) -> Option<Arc<Self>> { self.me.upgrade() }

    pub fn is_shutting_down(&self) -> bool { self.shutting_down.load(Ordering::SeqCst) }

    pub fn request_shutdown(&self) { let _ = self.shutdown_tx.send(true); }

    // ───────────────────────────── event bus ─────────────────────────────

    /// Persist what needs persisting, then broadcast. Every event of the
    /// daemon goes through here (agents call it via `AgentEnv::emit`).
    ///
    /// Reasoning is broadcast live but never kept: the stored (and in-memory
    /// live) copy of a message carries no reasoning text (see [`scrub_reasoning`]).
    ///
    /// A message that lands in a room moves the turns running there below it, and so does a turn that ends
    /// ([`mlc_protocol::timeline`]): the cuts are stored with it and sent right before (after) it.
    pub fn publish(&self, mut ev: Event) {
        // Parent, firing and statistics live in the settings table (`crate::tuning`), not in the actors' snapshots.
        if let Event::AgentUpserted(info) = &mut ev {
            crate::tuning::attach_meta(self, info);
        }
        let mut follow_up = None;
        // Held from the change of a message until its events are on the bus: they reach every client in the order they
        // were applied here, and no delta or page of the room gets between a message and the cuts that belong to it.
        let mut order = None;
        let mut signal = true;
        let (mut before, mut after) = (Vec::new(), Vec::new());
        let mut place = None;
        match &ev {
            Event::MessageCreated(m) => {
                {
                    let mut kept = m.clone();
                    scrub_reasoning(&mut kept);
                    let live = order.insert(self.live.lock());
                    let mut running = running_in(live, m.room, m.id);
                    let cards = self.open_cards(&running);
                    let mut moved = Vec::new();
                    let stored = self.store.insert_message_moving(&kept, |seq| {
                        let by = Some(kept.author);
                        let mut turns: Vec<&mut Message> = running.iter_mut().collect();
                        let call = CALL.try_with(Clone::clone).ok();
                        let call = call.as_ref().map(|(name, input)| Call { name, input });
                        moved = sink_below(&mut turns, Pos { seq, n: 0 }, by, call, now_ms(), &|d| cards.contains(&d));
                        running.retain(|r| moved.iter().any(|x| x.id == r.id));
                        running
                    });
                    match stored {
                        Ok((seq, turns)) => {
                            kept.place.seq = seq;
                            take_places(live, turns);
                            before = cut_events(m.category, m.room, moved);
                        }
                        Err(e) => match self.store.get_message(m.id).ok().flatten().filter(|_| e.is_constraint()) {
                            Some(known) => {
                                kept.place = known.place;
                                if let Err(e) = self.store.upsert_message(&kept) {
                                    tracing::warn!("upsert message {:?}: {e}", m.id);
                                }
                            }
                            None => tracing::warn!("insert message {:?}: {e}", m.id),
                        },
                    }
                    place = Some(kept.place.clone());
                    if m.status == MessageStatus::Streaming {
                        live.insert(m.id, LiveMsg::new(kept));
                    }
                }
                if let Some(t) = m.room.thread
                    && let Ok(Some(th)) = self.store.get_thread(t)
                {
                    follow_up = Some(Event::ThreadUpserted(th));
                }
            }
            Event::MessageDelta { id, delta, .. } => {
                let live = order.insert(self.live.lock());
                if let Some(l) = live.get_mut(id) {
                    signal = l.told.is_none_or(|t| t.elapsed() >= SIGN_OF_LIFE);
                    if signal {
                        l.told = Some(Instant::now());
                    }
                    let parts = l.msg.parts.len();
                    match blank_reasoning_delta(delta) {
                        // Only the part's slot is kept (later deltas address parts by index).
                        Some(blank) => l.msg.apply(&blank),
                        None => l.msg.apply(delta),
                    }
                    match delta {
                        _ if l.msg.parts.len() != parts => {
                            l.changed.insert(parts);
                        }
                        PartDelta::Text { index, .. } | PartDelta::Replace { index, .. } => {
                            l.changed.insert(*index);
                        }
                        PartDelta::Reasoning { .. } | PartDelta::Push { .. } => {}
                    }
                    // What a tool did cannot wait for the next checkpoint: after a crash the agent would do it again.
                    if matches!(delta, PartDelta::Push { part: Part::ToolResult { .. } }) {
                        let changed = l.changed.clone();
                        if let Err(e) = save_changed(&self.store, &mut [l]) {
                            tracing::warn!("store message {id:?} after a tool: {e}");
                            // The checkpoint tries again.
                            if let Some(l) = live.get_mut(id) {
                                l.changed = changed;
                            }
                        }
                    }
                }
            }
            Event::MessageFinished { id, status, .. } => {
                if let MessageStatus::Failed { error } = status
                    && error.contains(crate::capabilities::CLOSED_WEIGHT_MARK)
                    && self.store.get_setting(crate::capabilities::CLOSED_WEIGHT_REFUSED).ok().flatten().is_none_or(|v| v.is_null())
                {
                    tracing::info!("OpenRouter refuses this account closed-weight models: automatic helpers skip them now");
                    let _ = self.store.set_setting(crate::capabilities::CLOSED_WEIGHT_REFUSED, &serde_json::json!(mlc_protocol::now_ms()));
                }
                let live = order.insert(self.live.lock());
                let ended = match live.remove(id) {
                    Some(mut l) => {
                        l.msg.status = status.clone();
                        scrub_reasoning(&mut l.msg);
                        Some(l.msg)
                    }
                    None => {
                        let st = status.clone();
                        match self.store.update_message(*id, move |m| {
                            m.status = st;
                            scrub_reasoning(m);
                        }) {
                            Ok(m) => Some(m),
                            Err(e) => {
                                if !e.is_not_found() {
                                    tracing::warn!("finish message {id:?}: {e}");
                                }
                                None
                            }
                        }
                    }
                };
                if let Some(m) = ended {
                    // What still runs stands below everything that is finished.
                    let mut turns = running_in(live, m.room, m.id);
                    let cards = self.open_cards(&turns);
                    let moved = if m.place.seq == 0 {
                        Vec::new()
                    } else {
                        sink(&mut turns.iter_mut().collect::<Vec<_>>(), m.live_pos(), None, now_ms(), &|d| cards.contains(&d))
                    };
                    turns.retain(|r| moved.iter().any(|x| x.id == r.id));
                    let (category, room) = (m.category, m.room);
                    turns.push(m);
                    match self.store.upsert_messages(&turns) {
                        Ok(()) => {
                            take_places(live, turns);
                            after = cut_events(category, room, moved);
                        }
                        Err(e) => tracing::warn!("persist finished message {id:?}: {e}"),
                    }
                }
            }
            Event::AgentUpserted(info) => {
                // While shutting down, states are not persisted: online agents
                // come back online on the next start.
                if !self.is_shutting_down() {
                    // Only records that exist are written: agents are inserted
                    // by the spawn path. An actor that outlives its agent's
                    // removal (`RemoveAgent`, a deleted post, a fork rolled
                    // back) can't bring the record back, and clients don't
                    // hear of it after its `AgentRemoved`.
                    match self.store.replace_agent(info) {
                        Ok(true) => self.activity.observe(&self.store, info),
                        Ok(false) => {
                            tracing::debug!("agent {:?} is gone; its late state change is dropped", info.id);
                            return;
                        }
                        Err(e) => {
                            tracing::debug!("persist agent {:?}: {e}", info.id);
                            self.activity.observe(&self.store, info);
                        }
                    }
                }
            }
            _ => {}
        }
        // Turns and token counts for the usage book; a removed agent's hold goes with it.
        crate::usage::observe(self, &ev);
        if let (Event::MessageCreated(m), Some(p)) = (&mut ev, place) {
            m.place = p;
        }
        for e in before.into_iter().chain([ev]).chain(after).chain(follow_up) {
            if signal {
                self.send(e);
            } else {
                let _ = self.bus.send(e);
            }
        }
        drop(order);
    }

    /// Announce what is already stored, or needs no storing: to the clients and to the daemon's own listeners.
    pub(crate) fn send(&self, ev: Event) {
        if self.signals.receiver_count() > 0 {
            let _ = self.signals.send(ev.clone());
        }
        let _ = self.bus.send(ev);
    }

    /// The bookkeeping of an agent (`AgentMeta`: spend, statistics, a hold) changed: tell the clients. Its record is not
    /// written, because its state is the actor's to write: a copy of it read here can be older than the stop that was
    /// recorded meanwhile, and the agent would be stored as online without an actor and brought back at the next start.
    pub(crate) fn publish_meta(&self, agent: AgentId) {
        let mut sent: Option<AgentState> = None;
        // Its state changed while this went out: the last word is the true one.
        for _ in 0..4 {
            let Ok(info) = self.agent_info(agent) else { return };
            if sent.as_ref() == Some(&info.state) {
                return;
            }
            sent = Some(info.state.clone());
            self.send(Event::AgentUpserted(info));
        }
    }

    /// The cards in `running` that still wait for the owner.
    fn open_cards(&self, running: &[Message]) -> HashSet<DecisionId> {
        let mut open = HashSet::new();
        for m in running {
            if let Author::Agent(a) = m.author
                && m.parts.iter().any(|p| matches!(p, Part::Decision { .. }))
            {
                open.extend(crate::skills::open_cards(self, a));
            }
        }
        open
    }

    /// Whether a streaming message has changed since the last checkpoint: a cheap check (one short lock, no
    /// clone) so the periodic checkpoint can skip its blocking-pool hop while the daemon is idle.
    fn has_dirty_live(&self) -> bool { self.live.lock().values().any(|l| !l.changed.is_empty()) }

    /// The periodic checkpoint: only hops to the blocking pool when something is dirty (an idle daemon did a
    /// thread hand-off every tick for nothing).
    pub async fn checkpoint_if_dirty(self: &Arc<Self>) {
        if self.has_dirty_live() {
            let core = self.clone();
            let _ = tokio::task::spawn_blocking(move || core.checkpoint_parts()).await;
        }
    }

    /// Store what changed of the streaming messages (blocking).
    fn checkpoint_parts(&self) {
        let mut live = self.live.lock();
        let mut dirty: Vec<&mut LiveMsg> = live.values_mut().filter(|l| !l.changed.is_empty()).collect();
        if let Err(e) = save_changed(&self.store, &mut dirty) {
            tracing::warn!("checkpoint {} streaming messages: {e}", dirty.len());
        }
    }

    /// Store the streaming messages whole (blocking), when the daemon stops: whatever build opens the store next finds
    /// all of them in their place.
    pub fn checkpoint_live(&self) {
        let mut live = self.live.lock();
        let mut open: Vec<&mut LiveMsg> = live.values_mut().filter(|l| !l.changed.is_empty() || l.stored != Stored::Whole).collect();
        let whole: Vec<Message> = open.iter().map(|l| l.msg.clone()).collect();
        if whole.is_empty() {
            return;
        }
        match self.store.upsert_messages(&whole) {
            Ok(()) => open.iter_mut().for_each(|l| {
                l.changed.clear();
                l.stored = Stored::Whole;
            }),
            Err(e) => tracing::warn!("store {} streaming messages: {e}", whole.len()),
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

    /// A page of a room and the turns that reach into it, the running ones as they are now. Read under the lock that
    /// orders message events, so it is the room between two of them.
    pub fn room_page(&self, room: Room, before: Option<u64>, limit: u32) -> RpcResult<RoomPage> {
        let live = self.live.lock();
        let mut page = self.store.room_page(room, before, limit)?;
        for m in page.messages.iter_mut().chain(&mut page.reaching_in) {
            if let Some(l) = live.get(&m.id) {
                *m = l.msg.clone();
            }
        }
        drop(live);
        page.messages.iter_mut().chain(&mut page.reaching_in).for_each(scrub_reasoning);
        Ok(page)
    }

    /// Current in-memory version of a streaming message.
    pub fn live_message(&self, id: MessageId) -> Option<Message> { self.live.lock().get(&id).map(|l| l.msg.clone()) }

    /// The messages still streaming into `room` (in-memory versions).
    pub fn live_in_room(&self, room: Room) -> Vec<Message> {
        self.live.lock().values().filter(|l| l.msg.room == room).map(|l| l.msg.clone()).collect()
    }

    /// Delete a message for good, its in-memory streaming copy included, so a
    /// late delta, finish or checkpoint can't write it back (`MessageFinished`
    /// of a message that is gone changes nothing). False if it did not exist.
    pub fn erase_message(&self, id: MessageId) -> RpcResult<bool> {
        let mut live = self.live.lock();
        let was_live = live.remove(&id).is_some();
        let deleted = self.store.delete_message(id)?;
        Ok(was_live || deleted)
    }

    /// [`Core::erase_message`] for every message of `room`; returns how many
    /// stored messages were deleted.
    pub fn erase_room_messages(&self, room: Room) -> RpcResult<u64> {
        let mut live = self.live.lock();
        live.retain(|_, l| l.msg.room != room);
        Ok(self.store.delete_room_messages(room)?)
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
        let mut info = match self.agent_rt(id) {
            Some(rt) => rt.handle.info(),
            None => self.store.get_agent(id)?.ok_or_else(|| RpcError::not_found(format!("agent {id}")))?,
        };
        crate::tuning::attach_meta(self, &mut info);
        Ok(info)
    }

    pub fn list_agents(&self, category: Option<CategoryId>) -> RpcResult<Vec<AgentInfo>> {
        let mut out = self.store.list_agents(category)?;
        let agents = self.agents.read();
        for a in &mut out {
            if let Some(rt) = agents.get(&a.id) {
                *a = rt.handle.info();
            }
            crate::tuning::attach_meta(self, a);
        }
        Ok(out)
    }

    pub fn backend(&self, provider: &ProviderId) -> Option<Backend> { self.backends.read().get(provider).cloned() }

    // ──────────────────────────── permissions ────────────────────────────

    /// Deny the pending permission requests of `agents` in `category` without
    /// a human (`reason` shows on the card): their work was cancelled, cleared
    /// or removed. A turn waiting on one gets the denial at once. Their turns
    /// are cancelled first: a turn that gets a denial while it runs asks its
    /// model what to do next. Returns how many were denied.
    pub fn deny_pending_of(&self, category: CategoryId, agents: &[AgentId], reason: &str) -> usize {
        if agents.is_empty() {
            return 0;
        }
        for rt in agents.iter().filter_map(|a| self.agent_rt(*a)) {
            rt.handle.cancel();
        }
        let pending = match self.store.list_pending_permissions(Some(category)) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("pending permissions of category {category}: {e}");
                return 0;
            }
        };
        let mut denied = 0;
        for p in pending.into_iter().filter(|p| agents.contains(&p.agent)) {
            match self.resolve_permission_quiet(p.id, PermissionResolution::Denied { reason: Some(reason.to_string()) }) {
                Ok(_) => denied += 1,
                // Answered (or expired) meanwhile.
                Err(e) => tracing::debug!("deny permission {:?}: {}", p.id, e.message),
            }
        }
        denied
    }

    /// Deny the given permission requests if they are still pending (see
    /// [`Core::deny_pending_of`]).
    pub fn deny_permissions(&self, ids: &[PermissionId], reason: &str) -> usize {
        let mut denied = 0;
        for id in ids {
            let pending = matches!(self.store.get_permission(*id), Ok(Some(p)) if p.resolution == PermissionResolution::Pending);
            if pending && self.resolve_permission_quiet(*id, PermissionResolution::Denied { reason: Some(reason.to_string()) }).is_ok() {
                denied += 1;
            }
        }
        denied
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

// ───────────────────────────── running turns ─────────────────────────────

/// Copies of the turns running in `room`, `but` left out.
fn running_in(live: &HashMap<MessageId, LiveMsg>, room: Room, but: MessageId) -> Vec<Message> {
    live.values().filter(|l| l.msg.room == room && l.msg.id != but).map(|l| l.msg.clone()).collect()
}

/// `turns` (from [`running_in`], under the same lock) were cut and stored: the live ones stand there now.
fn take_places(live: &mut HashMap<MessageId, LiveMsg>, turns: Vec<Message>) {
    for t in turns {
        if let Some(l) = live.get_mut(&t.id) {
            l.msg.place = t.place;
            l.changed.clear();
            l.stored = Stored::Whole;
        }
    }
}

/// Store the parts of `msgs` that changed. Only those: a turn of hundreds of calls written from its beginning at each of
/// them is megabytes per call, and every other agent waits meanwhile (this runs under the lock of the messages).
/// After an error nothing counts as changed (a room that is gone is not tried for ever), and the next change stores the
/// whole message.
fn save_changed(store: &Store, msgs: &mut [&mut LiveMsg]) -> Result<(), mlc_store::StoreError> {
    let (whole, parts): (Vec<&LiveMsg>, Vec<&LiveMsg>) = msgs.iter().map(|l| &**l).partition(|l| l.stored == Stored::Behind);
    let parts: Vec<_> = parts.iter().map(|l| (l.msg.id, l.changed.iter().filter_map(|i| Some((*i, l.msg.parts.get(*i)?))).collect())).collect();
    let whole: Vec<Message> = whole.iter().map(|l| l.msg.clone()).collect();
    let mut saved = if parts.is_empty() { Ok(()) } else { store.save_parts(&parts) };
    if !whole.is_empty() {
        saved = saved.and(store.upsert_messages(&whole));
    }
    for l in msgs {
        l.changed.clear();
        l.stored = match (&saved, l.stored) {
            (Err(_), _) => Stored::Behind,
            (Ok(()), Stored::Behind) => Stored::Whole,
            (Ok(()), _) => Stored::ByParts,
        };
    }
    saved
}

fn cut_events(category: CategoryId, room: Room, moved: Vec<Moved>) -> Vec<Event> {
    moved.into_iter().map(|m| Event::MessageCut { id: m.id, category, room, keep: m.keep, cut: m.cut }).collect()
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
        m.drop_reasoning();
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
        VcsError::CameFromGit => RpcError::new(
            ErrorCode::Conflict,
            "the last change came from your git repository, so take it back there (`git revert`); it goes here by itself. To undo another one: `mlc vcs undo <project> --change <id>`",
        ),
        VcsError::AlreadyUndone { branch, change } => RpcError::new(ErrorCode::Conflict, format!("change {} is undone on {branch} already", change.short())),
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
            format!("{} a decision: {}", if files.len() == 1 { "1 file still needs".into() } else { format!("{} files still need", files.len()) }, files.join(", ")),
        ),
        VcsError::MergeBegun { from, into } => RpcError::new(
            ErrorCode::Conflict,
            format!("the owner is merging `{from}` into `{into}` and has decided a part of it, so that merge is theirs to finish. Say in one line that `{from}` is ready; they go on with `mlc merge {from}`, or leave it to its agent with `mlc merge {from} --agent`"),
        ),
        VcsError::BuiltOn(files) => RpcError::new(
            ErrorCode::Conflict,
            format!("later changes built on {}, so this one cannot be taken out alone. Nothing was changed; ask an agent to take it out", files.join(", ")),
        ),
        // Merges for others, and what others sent (docs/specs/remotes.md).
        VcsError::Conflict(files) => RpcError::new(ErrorCode::Conflict, format!("both sides changed {}", files.join(", "))),
        VcsError::NotFastForward(b) => RpcError::new(ErrorCode::Conflict, format!("{b} has changes that would be lost")),
        VcsError::Incomplete(what) | VcsError::Invalid(what) if !has_plumbing_term(what) => RpcError::bad_request(what.clone()),
        VcsError::TooLarge(what) if !has_plumbing_term(what) => RpcError::bad_request(format!("too large: {what}")),
        VcsError::Incomplete(_) | VcsError::Invalid(_) | VcsError::TooLarge(_) => {
            tracing::warn!("vcs: {e}");
            RpcError::bad_request("a part of the history is missing or damaged (details in mlcd.log)")
        }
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
            place: Default::default(),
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

    /// An uncertain place is no question only where the sandbox encloses the command (docs/ARCHITECTURE.md, mlc-policy).
    #[test]
    fn the_policy_knows_whether_there_is_a_sandbox() {
        for sandbox in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let cfg = crate::config::DaemonConfig { sandbox, ..crate::config::DaemonConfig::with_data_dir(dir.path()) };
            let store = mlc_store::Store::open(cfg.db_path()).unwrap();
            let auth = mlc_auth::AuthManager::new(vec![], std::sync::Arc::new(mlc_auth::MemoryTokenStore::new()));
            let enclosed = cfg.enclosed();
            assert!(sandbox || !enclosed || cfg!(target_os = "linux"));
            let core = super::Core::new(cfg, store, mlc_policy::Policy::new(), auth, Default::default());
            let ctx = mlc_policy::CommandCtx::new(AgentId::new(), CategoryId::new(), dir.path().join("w"), PermissionMode::FullAuto);
            let decision = core.policy.check_command(&ctx, "cd \"$D\" && echo x > y");
            assert_eq!(decision == mlc_policy::PolicyDecision::Allow, enclosed, "sandbox {sandbox}: {decision:?}");
        }
    }

    /// Claude Code's own shell runs in a wider profile than the daemon's commands. It keeps writes out of another agent's
    /// working copy just the same, through a link, a hard link or a folder nobody could tell before. (On Linux:
    /// `mlc-claude-code/tests/enclosed.rs`.)
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn claude_codes_profile_encloses_uncertain_places() {
        if !mlc_policy::sandbox::there_for_a_test() {
            return;
        }
        // In the build directory: under `$TMPDIR` and `/tmp` every profile allows writes.
        let base = tempfile::tempdir_in(std::env::current_exe().unwrap().parent().unwrap()).unwrap();
        let root = base.path().canonicalize().unwrap();
        let (work, other) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("f"), "theirs").unwrap();
        let profile = mlc_claude_code::claude_profile(&mlc_claude_code::ClaudeSandbox { workdir: work.clone(), ..Default::default() });
        let run = |script: &str| {
            let script = script.replace("OTHER", &other.display().to_string());
            let mut c = std::process::Command::new(mlc_claude_code::sandbox::SANDBOX_EXEC);
            c.args(["-p", &profile, "/bin/bash", "-c", &script]).current_dir(&work).output().unwrap()
        };
        assert!(run("echo mine > own").status.success() && work.join("own").exists(), "the profile lets the agent work");
        for script in [
            "cd \"$(dirname OTHER/f)\" && echo mine > new",
            "cd \"$(dirname OTHER/f)\" && echo mine > f",
            "ln -s OTHER/f l1; echo mine > l1",
            "ln OTHER/f l2; echo mine > l2; cat l2 > /dev/null; false",
            "ln -s OTHER l3; echo mine > l3/new",
        ] {
            let out = run(script);
            assert!(!out.status.success(), "{script}: {out:?}");
            assert_eq!(std::fs::read_to_string(other.join("f")).unwrap(), "theirs", "{script}");
            assert!(!other.join("new").exists(), "{script}");
        }
    }

    /// What Claude Code's profile cannot close is what the policy asks about (`OPEN_TO_CLAUDE`), and nothing else is open.
    #[test]
    fn the_policy_guards_what_claude_codes_profile_leaves_open() {
        let home = std::path::PathBuf::from("/Users/somebody");
        let open: Vec<&str> = mlc_policy::HOME_SECRETS
            .iter()
            .copied()
            .filter(|name| {
                let secret = home.join(name);
                let profile = mlc_claude_code::claude_profile(&mlc_claude_code::ClaudeSandbox {
                    workdir: "/w".into(),
                    home: Some(home.clone()),
                    deny_paths: vec![secret.clone()],
                    ..Default::default()
                });
                let denied = profile.rsplit_once("(deny file-read* file-write*").map(|(_, d)| d).unwrap_or("");
                !denied.contains(&format!("{:?}", secret.display().to_string()))
            })
            .collect();
        for name in &open {
            assert!(mlc_policy::OPEN_TO_CLAUDE.iter().any(|o| name.starts_with(o)), "{name} is open to a Claude Code agent and the policy does not know");
        }
        assert!(open.contains(&".zshrc") && !open.contains(&".ssh"), "{open:?}");
    }

    /// A daemon with one empty room.
    fn room_of(dir: &std::path::Path) -> (super::Core, CategoryId, Room) {
        let cfg = crate::config::DaemonConfig::with_data_dir(dir);
        let store = mlc_store::Store::open(cfg.db_path()).unwrap();
        let auth = mlc_auth::AuthManager::new(vec![], std::sync::Arc::new(mlc_auth::MemoryTokenStore::new()));
        let core = super::Core::new(cfg, store, mlc_policy::Policy::new(), auth, Default::default());
        let category = Category { id: CategoryId::new(), name: "p".into(), root: "/tmp".into(), position: 0, created_ms: 1 };
        let ch = Channel {
            id: ChannelId::new(),
            category: category.id,
            name: "general".into(),
            kind: ChannelKind::Text,
            topic: None,
            position: 0,
            created_ms: 1,
            icon: None,
            icon_color: None,
        };
        core.store.insert_category(&category).unwrap();
        core.store.insert_channel(&ch).unwrap();
        (core, category.id, Room::channel(ch.id))
    }

    /// The parts of a running message are saved one by one. The store has the message as it is: at once after a tool, at
    /// the next checkpoint else.
    #[test]
    fn a_running_message_is_stored_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let (core, category, room) = room_of(dir.path());
        let id = MessageId::new();
        let m = Message { id, category, room, author: Author::System, created_ms: 1, parts: vec![], status: MessageStatus::Streaming, place: Default::default() };
        core.publish(Event::MessageCreated(m));
        let part = |delta| core.publish(Event::MessageDelta { id, category, room, delta });
        let text = |t: &str| Part::Text { text: t.into() };
        let result = |n: usize| Part::ToolResult { call_id: format!("c{n}"), output: "done".into(), is_error: false };
        let stored = || core.store.get_message(id).unwrap().unwrap();
        let running = || core.live_message(id).unwrap();

        part(PartDelta::Reasoning { index: 0, text: "hm".into() });
        part(PartDelta::Text { index: 1, text: "I ".into() });
        part(PartDelta::Text { index: 1, text: "look".into() });
        part(PartDelta::Push { part: result(1) });
        assert_eq!(stored(), running(), "a tool ran");
        part(PartDelta::Text { index: 3, text: "Now".into() });
        assert_eq!(stored().parts.len(), 3, "words wait for the checkpoint");
        assert!(core.has_dirty_live());
        core.checkpoint_parts();
        assert!(!core.has_dirty_live());
        assert_eq!(stored(), running());
        part(PartDelta::Replace { index: 1, part: text("I looked") });
        part(PartDelta::Text { index: 3, text: " this".into() });
        part(PartDelta::Push { part: result(2) });
        assert_eq!(stored(), running());
        assert_eq!(stored().parts[1..], [text("I looked"), result(1), text("Now this"), result(2)]);

        // Somebody writes in the room: the turn moves, and is stored whole.
        let post = Message { id: MessageId::new(), category, room, author: Author::Human, created_ms: 2, parts: vec![text("and?")], status: MessageStatus::Complete, place: Default::default() };
        part(PartDelta::Text { index: 5, text: "So".into() });
        core.publish(Event::MessageCreated(post));
        part(PartDelta::Push { part: result(3) });
        assert_eq!(stored(), running());

        // mlcd stops here: the next one, of whatever build, finds all of it.
        part(PartDelta::Text { index: 7, text: "bye".into() });
        core.checkpoint_live();
        assert_eq!(stored(), running());
        assert!(core.live.lock().values().all(|l| l.stored == super::Stored::Whole));

        let mut end = running();
        core.publish(Event::MessageFinished { id, category, room, status: MessageStatus::Complete });
        end.status = MessageStatus::Complete;
        super::scrub_reasoning(&mut end);
        assert_eq!(stored(), end);

        // Its row went away under it (its project was deleted): said once, not tried at every checkpoint.
        let id = MessageId::new();
        let m = Message { id, category, room, author: Author::System, created_ms: 1, parts: vec![], status: MessageStatus::Streaming, place: Default::default() };
        core.publish(Event::MessageCreated(m));
        core.store.delete_message(id).unwrap();
        core.publish(Event::MessageDelta { id, category, room, delta: PartDelta::Text { index: 0, text: "a".into() } });
        core.checkpoint_parts();
        assert!(!core.has_dirty_live());
        // The next change stores all of it again.
        core.publish(Event::MessageDelta { id, category, room, delta: PartDelta::Text { index: 0, text: "b".into() } });
        core.checkpoint_parts();
        assert_eq!(core.store.get_message(id).unwrap().unwrap().parts, [text("ab")]);
    }

    /// A turn that ends between two running ones moves both (docs/specs/live-turn.md §3): what clients hear, what is stored
    /// and what a page shows are the same places, and the order of the running turns stays.
    #[test]
    fn every_turn_that_moves_is_stored_and_sent() {
        let dir = tempfile::tempdir().unwrap();
        let (core, category, room) = room_of(dir.path());
        let post = |author, status: MessageStatus, text: &str| {
            let parts = if text.is_empty() { vec![] } else { vec![Part::Text { text: text.into() }] };
            let m = Message { id: MessageId::new(), category, room, author, created_ms: 1, parts, status, place: Default::default() };
            core.publish(Event::MessageCreated(m.clone()));
            m.id
        };
        let mut events = core.bus.subscribe();
        let turns = [(); 3].map(|_| post(Author::Agent(AgentId::new()), MessageStatus::Streaming, ""));
        post(Author::Human, MessageStatus::Complete, "go");
        for id in turns {
            core.publish(Event::MessageDelta { id, category, room, delta: PartDelta::Text { index: 0, text: "Done this.".into() } });
        }
        let order = |all: &[Message]| -> Vec<MessageId> { timeline::project(all, 0).iter().filter(|s| s.live(all)).map(|s| all[s.msg].id).collect() };
        let was = order(&core.room_page(room, None, 50).unwrap().into_messages());
        assert_eq!(was.len(), 3);
        core.publish(Event::MessageFinished { id: was[1], category, room, status: MessageStatus::Complete });

        // A client that heard everything.
        let (mut all, mut last) = (Vec::<Message>::new(), Vec::new());
        while let Ok(ev) = events.try_recv() {
            let find = |all: &mut Vec<Message>, id: MessageId| all.iter().position(|m| m.id == id).unwrap();
            match ev {
                Event::MessageCreated(m) => all.push(m),
                Event::MessageDelta { id, delta, .. } => {
                    let i = find(&mut all, id);
                    all[i].apply(&delta);
                }
                Event::MessageCut { id, keep, cut, .. } => {
                    let i = find(&mut all, id);
                    assert!(cut.at > all[i].live_pos(), "a turn only moves down");
                    all[i].place.apply_cut(keep, &cut);
                    last.push((id, keep));
                }
                Event::MessageFinished { id, status, .. } => {
                    let i = find(&mut all, id);
                    all[i].status = status;
                    last.clear();
                }
                _ => {}
            }
        }
        assert_eq!(last, [(was[0], 1), (was[2], 0)], "after the end: one is cut, the other keeps its only cut and makes room");
        assert_eq!(order(&all), [was[0], was[2]]);
        assert_eq!(core.room_page(room, None, 50).unwrap().into_messages(), all);
        assert_eq!(core.store.room_page(room, None, 50).unwrap().into_messages(), all);
    }

    /// Claude Code asked for two pictures at once, and the first one is in the chat.
    #[tokio::test]
    async fn the_call_that_posted_stays_above_its_picture() {
        let dir = tempfile::tempdir().unwrap();
        let (core, category, room) = room_of(dir.path());
        let author = Author::Agent(AgentId::new());
        let post = |status, parts| {
            let m = Message { id: MessageId::new(), category, room, author, created_ms: 1, parts, status, place: Default::default() };
            core.publish(Event::MessageCreated(m.clone()));
            m.id
        };
        let input = |path: &str| serde_json::json!({ "path": path });
        let call = |id: &str| Part::ToolCall { call_id: id.into(), name: "mcp__malachite__send_media".into(), input: input(id) };
        let turn = post(MessageStatus::Streaming, vec![call("a.png"), call("b.png"), call("c.png")]);
        super::as_call("send_media", &input("b.png"), async { post(MessageStatus::Complete, vec![Part::Text { text: "b".into() }]) }).await;
        let all = core.room_page(room, None, 50).unwrap().into_messages();
        let turn = all.iter().find(|m| m.id == turn).unwrap();
        assert_eq!(turn.place.cuts[0].open, [0, 2], "the other two still run");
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
                | E::CameFromGit
                | E::AlreadyUndone { .. }
                | E::NotRecoverable(_)
                | E::Unresolved(_)
                | E::BuiltOn(_)
                | E::Conflict(_)
                | E::NotFastForward(_)
                | E::Incomplete(_)
                | E::Invalid(_)
                | E::TooLarge(_)
                | E::MergeBegun { .. }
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
            E::MergeBegun { from: "agent/fix-1a2b".into(), into: "main".into() },
            E::Stale { branch: "main".into(), expected: "ref a".into(), found: "ref b".into() },
            E::Dirty,
            E::Corrupt("gc: record of blob abc not where the index says (tree, segment, pack)".into()),
            E::Git("refs/heads/malachite/main is a symbolic ref; object missing".into()),
            E::NotAGitRepo(PathBuf::from("/Users/me/proj")),
            E::ActorClosed,
            E::ActorCrashed,
            E::NoLongerAvailable(format!("object {}", "cd".repeat(32))),
            E::NothingToUndo("main".into()),
            E::CameFromGit,
            E::AlreadyUndone { branch: "main".into(), change: ChangesetId([7; 32]) },
            E::NotRecoverable("agent/fix-1a2b".into()),
            E::Unresolved(vec!["src/lib.rs".into(), "README.md".into()]),
            E::BuiltOn(vec!["src/lib.rs".into()]),
            E::Conflict(vec!["src/lib.rs".into()]),
            E::NotFastForward("main".into()),
            E::Incomplete("a tree is missing".into()),
            E::Incomplete("the content of a file is missing".into()),
            E::Invalid("object abc is damaged".into()),
            E::Invalid("the transfer broke off (reset)".into()),
            E::TooLarge("an object of 300 MiB".into()),
            E::TooLarge("more than 20000 changed files".into()),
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

    /// An actor that outlives its agent's removal publishes its last state
    /// late: the record is not inserted again and clients don't hear of it.
    #[test]
    fn late_agent_states_never_bring_a_deleted_agent_back() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let store = mlc_store::Store::open(dir.path().join("t.db")).unwrap();
        let cat = Category { id: CategoryId::new(), name: "p".into(), root: dir.path().into(), position: 0, created_ms: 1 };
        store.insert_category(&cat).unwrap();
        let ch = Channel { id: ChannelId::new(), category: cat.id, name: "general".into(), kind: ChannelKind::Text, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None };
        store.insert_channel(&ch).unwrap();
        let info = AgentInfo {
            id: AgentId::new(),
            category: cat.id,
            room: Room::channel(ch.id),
            spec: AgentSpec {
                name: "alpha".into(),
                provider: ProviderId::Custom("mock".into()),
                model: "echo".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            state: AgentState::Idle,
            branch: "agent/alpha-0001".into(),
            workdir: dir.path().join("w"),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 1,
            meta: Default::default(),
        };
        store.insert_agent(&info).unwrap();
        let auth = mlc_auth::AuthManager::new(vec![], Arc::new(mlc_auth::MemoryTokenStore::new()));
        let cfg = crate::config::DaemonConfig::with_data_dir(dir.path());
        let core = super::Core::new(cfg, store, mlc_policy::Policy::new(), auth, Default::default());
        let mut rx = core.bus.subscribe();

        // An agent that exists: written and announced.
        let mut busy = info.clone();
        busy.state = AgentState::Thinking;
        core.publish(Event::AgentUpserted(busy.clone()));
        assert_eq!(core.store.get_agent(info.id).unwrap(), Some(busy.clone()));
        assert!(matches!(rx.try_recv(), Ok(Event::AgentUpserted(a)) if a == busy));

        // Removed, then its actor ends: nothing comes back.
        assert!(core.store.delete_agent(info.id).unwrap());
        let mut stopped = info.clone();
        stopped.state = AgentState::Stopped;
        core.publish(Event::AgentUpserted(stopped));
        assert_eq!(core.store.get_agent(info.id).unwrap(), None);
        assert!(core.store.list_agents(Some(cat.id)).unwrap().is_empty());
        assert!(rx.try_recv().is_err(), "clients don't hear of it after AgentRemoved");
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("Fix the Parser!", 24), "fix-the-parser");
        assert_eq!(slug("  ", 24), "agent");
        assert_eq!(slug("ÄÖ build", 24), "build");
        assert_eq!(slug("a-very-long-name-that-goes-on-and-on", 10), "a-very-lon");
    }
}
