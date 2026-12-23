//! Disk space (`mlc_protocol::storage`): what Malachite's data folder uses, for what, and what may be cleaned.
//!
//! * **A look** (`index`) reads names and sizes of the whole folder once, on a thread of its own that lets everybody else
//!   go first, and keeps them in `<data>/cache/storage`. The next look reads only the folders in which something changed
//!   (`changes`), also after a restart. There is never more than one. In memory stays only the result.
//! * **Numbers** (`sum`): each block once, at the smallest place that holds everybody who shares it.
//! * **What a file is** (`kind`): pure functions of names. **What is a build**: the language presets, as for the build store
//!   (`crate::builds`), which also deletes it.
//! * **Cleaning** (`clean`): a list first, then item by item, each checked again when its turn comes.

mod changes;
mod clean;
mod disk;
mod index;
mod kind;
mod sum;

use crate::core::{Core, RpcResult};
use disk::Manners;
use index::{Index, SoFar, Stop};
use kind::Spot;
use crate::builds::Known;
use mlc_protocol::storage::settings;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use sum::{Copy, Counted, Kinds, Sum, Tool, total};

/// A result this young is not looked at again just because somebody asks.
const YOUNG_MS: Millis = 30_000;
/// Everything is looked at again after this long, whatever the record of changes says.
const WHOLE_AGAIN_MS: Millis = 7 * 24 * 3_600_000;
/// How often clients hear how far a look is.
const TELL: Duration = Duration::from_millis(500);
/// Not worth a recommendation below this.
const WORTH: u64 = 50 << 20;
/// Files that only a person can decide about are pointed out from this size on.
const MUCH: u64 = 1 << 30;
const GB: u64 = 1_000_000_000;
/// What belongs to no project. There is a project "Malachite" too.
const ITSELF: &str = "Malachite itself";

#[derive(Default)]
pub(crate) struct State {
    inner: Mutex<Inner>,
    /// Held by the look that runs.
    looking: Arc<tokio::sync::Mutex<()>>,
    /// Held while the files of stopped agents are looked through.
    reviewing: tokio::sync::Mutex<()>,
    clean: clean::State,
}

#[derive(Default)]
struct Inner {
    counted: Option<Arc<Counted>>,
    /// The result of the last run of mlcd was looked for.
    loaded: bool,
    now: Option<(StorageCounting, SoFar)>,
    error: Option<String>,
    /// Whether the files of a stopped agent can be put away, as of this state of its files and of its branch.
    reviewed: HashMap<AgentId, (u64, ChangesetId, bool)>,
    last_clean: Option<CleanReport>,
}

/// What is kept between looks.
#[derive(Serialize, Deserialize)]
struct Kept {
    format: u32,
    mark: Option<changes::Mark>,
    whole_ms: Millis,
    /// What was known about builds then ([`says`]).
    says: u64,
    index: Index,
}

/// Changes with the shape of [`Kept`] or [`Counted`], and with what [`kind`] says about the same names.
const FORMAT: u32 = 3;

/// Another number when the presets are others: the shipped ones, the owner's or what was learned.
fn says(known: &Known) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    known.presets.all().iter().for_each(|l| (&l.preset.name, &l.text).hash(&mut h));
    h.finish()
}

fn keep<T: Serialize>(dir: &Path, name: &str, value: &T) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.new"));
    let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
    rmp_serde::encode::write(&mut out, value).map_err(std::io::Error::other)?;
    out.into_inner().map_err(|e| e.into_error())?;
    std::fs::rename(tmp, dir.join(name))
}

/// `None`: never kept, unreadable or of another version. Then everything is looked at.
fn kept<T: serde::de::DeserializeOwned>(dir: &Path, name: &str) -> Option<T> {
    rmp_serde::decode::from_read(std::io::BufReader::new(std::fs::File::open(dir.join(name)).ok()?)).ok()
}

/// One look, on the calling thread: read what changed (or everything), add it up, keep it.
fn look(known: &Known, data: &Path, tell: index::Tell) -> Result<(Index, Counted), Stop> {
    let room = data.join("cache").join("storage");
    // Taken before anything is read: what changes meanwhile is read again next time.
    let mark = disk::Folder::open(data).and_then(|f| f.device()).ok().and_then(changes::mark);
    let (now, says) = (now_ms(), says(known));
    let before = kept::<Kept>(&room, "index").filter(|k| k.format == FORMAT && k.says == says && now.saturating_sub(k.whole_ms) < WHOLE_AGAIN_MS);
    let mut again = None;
    if let Some(mut k) = before
        && let Some(then) = &k.mark
    {
        let changed = changes::since(data, then, &room);
        if k.index.again(known, data, changed, tell)? {
            again = Some((k.index, k.whole_ms));
        }
    }
    let (index, whole_ms) = match again {
        Some(a) => a,
        None => (Index::all(known, data, Spot::Root, tell)?, now),
    };
    let mut counted = sum::count(&index, now);
    judge(known, data, &mut counted.tools, last(data).as_ref().map_or(&[], |c| &c.tools));
    if let Some(one) = counted.unread.first() {
        tracing::warn!("storage: {} folders cannot be read, so the numbers are too small: {one}", counted.unread.len());
    }
    let k = Kept { format: FORMAT, mark, whole_ms, says, index };
    if let Err(e) = keep(&room, "index", &k).and_then(|()| keep(&room, "result", &(FORMAT, &counted))) {
        tracing::warn!("storage: cannot keep what was counted: {e}");
    }
    Ok((k.index, counted))
}

/// What the last look found, also one of another run of mlcd.
fn last(data: &Path) -> Option<Counted> { kept::<(u32, Counted)>(&data.join("cache/storage"), "result").filter(|(f, _)| *f == FORMAT).map(|(_, c)| c) }

/// Find out which of the builds can go: how each comes back, whether files of the project are in it ([`Tool::ours`]), and
/// what in it is finished and stays. `before`: what the last look said.
fn judge(known: &Known, data: &Path, tools: &mut [Tool], before: &[Tool]) {
    let before: HashMap<&str, &Tool> = before.iter().map(|t| (t.path.as_str(), t)).collect();
    let mut by_copy: HashMap<(CategoryId, AgentId), Vec<&mut Tool>> = HashMap::new();
    for t in tools {
        let copy = data.join(format!("categories/{}/work/{}", t.category, t.agent));
        let kind = if t.room { known.presets.cargo().filter(|k| k.deletable(&data.join(&t.path))).cloned() } else { known.made_again(&copy, &t.category.to_string(), &t.agent.to_string(), &t.name) };
        let Some(kind) = kind else { continue };
        t.again = kind.again.as_deref().map(sentence);
        // Every file in it is asked for, so only when something changed.
        t.results = match before.get(t.path.as_str()).filter(|b| b.mark == t.mark && b.again == t.again) {
            Some(b) => b.results,
            None => kind.results_in(&data.join(&t.path)).1,
        };
        if !t.room {
            by_copy.entry((t.category, t.agent)).or_default().push(t);
        }
    }
    for ((category, agent), tools) in by_copy {
        let copy = data.join(format!("categories/{category}/work/{agent}"));
        let found = mlc_vcs::recorded_in(&copy, &tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>());
        tools.into_iter().zip(found).for_each(|(t, ours)| t.ours = ours);
    }
}

/// `cargo builds it again` as one.
fn sentence(words: &str) -> String {
    let mut c = words.trim_end_matches('.').chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).chain(['.']).collect())
}

impl Core {
    fn storage_changed(&self) { self.publish(Event::StorageChanged(self.storage_status())) }

    /// Look now (after the look that runs, if one does) and answer with what `then` makes of it.
    async fn storage_look<T: Send + 'static>(self: &Arc<Self>, manners: Manners, then: impl FnOnce(&Index, &Counted) -> T + Send + 'static) -> RpcResult<T> {
        let mine = self.storage.looking.clone().lock_owned().await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let core = self.clone();
        let run = move || {
            // Until the end, also when nobody waits for it any more: never two at once.
            let _mine = mine;
            disk::behave(manners);
            let started = Instant::now();
            let counting = StorageCounting { since_ms: now_ms(), files: 0 };
            {
                let mut s = core.storage.inner.lock();
                (s.now, s.error) = (Some((counting, SoFar::default())), None);
            }
            core.storage_changed();
            let mut told = Instant::now();
            let r = look(&core.known_builds(), &core.cfg.data_dir, &mut |so_far| {
                if told.elapsed() >= TELL {
                    told = Instant::now();
                    core.storage.inner.lock().now = Some((StorageCounting { files: so_far.files, ..counting }, *so_far));
                    core.storage_changed();
                }
                !core.is_shutting_down()
            });
            let answer = {
                let mut s = core.storage.inner.lock();
                s.now = None;
                match r {
                    Ok((index, counted)) => {
                        let counted = Arc::new(counted);
                        (s.counted, s.loaded) = (Some(counted.clone()), true);
                        drop(s);
                        tracing::debug!("storage: {} files looked at in {:?}", total(&counted.kinds).files, started.elapsed());
                        Ok(then(&index, &counted))
                    }
                    Err(Stop::Asked) => Err(RpcError::new(ErrorCode::Unavailable, "Malachite is shutting down")),
                    Err(Stop::Failed(e)) => {
                        s.error = Some(e.clone());
                        Err(RpcError::internal(format!("the data folder cannot be read: {e}")))
                    }
                }
            };
            core.storage_changed();
            let _ = tx.send(answer);
        };
        if let Err(e) = std::thread::Builder::new().name("storage".into()).spawn(run) {
            self.storage.inner.lock().now = None;
            return Err(RpcError::internal(format!("start a thread: {e}")));
        }
        rx.await.map_err(|_| RpcError::internal("counting the disk space stopped"))?
    }

    /// Look, and then at what the recommendations need to know.
    pub(self) async fn storage_refresh(self: Arc<Self>) {
        if self.storage_look(Manners::Waited, |_, _| ()).await.is_ok() {
            self.review_copies().await;
        }
    }

    /// Find out which stopped agents' files can be put away, so that a recommendation promises only what a cleaning
    /// frees. What was looked through stays known until something in it changes.
    async fn review_copies(self: &Arc<Self>) {
        let _one = self.storage.reviewing.lock().await;
        let Some(c) = self.storage_counted() else { return };
        let mut news = false;
        for copy in c.copies.iter().filter(|c| c.sum.bytes >= clean::LINE) {
            if self.is_shutting_down() {
                return;
            }
            let Ok(info) = self.agent_info(copy.agent) else { continue };
            let Some(head) = self.cat_rt(copy.category).ok().and_then(|cat| cat.repo.head(&info.branch).ok()) else { continue };
            let known = |r: &(u64, ChangesetId, bool)| (r.0, r.1) == (copy.mark, head);
            if self.effective_state(&info).lifecycle() != Lifecycle::Offline || self.storage.inner.lock().reviewed.get(&copy.agent).is_some_and(known) {
                continue;
            }
            let goes = matches!(clean::saved(self, &info).await, Ok(None));
            self.storage.inner.lock().reviewed.insert(copy.agent, (copy.mark, head, goes));
            news = true;
        }
        self.storage.inner.lock().reviewed.retain(|a, _| c.copies.iter().any(|c| c.agent == *a));
        if news {
            self.storage_changed();
        }
    }

    /// The last result, from the last run of mlcd if there is none of this one.
    fn storage_counted(&self) -> Option<Arc<Counted>> {
        let mut s = self.storage.inner.lock();
        if !std::mem::replace(&mut s.loaded, true) {
            s.counted = last(&self.cfg.data_dir).map(Arc::new);
        }
        s.counted.clone()
    }

    pub(crate) fn auto_clean(&self) -> AutoClean { AutoClean::read(|k| self.store.get_setting(k).ok().flatten()) }

    fn storage_status(&self) -> StorageStatus {
        let counted = self.storage_counted();
        let (now, error, last_clean) = {
            let s = self.storage.inner.lock();
            (s.now, s.error.clone(), s.last_clean.clone())
        };
        let mut st = StorageStatus {
            disk: disk::space(&self.cfg.data_dir),
            data_dir: self.cfg.data_dir.clone(),
            counting: now.map(|(c, _)| c),
            error,
            auto: self.auto_clean(),
            last_clean,
            ..Default::default()
        };
        // While the first look runs its own numbers are all there is; later ones say what was true last time.
        let kinds: Kinds = match (&counted, &now) {
            (Some(c), _) => c.kinds,
            (None, Some((_, so_far))) => so_far.kinds.map(|(bytes, files)| Sum { bytes, files }),
            (None, None) => Kinds::default(),
        };
        let first = counted.is_none();
        st.kinds = StorageKind::ALL.iter().map(|k| kind_size(*k, kinds[*k as usize], first)).collect();
        let all = total(&kinds);
        (st.bytes, st.files) = (all.bytes, all.files);
        if let Some(c) = counted {
            st.counted_ms = Some(c.at_ms);
            st.shared_outside = c.outside;
            st.unread = c.unread.len() as u64;
            st.unread_path = c.unread.first().map(|p| self.cfg.data_dir.join(p));
            let names = self.storage_names();
            st.projects = c
                .projects
                .iter()
                .map(|(category, kinds)| {
                    let mut sizes: Vec<KindSize> =
                        StorageKind::ALL.iter().map(|k| kind_size(*k, kinds[*k as usize], false)).filter(|k| k.bytes > 0).collect();
                    sizes.sort_by_key(|k| std::cmp::Reverse(k.bytes));
                    StorageProject { category: *category, name: names.project(*category), bytes: total(kinds).bytes, kinds: sizes }
                })
                .collect();
            st.advice = self.storage_advice(&c, &names, &st);
        }
        st
    }

    fn storage_names(&self) -> Names {
        Names {
            projects: self.store.list_categories().unwrap_or_default().into_iter().map(|c| (c.id, c.name)).collect(),
            agents: self.list_agents(None).unwrap_or_default().into_iter().map(|a| (a.id, a)).collect(),
        }
    }

    fn storage_shares(&self, kind: Option<StorageKind>, category: Option<CategoryId>) -> Vec<StorageShare> {
        let Some(c) = self.storage_counted() else { return Vec::new() };
        let names = self.storage_names();
        c.shares
            .iter()
            .filter(|s| s.kind == kind && category.is_none_or(|c| s.category == Some(c)))
            .map(|s| StorageShare {
                category: s.category,
                agent: s.agent,
                project: names.project(s.category),
                name: match (s.category, s.agent) {
                    (_, Some(a)) => names.agent(a),
                    (Some(_), None) => "Shared by its agents".into(),
                    (None, None) => ITSELF.into(),
                },
                bytes: s.sum.bytes,
                files: s.sum.files,
                items: s
                    .items
                    .iter()
                    .map(|i| StorageItem { path: self.cfg.data_dir.join(&i.path), name: i.name.clone(), folder: i.folder, bytes: i.sum.bytes, files: i.sum.files })
                    .collect(),
            })
            .collect()
    }

    fn storage_advice(&self, c: &Counted, names: &Names, st: &StorageStatus) -> Vec<StorageAdvice> {
        let mut out = Vec::new();
        let mut clean = |what: CleanWhat, bytes: u64, title: &str, text: &str| {
            if bytes >= WORTH {
                out.push(StorageAdvice { action: AdviceAction::Clean { what }, title: title.into(), text: text.into(), bytes });
            }
        };
        let free = |a: AgentId| names.agents.get(&a).is_none_or(|i| self.at_work(i).is_none());
        let builds = |idle_ms: Millis| {
            let rested = |a: AgentId| names.agents.get(&a).is_none_or(|i| now_ms().saturating_sub(self.activity.last_active(i)) >= idle_ms);
            c.tools.iter().filter(|t| free(t.agent) && rested(t.agent)).map(Tool::frees).sum::<u64>()
        };
        clean(
            CleanWhat::Builds,
            builds(0),
            "Clean builds and dependencies",
            "Build output and installed packages of agents that are not working. They are made again when an agent needs them.",
        );
        clean(CleanWhat::Caches, c.caches.iter().map(|(_, s)| s.bytes).sum(), "Empty caches", "Downloads and copies that tools keep to be faster. They fill again by themselves.");
        let old = clean::old_releases(&self.cfg.data_dir);
        clean(
            CleanWhat::Releases,
            c.releases.iter().filter(|(p, _)| old.iter().any(|o| p.strip_prefix("releases/") == Some(o.as_str()))).map(|(_, s)| s.bytes).sum(),
            "Remove old versions of Malachite",
            "Versions that are neither running nor the one to go back to.",
        );
        let reviewed = self.storage.inner.lock().reviewed.clone();
        let goes = |c: &Copy| {
            let stopped = names.agents.get(&c.agent).is_some_and(|i| self.effective_state(i).lifecycle() == Lifecycle::Offline);
            stopped && reviewed.get(&c.agent).is_some_and(|(mark, _, goes)| *goes && *mark == c.mark)
        };
        clean(
            CleanWhat::WorkingCopies,
            c.copies.iter().filter(|c| goes(c)).map(|c| c.sum.bytes).sum(),
            "Put away the files of stopped agents",
            "Everything in them is committed. The files are laid out again from the version history when the agent comes back.",
        );
        for (_, agent, path, s) in c.scratch.iter().filter(|s| s.3.bytes >= MUCH).take(3) {
            out.push(StorageAdvice {
                action: AdviceAction::Look { path: self.cfg.data_dir.join(path), agent: Some(*agent) },
                title: format!("Look through the scratch files of {}", names.agent(*agent)),
                text: "They are saved nowhere else, so Malachite never removes them. Delete what nobody needs any more.".into(),
                bytes: s.bytes,
            });
        }
        let short = st.disk.as_ref().is_some_and(|d| d.free < 2 * u64::from(st.auto.below_gb) * GB);
        let all = c.tools.iter().map(Tool::frees).sum::<u64>();
        if !st.auto.on && (short || all >= 5 * MUCH) {
            out.push(StorageAdvice {
                action: AdviceAction::CleanByItself,
                title: "Clean builds by itself".into(),
                text: format!("{}.", st.auto.sentence()),
                bytes: builds(Millis::from(st.auto.after_days) * 24 * 3_600_000),
            });
        }
        out.sort_by_key(|a| (a.action == AdviceAction::CleanByItself, std::cmp::Reverse(a.bytes)));
        out
    }
}

fn kind_size(kind: StorageKind, s: Sum, counting: bool) -> KindSize { KindSize { kind, bytes: s.bytes, files: s.files, counting } }

/// Who is who, as of now: names change, results stay.
struct Names {
    projects: HashMap<CategoryId, String>,
    agents: HashMap<AgentId, AgentInfo>,
}

impl Names {
    fn project(&self, c: Option<CategoryId>) -> String {
        match c {
            None => ITSELF.into(),
            Some(c) => self.projects.get(&c).cloned().unwrap_or_else(|| "A project that is gone".into()),
        }
    }
    fn agent(&self, a: AgentId) -> String { self.agents.get(&a).map_or_else(|| "An agent that is gone".into(), |i| format!("@{}", mention::handle(&i.spec.name))) }
}

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::Storage { refresh } => {
            let old = core.storage_counted().is_none_or(|c| now_ms().saturating_sub(c.at_ms) >= YOUNG_MS);
            let mut s = core.storage.inner.lock();
            let look = (refresh || old) && s.now.is_none();
            if look {
                // Said in this answer already.
                s.now = Some((StorageCounting { since_ms: now_ms(), files: 0 }, SoFar::default()));
            }
            drop(s);
            if look {
                tokio::spawn(core.clone().storage_refresh());
            }
            Ok(Response::Storage(core.storage_status()))
        }
        Request::StorageDetail { kind, category } => Ok(Response::StorageShares(core.storage_shares(kind, category))),
        Request::PlanCleaning { what, agents } => clean::plan(core, what, agents, Manners::Waited).await.map(Response::CleanPlan),
        Request::CleanStorage { plan, items } => clean::carry_out(core, &plan, &items).await.map(Response::Cleaned),
        other => Err(RpcError::internal(format!("not a storage request: {other:?}"))),
    }
}

/// A setting of the cleaning changed: say so.
pub(crate) fn setting_changed(core: &Core, key: &str) {
    if [settings::AUTO, settings::AFTER_DAYS, settings::BELOW_GB].contains(&key) {
        core.storage_changed();
    }
}

pub(crate) fn start(core: &Arc<Core>) { clean::start(core) }

/// Before any agent is there: what a crash caught between two places goes back to where it was.
pub(crate) use clean::put_back;
pub(crate) use clean::{locked_in, not_ignored};

#[cfg(test)]
mod cleaning;
#[cfg(test)]
mod tests;
