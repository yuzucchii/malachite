use mlc_protocol::Author;
use mlc_vcs::{Repo, VcsError};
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
    git(&proj, &["init", "-q", "-b", "trunk"]);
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
