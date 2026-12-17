//! GC milestones M0/M1: roots, parallel mark, dry-run reports and fsck.
//!
//! Generations (M1): an object becomes collectible only once it is below a
//! recorded watermark. Everything stored when the repository was opened is
//! below the implicit one, so these tests `reopen` to make fresh orphans old.

use mlc_protocol::{Author, ChangesetId};
use mlc_vcs::{Changeset, EntryKind, GcOptions, GcReport, ObjectId, ObjectKind, Repo, RepoOptions, Tree, TreeEntry};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

fn open(dir: &Path) -> Repo {
    Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap()
}

/// Drop every handle and open again (a fresh instance: nothing written yet).
fn reopen(repo: Repo) -> Repo {
    let dir = repo.dir().to_path_buf();
    drop(repo);
    let repo = open(&dir);
    assert_eq!(repo.store().stats().bytes_written, 0, "another handle kept the old instance alive");
    repo
}

fn dry(repo: &Repo) -> GcReport {
    repo.gc(&GcOptions::dry_run()).unwrap()
}

fn candidates(repo: &Repo) -> BTreeSet<ObjectId> {
    repo.gc_candidates(&GcOptions::default()).unwrap().into_iter().collect()
}

fn blob(repo: &Repo, s: &str) -> ObjectId {
    repo.store().put(ObjectKind::Blob, s.as_bytes()).unwrap()
}

fn tree(repo: &Repo, entries: &[(&str, EntryKind, ObjectId)]) -> ObjectId {
    let mut entries: Vec<TreeEntry> =
        entries.iter().map(|(n, k, h)| TreeEntry { name: n.to_string(), kind: *k, hash: *h, exec: false, version: None }).collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    repo.store().put(ObjectKind::Tree, &Tree { entries }.encode()).unwrap()
}

fn cs(repo: &Repo, parents: &[ObjectId], tree: ObjectId, msg: &str) -> ObjectId {
    let c = Changeset {
        parents: parents.iter().map(|p| ChangesetId::from(*p)).collect(),
        tree,
        author: "human".into(),
        branch: "synthetic".into(),
        message: msg.into(),
        time_ms: 1,
        generation: parents.len() as u64 + 1,
        files_changed: 0,
        conflicts: vec![],
    };
    repo.store().put(ObjectKind::Changeset, &c.encode()).unwrap()
}

fn commit(repo: &Repo, branch: &str, path: &str, content: &str) -> ChangesetId {
    repo.commit_files(branch, &[(path.to_string(), Some(content.as_bytes().to_vec()))], Author::Human, "c").unwrap().id
}

fn seed(repo: &Repo) {
    repo.create_empty_branch("main", None).unwrap();
    commit(repo, "main", "README.md", "readme\n");
    commit(repo, "main", "src/lib.rs", "pub fn a() {}\n");
    commit(repo, "main", "src/util/mod.rs", "// util\n");
}

fn assert_clean(repo: &Repo) -> mlc_vcs::FsckReport {
    let f = repo.fsck().unwrap();
    assert!(f.missing.is_empty() && f.corrupt.is_empty(), "{f:?}");
    assert_eq!(f.verified, f.reachable);
    f
}

#[test]
fn fresh_repo() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    let f = assert_clean(&repo);
    assert_eq!(f.reachable, 0);
    let r = dry(&repo);
    assert!(r.dry_run);
    assert_eq!((r.objects, r.marked, r.condemned, r.missing, r.bytes_freed), (0, 0, 0, 0, 0));
    assert_eq!(r.cycle, 1);
    // An empty branch (NULL head) is not a dangling reference.
    repo.create_empty_branch("main", None).unwrap();
    assert_eq!(dry(&repo).missing, 0);
    assert_eq!(assert_clean(&repo).reachable, 0);
}

#[test]
fn default_is_a_dry_run_and_a_sweep_runs_on_a_fresh_repo() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    assert!(GcOptions::default().dry_run, "default must never delete");
    assert!(!GcOptions::sweep().dry_run);
    let r = repo.gc(&GcOptions::sweep()).unwrap();
    assert!(!r.dry_run);
    assert_eq!((r.cycle, r.objects, r.condemned, r.segments_in, r.segments_out), (1, 0, 0, 0, 0));
}

#[test]
fn committed_history_is_fully_reachable() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    seed(&repo);
    let f = assert_clean(&repo);
    let r = dry(&repo);
    assert_eq!(r.objects, repo.store().len() as u64);
    assert_eq!(r.marked, r.objects);
    assert_eq!(r.condemned, 0);
    assert_eq!(r.bytes_freed, 0);
    assert_eq!(r.missing, 0);
    assert_eq!(f.reachable, r.marked);
    assert_eq!((r.segments_in, r.segments_out), (0, 0), "one fully live segment: nothing to repack");
}

#[test]
fn orphans_are_candidates_deleted_branches_are_kept_by_the_oplog() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    seed(&repo);
    let main_head = repo.head("main").unwrap();
    repo.create_branch("feature", "main", None).unwrap();
    let f1 = commit(&repo, "feature", "feature.rs", "only on the feature branch\n");
    let f2 = commit(&repo, "feature", "feature.rs", "only on the feature branch, v2\n");
    repo.delete_branch("feature").unwrap();
    // Every changeset in the op log is a root until retention compacts it away.
    assert!(candidates(&repo).is_empty());
    assert_eq!(dry(&repo).condemned, 0);

    // Orphans (e.g. what a lost CAS race leaves behind) are candidates.
    let ob = blob(&repo, "orphan blob");
    let ot = tree(&repo, &[("o", EntryKind::File, ob)]);
    let oc = cs(&repo, &[main_head.into()], ot, "orphan changeset");
    // Young: a writer of this process may still publish them (generations).
    assert!(candidates(&repo).is_empty());
    let repo = reopen(repo);
    assert_eq!(candidates(&repo), BTreeSet::from([ob, ot, oc]));
    let r = dry(&repo);
    assert_eq!(r.condemned, 3);
    assert_eq!(r.marked + 3, r.objects);
    assert!(r.bytes_freed > 3 * 37, "header bytes alone are 37 per record");
    // A dry run changes nothing.
    let again = dry(&repo);
    assert_eq!(GcReport { mark_ms: 0, total_ms: 0, ..again }, GcReport { mark_ms: 0, total_ms: 0, ..r.clone() });
    assert_eq!(repo.store().len() as u64, r.objects);

    // Once the op log is compacted (M2), the deleted branch's history is no
    // longer protected — but main's is.
    repo.compact_oplog_with(SystemTime::now() + Duration::from_secs(60), Duration::ZERO, 0).unwrap();
    let c = candidates(&repo);
    assert!(c.contains(&f1.into()) && c.contains(&f2.into()), "deleted branch history must be collectible");
    assert!(c.contains(&ob) && c.contains(&ot) && c.contains(&oc));
    assert!(!c.contains(&main_head.into()));
    for f in repo.flat_tree(&main_head).unwrap().values() {
        assert!(!c.contains(&f.hash));
    }
    // Blobs shared between feature and main stay (feature.rs blobs do not).
    let fb = ObjectId::compute(ObjectKind::Blob, b"only on the feature branch\n");
    assert!(c.contains(&fb));
    assert_clean(&repo);
}

#[test]
fn synthetic_dags_diamonds_chains_shared_subtrees() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    // Shared subtree referenced from several trees and depths.
    let shared_blob = blob(&repo, "shared");
    let leaf = tree(&repo, &[("s", EntryKind::File, shared_blob)]);
    let mid = tree(&repo, &[("leaf", EntryKind::Dir, leaf), ("m", EntryKind::File, blob(&repo, "mid"))]);
    let ta = tree(&repo, &[("mid", EntryKind::Dir, mid), ("a", EntryKind::File, blob(&repo, "a"))]);
    let tb = tree(&repo, &[("leaf2", EntryKind::Dir, leaf), ("b", EntryKind::File, blob(&repo, "b"))]);
    // Diamond: base -> (left, right) -> merge
    let base = cs(&repo, &[], ta, "base");
    let left = cs(&repo, &[base], tb, "left");
    let right = cs(&repo, &[base], ta, "right");
    let merge = cs(&repo, &[left, right], tb, "merge");
    // Deep chain on top of the merge.
    let mut head = merge;
    let mut chain = Vec::new();
    for i in 0..500 {
        let t = tree(&repo, &[("n", EntryKind::File, blob(&repo, &format!("chain {i}"))), ("shared", EntryKind::Dir, mid)]);
        head = cs(&repo, &[head], t, &format!("c{i}"));
        chain.push(head);
    }
    // A second diamond hanging off the middle of the chain, unreferenced.
    let side_l = cs(&repo, &[chain[250]], tb, "side l");
    let side_r = cs(&repo, &[chain[250]], ta, "side r");
    let side_m = cs(&repo, &[side_l, side_r], ta, "side merge");

    repo.create_branch("syn", &ChangesetId::from(head).to_hex(), None).unwrap();
    assert!(candidates(&repo).is_empty(), "young");
    let repo = reopen(repo);
    assert_eq!(candidates(&repo), BTreeSet::from([side_l, side_r, side_m]));
    let f = assert_clean(&repo);
    assert_eq!(f.reachable, dry(&repo).marked);

    // Moving the head to the side diamond would strand the top of the chain,
    // but the op log still remembers the old head, so nothing is condemned
    // (and the reset registered side_m with the barrier on top).
    repo.reset_branch("syn", side_m.into()).unwrap();
    assert!(candidates(&repo).is_empty());
}

#[test]
fn missing_references_are_counted_not_fatal() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    let ghost = ObjectId::compute(ObjectKind::Blob, b"never stored");
    let tr = tree(&repo, &[("ghost", EntryKind::File, ghost)]);
    let c = cs(&repo, &[], tr, "dangling");
    repo.create_branch("d", &ChangesetId::from(c).to_hex(), None).unwrap();
    let r = dry(&repo);
    assert_eq!((r.missing, r.marked, r.condemned), (1, 2, 0));
    let f = repo.fsck().unwrap();
    assert_eq!(f.missing, vec![ghost.to_hex()]);
    assert!(f.corrupt.is_empty());
}

#[test]
fn pins_and_extra_roots() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    seed(&repo);
    let a = blob(&repo, "pinned");
    let tr = tree(&repo, &[("p", EntryKind::File, a)]);
    let extra = blob(&repo, "extra root");
    let repo = reopen(repo);
    assert_eq!(candidates(&repo), BTreeSet::from([a, tr, extra]));

    let p1 = repo.pin(tr);
    let p2 = repo.clone().pin(tr); // another handle of the same repo shares pins
    assert_eq!(p1.id(), tr);
    assert_eq!(candidates(&repo), BTreeSet::from([extra]), "a pin protects what it reaches");
    drop(p1);
    assert_eq!(candidates(&repo), BTreeSet::from([extra]), "pins are reference counted");
    drop(p2);
    assert_eq!(candidates(&repo), BTreeSet::from([a, tr, extra]));

    let opts = GcOptions { extra_roots: Some(Arc::new(move || vec![extra, ObjectId([7; 32])])), ..Default::default() };
    assert_eq!(repo.gc_candidates(&opts).unwrap(), {
        let mut v = vec![a, tr];
        v.sort();
        v
    });
    let r = repo.gc(&opts).unwrap();
    assert_eq!((r.condemned, r.missing), (2, 1), "unknown extra roots count as missing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_trash_and_base_are_roots() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(&t.path().join("vcs"));
    seed(&repo);
    repo.create_branch("agent/a", "main", None).unwrap();
    let wd = t.path().join("work");
    let ws = repo.workspace("agent/a", &wd).await.unwrap();
    // An uncommitted file: after delete_file only the trash references its blob.
    std::fs::write(wd.join("scratch.txt"), "scratch, never committed\n").unwrap();
    let id = ObjectId::compute(ObjectKind::Blob, b"scratch, never committed\n");
    ws.delete_file("scratch.txt").await.unwrap();
    assert!(repo.store().contains(&id));
    let r = repo.clone();
    let c = tokio::task::spawn_blocking(move || candidates(&r)).await.unwrap();
    assert!(!c.contains(&id), "trash blobs are roots");
    assert!(c.is_empty(), "{c:?}");
    ws.restore("scratch.txt", None).await.unwrap();
    ws.close().await.unwrap();
    // The blob is young until the repository is reopened (generations). The
    // actor task may still hold a handle for a moment after `close`.
    let dir = repo.dir().to_path_buf();
    drop(repo);
    let repo = loop {
        let r = open(&dir);
        if r.store().stats().bytes_written == 0 {
            break r;
        }
        drop(r);
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let r = repo.clone();
    let c = tokio::task::spawn_blocking(move || candidates(&r)).await.unwrap();
    assert_eq!(c, BTreeSet::from([id]), "restored: no longer in the trash");
    // An unreadable state file is ignored (the actor ignores it too).
    std::fs::write(repo.dir().join("workspaces/zzzz.state"), b"\xc1 not msgpack").unwrap();
    let r = repo.clone();
    tokio::task::spawn_blocking(move || {
        r.gc(&GcOptions::dry_run()).unwrap();
        assert_clean(&r);
    })
    .await
    .unwrap();
}

/// Find `needle` exactly once across the store's segment files.
fn locate(objects: &Path, needle: &[u8]) -> (std::path::PathBuf, usize) {
    let mut hits = Vec::new();
    for e in std::fs::read_dir(objects).unwrap() {
        let p = e.unwrap().path();
        if !p.file_name().unwrap().to_string_lossy().starts_with("seg-") {
            continue;
        }
        let data = std::fs::read(&p).unwrap();
        for (i, w) in data.windows(needle.len()).enumerate() {
            if w == needle {
                hits.push((p.clone(), i));
            }
        }
    }
    assert_eq!(hits.len(), 1, "needle must be unique");
    hits.pop().unwrap()
}

fn flip(path: &Path, at: usize, to: u8) {
    let mut d = std::fs::read(path).unwrap();
    d[at] = to;
    std::fs::write(path, d).unwrap();
}

#[test]
fn fsck_detects_a_corrupted_segment_byte() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("vcs");
    let content = "corrupt me, please"; // < 64 bytes: stored raw
    let (blob_id, before) = {
        let repo = open(&dir);
        seed(&repo);
        commit(&repo, "main", "victim.txt", content);
        let f = assert_clean(&repo);
        (ObjectId::compute(ObjectKind::Blob, content.as_bytes()), f)
    }; // dropped: index checkpointed, mmaps released
    let (seg, at) = locate(&dir.join("objects"), content.as_bytes());
    flip(&seg, at, b'C');
    let repo = open(&dir);
    let f = repo.fsck().unwrap();
    assert_eq!(f.corrupt, vec![blob_id.to_hex()]);
    assert!(f.missing.is_empty());
    assert_eq!(f.reachable, before.reachable);
    assert_eq!(f.verified, before.reachable - 1);
    // GC never reads blobs: the dry run still works and keeps everything.
    let r = dry(&repo);
    assert_eq!((r.condemned, r.marked), (0, before.reachable));
}

#[test]
fn undecodable_tree_aborts_gc_and_is_reported_by_fsck() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("vcs");
    let (tr, below, c) = {
        let repo = open(&dir);
        let below = blob(&repo, "below the broken tree");
        let tr = tree(&repo, &[("x", EntryKind::File, below)]);
        let c = cs(&repo, &[], tr, "root");
        repo.create_branch("b", &ChangesetId::from(c).to_hex(), None).unwrap();
        assert_clean(&repo);
        (tr, below, c)
    };
    let body = Tree {
        entries: vec![TreeEntry { name: "x".into(), kind: EntryKind::File, hash: below, exec: false, version: None }],
    }
    .encode();
    assert!(body.len() < 64, "small tree is stored raw");
    let (seg, at) = locate(&dir.join("objects"), &body);
    flip(&seg, at, 0xc1); // msgpack "never used" byte: undecodable
    let repo = open(&dir);
    let e = repo.gc(&GcOptions::dry_run()).unwrap_err().to_string();
    assert!(e.contains("gc aborted") && e.contains(&tr.to_hex()), "{e}");
    assert!(repo.gc_candidates(&GcOptions::default()).is_err(), "unsure: keep everything");
    let f = repo.fsck().unwrap();
    assert_eq!(f.corrupt, vec![tr.to_hex()]);
    assert_eq!(f.reachable, 2, "the changeset and the tree; the blob below is unknown");
    assert_eq!(f.verified, 1);
    let _ = c;
}

#[test]
fn dry_run_concurrent_with_writers() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    seed(&repo);
    let repo = reopen(repo); // seed objects are old, the writers' are young
    for i in 0..4 {
        repo.create_branch(&format!("w{i}"), "main", None).unwrap();
    }
    std::thread::scope(|s| {
        for i in 0..4 {
            let repo = repo.clone();
            s.spawn(move || {
                for j in 0..40 {
                    commit(&repo, &format!("w{i}"), &format!("f{}.txt", j % 5), &format!("{i}/{j}"));
                }
            });
        }
        let repo = repo.clone();
        s.spawn(move || {
            for _ in 0..20 {
                // In-flight commits (put done, CAS not yet) are young, and old
                // objects they reuse are reached through the barrier: nothing
                // may be condemned (M0 could not promise this) or missing.
                let r = repo.gc(&GcOptions { yield_to_porcelain: false, ..GcOptions::dry_run() }).unwrap();
                assert_eq!((r.missing, r.condemned), (0, 0));
                assert!(r.marked <= r.objects);
            }
        });
    });
    let f = assert_clean(&repo);
    assert_eq!(f.reachable, repo.store().len() as u64);
    assert_eq!(dry(&repo).condemned, 0, "quiescent, no CAS races: no orphans");
}

/// `cargo test -p mlc-vcs --release --test gc_mark -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_mark_and_fsck() {
    use std::time::Instant;
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    // 200k files in 200 directories, then 5000 single-file commits.
    let start = Instant::now();
    for d in 0..200 {
        let changes: Vec<(String, Option<Vec<u8>>)> = (0..1000)
            .map(|f| (format!("dir{d:03}/sub{}/file{f:04}.rs", f % 10), Some(format!("// {d}/{f}\nfn f() {{}}\n").into_bytes())))
            .collect();
        repo.commit_files("main", &changes, Author::Human, "bulk").unwrap();
    }
    for i in 0..5000 {
        commit(&repo, "main", &format!("dir{:03}/sub{}/file{:04}.rs", i % 200, i % 10, i % 1000), &format!("edit {i}"));
    }
    println!("setup: {} objects in {:?}", repo.store().len(), start.elapsed());
    for _ in 0..3 {
        let start = Instant::now();
        let r = dry(&repo);
        println!(
            "gc dry run: {} objects, {} marked, {} condemned, mark {} ms, total {:?}",
            r.objects,
            r.marked,
            r.condemned,
            r.mark_ms,
            start.elapsed()
        );
    }
    let start = Instant::now();
    let f = repo.fsck().unwrap();
    println!("fsck: {} reachable, {} verified in {:?}", f.reachable, f.verified, start.elapsed());
    assert!(f.corrupt.is_empty() && f.missing.is_empty());

    // M3: a real sweep. Half of the files were only ever on a branch that is
    // deleted and aged out of the op log; every segment is sealed (reopen).
    repo.create_branch("wide", "main", None).unwrap();
    for d in 0..100 {
        let changes: Vec<(String, Option<Vec<u8>>)> =
            (0..1000).map(|f| (format!("wide{d:03}/file{f:04}.rs"), Some(format!("// wide {d}/{f}\n").into_bytes()))).collect();
        repo.commit_files("wide", &changes, Author::Human, "wide").unwrap();
    }
    repo.delete_branch("wide").unwrap();
    let dir = repo.dir().to_path_buf();
    drop(repo);
    let repo = open(&dir);
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(40 * 86_400);
    for aggressive in [false, true] {
        let start = Instant::now();
        let r = repo.gc(&GcOptions { aggressive, now: Some(later), ..GcOptions::sweep() }).unwrap();
        println!(
            "gc sweep (aggressive {aggressive}): {} objects, {} condemned, {} -> {} segments, {:.1} MB freed, \
             {:.1} MB cruft, mark {} ms, total {:?}",
            r.objects,
            r.condemned,
            r.segments_in,
            r.segments_out,
            r.bytes_freed as f64 / 1e6,
            r.cruft_bytes as f64 / 1e6,
            r.mark_ms,
            start.elapsed()
        );
    }
    let start = Instant::now();
    let f = repo.fsck().unwrap();
    println!("fsck after sweep: {} reachable in {:?}", f.reachable, start.elapsed());
    assert!(f.corrupt.is_empty() && f.missing.is_empty());
    let start = Instant::now();
    drop(repo);
    let repo = open(&dir);
    println!("checkpoint + reopen after sweep: {:?}, {} objects", start.elapsed(), repo.store().len());
}
