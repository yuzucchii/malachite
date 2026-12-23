use mlc_protocol::{AgentId, Author, FileChangeKind};
use mlc_vcs::{PutAway, Repo, RepoOptions, VcsError};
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
    write(&src, "src/lib.rs", "pub fn a() {}\n");
    write(&src, "src/util/mod.rs", "// util\n");
    repo.import_dir(&src, "main", Author::Human, "import").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actor_workflow() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    let agent = AgentId::new();
    repo.create_branch("agent/a", "main", Some(agent)).unwrap();
    let wd = t.path().join("work/a");
    let ws = repo.workspace("agent/a", &wd).await.unwrap();
    assert_eq!(fs::read_to_string(wd.join("src/lib.rs")).unwrap(), "pub fn a() {}\n");
    // Each file is a clone of its entry in the shared fingerprint cache.
    let fp = mlc_vcs::ObjectId::compute(mlc_vcs::ObjectKind::Blob, b"pub fn a() {}\n").to_hex();
    let entry = repo.dir().join("cache/fp").join(&fp[..2]).join(&fp);
    assert_eq!(fs::read_to_string(&entry).unwrap(), "pub fn a() {}\n");
    assert!(!repo.dir().join("checkouts").exists());
    assert!(ws.status().await.unwrap().is_empty());
    assert_eq!(ws.commit(Author::Agent(agent), "nothing").await.unwrap(), None);

    // Edit, add, delete.
    write(&wd, "src/lib.rs", "pub fn a() { 1 }\n");
    write(&wd, "src/new.rs", "new\n");
    fs::remove_file(wd.join("README.md")).unwrap();
    let st = ws.status().await.unwrap();
    let kinds: Vec<(&str, FileChangeKind)> = st.iter().map(|c| (c.path.as_str(), c.kind)).collect();
    assert_eq!(
        kinds,
        vec![
            ("README.md", FileChangeKind::Removed),
            ("src/lib.rs", FileChangeKind::Modified),
            ("src/new.rs", FileChangeKind::Added)
        ]
    );
    let d = ws.diff().await.unwrap();
    assert!(d[1].diff.as_ref().unwrap().contains("+pub fn a() { 1 }"));
    let c1 = ws.commit(Author::Agent(agent), "edit").await.unwrap().unwrap();
    assert_eq!(c1.files_changed, 3);
    assert_eq!(ws.head().await.unwrap(), c1.id);
    assert_eq!(repo.head("agent/a").unwrap(), c1.id);
    assert!(ws.status().await.unwrap().is_empty());

    // delete_file + restore (from trash for uncommitted, from head for tracked).
    write(&wd, "scratch/tmp.txt", "untracked\n");
    let del = ws.delete_file("scratch").await.unwrap();
    assert_eq!(del, vec!["scratch/tmp.txt".to_string()]);
    assert!(!wd.join("scratch").exists());
    let back = ws.restore("scratch/tmp.txt", None).await.unwrap();
    assert_eq!(back, vec!["scratch/tmp.txt".to_string()]);
    assert_eq!(fs::read_to_string(wd.join("scratch/tmp.txt")).unwrap(), "untracked\n");
    ws.delete_file("src/lib.rs").await.unwrap();
    assert_eq!(ws.status().await.unwrap().len(), 2);
    ws.restore("src", None).await.unwrap();
    assert_eq!(fs::read_to_string(wd.join("src/lib.rs")).unwrap(), "pub fn a() { 1 }\n");
    assert!(matches!(ws.delete_file("../etc").await, Err(VcsError::InvalidPath(_))));
    // restore a deleted-and-committed file from an older changeset
    let imported = repo.log("main", 1).unwrap()[0].id;
    ws.restore("README.md", Some(imported)).await.unwrap();
    assert_eq!(fs::read_to_string(wd.join("README.md")).unwrap(), "readme\n");
    fs::remove_file(wd.join("README.md")).unwrap();
    fs::remove_dir_all(wd.join("scratch")).unwrap();
    assert!(ws.status().await.unwrap().is_empty());

    // sync_from main after main moves.
    repo.commit_files("main", &[("src/util/mod.rs".into(), Some(b"// util v2\n".to_vec()))], Author::Human, "main edit")
        .unwrap();
    write(&wd, "dirty.txt", "x");
    assert!(matches!(ws.sync_from("main", Author::Agent(agent)).await, Err(VcsError::Dirty)));
    fs::remove_file(wd.join("dirty.txt")).unwrap();
    let out = ws.sync_from("main", Author::Agent(agent)).await.unwrap();
    assert!(out.conflicts.is_empty());
    assert_eq!(fs::read_to_string(wd.join("src/util/mod.rs")).unwrap(), "// util v2\n");
    assert_eq!(ws.head().await.unwrap(), out.head);
    assert!(ws.status().await.unwrap().is_empty());

    // Concurrent head move underneath a dirty workspace: another file changed, so the working copy takes it and the
    // commit goes on top. (The same file changed: `landing.rs`.)
    let outside = repo.commit_files("agent/a", &[("other.txt".into(), Some(b"from outside\n".to_vec()))], Author::Human, "outside")
        .unwrap();
    write(&wd, "mine.txt", "mine\n");
    let c = ws.commit(Author::Agent(agent), "mine").await.unwrap().unwrap();
    assert_eq!(c.parents, [outside.id]);
    assert_eq!(fs::read_to_string(wd.join("other.txt")).unwrap(), "from outside\n");
    assert!(ws.status().await.unwrap().is_empty());
    assert_eq!(repo.read_file(&c.id, "mine.txt").unwrap(), b"mine\n");

    // Second open of the same workdir attaches to the live actor.
    let ws2 = repo.workspace("agent/a", &wd).await.unwrap();
    assert_eq!(ws2.head().await.unwrap(), c.id);
    ws.close().await.unwrap();
    assert!(matches!(ws2.status().await, Err(VcsError::ActorClosed)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_restarts_after_panic_and_reopen_persists() {
    let t = tempfile::tempdir().unwrap();
    let wd = t.path().join("work/b");
    let head = {
        let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
        seed(&repo, t.path());
        repo.create_branch("agent/b", "main", None).unwrap();
        let ws = repo.workspace("agent/b", &wd).await.unwrap();
        write(&wd, "pending.txt", "pending\n");
        assert!(matches!(ws.inject_panic().await, Err(VcsError::ActorCrashed)));
        // Next message is handled by a restarted actor that rebuilt its state from disk.
        let st = ws.status().await.unwrap();
        assert_eq!(st.len(), 1);
        assert_eq!(ws.restarts(), 1);
        let c = ws.commit(Author::Human, "after crash").await.unwrap().unwrap();
        write(&wd, "uncommitted.txt", "u\n");
        ws.close().await.unwrap();
        c.id
    };
    // Reopen repo + workspace: base and working copy are preserved.
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    let ws = repo.workspace("agent/b", &wd).await.unwrap();
    assert_eq!(ws.head().await.unwrap(), head);
    let st = ws.status().await.unwrap();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].path, "uncommitted.txt");
    // A second workspace of the same branch elsewhere gets a fresh clone.
    let wd2 = t.path().join("work/b2");
    let ws2 = repo.workspace("agent/b", &wd2).await.unwrap();
    assert_eq!(fs::read_to_string(wd2.join("pending.txt")).unwrap(), "pending\n");
    assert!(!wd2.join("uncommitted.txt").exists());
    assert!(ws2.status().await.unwrap().is_empty());
}

/// 64 actors × 200 commits on separate branches, then merge all into main.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrency_64_actors_200_commits() {
    const ACTORS: usize = 64;
    const COMMITS: usize = 200;
    let t = tempfile::tempdir().unwrap();
    // Default options (fsync on).
    let repo = Repo::open_with(t.path().join("vcs"), RepoOptions::default()).unwrap();
    seed(&repo, t.path());
    let start = std::time::Instant::now();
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
                let p = wd.join(format!("agents/{i}/file{}.txt", j % 10));
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, format!("agent {i} commit {j}\n")).unwrap();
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
    let commit_time = start.elapsed();
    let r2 = repo.clone();
    let merged = tokio::task::spawn_blocking(move || {
        let mut last = None;
        for b in &branches {
            let out = r2.merge(b, "main").unwrap();
            assert!(out.conflicts.is_empty());
            last = Some(out.head);
        }
        last.unwrap()
    })
    .await
    .unwrap();
    eprintln!(
        "{} commits in {:?} ({:.0}/s), merges in {:?}",
        ACTORS * COMMITS,
        commit_time,
        (ACTORS * COMMITS) as f64 / commit_time.as_secs_f64(),
        start.elapsed() - commit_time
    );
    for i in 0..ACTORS {
        assert_eq!(repo.log(&format!("agent/{i}"), 0).unwrap().len(), COMMITS + 1);
        for k in 0..10 {
            let j = COMMITS - 10 + k;
            let data = repo.read_file(&merged, &format!("agents/{i}/file{}.txt", j % 10)).unwrap();
            assert_eq!(data, format!("agent {i} commit {j}\n").into_bytes());
        }
    }
    assert_eq!(repo.read_file(&merged, "README.md").unwrap(), b"readme\n");
    // 1 import + 64*200 commits + 63 merge changesets (first merge fast-forwards)
    assert_eq!(repo.log("main", 0).unwrap().len(), 1 + ACTORS * COMMITS + ACTORS - 1);
}

/// An agent that is stopped and started again opens its working copy while something still holds a handle of the
/// closed one: the new handle must reach a live actor, not the closed one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopening_after_close_while_an_old_handle_lives_gives_a_live_actor() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    repo.create_branch("agent/r", "main", Some(AgentId::new())).unwrap();
    let wd = t.path().join("work/r");
    let old = repo.workspace("agent/r", &wd).await.unwrap();
    let held = old.clone();
    old.close().await.unwrap();
    let fresh = repo.workspace("agent/r", &wd).await.unwrap();
    assert!(!fresh.is_closed());
    assert!(fresh.status().await.unwrap().is_empty(), "the new handle works");
    assert!(matches!(held.status().await, Err(VcsError::ActorClosed)), "the old one stays closed");
}

/// A file or folder that is there and cannot be read (its mode here, too many open files elsewhere) is not a deleted
/// one: the commit fails and names it instead of removing it from the branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_cannot_be_read_is_not_committed_as_deleted() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    let agent = AgentId::new();
    repo.create_branch("agent/a", "main", Some(agent)).unwrap();
    let wd = t.path().join("work/a");
    let ws = repo.workspace("agent/a", &wd).await.unwrap();
    write(&wd, "new.txt", "new\n");
    let head = repo.head("agent/a").unwrap();
    for (path, shut, open) in [("src/lib.rs", 0o000, 0o644), ("src/util", 0o000, 0o755)] {
        // Touched, so the dirstate cannot answer for the file.
        if path.ends_with(".rs") {
            write(&wd, path, "pub fn a() { 2 }\n");
        }
        mode(&wd.join(path), shut);
        let failed = ws.commit(Author::Agent(agent), "work").await.unwrap_err();
        assert!(matches!(&failed, VcsError::Io { path: p, .. } if p.ends_with(path)), "{failed}");
        assert!(ws.status().await.is_err());
        assert_eq!(repo.head("agent/a").unwrap(), head);
        mode(&wd.join(path), open);
    }
    // Readable again: everything is there. A folder that became a file is a deletion of what was in it.
    fs::remove_dir_all(wd.join("src/util")).unwrap();
    write(&wd, "src/util", "a file now\n");
    ws.commit(Author::Agent(agent), "work").await.unwrap().unwrap();
    assert_eq!(repo.list_files(&repo.head("agent/a").unwrap()).unwrap(), ["README.md", "new.txt", "src/lib.rs", "src/util"]);
}

/// Whoever was told that a workspace is closed (or put away) and opens it again gets one that works, not the old one in
/// its last moment: an agent is turned on right after something looked through its files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_workspace_can_be_opened_at_once() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    let (wd, gone) = (t.path().join("work/a"), t.path().join("gone"));
    for n in 0..600 {
        let ws = repo.workspace("main", &wd).await.unwrap();
        assert!(ws.status().await.is_ok_and(|c| c.is_empty()), "round {n}");
        if n % 2 == 0 {
            ws.close().await.unwrap();
        } else {
            assert_eq!(ws.put_away(&gone, nothing_unsaved()).await.unwrap(), PutAway::Gone);
            fs::remove_dir_all(&gone).unwrap();
        }
        assert!(ws.is_closed(), "round {n}");
    }
}

fn nothing_unsaved() -> mlc_vcs::UnsavedIn { Box::new(|_, _| Vec::new()) }

/// A working copy that was put away is laid out again from its branch, also when the daemon made its empty folder first,
/// and what was deleted before can still be brought back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_working_copy_put_away_comes_back_whole() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    repo.create_branch("agent/a", "main", None).unwrap();
    let (wd, gone) = (t.path().join("work/a"), t.path().join("gone"));
    let ws = repo.workspace("agent/a", &wd).await.unwrap();
    write(&wd, "src/new.rs", "new\n");
    ws.commit(Author::Human, "new").await.unwrap().unwrap();
    write(&wd, "notes.txt", "never committed\n");
    ws.delete_file("notes.txt").await.unwrap();
    assert_eq!(ws.put_away(&gone, nothing_unsaved()).await.unwrap(), PutAway::Gone);
    assert!(!wd.exists() && gone.join("src/new.rs").exists());
    assert!(ws.status().await.is_err() && ws.is_closed(), "nobody asks an actor whose files are gone");

    for makes_the_folder in [true, false] {
        if makes_the_folder {
            fs::create_dir_all(&wd).unwrap();
        }
        let ws = repo.workspace("agent/a", &wd).await.unwrap();
        assert!(ws.status().await.unwrap().is_empty());
        assert_eq!(fs::read_to_string(wd.join("src/new.rs")).unwrap(), "new\n");
        ws.restore("notes.txt", None).await.unwrap();
        assert_eq!(fs::read_to_string(wd.join("notes.txt")).unwrap(), "never committed\n");
        ws.delete_file("notes.txt").await.unwrap();
        fs::remove_dir_all(&gone).unwrap();
        assert_eq!(ws.put_away(&gone, nothing_unsaved()).await.unwrap(), PutAway::Gone);
    }
}

/// The power goes while a working copy is laid out, or somebody writes into its place first: what is missing comes, nothing
/// counts as deleted, and what is there stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_working_copy_that_was_laid_out_in_part_is_laid_out_further() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    let (wd, gone) = (t.path().join("work/a"), t.path().join("gone"));
    let ws = repo.workspace("main", &wd).await.unwrap();
    assert_eq!(ws.put_away(&gone, nothing_unsaved()).await.unwrap(), PutAway::Gone);
    write(&wd, "src/lib.rs", "pub fn a() {}\n");
    write(&wd, "README.md", "mine\n");
    write(&wd, "new.png", "new\n");
    let ws = repo.workspace("main", &wd).await.unwrap();
    let st = ws.status().await.unwrap();
    assert_eq!(st.iter().map(|c| (c.path.as_str(), c.kind)).collect::<Vec<_>>(), [("README.md", FileChangeKind::Modified), ("new.png", FileChangeKind::Added)]);
    assert_eq!((fs::read_to_string(wd.join("README.md")).unwrap(), fs::read_to_string(wd.join("src/util/mod.rs")).unwrap()), ("mine\n".into(), "// util\n".into()));
    // From then on what is deleted is deleted.
    fs::remove_file(wd.join("src/util/mod.rs")).unwrap();
    ws.close().await.unwrap();
    let ws = repo.workspace("main", &wd).await.unwrap();
    assert_eq!(ws.status().await.unwrap().len(), 3);
}

/// An agent that emptied its working copy itself has deleted its files: they do not come back by themselves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_emptied_working_copy_is_not_one_that_was_put_away() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    let wd = t.path().join("work/a");
    let ws = repo.workspace("main", &wd).await.unwrap();
    fs::remove_dir_all(wd.join("src")).unwrap();
    fs::remove_file(wd.join("README.md")).unwrap();
    ws.close().await.unwrap();
    let ws = repo.workspace("main", &wd).await.unwrap();
    assert_eq!(ws.status().await.unwrap().len(), 3);
}

/// Nothing that history does not have goes, and what is written while the working copy is on its way brings it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn put_away_never_takes_unsaved_work() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    let (wd, gone) = (t.path().join("work/a"), t.path().join("gone"));
    let ws = repo.workspace("main", &wd).await.unwrap();
    write(&wd, "README.md", "edited\n");
    assert_eq!(ws.put_away(&gone, nothing_unsaved()).await.unwrap(), PutAway::Uncommitted(vec!["README.md".into()]));
    ws.restore("README.md", None).await.unwrap();

    write(&wd, ".gitignore", "out/\n");
    write(&wd, "out/result.bin", "only here\n");
    ws.commit(Author::Human, "ignore").await.unwrap().unwrap();
    let find: mlc_vcs::UnsavedIn = Box::new(|dir, saved| {
        assert!(dir.join("out/result.bin").exists() && saved("README.md") && !saved("out/result.bin"));
        vec!["out/result.bin".into()]
    });
    assert_eq!(ws.put_away(&gone, find).await.unwrap(), PutAway::Unsaved(vec!["out/result.bin".into()]));
    assert!(wd.join("out/result.bin").exists() && !gone.exists());
    assert!(ws.status().await.unwrap().is_empty(), "it goes on as before");

    // Somebody writes into the folder after it was looked through (an open terminal, a program that still runs).
    let wd2 = gone.clone();
    let writes: mlc_vcs::UnsavedIn = Box::new(move |dir, saved| {
        if dir == wd2 {
            write(dir, "late.txt", "late\n");
        }
        if saved("late.txt") || !dir.join("late.txt").exists() { vec![] } else { vec!["late.txt".into()] }
    });
    assert_eq!(ws.put_away(&gone, writes).await.unwrap(), PutAway::Unsaved(vec!["late.txt".into()]));
    assert_eq!(fs::read_to_string(wd.join("late.txt")).unwrap(), "late\n");
    assert_eq!(ws.status().await.unwrap().len(), 1);
}

/// What history does not have is looked for before anything moves (a crash after the move would find a folder that was
/// not checked), and a check that fails altogether brings the working copy back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_working_copy_moves_only_after_it_was_looked_through() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    seed(&repo, t.path());
    let (wd, gone) = (t.path().join("work/a"), t.path().join("gone"));
    let ws = repo.workspace("main", &wd).await.unwrap();
    write(&wd, ".gitignore", "out/\n");
    write(&wd, "out/film.mov", "only here\n");
    ws.commit(Author::Human, "ignore").await.unwrap().unwrap();
    let (home, to) = (wd.clone(), gone.clone());
    let find: mlc_vcs::UnsavedIn = Box::new(move |dir, _| {
        assert!(dir == home && !to.exists(), "it was moved before it was looked through");
        vec!["out/film.mov".into()]
    });
    assert_eq!(ws.put_away(&gone, find).await.unwrap(), PutAway::Unsaved(vec!["out/film.mov".into()]));

    let to = gone.clone();
    let fails: mlc_vcs::UnsavedIn = Box::new(move |dir, _| if dir == to { panic!("the check fails") } else { vec![] });
    assert!(ws.put_away(&gone, fails).await.is_err());
    assert!(wd.join("out/film.mov").exists() && !gone.exists());
    assert!(ws.status().await.unwrap().is_empty(), "it goes on as before");
}
