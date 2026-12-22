//! The builds of agents on the disk (docs/specs/build-store.md): packed when nobody uses them, there again before the
//! next command that needs them, deleted only when the owner chose that (`storage.builds.*`).
//!
//! * A build belongs to one agent: its cargo target dir, or a folder in its working copy that `mlc_buildstore::kinds`
//!   knows and the version history does not have ([`builds_of`]).
//! * Whatever may use a build enters first ([`enter`]): a shell command, a workflow's check, a file tool that reaches into
//!   a packed folder, a tool of Claude Code before it is allowed. Entering stops a pack at work on this agent's build and
//!   unpacks what is packed. Commands that only look at files ([`only_looks`]) do not need builds and unpack nothing.
//! * Everything else happens in [`pass`], once a minute and when an agent comes to rest, one build at a time, and never to an
//!   agent [`at_work`] or to a folder a program uses (`mlc_buildstore::in_use`).

use crate::agents::text_message;
use crate::core::{Core, RpcResult, blocking};
use mlc_agent::AgentCtx;
use mlc_buildstore::kinds::{self, Kind};
use mlc_buildstore::{Error, Job, Step, Store};
use mlc_protocol::buildstore::*;
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// How often builds are looked at.
const TICK: Duration = Duration::from_secs(60);
/// Below this much free disk, builds at rest are packed without waiting (nothing is lost by it).
const TIGHT: u64 = 20 << 30;
/// Packing a folder that frees less than this is not worth the wait of the next command …
const WORTH: u64 = 8 << 20;
/// … nor one that shares most of its files with others (clones and hard links of a package manager's store): one in this
/// many bytes has to be its own.
const OWN_SHARE: u64 = 4;
/// What an estimate reads.
const SAMPLE: u64 = 128 << 20;
/// The language of the cargo target dir that every agent has.
const RUST: &str = "rust";

/// What the daemon knows about builds.
#[derive(Default)]
pub(crate) struct State {
    store: OnceLock<Option<Arc<Store>>>,
    agents: Mutex<HashMap<AgentId, Arc<Mine>>>,
    estimate: Mutex<Option<BuildEstimate>>,
    doing: Mutex<Option<String>>,
    wake: tokio::sync::Notify,
    /// One [`pass`] at a time, also when somebody asks for one.
    passing: tokio::sync::Mutex<()>,
}

impl State {
    /// Something changed that may make a build due (a setting).
    pub(crate) fn look_again(&self) { self.wake.notify_one(); }
}

/// The builds of one agent.
#[derive(Default)]
struct Mine {
    /// Shared by commands that may use them, alone while they are packed, unpacked or deleted.
    gate: Arc<tokio::sync::RwLock<()>>,
    /// How many wait to use them: a pack at work stops.
    wanted: AtomicUsize,
    /// The folders the store has.
    packed: Mutex<HashSet<PathBuf>>,
    /// The folders that are there, as they were found after the last use (when that was).
    found: Mutex<Option<(Millis, Vec<Found>)>>,
    /// The last use by a command; also one that belongs to no turn of the agent (a workflow's check).
    used: Mutex<Millis>,
    /// Its task is over, and nothing used a build since.
    ended: AtomicBool,
    /// "Smallest" deleted what there was, when it was last used and as the settings were: there is nothing new to look for.
    emptied: Mutex<Option<(Millis, BuildStoreSettings)>>,
}

#[derive(Clone)]
struct Found {
    path: PathBuf,
    kind: Kind,
    /// Its bytes on the disk that nobody shares, and all of them.
    own: u64,
    all: u64,
}

impl Core {
    fn mine(&self, agent: AgentId) -> Arc<Mine> { self.builds.agents.lock().entry(agent).or_default().clone() }

    fn build_store(&self) -> Option<Arc<Store>> { self.builds.store.get().cloned().flatten() }

    fn build_settings(&self) -> BuildStoreSettings { BuildStoreSettings::read(|k| self.store.get_setting(k).ok().flatten()) }
}

/// Open the store and start looking after builds. Without a store (its folder cannot be made) builds stay as they are.
pub(crate) async fn start(core: &Arc<Core>) {
    let dir = core.cfg.builds_dir();
    let store = tokio::task::spawn_blocking(move || Store::open(&dir)).await;
    let store = match store {
        Ok(Ok(s)) => Some(Arc::new(s)),
        Ok(Err(e)) => {
            tracing::warn!("builds are not packed: {e}");
            None
        }
        Err(e) => {
            tracing::error!("builds are not packed: {e}");
            None
        }
    };
    for p in store.iter().filter_map(|s| s.packs().ok()).flatten() {
        if let Ok(agent) = p.owner.parse() {
            core.mine(agent).packed.lock().insert(p.folder);
        }
    }
    let there = store.is_some();
    let _ = core.builds.store.set(store);
    if !there {
        return;
    }
    let weak = Arc::downgrade(core);
    tokio::spawn(async move {
        loop {
            {
                let Some(core) = weak.upgrade() else { return };
                let woken = core.builds.wake.notified();
                tokio::select! {
                    () = woken => {}
                    () = tokio::time::sleep(TICK) => {}
                }
                if core.is_shutting_down() {
                    return;
                }
                if let Err(e) = pass(&core, None).await {
                    tracing::warn!("builds: {}", e.message);
                }
            }
        }
    });
}

// ───────────────────────────────── use ─────────────────────────────────

/// While this lives, the agent's builds are there and stay.
pub(crate) struct Use {
    mine: Arc<Mine>,
    _gate: tokio::sync::OwnedRwLockReadGuard<()>,
}

impl Drop for Use {
    fn drop(&mut self) {
        // Whatever ran may have made or removed one: what was found before is out of date.
        *self.mine.used.lock() = now_ms();
        self.mine.ended.store(false, Ordering::SeqCst);
    }
}

/// Somebody wants to use the builds: a pack at work on them stops.
struct Wanted(Arc<Mine>);

impl Wanted {
    fn new(mine: &Arc<Mine>) -> Self {
        mine.wanted.fetch_add(1, Ordering::SeqCst);
        Self(mine.clone())
    }
}

impl Drop for Wanted {
    fn drop(&mut self) { self.0.wanted.fetch_sub(1, Ordering::SeqCst); }
}

/// `ctx.agent` is about to run `command`: its builds are there when this returns. The error is for the agent.
pub(crate) async fn enter(core: &Arc<Core>, ctx: &AgentCtx, command: &str) -> anyhow::Result<Option<Use>> {
    if core.build_store().is_none() {
        return Ok(None);
    }
    let mine = core.mine(ctx.agent);
    let _wanted = Wanted::new(&mine);
    // What is packed changes only behind the gate: it is asked while this holds it.
    let mut gate = mine.gate.clone().read_owned().await;
    if !mine.packed.lock().is_empty() && !only_looks(command) {
        drop(gate);
        gate = unpack(core, ctx, &mine, None).await?;
    }
    Ok(Some(Use { mine, _gate: gate }))
}

/// A file tool of `ctx.agent` is about to look at `path`: a packed folder it lies in is there when this returns.
pub(crate) async fn reach(core: &Arc<Core>, ctx: &AgentCtx, path: &Path) -> anyhow::Result<()> {
    let mine = core.mine(ctx.agent);
    let Some(folder) = mine.packed.lock().iter().find(|f| path.starts_with(f)).cloned() else { return Ok(()) };
    let _wanted = Wanted::new(&mine);
    unpack(core, ctx, &mine, Some(&folder)).await.map(drop)
}

/// Unpack `only` that folder, or all of the agent's. They stay while the answer lives.
async fn unpack(core: &Arc<Core>, ctx: &AgentCtx, mine: &Mine, only: Option<&Path>) -> anyhow::Result<tokio::sync::OwnedRwLockReadGuard<()>> {
    let alone = mine.gate.clone().write_owned().await;
    let Some(store) = core.build_store() else { return Ok(alone.downgrade()) };
    let mut folders: Vec<PathBuf> = mine.packed.lock().iter().filter(|f| only.is_none_or(|o| o == f.as_path())).cloned().collect();
    folders.sort();
    let some = !folders.is_empty();
    *mine.found.lock() = None;
    for folder in folders {
        let (s, f, cores) = (store.clone(), folder.clone(), core.cfg.mac.cores());
        let started = std::time::Instant::now();
        match tokio::task::spawn_blocking(move || (s.unpack(&f, cores), s.has(&f).unwrap_or(false))).await {
            // It stays packed: the part of the project it belongs to is not laid out.
            Ok((Ok(None), true)) => {}
            Ok((Ok(back), _)) => {
                if let Some(b) = back {
                    tracing::info!("unpacked {} for {}: {} files, {} MB in {} ms", folder.display(), ctx.name, b.files, b.len / 1_000_000, started.elapsed().as_millis());
                }
                mine.packed.lock().remove(&folder);
            }
            Ok((Err(Error::NoSpace { needs, free }), _)) => anyhow::bail!(
                "the build in {} is compressed to save space, and restoring it needs {:.1} GB while {:.1} GB are free on this disk. Nothing was run. Tell the owner: they make room, or delete this build with `mlc storage builds delete {}`, and it is built again",
                folder.display(),
                gb(needs),
                gb(free),
                ctx.agent
            ),
            Ok((Err(e), _)) => {
                tracing::warn!("unpack {}: {e}", folder.display());
                // Whatever is wrong with it, a build can be made again.
                let (s, f) = (store.clone(), folder.clone());
                let _ = blocking(move || s.drop_pack(&f).map_err(|e| RpcError::internal(e.to_string()))).await;
                mine.packed.lock().remove(&folder);
                let line = format!("The compressed build in {} could not be restored, so it is built again. No work is lost.", folder.file_name().unwrap_or_default().to_string_lossy());
                core.publish(Event::MessageCreated(text_message(ctx.category, ctx.room, Author::System, &line)));
            }
            Err(e) => anyhow::bail!("restoring {} failed: {e}", folder.display()),
        }
    }
    if some {
        // Nobody waits for the rest: the files reach the disk, and the pieces go.
        tokio::task::spawn_blocking(move || store.settle().unwrap_or_else(|e| tracing::warn!("build store: {e}")));
    }
    Ok(alone.downgrade())
}

fn gb(bytes: u64) -> f64 { bytes as f64 / 1e9 }

/// Does `command` only look at files or print something, so that it needs no build? A command that would show what is in a
/// packed folder, or that it is missing, does need it.
fn only_looks(command: &str) -> bool {
    const LOOKS: &[&str] = &[
        "ls", "cat", "head", "tail", "wc", "nl", "file", "stat", "echo", "printf", "pwd", "date", "true", "false", "test", "[", "cd", "sort", "uniq", "cut", "tr", "sleep", "basename", "dirname", "realpath", "which", "type",
        "whoami", "uname", "jq", "diff", "cmp", "rg", "grep", "egrep", "fgrep", "sed", "column",
    ];
    // By name, or through the variable that says where cargo builds.
    if ["CARGO_TARGET_DIR", "*", "env"].iter().any(|w| command.contains(w)) || kinds::shipped().iter().any(|k| command.contains(&k.folder)) {
        return false;
    }
    let parsed = mlc_policy::parse::parse_full(command);
    !parsed.syntax_error
        && parsed.commands.iter().all(|c| {
        let recursive = || c.args().iter().any(|a| a == "--recursive" || (a.starts_with('-') && !a.starts_with("--") && a.contains(['r', 'R'])));
        // `rg` leaves out what the project ignores, unless told otherwise.
        let everything = || c.args().iter().any(|a| a.starts_with("--no-ignore") || a.starts_with("-u"));
        c.opaque.is_none() && c.redirects.iter().all(|r| !r.dynamic) && LOOKS.contains(&c.name()) && !(recursive() && c.name() != "sort") && !(c.name() == "rg" && everything())
    })
}

// ───────────────────────────────── rest ─────────────────────────────────

/// Does the agent work, or may it go on any moment?
fn at_work(core: &Core, agent: AgentId) -> bool {
    core.agent_rt(agent).is_some_and(|rt| rt.handle.is_alive() && (rt.handle.has_pending_input() || rt.handle.info().state.lifecycle() == Lifecycle::Busy))
        || crate::workflow::keeps_build(core, agent)
        || crate::build_slots::waits(core, agent)
}

/// The agent's task is over, or it went offline: the next [`pass`] does what the owner's settings say about its builds.
pub(crate) async fn rest(core: &Arc<Core>, ctx: &AgentCtx) {
    let worker = core.agent_info(ctx.agent).is_ok_and(|i| i.meta.workflow.is_some());
    // A worker of a workflow never builds again: its work is merged, and built where it went. And builds nobody packs
    // would fill the disk.
    if worker || core.build_store().is_none() {
        delete_cargo(core, ctx).await;
        return;
    }
    core.mine(ctx.agent).ended.store(true, Ordering::SeqCst);
    core.builds.look_again();
}

/// The agent goes for good: its builds, packed or not, and their results. (Its working copy is the caller's.)
pub(crate) async fn forget(core: &Arc<Core>, ctx: &AgentCtx) {
    delete_cargo(core, ctx).await;
    let mine = core.mine(ctx.agent);
    let _alone = mine.gate.clone().write_owned().await;
    let folders: Vec<PathBuf> = mine.packed.lock().drain().collect();
    if let Some(store) = core.build_store() {
        let _ = blocking(move || {
            for f in folders {
                store.drop_pack(&f).unwrap_or_else(|e| {
                    tracing::warn!("build store: {e}");
                    false
                });
            }
            Ok(())
        })
        .await;
    }
    core.builds.agents.lock().remove(&ctx.agent);
    core.builds.look_again();
}

/// A project was deleted with everything in its folder: nobody unpacks its builds any more.
pub(crate) fn forget_project(core: &Core, project: CategoryId) {
    let Some(store) = core.build_store() else { return };
    let gone: Vec<_> = store.packs().unwrap_or_default().into_iter().filter(|p| p.project == project.to_string()).collect();
    for p in gone {
        if let Err(e) = store.drop_pack(&p.folder) {
            tracing::warn!("build store: {e}");
        }
        if let Ok(agent) = p.owner.parse() {
            core.builds.agents.lock().remove(&agent);
        }
    }
    core.builds.look_again();
}

/// The cargo target dir of the agent goes with all that is in it.
async fn delete_cargo(core: &Arc<Core>, ctx: &AgentCtx) {
    let mine = core.mine(ctx.agent);
    let _alone = mine.gate.clone().write_owned().await;
    let target = core.cfg.target_dir(ctx.category, ctx.agent);
    mine.packed.lock().remove(&target);
    *mine.found.lock() = None;
    let store = core.build_store();
    let _ = blocking(move || {
        if let Some(Err(e)) = store.map(|s| s.drop_pack(&target)) {
            tracing::warn!("build store: {e}");
        }
        match std::fs::remove_dir_all(&target) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => tracing::warn!("release {}: {e}", target.display()),
            _ => {}
        }
        Ok(())
    })
    .await;
}

/// The build folders of an agent that are there (not the packed ones).
async fn builds_of(core: &Arc<Core>, info: &AgentInfo) -> RpcResult<Vec<Found>> {
    let (mine, used) = (core.mine(info.id), last_used(core, info));
    if let Some((at, f)) = mine.found.lock().clone()
        && at == used
    {
        return Ok(f);
    }
    let (target, workdir, cat, branch) = (core.cfg.target_dir(info.category, info.id), info.workdir.clone(), core.cat_rt(info.category), info.branch.clone());
    let found = blocking(move || {
        let mut out: Vec<(PathBuf, Kind)> = Vec::new();
        if let Some(rust) = kinds::shipped().iter().find(|k| k.language == RUST)
            && std::fs::read_dir(&target).is_ok_and(|d| d.flatten().next().is_some())
        {
            out.push((target, rust.clone()));
        }
        if workdir.is_dir() {
            // What the branch has below a folder, whatever the ignore files say. Without an answer nothing is a build.
            let tracked = cat.ok().and_then(|c| c.repo.head(&branch).and_then(|h| c.repo.list_files(&h)).ok());
            if let Some(tracked) = tracked {
                let kept = |rel: &str| {
                    let below = format!("{rel}/");
                    tracked.iter().any(|t| t.starts_with(&below)) || mlc_vcs::records_from(&workdir, rel)
                };
                out.extend(kinds::find(&workdir, kinds::shipped(), &kept).into_iter().map(|(p, k)| (p, k.clone())));
            }
        }
        Ok(out
            .into_iter()
            .map(|(path, kind)| {
                let (own, all) = mlc_buildstore::sizes(&path);
                Found { path, kind, own, all }
            })
            .collect::<Vec<_>>())
    })
    .await?;
    if !at_work(core, info.id) {
        *mine.found.lock() = Some((used, found.clone()));
    }
    Ok(found)
}

/// When the agent last used its builds, as far as anybody saw.
fn last_used(core: &Core, info: &AgentInfo) -> Millis { core.activity.last_active(info).max(*core.mine(info.id).used.lock()) }

// ───────────────────────────────── the pass ─────────────────────────────────

/// Do what is due. `now_for`: pack the builds of these agents without waiting for their time (`Some(None)`: of all). What
/// was asked for and stayed as it is, in a sentence each.
async fn pass(core: &Arc<Core>, now_for: Option<Option<AgentId>>) -> RpcResult<Vec<String>> {
    let mut kept = Vec::new();
    let Some(store) = core.build_store() else { return Ok(kept) };
    let _one = core.builds.passing.lock().await;
    let settings = core.build_settings();
    let agents = core.list_agents(None)?;
    let tight = core.cfg.mac.disk_free(&core.cfg.data_dir).is_some_and(|f| f < TIGHT);
    let mut due: Vec<(Millis, AgentInfo, Found, BuildPolicy)> = Vec::new();
    for info in &agents {
        if core.is_shutting_down() {
            return Ok(kept);
        }
        let asked = now_for.is_some_and(|a| a.is_none_or(|a| a == info.id));
        if at_work(core, info.id) {
            if asked {
                kept.push(format!("{} is at work: its builds are compressed when it rests.", info.spec.name));
            }
            continue;
        }
        let used = last_used(core, info);
        let idle_min = now_ms().saturating_sub(used) / 60_000;
        // "When its agent stops": its task is over, or it is off.
        let over = core.agent_rt(info.id).is_none() || core.mine(info.id).ended.load(Ordering::SeqCst);
        let smallest = |k: &Kind| settings.policy(info.category, &k.language).level == BuildLevel::Smallest;
        let now = Some((used, settings.clone()));
        let mine = core.mine(info.id);
        if over && now_for.is_none() && kinds::shipped().iter().any(smallest) && *mine.emptied.lock() != now {
            match delete_builds(core, info, &|_, k| smallest(k)).await {
                Ok(n) => {
                    *mine.emptied.lock() = now;
                    if n > 0 {
                        tracing::info!("deleted the builds of {}, whose task is over: {} MB", info.spec.name, n / 1_000_000);
                    }
                }
                Err(e) => tracing::debug!("builds of {}: {}", info.spec.name, e.message),
            }
        }
        for f in builds_of(core, info).await.unwrap_or_default() {
            let p = settings.policy(info.category, &f.kind.language);
            let after = p.compress_after_min.map(|m| if tight { 0 } else { u64::from(m) });
            if !asked && after.is_none_or(|m| idle_min < m) {
                continue;
            }
            if f.own >= WORTH && f.own >= f.all / OWN_SHARE {
                due.push((used, info.clone(), f, p));
            } else if asked {
                kept.push(format!("The {} build of {} stays as it is: compressing it would free almost nothing.", f.kind.language, info.spec.name));
            }
        }
    }
    due.sort_by(|a, b| (a.0, &a.2.path).cmp(&(b.0, &b.2.path)));
    for (used, info, f, p) in due {
        if core.is_shutting_down() {
            return Ok(kept);
        }
        *core.builds.doing.lock() = Some(format!("compresses the {} build of {}", f.kind.language, info.spec.name));
        if let Err(e) = pack(core, &store, &info, &f, &p, used).await {
            tracing::debug!("pack {}: {e}", f.path.display());
            if now_for.is_some() {
                let why = match e {
                    Error::Stopped => "its agent or a program is using it".to_string(),
                    e => e.to_string(),
                };
                kept.push(format!("The {} build of {} was not compressed: {why}.", f.kind.language, info.spec.name));
            }
        }
        *core.builds.doing.lock() = None;
    }
    delete_old(core, &store, &settings, &agents).await;
    let s = store.clone();
    let weak = Arc::downgrade(core);
    let tidied = tokio::task::spawn_blocking(move || s.tidy(&|_| weak.upgrade().is_some_and(|c| !c.is_shutting_down()))).await;
    match tidied {
        Ok(Ok(0)) | Ok(Err(Error::Stopped)) | Err(_) => {}
        Ok(Ok(won)) => tracing::info!("build store: {} MB won back", won / 1_000_000),
        Ok(Err(e)) => tracing::warn!("build store: {e}"),
    }
    Ok(kept)
}

/// Pack one build, unless its agent wants it meanwhile.
async fn pack(core: &Arc<Core>, store: &Arc<Store>, info: &AgentInfo, f: &Found, p: &BuildPolicy, used: Millis) -> Result<(), Error> {
    let mine = core.mine(info.id);
    let stopped = Arc::new(AtomicBool::new(false));
    let (s, m, c, path, kind) = (store.clone(), mine.clone(), core.clone(), f.path.clone(), f.kind.clone());
    let (owner, project, agent, workdir) = (info.id.to_string(), info.category.to_string(), info.id, info.workdir.clone());
    let (level, small, threads) = (i32::from(p.compression), p.level >= BuildLevel::Small, (core.cfg.mac.cores() / 2).max(1));
    let work = move || {
        // Reading needs no gate: whoever wants the build stops this, and what changed meanwhile is not taken.
        let go = |_: Step| m.wanted.load(Ordering::SeqCst) == 0 && !c.is_shutting_down() && !stopped.load(Ordering::SeqCst);
        let quiet = || !at_work(&c, agent) && mlc_buildstore::in_use(&[&workdir, &path]).is_none();
        if !quiet() {
            return Err(Error::Stopped);
        }
        let none = Vec::new();
        let job = Job {
            folder: &path,
            owner: &owner,
            project: &project,
            language: &kind.language,
            level,
            leave_out: if small { &kind.speed } else { &none },
            threads,
            used_ms: used,
        };
        let packed = s.pack(&job, &go)?;
        let Ok(_alone) = m.gate.clone().try_write_owned() else {
            s.drop_pack(&path)?;
            return Err(Error::Stopped);
        };
        if !go(Step::Working) || !quiet() {
            s.drop_pack(&path)?;
            return Err(Error::Stopped);
        }
        s.swap(&packed, &|_| true)?;
        m.packed.lock().insert(path.clone());
        *m.found.lock() = None;
        tracing::info!("packed {}: {} MB on the disk, {} MB more in the store", path.display(), packed.freed / 1_000_000, packed.added / 1_000_000);
        Ok(())
    };
    tokio::task::spawn_blocking(work).await.map_err(|e| Error::Refused(e.to_string()))?
}

/// What the owner's days and limit say has to go: the builds unused the longest first.
async fn delete_old(core: &Arc<Core>, store: &Arc<Store>, settings: &BuildStoreSettings, agents: &[AgentInfo]) {
    let ages = settings.languages.values().chain(settings.projects.values()).chain([&settings.all]).any(|r| r.delete_after_days.is_some());
    if !ages && settings.limit_gb.is_none() {
        return;
    }
    let mut left: Vec<(Millis, &AgentInfo, PathBuf, Kind)> = Vec::new();
    for info in agents.iter().filter(|i| !at_work(core, i.id)) {
        for (path, kind) in all_of(core, store, info).await {
            left.push((last_used(core, info), info, path, kind));
        }
    }
    left.retain(|(_, _, _, k)| k.again.is_some());
    left.sort_by(|a, b| (a.0, &a.2).cmp(&(b.0, &b.2)));
    let limit = settings.limit_gb.map(|g| u64::from(g) * 1_000_000_000);
    // What is not packed, per agent: those at work count, and stay.
    let mut beside: HashMap<AgentId, u64> = HashMap::new();
    if limit.is_some() {
        for info in agents {
            beside.insert(info.id, own_of(core, info).await);
        }
    }
    for (used, info, path, kind) in left {
        let days = settings.policy(info.category, &kind.language).delete_after_days;
        let old = days.is_some_and(|d| now_ms().saturating_sub(used) >= u64::from(d) * 86_400_000);
        let over = match limit {
            Some(l) if !old => {
                let (s, c, beside) = (store.clone(), core.clone(), beside.values().sum());
                match blocking(move || s.over(l, beside, &|_| !c.is_shutting_down()).map_err(|e| RpcError::internal(e.to_string()))).await {
                    Ok(over) => over,
                    // Without an answer nothing is deleted.
                    Err(e) => return tracing::warn!("the limit for builds: {}", e.message),
                }
            }
            _ => false,
        };
        if old || over {
            match delete_builds(core, info, &|p, _| p == path).await {
                Ok(freed) if freed > 0 => tracing::info!("deleted the {} build of {}: {} MB", kind.language, info.spec.name, freed / 1_000_000),
                Ok(_) => {}
                Err(e) => tracing::warn!("delete {}: {}", path.display(), e.message),
            }
            if limit.is_some() {
                beside.insert(info.id, own_of(core, info).await);
            }
        }
    }
}

/// What the builds of an agent take that are not packed.
async fn own_of(core: &Arc<Core>, info: &AgentInfo) -> u64 { builds_of(core, info).await.unwrap_or_default().iter().map(|f| f.own).sum() }

/// Every build of an agent, there or packed.
async fn all_of(core: &Arc<Core>, store: &Arc<Store>, info: &AgentInfo) -> Vec<(PathBuf, Kind)> {
    let mut out: Vec<(PathBuf, Kind)> = builds_of(core, info).await.unwrap_or_default().into_iter().map(|f| (f.path, f.kind)).collect();
    let owner = info.id.to_string();
    for p in store.packs().unwrap_or_default().into_iter().filter(|p| p.owner == owner) {
        if let Some(k) = kind_of(&p.folder, &p.language) {
            out.push((p.folder, k.clone()));
        }
    }
    out
}

/// The kind of a packed folder. The cargo target dir has the name of its agent.
fn kind_of(folder: &Path, language: &str) -> Option<&'static Kind> {
    let of = || kinds::shipped().iter().filter(|k| k.language == language);
    of().find(|k| folder.file_name().is_some_and(|n| n == k.folder.as_str())).or_else(|| of().next())
}

/// Delete the builds of an agent at rest that can be made again; their finished results stay. The bytes that freed.
async fn delete_builds(core: &Arc<Core>, info: &AgentInfo, which: &(dyn Fn(&Path, &Kind) -> bool + Sync)) -> RpcResult<u64> {
    let Some(store) = core.build_store() else { return Err(RpcError::new(ErrorCode::Unavailable, "the build store could not be opened (see mlcd.log)")) };
    let mine = core.mine(info.id);
    let folders: Vec<(PathBuf, Kind)> = all_of(core, &store, info).await.into_iter().filter(|(p, k)| k.again.is_some() && which(p, k)).collect();
    if folders.is_empty() {
        return Ok(0);
    }
    let Ok(_alone) = mine.gate.clone().try_write_owned() else {
        return Err(RpcError::new(ErrorCode::Conflict, format!("{} is using its build", info.spec.name)));
    };
    let (m, workdir, cores, name) = (mine.clone(), info.workdir.clone(), core.cfg.mac.cores(), info.spec.name.clone());
    blocking(move || {
        let mut freed = 0;
        for (path, kind) in folders {
            if let Some((pid, used)) = mlc_buildstore::in_use(&[&workdir, &path]) {
                return Err(RpcError::new(ErrorCode::Conflict, format!("a program of {name} (process {pid}) uses {}", used.display())));
            }
            let packed = m.packed.lock().contains(&path);
            let r = if packed { store.delete_packed(&path, &kind, cores) } else { store.delete(&path, &kind, true) };
            match r {
                Ok(n) => freed += n,
                Err(e) => tracing::warn!("delete {}: {e}", path.display()),
            }
            if packed && !store.has(&path).unwrap_or(true) {
                m.packed.lock().remove(&path);
            }
        }
        *m.found.lock() = None;
        Ok(freed)
    })
    .await
}

// ───────────────────────────────── requests ─────────────────────────────────

pub(crate) async fn handle(core: &Arc<Core>, req: BuildsRequest) -> RpcResult<Response> {
    let Some(store) = core.build_store() else {
        return Err(RpcError::new(ErrorCode::Unavailable, "the build store could not be opened (see mlcd.log)"));
    };
    let mut kept = Vec::new();
    match req {
        BuildsRequest::Status => {}
        BuildsRequest::Estimate => estimate(core, &store).await?,
        BuildsRequest::Compress { agent } => {
            if let Some(a) = agent {
                let info = core.agent_info(a)?;
                if at_work(core, a) {
                    return Err(RpcError::new(ErrorCode::Conflict, format!("{} is at work: its build is compressed when it rests", info.spec.name)));
                }
            }
            kept = pass(core, Some(agent)).await?;
        }
        BuildsRequest::Restore { agent } => {
            let info = core.agent_info(agent)?;
            let mine = core.mine(agent);
            let _wanted = Wanted::new(&mine);
            let _there = unpack(core, &AgentCtx::from_info(&info), &mine, None).await.map_err(|e| RpcError::internal(format!("{e:#}")))?;
            // It counts as used: the next pass would pack it again.
            *mine.used.lock() = now_ms();
        }
        BuildsRequest::Delete { agents } => {
            let infos: Vec<AgentInfo> = agents.into_iter().map(|a| core.agent_info(a)).collect::<RpcResult<_>>()?;
            if let Some(i) = infos.iter().find(|i| at_work(core, i.id)) {
                return Err(RpcError::new(ErrorCode::Conflict, format!("{} is at work: nothing was deleted", i.spec.name)));
            }
            for i in &infos {
                delete_builds(core, i, &|_, _| true).await?;
            }
        }
    }
    status(core, &store).await.map(|st| Response::Builds(BuildsStatus { kept, ..st }))
}

async fn status(core: &Arc<Core>, store: &Arc<Store>) -> RpcResult<BuildsStatus> {
    let agents = core.list_agents(None)?;
    let packs = store.packs().map_err(|e| RpcError::internal(e.to_string()))?;
    let mut builds = Vec::new();
    for info in &agents {
        let entry = |language: &str, path: PathBuf, state, bytes| AgentBuild {
            agent: info.id,
            agent_name: info.spec.name.clone(),
            project: info.category,
            language: language.to_string(),
            path,
            state,
            bytes,
            last_used_ms: last_used(core, info),
        };
        builds.extend(builds_of(core, info).await?.into_iter().map(|f| entry(&f.kind.language, f.path, BuildState::Plain, f.own)));
        let owner = info.id.to_string();
        builds.extend(packs.iter().filter(|p| p.owner == owner).map(|p| entry(&p.language, p.folder.clone(), BuildState::Compressed, p.freed)));
    }
    let t = store.totals().map_err(|e| RpcError::internal(e.to_string()))?;
    let mut languages: Vec<String> = kinds::shipped().iter().map(|k| k.language.clone()).collect();
    languages.dedup();
    Ok(BuildsStatus {
        settings: core.build_settings(),
        builds,
        compressed_from: t.freed,
        // An index of nothing is no space builds take.
        compressed_to: if t.packs == 0 { 0 } else { t.disk },
        estimate: core.builds.estimate.lock().clone(),
        doing: core.builds.doing.lock().clone(),
        kept: Vec::new(),
        languages,
    })
}

/// See [`BuildEstimate`]. What is packed counts with what it really takes.
async fn estimate(core: &Arc<Core>, store: &Arc<Store>) -> RpcResult<()> {
    let mut found = Vec::new();
    for info in core.list_agents(None)? {
        found.extend(builds_of(core, &info).await?);
    }
    let (s, threads) = (store.clone(), (core.cfg.mac.cores() / 2).max(1));
    let e = blocking(move || {
        let internal = |e: Error| RpcError::internal(e.to_string());
        let folders: Vec<mlc_buildstore::Folder> = found.iter().map(|f| mlc_buildstore::Folder { path: &f.path, speed: &f.kind.speed }).collect();
        // The compression of the two levels that pack.
        let level = |l: BuildLevel| i32::from(l.defaults().compression);
        let sample = mlc_buildstore::estimate(&folders, SAMPLE, (level(BuildLevel::Balanced), level(BuildLevel::Small)), threads).map_err(internal)?;
        let own: u64 = found.iter().map(|f| f.own).sum();
        let share = |n: u64| if sample.len == 0 { 0 } else { (own as f64 * (n as f64 / sample.len as f64)) as u64 };
        let t = s.totals().map_err(internal)?;
        let packed_now = if t.packs == 0 { 0 } else { t.disk };
        let mut results: u64 = found.iter().map(|f| f.kind.results_in(&f.path).1).sum();
        for p in s.packs().map_err(internal)? {
            results += kind_of(&p.folder, &p.language).map_or(Ok(0), |k| s.results_in_pack(&p.folder, k)).map_err(internal)?;
        }
        Ok(BuildEstimate { at_ms: now_ms(), bytes: [own + t.freed, share(sample.fast) + packed_now, share(sample.small) + packed_now, results], sampled: sample.read })
    })
    .await?;
    *core.builds.estimate.lock() = Some(e);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_only_looks_at_files_needs_no_build() {
        for c in ["ls -la src", "cat README.md | head -20", "echo hello", "grep -n 'fn main' src/main.rs", "rg TODO", "sed -n 1,20p a.rs && wc -l a.rs", "cd web; pwd"] {
            assert!(only_looks(c), "{c}");
        }
        for c in [
            "cargo test",
            "ls target/debug",
            "ls node_modules",
            "ls \"$CARGO_TARGET_DIR\"",
            "grep -rn foo .",
            "rg --no-ignore foo",
            "find . -name '*.rlib'",
            "./run.sh",
            "python3 tool.py",
            "npm test",
            "du -sh .",
            "ls */",
            "cat $(find . -name x)",
            "echo x | sh",
        ] {
            assert!(!only_looks(c), "{c}");
        }
    }

    #[test]
    fn a_packed_folder_finds_its_kind_again() {
        assert_eq!(kind_of(Path::new("/x/work/a/web/node_modules"), "node").unwrap().folder, "node_modules");
        assert_eq!(kind_of(Path::new("/x/work/a/venv"), "python").unwrap().folder, "venv");
        assert_eq!(kind_of(Path::new("/x/target/01ABC"), "rust").unwrap().folder, "target");
        assert_eq!(kind_of(Path::new("/x"), "klingon"), None);
    }
}
