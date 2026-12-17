//! Memory (docs/specs/memory-retrieval.md): requests, the agent tools'
//! backend, per-agent-session dedupe, and the two seams `mlc-memory` needs —
//! records from the store ([`StoreSource`]) and current pin versions from the
//! VCS ([`VcsPins`], on each project's `main`).
//!
//! Every search loads the scope's rows and matches them at call time; nothing
//! is indexed or cached between calls. Pin versions are looked up (one tree
//! read per project per call) only for the hits returned and the matches the
//! session already received.

use crate::core::{AgentRt, Core, RpcResult, blocking, vcs_err};
use mlc_agent::AgentCtx;
use mlc_memory::{Config, MemorySource, PinResolver, PinState, SearchRequest, Session, SourceError};
use mlc_protocol::*;
use crate::core::CatRt;
use mlc_vcs::{FlatTree, MAIN_BRANCH};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

/// What one live agent session has received.
#[derive(Default)]
struct AgentSession {
    session: Session,
    /// The record the agent last fetched or wrote: the default "current" node.
    current: Option<MemoryId>,
}

/// One agent's session, held for the whole of each search so that parallel
/// calls by the same agent (Claude Code makes parallel tool calls) take
/// turns instead of all starting from the same "already sent" set. Dropped
/// when the session ends (the agent's runtime goes away or is replaced).
struct Slot {
    rt: Weak<AgentRt>,
    state: Arc<tokio::sync::Mutex<AgentSession>>,
}

/// Per-agent-session memory state, kept in mlcd memory only.
#[derive(Default)]
pub(crate) struct MemoryState {
    sessions: Mutex<HashMap<AgentId, Slot>>,
}

impl MemoryState {
    /// `agent`'s live session (created on first use). `None` when the agent
    /// is not running: nothing is remembered then.
    fn slot(&self, core: &Core, agent: AgentId) -> Option<Arc<tokio::sync::Mutex<AgentSession>>> {
        let rt = core.agent_rt(agent)?;
        let mut map = self.sessions.lock();
        map.retain(|_, s| s.rt.strong_count() > 0);
        let fresh = || Slot { rt: Arc::downgrade(&rt), state: Default::default() };
        let s = map.entry(agent).or_insert_with(fresh);
        if !Weak::ptr_eq(&s.rt, &Arc::downgrade(&rt)) {
            *s = fresh();
        }
        Some(s.state.clone())
    }

    /// Note that `agent` received record `id` in full (it wrote or fetched it).
    async fn note(&self, core: &Core, agent: AgentId, id: MemoryId) {
        if let Some(slot) = self.slot(core, agent) {
            let mut s = slot.lock().await;
            s.current = Some(id);
            s.session.note(id);
        }
    }

    /// Records `agent`'s current session has received, in order.
    pub(crate) async fn seen(&self, core: &Core, agent: AgentId) -> Vec<MemoryId> {
        match self.slot(core, agent) {
            Some(slot) => slot.lock().await.session.seen().to_vec(),
            None => Vec::new(),
        }
    }
}

fn memory_dir(core: &Core) -> PathBuf { core.cfg.data_dir.join("memory") }

fn internal(e: impl std::fmt::Display) -> RpcError { RpcError::internal(e) }

// ───────────────────────────── seams ──────────────────────────────

/// Records straight from the store, loaded when the search asks: every tier
/// (unindexed records take part in the links, never in matching), minus
/// what this scope may not see ([`visible_in`]).
struct StoreSource(Arc<Core>);

impl MemorySource for StoreSource {
    fn load(&self, category: Option<CategoryId>) -> Result<Vec<MemoryRecord>, SourceError> {
        let mut recs = self.0.store.memory_scope(category, None)?;
        let mut origins = HashMap::new();
        recs.retain(|r| visible_in(&self.0, r, category, &mut origins));
        Ok(recs)
    }
}

/// The project an agent-written record came from: its session room's.
fn origin(core: &Core, r: &MemoryRecord, cache: &mut HashMap<Room, Option<CategoryId>>) -> Option<CategoryId> {
    let room = r.session?;
    *cache.entry(room).or_insert_with(|| core.room_category(room).ok())
}

/// May a reader in `scope` (`None` = the global tier only) see `r`? Project
/// records are scoped by the store. A global record an agent wrote is
/// unreviewed text from one project: until a person accepts it, only that
/// project (and the global-only view people use) sees it. Otherwise one
/// project's agent could put words in front of every other project's agents.
fn visible_in(core: &Core, r: &MemoryRecord, scope: Option<CategoryId>, cache: &mut HashMap<Room, Option<CategoryId>>) -> bool {
    if r.category.is_some() || !r.needs_review {
        return true;
    }
    match scope {
        None => true,
        Some(c) => origin(core, r, cache) == Some(c),
    }
}

/// Current version of a pinned path: its content version on the project's
/// `main`, for every reader (agents and people see the same staleness). A
/// record written on a change that is not on `main` yet (an agent's unmerged
/// work) pins newer versions than `main`'s, so it is not stale. `main`'s head
/// and tree are read lazily, once per project per call, and only for hits.
struct VcsPins {
    core: Arc<Core>,
    mains: Mutex<HashMap<CategoryId, Option<MainHead>>>,
    trees: Mutex<HashMap<CategoryId, Option<Arc<FlatTree>>>>,
}

/// A project's repository and the head of its `main`.
type MainHead = (Arc<CatRt>, ChangesetId);

impl VcsPins {
    fn new(core: Arc<Core>) -> Self { VcsPins { core, mains: Default::default(), trees: Default::default() } }

    fn main(&self, cat: CategoryId) -> Option<MainHead> {
        self.mains
            .lock()
            .entry(cat)
            .or_insert_with(|| {
                let rt = self.core.cat_rt(cat).ok()?;
                let head = rt.repo.head(MAIN_BRANCH).ok()?;
                Some((rt, head))
            })
            .clone()
    }

    fn tree(&self, cat: CategoryId) -> Option<Arc<FlatTree>> {
        let main = self.main(cat);
        self.trees
            .lock()
            .entry(cat)
            .or_insert_with(|| {
                let (rt, head) = main?;
                rt.repo.flat_tree(&head).ok().map(Arc::new)
            })
            .clone()
    }
}

impl PinResolver for VcsPins {
    fn current_version(&self, category: Option<CategoryId>, path: &str) -> PinState {
        let Some(cat) = category else { return PinState::Unknown };
        match self.tree(cat) {
            None => PinState::Unknown,
            Some(t) => t.get(path).map_or(PinState::Missing, |m| PinState::Current(m.hash.to_hex())),
        }
    }

    fn includes(&self, category: Option<CategoryId>, change: ChangesetId) -> bool {
        let Some((rt, head)) = category.and_then(|c| self.main(c)) else { return true };
        // A change the history no longer knows is compared like any other.
        rt.repo.is_ancestor(&change, &head).unwrap_or(true)
    }
}

// ───────────────────────────── search ─────────────────────────────

/// The one search path: `MemorySearch` (people, the UI) and the agents'
/// `memory_search` tool both land here. A person's search is a session of its
/// own that ends with the call (a record already listed by an earlier query
/// of the batch comes back as its id); an agent's session lasts as long as
/// the agent runs and supplies the default `current` record. So on a fresh
/// agent session both give the same answer. Search as `agent` or as a person
/// (`None`).
async fn search(
    core: &Arc<Core>,
    category: Option<CategoryId>,
    queries: Vec<String>,
    limit: u32,
    current: Option<MemoryId>,
    agent: Option<&AgentCtx>,
) -> RpcResult<MemorySearchResult> {
    if let Some(c) = category {
        core.category(c)?;
    }
    // An agent's session is held for the whole search: its parallel calls
    // take turns, each seeing what the previous one sent.
    let mut held = match agent.and_then(|ctx| core.memory.slot(core, ctx.agent)) {
        Some(slot) => Some(slot.lock_owned().await),
        None => None,
    };
    let person = agent.is_none();
    let c = core.clone();
    blocking(move || {
        let cfg = Config::load(&memory_dir(&c));
        let pins = VcsPins::new(c.clone());
        let current = current.or(held.as_ref().and_then(|s| s.current));
        let req = SearchRequest { category, queries, limit: limit as usize, current };
        let mut one_call = Session::default();
        let session = match held.as_mut() {
            Some(s) => Some(&mut s.session),
            None if person => Some(&mut one_call),
            None => None,
        };
        mlc_memory::search(&cfg, &StoreSource(c.clone()), &pins, &req, session).map_err(internal)
    })
    .await
}

pub(crate) async fn agent_search(
    core: &Arc<Core>,
    ctx: &AgentCtx,
    queries: Vec<String>,
    limit: u32,
    current: Option<MemoryId>,
) -> RpcResult<MemorySearchResult> {
    search(core, Some(ctx.category), queries, limit, current, Some(ctx)).await
}

/// A record `ctx`'s agent may read: its own project's or the global tier's
/// (another project's unreviewed global records excepted, see [`visible_in`]).
pub(crate) async fn agent_get(core: &Arc<Core>, ctx: &AgentCtx, id: MemoryId) -> RpcResult<MemoryRecord> {
    let r = get(core, id).await?;
    if r.category.is_some_and(|c| c != ctx.category) || !visible_in(core, &r, Some(ctx.category), &mut HashMap::new()) {
        return Err(RpcError::not_found(format!("memory record {id:?}")));
    }
    core.memory.note(core, ctx.agent, id).await;
    Ok(r)
}

/// The messages `ctx`'s agent may read among those record `id` points at
/// (its own project's), in the record's order. Gone ones are skipped.
pub(crate) async fn agent_messages(core: &Arc<Core>, ctx: &AgentCtx, ids: Vec<MessageId>) -> RpcResult<Vec<Message>> {
    let store = core.store.clone();
    let cat = ctx.category;
    blocking(move || {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(m) = store.get_message(id)?.filter(|m| m.category == cat) {
                out.push(m);
            }
        }
        Ok(out)
    })
    .await
}

async fn get(core: &Arc<Core>, id: MemoryId) -> RpcResult<MemoryRecord> {
    let store = core.store.clone();
    blocking(move || store.get_memory(id)?.ok_or_else(|| RpcError::not_found(format!("memory record {id:?}")))).await
}

// ───────────────────────────── writes ─────────────────────────────

/// Pin `paths` at their versions on `branch` of `cat`. Every path must exist there.
fn pin_paths(core: &Core, cat: CategoryId, branch: &str, paths: &[String]) -> RpcResult<(Option<ChangesetId>, Vec<MemoryPin>)> {
    let rt = core.cat_rt(cat)?;
    let head = rt.repo.head(branch).map_err(vcs_err)?;
    if paths.is_empty() {
        return Ok((Some(head), Vec::new()));
    }
    let tree = rt.repo.flat_tree(&head).map_err(vcs_err)?;
    let mut pins = Vec::with_capacity(paths.len());
    for p in paths {
        let path = mlc_vcs::normalize_rel_path(p).map_err(vcs_err)?;
        let Some(meta) = tree.get(&path) else {
            return Err(RpcError::bad_request(format!(
                "`{path}` is not committed on {branch}: commit it first, or leave it out of `paths`"
            )));
        };
        pins.push(MemoryPin { path, version: meta.hash.to_hex() });
    }
    Ok((Some(head), pins))
}

/// Links must point at records every reader of the new record can see: a
/// project record's at its project's or global ones, a global record's at
/// global ones only (else other projects would get this project's ids).
fn check_links(core: &Core, scope: Option<CategoryId>, n: &NewMemory) -> RpcResult<()> {
    for id in n.derived_from.iter().chain(&n.depends_on) {
        let r = core.store.get_memory(*id)?.ok_or_else(|| RpcError::bad_request(format!("linked record {id:?} does not exist")))?;
        if r.category.is_some() && r.category != scope {
            return Err(RpcError::bad_request(if scope.is_none() {
                format!("linked record {id:?} belongs to a project: a global record links to global records only")
            } else {
                format!("linked record {id:?} belongs to another project")
            }));
        }
    }
    Ok(())
}

/// Referenced messages must exist and come from `origin`'s rooms (any
/// project's for a person's global record).
fn check_messages(core: &Core, origin: Option<CategoryId>, ids: &[MessageId]) -> RpcResult<()> {
    for id in ids {
        let m = core.store.get_message(*id)?.ok_or_else(|| RpcError::bad_request(format!("message {id:?} does not exist")))?;
        if origin.is_some_and(|c| c != m.category) {
            return Err(RpcError::bad_request(format!("message {id:?} belongs to another project")));
        }
    }
    Ok(())
}

/// Shared write path. `agent`: written by that agent from its branch (flagged
/// for review when searchable); `None`: written by the human against `main`.
async fn write(core: &Arc<Core>, new: NewMemory, agent: Option<&AgentCtx>) -> RpcResult<MemoryRecord> {
    let n = mlc_memory::check_write(new).map_err(RpcError::bad_request)?;
    // The project the record's provenance comes from.
    let origin = agent.map(|a| a.category).or(n.category);
    if let (Some(ctx), Some(c)) = (agent, n.category)
        && c != ctx.category
    {
        return Err(RpcError::bad_request("agents write to their own project or the global tier"));
    }
    if let Some(c) = n.category {
        core.category(c)?;
    }
    if n.category.is_none() && !n.paths.is_empty() {
        return Err(RpcError::bad_request(
            "global records cannot pin project files: leave out `paths`, or write the record in the project",
        ));
    }
    if agent.is_some() && n.category.is_none() && n.tier == MemoryTier::Unindexed {
        return Err(RpcError::bad_request(
            "an unindexed record points at your project's messages, which other projects cannot read: write it in the project",
        ));
    }
    let c = core.clone();
    let ctx = agent.cloned();
    let record = blocking(move || {
        let branch = ctx.as_ref().map(|a| a.branch.clone()).unwrap_or_else(|| MAIN_BRANCH.to_string());
        let (changeset, pins) = match origin {
            Some(cat) => pin_paths(&c, cat, &branch, &n.paths)?,
            None => (None, Vec::new()),
        };
        let searchable = n.tier == MemoryTier::Searchable;
        if ctx.is_some() && searchable && changeset.is_none() {
            return Err(RpcError::bad_request("cannot record where this came from (no project change): not saved"));
        }
        check_links(&c, n.category, &n)?;
        check_messages(&c, origin, &n.messages)?;
        let record = MemoryRecord {
            id: MemoryId::new(),
            category: n.category,
            tier: n.tier,
            kind: n.kind,
            title: n.title,
            body: n.body,
            tags: n.tags,
            author: ctx.as_ref().map_or(Author::Human, |a| Author::Agent(a.agent)),
            session: ctx.as_ref().map(|a| a.room),
            created_ms: now_ms(),
            changeset,
            pins,
            needs_review: ctx.is_some() && searchable,
            derived_from: n.derived_from,
            depends_on: n.depends_on,
            messages: n.messages,
        };
        c.store.insert_memory(&record)?;
        Ok(record)
    })
    .await?;
    if let Some(ctx) = agent {
        core.memory.note(core, ctx.agent, record.id).await;
    }
    Ok(record)
}

pub(crate) async fn agent_write(core: &Arc<Core>, ctx: &AgentCtx, new: NewMemory) -> RpcResult<MemoryRecord> {
    write(core, new, Some(ctx)).await
}

// ───────────────────────────── review ─────────────────────────────

/// Apply `accept` / `reject`, then list what still awaits review in
/// `category` plus the global tier. Everything is checked before anything
/// changes: an id outside the queue fails the whole call.
async fn review(core: &Arc<Core>, category: Option<CategoryId>, accept: Vec<MemoryId>, reject: Vec<MemoryId>) -> RpcResult<Vec<MemoryRecord>> {
    if let Some(c) = category {
        core.category(c)?;
    }
    if let Some(id) = accept.iter().find(|id| reject.contains(id)) {
        return Err(RpcError::bad_request(format!("{id:?} is both accepted and rejected")));
    }
    let store = core.store.clone();
    blocking(move || {
        if accept.is_empty() && reject.is_empty() {
            return Ok(store.memory_needs_review(category)?);
        }
        let queue = store.memory_needs_review(category)?;
        for id in accept.iter().chain(&reject) {
            if !queue.iter().any(|r| r.id == *id) {
                return Err(match store.get_memory(*id)? {
                    None => RpcError::not_found(format!("memory record {id:?}")),
                    Some(r) if r.category.is_some() && r.category != category => {
                        RpcError::bad_request(format!("{id:?} belongs to another project"))
                    }
                    Some(_) => RpcError::bad_request(format!("{id:?} is not awaiting review")),
                });
            }
        }
        for id in &accept {
            store.set_memory_needs_review(*id, false)?;
        }
        for id in &reject {
            store.delete_memory(*id)?;
        }
        Ok(store.memory_needs_review(category)?)
    })
    .await
}

// ───────────────────────────── alias proposals ─────────────────────────────

const DECISION_FILES: &[&str] = &["docs/DECISIONS.md", "DECISIONS.md"];
const PROPOSAL_LOG_LIMIT: usize = 500;

async fn seed_aliases(core: &Arc<Core>, category: Option<CategoryId>) -> RpcResult<(PathBuf, u32)> {
    let cats: Vec<CategoryId> = match category {
        Some(c) => {
            core.category(c)?;
            vec![c]
        }
        None => core.store.list_categories()?.into_iter().map(|c| c.id).collect(),
    };
    let c = core.clone();
    blocking(move || {
        let mut titles = Vec::new();
        let mut messages = Vec::new();
        for cat in cats {
            let Ok(rt) = c.cat_rt(cat) else { continue };
            let Ok(head) = rt.repo.head(MAIN_BRANCH) else { continue };
            for f in DECISION_FILES {
                if let Ok(bytes) = rt.repo.read_file(&head, f) {
                    titles.extend(mlc_memory::seed::decision_titles(&String::from_utf8_lossy(&bytes)));
                }
            }
            if let Ok(log) = rt.repo.log(MAIN_BRANCH, PROPOSAL_LOG_LIMIT) {
                messages.extend(log.into_iter().map(|cs| cs.message));
            }
        }
        let dir = memory_dir(&c);
        let existing = Config::load(&dir).aliases;
        let proposal = mlc_memory::seed::propose(&titles, &messages, &existing);
        let path = mlc_memory::seed::write_proposal(&dir, &proposal).map_err(internal)?;
        Ok((path, proposal.len() as u32))
    })
    .await
}

// ───────────────────────────── requests ─────────────────────────────

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    Ok(match req {
        Request::MemorySearch { category, queries, limit, current } => {
            Response::MemoryResults(search(core, category, queries, limit, current, None).await?)
        }
        Request::MemoryGet { id } => Response::MemoryRecord(get(core, id).await?),
        Request::MemoryWrite { record } => Response::MemoryRecord(write(core, record, None).await?),
        Request::MemoryReview { category, accept, reject } => Response::MemoryRecords(review(core, category, accept, reject).await?),
        Request::MemorySeedAliases { category } => {
            let (path, entries) = seed_aliases(core, category).await?;
            Response::MemoryAliasProposal { path, entries }
        }
        Request::MemorySeen { agent } => {
            core.agent_info(agent)?;
            Response::MemoryIds(core.memory.seen(core, agent).await)
        }
        other => return Err(RpcError::bad_request(format!("not a memory request: {other:?}"))),
    })
}
