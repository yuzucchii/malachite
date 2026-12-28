//! What the git program does for us. It takes files out of a repository and puts them in as it does
//! for the person: with its line endings, and with Git LFS.

use crate::error::{IoCtx, Result, VcsError};
use crate::fsutil;
use crate::id::ObjectKind;
use crate::object::EntryKind;
use crate::repo::Repo;
use crate::tree_ops::TreeChange;
use gix::bstr::ByteSlice;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

/// The tree without files: git knows it in every repository.
const NO_FILES: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

static PATH: OnceLock<fn() -> Option<String>> = OnceLock::new();

/// Look for git, and for what it calls (Git LFS), in the PATH that `path` gives instead of in the one of this process.
/// mlcd has the bare one of a LaunchAgent; the person's git may be Homebrew's.
pub fn find_git_in(path: fn() -> Option<String>) {
    let _ = PATH.set(path);
}

/// Run git in `root`. No hook runs: it may be a file of the project, which agents change. Nobody is
/// asked for a password. `index`: one of ours instead of the person's.
pub(crate) fn git(root: &Path, args: &[&str], input: &[u8], index: Option<&Path>) -> Result<Output> {
    let mut git = Command::new("git");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        git.env_remove(name);
    }
    if let Some(index) = index {
        git.env("GIT_INDEX_FILE", index);
    }
    if let Some(path) = PATH.get().and_then(|path| path()) {
        git.env("PATH", path);
    }
    git.envs([("LC_ALL", "C"), ("GIT_TERMINAL_PROMPT", "0"), ("GIT_LITERAL_PATHSPECS", "1")]);
    // What `git init` makes has to be something that gix can read.
    git.envs([("GIT_DEFAULT_HASH", "sha1"), ("GIT_DEFAULT_REF_FORMAT", "files")]);
    git.args(["-c", "core.hooksPath=/dev/null", "-C"]).arg(root).args(args);
    git.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = git.spawn().map_err(|e| VcsError::Git(format!("git does not start: {e}")))?;
    // Git may stop before it has read all of it; then it says why.
    let _ = child.stdin.take().expect("it is a pipe").write_all(input);
    Ok(child.wait_with_output()?)
}

/// [`git`] that has to work: what it prints.
pub(crate) fn ask(root: &Path, args: &[&str], input: &[u8], index: Option<&Path>) -> Result<Vec<u8>> {
    let out = git(root, args, input, index)?;
    if out.status.success() { Ok(out.stdout) } else { Err(VcsError::Git(complaint(&out.stderr))) }
}

/// What git says went wrong: the first line about it.
pub(crate) fn complaint(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr).replace("refs/heads/", "");
    let about = |l: &str| l.strip_prefix("fatal: ").or(l.strip_prefix("error: ")).map(str::to_string);
    text.lines().find_map(about).or(text.lines().next().map(str::to_string)).unwrap_or_else(|| "it gives no reason".into())
}

/// Write the files that differ between two commits into `<dir>/files`, as git puts them into a folder:
/// with its line endings, with what Git LFS stores elsewhere. `names` gets all that differ, and whether
/// they are there. Without `from` that is every file, and every one that was deleted ever.
pub(crate) fn check_out(root: &Path, sub: &str, from: Option<&str>, to: &str, dir: &Path, names: &mut BTreeMap<String, bool>) -> Result<()> {
    let at = root.join(sub);
    let differ = ask(&at, &["diff-tree", "-r", "-z", "--raw", "--no-renames", from.unwrap_or(NO_FILES), to], &[], None)?;
    let mut write = Vec::new();
    let mut submodules = Vec::new();
    let mut fields = differ.split(|b| *b == 0);
    // Pairs of ":<mode> <mode> <id> <id> <letter>" and the path.
    while let (Some(what), Some(path)) = (fields.next().filter(|f| !f.is_empty()), fields.next()) {
        let Ok(path) = std::str::from_utf8(path) else {
            tracing::warn!("a file in git whose name is not UTF-8 is left out: {}", path.to_str_lossy());
            continue;
        };
        let what = String::from_utf8_lossy(what);
        let what: Vec<&str> = what.trim_start_matches(':').split(' ').collect();
        let [was, is, old, new, _] = what[..] else { return Err(VcsError::Git(format!("unexpected answer: {what:?}"))) };
        const SUBMODULE: &str = "160000";
        if was == SUBMODULE || is == SUBMODULE {
            submodules.push((format!("{sub}{path}/"), (was == SUBMODULE).then(|| old.to_string()), if is == SUBMODULE { new.to_string() } else { NO_FILES.into() }));
        }
        let is_there = is != SUBMODULE && is != "000000";
        if was != SUBMODULE || is_there {
            names.insert(format!("{sub}{path}"), is_there);
        }
        if is_there {
            write.extend_from_slice(path.as_bytes());
            write.push(0);
        }
    }
    if from.is_none() {
        let gone = ask(&at, &["log", "-z", "--no-show-signature", "--no-renames", "--diff-filter=D", "--name-only", "--format=", to], &[], None)?;
        for path in gone.split(|b| *b == 0).filter_map(|p| std::str::from_utf8(p).ok()).filter(|p| !p.is_empty()) {
            names.entry(format!("{sub}{path}")).or_insert(false);
        }
    }
    if !write.is_empty() {
        let files = dir.join("files").join(sub);
        std::fs::create_dir_all(&files).at(&files)?;
        let index = dir.join("index");
        ask(&at, &["read-tree", to], &[], Some(&index))?;
        ask(&at, &["checkout-index", "-z", "--stdin", &format!("--prefix={}/", files.display())], &write, Some(&index))?;
    }
    for (sub, from, to) in submodules {
        // Agents have the files of a submodule like every other. Without its repository they stay as they are.
        if !root.join(&sub).join(".git").exists() {
            tracing::info!("the submodule {sub} is not checked out");
        } else if let Err(e) = check_out(root, &sub, from.as_deref(), &to, dir, names) {
            tracing::warn!("the submodule {sub}: {e}");
        }
    }
    Ok(())
}

/// The tree of a commit with `changes` made to it. What git has and the project never had stays:
/// files that are ignored but tracked, submodules as such.
pub(crate) fn check_in(repo: &Repo, root: &Path, commit: gix::ObjectId, changes: &[TreeChange]) -> Result<gix::ObjectId> {
    let dir = tempfile::tempdir()?;
    let (files, index) = (dir.path().join("files"), dir.path().join("index"));
    std::fs::create_dir(&files).at(&files)?;
    let (mut gone, mut made) = (Vec::new(), Vec::new());
    for (path, _, now) in changes {
        let list = if now.is_some() { &mut made } else { &mut gone };
        list.extend_from_slice(path.as_bytes());
        list.push(0);
        if let Some(m) = now {
            let text = repo.store().get_kind(&m.hash, ObjectKind::Blob)?;
            fsutil::write_entry(&files.join(path), &text, m.exec, m.kind == EntryKind::Symlink)?;
        }
    }
    ask(root, &["read-tree", &commit.to_string()], &[], Some(&index))?;
    ask(root, &["update-index", "-z", "--force-remove", "--stdin"], &gone, Some(&index))?;
    if !made.is_empty() {
        let files = format!("--work-tree={}", files.display());
        ask(root, &[&files, "add", "-f", "--pathspec-from-file=-", "--pathspec-file-nul"], &made, Some(&index))?;
    }
    let tree = ask(root, &["write-tree"], &[], Some(&index))?;
    String::from_utf8_lossy(&tree).trim().parse().map_err(|e| VcsError::Git(format!("{e}")))
}
