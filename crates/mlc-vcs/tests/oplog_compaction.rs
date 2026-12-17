//! Op-log retention compaction (VCS GC plan §2.6, milestone M2).
use mlc_protocol::{Author, ChangesetId};
use mlc_vcs::{Repo, RepoOptions};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn files(list: &[(&str, Option<&str>)]) -> Vec<(String, Option<Vec<u8>>)> {
    list.iter().map(|(p, c)| (p.to_string(), c.map(|s| s.as_bytes().to_vec()))).collect()
}

fn fast(dir: &Path) -> Repo {
    Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap()
}

/// `n` commits on `branch`, returning the new heads in order.
fn commits(repo: &Repo, branch: &str, n: usize) -> Vec<ChangesetId> {
    (0..n)
        .map(|i| {
            let c = format!("{branch} {i}");
            repo.commit_files(branch, &files(&[("f", Some(&c))]), Author::Human, &c).unwrap().id
        })
        .collect()
}

fn heads(repo: &Repo) -> Vec<(String, ChangesetId)> {
    repo.branches().into_iter().map(|b| (b.name, b.head)).collect()
}

fn far_future() -> SystemTime {
    SystemTime::now() + 365 * DAY
}

#[test]
fn defaults_are_30_days_and_50_entries() {
    let o = RepoOptions::default();
    assert_eq!(o.oplog_retention, 30 * DAY);
    assert_eq!(o.oplog_keep_per_branch, 50);
}

#[test]
fn keeps_last_k_per_branch_and_young_entries() {
    let t = tempfile::tempdir().unwrap();
    let repo = fast(t.path());
    repo.create_empty_branch("main", None).unwrap();
    repo.create_empty_branch("small", None).unwrap();
    let main_old = commits(&repo, "main", 120);
    let small = commits(&repo, "small", 10);
    repo.create_empty_branch("gone", None).unwrap();
    let gone = commits(&repo, "gone", 3);
    repo.delete_branch("gone").unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let boundary = SystemTime::now();
    std::thread::sleep(Duration::from_millis(30));
    let main_young = commits(&repo, "main", 5);

    // Nothing is older than the default 30 days: no rewrite at all.
    let log_before = fs::read(t.path().join("oplog")).unwrap();
    assert_eq!(repo.compact_oplog(SystemTime::now()).unwrap(), 0);
    assert_eq!(fs::read(t.path().join("oplog")).unwrap(), log_before);

    // Cutoff at `boundary`, floor 3: main keeps its 5 young moves (more than the
    // floor), small keeps its last 3, deleted "gone" keeps nothing.
    let retention = Duration::from_secs(3600);
    let dropped = repo.compact_oplog_with(boundary + retention, retention, 3).unwrap();
    // main: create + 120, small: create + 10 - 3, gone: create + 3 + delete.
    assert_eq!(dropped, 121 + 8 + 5);
    let main = repo.oplog(Some("main"), 0).unwrap();
    assert_eq!(main.len(), 5 + 1, "5 young moves + snapshot");
    assert_eq!(main[5].op, "snapshot");
    assert_eq!(main[5].new, *main_old.last().unwrap());
    assert_eq!(main[0].new, *main_young.last().unwrap());
    let sm = repo.oplog(Some("small"), 0).unwrap();
    assert_eq!(sm.len(), 3 + 1);
    assert_eq!(sm[2].old, small[6]);
    assert!(repo.oplog(Some("gone"), 0).unwrap().is_empty());
    assert_eq!(repo.head("main").unwrap(), *main_young.last().unwrap());
    assert_eq!(repo.head("small").unwrap(), small[9]);

    // GC roots (R2): only what the retained log references.
    let roots = repo.oplog_roots().unwrap();
    assert!(roots.contains(main_young.last().unwrap()));
    assert!(roots.contains(main_old.last().unwrap()));
    assert!(roots.contains(&small[6]));
    assert!(!roots.contains(&main_old[0]));
    assert!(!roots.contains(&small[5]));
    assert!(gone.iter().all(|g| !roots.contains(g)), "deleted branch history expired");
    assert!(!roots.contains(&ChangesetId::NULL));
    assert!(roots.windows(2).all(|w| w[0] < w[1]));

    // Everything old with the default floor of 50: main keeps exactly 50.
    let dropped = repo.compact_oplog(far_future()).unwrap();
    assert_eq!(dropped, 0, "main has 5 entries left, small 3: both under the floor");
    let more = commits(&repo, "main", 60);
    let dropped = repo.compact_oplog(far_future()).unwrap();
    assert_eq!(dropped, 5 + 60 - 50);
    let main = repo.oplog(Some("main"), 0).unwrap();
    assert_eq!(main.len(), 50 + 1);
    assert_eq!(main[49].new, more[10]);
    assert_eq!(repo.oplog(Some("small"), 0).unwrap().len(), 3 + 1);
}

#[test]
fn stale_refs_json_rebuilds_heads_after_compaction() {
    let t = tempfile::tempdir().unwrap();
    let expect;
    let owner = mlc_protocol::AgentId::new();
    {
        let repo = fast(t.path());
        repo.create_empty_branch("main", None).unwrap();
        commits(&repo, "main", 80);
        repo.create_branch("agent/x", "main", Some(owner)).unwrap();
        commits(&repo, "agent/x", 70);
        repo.create_branch("tmp", "main", None).unwrap();
        repo.delete_branch("tmp").unwrap();
        let old_refs = fs::read(t.path().join("refs.json")).unwrap();
        assert!(repo.compact_oplog(far_future()).unwrap() > 0);
        commits(&repo, "main", 3);
        commits(&repo, "agent/x", 200); // grows the new log past the old offset
        expect = heads(&repo);
        // Stale refs.json from before the compaction (old epoch and offset).
        fs::write(t.path().join("refs.json"), old_refs).unwrap();
    }
    {
        let repo = fast(t.path());
        assert_eq!(heads(&repo), expect);
        assert_eq!(repo.branch("agent/x").unwrap().owner, Some(owner));
        assert!(!repo.has_branch("tmp"));
    }
    // No refs.json at all.
    fs::remove_file(t.path().join("refs.json")).unwrap();
    {
        let repo = fast(t.path());
        assert_eq!(heads(&repo), expect);
        assert_eq!(repo.branch("agent/x").unwrap().owner, Some(owner));
    }
    // And the refs.json written by that open is used normally.
    let repo = fast(t.path());
    assert_eq!(heads(&repo), expect);
}

#[test]
fn undo_stops_at_snapshot() {
    let t = tempfile::tempdir().unwrap();
    let repo = fast(t.path());
    repo.create_empty_branch("main", None).unwrap();
    let c = commits(&repo, "main", 10);
    assert!(repo.compact_oplog_with(far_future(), DAY, 2).unwrap() > 0);
    assert_eq!(repo.undo("main").unwrap(), c[8]);
    assert_eq!(repo.undo("main").unwrap(), c[7]);
    let err = repo.undo("main").unwrap_err();
    assert!(matches!(err, mlc_vcs::VcsError::NothingToUndo(ref b) if b == "main"), "{err}");
    assert_eq!(repo.head("main").unwrap(), c[7]);
    // A branch with no retained entries cannot be undone at all.
    repo.create_empty_branch("side", None).unwrap();
    let s = commits(&repo, "side", 2);
    repo.compact_oplog_with(far_future(), DAY, 0).unwrap();
    assert_eq!(repo.oplog(Some("side"), 0).unwrap().len(), 1);
    assert!(repo.undo("side").is_err());
    assert_eq!(repo.head("side").unwrap(), s[1]);
    assert_eq!(repo.head("main").unwrap(), c[7]);
}

#[test]
fn crash_before_rename_leaves_old_log() {
    let t = tempfile::tempdir().unwrap();
    let (expect, log) = {
        let repo = fast(t.path());
        repo.create_empty_branch("main", None).unwrap();
        commits(&repo, "main", 60);
        (heads(&repo), fs::read(t.path().join("oplog")).unwrap())
    };
    // A compaction that wrote (and fsynced) its tmp file but died before the
    // rename: here a plausible compacted log with a bogus head.
    let bogus = format!(
        "{{\"seq\":0,\"op\":\"snapshot\",\"branch\":\"\",\"old\":\"{z}\",\"new\":\"{z}\",\"time_ms\":0,\
         \"description\":\"\",\"epoch\":1,\"branches\":{{\"main\":{{\"head\":\"{b}\"}}}}}}\n",
        z = ChangesetId::NULL.to_hex(),
        b = ChangesetId([7; 32]).to_hex()
    );
    let tmp = t.path().join("oplog.compact.tmp");
    fs::write(&tmp, bogus).unwrap();
    fs::remove_file(t.path().join("refs.json")).unwrap();
    let repo = fast(t.path());
    assert!(!tmp.exists(), "stale compaction tmp is removed on open");
    assert_eq!(fs::read(t.path().join("oplog")).unwrap(), log);
    assert_eq!(heads(&repo), expect);
    assert_eq!(repo.oplog(Some("main"), 0).unwrap().len(), 61);
    // A real compaction still works afterwards.
    assert_eq!(repo.compact_oplog(far_future()).unwrap(), 11);
    assert_eq!(heads(&repo), expect);
}

#[test]
fn concurrent_head_moves_during_compaction_are_not_lost() {
    concurrent_moves(false);
}

#[test]
fn concurrent_head_moves_during_compaction_are_not_lost_fsync() {
    concurrent_moves(true);
}

fn concurrent_moves(fsync: bool) {
    const THREADS: usize = 8;
    const MOVES: usize = 300;
    let t = tempfile::tempdir().unwrap();
    let expect: BTreeMap<String, ChangesetId>;
    let compactions;
    {
        let repo = Repo::open_with(t.path(), RepoOptions { fsync, ..Default::default() }).unwrap();
        repo.create_empty_branch("main", None).unwrap();
        let pool = commits(&repo, "main", 4);
        for i in 0..THREADS {
            repo.create_branch(&format!("b{i}"), "main", None).unwrap();
        }
        let done = AtomicBool::new(false);
        let (finals, n) = std::thread::scope(|s| {
            let compactor = s.spawn(|| {
                let mut n = 0usize;
                let mut dropped = 0usize;
                while !done.load(Ordering::Relaxed) {
                    // Aggressive policy so nearly every pass rewrites the log.
                    dropped += repo.compact_oplog_with(far_future(), Duration::ZERO, 1 + n % 3).unwrap();
                    n += 1;
                }
                (n, dropped)
            });
            let workers: Vec<_> = (0..THREADS)
                .map(|i| {
                    let repo = &repo;
                    let pool = &pool;
                    s.spawn(move || {
                        let name = format!("b{i}");
                        let mut last = ChangesetId::NULL;
                        for k in 0..MOVES {
                            last = if k % 10 == 9 {
                                let c = format!("{i}/{k}");
                                repo.commit_files(&name, &files(&[(&c, Some("x"))]), Author::Human, &c).unwrap().id
                            } else {
                                let to = pool[(i + k) % pool.len()];
                                repo.reset_branch(&name, to).unwrap();
                                to
                            };
                        }
                        (name, last)
                    })
                })
                .collect();
            let finals: BTreeMap<String, ChangesetId> = workers.into_iter().map(|w| w.join().unwrap()).collect();
            done.store(true, Ordering::Relaxed);
            (finals, compactor.join().unwrap())
        });
        compactions = n;
        println!("compaction passes: {}, entries dropped: {}", n.0, n.1);
        for (name, head) in &finals {
            assert_eq!(repo.head(name).unwrap(), *head, "{name} in memory");
            // The newest log entry of every branch is its last move.
            assert_eq!(repo.oplog(Some(name), 1).unwrap()[0].new, *head, "{name} in the log");
        }
        // One last compaction with nothing concurrent: at most 2 entries per
        // branch survive (an earlier floor-1 pass may have left just 1), the
        // snapshot is the boundary and the newest entry is still the head move.
        repo.compact_oplog_with(far_future(), Duration::ZERO, 2).unwrap();
        for (name, head) in &finals {
            let ents = repo.oplog(Some(name), 0).unwrap();
            assert!((2..=3).contains(&ents.len()), "{name}: {} entries", ents.len());
            assert_eq!(ents.last().unwrap().op, "snapshot");
            assert_eq!(ents[0].new, *head);
        }
        expect = finals;
    }
    assert!(compactions.0 > 0);
    for remove_refs in [false, true] {
        if remove_refs {
            fs::remove_file(t.path().join("refs.json")).unwrap();
        }
        let repo = fast(t.path());
        for (name, head) in &expect {
            assert_eq!(repo.head(name).unwrap(), *head, "{name} after reopen (refs.json removed: {remove_refs})");
        }
        assert_eq!(repo.branches().len(), THREADS + 1);
    }
}

/// Head-move (CAS) throughput: 8 branches × N resets in parallel.
/// `cargo test -p mlc-vcs --release --test oplog_compaction -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_cas_throughput() {
    const BRANCHES: usize = 8;
    const N: usize = 4000;
    for fsync in [false, true] {
        let t = tempfile::tempdir().unwrap();
        let repo = Repo::open_with(t.path(), RepoOptions { fsync, ..Default::default() }).unwrap();
        repo.create_empty_branch("main", None).unwrap();
        let a = repo.commit_files("main", &files(&[("f", Some("x"))]), Author::Human, "a").unwrap().id;
        for b in 0..BRANCHES {
            repo.create_branch(&format!("b{b}"), "main", None).unwrap();
        }
        let start = Instant::now();
        (0..BRANCHES).into_par_iter().for_each(|b| {
            let name = format!("b{b}");
            for i in 0..N {
                repo.reset_branch(&name, if i % 2 == 0 { ChangesetId::NULL } else { a }).unwrap();
            }
        });
        let el = start.elapsed();
        let n = (BRANCHES * N) as f64;
        println!("fsync={fsync}: {} head moves in {el:?}: {:.0} moves/s", BRANCHES * N, n / el.as_secs_f64());
        drop(repo);
    }
}

/// Compaction cost on a 100k-entry log (50 branches × 2000 moves).
/// `cargo test -p mlc-vcs --release --test oplog_compaction bench_compaction -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_compaction() {
    const BRANCHES: usize = 50;
    const N: usize = 2000;
    let t = tempfile::tempdir().unwrap();
    let repo = fast(t.path());
    repo.create_empty_branch("main", None).unwrap();
    let a = repo.commit_files("main", &files(&[("f", Some("x"))]), Author::Human, "a").unwrap().id;
    (0..BRANCHES).into_par_iter().for_each(|b| {
        let name = format!("b{b}");
        repo.create_branch(&name, "main", None).unwrap();
        for i in 0..N {
            repo.reset_branch(&name, if i % 2 == 0 { ChangesetId::NULL } else { a }).unwrap();
        }
    });
    let size = fs::metadata(t.path().join("oplog")).unwrap().len();
    let start = Instant::now();
    let dropped = repo.compact_oplog(far_future()).unwrap();
    let el = start.elapsed();
    let after = fs::metadata(t.path().join("oplog")).unwrap().len();
    println!("compacted {:.1} MB -> {:.1} KB, dropped {dropped} entries in {el:?}", size as f64 / 1e6, after as f64 / 1e3);
    let start = Instant::now();
    assert_eq!(repo.compact_oplog(far_future()).unwrap(), 0);
    println!("no-op compaction in {:?}", start.elapsed());
    let start = Instant::now();
    let roots = repo.oplog_roots().unwrap();
    println!("oplog_roots ({} ids) in {:?}", roots.len(), start.elapsed());
}
