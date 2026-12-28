use mlc_protocol::Author;
use mlc_vcs::{PERSON_BRANCH, Repo, VcsError};
use std::fs;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// `git init` for a person T. What is set here counts before the settings of whoever runs the tests: their key signs nothing.
fn init(dir: &Path, branch: &str) {
    git(dir, &["init", "-q", "-b", branch]);
    for (name, value) in [("user.name", "T"), ("user.email", "t@t"), ("commit.gpgsign", "false")] {
        git(dir, &["config", name, value]);
    }
}

#[test]
fn export_git_writes_side_branch_only() {
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("git not installed; skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let proj = t.path().join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(proj.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(proj.join(".gitignore"), "target/\n").unwrap();
    init(&proj, "trunk");
    git(&proj, &["-c", "user.name=T", "-c", "user.email=t@t", "add", "."]);
    git(&proj, &["-c", "user.name=T", "-c", "user.email=t@t", "commit", "-q", "-m", "initial"]);
    let head_before = git(&proj, &["rev-parse", "HEAD"]);

    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    repo.import_dir(&proj, "main", Author::Human, "import").unwrap();
    repo.create_branch("agent/x", "main", None).unwrap();
    repo.commit_files(
        "agent/x",
        &[
            ("src/main.rs".into(), Some(b"fn main() { println!(\"agent\"); }\n".to_vec())),
            ("src/new/mod.rs".into(), Some(b"// new\n".to_vec())),
        ],
        Author::Human,
        "agent work",
    )
    .unwrap();

    let sha = repo.export_git("agent/x", &proj).unwrap();
    assert_eq!(sha.len(), 40);
    let log = git(&proj, &["log", "--format=%H %s", "malachite/agent/x"]);
    assert!(log.starts_with(&format!("{sha} agent work")), "{log}");
    let shown = git(&proj, &["show", "malachite/agent/x:src/main.rs"]);
    assert_eq!(shown, "fn main() { println!(\"agent\"); }\n");
    assert_eq!(git(&proj, &["show", "malachite/agent/x:src/new/mod.rs"]), "// new\n");
    // HEAD / worktree untouched.
    assert_eq!(git(&proj, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(git(&proj, &["symbolic-ref", "HEAD"]).trim(), "refs/heads/trunk");
    assert_eq!(fs::read_to_string(proj.join("src/main.rs")).unwrap(), "fn main() {}\n");
    assert_eq!(git(&proj, &["status", "--porcelain"]), "");
    git(&proj, &["fsck", "--no-progress"]);

    // Exporting again without changes is idempotent; a new commit adds a child.
    assert_eq!(repo.export_git("agent/x", &proj).unwrap(), sha);
    repo.commit_files("agent/x", &[("src/new/mod.rs".into(), None)], Author::Human, "remove").unwrap();
    let sha2 = repo.export_git("agent/x", &proj).unwrap();
    assert_ne!(sha2, sha);
    let parents = git(&proj, &["log", "-1", "--format=%P", "malachite/agent/x"]);
    assert_eq!(parents.trim(), sha);
    assert_eq!(git(&proj, &["ls-tree", "-r", "--name-only", "malachite/agent/x"]), ".gitignore\nsrc/main.rs\n");

    // Not a git repo.
    let plain = t.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    assert!(matches!(repo.export_git("agent/x", &plain), Err(VcsError::NotAGitRepo(_))));
}

/// Commit everything in `dir` at `seconds` from now, as far as git knows.
fn commit_at(dir: &Path, seconds: i64, message: &str) -> String {
    let time = format!("{} +0000", mlc_protocol::now_ms() as i64 / 1000 + seconds);
    git(dir, &["add", "."]);
    let user = ["-c", "user.name=T", "-c", "user.email=t@t"];
    let out = Command::new("git")
        .args(user)
        .args(["commit", "-q", "-m", message])
        .current_dir(dir)
        .envs([("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_COMMITTER_DATE", &time)])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    git(dir, &["rev-parse", "HEAD"]).trim().to_string()
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        fs::write(dir.join(path), text).unwrap();
    }
}

fn agent(repo: &Repo, files: &[(&str, Option<&str>)]) {
    let files: Vec<_> = files.iter().map(|(p, c)| (p.to_string(), c.map(|c| c.as_bytes().to_vec()))).collect();
    repo.commit_files("main", &files, Author::System, "agents were here").unwrap();
}

/// A folder in git, imported as Malachite does it. Returns the commit that is checked out.
fn imported(t: &Path) -> (std::path::PathBuf, Repo, String) {
    let proj = t.join("proj");
    fs::create_dir(&proj).unwrap();
    init(&proj, "trunk");
    write(&proj, &[("a", "1\n2\n3\n4\n5\n"), ("b", "b\n"), (".gitignore", "made/\n"), ("made/by-hand", "tracked\n")]);
    git(&proj, &["add", "-f", "made/by-hand"]);
    let start = commit_at(&proj, -100, "start");
    let repo = Repo::init_or_open(t.join("vcs")).unwrap();
    repo.import_dir(&proj, "main", Author::System, "Import proj").unwrap();
    (proj, repo, start)
}

const MERGE: [&str; 7] = ["-c", "user.name=T", "-c", "user.email=t@t", "merge", "--no-edit", "malachite/main"];

/// What people do: go on in git while agents work, then merge. Nothing of theirs is lost,
/// and they are never told that the histories are unrelated.
#[test]
fn an_export_merges_into_the_folder_it_came_from() {
    let t = tempfile::tempdir().unwrap();
    let (proj, repo, start) = imported(t.path());
    // An edit that was not committed when Malachite took the folder is not the agents'.
    write(&proj, &[("a", "one\n2\n3\n4\n5\n"), ("c", "c\n")]);
    agent(&repo, &[("a", Some("1\n2\n3\n4\nfive\n")), ("new/file", Some("new\n")), ("b", None)]);
    let mine = commit_at(&proj, 100, "went on");
    let sha = repo.export_git("main", &proj).unwrap();
    assert_eq!(git(&proj, &["log", "-1", "--format=%P", &sha]).trim(), start);
    let brought = git(&proj, &["diff", "--name-status", &start, "malachite/main"]);
    assert_eq!(brought, "M\ta\nD\tb\nA\tnew/file\n");
    git(&proj, &MERGE);
    assert_eq!(fs::read_to_string(proj.join("a")).unwrap(), "one\n2\n3\n4\nfive\n");
    assert!(proj.join("new/file").exists() && proj.join("c").exists() && proj.join("made/by-hand").exists() && !proj.join("b").exists());
    assert_eq!(git(&proj, &["log", "-1", "--format=%P"]).trim(), format!("{mine} {sha}"));

    // The next one goes on from there. So it does when git's log of the folder has ended.
    for n in 0..2 {
        assert_eq!(repo.export_git("main", &proj).unwrap(), git(&proj, &["rev-parse", "malachite/main"]).trim(), "nothing is new");
        agent(&repo, &[("new/file", Some(&format!("new {n}\n")))]);
        let before = git(&proj, &["rev-parse", "malachite/main"]);
        let sha = repo.export_git("main", &proj).unwrap();
        assert_eq!(git(&proj, &["log", "-1", "--format=%P", &sha]), before);
        assert_eq!(git(&proj, &["diff", "--name-only", before.trim(), &sha]), "new/file\n");
        git(&proj, &MERGE);
        fs::remove_file(proj.join(".git/logs/HEAD")).unwrap();
    }
    assert_eq!(fs::read_to_string(proj.join("new/file")).unwrap(), "new 1\n");
    git(&proj, &["fsck", "--no-progress"]);
}

/// An export from before that was the first commit of a history of its own.
#[test]
fn an_export_that_was_on_its_own_is_joined() {
    let t = tempfile::tempdir().unwrap();
    let (proj, repo, start) = imported(t.path());
    let old = git(&proj, &["-c", "user.name=T", "-c", "user.email=t@t", "commit-tree", "HEAD^{tree}", "-m", "old export"]);
    git(&proj, &["update-ref", "refs/heads/malachite/main", old.trim()]);
    let sha = repo.export_git("main", &proj).unwrap();
    assert_eq!(git(&proj, &["log", "-1", "--format=%P", &sha]).trim(), format!("{} {start}", old.trim()));
    assert_eq!(repo.export_git("main", &proj).unwrap(), sha, "nothing is new");
    agent(&repo, &[("b", Some("changed\n"))]);
    repo.export_git("main", &proj).unwrap();
    git(&proj, &MERGE);
    assert_eq!(fs::read_to_string(proj.join("b")).unwrap(), "changed\n");
}

/// What the person has committed to Malachite they have in git, too: it is not brought back
/// to them as something of the agents.
#[test]
fn the_fork_moves_with_what_the_person_commits() {
    let t = tempfile::tempdir().unwrap();
    let (proj, repo, start) = imported(t.path());
    repo.create_branch(PERSON_BRANCH, "main", None).unwrap();
    agent(&repo, &[("b", Some("agents\n"))]);
    write(&proj, &[("a", "mine\n")]);
    std::thread::sleep(std::time::Duration::from_millis(1100)); // git's log knows seconds only
    let mine = commit_at(&proj, 0, "mine");
    repo.import_dir(&proj, PERSON_BRANCH, Author::Human, "mine").unwrap();
    // It is not on `main` yet, so that still leaves where it did.
    let sha = repo.export_git("main", &proj).unwrap();
    assert_eq!(git(&proj, &["log", "-1", "--format=%P", &sha]).trim(), start);
    repo.merge(PERSON_BRANCH, "main").unwrap();
    let next = repo.export_git("main", &proj).unwrap();
    assert_eq!(git(&proj, &["log", "-1", "--format=%P", &next]).trim(), format!("{sha} {mine}"));
    assert_eq!(git(&proj, &["diff", "--name-only", "HEAD", "malachite/main"]), "b\n");
}

/// Malachite takes the files of a submodule for files of the project: agents need them. For
/// git it stays the submodule that it is.
#[test]
fn a_submodule_stays_one() {
    let t = tempfile::tempdir().unwrap();
    let lib = t.path().join("lib");
    fs::create_dir(&lib).unwrap();
    init(&lib, "trunk");
    write(&lib, &[("x", "x\n")]);
    let pinned = commit_at(&lib, -200, "lib");
    let (proj, _, _) = imported(t.path());
    git(&proj, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", lib.to_str().unwrap(), "deep/lib"]);
    commit_at(&proj, -50, "with a submodule");
    let repo = Repo::init_or_open(t.path().join("vcs2")).unwrap();
    repo.import_dir(&proj, "main", Author::System, "Import proj").unwrap();
    assert!(repo.list_files(&repo.head("main").unwrap()).unwrap().contains(&"deep/lib/x".to_string()));
    agent(&repo, &[("deep/lib/x", Some("agents\n")), ("deep/other", Some("new\n"))]);
    let sha = repo.export_git("main", &proj).unwrap();
    assert_eq!(git(&proj, &["ls-tree", &sha, "deep/"]).split_whitespace().collect::<Vec<_>>()[..4], ["160000", "commit", &pinned, "deep/lib"]);
    git(&proj, &MERGE);
    assert_eq!(git(&proj, &["status", "--porcelain"]), "");
    assert!(proj.join("deep/other").exists());
}

/// Nobody knows where the histories split if there was no git yet. Then it is all of the branch, on its own.
#[test]
fn a_folder_without_git_has_no_fork() {
    let t = tempfile::tempdir().unwrap();
    let proj = t.path().join("proj");
    write(&proj, &[("a", "a\n")]);
    let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
    repo.import_dir(&proj, "main", Author::System, "Import proj").unwrap();
    init(&proj, "trunk");
    for text in ["b\n", "c\n"] {
        let sha = repo.export_git("main", &proj).unwrap();
        assert_eq!(git(&proj, &["log", "--format=%P", &sha]).trim(), "");
        assert_eq!(git(&proj, &["ls-tree", "-r", "--name-only", &sha]), "a\n");
        write(&proj, &[("b", text)]);
        commit_at(&proj, 100, "later");
    }
}
