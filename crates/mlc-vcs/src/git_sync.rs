//! `main` and a branch of the project's git repository are kept the same (docs/specs/git-sync.md).
//!
//! What is new in git comes in first: as a change on a branch of its own, [`GIT_BRANCH`], which the
//! caller merges into `main` like any other branch. Then git's branch gets what `main` has, as one
//! commit on top of its own. So git's branch only moves forward and never loses anything, and what
//! clashes is settled in Malachite, not in the person's folder.
//!
//! `git.json` says where the two met last: a commit in git that has the same files as the head of
//! [`GIT_BRANCH`]. Only what changed since goes over, by content. That is why it does not matter if
//! somebody rewrites git's history, or if this stops halfway: the next time finds the same files
//! on both sides.

use crate::MAIN_BRANCH;
use crate::error::{IoCtx, Result, VcsError};
use crate::folder::PERSON_BRANCH;
use crate::fsutil;
use crate::git::{Fork, changes_since, exported, gerr, set_branch, tip, write, write_commit};
use crate::git_run::{ask, check_in, check_out, complaint, git};
use crate::repo::{FolderFile, Repo, read_folder_file};
use crate::tree_ops::{TreeChange, diff_trees};
use gix::bstr::ByteSlice;
use mlc_protocol::ChangesetId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// What git's branch has.
pub const GIT_BRANCH: &str = "git";

const FILE: &str = "git.json";
/// Most changes whose words go into one commit or change.
const LISTED: usize = 50;

/// How `main` and git stand after [`Repo::sync_git`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitSync {
    /// No git branch goes with `main`: the folder is no git repository, or the person does not want it.
    Off,
    /// They are the same. `moved`: the commit that git's branch was at, if it got something now.
    Same { branch: String, moved: Option<String> },
    /// `main` lacks something of git's: merge [`GIT_BRANCH`] into it, then go on.
    Merge { branch: String },
    /// git does not take what `main` has. `files`: the person's own that are in the way.
    Refused { branch: String, files: Vec<String>, why: String },
}

/// Where the two met last.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Met {
    /// The git branch that goes with `main`. None: the person does not want one.
    branch: Option<String>,
    /// Its commit with the files of [`GIT_BRANCH`]. None: they have not met yet.
    commit: Option<String>,
    /// The last change that came from git. `main` has it, or has to get it.
    came: Option<ChangesetId>,
}

impl Repo {
    fn met(&self) -> Result<Option<Met>> {
        let file = self.dir().join(FILE);
        match std::fs::read(&file) {
            Ok(text) => serde_json::from_slice(&text).map(Some).map_err(|e| VcsError::Corrupt(format!("{FILE}: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).at(file),
        }
    }

    fn keep_met(&self, met: &Met) -> Result<()> {
        fsutil::atomic_write_durable(&self.dir().join(FILE), &serde_json::to_vec(met).expect("it encodes"))
    }

    /// Where `head`, a change of ours, leaves git's history, if that is where they met last.
    pub(crate) fn met_in_git(&self, g: &gix::Repository, head: &ChangesetId) -> Result<Option<Fork>> {
        let Some(commit) = self.met()?.and_then(|met| met.commit?.parse().ok()) else { return Ok(None) };
        let folder = self.head(GIT_BRANCH)?;
        Ok((g.find_commit(commit).is_ok() && self.is_ancestor(&folder, head)?).then_some(Fork { commit, folder }))
    }

    /// The last change that came from git, while a branch of it goes with `main`.
    pub(crate) fn came_from_git(&self) -> Result<Option<ChangesetId>> {
        Ok(self.met()?.filter(|met| met.branch.is_some()).and_then(|met| met.came))
    }

    /// Which git branch goes with `main` from now on, and that none does. `Some("")`: the one that did,
    /// or the one that was checked out when Malachite took the folder.
    pub fn follow_git(&self, root: &Path, branch: Option<&str>) -> Result<()> {
        let met = self.met()?.unwrap_or_default();
        let branch = match branch {
            None => None,
            Some("") if met.branch.is_some() => return Ok(()),
            Some(name) => {
                let g = gix::open(root).map_err(|_| VcsError::NotAGitRepo(root.to_path_buf()))?;
                let name = if name.is_empty() { self.branch_taken(&g)? } else { Some(name.to_string()) };
                let name = name.unwrap_or_else(|| MAIN_BRANCH.to_string());
                tip(&g, &name)?.ok_or_else(|| VcsError::NoSuchBranch(name.clone()))?;
                Some(name)
            }
        };
        self.keep_met(&Met { branch, ..met })
    }

    /// Make `root`, a new folder, a git repository whose branch goes with `main`. It begins without files:
    /// [`Repo::sync_git`] brings them.
    pub fn start_git(&self, root: &Path) -> Result<()> {
        let branch = format!("refs/heads/{MAIN_BRANCH}");
        ask(root, &["init", "--quiet"], &[], None)?;
        ask(root, &["symbolic-ref", "HEAD", &branch], &[], None)?;
        let g = gix::open(root).map_err(gerr)?;
        let commit = write(&g, "An empty project".into(), gix::ObjectId::empty_tree(g.object_hash()), vec![])?.to_string();
        ask(root, &["update-ref", &branch, &commit], &[], None)?;
        self.create_empty_branch(GIT_BRANCH, None)?;
        self.create_empty_branch(PERSON_BRANCH, None)?;
        self.keep_met(&Met { branch: Some(MAIN_BRANCH.into()), commit: Some(commit), came: None })
    }

    /// Did they meet, or did the person say which branch goes with `main`?
    pub fn knows_git(&self) -> Result<bool> { Ok(self.met()?.is_some()) }

    /// The git branch that goes with `main`, once they have met.
    pub fn git_branch(&self, root: &Path) -> Result<Option<String>> {
        Ok(self.met()?.and_then(|met| met.branch).filter(|_| root.join(".git").exists()))
    }

    /// What [`Repo::sync_git`] goes by: while it stays the same there is nothing to do. None: there is no git.
    pub fn git_state(&self, root: &Path) -> Result<Option<String>> {
        let Ok(g) = gix::open(root) else { return Ok(None) };
        let checked_out = checked_out(&g)?;
        let branch = match self.met()? {
            Some(met) => met.branch,
            None => checked_out.clone(),
        };
        let Some(branch) = branch else { return Ok(None) };
        let main = self.head(MAIN_BRANCH).unwrap_or(ChangesetId::NULL);
        Ok(Some(format!("{checked_out:?} {branch} {:?} {main}", tip(&g, &branch)?)))
    }

    /// Bring `main` and the git branch that goes with it to the same state. One call at a time.
    pub fn sync_git(&self, root: &Path) -> Result<GitSync> { self.sync_git_to(root, None) }

    /// Bring git's branch to `new`, which `main` is about to be, with a commit on top that takes back whatever is not in
    /// it. If `main` does not get there, the next [`Repo::sync_git`] brings its files again.
    pub fn replace_in_git(&self, root: &Path, new: ChangesetId) -> Result<GitSync> { self.sync_git_to(root, Some(new)) }

    fn sync_git_to(&self, root: &Path, instead: Option<ChangesetId>) -> Result<GitSync> {
        let Ok(g) = gix::open(root) else { return Ok(GitSync::Off) };
        let mut met = match self.met()? {
            Some(met) => met,
            None => Met { branch: self.branch_taken(&g)?, ..Default::default() },
        };
        loop {
            let Some(branch) = met.branch.clone() else { return Ok(GitSync::Off) };
            let Some(commit) = tip(&g, &branch)? else {
                // Renamed? Then the branch that is checked out has what they had when they met.
                let new = checked_out(&g)?.filter(|new| *new != branch);
                let Some((new, had)) = new.zip(met.commit.clone()) else { return Ok(GitSync::Off) };
                if !git(root, &["merge-base", "--is-ancestor", &had, &new], &[], None)?.status.success() {
                    return Ok(GitSync::Off);
                }
                met.branch = Some(new);
                self.keep_met(&met)?;
                continue;
            };
            if met.commit.as_deref() != Some(&*commit.to_string()) {
                self.take_from_git(root, &g, commit, &mut met)?;
            }
            let main = instead.map_or_else(|| self.head(MAIN_BRANCH), Ok)?;
            if let Some(came) = met.came
                && instead.is_none()
                && !self.is_ancestor(&came, &main)?
            {
                // Also if only a merge is left that waits for nothing any more: this takes it away.
                if !self.is_ancestor(&self.head(GIT_BRANCH)?, &main)? || self.pending_merges()?.iter().any(|m| m.brings(GIT_BRANCH, MAIN_BRANCH)) {
                    return Ok(GitSync::Merge { branch });
                }
                // The person has settled it in git, or `main` was replaced: that has now what `main` has.
                met.came = Some(self.merge_base(&came, &main)?);
                self.keep_met(&met)?;
            }
            match self.give_to_git(root, &g, commit, &main, &mut met)? {
                Ok(()) => {
                    let was = commit.to_string();
                    return Ok(GitSync::Same { branch, moved: (met.commit.as_ref() != Some(&was)).then_some(was) });
                }
                // Somebody has committed meanwhile: that comes in first.
                Err(_) if tip(&g, &branch)? != Some(commit) => {}
                Err(Refusal { files, why }) => return Ok(GitSync::Refused { branch, files, why }),
            }
        }
    }

    /// The git branch that was checked out when the project was made: `main` began with its files.
    fn branch_taken(&self, g: &gix::Repository) -> Result<Option<String>> {
        let head = g.head().map_err(gerr)?;
        let first = self.first_change()?;
        let made = if first == ChangesetId::NULL { u64::MAX } else { self.load_changeset(&first)?.time_ms / 1000 };
        let mut then = None;
        let mut log = head.log_iter();
        for line in log.all().map_err(gerr)?.into_iter().flatten().filter_map(|line| line.ok()) {
            let message = line.message.to_str_lossy();
            let Some((from, to)) = message.strip_prefix("checkout: moving from ").and_then(|m| m.split_once(" to ")) else { continue };
            if line.signature.seconds() > made as i64 {
                then.get_or_insert(from.to_string());
                break;
            }
            then = Some(to.to_string());
        }
        match then {
            Some(then) if tip(g, &then)?.is_some() => Ok(Some(then)),
            _ => checked_out(g),
        }
    }

    /// Record what git's branch has at `commit` on [`GIT_BRANCH`].
    fn take_from_git(&self, root: &Path, g: &gix::Repository, commit: gix::ObjectId, met: &mut Met) -> Result<()> {
        let main = self.head(MAIN_BRANCH)?;
        if !self.has_branch(GIT_BRANCH) {
            let start = self.merge_base(&self.folder_as_taken()?, &main)?;
            match start {
                ChangesetId::NULL => self.create_empty_branch(GIT_BRANCH, None)?,
                _ => self.create_branch(GIT_BRANCH, &start.to_hex(), None)?,
            };
        }
        let before = self.head(GIT_BRANCH)?;
        let known = |id: &String| id.parse::<gix::ObjectId>().is_ok_and(|id| g.find_commit(id).is_ok());
        let mut since = met.commit.take().filter(known);
        let commit = commit.to_string();
        // The person has merged `malachite/main` themselves: then this is where the two met last, and
        // whatever they decided in that merge is decided.
        if let Some(export) = exported(g, MAIN_BRANCH)? {
            let id = export.commit.to_string();
            let is_in = |commit: &str| Ok::<_, VcsError>(git(root, &["merge-base", "--is-ancestor", &id, commit], &[], None)?.status.success());
            if is_in(&commit)? && !since.as_deref().map(is_in).transpose()?.unwrap_or(false) && self.has(&export.folder, &main)? {
                self.inner.refs.cas(GIT_BRANCH, before, export.folder, "reset", "merged in git")?;
                since = Some(id);
            }
        }
        let dir = tempfile::tempdir()?;
        let mut files = BTreeMap::new();
        check_out(root, "", since.as_deref(), &commit, dir.path(), &mut files)?;
        let message = said(root, since.as_deref(), &commit)?;
        let start = self.head(GIT_BRANCH)?;
        let now = self.import_files(&dir.path().join("files"), GIT_BRANCH, &message, &files)?.id;
        if diff_trees(self.store(), &self.tree_of(&now)?, &self.tree_of(&main)?)?.is_empty() {
            // `main` has all of it: git got it from there, or the person made the same change twice.
            if now != main {
                self.inner.refs.cas(GIT_BRANCH, now, main, "reset", "the same as main")?;
            }
            met.came.get_or_insert(start);
        } else if now != start || met.came.is_none() {
            met.came = Some(now);
        }
        met.commit = Some(commit);
        self.keep_met(met)?;
        self.folder_follows(g, met, &before)
    }

    /// Is `change` known here, and in the history of `main`?
    fn has(&self, change: &ChangesetId, main: &ChangesetId) -> Result<bool> {
        match self.is_ancestor(change, main) {
            Err(e) if e.is_not_found() || matches!(e, VcsError::NoLongerAvailable(_)) => Ok(false),
            known => known,
        }
    }

    /// Put what `main` has on top of `commit`, the head of git's branch.
    fn give_to_git(&self, root: &Path, g: &gix::Repository, commit: gix::ObjectId, main: &ChangesetId, met: &mut Met) -> Result<std::result::Result<(), Refusal>> {
        let before = self.head(GIT_BRANCH)?;
        if before != *main {
            let fork = Fork { commit, folder: before };
            let changes = changes_since(self, g, &fork, &self.tree_of(main)?)?;
            let tree = check_in(self, root, commit, &changes)?;
            let mut next = commit;
            if tree != g.find_commit(commit).map_err(gerr)?.tree_id().map_err(gerr)? {
                next = self.commit_on(g, &fork, main, tree)?;
                let branch = met.branch.as_deref().unwrap_or(MAIN_BRANCH);
                if let Err(refusal) = forward(root, branch, next, &changes)? {
                    return Ok(Err(refusal));
                }
            }
            self.inner.refs.cas(GIT_BRANCH, before, *main, "reset", "given to git")?;
            met.commit = Some(next.to_string());
            self.keep_met(met)?;
        }
        self.folder_follows(g, met, &before)?;
        Ok(Ok(()))
    }

    /// The commit on top of git's branch that has the files of `main`, as git's branch `malachite/main`.
    fn commit_on(&self, g: &gix::Repository, fork: &Fork, main: &ChangesetId, tree: gix::ObjectId) -> Result<gix::ObjectId> {
        let prev = tip(g, &format!("malachite/{MAIN_BRANCH}"))?;
        if let Some(prev) = prev {
            let made = g.find_commit(prev).map_err(gerr)?;
            if made.tree_id().map_err(gerr)? == tree && made.parent_ids().map(|p| p.detach()).eq([fork.commit]) {
                return Ok(prev);
            }
        }
        let new = |id: &ChangesetId| Ok::<_, VcsError>(!self.is_ancestor(id, &fork.folder)?);
        let mut words = Vec::new();
        for change in self.log_from(main, 4 * LISTED)?.into_iter().filter(|c| c.parents.len() < 2) {
            if new(&change.id)? {
                words.push(change.message);
            }
        }
        let head = self.load_changeset(main)?;
        if words.is_empty() {
            words.push(head.message.clone());
        }
        let next = write_commit(g, MAIN_BRANCH, (main, &head), in_one(&words, words.len()), tree, vec![fork.commit], Some(fork))?;
        set_branch(g, MAIN_BRANCH, prev, next, main)?;
        Ok(next)
    }

    /// What git's branch has is not the person's change to the folder, where that branch is checked out.
    /// `before`: what [`GIT_BRANCH`] had.
    fn folder_follows(&self, g: &gix::Repository, met: &Met, before: &ChangesetId) -> Result<()> {
        let (line, git) = (self.folder_as_taken()?, self.head(GIT_BRANCH)?);
        if checked_out(g)? != met.branch || line == git || !(line == *before || self.is_ancestor(&line, &git)?) {
            return Ok(());
        }
        if self.has_branch(PERSON_BRANCH) {
            self.inner.refs.cas(PERSON_BRANCH, line, git, "reset", "the same as git")
        } else {
            self.create_branch(PERSON_BRANCH, &git.to_hex(), None).map(drop)
        }
    }
}

/// The branch that is checked out in the project's folder.
fn checked_out(g: &gix::Repository) -> Result<Option<String>> {
    Ok(g.head_name().map_err(gerr)?.map(|name| name.shorten().to_string()))
}

struct Refusal {
    files: Vec<String>,
    why: String,
}

/// What the commits say that came.
fn said(root: &Path, from: Option<&str>, to: &str) -> Result<String> {
    let short = &to[..to.len().min(12)];
    let Some(from) = from else { return Ok(format!("The files in git at {short}")) };
    let range = format!("{from}..{to}");
    let log = ask(root, &["log", "-z", "--no-show-signature", "--format=%B", &format!("--max-count={LISTED}"), &range], &[], None)?;
    let words: Vec<String> = log.split(|b| *b == 0).map(|m| String::from_utf8_lossy(m).trim().to_string()).filter(|m| !m.is_empty()).collect();
    let count = ask(root, &["rev-list", "--count", &range], &[], None)?;
    let count = String::from_utf8_lossy(&count).trim().parse().unwrap_or(words.len());
    Ok(if words.is_empty() { format!("git went back to {short}") } else { in_one(&words, count) })
}

/// Several messages, the newest first, as one: that one's first line, then all first lines.
fn in_one(messages: &[String], count: usize) -> String {
    let first_line = |m: &String| m.lines().next().unwrap_or("").trim().to_string();
    if count < 2 {
        return messages.first().map(|m| m.trim_end().to_string()).unwrap_or_default();
    }
    let mut out = format!("{} (and {} more)\n", first_line(&messages[0]), count - 1);
    for m in messages.iter().take(LISTED) {
        out.push_str(&format!("\n* {}", first_line(m)));
    }
    if count > LISTED {
        out.push_str(&format!("\n* and {} more", count - LISTED));
    }
    out
}

/// Move git's `branch` on to `next`, which has `changes` on top of it. Where it is checked out, git
/// brings the files along: it leaves alone what is not committed, and does nothing if that is in the way.
fn forward(root: &Path, branch: &str, next: gix::ObjectId, changes: &[TreeChange]) -> Result<std::result::Result<(), Refusal>> {
    let folders = ask(root, &["worktree", "list", "--porcelain"], &[], None)?;
    let folders = String::from_utf8_lossy(&folders);
    let here = format!("branch refs/heads/{branch}");
    let folder = folders.split("\n\n").find(|f| f.lines().any(|l| l == here)).and_then(|f| f.lines().next()?.strip_prefix("worktree "));
    let out = match folder.map(Path::new) {
        Some(folder) => {
            // What the person has committed to Malachite is in the folder already. Git takes it for an
            // edit that is in the way, until it is told.
            let there: Vec<&str> = changes.iter().filter(|c| has(folder, c)).map(|c| c.0.as_str()).collect();
            if !there.is_empty() {
                ask(folder, &["add", "-f", "--pathspec-from-file=-", "--pathspec-file-nul"], there.join("\0").as_bytes(), None)?;
            }
            // A file that is ignored is the person's as well (`.env`): git would replace it without a word.
            git(folder, &["merge", "--quiet", "--ff-only", "--no-autostash", "--no-overwrite-ignore", &next.to_string()], &[], None)?
        }
        None => {
            let refs = format!("refs/heads/malachite/{MAIN_BRANCH}:refs/heads/{branch}");
            git(root, &["fetch", "--quiet", "--no-tags", "--no-prune", "--no-write-fetch-head", "--no-recurse-submodules", ".", &refs], &[], None)?
        }
    };
    if out.status.success() {
        return Ok(Ok(()));
    }
    let files = String::from_utf8_lossy(&out.stderr).lines().filter_map(|l| l.strip_prefix('\t')).map(str::to_string).collect();
    Ok(Err(Refusal { files, why: complaint(&out.stderr) }))
}

/// Has `folder` this file as the change makes it?
fn has(folder: &Path, (path, _, after): &TreeChange) -> bool {
    let now = fsutil::file_at(folder, path).and_then(|f| read_folder_file(&f, None, true).ok());
    matches!((now, after), (Some(FolderFile::File(_, now)), Some(after)) if now.same_content(after))
}
