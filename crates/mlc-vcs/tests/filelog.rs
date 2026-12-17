//! Per-file history (F0, `docs/VCS_FINGERPRINT_PLAN.md` §2): file versions
//! written by every write path, rename carry, pre-version repositories,
//! per-file common ancestors (criss-cross, renames, delete + re-add) and GC.

use mlc_protocol::{Author, ChangesetId};
use mlc_vcs::{
    Changeset, EntryKind, FileVersion, GcOptions, ObjectId, ObjectKind, Repo, RepoOptions, Tree, TreeEntry, change_key,
};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn open(dir: &Path) -> Repo {
    Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap()
}

fn reopen(repo: Repo) -> Repo {
    let dir = repo.dir().to_path_buf();
    drop(repo);
    open(&dir)
}

fn commit(repo: &Repo, branch: &str, path: &str, content: &str) -> ChangesetId {
    repo.commit_files(branch, &[(path.to_string(), Some(content.as_bytes().to_vec()))], Author::Human, "c").unwrap().id
}

fn change(repo: &Repo, branch: &str, changes: &[(&str, Option<&str>)], moves: &[(&str, &str)]) -> ChangesetId {
    let changes: Vec<(String, Option<Vec<u8>>)> =
        changes.iter().map(|(p, c)| (p.to_string(), c.map(|c| c.as_bytes().to_vec()))).collect();
    let moves: Vec<(String, String)> = moves.iter().map(|(f, t)| (f.to_string(), t.to_string())).collect();
    repo.commit_changes(branch, &changes, &moves, Author::Human, "change").unwrap().id
}

/// The version of `path` at `cs` (it must exist).
fn ver(repo: &Repo, cs: &ChangesetId, path: &str) -> ObjectId {
    repo.file_version_at(cs, path).unwrap().unwrap_or_else(|| panic!("no {path} at {}", cs.short()))
}

fn fv(repo: &Repo, v: &ObjectId) -> FileVersion {
    repo.file_version(v).unwrap()
}

fn blob_id(s: &str) -> ObjectId {
    ObjectId::compute(ObjectKind::Blob, s.as_bytes())
}

fn write(root: &Path, rel: &str, data: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn assert_clean(repo: &Repo) {
    let f = repo.fsck().unwrap();
    assert!(f.missing.is_empty() && f.corrupt.is_empty(), "{f:?}");
    assert_eq!(f.verified, f.reachable);
}

#[test]
fn commits_write_versions_that_follow_each_file() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    let c1 = commit(&repo, "main", "f.txt", "a\n");
    let v1 = ver(&repo, &c1, "f.txt");
    let r1 = fv(&repo, &v1);
    assert_eq!((r1.fingerprint, r1.parents.len(), r1.generation), (blob_id("a\n"), 0, 1));
    assert_eq!(r1.change, repo.store().get_kind(&c1.into(), ObjectKind::Changeset).map(|b| {
        Changeset::decode(&b).unwrap().change_key()
    }).unwrap());
    assert_eq!(repo.file_version_change(&c1, &v1).unwrap(), Some(c1));

    // Another file changes: this one keeps its version.
    let c2 = commit(&repo, "main", "g.txt", "x\n");
    assert_eq!(ver(&repo, &c2, "f.txt"), v1);

    // An edit derives a new version from the old one.
    let c3 = commit(&repo, "main", "f.txt", "b\n");
    let v3 = ver(&repo, &c3, "f.txt");
    let r3 = fv(&repo, &v3);
    assert_eq!((r3.parents.as_slice(), r3.generation, r3.fingerprint), (&[v1][..], 2, blob_id("b\n")));
    assert_eq!(repo.file_version_change(&c3, &v3).unwrap(), Some(c3));
    assert_eq!(repo.file_version_change(&c3, &v1).unwrap(), Some(c1), "found further back in history");
    assert_eq!(repo.file_version_change(&c1, &v3).unwrap(), None, "not in that history");

    // Rewriting the same contents is no new version (and no new tree).
    let c4 = commit(&repo, "main", "f.txt", "b\n");
    assert_eq!(ver(&repo, &c4, "f.txt"), v3);
    assert_eq!(repo.changeset(&c4).unwrap().files_changed, 0);
    assert_eq!(repo.flat_tree(&c4).unwrap(), repo.flat_tree(&c3).unwrap());

    assert!(repo.file_is_ancestor(&v1, &v3).unwrap());
    assert!(!repo.file_is_ancestor(&v3, &v1).unwrap());
    assert_eq!(repo.file_ancestor(&v1, &v3).unwrap(), Some(v1));
    assert_eq!(repo.file_version_at(&c4, "nope.txt").unwrap(), None);
    assert_eq!(repo.flat_tree(&c4).unwrap()["f.txt"].version, Some(v3));
    // Diffs only show contents: the version is not a change.
    assert!(repo.diff(&c4).unwrap().is_empty());
    assert_clean(&repo);
}

/// A repository written before file versions existed: trees whose entries
/// carry no version (the old 4-field encoding).
fn legacy_repo(repo: &Repo) -> ChangesetId {
    let store = repo.store();
    let lib = store.put(ObjectKind::Blob, b"legacy lib\n").unwrap();
    let readme = store.put(ObjectKind::Blob, b"legacy readme\n").unwrap();
    let file = |name: &str, hash| TreeEntry { name: name.into(), kind: EntryKind::File, hash, exec: false, version: None };
    let src = store.put(ObjectKind::Tree, &Tree { entries: vec![file("lib.rs", lib)] }.encode()).unwrap();
    let root = Tree {
        entries: vec![
            file("README", readme),
            TreeEntry { name: "src".into(), kind: EntryKind::Dir, hash: src, exec: false, version: None },
        ],
    };
    let root = store.put(ObjectKind::Tree, &root.encode()).unwrap();
    let cs = Changeset {
        parents: vec![],
        tree: root,
        author: "human".into(),
        branch: "main".into(),
        message: "old".into(),
        time_ms: 1,
        generation: 1,
        files_changed: 2,
        conflicts: vec![],
    };
    let id: ChangesetId = store.put(ObjectKind::Changeset, &cs.encode()).unwrap().into();
    repo.create_empty_branch("main", None).unwrap();
    repo.reset_branch("main", id).unwrap();
    id
}

#[test]
fn pre_version_trees_read_as_parentless_versions_and_start_history_on_first_touch() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    let old = legacy_repo(&repo);
    let lib_root = FileVersion::root(blob_id("legacy lib\n")).id();
    let readme_root = FileVersion::root(blob_id("legacy readme\n")).id();
    assert_eq!(ver(&repo, &old, "src/lib.rs"), lib_root);
    assert!(!repo.store().contains(&lib_root), "read as a root version, not stored");
    assert_eq!(repo.flat_tree(&old).unwrap()["src/lib.rs"].version, None);
    assert_eq!(repo.file_version_change(&old, &lib_root).unwrap(), None);
    assert_clean(&repo);

    // Two branches edit the pre-version file: both histories start at its root.
    repo.create_branch("a", "main", None).unwrap();
    repo.create_branch("b", "main", None).unwrap();
    let a = commit(&repo, "a", "src/lib.rs", "legacy lib\nfrom a\n");
    let b = commit(&repo, "b", "src/lib.rs", "from b\nlegacy lib\n");
    let (va, vb) = (ver(&repo, &a, "src/lib.rs"), ver(&repo, &b, "src/lib.rs"));
    assert_eq!(fv(&repo, &va).parents, vec![lib_root]);
    assert_eq!(fv(&repo, &va).generation, 2);
    assert!(repo.store().contains(&lib_root), "stored once something derives from it");
    assert_eq!(fv(&repo, &lib_root), FileVersion::root(blob_id("legacy lib\n")));
    assert_eq!(repo.file_ancestor(&va, &vb).unwrap(), Some(lib_root));
    // Untouched pre-version files stay as they were.
    assert_eq!(repo.flat_tree(&a).unwrap()["README"].version, None);
    assert_eq!(ver(&repo, &a, "README"), readme_root);

    // Merges work across the old and new formats (non-overlapping edits).
    repo.merge("a", "main").unwrap();
    let m = repo.merge("b", "main").unwrap();
    assert!(m.conflicts.is_empty(), "{m:?}");
    assert_eq!(repo.read_file(&m.head, "src/lib.rs").unwrap(), b"from b\nlegacy lib\nfrom a\n");
    let vm = ver(&repo, &m.head, "src/lib.rs");
    assert_eq!(fv(&repo, &vm).parents, vec![va, vb]);
    assert_eq!(repo.file_version_change(&m.head, &vm).unwrap(), Some(m.head));
    assert_clean(&repo);

    // GC keeps all of it; reopening changes nothing.
    let repo = reopen(repo);
    let later = SystemTime::now() + 40 * DAY;
    repo.gc(&GcOptions { now: Some(later), ..GcOptions::sweep() }).unwrap();
    repo.gc(&GcOptions { now: Some(later), ..GcOptions::sweep() }).unwrap();
    assert!(repo.store().contains(&lib_root) && repo.store().contains(&va));
    assert_eq!(repo.read_file(&old, "README").unwrap(), b"legacy readme\n");
    assert_clean(&repo);
}

#[test]
fn moves_carry_history_detected_by_contents_or_given_explicitly() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    let c1 = change(&repo, "main", &[("a.txt", Some("same\n")), ("other.txt", Some("o\n"))], &[]);
    let va = ver(&repo, &c1, "a.txt");

    // Exact move: the deleted file's contents reappear at a new path.
    let c2 = change(&repo, "main", &[("a.txt", None), ("b.txt", Some("same\n"))], &[]);
    let vb = ver(&repo, &c2, "b.txt");
    assert_ne!(vb, va, "the move is a change of its own");
    assert_eq!(fv(&repo, &vb).parents, vec![va]);
    assert_eq!(fv(&repo, &vb).fingerprint, fv(&repo, &va).fingerprint);
    assert_eq!(repo.file_version_change(&c2, &vb).unwrap(), Some(c2));

    // Moved and edited without saying so: a new history.
    let c3 = change(&repo, "main", &[("b.txt", None), ("c.txt", Some("changed\n"))], &[]);
    let vc = ver(&repo, &c3, "c.txt");
    assert!(fv(&repo, &vc).parents.is_empty());

    // An explicit move keeps the history whatever the new contents.
    let c4 = change(&repo, "main", &[("d.txt", Some("changed\nmore\n"))], &[("c.txt", "d.txt")]);
    assert_eq!(repo.file_version_at(&c4, "c.txt").unwrap(), None, "the source is gone");
    let vd = ver(&repo, &c4, "d.txt");
    assert_eq!(fv(&repo, &vd).parents, vec![vc]);

    // A move without contents takes the source's.
    let c5 = change(&repo, "main", &[], &[("d.txt", "e/d.txt")]);
    assert_eq!(repo.read_file(&c5, "e/d.txt").unwrap(), b"changed\nmore\n");
    assert_eq!(repo.file_version_at(&c5, "d.txt").unwrap(), None);
    let ve = ver(&repo, &c5, "e/d.txt");
    assert_eq!(fv(&repo, &ve).parents, vec![vd]);
    assert!(repo.file_is_ancestor(&vc, &ve).unwrap());

    // A source that is also written stays: a copy.
    let c6 = change(&repo, "main", &[("e/d.txt", Some("changed\nmore\n"))], &[("e/d.txt", "copy.txt")]);
    assert_eq!(ver(&repo, &c6, "e/d.txt"), ve, "unchanged contents keep their version");
    assert_eq!(fv(&repo, &ver(&repo, &c6, "copy.txt")).parents, vec![ve]);

    // Several deleted files with the same contents pair up in path order.
    let c7 = change(&repo, "main", &[("x1", Some("dup\n")), ("x2", Some("dup\n"))], &[]);
    let x1 = ver(&repo, &c7, "x1");
    assert_eq!(ver(&repo, &c7, "x2"), x1, "identical records (contents, parents, change): one version");
    // Give x2 a history of its own: edit it away and back.
    commit(&repo, "main", "x2", "other\n");
    let back = commit(&repo, "main", "x2", "dup\n");
    let x2 = ver(&repo, &back, "x2");
    assert_ne!(x2, x1);
    let c8 = change(
        &repo,
        "main",
        &[("x1", None), ("x2", None), ("y/1", Some("dup\n")), ("y/2", Some("dup\n")), ("y/3", Some("dup\n"))],
        &[],
    );
    assert_eq!(fv(&repo, &ver(&repo, &c8, "y/1")).parents, vec![x1]);
    assert_eq!(fv(&repo, &ver(&repo, &c8, "y/2")).parents, vec![x2]);
    assert!(fv(&repo, &ver(&repo, &c8, "y/3")).parents.is_empty(), "nothing left to carry");

    // Moving a file that is not there.
    let err = repo
        .commit_changes("main", &[], &[("nope.txt".into(), "n.txt".into())], Author::Human, "m")
        .unwrap_err();
    assert!(err.is_not_found(), "{err}");
    assert_clean(&repo);
}

/// A criss-cross: A and B each merge the other's first edit, then edit the
/// same file again. The project has two best merge bases; the file has two
/// common-ancestor heads, found along its own versions.
#[test]
fn criss_cross_histories_resolve_per_file() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    change(&repo, "main", &[("f", Some("1\n2\n3\n")), ("g", Some("g0\n"))], &[]);
    repo.create_branch("A", "main", None).unwrap();
    repo.create_branch("B", "main", None).unwrap();
    let a1 = commit(&repo, "A", "f", "A1\n2\n3\n");
    let b1 = commit(&repo, "B", "f", "1\n2\nB3\n");
    let (va1, vb1) = (ver(&repo, &a1, "f"), ver(&repo, &b1, "f"));
    let m1 = repo.merge_changeset(&b1, "A", Author::Human, "B into A").unwrap();
    let m2 = repo.merge_changeset(&a1, "B", Author::Human, "A into B").unwrap();
    assert!(m1.conflicts.is_empty() && m2.conflicts.is_empty());
    let (fm1, fm2) = (ver(&repo, &m1.head, "f"), ver(&repo, &m2.head, "f"));
    assert_eq!(fv(&repo, &fm1).parents, vec![va1, vb1]);
    assert_eq!(fv(&repo, &fm2).parents, vec![vb1, va1]);
    assert_eq!(fv(&repo, &fm1).fingerprint, fv(&repo, &fm2).fingerprint, "same merged contents");
    assert_ne!(fm1, fm2, "separate histories: two merges");
    let base = repo.merge_base(&m1.head, &m2.head).unwrap();
    assert!(base == a1 || base == b1, "criss-cross: either side's edit is a best project base");

    let a2 = commit(&repo, "A", "f", "A1\n2\nB3\nA4\n");
    let b2 = commit(&repo, "B", "f", "B0\nA1\n2\nB3\n");
    let (va2, vb2) = (ver(&repo, &a2, "f"), ver(&repo, &b2, "f"));
    let heads = repo.file_common_ancestors(&va2, &vb2).unwrap();
    assert_eq!(heads.iter().copied().collect::<BTreeSet<_>>(), BTreeSet::from([va1, vb1]));
    let best = repo.file_ancestor(&va2, &vb2).unwrap().unwrap();
    assert_eq!(repo.file_ancestor(&vb2, &va2).unwrap(), Some(best), "symmetric");
    assert_eq!(best, heads[0]);
    assert_eq!(best, va1.min(vb1), "equal generations: the smallest id (deterministic)");
    assert!(!repo.file_is_ancestor(&fm1, &vb2).unwrap() && !repo.file_is_ancestor(&fm2, &va2).unwrap());

    // g changed on one side only: per file, B's g is an ancestor of A's.
    let a3 = commit(&repo, "A", "g", "g1\n");
    let (ga, gb) = (ver(&repo, &a3, "g"), ver(&repo, &b2, "g"));
    assert!(repo.file_is_ancestor(&gb, &ga).unwrap());
    assert_eq!(repo.file_ancestor(&ga, &gb).unwrap(), Some(gb));

    // Merging the two merges: equal contents, unrelated versions -> one
    // version with both as parents.
    repo.create_branch("AA", &m1.head.to_hex(), None).unwrap();
    let mm = repo.merge_changeset(&m2.head, "AA", Author::Human, "merge the merges").unwrap();
    let fmm = ver(&repo, &mm.head, "f");
    assert_eq!(fv(&repo, &fmm).parents, vec![fm1, fm2]);
    assert_eq!(fv(&repo, &fmm).generation, 4);
    assert_eq!(repo.file_ancestor(&fmm, &va2).unwrap(), Some(fm1));

    // The full criss-cross merge: f's new version descends from both sides.
    let m = repo.merge("B", "A").unwrap();
    let vm = ver(&repo, &m.head, "f");
    assert_eq!(fv(&repo, &vm).parents, vec![va2, vb2]);
    assert_eq!(ver(&repo, &m.head, "g"), ga, "one-sided change: A's version as is");
    assert_clean(&repo);
}

#[test]
fn deleted_and_readded_files_start_a_new_history() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    let c1 = commit(&repo, "main", "f", "v1\n");
    let v1 = ver(&repo, &c1, "f");
    repo.create_branch("x", "main", None).unwrap();
    repo.create_branch("y", "main", None).unwrap();
    change(&repo, "x", &[("f", None)], &[]);
    let x2 = commit(&repo, "x", "f", "v1\n");
    let vx = ver(&repo, &x2, "f");
    assert_ne!(vx, v1, "same contents, separate history");
    assert_eq!(fv(&repo, &vx).fingerprint, fv(&repo, &v1).fingerprint);
    assert!(fv(&repo, &vx).parents.is_empty());
    let y1 = commit(&repo, "y", "f", "v2\n");
    let vy = ver(&repo, &y1, "f");
    assert_eq!(fv(&repo, &vy).parents, vec![v1]);
    assert!(repo.file_common_ancestors(&vx, &vy).unwrap().is_empty());
    assert_eq!(repo.file_ancestor(&vx, &vy).unwrap(), None);
    assert!(!repo.file_is_ancestor(&v1, &vx).unwrap());
    assert_eq!(repo.file_version_change(&x2, &vx).unwrap(), Some(x2));
    // ... but a file deleted while the same contents appear elsewhere in the
    // same change moved: history carried.
    repo.create_branch("z", "main", None).unwrap();
    let z = change(&repo, "z", &[("f", None), ("g", Some("v1\n"))], &[]);
    assert_eq!(fv(&repo, &ver(&repo, &z, "g")).parents, vec![v1]);
    assert_eq!(repo.file_ancestor(&ver(&repo, &z, "g"), &vy).unwrap(), Some(v1));
}

#[test]
fn import_writes_versions_and_keeps_unchanged_ones() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(&t.path().join("vcs"));
    let src = t.path().join("project");
    write(&src, "a.txt", "a\n");
    write(&src, "b/c.txt", "c\n");
    write(&src, "d.txt", "moved\n");
    let i1 = repo.import_dir(&src, "main", Author::Human, "import").unwrap().id;
    for p in ["a.txt", "b/c.txt", "d.txt"] {
        let v = fv(&repo, &ver(&repo, &i1, p));
        assert!(v.parents.is_empty() && v.generation == 1, "{p}");
        assert_eq!(repo.file_version_change(&i1, &ver(&repo, &i1, p)).unwrap(), Some(i1));
    }
    write(&src, "a.txt", "a2\n");
    fs::rename(src.join("d.txt"), src.join("e.txt")).unwrap();
    write(&src, "n.txt", "new\n");
    let i2 = repo.import_dir(&src, "main", Author::Human, "import 2").unwrap().id;
    assert_ne!(i2, i1);
    assert_eq!(ver(&repo, &i2, "b/c.txt"), ver(&repo, &i1, "b/c.txt"));
    assert_eq!(fv(&repo, &ver(&repo, &i2, "a.txt")).parents, vec![ver(&repo, &i1, "a.txt")]);
    assert_eq!(fv(&repo, &ver(&repo, &i2, "e.txt")).parents, vec![ver(&repo, &i1, "d.txt")], "rename carried");
    assert!(fv(&repo, &ver(&repo, &i2, "n.txt")).parents.is_empty());
    assert_eq!(repo.changeset(&i2).unwrap().files_changed, 4);
    // Unchanged directory: nothing new.
    let i3 = repo.import_dir(&src, "main", Author::Human, "import 3").unwrap().id;
    assert_eq!(i3, i2);
    assert_clean(&repo);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_commits_and_moves_keep_history() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    let src = t.path().join("project");
    write(&src, "src/lib.rs", "pub fn a() {}\n");
    write(&src, "src/util/mod.rs", "// util\n");
    let i = repo.import_dir(&src, "main", Author::Human, "import").unwrap().id;
    let v0 = ver(&repo, &i, "src/lib.rs");
    repo.create_branch("w", "main", None).unwrap();
    let wd = t.path().join("work");
    let ws = repo.workspace("w", &wd).await.unwrap();

    write(&wd, "src/lib.rs", "pub fn a() { 1 }\n");
    let c1 = ws.commit(Author::Human, "one").await.unwrap().unwrap().id;
    let v1 = ver(&repo, &c1, "src/lib.rs");
    assert_eq!(fv(&repo, &v1).parents, vec![v0]);
    // The actor tracks the versions it committed: the next edit derives from v1.
    write(&wd, "src/lib.rs", "pub fn a() { 2 }\n");
    let c2 = ws.commit(Author::Human, "two").await.unwrap().unwrap().id;
    let v2 = ver(&repo, &c2, "src/lib.rs");
    assert_eq!(fv(&repo, &v2).parents, vec![v1]);

    // Move and edit; the move survives an actor restart before the commit.
    assert_eq!(ws.move_file("src/lib.rs", "src/core.rs").await.unwrap(), vec!["src/core.rs".to_string()]);
    write(&wd, "src/core.rs", "pub fn a() { 3 }\n");
    ws.close().await.unwrap();
    drop(ws);
    let ws = repo.workspace("w", &wd).await.unwrap();
    let c3 = ws.commit(Author::Human, "move").await.unwrap().unwrap().id;
    assert_eq!(repo.file_version_at(&c3, "src/lib.rs").unwrap(), None);
    let v3 = ver(&repo, &c3, "src/core.rs");
    assert_eq!(fv(&repo, &v3).parents, vec![v2]);
    assert!(repo.file_is_ancestor(&v0, &v3).unwrap());

    // A directory move; the target must not exist.
    let vu = ver(&repo, &c3, "src/util/mod.rs");
    assert_eq!(ws.move_file("src/util", "src/helpers").await.unwrap(), vec!["src/helpers/mod.rs".to_string()]);
    assert!(ws.move_file("src/core.rs", "src/helpers/mod.rs").await.is_err());
    assert!(ws.move_file("src/missing.rs", "x.rs").await.unwrap_err().is_not_found());
    let c4 = ws.commit(Author::Human, "dir move").await.unwrap().unwrap().id;
    assert_eq!(fv(&repo, &ver(&repo, &c4, "src/helpers/mod.rs")).parents, vec![vu]);
    assert!(ws.status().await.unwrap().is_empty());
    ws.close().await.unwrap();
    assert_clean(&repo);
}

/// GC follows version edges: a version keeps its parents (and their
/// contents) alive even if no tree names them; unreferenced versions go.
/// fsck checks that an entry's version is of the entry's contents.
#[test]
fn gc_traverses_versions_and_fsck_checks_them() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    let store = repo.store();
    let put_blob = |s: &str| store.put(ObjectKind::Blob, s.as_bytes()).unwrap();
    let put_version = |fp, parents: Vec<ObjectId>, g| {
        let v = FileVersion { fingerprint: fp, parents, change: change_key(&[], "human", "main", "x", g), generation: g };
        store.put(ObjectKind::FileVersion, &v.encode()).unwrap()
    };
    let (one, two, three) = (put_blob("one"), put_blob("two"), put_blob("orphan"));
    let p = put_version(one, vec![], 1);
    let v = put_version(two, vec![p], 2);
    let orphan = put_version(three, vec![], 1);
    let entry = |hash, version| TreeEntry { name: "f".into(), kind: EntryKind::File, hash, exec: false, version };
    let tree = store.put(ObjectKind::Tree, &Tree { entries: vec![entry(two, Some(v))] }.encode()).unwrap();
    let cs = Changeset {
        parents: vec![],
        tree,
        author: "human".into(),
        branch: "main".into(),
        message: "x".into(),
        time_ms: 2,
        generation: 1,
        files_changed: 1,
        conflicts: vec![],
    };
    let cs: ChangesetId = store.put(ObjectKind::Changeset, &cs.encode()).unwrap().into();
    repo.create_empty_branch("main", None).unwrap();
    repo.reset_branch("main", cs).unwrap();
    assert_clean(&repo);
    let f = repo.fsck().unwrap();
    assert_eq!(f.reachable, 6, "changeset, tree, version, its blob, its parent version and the parent's blob");

    let repo = reopen(repo);
    let later = SystemTime::now() + 40 * DAY;
    for round in 0..3 {
        // Round 0 builds the sidecars, then they (and a seeded mark) are used.
        repo.gc(&GcOptions { now: Some(later), ..GcOptions::sweep() }).unwrap();
        for id in [p, one, v, two] {
            assert!(repo.store().contains(&id), "round {round}: {id} is reachable through a version");
        }
        assert!(!repo.store().contains(&orphan) && !repo.store().contains(&three), "round {round}");
        assert_clean(&repo);
    }

    // An entry whose version is of other contents is corrupt.
    let bad = repo.store().put(ObjectKind::Tree, &Tree { entries: vec![entry(one, Some(v))] }.encode()).unwrap();
    let bad_cs = Changeset {
        parents: vec![cs],
        tree: bad,
        author: "human".into(),
        branch: "main".into(),
        message: "bad".into(),
        time_ms: 3,
        generation: 2,
        files_changed: 1,
        conflicts: vec![],
    };
    let bad_cs: ChangesetId = repo.store().put(ObjectKind::Changeset, &bad_cs.encode()).unwrap().into();
    repo.reset_branch("main", bad_cs).unwrap();
    let f = repo.fsck().unwrap();
    assert_eq!(f.corrupt, vec![bad.to_hex()], "{f:?}");
}

/// Branch history with file versions ages out like the rest.
#[test]
fn a_deleted_branchs_versions_are_collected() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    repo.create_empty_branch("main", None).unwrap();
    let base = commit(&repo, "main", "f", "base\n");
    let vbase = ver(&repo, &base, "f");
    repo.create_branch("tmp", "main", None).unwrap();
    let c = commit(&repo, "tmp", "f", "tmp\n");
    let vtmp = ver(&repo, &c, "f");
    repo.delete_branch("tmp").unwrap();
    let repo = reopen(repo);
    let r = repo.gc(&GcOptions { now: Some(SystemTime::now() + 40 * DAY), ..GcOptions::sweep() }).unwrap();
    assert_eq!(r.condemned, 4, "changeset, tree, blob, version: {r:?}");
    assert!(!repo.store().contains(&vtmp));
    assert!(repo.store().contains(&vbase), "main still names its version");
    assert_clean(&repo);
}
