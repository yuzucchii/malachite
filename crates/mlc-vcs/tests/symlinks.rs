//! A symlinked directory must never lead the working copy outside of itself.

use mlc_protocol::Author;
use mlc_vcs::{Repo, VcsError};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

struct World {
    _tmp: tempfile::TempDir,
    repo: Repo,
    /// A directory that is none of the working copy's business.
    outside: PathBuf,
    workdir: PathBuf,
}

/// `main` holds `d/secret` and `keep`; `outside/secret` holds something private.
fn world() -> World {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let outside = root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret"), "s3cret\n").unwrap();
    let repo = Repo::init_or_open(root.join("vcs")).unwrap();
    repo.create_empty_branch("main", None).unwrap();
    let files = [("d/secret", "tracked\n"), ("keep", "k\n")];
    let files = files.map(|(p, c)| (p.to_string(), Some(c.as_bytes().to_vec())));
    repo.commit_files("main", &files, Author::Human, "one").unwrap();
    World { _tmp: tmp, repo, outside, workdir: root.join("work") }
}

#[tokio::test]
async fn a_directory_swapped_for_a_symlink_is_not_followed() {
    let w = world();
    let ws = w.repo.workspace("main", &w.workdir).await.unwrap();
    fs::remove_dir_all(w.workdir.join("d")).unwrap();
    symlink(&w.outside, w.workdir.join("d")).unwrap();

    // Reading: the private file must not show up as the content of `d/secret`.
    let diff = ws.diff().await.unwrap();
    assert!(!format!("{diff:?}").contains("s3cret"), "{diff:?}");

    // Deleting: only things inside the working copy.
    let deleted = ws.delete_file("d/secret").await;
    assert!(matches!(deleted, Err(VcsError::NotFound(_))), "{deleted:?}");
    assert_eq!(fs::read_to_string(w.outside.join("secret")).unwrap(), "s3cret\n");

    // Moving something there, or from there.
    assert!(ws.move_file("keep", "d/keep").await.is_err());
    assert!(ws.move_file("d/secret", "stolen").await.is_err());
    assert_eq!(fs::read_dir(&w.outside).unwrap().count(), 1);
    assert!(w.workdir.join("keep").exists());

    // Writing: `d` becomes a real directory again.
    ws.restore("d/secret", None).await.unwrap();
    assert_eq!(fs::read_to_string(w.outside.join("secret")).unwrap(), "s3cret\n");
    assert_eq!(fs::read_to_string(w.workdir.join("d/secret")).unwrap(), "tracked\n");
}

#[tokio::test]
async fn updating_a_working_copy_does_not_write_or_delete_through_a_symlink() {
    let w = world();
    let ws = w.repo.workspace("main", &w.workdir).await.unwrap();
    // `d` turns into a symlink and is committed like that.
    fs::remove_dir_all(w.workdir.join("d")).unwrap();
    symlink(&w.outside, w.workdir.join("d")).unwrap();
    ws.commit(Author::Human, "link").await.unwrap().unwrap();

    // Another branch replaces the symlink by a directory, then removes that again.
    let dir = [("d".to_string(), None), ("d/secret".to_string(), Some(b"new\n".to_vec()))];
    w.repo.create_branch("other", "main", None).unwrap();
    w.repo.commit_files("other", &dir, Author::Human, "dir").unwrap();
    ws.sync_from("other", Author::Human).await.unwrap();
    assert_eq!(fs::read_to_string(w.workdir.join("d/secret")).unwrap(), "new\n");
    w.repo.commit_files("other", &[("d/secret".to_string(), None)], Author::Human, "gone").unwrap();
    ws.sync_from("other", Author::Human).await.unwrap();
    assert!(!w.workdir.join("d").exists());
    assert_eq!(fs::read_to_string(w.outside.join("secret")).unwrap(), "s3cret\n");
}
