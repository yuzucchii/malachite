use mlc_protocol::{AgentId, Author, ChangesetId, FileChangeKind};
use mlc_vcs::{MergeChoice, MergeContent, MergeSide, Repo, RepoOptions, VcsError};
use std::fs;
use std::path::Path;

fn write(root: &Path, rel: &str, data: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn files(changes: &[(&str, Option<&str>)]) -> Vec<(String, Option<Vec<u8>>)> {
    changes.iter().map(|(p, c)| (p.to_string(), c.map(|s| s.as_bytes().to_vec()))).collect()
}

#[test]
fn import_roundtrip_respects_gitignore() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    write(&src, "README.md", "# hello\n");
    write(&src, "src/main.rs", "fn main() {}\n");
    write(&src, "src/deep/a/b/c.txt", "deep\n");
    write(&src, ".gitignore", "target/\n*.log\n");
    write(&src, "target/debug/junk", "junk");
    write(&src, "x.log", "log");
    write(&src, ".git/config", "[core]\n");
    write(&src, ".hidden", "visible to vcs\n");
    std::os::unix::fs::symlink("README.md", src.join("link")).unwrap();
    let exe = src.join("run.sh");
    fs::write(&exe, "#!/bin/sh\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();

    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    let info = repo.import_dir(&src, "main", Author::Human, "import").unwrap();
    assert_eq!(info.branch, "main");
    assert_eq!(info.parents, vec![]);
    let listed = repo.list_files(&info.id).unwrap();
    assert_eq!(
        listed,
        vec![".gitignore", ".hidden", "README.md", "link", "run.sh", "src/deep/a/b/c.txt", "src/main.rs"]
    );
    assert_eq!(info.files_changed, 7);
    assert_eq!(repo.read_file(&info.id, "src/main.rs").unwrap(), b"fn main() {}\n");
    assert_eq!(repo.read_file(&info.id, "link").unwrap(), b"README.md");
    assert!(repo.flat_tree(&info.id).unwrap()["run.sh"].exec);
    assert!(repo.read_file(&info.id, "target/debug/junk").unwrap_err().is_not_found());
    assert!(repo.read_file(&info.id, "src").unwrap_err().is_not_found());

    // Re-import without changes returns the same head.
    let again = repo.import_dir(&src, "main", Author::Human, "import 2").unwrap();
    assert_eq!(again.id, info.id);

    // Change, re-import: new changeset with one parent and a diff.
    write(&src, "src/main.rs", "fn main() { println!(\"hi\"); }\n");
    fs::remove_file(src.join(".hidden")).unwrap();
    let c2 = repo.import_dir(&src, "main", Author::Human, "second").unwrap();
    assert_eq!(c2.parents, vec![info.id]);
    assert_eq!(c2.files_changed, 2);
    let d = repo.diff(&c2.id).unwrap();
    assert_eq!(d.len(), 2);
    assert_eq!(d[0].path, ".hidden");
    assert_eq!(d[0].kind, FileChangeKind::Removed);
    assert_eq!(d[1].kind, FileChangeKind::Modified);
    let text = d[1].diff.as_ref().unwrap();
    assert!(text.contains("-fn main() {}") && text.contains("+fn main() { println!(\"hi\"); }"), "{text}");

    let log = repo.log("main", 0).unwrap();
    assert_eq!(log.iter().map(|c| c.id).collect::<Vec<_>>(), vec![c2.id, info.id]);
    assert_eq!(repo.log("main", 1).unwrap().len(), 1);
}

#[test]
fn branches_merge_and_conflicts() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path()).unwrap();
    repo.create_empty_branch("main", None).unwrap();
    let base = repo
        .commit_files(
            "main",
            &files(&[("a.txt", Some("1\n2\n3\n4\n5\n6\n7\n8\n9\n")), ("dir/b.txt", Some("b\n")), ("c.txt", Some("c\n"))]),
            Author::Human,
            "base",
        )
        .unwrap();
    let owner = AgentId::new();
    let info = repo.create_branch("agent/x", "main", Some(owner)).unwrap();
    assert_eq!(info.owner, Some(owner));
    assert_eq!(info.head, base.id);
    assert!(matches!(repo.create_branch("agent/x", "main", None), Err(VcsError::BranchExists(_))));
    assert!(matches!(repo.create_branch("bad name", "main", None), Err(VcsError::InvalidBranchName(_))));

    // Non-overlapping edits to the same file merge cleanly; unrelated files too.
    repo.commit_files("agent/x", &files(&[("a.txt", Some("ONE\n2\n3\n4\n5\n6\n7\n8\n9\n")), ("new.txt", Some("n\n"))]), Author::Agent(owner), "x1").unwrap();
    repo.commit_files("main", &files(&[("a.txt", Some("1\n2\n3\n4\n5\n6\n7\n8\nNINE\n")), ("c.txt", None)]), Author::Human, "m1").unwrap();
    let out = repo.merge("agent/x", "main").unwrap();
    assert!(out.conflicts.is_empty(), "{:?}", out.conflicts);
    assert!(!out.fast_forward && !out.up_to_date);
    let merged = repo.changeset(&out.head).unwrap();
    assert_eq!(merged.parents.len(), 2);
    assert_eq!(repo.read_file(&out.head, "a.txt").unwrap(), b"ONE\n2\n3\n4\n5\n6\n7\n8\nNINE\n");
    assert_eq!(repo.read_file(&out.head, "new.txt").unwrap(), b"n\n");
    assert!(repo.read_file(&out.head, "c.txt").is_err());
    assert_eq!(repo.read_file(&out.head, "dir/b.txt").unwrap(), b"b\n");

    // Merging again is a no-op.
    let again = repo.merge("agent/x", "main").unwrap();
    assert!(again.up_to_date);
    // main -> agent/x fast-forwards.
    let ff = repo.merge("main", "agent/x").unwrap();
    assert!(ff.fast_forward);
    assert_eq!(repo.head("agent/x").unwrap(), out.head);

    // Conflicting edits: the merge waits for a decision, never fatal, no markers.
    repo.commit_files("agent/x", &files(&[("dir/b.txt", Some("theirs\n"))]), Author::Agent(owner), "x2").unwrap();
    let m2 = repo.commit_files("main", &files(&[("dir/b.txt", Some("ours\n"))]), Author::Human, "m2").unwrap();
    let out = repo.merge("agent/x", "main").unwrap();
    assert_eq!(out.conflicts, vec!["dir/b.txt".to_string()]);
    assert!(out.is_pending() && !out.fast_forward && !out.up_to_date);
    assert_eq!(out.head, m2.id, "main did not move");
    assert_eq!(repo.head("main").unwrap(), m2.id);
    let id = out.pending.clone().unwrap();
    repo.resolve_merge_file(&id, "dir/b.txt", MergeChoice::Side(MergeSide::Theirs), Author::Human, "theirs is right").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(repo.read_file(&done.head, "dir/b.txt").unwrap(), b"theirs\n");
    let d = repo.diff(&done.head).unwrap();
    assert!(d.iter().all(|f| f.kind != FileChangeKind::Conflicted), "{d:?}");

    // modify/delete: waits for a decision too; the modification stays a candidate.
    repo.commit_files("agent/x", &files(&[("new.txt", Some("changed\n"))]), Author::Agent(owner), "x3").unwrap();
    let m3 = repo.commit_files("main", &files(&[("new.txt", None)]), Author::Human, "m3").unwrap();
    let out = repo.merge("agent/x", "main").unwrap();
    assert_eq!(out.conflicts, vec!["new.txt".to_string()]);
    assert_eq!(out.head, m3.id);
    let id = out.pending.unwrap();
    repo.resolve_merge_file(&id, "new.txt", MergeChoice::Side(MergeSide::Theirs), Author::Human, "keep it").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(repo.read_file(&done.head, "new.txt").unwrap(), b"changed\n");

    let names: Vec<String> = repo.branches().into_iter().map(|b| b.name).collect();
    assert_eq!(names, vec!["agent/x", "main"]);
    repo.delete_branch("agent/x").unwrap();
    assert!(repo.head("agent/x").is_err());
}

#[test]
fn reopen_persists_everything_and_undo() {
    let t = tempfile::tempdir().unwrap();
    let (h1, h2) = {
        let repo = Repo::init_or_open(t.path()).unwrap();
        repo.create_empty_branch("main", None).unwrap();
        let h1 = repo.commit_files("main", &files(&[("f", Some("one"))]), Author::Human, "1").unwrap().id;
        let h2 = repo.commit_files("main", &files(&[("f", Some("two"))]), Author::Human, "2").unwrap().id;
        repo.create_branch("feature", &h1.to_hex(), None).unwrap();
        (h1, h2)
    };
    // Reopen with a checkpointed index.
    {
        let repo = Repo::init_or_open(t.path()).unwrap();
        assert_eq!(repo.head("main").unwrap(), h2);
        assert_eq!(repo.head("feature").unwrap(), h1);
        assert_eq!(repo.read_file(&h2, "f").unwrap(), b"two");
        assert_eq!(repo.log("main", 0).unwrap().len(), 2);
        // undo moves the head back, twice undo moves further back.
        assert_eq!(repo.undo("main").unwrap(), h1);
        assert_eq!(repo.head("main").unwrap(), h1);
        assert_eq!(repo.undo("main").unwrap(), ChangesetId::NULL);
        assert!(repo.undo("main").is_err());
        let ops = repo.oplog(Some("main"), 0).unwrap();
        assert_eq!(ops[0].op, "undo");
    }
    // Reopen without refs.json or index checkpoint: op log replay + segment scan.
    fs::remove_file(t.path().join("refs.json")).unwrap();
    fs::remove_file(t.path().join("objects/index.ckpt")).unwrap();
    let repo = Repo::open_with(t.path(), RepoOptions { fsync: false, ..Default::default() }).unwrap();
    assert_eq!(repo.head("main").unwrap(), ChangesetId::NULL);
    assert_eq!(repo.head("feature").unwrap(), h1);
    assert_eq!(repo.read_file(&h2, "f").unwrap(), b"two");
    repo.reset_branch("main", h2).unwrap();
    assert_eq!(repo.resolve("main").unwrap(), h2);
    assert_eq!(repo.resolve(&h1.to_hex()).unwrap(), h1);
    assert!(repo.resolve("nope").is_err());
}

#[test]
fn merge_dir_vs_file_and_criss_cross_bases() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path()).unwrap();
    repo.create_empty_branch("main", None).unwrap();
    repo.commit_files("main", &files(&[("keep", Some("k"))]), Author::Human, "base").unwrap();
    repo.create_branch("b", "main", None).unwrap();
    repo.commit_files("main", &files(&[("x", Some("file"))]), Author::Human, "file x").unwrap();
    repo.commit_files("b", &files(&[("x/inner", Some("dir"))]), Author::Human, "dir x").unwrap();
    let out = repo.merge("b", "main").unwrap();
    assert_eq!(out.conflicts, vec!["x".to_string()]);
    // A file and a folder at one path: someone picks. Ours (main) had the file.
    let id = out.pending.unwrap();
    let pm = repo.pending_merge(&id).unwrap();
    let x = &pm.files[0];
    assert!(matches!(x.candidate(MergeSide::Ours).unwrap().content, MergeContent::File(_)));
    assert_eq!(x.candidate(MergeSide::Theirs).unwrap().content, MergeContent::Folder);
    repo.resolve_merge_file(&id, "x", MergeChoice::Side(MergeSide::Ours), Author::Human, "the file").unwrap();
    let out = repo.finish_merge(&id).unwrap();
    assert_eq!(repo.read_file(&out.head, "x").unwrap(), b"file");
    assert_eq!(repo.read_file(&out.head, "keep").unwrap(), b"k");
    let base = repo.merge_base(&repo.head("b").unwrap(), &out.head).unwrap();
    assert_eq!(base, repo.head("b").unwrap());
}

/// Porcelain recovery (VCS_GC_PLAN §3.1): undo, list deleted branches,
/// recover one; outside the history window the answers are porcelain errors.
/// A `delete` written before op log entries carried the owner: the owner
/// comes from the branch's `create` or, once compacted, its snapshot state,
/// taken from the same listing (one read of the op log).
#[test]
fn a_legacy_delete_without_owner_takes_it_from_the_older_entries() {
    use std::time::{Duration, SystemTime};
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("vcs");
    let repo = Repo::open_with(&dir, RepoOptions { fsync: false, ..Default::default() }).unwrap();
    repo.create_empty_branch("main", None).unwrap();
    repo.commit_files("main", &files(&[("a.txt", Some("a\n"))]), Author::Human, "a").unwrap();
    let (old_owner, new_owner) = (AgentId::new(), AgentId::new());
    repo.create_branch("agent/snap", "main", Some(old_owner)).unwrap();
    repo.commit_files("agent/snap", &files(&[("s.txt", Some("s\n"))]), Author::Human, "s").unwrap();
    // Everything so far collapses into the snapshot record.
    let later = SystemTime::now() + Duration::from_secs(86_400);
    assert!(repo.compact_oplog_with(later, Duration::ZERO, 1).unwrap() > 0);
    repo.create_branch("agent/plain", "main", Some(new_owner)).unwrap();
    repo.delete_branch("agent/plain").unwrap();
    repo.delete_branch("agent/snap").unwrap();
    // Strip the owner from both `delete` entries, as an older daemon wrote them.
    let oplog = dir.join("oplog");
    let text = fs::read_to_string(&oplog).unwrap();
    let rewritten: Vec<String> = text
        .lines()
        .map(|l| {
            let mut v: serde_json::Value = serde_json::from_str(l).unwrap();
            if v["op"] == "delete" {
                v.as_object_mut().unwrap().remove("owner");
            }
            v.to_string()
        })
        .collect();
    fs::write(&oplog, rewritten.join("\n") + "\n").unwrap();
    assert!(repo.oplog(None, 0).unwrap().iter().filter(|e| e.op == "delete").all(|e| e.owner.is_none()));
    let deleted = repo.deleted_branches().unwrap();
    let owners: Vec<(&str, Option<AgentId>)> = deleted.iter().map(|d| (d.name.as_str(), d.owner)).collect();
    assert_eq!(owners, [("agent/snap", Some(old_owner)), ("agent/plain", Some(new_owner))]);
    assert_eq!(repo.recover_branch("agent/snap").unwrap().owner, Some(old_owner));
}

#[test]
fn deleted_branches_can_be_listed_and_recovered_within_the_window() {
    use std::time::{Duration, SystemTime};
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::open_with(t.path().join("vcs"), RepoOptions { fsync: false, ..Default::default() }).unwrap();
    repo.create_empty_branch("main", None).unwrap();
    assert!(matches!(repo.undo("main"), Err(VcsError::NothingToUndo(ref b)) if b == "main"));
    repo.commit_files("main", &files(&[("a.txt", Some("a\n"))]), Author::Human, "a").unwrap();
    let owner = AgentId::new();
    repo.create_branch("agent/a", "main", Some(owner)).unwrap();
    let a_head = repo.commit_files("agent/a", &files(&[("b.txt", Some("b\n"))]), Author::Human, "b").unwrap().id;
    repo.delete_branch("agent/a").unwrap();
    repo.create_empty_branch("agent/empty", None).unwrap();
    repo.delete_branch("agent/empty").unwrap();
    // Deleted, then recreated: not offered.
    repo.create_empty_branch("agent/back", None).unwrap();
    repo.delete_branch("agent/back").unwrap();
    repo.create_empty_branch("agent/back", None).unwrap();

    let deleted = repo.deleted_branches().unwrap();
    let names: Vec<&str> = deleted.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["agent/empty", "agent/a"], "newest deletion first");
    assert_eq!(deleted[0].last_change, None);
    let a = &deleted[1];
    assert_eq!(a.owner, Some(owner));
    assert_eq!(a.last_change.as_ref().unwrap().id, a_head);
    assert!(a.deleted_ms > 0);

    let info = repo.recover_branch("agent/a").unwrap();
    assert_eq!((info.head, info.owner), (a_head, Some(owner)));
    assert_eq!(repo.branch("agent/a").unwrap().head, a_head);
    assert_eq!(repo.read_file(&a_head, "b.txt").unwrap(), b"b\n");
    assert_eq!(repo.oplog(Some("agent/a"), 1).unwrap()[0].op, "create");
    assert_eq!(repo.deleted_branches().unwrap().len(), 1);
    assert!(matches!(repo.recover_branch("agent/a"), Err(VcsError::BranchExists(_))));
    assert!(matches!(repo.recover_branch("main"), Err(VcsError::BranchExists(_))));
    assert!(matches!(repo.recover_branch("never"), Err(VcsError::NotRecoverable(ref n)) if n == "never"));
    assert_eq!(repo.recover_branch("agent/empty").unwrap().head, ChangesetId::NULL);

    // Deleted again and aged out of the window: gone for good.
    repo.delete_branch("agent/a").unwrap();
    let later = SystemTime::now() + Duration::from_secs(40 * 86_400);
    assert!(repo.compact_oplog_with(later, Duration::from_secs(30 * 86_400), 50).unwrap() > 0);
    assert!(repo.deleted_branches().unwrap().is_empty());
    assert!(matches!(repo.recover_branch("agent/a"), Err(VcsError::NotRecoverable(_))));
    // Once collected, the old change is "no longer available" (not a storage error).
    let dir = repo.dir().to_path_buf();
    drop(repo);
    let repo = Repo::open_with(&dir, RepoOptions { fsync: false, ..Default::default() }).unwrap();
    let r = repo.gc(&mlc_vcs::GcOptions { now: Some(later), ..mlc_vcs::GcOptions::sweep() }).unwrap();
    assert!(!r.abandoned && r.condemned > 0, "{r:?}");
    for e in [repo.changeset(&a_head).unwrap_err(), repo.diff(&a_head).unwrap_err()] {
        assert!(matches!(e, VcsError::NoLongerAvailable(_)), "{e}");
        assert_eq!(e.to_string(), format!("this change is no longer available ({})", a_head.short()));
    }
    // A bare id: collected or never there, `resolve` cannot tell.
    let e = repo.resolve(&a_head.to_hex()).unwrap_err();
    assert!(matches!(e, VcsError::NotFound(_)) && e.is_not_found(), "{e}");
}

/// A changeset the index still lists but whose segment file is gone is
/// storage damage (`Corrupt`), not a collected change.
#[test]
fn an_indexed_changeset_in_a_missing_segment_is_corrupt() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("vcs");
    let opts = || RepoOptions { fsync: false, ..Default::default() };
    let repo = Repo::open_with(&dir, opts()).unwrap();
    repo.create_empty_branch("main", None).unwrap();
    let head = repo.commit_files("main", &files(&[("a.txt", Some("a\n"))]), Author::Human, "a").unwrap().id;
    drop(repo);
    // Fresh open (nothing mapped yet), then the segment files disappear.
    let repo = Repo::open_with(&dir, opts()).unwrap();
    let away = t.path().join("away");
    fs::create_dir_all(&away).unwrap();
    for f in fs::read_dir(dir.join("objects")).unwrap() {
        let p = f.unwrap().path();
        if p.is_file() && p.file_name().unwrap() != "index.ckpt" {
            fs::rename(&p, away.join(p.file_name().unwrap())).unwrap();
        }
    }
    let e = repo.changeset(&head).unwrap_err();
    assert!(matches!(e, VcsError::Corrupt(_)), "{e}");
    // An id the index does not list at all: no longer available.
    let other = ChangesetId([7; 32]);
    assert!(matches!(repo.changeset(&other), Err(VcsError::NoLongerAvailable(_))));
    assert!(matches!(repo.resolve(&other.to_hex()), Err(VcsError::NotFound(_))));
}
