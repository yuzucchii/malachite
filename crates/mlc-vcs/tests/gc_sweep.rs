//! GC milestone M3 through the public API: sweeps after op-log retention,
//! recovery from cruft, checkout-cache release, and sweeps looping while
//! workspace actors and direct writers commit.

use mlc_protocol::{Author, ChangesetId};
use mlc_vcs::{FsckReport, GcOptions, ObjectId, ObjectKind, Repo, RepoOptions};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn open(dir: &Path) -> Repo {
    Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap()
}

fn reopen(repo: Repo) -> Repo {
    let dir = repo.dir().to_path_buf();
    drop(repo);
    let repo = open(&dir);
    assert_eq!(repo.store().stats().bytes_written, 0, "another handle kept the old instance alive");
    repo
}

fn commit(repo: &Repo, branch: &str, path: &str, content: &str) -> ChangesetId {
    repo.commit_files(branch, &[(path.to_string(), Some(content.as_bytes().to_vec()))], Author::Human, "c").unwrap().id
}

fn assert_clean(repo: &Repo) -> FsckReport {
    let f = repo.fsck().unwrap();
    assert!(f.missing.is_empty() && f.corrupt.is_empty(), "{f:?}");
    assert_eq!(f.verified, f.reachable);
    f
}

fn sweep_at(now: SystemTime) -> GcOptions {
    GcOptions { now: Some(now), ..GcOptions::sweep() }
}

fn blob_id(s: &str) -> ObjectId {
    ObjectId::compute(ObjectKind::Blob, s.as_bytes())
}

#[test]
fn deleted_branch_history_is_collected_once_it_ages_out_of_retention() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    for i in 0..5 {
        commit(&repo, "main", "src/lib.rs", &format!("pub fn v{i}() {{}}\n"));
    }
    repo.create_branch("feature", "main", None).unwrap();
    let feature: Vec<ChangesetId> = (0..4).map(|i| commit(&repo, "feature", "feature.rs", &format!("feature {i}\n"))).collect();
    repo.delete_branch("feature").unwrap();
    let main_log = repo.log("main", 0).unwrap();
    let repo = reopen(repo); // a daemon restart: everything stored is old

    // Within retention the op log still protects the deleted branch.
    let r = repo.gc(&GcOptions::sweep()).unwrap();
    assert_eq!(r.condemned, 0, "{r:?}");
    assert!(feature.iter().all(|c| repo.store().contains(&(*c).into())));

    // 40 days later (injected clock) its entries are compacted away and its
    // changesets, trees and blobs are condemned. Main is untouched.
    let r = repo.gc(&sweep_at(SystemTime::now() + 40 * DAY)).unwrap();
    assert!(r.oplog_compacted > 0, "{r:?}");
    assert_eq!(r.condemned, 4 * 4, "4 changesets, 4 root trees, 4 blobs, 4 file versions: {r:?}");
    for c in &feature {
        assert!(!repo.store().contains(&(*c).into()));
        assert!(repo.changeset(c).is_err());
    }
    assert!(!repo.store().contains(&blob_id("feature 2\n")));
    assert_eq!(repo.log("main", 0).unwrap(), main_log);
    let f = assert_clean(&repo);
    let (n, branches) = (repo.store().len(), repo.branches());

    let repo = reopen(repo);
    assert_eq!(repo.store().len(), n);
    assert_eq!(repo.branches(), branches);
    assert_eq!(assert_clean(&repo), f);
    assert!(feature.iter().all(|c| !repo.store().contains(&(*c).into())), "cruft is never re-indexed");
    assert_eq!(repo.log("main", 0).unwrap(), main_log);
    let undo = repo.undo("main").unwrap();
    assert_eq!(undo, main_log[1].id, "retained entries still undo");
}

#[test]
fn recover_from_cruft_and_from_an_unrepacked_segment() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    commit(&repo, "main", "README.md", "readme\n");
    repo.create_branch("tmp", "main", None).unwrap();
    let lost = commit(&repo, "tmp", "notes/idea.md", "a good idea\n");
    repo.delete_branch("tmp").unwrap();
    let repo = reopen(repo);
    let later = SystemTime::now() + 40 * DAY;

    // Aggressive: every sealed segment is repacked; the dead ones go to cruft.
    let r = repo.gc(&GcOptions { aggressive: true, ..sweep_at(later) }).unwrap();
    assert!(r.condemned >= 4, "changeset, root tree, notes/ tree, blob: {r:?}");
    assert!(r.cruft_bytes > 0 && r.segments_in >= 1);
    assert!(repo.changeset(&lost).is_err());
    // Recovering the changeset brings back everything it needs.
    assert_eq!(repo.gc_recover(lost.into()).unwrap(), r.condemned as usize);
    assert_eq!(repo.read_file(&lost, "notes/idea.md").unwrap(), b"a good idea\n");
    assert_eq!(repo.gc_recover(lost.into()).unwrap(), 0, "already live");
    assert!(repo.gc_recover(ObjectId([7; 32])).unwrap_err().is_not_found());
    repo.create_branch("rescued", &lost.to_hex(), None).unwrap();
    assert_clean(&repo);
    let repo = reopen(repo);
    assert_eq!(repo.read_file(&repo.head("rescued").unwrap(), "notes/idea.md").unwrap(), b"a good idea\n");

    // Not aggressive: a mostly live segment is not repacked, but the
    // condemned record still sits in it, unindexed. Recovery finds it there.
    repo.delete_branch("rescued").unwrap();
    let repo = reopen(repo);
    let r = repo.gc(&sweep_at(later + 40 * DAY)).unwrap();
    assert!(r.condemned >= 1 && !repo.store().contains(&lost.into()), "{r:?}");
    assert!(repo.gc_recover(lost.into()).unwrap() >= 1);
    assert_eq!(repo.read_file(&lost, "notes/idea.md").unwrap(), b"a good idea\n");

    // Recovered objects are young: kept by one cycle, then collected again;
    // with a zero TTL their cruft is deleted at once and recovery is over.
    let zero = GcOptions { cruft_ttl: Duration::ZERO, aggressive: true, ..sweep_at(later + 80 * DAY) };
    repo.gc(&zero).unwrap();
    assert!(repo.store().contains(&lost.into()));
    repo.gc(&zero).unwrap();
    assert!(!repo.store().contains(&lost.into()));
    assert_eq!(repo.gc(&GcOptions::dry_run()).unwrap().cruft_bytes, 0);
    assert!(repo.gc_recover(lost.into()).unwrap_err().is_not_found());
    assert_clean(&repo);
}

fn set_mtime(p: &Path, t: SystemTime) {
    fs::File::open(p).unwrap().set_times(fs::FileTimes::new().set_modified(t)).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_caches_unused_for_a_cycle_are_released() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(&t.path().join("vcs"));
    repo.create_empty_branch("main", None).unwrap();
    commit(&repo, "main", "a.txt", "a\n");
    let base = repo.head("main").unwrap();
    let ws = repo.workspace("main", t.path().join("wd")).await.unwrap();
    ws.close().await.unwrap();
    let checkouts = repo.dir().join("checkouts");
    // A cache nobody uses, and the leftovers of an interrupted cache build.
    let stale = checkouts.join(ChangesetId([9; 32]).to_hex());
    fs::create_dir_all(stale.join("deep")).unwrap();
    fs::write(stale.join("deep/file"), vec![b'x'; 1000]).unwrap();
    let tmp = checkouts.join(".tmp-abc-1");
    fs::create_dir_all(&tmp).unwrap();
    fs::write(tmp.join("f"), b"half").unwrap();
    let used = checkouts.join(base.to_hex());
    if !used.exists() {
        fs::create_dir_all(&used).unwrap(); // not on macOS: clonefile off
    }
    let past = SystemTime::now() - 2 * DAY;
    for p in [&stale, &tmp, &used] {
        set_mtime(p, past);
    }
    let r2 = repo.clone();
    let gc = move |o: GcOptions| {
        let r = r2.clone();
        async move { tokio::task::spawn_blocking(move || r.gc(&o).unwrap()).await.unwrap() }
    };
    // First cycle: no previous cycle to compare with, only stale tmp goes.
    let r = gc(GcOptions::sweep()).await;
    assert_eq!(r.checkout_bytes_freed, 4, "{r:?}");
    assert!(!tmp.exists() && stale.exists());
    // A dry run says what the next cycle releases; the cycle does it.
    let d = gc(GcOptions::dry_run()).await;
    assert_eq!(d.checkout_bytes_freed, 1000);
    assert!(stale.exists());
    let r = gc(GcOptions::sweep()).await;
    assert_eq!(r.checkout_bytes_freed, 1000);
    assert!(!stale.exists());
    assert!(used.exists(), "the workspace's base is kept however old");
    // A cache used since the previous cycle is kept.
    fs::create_dir_all(&stale).unwrap();
    assert_eq!(gc(GcOptions::sweep()).await.checkout_bytes_freed, 0);
    assert!(stale.exists());
    assert!(fs::read_dir(&checkouts).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".gc-del-")));
}

/// The 64 actors × 200 commits test, scaled down, with real (aggressive,
/// zero cruft TTL) sweeps looping all the time, plus direct writers, branch
/// churn and orphan garbage. Afterwards: fsck clean, every head's history and
/// files read back, before and after a reopen.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sweeps_looping_while_actors_and_writers_commit() {
    const ACTORS: usize = 24;
    const COMMITS: usize = 60;
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::open_with(t.path().join("vcs"), RepoOptions::default()).unwrap(); // fsync on
    repo.create_empty_branch("main", None).unwrap();
    commit(&repo, "main", "README.md", "readme\n");
    let stop = Arc::new(AtomicBool::new(false));
    let cycles = Arc::new(AtomicU64::new(0));
    let condemned = Arc::new(AtomicU64::new(0));

    // The collector: back-to-back sweeps.
    let gc = {
        let (repo, stop, cycles, condemned) = (repo.clone(), stop.clone(), cycles.clone(), condemned.clone());
        std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                i += 1;
                // Every third cycle drops all op-log history beyond the
                // per-branch floor: deleted branches' commits become garbage.
                let retention = i.is_multiple_of(3).then_some(Duration::ZERO);
                let opts = GcOptions {
                    aggressive: i.is_multiple_of(2),
                    cruft_ttl: Duration::ZERO,
                    oplog_retention: retention,
                    // Racing the writers is the point (they keep it busy).
                    yield_to_porcelain: false,
                    ..GcOptions::sweep()
                };
                let r = repo.gc(&opts).unwrap_or_else(|e| panic!("cycle {i}: {e}"));
                cycles.fetch_add(1, Ordering::Relaxed);
                condemned.fetch_add(r.condemned, Ordering::Relaxed);
            }
        })
    };
    // Garbage and direct writers: orphans, and short-lived branches whose
    // last commit lands on main through a merge before they are deleted.
    let writers: Vec<_> = (0..3)
        .map(|w| {
            let (repo, stop) = (repo.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    i += 1;
                    repo.store().put(ObjectKind::Blob, format!("orphan {w} {i}").as_bytes()).unwrap();
                    let b = format!("direct/{w}/{i}");
                    repo.create_branch(&b, "main", None).unwrap();
                    commit(&repo, &b, &format!("direct/{w}.txt"), &format!("direct {w} {i}\n"));
                    // Reads race relocation and retirement.
                    let head = repo.head(&b).unwrap();
                    assert_eq!(repo.read_file(&head, &format!("direct/{w}.txt")).unwrap(), format!("direct {w} {i}\n").into_bytes());
                    if i % 3 == 0 {
                        repo.merge(&b, "main").unwrap();
                    }
                    repo.delete_branch(&b).unwrap();
                }
                i
            })
        })
        .collect();
    let mut tasks = Vec::new();
    for i in 0..ACTORS {
        let repo = repo.clone();
        let root = t.path().to_path_buf();
        tasks.push(tokio::spawn(async move {
            let branch = format!("agent/{i}");
            repo.create_branch(&branch, "main", None).unwrap();
            let wd = root.join(format!("work/{i}"));
            let ws = repo.workspace(&branch, &wd).await.unwrap();
            for j in 0..COMMITS {
                let p = wd.join(format!("agents/{i}/file{}.txt", j % 5));
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, format!("agent {i} commit {j}\n")).unwrap();
                if j % 7 == 3 {
                    // Trash keeps the content; restore needs it back.
                    fs::write(wd.join(format!("agents/{i}/scratch{j}.txt")), format!("scratch {i} {j}\n")).unwrap();
                    ws.delete_file(&format!("agents/{i}/scratch{j}.txt")).await.unwrap();
                    tokio::task::yield_now().await;
                    ws.restore(&format!("agents/{i}/scratch{j}.txt"), None).await.unwrap();
                    let back = fs::read_to_string(wd.join(format!("agents/{i}/scratch{j}.txt"))).unwrap();
                    assert_eq!(back, format!("scratch {i} {j}\n"));
                }
                let c = ws.commit(Author::System, &format!("{i}:{j}")).await.unwrap();
                assert!(c.is_some(), "commit {i}:{j} empty");
            }
            ws.close().await.unwrap();
            branch
        }));
    }
    let mut branches = Vec::new();
    for t in tasks {
        branches.push(t.await.unwrap());
    }
    let r2 = repo.clone();
    let merged = tokio::task::spawn_blocking(move || {
        for b in &branches {
            assert!(r2.merge(b, "main").unwrap().conflicts.is_empty());
        }
        r2.head("main").unwrap()
    })
    .await
    .unwrap();
    // Keep collecting for a little while after the writers' last commits.
    while cycles.load(Ordering::Relaxed) < 6 {
        std::thread::sleep(Duration::from_millis(5));
    }
    stop.store(true, Ordering::Relaxed);
    gc.join().unwrap();
    let direct: u64 = writers.into_iter().map(|w| w.join().unwrap() as u64).sum();
    let (cycles, condemned) = (cycles.load(Ordering::Relaxed), condemned.load(Ordering::Relaxed));
    eprintln!("{cycles} sweeps condemned {condemned} objects; {direct} direct branches");
    assert!(condemned > 0, "the orphans are garbage");

    let check = |repo: &Repo| {
        assert_clean(repo);
        for b in repo.branches() {
            repo.log(&b.name, 0).unwrap();
            for (p, m) in repo.flat_tree(&b.head).unwrap() {
                repo.store().get_kind(&m.hash, ObjectKind::Blob).unwrap_or_else(|e| panic!("{}:{p}: {e}", b.name));
            }
        }
        for i in 0..ACTORS {
            assert!(repo.log(&format!("agent/{i}"), 0).unwrap().len() > COMMITS, "main may have moved before the branch was cut");
            for k in 0..5 {
                let j = COMMITS - 5 + k;
                let data = repo.read_file(&merged, &format!("agents/{i}/file{}.txt", j % 5)).unwrap();
                assert_eq!(data, format!("agent {i} commit {j}\n").into_bytes());
            }
        }
        assert_eq!(repo.read_file(&merged, "README.md").unwrap(), b"readme\n");
    };
    check(&repo);
    // Two more cycles collect everything that was young, still consistent.
    repo.gc(&GcOptions { aggressive: true, ..GcOptions::sweep() }).unwrap();
    repo.gc(&GcOptions { aggressive: true, ..GcOptions::sweep() }).unwrap();
    check(&repo);
    let ids: BTreeSet<ObjectId> = (0..3).map(|w| blob_id(&format!("orphan {w} 1"))).collect();
    assert!(ids.iter().all(|id| !repo.store().contains(id)), "early orphans collected");
    // An unmerged direct branch's commit is history of a deleted branch.
    let r = repo.gc(&GcOptions { oplog_retention: Some(Duration::ZERO), ..GcOptions::sweep() }).unwrap();
    assert!(r.oplog_compacted > 0 || condemned > 0);
    repo.gc(&GcOptions { oplog_retention: Some(Duration::ZERO), ..GcOptions::sweep() }).unwrap();
    assert!(!repo.store().contains(&blob_id("direct 0 1\n")), "deleted, unmerged: collected");
    check(&repo);
    let repo = reopen(repo);
    check(&repo);
}
