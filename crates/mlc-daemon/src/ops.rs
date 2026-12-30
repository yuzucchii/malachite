//! Category / channel / thread operations and per-category runtimes
//! (VCS repo + code index + watcher).

use crate::core::{CatRt, Core, RpcResult, blocking, vcs_err};
use mlc_index::CodeIndex;
use mlc_protocol::*;
use mlc_vcs::{MAIN_BRANCH, Repo, RepoOptions};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Open (or create) the VCS repo and code index of a category. With
/// `import`, the project root is snapshotted into `main` first.
pub(crate) async fn open_category_rt(core: &Arc<Core>, id: CategoryId, root: &Path, import: Option<String>) -> RpcResult<Arc<CatRt>> {
    let core = core.clone();
    let index_dir = core.cfg.index_dir(id);
    let root = root.to_path_buf();
    blocking(move || {
        let repo = open_repo(&core, id)?;
        if let Some(msg) = import {
            repo.import_dir(&root, MAIN_BRANCH, Author::System, &msg)
                .map_err(|e| RpcError::bad_request(format!("cannot import {}: {}", root.display(), vcs_err(e).message)))?;
        }
        if !repo.has_branch(MAIN_BRANCH) {
            repo.create_empty_branch(MAIN_BRANCH, None).map_err(vcs_err)?;
        }
        let index = if root.is_dir() {
            match CodeIndex::open(&index_dir, &root) {
                Ok(i) => Some(i),
                Err(e) => {
                    tracing::warn!("open index for {}: {e}", root.display());
                    None
                }
            }
        } else {
            tracing::warn!("category root {} is missing; index disabled", root.display());
            None
        };
        Ok(Arc::new(CatRt { id, root, repo, index, watcher: Mutex::new(None), exchange: Default::default() }))
    })
    .await
}

/// The history of a category. The working copies of all of them are cloned from one shared cache.
pub(crate) fn open_repo(core: &Core, id: CategoryId) -> RpcResult<Repo> {
    let opts = RepoOptions { fp_cache: Some(core.cfg.fp_cache_dir()), ..Default::default() };
    Repo::open_with(core.cfg.vcs_dir(id), opts).map_err(vcs_err)
}

/// Refresh the index in the background (→ `IndexUpdated`), then watch the root.
pub(crate) fn start_indexing(core: &Arc<Core>, rt: Arc<CatRt>) {
    let Some(idx) = rt.index.clone() else { return };
    let core = core.clone();
    tokio::spawn(async move {
        let category = rt.id;
        match idx.refresh_async().await {
            Ok(stats) => core.publish(Event::IndexUpdated { category, stats }),
            Err(e) => tracing::warn!("index refresh of {}: {e}", rt.root.display()),
        }
        let still_there = core.cats.read().get(&category).is_some_and(|r| Arc::ptr_eq(r, &rt));
        if !core.cfg.index_watch || core.is_shutting_down() || !still_there {
            return;
        }
        let weak = Arc::downgrade(&core);
        match idx.watch(move |r| {
            if r.changed()
                && let Some(core) = weak.upgrade()
            {
                core.send(Event::IndexUpdated { category, stats: r.stats.clone() });
            }
        }) {
            Ok(w) => *rt.watcher.lock() = Some(w),
            Err(e) => tracing::warn!("watch {}: {e}", rt.root.display()),
        }
    });
}

/// Load the runtimes of every stored category (daemon start), then make sure
/// the built-in "Malachite" system category exists and its live widgets are
/// in sync ([`crate::system`]).
pub(crate) async fn load_categories(core: &Arc<Core>) -> anyhow::Result<()> {
    for cat in core.store.list_categories()? {
        match open_category_rt(core, cat.id, &cat.root, None).await {
            Ok(rt) => {
                core.cats.write().insert(cat.id, rt.clone());
                start_indexing(core, rt);
            }
            Err(e) => tracing::warn!("category {} ({}): {}", cat.name, cat.id, e.message),
        }
    }
    crate::system::start(core).await;
    Ok(())
}

pub(crate) async fn create_category(core: &Arc<Core>, name: &str, root: PathBuf) -> RpcResult<Category> {
    let general = core.cfg.create_general_channel;
    create_category_with(core, name, root, general).await
}

/// [`create_category`] with explicit control over the `#general` channel.
pub(crate) async fn create_category_with(core: &Arc<Core>, name: &str, root: PathBuf, general_channel: bool) -> RpcResult<Category> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(RpcError::bad_request("category name is empty"));
    }
    let root = absolute(root)?;
    let root = tokio::fs::canonicalize(&root).await.map_err(|e| RpcError::bad_request(format!("{}: {e}", root.display())))?;
    if !root.is_dir() {
        return Err(RpcError::bad_request(format!("{} is not a directory", root.display())));
    }
    let import = Some(format!("Import {name}"));
    add_category(core, NewCategory::new(core), name, root, import, general_channel).await
}

/// The data of a category that is still being made. It goes again unless [`add_category`] gets to the end.
pub(crate) struct NewCategory {
    pub id: CategoryId,
    dir: Option<PathBuf>,
}

impl NewCategory {
    pub fn new(core: &Core) -> Self {
        let id = CategoryId::new();
        NewCategory { id, dir: Some(core.cfg.category_dir(id)) }
    }
}

impl Drop for NewCategory {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Make `new` a category. With `import` it begins with the files in `root`.
pub(crate) async fn add_category(core: &Arc<Core>, mut new: NewCategory, name: String, root: PathBuf, import: Option<String>, general_channel: bool) -> RpcResult<Category> {
    let id = new.id;
    let rt = open_category_rt(core, id, &root, import).await?;
    let cat = Category { id, name, root, position: core.store.next_category_position()?, created_ms: now_ms() };
    core.store.insert_category(&cat)?;
    new.dir = None;
    core.cats.write().insert(id, rt.clone());
    core.publish(Event::CategoryUpserted(cat.clone()));
    if general_channel {
        create_channel(core, id, "general", ChannelKind::Text, None)?;
    }
    start_indexing(core, rt);
    Ok(cat)
}

pub(crate) async fn delete_category(core: &Arc<Core>, id: CategoryId) -> RpcResult<()> {
    core.category(id)?;
    core.stop_agents_where(|a| a.category == id).await;
    let rt = core.cats.write().remove(&id);
    if let Some(rt) = rt
        && let Some(w) = rt.watcher.lock().take()
    {
        drop(w);
    }
    core.store.delete_category(id)?;
    for of_it in [crate::chordinator::marker_key(id), crate::remote::setting(id)] {
        if let Err(e) = core.store.delete_setting(&of_it) {
            tracing::debug!("forget {of_it}: {e}");
        }
    }
    crate::builds::forget_project(core, id);
    let dir = core.cfg.category_dir(id);
    tokio::task::spawn_blocking(move || {
        if dir.exists()
            && let Err(e) = std::fs::remove_dir_all(&dir)
        {
            tracing::warn!("remove {}: {e}", dir.display());
        }
    });
    core.publish(Event::CategoryDeleted { id });
    Ok(())
}

pub(crate) fn create_channel(core: &Core, category: CategoryId, name: &str, kind: ChannelKind, topic: Option<String>) -> RpcResult<Channel> {
    create_channel_as(core, ChannelId::new(), category, name, kind, topic)
}

/// [`create_channel`] under an id that was written down before.
pub(crate) fn create_channel_as(core: &Core, id: ChannelId, category: CategoryId, name: &str, kind: ChannelKind, topic: Option<String>) -> RpcResult<Channel> {
    core.category(category)?;
    let name = name.trim().trim_start_matches('#').trim().to_string();
    if name.is_empty() {
        return Err(RpcError::bad_request("channel name is empty"));
    }
    ensure_channel_name_free(core, category, &name, None)?;
    let ch = Channel {
        id,
        category,
        name,
        kind,
        topic: topic.filter(|t| !t.trim().is_empty()),
        position: core.store.next_channel_position(category)?,
        created_ms: now_ms(),
        icon: None,
        icon_color: None,
    };
    core.store.insert_channel(&ch)?;
    core.publish(Event::ChannelUpserted(ch.clone()));
    Ok(ch)
}

/// Channel names are unique per category (case-insensitive), so rooms can be
/// addressed as `project/#name`.
pub(crate) fn ensure_channel_name_free(core: &Core, category: CategoryId, name: &str, except: Option<ChannelId>) -> RpcResult<()> {
    let taken = core.store.list_channels(category)?.into_iter().any(|c| Some(c.id) != except && c.name.eq_ignore_ascii_case(name));
    if taken {
        return Err(RpcError::new(ErrorCode::Conflict, format!("a channel named `{name}` already exists in this project")));
    }
    Ok(())
}

/// `base`, or `base-2`, `base-3`, … whichever is not yet a channel name in `category`.
pub(crate) fn free_channel_name(core: &Core, category: CategoryId, base: &str) -> RpcResult<String> {
    let names: Vec<String> = core.store.list_channels(category)?.into_iter().map(|c| c.name.to_lowercase()).collect();
    let mut candidate = base.to_string();
    let mut n = 2;
    while names.contains(&candidate.to_lowercase()) {
        candidate = format!("{base}-{n}");
        n += 1;
    }
    Ok(candidate)
}

pub(crate) async fn delete_channel(core: &Arc<Core>, id: ChannelId) -> RpcResult<()> {
    let ch = core.channel(id)?;
    // The built-in `@chordinator` lives here: it is always present.
    if core.cfg.chordinator
        && let Some(a) = core.store.list_agents(Some(ch.category))?.into_iter().find(|a| a.room.channel == id && crate::lifecycle::is_builtin(a))
    {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!("#{} can't be deleted: it is where {} lives, and every project keeps its coordinator", ch.name, crate::routing::at_name(&a.spec.name)),
        ));
    }
    let _guard = core.lifecycle.lock().await;
    let agents = || -> RpcResult<Vec<AgentInfo>> { Ok(core.store.list_agents(Some(ch.category))?.into_iter().filter(|a| a.room.channel == id).collect()) };
    let ids: Vec<AgentId> = agents()?.iter().map(|a| a.id).collect();
    core.deny_pending_of(ch.category, &ids, "the channel was deleted");
    core.stop_agents_where(|a| a.room.channel == id).await;
    let removed = agents()?;
    // As for a removed agent or a deleted post: what they had not committed is saved on their branches first.
    let kept = futures::future::join_all(removed.iter().map(|a| core.discard_agent_files(a))).await;
    core.store.delete_channel(id)?;
    for a in &removed {
        core.forget_agent(a.id);
        core.publish(Event::AgentRemoved { id: a.id, category: ch.category });
    }
    core.publish(Event::ChannelDeleted { id, category: ch.category });
    for (a, k) in removed.iter().zip(kept) {
        let Some(k) = k else { continue };
        crate::manage::tell_project(core, ch.category, &k.notice(&a.spec.name));
    }
    Ok(())
}

pub(crate) fn create_thread(core: &Core, forum: ChannelId, title: &str, tags: Vec<String>) -> RpcResult<ForumThread> { create_thread_as(core, ThreadId::new(), forum, title, tags) }

/// [`create_thread`] under an id that was written down before.
pub(crate) fn create_thread_as(core: &Core, id: ThreadId, forum: ChannelId, title: &str, tags: Vec<String>) -> RpcResult<ForumThread> {
    let ch = core.channel(forum)?;
    if ch.kind != ChannelKind::Forum {
        return Err(RpcError::bad_request(format!("#{} is not a forum channel", ch.name)));
    }
    let title = title.trim().to_string();
    if title.is_empty() {
        return Err(RpcError::bad_request("thread title is empty"));
    }
    let now = now_ms();
    let th = ForumThread { id, channel: forum, category: ch.category, title, tags, created_ms: now, updated_ms: now };
    core.store.insert_thread(&th)?;
    core.publish(Event::ThreadUpserted(th.clone()));
    Ok(th)
}

/// The path of a project folder. A relative one would depend on where mlcd runs.
pub(crate) fn absolute(p: PathBuf) -> RpcResult<PathBuf> {
    let p = match (p.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => p,
    };
    if p.is_absolute() { Ok(p) } else { Err(RpcError::bad_request(format!("project root must be an absolute path: {}", p.display()))) }
}

// ───────────────────────────── undo ─────────────────────────────

/// The change a person names by its id or the first digits of it, among the steps `branch` took.
fn step_of(repo: &mlc_vcs::Repo, branch: &str, change: &str) -> RpcResult<ChangesetId> {
    let want = change.trim().to_ascii_lowercase();
    if want.len() < 4 || !want.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(RpcError::bad_request(format!("`{}` is not the id of a change (at least its first 4 digits)", change.trim())));
    }
    let mut hits: Vec<ChangesetId> = repo.oplog(Some(branch), 0).map_err(vcs_err)?.into_iter().map(|e| e.new).filter(|id| id.to_hex().starts_with(&want)).collect();
    hits.sort_unstable_by_key(|id| id.0);
    hits.dedup();
    match hits.as_slice() {
        [one] => Ok(*one),
        [] => Err(RpcError::new(ErrorCode::NotFound, format!("{branch} never went to a change `{want}` (`mlc vcs log` lists its changes)"))),
        _ => Err(RpcError::bad_request(format!("several changes start with `{want}`: give more digits"))),
    }
}

/// `VcsUndo`: move `branch` back to before its last change and return the new head. With `change` (`UndoChange`): undo
/// the step that brought the branch there with a new change, also when more came since
/// ([`mlc_vcs::Repo::undo_change`]), and tell the agent whose work it was.
///
/// If a live agent works on `branch`, its working copy must follow the new
/// head. That is only safe while the agent is idle and its working copy is
/// clean: a dirty copy committed later would be merged with the undone head
/// and bring the undone change back. So the undo is refused otherwise, and the
/// working copy is moved to the new head right after.
pub(crate) async fn undo(core: &Arc<Core>, category: CategoryId, branch: &str, change: Option<String>) -> RpcResult<ChangesetInfo> {
    let rt = core.cat_rt(category)?;
    let agent = core
        .agents
        .read()
        .values()
        .find(|a| !a.ws.is_closed() && a.ws.branch() == branch && a.handle.info().category == category)
        .cloned();
    if let Some(a) = &agent {
        let info = a.handle.info();
        if matches!(info.state, AgentState::Thinking | AgentState::RunningTool { .. } | AgentState::AwaitingPermission { .. }) {
            return Err(RpcError::new(
                ErrorCode::Conflict,
                format!("{} is working on {branch} right now; undo once it is idle, or stop it first", info.spec.name),
            ));
        }
        if !a.ws.status().await.map_err(vcs_err)?.is_empty() {
            return Err(RpcError::new(
                ErrorCode::Conflict,
                format!("{} has uncommitted changes on {branch}; undo once they are committed, or stop the agent first", info.spec.name),
            ));
        }
    }
    let b = branch.to_string();
    let repo = rt.repo.clone();
    let (head, undone) = blocking(move || {
        let mut undone = None;
        let head = match change {
            Some(c) => {
                let id = step_of(&repo, &b, &c)?;
                undone = Some(repo.changeset(&id).map_err(vcs_err)?);
                repo.undo_change(&b, &id, Author::Human).map_err(vcs_err)?
            }
            None => repo.undo(&b).map_err(vcs_err)?,
        };
        if head == ChangesetId::NULL {
            // Back to the branch's empty start: there is no changeset to describe.
            let empty = ChangesetInfo {
                id: ChangesetId::NULL,
                parents: vec![],
                author: Author::System,
                branch: b,
                message: String::new(),
                created_ms: now_ms(),
                files_changed: 0,
            };
            return Ok((empty, undone));
        }
        Ok((repo.changeset(&head).map_err(vcs_err)?, undone))
    })
    .await?;
    if let Some(a) = agent {
        // A status call makes the (clean) working copy follow the moved head.
        if let Err(e) = a.ws.status().await {
            tracing::warn!("working copy of {branch} after undo: {e}");
        }
        core.touch_agent_index(a.handle.id());
    }
    // The branch moved: whoever follows it (the live widgets of the system category) looks again.
    if head.id != ChangesetId::NULL {
        core.publish(Event::Committed { category, changeset: head.clone() });
    }
    if let Some(undone) = undone.filter(|_| branch == mlc_vcs::MAIN_BRANCH)
        && let Err(e) = crate::landing::taken_back(core, category, undone, head.id).await
    {
        tracing::warn!("tell an agent that its work was taken off {branch}: {}", e.message);
    }
    tracing::info!("undid a change on {branch} in category {category}; head is now {}", head.id.short());
    Ok(head)
}
