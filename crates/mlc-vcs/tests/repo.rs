use mlc_protocol::{AgentId, Author, ChangesetId, FileChangeKind};
use mlc_vcs::{Repo, RepoOptions, VcsError};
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

    // Conflicting edits: recorded, never fatal.
    repo.commit_files("agent/x", &files(&[("dir/b.txt", Some("theirs\n"))]), Author::Agent(owner), "x2").unwrap();
    repo.commit_files("main", &files(&[("dir/b.txt", Some("ours\n"))]), Author::Human, "m2").unwrap();
    let out = repo.merge("agent/x", "main").unwrap();
    assert_eq!(out.conflicts, vec!["dir/b.txt".to_string()]);
    let text = String::from_utf8(repo.read_file(&out.head, "dir/b.txt").unwrap()).unwrap();
    assert!(text.contains("<<<<<<<") && text.contains("ours") && text.contains("theirs") && text.contains(">>>>>>>"), "{text}");
    let d = repo.diff(&out.head).unwrap();
    assert_eq!(d.iter().find(|f| f.path == "dir/b.txt").unwrap().kind, FileChangeKind::Conflicted);

    // modify/delete conflict keeps the modification.
    repo.commit_files("agent/x", &files(&[("new.txt", Some("changed\n"))]), Author::Agent(owner), "x3").unwrap();
    repo.commit_files("main", &files(&[("new.txt", None)]), Author::Human, "m3").unwrap();
    let out = repo.merge("agent/x", "main").unwrap();
    assert_eq!(out.conflicts, vec!["new.txt".to_string()]);
    assert_eq!(repo.read_file(&out.head, "new.txt").unwrap(), b"changed\n");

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
    // ours (main) had a file: it is kept.
    assert_eq!(repo.read_file(&out.head, "x").unwrap(), b"file");
    assert_eq!(repo.read_file(&out.head, "keep").unwrap(), b"k");
    let base = repo.merge_base(&repo.head("b").unwrap(), &out.head).unwrap();
    assert_eq!(base, repo.head("b").unwrap());
}
