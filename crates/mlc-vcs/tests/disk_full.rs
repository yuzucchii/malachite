//! A write that breaks off halfway, as on a full disk, costs nothing but itself. The limit it needs is one of the whole
//! process, so this test has a program of its own.

use mlc_protocol::Author;
use mlc_vcs::{Repo, RepoOptions, VcsError};
use std::collections::BTreeMap;

/// From now on a write stops where a file would grow beyond `bytes`.
fn limit(bytes: u64) {
    let limit = libc::rlimit { rlim_cur: bytes, rlim_max: libc::RLIM_INFINITY };
    // SAFETY: a valid limit, and a signal that is only ignored.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
}

#[test]
fn what_was_committed_is_there_after_a_full_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let open = || Repo::open_with(tmp.path(), RepoOptions { fsync: false, ..Default::default() }).unwrap();
    let mut repo = open();
    repo.create_empty_branch("main", None).unwrap();
    let mut files = BTreeMap::new();
    let holds = |repo: &Repo, files: &BTreeMap<String, Vec<u8>>| {
        let head = repo.head("main").unwrap();
        assert_eq!(repo.list_files(&head).unwrap(), files.keys().cloned().collect::<Vec<_>>());
        assert!(files.iter().all(|(path, content)| repo.read_file(&head, path).unwrap() == *content));
    };
    let (mut in_the_log, mut in_the_storage) = (0, 0);
    for n in 0..400_u64 {
        if n % 40 == 0 {
            limit(libc::RLIM_INFINITY);
            drop(repo);
            repo = open(); // it stores in new files, which are shorter than the log for a while
        }
        // Every other write may go a little further than the end of the log, so it breaks off everywhere in turn.
        let log = std::fs::metadata(tmp.path().join("oplog")).unwrap().len();
        limit(if n % 2 == 0 { libc::RLIM_INFINITY } else { log + n * 7 % 300 });
        let (path, content) = (format!("file-{}", n % 5), n.to_string().repeat(30).into_bytes());
        match repo.commit_files("main", &[(path.clone(), Some(content.clone()))], Author::Human, "edit") {
            Ok(_) => drop(files.insert(path, content)),
            Err(VcsError::Io { path, .. }) if path == repo.dir().join("oplog") => in_the_log += 1,
            Err(VcsError::Io { .. }) => in_the_storage += 1,
            Err(e) => panic!("{e}"),
        }
        holds(&repo, &files);
    }
    limit(libc::RLIM_INFINITY);
    assert!(in_the_log > 20 && in_the_storage > 20, "{in_the_log} and {in_the_storage}");
    drop(repo);
    std::fs::remove_file(tmp.path().join("refs.json")).unwrap(); // the log alone has it, too
    let repo = open();
    holds(&repo, &files);
    let check = repo.fsck().unwrap();
    assert!(check.missing.is_empty() && check.corrupt.is_empty() && check.verified == check.reachable, "{check:?}");
}
