//! GC milestone M1 through the public API: checkpoint v2, open-time cleanup,
//! generations and the barrier across reopen.

use mlc_protocol::Author;
use mlc_vcs::{GcOptions, ObjectId, ObjectKind, Repo, RepoOptions};
use std::collections::BTreeSet;
use std::path::Path;

fn open(dir: &Path) -> Repo {
    Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap()
}

fn reopen(repo: Repo) -> Repo {
    let dir = repo.dir().to_path_buf();
    drop(repo); // checkpoints the index
    let repo = open(&dir);
    assert_eq!(repo.store().stats().bytes_written, 0, "fresh instance");
    repo
}

fn candidates(repo: &Repo) -> BTreeSet<ObjectId> {
    repo.gc_candidates(&GcOptions::default()).unwrap().into_iter().collect()
}

fn commit(repo: &Repo, branch: &str, path: &str, content: &str) {
    repo.commit_files(branch, &[(path.to_string(), Some(content.as_bytes().to_vec()))], Author::Human, "c").unwrap();
}

#[test]
fn reopen_is_consistent() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    for i in 0..20 {
        commit(&repo, "main", &format!("f{}.txt", i % 4), &format!("v{i}"));
    }
    repo.create_branch("side", "main", None).unwrap();
    for i in 0..5 {
        commit(&repo, "side", "side.txt", &format!("s{i}"));
    }
    let orphans: BTreeSet<ObjectId> =
        (0..3).map(|i| repo.store().put(ObjectKind::Blob, format!("orphan {i}").as_bytes()).unwrap()).collect();
    assert!(candidates(&repo).is_empty(), "young");
    let heads = repo.branches();
    let n = repo.store().len();
    let fsck = repo.fsck().unwrap();

    let repo = reopen(repo);
    let ckpt = std::fs::read(repo.dir().join("objects/index.ckpt")).unwrap();
    assert_eq!(&ckpt[..8], b"MLCIDX02");
    assert_eq!(repo.store().len(), n);
    assert_eq!(repo.branches(), heads);
    assert_eq!(repo.fsck().unwrap(), fsck);
    assert_eq!(candidates(&repo), orphans, "old after reopen");
    let r1 = repo.gc(&GcOptions::dry_run()).unwrap();
    assert_eq!((r1.condemned, r1.cycle), (3, 1));

    // Leftovers of an interrupted repack and a cruft directory are ignored;
    // the tmp file is removed.
    let objects = repo.dir().join("objects");
    std::fs::create_dir_all(objects.join("cruft")).unwrap();
    let seg = std::fs::read_dir(&objects)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().starts_with("seg-"))
        .unwrap()
        .path();
    std::fs::copy(&seg, objects.join("cruft/1-copy")).unwrap();
    std::fs::copy(&seg, objects.join(".gc-tmp-1-0")).unwrap();
    let segments = repo.store().stats().segments;

    let repo = reopen(repo);
    assert!(!objects.join(".gc-tmp-1-0").exists());
    assert!(objects.join("cruft/1-copy").exists());
    assert_eq!(repo.store().stats().segments, segments);
    assert_eq!(repo.store().len(), n);
    assert_eq!(candidates(&repo), orphans);
    let r2 = repo.gc(&GcOptions::dry_run()).unwrap();
    assert_eq!((r2.objects, r2.marked, r2.condemned, r2.bytes_freed), (r1.objects, r1.marked, r1.condemned, r1.bytes_freed));

    // A dedup hit on an old orphan registers it with the barrier.
    let o = *orphans.iter().next().unwrap();
    assert!(repo.store().touch(&o));
    assert!(!candidates(&repo).contains(&o));
    // New writes after the reopen are young, whatever they reference.
    commit(&repo, "main", "late.txt", "late");
    let _ = repo.store().put(ObjectKind::Blob, b"young orphan").unwrap();
    assert_eq!(candidates(&repo).len(), 2);
}

#[test]
fn concurrent_commits_and_dry_runs_keep_history_intact() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    commit(&repo, "main", "base.txt", "base");
    // Old orphans whose content the writers will commit again (dedup hits).
    for i in 0..8 {
        repo.store().put(ObjectKind::Blob, format!("recycled {i}").as_bytes()).unwrap();
    }
    let repo = reopen(repo);
    assert_eq!(candidates(&repo).len(), 8);
    for i in 0..4 {
        repo.create_branch(&format!("w{i}"), "main", None).unwrap();
    }
    std::thread::scope(|s| {
        for i in 0..4 {
            let repo = repo.clone();
            s.spawn(move || {
                for j in 0..30 {
                    commit(&repo, &format!("w{i}"), &format!("f{}.txt", j % 3), &format!("recycled {}", (i + j) % 8));
                }
            });
        }
        let repo = repo.clone();
        s.spawn(move || {
            for _ in 0..15 {
                let r = repo.gc(&GcOptions { yield_to_porcelain: false, ..GcOptions::dry_run() }).unwrap();
                assert_eq!(r.missing, 0);
                assert!(r.condemned <= 8);
            }
        });
    });
    let f = repo.fsck().unwrap();
    assert!(f.missing.is_empty() && f.corrupt.is_empty());
    assert!(candidates(&repo).is_empty(), "every recycled blob is committed (and was logged as a hit)");
}
