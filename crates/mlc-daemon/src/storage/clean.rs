//! Cleaning: only what can be made again or is in the version history, only after a list was shown and agreed to (or the
//! owner turned on the setting), and every item checked again when its turn comes. Something that goes is first moved to
//! `<data>/.removing`: from then on nobody finds it where it was, and what turns out to be needed is moved back.

use super::disk::{Folder, Manners, What, behave};
use super::index::{Index, Stop, join};
use super::kind::Spot;
use super::sum::{Counted, SHELF, Sum, Tool, freed};
use super::{GB, Names};
use crate::core::{Core, RpcResult, blocking, vcs_err};
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use mlc_vcs::PutAway;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Where things are on their way out.
const LEAVING: &str = ".removing";
/// A list is good for this long.
const GOOD_MS: Millis = 3_600_000;
/// Smaller things are not worth a line.
const LINE: u64 = 1 << 20;
/// How often it is looked whether there is too little space.
const TICK: Duration = Duration::from_secs(3600);
/// Names of files shown in a reason.
const NAMED: usize = 3;

#[derive(Default)]
pub(crate) struct State {
    plans: Mutex<Vec<CleanPlan>>,
    /// One cleaning at a time.
    one: tokio::sync::Mutex<()>,
}

/// Releases that are neither running nor the way back, and not among the newest.
pub(super) fn old_releases(data: &Path) -> Vec<String> {
    mlc_release::layout::Releases::new(data).old(mlc_release::layout::KEEP_RELEASES).unwrap_or_default().iter().map(ToString::to_string).collect()
}

impl Core {
    /// Why nothing of this agent may be touched now. `None`: it does nothing.
    pub(super) fn at_work(&self, info: &AgentInfo) -> Option<&'static str> {
        let rt = self.agent_rt(info.id).filter(|rt| rt.handle.is_alive());
        if self.effective_state(info).lifecycle() == Lifecycle::Busy || rt.is_some_and(|rt| rt.handle.has_pending_input()) {
            return Some("The agent is working.");
        }
        crate::workflow::room::works(self, info).then_some("The agent works for a workflow that goes on.")
    }
}

// ───────────────────────────────── the list ─────────────────────────────────

/// What would go. Nothing does.
pub(super) async fn plan(core: &Arc<Core>, what: Vec<CleanWhat>, agents: Vec<AgentId>, manners: Manners) -> RpcResult<CleanPlan> {
    let (c, asked) = (core.clone(), (what.clone(), agents.clone()));
    let (counted, old, together) = core
        .storage_look(manners, move |index, counted| {
            let old = old_releases(&c.cfg.data_dir);
            let paths = away_whole(&c, counted, &old, &asked.0, &asked.1);
            let dirs: Vec<u32> = paths.iter().map(|p| index.find(p)).filter(|(_, known)| *known).map(|(d, _)| d).collect();
            (counted.clone(), old, freed(index, &dirs).bytes)
        })
        .await?;
    let all = |a: AgentId| agents.is_empty() || agents.contains(&a);
    let names = core.storage_names();
    let mut plan = CleanPlan { id: AgentId::new().to_string(), made_ms: now_ms(), bytes: together, items: Vec::new(), kept: Vec::new() };
    let data = &core.cfg.data_dir;
    let line = |what: CleanWhat, owner: String, path: &str, name: &str, sum: Sum, again: &str| CleanItem {
        id: 0,
        what,
        category: None,
        agent: None,
        owner,
        path: data.join(path),
        name: name.into(),
        bytes: sum.bytes,
        files: sum.files,
        again: again.into(),
        last_active_ms: None,
    };
    for w in what.iter().collect::<std::collections::BTreeSet<_>>() {
        match w {
            CleanWhat::Builds => {
                for t in counted.tools.iter().filter(|t| all(t.agent)) {
                    let info = names.agents.get(&t.agent);
                    let kept = match t.again {
                        None => Some("The project ignores it like a build, but a result may be in it that is nowhere else."),
                        Some(_) => info.and_then(|i| core.at_work(i)),
                    };
                    if let Some(reason) = kept {
                        plan.kept.push(KeptItem { owner: names.owner(t.agent, t.category), agent: Some(t.agent), path: data.join(&t.path), bytes: t.sum.bytes, reason: reason.into() });
                        continue;
                    }
                    let mut i = line(*w, names.owner(t.agent, t.category), &t.path, &t.name, t.sum, t.again.map_or("", |a| a.sentence()));
                    (i.category, i.agent, i.last_active_ms) = (Some(t.category), Some(t.agent), info.map(|i| core.activity.last_active(i)));
                    plan.items.push(i);
                }
            }
            CleanWhat::Caches if agents.is_empty() => {
                for (path, sum) in &counted.caches {
                    if path == SHELF {
                        plan.bytes += sum.bytes;
                        plan.items.push(line(*w, "Malachite".into(), path, "Copies that no agent uses", *sum, "They are written again from the version history."));
                    } else {
                        let name = path.rsplit('/').next().unwrap_or(path);
                        plan.items.push(line(*w, "Malachite".into(), path, &format!("Cache of {name}"), *sum, "It fills again by itself."));
                    }
                }
            }
            CleanWhat::Releases if agents.is_empty() => {
                for (path, sum) in &counted.releases {
                    let Some(r) = path.strip_prefix("releases/").filter(|r| old.iter().any(|o| o == r)) else { continue };
                    plan.items.push(line(*w, "Malachite".into(), path, &format!("Version {r}"), *sum, "It can be downloaded again."));
                }
            }
            CleanWhat::WorkingCopies => {
                for (category, agent, sum) in counted.copies.iter().filter(|(_, a, s)| all(*a) && s.bytes >= LINE) {
                    let Some(info) = names.agents.get(agent).filter(|i| core.effective_state(i).lifecycle() == Lifecycle::Offline) else { continue };
                    let owner = names.owner(*agent, *category);
                    let path = format!("categories/{category}/work/{agent}");
                    match saved(core, info).await {
                        Ok(None) => {
                            let mut i = line(*w, owner, &path, "Its files", *sum, "They are laid out again from the version history when the agent comes back.");
                            (i.category, i.agent, i.last_active_ms) = (Some(*category), Some(*agent), Some(core.activity.last_active(info)));
                            plan.bytes += i.bytes;
                            plan.items.push(i);
                        }
                        Ok(Some(reason)) => plan.kept.push(KeptItem { owner, agent: Some(*agent), path: data.join(path), bytes: sum.bytes, reason }),
                        Err(e) => plan.kept.push(KeptItem { owner, agent: Some(*agent), path: data.join(path), bytes: sum.bytes, reason: e.message }),
                    }
                }
            }
            _ => {}
        }
    }
    // Scratch files are what people look for when the disk is full: say why they are not on the list.
    if what.contains(&CleanWhat::Builds) || what.contains(&CleanWhat::WorkingCopies) {
        for (category, agent, path, sum) in counted.scratch.iter().filter(|s| all(s.1)) {
            if !plan.kept.iter().any(|k| k.agent == Some(*agent) && data.join(path).starts_with(&k.path)) {
                let reason = "Scratch files are saved nowhere else.".into();
                plan.kept.push(KeptItem { owner: names.owner(*agent, *category), agent: Some(*agent), path: data.join(path), bytes: sum.bytes, reason });
            }
        }
    }
    // A working copy goes with the builds in it.
    let copies: Vec<PathBuf> = plan.items.iter().filter(|i| i.what == CleanWhat::WorkingCopies).map(|i| i.path.clone()).collect();
    plan.items.retain(|i| {
        let inside = i.what == CleanWhat::Builds && copies.iter().any(|c| i.path.starts_with(c));
        if inside {
            plan.bytes = plan.bytes.saturating_sub(i.bytes);
        }
        !inside
    });
    plan.items.retain(|i| i.bytes >= LINE);
    plan.kept.retain(|k| k.bytes >= LINE);
    plan.items.sort_by_key(|i| std::cmp::Reverse(i.bytes));
    plan.kept.sort_by_key(|i| std::cmp::Reverse(i.bytes));
    for (n, i) in plan.items.iter_mut().enumerate() {
        i.id = n as u32 + 1;
    }
    plan.bytes = if plan.items.is_empty() { 0 } else { plan.bytes.max(plan.items.iter().map(|i| i.bytes).sum()) };
    let mut plans = core.storage.clean.plans.lock();
    plans.retain(|p| now_ms().saturating_sub(p.made_ms) < GOOD_MS);
    plans.push(plan.clone());
    Ok(plan)
}

/// The folders on the list that go as they are: together they may free more than one by one.
fn away_whole(core: &Core, counted: &Counted, old: &[String], what: &[CleanWhat], agents: &[AgentId]) -> Vec<String> {
    let names = core.storage_names();
    let goes = |t: &&Tool| {
        t.again.is_some() && (agents.is_empty() || agents.contains(&t.agent)) && names.agents.get(&t.agent).is_none_or(|i| core.at_work(i).is_none())
    };
    let mut out = Vec::new();
    if what.contains(&CleanWhat::Builds) {
        out.extend(counted.tools.iter().filter(goes).map(|t| t.path.clone()));
    }
    if what.contains(&CleanWhat::Caches) && agents.is_empty() {
        out.extend(counted.caches.iter().map(|(p, _)| p.clone()).filter(|p| p != SHELF));
    }
    if what.contains(&CleanWhat::Releases) && agents.is_empty() {
        out.extend(counted.releases.iter().map(|(p, _)| p.clone()).filter(|p| old.iter().any(|o| p.strip_prefix("releases/") == Some(o))));
    }
    out
}

impl Names {
    fn owner(&self, a: AgentId, c: CategoryId) -> String { format!("{} in {}", self.agent(a), self.project(Some(c))) }
}

/// Is every file of the stopped agent in the version history, or can be made again? `Some`: why not.
async fn saved(core: &Arc<Core>, info: &AgentInfo) -> RpcResult<Option<String>> {
    let _still = core.lifecycle.lock().await;
    if core.agent_rt(info.id).is_some() {
        return Ok(Some("The agent is on.".into()));
    }
    let ctx = AgentCtx::from_info(info);
    let ws = core.workspace_for(&ctx).await?;
    let r = async {
        let changed = ws.status().await.map_err(vcs_err)?;
        if !changed.is_empty() {
            return Ok(Some(uncommitted(changed.into_iter().map(|c| c.path).collect())));
        }
        let head = ws.head().await.map_err(vcs_err)?;
        let repo = core.cat_rt(info.category)?.repo.clone();
        let dir = info.workdir.clone();
        blocking(move || {
            let files: HashSet<String> = repo.list_files(&head).map_err(vcs_err)?.into_iter().collect();
            let left = unsaved(&dir, &|p| files.contains(p));
            Ok((!left.is_empty()).then(|| only_here(left)))
        })
        .await
    }
    .await;
    let _ = ws.close().await;
    r
}

fn names_of(mut files: Vec<String>) -> String {
    let more = files.len().saturating_sub(NAMED);
    files.truncate(NAMED);
    let names = files.join(", ");
    if more > 0 { format!("{names} and {more} more") } else { names }
}

fn uncommitted(files: Vec<String>) -> String { format!("Not committed: {}.", names_of(files)) }

fn only_here(files: Vec<String>) -> String { format!("Saved nowhere else: {}.", names_of(files)) }

/// Files of a working copy that are neither in the version history nor in a folder that can be made again. What cannot be
/// read counts as unsaved. What `run_code` keeps for itself is emptied with every task anyway.
fn unsaved(copy: &Path, saved: &dyn Fn(&str) -> bool) -> Vec<String> {
    let index = match Index::all(copy, Spot::Copy, &mut |_| true) {
        Ok(i) => i,
        Err(Stop::Failed(e)) => return vec![e],
        Err(Stop::Asked) => return vec![copy.display().to_string()],
    };
    let mut out = Vec::new();
    let mut stack = vec![0u32];
    let mut buf = Vec::new();
    while let Some(d) = stack.pop() {
        let it = &index.dirs[d as usize];
        if it.made.flatten().is_some() {
            continue;
        }
        stack.extend(&it.dirs);
        let path = index.path(d);
        if path == mlc_agent::SCRATCH_CODE_DIR {
            continue;
        }
        match Folder::open(copy).and_then(|f| f.descend(&path)).and_then(|f| f.read(&mut buf)) {
            Ok(entries) => {
                let files = entries.iter().filter(|e| e.what != What::Folder && e.name != ".DS_Store").map(|e| join(&path, &e.name));
                out.extend(files.filter(|f| !saved(f) && f.strip_suffix("/.gitignore") != Some(mlc_agent::SCRATCH_DIR)));
            }
            Err(e) => out.push(format!("{path} ({e})")),
        }
    }
    out.sort();
    out
}

// ───────────────────────────────── carrying it out ─────────────────────────────────

pub(super) async fn carry_out(core: &Arc<Core>, plan: &str, items: &[u32]) -> RpcResult<CleanReport> {
    let plan = {
        let mut plans = core.storage.clean.plans.lock();
        plans.retain(|p| now_ms().saturating_sub(p.made_ms) < GOOD_MS);
        let at = plans.iter().position(|p| p.id == plan).ok_or_else(|| RpcError::new(ErrorCode::Conflict, "this list is used or older than an hour: make a new one"))?;
        if let Some(n) = items.iter().find(|n| !plans[at].items.iter().any(|i| i.id == **n)) {
            return Err(RpcError::bad_request(format!("item {n} is not on the list")));
        }
        plans.remove(at)
    };
    // To the end, also when the client that asked goes away in the middle.
    let (core, items) = (core.clone(), items.to_vec());
    tokio::spawn(async move { run(&core, plan, &items, false).await }).await.map_err(|e| RpcError::internal(format!("task failed: {e}")))
}

async fn run(core: &Arc<Core>, plan: CleanPlan, only: &[u32], by_itself: bool) -> CleanReport {
    let _one = core.storage.clean.one.lock().await;
    let mut report = CleanReport { finished_ms: 0, bytes: 0, removed: 0, kept: Vec::new(), by_itself };
    let (all, chosen): (u64, Vec<CleanItem>) = (plan.bytes, plan.items.into_iter().filter(|i| only.is_empty() || only.contains(&i.id)).collect());
    let whole = only.is_empty();
    for i in chosen {
        let r = if core.is_shutting_down() { Err("Malachite is shutting down.".into()) } else { remove(core, &i).await };
        match r {
            Ok(()) => {
                report.removed += 1;
                report.bytes += i.bytes;
                tracing::info!("storage: removed {} of {} ({} bytes)", i.path.display(), i.owner, i.bytes);
            }
            Err(reason) => report.kept.push(KeptItem { owner: i.owner, agent: i.agent, path: i.path, bytes: i.bytes, reason }),
        }
    }
    if whole && report.kept.is_empty() {
        report.bytes = all;
    }
    report.finished_ms = now_ms();
    core.storage.inner.lock().last_clean = Some(report.clone());
    let c = core.clone();
    tokio::spawn(async move { c.storage_look(Manners::Waited, |_, _| ()).await });
    report
}

/// `Err`: it stays, and why.
async fn remove(core: &Arc<Core>, i: &CleanItem) -> Result<(), String> {
    match i.what {
        CleanWhat::Builds => remove_build(core, i).await,
        CleanWhat::Caches => remove_cache(core, i).await,
        CleanWhat::Releases => {
            let (data, path) = (core.cfg.data_dir.clone(), i.path.clone());
            let id = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
            slowly(move || {
                let r = mlc_release::layout::Releases::new(&data);
                let _lock = r.lock().map_err(|e| e.to_string())?;
                let old = r.old(mlc_release::layout::KEEP_RELEASES).map_err(|e| e.to_string())?;
                let id = old.into_iter().find(|o| o.to_string() == id).ok_or("It is in use now.")?;
                r.remove(&id).map_err(|e| e.to_string())
            })
            .await
        }
        CleanWhat::WorkingCopies => remove_copy(core, i).await,
    }
}

async fn remove_build(core: &Arc<Core>, i: &CleanItem) -> Result<(), String> {
    let (Some(agent), Some(category)) = (i.agent, i.category) else { return Err("It belongs to no agent.".into()) };
    let copy = core.cfg.workdir(category, agent);
    // Asked before and after the move: an agent may start to work at any moment.
    let working = {
        let core = core.clone();
        move || core.agent_info(agent).ok().and_then(|info| core.at_work(&info)).map(String::from)
    };
    if let Some(reason) = working() {
        return Err(reason);
    }
    let history = match (core.agent_info(agent), core.cat_rt(category)) {
        (Ok(info), Ok(cat)) => Some((cat.repo.clone(), info.branch)),
        _ => None,
    };
    let (data, path, room) = (core.cfg.data_dir.clone(), i.path.clone(), core.cfg.target_dir(category, agent));
    slowly(move || {
        if path != room {
            let rel = path.strip_prefix(&copy).ok().and_then(|r| r.to_str()).ok_or("It is not in the agent's folder.")?;
            if !Index::can_be_made(&copy, rel) {
                return Err("It is no longer a folder that can be made again.".into());
            }
            let (repo, branch) = history.ok_or("Its agent is gone, so nobody can tell whether it is saved.")?;
            let files = repo.head(&branch).and_then(|h| repo.list_files(&h)).map_err(|e| vcs_err(e).message)?;
            if files.iter().any(|f| f.strip_prefix(rel).is_some_and(|r| r.starts_with('/'))) {
                return Err("Files in it are part of the project.".into());
            }
        }
        let around = if path == room { &room } else { &copy };
        if programs().iter().any(|p| p.folder.starts_with(around) || p.file.starts_with(&path)) {
            return Err("A program still runs there.".into());
        }
        let gone = move_away(&data, &path).map_err(|e| e.to_string())?;
        if let Some(reason) = working()
            && !path.exists()
            && std::fs::rename(&gone, &path).is_ok()
        {
            return Err(reason);
        }
        erase(&gone).map_err(|e| e.to_string())
    })
    .await
}

async fn remove_cache(core: &Arc<Core>, i: &CleanItem) -> Result<(), String> {
    let (data, path) = (core.cfg.data_dir.clone(), i.path.clone());
    if path == data.join(SHELF) {
        // Any project's history answers for the shelf they all share.
        let Some(cat) = core.cats.read().values().next().cloned() else { return Err("No project is open.".into()) };
        return slowly(move || {
            let mut unused = Vec::new();
            let mut buf = Vec::new();
            let shelf = Folder::open(&path).map_err(|e| e.to_string())?;
            for room in shelf.read(&mut buf).map_err(|e| e.to_string())?.iter().filter(|e| e.what == What::Folder) {
                let Ok(entries) = shelf.open_in(&room.name).and_then(|f| f.read(&mut buf)) else { continue };
                // Nobody has the same blocks: no working copy was made from it, or all of those are gone or changed.
                unused.extend(entries.iter().filter(|e| e.what == What::File && e.links == 1 && e.clone.1 <= 1).map(|e| path.join(&room.name).join(&e.name)));
            }
            cat.repo.drop_cached_files(&unused);
            Ok(())
        })
        .await;
    }
    let busy = {
        let core = core.clone();
        move || core.agents.read().values().any(|rt| rt.handle.info().state.lifecycle() == Lifecycle::Busy)
    };
    if busy() {
        return Err("Agents are working and may use it.".into());
    }
    slowly(move || {
        if programs().iter().any(|p| p.file.starts_with(&path) || p.folder.starts_with(&path)) {
            return Err("A program still runs there.".into());
        }
        let gone = move_away(&data, &path).map_err(|e| e.to_string())?;
        std::fs::create_dir(&path).map_err(|e| e.to_string())?;
        erase(&gone).map_err(|e| e.to_string())
    })
    .await
}

async fn remove_copy(core: &Arc<Core>, i: &CleanItem) -> Result<(), String> {
    let Some(agent) = i.agent else { return Err("It belongs to no agent.".into()) };
    // Nobody turns it on, off or away meanwhile.
    let still = core.lifecycle.lock().await;
    let info = core.agent_info(agent).map_err(|e| e.message)?;
    if core.agent_rt(agent).is_some() || core.effective_state(&info).lifecycle() != Lifecycle::Offline {
        return Err("The agent is on again.".into());
    }
    if crate::workflow::room::works(core, &info) {
        return Err("The agent works for a workflow that goes on.".into());
    }
    let dir = info.workdir.clone();
    let runs = move || Ok(programs().iter().any(|p| p.folder.starts_with(&dir) || p.file.starts_with(&dir)));
    if blocking(runs).await.map_err(|e| e.message)? {
        return Err("A program still runs there.".into());
    }
    let ws = core.workspace_for(&AgentCtx::from_info(&info)).await.map_err(|e| e.message)?;
    let to = way_out(&core.cfg.data_dir).map_err(|e| e.to_string())?;
    let r = ws.put_away(&to, Box::new(|dir, saved| unsaved(dir, saved))).await;
    if !matches!(r, Ok(PutAway::Gone)) {
        let _ = ws.close().await;
    }
    drop(still);
    match r.map_err(|e| vcs_err(e).message)? {
        PutAway::Gone => slowly(move || erase(&to).map_err(|e| e.to_string())).await,
        PutAway::Uncommitted(files) => Err(uncommitted(files)),
        PutAway::Unsaved(files) => Err(only_here(files)),
        PutAway::NotOnBranch => Err("Its last changes are not on its branch.".into()),
    }
}

/// On a thread that lets everybody else go first.
async fn slowly<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let run = move || {
        behave(Manners::Waited);
        let _ = tx.send(f());
    };
    std::thread::Builder::new().name("storage-clean".into()).spawn(run).map_err(|e| e.to_string())?;
    rx.await.unwrap_or_else(|_| Err("Cleaning it stopped.".into()))
}

/// A new name in `.removing`.
fn way_out(data: &Path) -> io::Result<PathBuf> {
    let room = data.join(LEAVING);
    std::fs::create_dir_all(&room)?;
    Ok(room.join(AgentId::new().to_string()))
}

/// Move the folder `path` below `data` out of the way, without following a link anywhere on the way to it.
fn move_away(data: &Path, path: &Path) -> io::Result<PathBuf> {
    let rel = path.strip_prefix(data).ok().and_then(Path::to_str).filter(|r| !r.is_empty() && !r.split('/').any(|n| n == ".."));
    let rel = rel.ok_or_else(|| io::Error::other("it is not in Malachite's folder"))?;
    Folder::open(data)?.descend(rel)?;
    let to = way_out(data)?;
    std::fs::rename(path, &to)?;
    Ok(to)
}

/// Remove a folder, also one whose folders are write-protected (package caches are).
fn erase(dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            use std::os::unix::fs::PermissionsExt;
            let mut stack = vec![dir.to_path_buf()];
            while let Some(d) = stack.pop() {
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))?;
                stack.extend(std::fs::read_dir(&d)?.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()));
            }
            std::fs::remove_dir_all(dir)
        }
        r => r,
    }
}

struct Program {
    folder: PathBuf,
    file: PathBuf,
}

/// The user's programs: the folder each works in, and the file it is.
#[cfg(target_os = "macos")]
fn programs() -> Vec<Program> {
    use std::os::unix::ffi::OsStrExt;
    let text = |b: &[u8]| PathBuf::from(std::ffi::OsStr::from_bytes(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]));
    let mut pids = vec![0i32; 16 * 1024];
    // SAFETY: every buffer is as long as said and lives through its call; `vinfo` is plain data.
    unsafe {
        let n = libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as i32);
        pids.truncate(usize::try_from(n).unwrap_or(0));
        pids.into_iter()
            .map(|pid| {
                let mut file = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
                let n = libc::proc_pidpath(pid, file.as_mut_ptr().cast(), file.len() as u32);
                let mut v: libc::proc_vnodepathinfo = std::mem::zeroed();
                let size = size_of::<libc::proc_vnodepathinfo>() as i32;
                let got = libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut v).cast(), size);
                let path = std::slice::from_raw_parts((&raw const v.pvi_cdir.vip_path).cast::<u8>(), libc::MAXPATHLEN as usize);
                Program { folder: if got == size { text(path) } else { PathBuf::new() }, file: if n > 0 { text(&file) } else { PathBuf::new() } }
            })
            .collect()
    }
}

#[cfg(not(target_os = "macos"))]
fn programs() -> Vec<Program> {
    let link = |p: &Path, n: &str| std::fs::read_link(p.join(n)).unwrap_or_default();
    std::fs::read_dir("/proc").into_iter().flatten().flatten().map(|e| Program { folder: link(&e.path(), "cwd"), file: link(&e.path(), "exe") }).collect()
}

// ───────────────────────────────── by itself ─────────────────────────────────

/// Finish what a crash left half removed, and look every hour whether there is too little space.
pub(super) fn start(core: &Arc<Core>) {
    let left = core.cfg.data_dir.join(LEAVING);
    let weak = Arc::downgrade(core);
    tokio::spawn(async move {
        let _ = slowly(move || if left.exists() { erase(&left).map_err(|e| e.to_string()) } else { Ok(()) }).await;
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tick.tick().await;
            let Some(core) = weak.upgrade() else { return };
            if core.is_shutting_down() {
                return;
            }
            by_itself(&core).await;
        }
    });
}

/// Clean builds of agents that have not worked for a while, if the owner turned that on and the disk is nearly full.
pub(super) async fn by_itself(core: &Arc<Core>) {
    let auto = core.auto_clean();
    if !auto.on || !core.cfg.mac.disk_free(&core.cfg.data_dir).is_some_and(|free| free < u64::from(auto.below_gb) * GB) {
        return;
    }
    let mut plan = match plan(core, vec![CleanWhat::Builds], Vec::new(), Manners::Whenever).await {
        Ok(p) => p,
        Err(e) => return tracing::warn!("storage: no cleaning by itself: {}", e.message),
    };
    core.storage.clean.plans.lock().retain(|p| p.id != plan.id);
    let rest = Millis::from(auto.after_days) * 24 * 3_600_000;
    plan.items.retain(|i| i.last_active_ms.is_none_or(|t| now_ms().saturating_sub(t) >= rest));
    plan.bytes = plan.items.iter().map(|i| i.bytes).sum();
    if !plan.items.is_empty() {
        let r = run(core, plan, &[], true).await;
        tracing::info!("storage: cleaned {} bytes of builds by itself ({} folders)", r.bytes, r.removed);
    }
}
