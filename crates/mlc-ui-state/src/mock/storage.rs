//! Disk space in the mock (`mlc_protocol::storage`): a disk of 994.61 GB with a data folder about as large as a real one
//! after some months, held by the first agents of the seeded projects.
//!
//! Everything shown comes from one list of folders ([`Hold`]), so kinds, projects, shares, recommendations and cleaning
//! lists add up to each other, and a cleaning really makes the numbers smaller. Nothing is counted: the answer is there at
//! once. A test or a demo that wants "Calculating…" sends `Event::StorageChanged` itself ([`super::MockSource::emit`]).

use super::{Db, MockInner, rpc_err};
use mlc_protocol::storage::{check_setting, settings};
use mlc_protocol::*;
use serde_json::Value;
use std::cmp::Reverse;
use std::path::PathBuf;

const MB: u64 = 1_000_000;
const GB: u64 = 1_000 * MB;
const DATA: &str = "/Users/demo/Library/Application Support/malachite";
const DISK: u64 = 994_610_000_000;
/// What is on the disk besides Malachite's folder.
const OTHERS: u64 = 811_760_000_000;
const ITSELF: &str = "Malachite itself";
/// Agents that hold files; the others have not worked yet.
const HOLDERS: usize = 7;
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// One folder on the mock's disk.
#[derive(Clone)]
struct Hold {
    kind: StorageKind,
    category: Option<CategoryId>,
    agent: Option<AgentId>,
    /// The path inside the owner's folder.
    name: String,
    bytes: u64,
    files: u64,
    /// The cleaning it goes with, and how it comes back.
    clean: Option<(CleanWhat, &'static str)>,
}

#[derive(Default)]
pub(super) struct MockStorage {
    /// `None` until somebody asks: the agents must be there first.
    holds: Option<Vec<Hold>>,
    counted_ms: Millis,
    plan: Option<CleanPlan>,
    last_clean: Option<CleanReport>,
}

fn at_work(a: &AgentInfo) -> bool { a.state.lifecycle() == Lifecycle::Busy }
fn stopped(a: &AgentInfo) -> bool { a.state.lifecycle() == Lifecycle::Offline }

fn seed(db: &Db) -> Vec<Hold> {
    let mut out = Vec::new();
    let mut own = |kind, name: &str, bytes, files, clean| out.push(Hold { kind, category: None, agent: None, name: name.into(), bytes, files, clean });
    let fills = "It fills again by itself.";
    own(StorageKind::Chats, "store.db", 386 * MB, 3, None);
    own(StorageKind::Chats, "attachments", 97 * MB, 412, None);
    own(StorageKind::Caches, "cache/sccache", 1_342 * MB, 9_120, Some((CleanWhat::Caches, fills)));
    own(StorageKind::Caches, "cache/uv", 418 * MB, 6_230, Some((CleanWhat::Caches, fills)));
    own(StorageKind::Caches, "releases/0.0.9-3f2c1ab", 236 * MB, 14, Some((CleanWhat::Releases, "It can be downloaded again.")));
    own(StorageKind::Caches, "releases/0.1.0", 241 * MB, 14, None);
    own(StorageKind::Other, "logs", 58 * MB, 96, None);
    for c in db.categories.iter().filter(|c| db.agents.iter().any(|a| a.category == c.id)).take(HOLDERS) {
        out.push(Hold { kind: StorageKind::History, category: Some(c.id), agent: None, name: "Version history".into(), bytes: 412 * MB, files: 18, clean: None });
        out.push(Hold { kind: StorageKind::Images, category: Some(c.id), agent: None, name: "assets".into(), bytes: 1_630 * MB, files: 1_904, clean: None });
    }
    for (i, a) in db.agents.iter().take(HOLDERS).enumerate() {
        // Fewer files for each further agent, and no round numbers.
        let part = |bytes: u64| bytes * MB / (i as u64 + 1) + (i as u64 * 37 + 11) * MB / 10;
        let files = |n: u64| n / (i as u64 + 1) + 1;
        let copy = stopped(a).then_some((CleanWhat::WorkingCopies, "They are laid out again from the version history when the agent comes back."));
        let mut own = |kind, name: &str, bytes, n, clean| {
            out.push(Hold { kind, category: Some(a.category), agent: Some(a.id), name: name.into(), bytes: part(bytes), files: files(n), clean })
        };
        own(StorageKind::Images, ".scratch/frames", 6_840, 12_406, None);
        own(StorageKind::Images, "assets/layers", 1_274, 2_318, copy);
        own(StorageKind::Video, ".scratch/recordings", 742, 9, None);
        own(StorageKind::Audio, "assets/voice", 163, 88, copy);
        own(StorageKind::Documents, "docs", 48, 214, copy);
        own(StorageKind::Code, "src", 31, 1_822, copy);
        own(StorageKind::Builds, "target", 2_930, 21_400, Some((CleanWhat::Builds, "The next build makes it again.")));
        own(StorageKind::Builds, "web/node_modules", 388, 31_077, Some((CleanWhat::Builds, "The next install brings it back.")));
    }
    out
}

impl Hold {
    fn path(&self) -> PathBuf {
        let mut p = PathBuf::from(DATA);
        if let Some(c) = self.category {
            p.extend(["categories".into(), c.to_string()]);
        }
        if let Some(a) = self.agent {
            p.extend(["work".into(), a.to_string()]);
        }
        p.join(&self.name)
    }
}

/// Sizes by kind, in the order of the page.
fn kinds<'a>(holds: impl Iterator<Item = &'a Hold>) -> Vec<KindSize> {
    let mut out = StorageKind::ALL.map(|kind| KindSize { kind, bytes: 0, files: 0, counting: false }).to_vec();
    for h in holds {
        let k = &mut out[h.kind as usize];
        k.bytes += h.bytes;
        k.files += h.files;
    }
    out
}

struct Names<'a>(&'a Db);

impl Names<'_> {
    fn agent(&self, id: AgentId) -> Option<&AgentInfo> { self.0.agents.iter().find(|a| a.id == id) }
    fn project(&self, id: Option<CategoryId>) -> String {
        id.map_or(ITSELF.into(), |id| self.0.categories.iter().find(|c| c.id == id).map_or("A project that is gone".into(), |c| c.name.clone()))
    }
    fn name(&self, category: Option<CategoryId>, agent: Option<AgentId>) -> String {
        match (category, agent) {
            (_, Some(a)) => self.agent(a).map_or("An agent that is gone".into(), |a| format!("@{}", mention::handle(&a.spec.name))),
            (Some(_), None) => "Shared by its agents".into(),
            (None, None) => ITSELF.into(),
        }
    }
    fn owner(&self, h: &Hold) -> String {
        match h.agent {
            Some(_) => format!("{} in {}", self.name(h.category, h.agent), self.project(h.category)),
            None => self.project(h.category),
        }
    }
    /// Why it stays although a cleaning of its kind is asked for.
    fn stays(&self, h: &Hold) -> Option<&'static str> { h.agent.and_then(|a| self.agent(a)).filter(|a| at_work(a)).map(|_| "The agent is working.") }
    fn goes(&self, h: &Hold, what: CleanWhat) -> bool { h.clean.is_some_and(|(w, _)| w == what) && self.stays(h).is_none() }
}

fn advice(db: &Db, holds: &[Hold], auto: AutoClean) -> Vec<StorageAdvice> {
    let names = Names(db);
    let texts = [
        (CleanWhat::Builds, "Clean builds and dependencies", "Build output and installed packages of agents that are not working. They are made again when an agent needs them."),
        (CleanWhat::Caches, "Empty caches", "Downloads and copies that tools keep to be faster. They fill again by themselves."),
        (CleanWhat::Releases, "Remove old versions of Malachite", "Versions that are neither running nor the one to go back to."),
        (
            CleanWhat::WorkingCopies,
            "Put away the files of stopped agents",
            "Only where every change is committed. The files are laid out again from the version history when the agent comes back.",
        ),
    ];
    let mut out: Vec<StorageAdvice> = texts
        .into_iter()
        .map(|(what, title, text)| StorageAdvice {
            action: AdviceAction::Clean { what },
            title: title.into(),
            text: text.into(),
            bytes: holds.iter().filter(|h| names.goes(h, what)).map(|h| h.bytes).sum(),
        })
        .filter(|a| a.bytes > 0)
        .collect();
    if let Some(h) = holds.iter().filter(|h| h.name.starts_with(".scratch") && h.bytes > GB).max_by_key(|h| h.bytes) {
        out.push(StorageAdvice {
            action: AdviceAction::Look { path: h.path(), agent: h.agent },
            title: format!("Look through the scratch files of {}", names.name(h.category, h.agent)),
            text: "They are saved nowhere else, so Malachite never removes them. Delete what nobody needs any more.".into(),
            bytes: h.bytes,
        });
    }
    out.sort_by_key(|a| Reverse(a.bytes));
    if !auto.on {
        out.push(StorageAdvice { action: AdviceAction::CleanByItself, title: "Clean builds by itself".into(), text: format!("{}.", auto.sentence()), bytes: 0 });
    }
    out
}

fn status(db: &Db) -> StorageStatus {
    let holds = db.storage.holds.as_deref().unwrap_or_default();
    let names = Names(db);
    let kinds_all = kinds(holds.iter());
    let bytes = kinds_all.iter().map(|k| k.bytes).sum();
    let mut categories: Vec<Option<CategoryId>> = holds.iter().map(|h| h.category).collect();
    categories.sort();
    categories.dedup();
    let mut projects: Vec<StorageProject> = categories
        .into_iter()
        .map(|category| {
            let mut kinds: Vec<KindSize> = kinds(holds.iter().filter(|h| h.category == category)).into_iter().filter(|k| k.bytes > 0).collect();
            kinds.sort_by_key(|k| Reverse(k.bytes));
            StorageProject { category, name: names.project(category), bytes: kinds.iter().map(|k| k.bytes).sum(), kinds }
        })
        .collect();
    projects.sort_by_key(|p| Reverse(p.bytes));
    let auto = AutoClean::read(|k| db.settings.get(k).cloned());
    StorageStatus {
        disk: Some(DiskSpace { name: "Macintosh HD".into(), total: DISK, free: DISK - OTHERS - bytes }),
        data_dir: DATA.into(),
        counted_ms: Some(db.storage.counted_ms),
        bytes,
        files: holds.iter().map(|h| h.files).sum(),
        shared_outside: 212 * MB,
        kinds: kinds_all,
        projects,
        advice: advice(db, holds, auto),
        auto,
        last_clean: db.storage.last_clean.clone(),
        ..Default::default()
    }
}

/// Each owner's part of `kind` (or of all) with its largest folders, largest first.
fn shares(db: &Db, kind: Option<StorageKind>, category: Option<CategoryId>) -> Vec<StorageShare> {
    let names = Names(db);
    let mut out: Vec<StorageShare> = Vec::new();
    let asked = |h: &&Hold| kind.is_none_or(|k| k == h.kind) && (category.is_none() || h.category == category);
    for h in db.storage.holds.iter().flatten().filter(asked) {
        let i = out.iter().position(|s| (s.category, s.agent) == (h.category, h.agent)).unwrap_or_else(|| {
            out.push(StorageShare {
                category: h.category,
                agent: h.agent,
                project: names.project(h.category),
                name: names.name(h.category, h.agent),
                bytes: 0,
                files: 0,
                items: Vec::new(),
            });
            out.len() - 1
        });
        let s = &mut out[i];
        s.bytes += h.bytes;
        s.files += h.files;
        s.items.push(StorageItem { path: h.path(), name: h.name.clone(), folder: h.files > 3, bytes: h.bytes, files: h.files });
    }
    for s in &mut out {
        s.items.sort_by_key(|i| Reverse(i.bytes));
    }
    out.sort_by_key(|s| Reverse(s.bytes));
    out
}

fn plan(db: &Db, what: &[CleanWhat], agents: &[AgentId]) -> CleanPlan {
    let names = Names(db);
    let now = now_ms();
    let mut plan = CleanPlan { id: MessageId::new().to_string(), made_ms: now, bytes: 0, items: Vec::new(), kept: Vec::new() };
    let mut holds: Vec<&Hold> = db.storage.holds.iter().flatten().filter(|h| agents.is_empty() || h.agent.is_some_and(|a| agents.contains(&a))).collect();
    holds.sort_by_key(|h| Reverse(h.bytes));
    for h in holds {
        let Some((w, again)) = h.clean.filter(|(w, _)| what.contains(w)) else { continue };
        if let Some(reason) = names.stays(h) {
            plan.kept.push(KeptItem { owner: names.owner(h), agent: h.agent, path: h.path(), bytes: h.bytes, reason: reason.into() });
            continue;
        }
        plan.bytes += h.bytes;
        plan.items.push(CleanItem {
            id: plan.items.len() as u32,
            what: w,
            category: h.category,
            agent: h.agent,
            owner: names.owner(h),
            path: h.path(),
            name: h.name.clone(),
            bytes: h.bytes,
            files: h.files,
            again: again.into(),
            last_active_ms: h.agent.map(|_| now - 5 * DAY_MS),
        });
    }
    plan
}

impl MockInner {
    pub(super) fn handle_storage(&self, db: &mut Db, req: Request) -> Result<Response, String> {
        if db.storage.holds.is_none() {
            db.storage.holds = Some(seed(db));
            db.storage.counted_ms = now_ms();
        }
        Ok(match req {
            Request::Storage { refresh } => {
                if refresh {
                    db.storage.counted_ms = now_ms();
                }
                Response::Storage(status(db))
            }
            Request::StorageDetail { kind, category } => Response::StorageShares(shares(db, kind, category)),
            Request::PlanCleaning { what, agents } => {
                let plan = plan(db, &what, &agents);
                db.storage.plan = Some(plan.clone());
                Response::CleanPlan(plan)
            }
            Request::CleanStorage { plan, items } => {
                // Good once, like mlcd's.
                let Some(plan) = db.storage.plan.take().filter(|p| p.id == plan) else {
                    return Err(rpc_err(ErrorCode::Conflict, "this list is used or older than an hour: make a new one"));
                };
                let gone: Vec<&CleanItem> = plan.items.iter().filter(|i| items.is_empty() || items.contains(&i.id)).collect();
                let report = CleanReport {
                    finished_ms: now_ms(),
                    bytes: gone.iter().map(|i| i.bytes).sum(),
                    removed: gone.len() as u32,
                    kept: Vec::new(),
                    by_itself: false,
                };
                db.storage.holds.iter_mut().for_each(|h| h.retain(|h| !gone.iter().any(|g| g.path == h.path())));
                db.storage.counted_ms = report.finished_ms;
                db.storage.last_clean = Some(report.clone());
                self.emit(Event::StorageChanged(status(db)));
                Response::Cleaned(report)
            }
            other => return Err(rpc_err(ErrorCode::Internal, format!("not a storage request: {other:?}"))),
        })
    }

    /// `storage.clean.*`, checked like mlcd checks them.
    pub(super) fn set_storage_setting(&self, db: &mut Db, key: String, value: Value) -> Result<Response, String> {
        debug_assert!([settings::AUTO, settings::AFTER_DAYS, settings::BELOW_GB].contains(&key.as_str()), "{key}");
        check_setting(&key, &value).map_err(|e| rpc_err(ErrorCode::BadRequest, e))?;
        db.settings.insert(key, value);
        if db.storage.holds.is_some() {
            self.emit(Event::StorageChanged(status(db)));
        }
        Ok(Response::Ok)
    }
}
