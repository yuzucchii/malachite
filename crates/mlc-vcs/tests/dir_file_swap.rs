//! Regression: a directory replaced by a file of the same name (and the
//! reverse) in a single commit must not lose the new entry.

use mlc_protocol::{AgentId, Author};
use mlc_vcs::{Repo, VcsError};
use std::fs;
use std::path::Path;

fn write(root: &Path, rel: &str, data: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn seed(repo: &Repo, t: &Path) {
    let src = t.join("project");
    write(&src, "README.md", "readme\n");
    write(&src, "a/x.txt", "x\n");
    write(&src, "a/deep/y.txt", "y\n");
    write(&src, "f", "plain file\n");
    repo.import_dir(&src, "main", Author::Human, "import").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dir_replaced_by_file_and_file_by_dir_in_one_commit() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    let agent = AgentId::new();
    repo.create_branch("agent/a", "main", Some(agent)).unwrap();
    let wd = t.path().join("work/a");
    let ws = repo.workspace("agent/a", &wd).await.unwrap();

    // dir `a` → file `a`; file `f` → dir `f/`
    fs::remove_dir_all(wd.join("a")).unwrap();
    fs::write(wd.join("a"), "now a file\n").unwrap();
    fs::remove_file(wd.join("f")).unwrap();
    write(&wd, "f/inner.txt", "inner\n");

    let c = ws.commit(Author::Agent(agent), "swap").await.unwrap().unwrap();
    let mut files = repo.list_files(&c.id).unwrap();
    files.sort();
    assert_eq!(files, vec!["README.md", "a", "f/inner.txt"]);
    assert_eq!(repo.read_file(&c.id, "a").unwrap(), b"now a file\n");
    assert_eq!(repo.read_file(&c.id, "f/inner.txt").unwrap(), b"inner\n");
    assert!(ws.status().await.unwrap().is_empty(), "clean after commit");

    // Merging the branch into main carries the swap over.
    let out = repo.merge("agent/a", "main").unwrap();
    assert!(out.conflicts.is_empty());
    let mut main_files = repo.list_files(&repo.head("main").unwrap()).unwrap();
    main_files.sort();
    assert_eq!(main_files, vec!["README.md", "a", "f/inner.txt"]);
}

#[test]
fn commit_files_dir_to_file_swap() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    let info = repo
        .commit_files(
            "main",
            &[
                ("a".into(), Some(b"file\n".to_vec())),
                ("a/x.txt".into(), None),
                ("a/deep/y.txt".into(), None),
            ],
            Author::Human,
            "dir to file",
        )
        .unwrap();
    let mut files = repo.list_files(&info.id).unwrap();
    files.sort();
    assert_eq!(files, vec!["README.md", "a", "f"]);
    assert_eq!(repo.read_file(&info.id, "a").unwrap(), b"file\n");

    // A path that is both a file and a parent directory is rejected, not silently dropped.
    let err = repo
        .commit_files("main", &[("g".into(), Some(b"1".to_vec())), ("g/h".into(), Some(b"2".to_vec()))], Author::Human, "bad")
        .unwrap_err();
    assert!(matches!(err, VcsError::InvalidPath(_)), "{err:?}");
}

#[test]
fn merge_dir_to_file_on_one_side() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    repo.create_branch("side", "main", None).unwrap();
    repo.commit_files(
        "side",
        &[("a".into(), Some(b"file\n".to_vec())), ("a/x.txt".into(), None), ("a/deep/y.txt".into(), None)],
        Author::Human,
        "dir to file",
    )
    .unwrap();
    // an unrelated change on main forces a real (non fast-forward) merge
    repo.commit_files("main", &[("README.md".into(), Some(b"readme 2\n".to_vec()))], Author::Human, "edit").unwrap();
    let out = repo.merge("side", "main").unwrap();
    assert!(!out.fast_forward);
    let mut files = repo.list_files(&out.head).unwrap();
    files.sort();
    assert_eq!(files, vec!["README.md", "a", "f"]);
    assert_eq!(repo.read_file(&out.head, "a").unwrap(), b"file\n");
    assert_eq!(repo.read_file(&out.head, "README.md").unwrap(), b"readme 2\n");
}
