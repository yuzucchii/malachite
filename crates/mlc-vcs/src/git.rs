//! Export to git with gix: writes blobs/trees/a commit into the target
//! repository's object database and moves `refs/heads/malachite/<branch>`.
//! HEAD, the index and the worktree are never touched.
//!
//! The exported branch continues the history of the project's folder ([`Fork`]), so
//! `git merge malachite/<branch>` brings what is new in Malachite and nothing else.

use crate::error::{Result, VcsError};
use crate::git_run::{check_in, commit_as_person};
use crate::id::{ObjectId, ObjectKind};
use crate::object::{Changeset, EntryKind};
use crate::repo::Repo;
use crate::tree_ops::{TreeChange, diff_trees, read_tree};
use gix::bstr::{BStr, ByteSlice};
use gix::objs::tree::{Entry as GitEntry, EntryKind as GitKind};
use gix::refs::Target;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use mlc_protocol::ChangesetId;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Where the exported branch leaves the history of the git repository.
pub(crate) struct Fork {
    /// What was checked out in the project's folder...
    pub(crate) commit: gix::ObjectId,
    /// ...when Malachite took this from it.
    pub(crate) folder: ChangesetId,
}

/// The line in an exported commit that names its [`Fork`]: the commit, then the change.
const FORK: &str = "Malachite-Fork: ";
/// The line that names the change it was made of.
const CHANGE: &str = "Malachite-Changeset: ";

/// The last time that Malachite took something from the folder which the branch has now,
/// and what git had checked out there then: git keeps a log of that (`git reflog`).
/// `None` if nothing was checked out, or the log does not go back that far.
fn fork(repo: &Repo, g: &gix::Repository, head: &ChangesetId) -> Result<Option<Fork>> {
    let git_head = g.head().map_err(gerr)?;
    let mut log = git_head.log_iter();
    let lines = log.all().map_err(gerr)?.into_iter().flatten().filter_map(|line| line.ok());
    let checkouts: Vec<_> = lines.map(|line| (line.signature.seconds(), line.new_oid())).collect();
    let mut folder = repo.folder_as_taken()?;
    while folder != ChangesetId::NULL {
        let cs = repo.load_changeset(&folder)?;
        let then = checkouts.iter().rfind(|(seconds, _)| *seconds <= (cs.time_ms / 1000) as i64);
        if let Some((_, commit)) = then
            && g.find_commit(*commit).is_ok()
            && repo.is_ancestor(&folder, head)?
        {
            return Ok(Some(Fork { commit: *commit, folder }));
        }
        folder = cs.parents.first().copied().unwrap_or(ChangesetId::NULL);
    }
    Ok(None)
}

fn written<'a>(message: &'a BStr, what: &str) -> Option<&'a str> {
    message.lines().rev().find_map(|line| line.strip_prefix(what.as_bytes()))?.to_str().ok()
}

/// The fork that an earlier export has written down.
fn written_fork(message: &BStr) -> Option<Fork> {
    let (commit, folder) = written(message, FORK)?.split_once(' ')?;
    Some(Fork { commit: commit.parse().ok()?, folder: ChangesetId::from_hex(folder)? })
}

/// The last export of `branch`: its commit, and the change that has the same files.
pub(crate) fn exported(g: &gix::Repository, branch: &str) -> Result<Option<Fork>> {
    let Some(commit) = tip(g, &format!("malachite/{branch}"))? else { return Ok(None) };
    let made = g.find_commit(commit).map_err(gerr)?;
    let folder = written(made.message_raw_sloppy(), CHANGE).and_then(ChangesetId::from_hex);
    Ok(folder.map(|folder| Fork { commit, folder }))
}

/// What the branch has changed since it left, without what is in a submodule: that is not the
/// project's to change. Removals first: they make room.
pub(crate) fn changes_since(repo: &Repo, g: &gix::Repository, fork: &Fork, tree: &ObjectId) -> Result<Vec<TreeChange>> {
    let theirs = g.find_commit(fork.commit).map_err(gerr)?.tree().map_err(gerr)?;
    let mut submodules: HashMap<String, bool> = HashMap::new();
    let mut changes = diff_trees(repo.store(), &repo.tree_of(&fork.folder)?, tree)?;
    changes.retain(|(path, ..)| {
        let is_submodule = |dir: &String| theirs.lookup_entry_by_path(dir).is_ok_and(|e| e.is_some_and(|e| e.mode().is_commit()));
        !path.match_indices('/').any(|(i, _)| *submodules.entry(path[..i].to_string()).or_insert_with_key(is_submodule))
    });
    changes.sort_by_key(|(_, _, now)| now.is_some());
    Ok(changes)
}

pub(crate) fn gerr(e: impl std::fmt::Display) -> VcsError {
    VcsError::Git(e.to_string())
}

/// The commit a branch of the repository is at.
pub(crate) fn tip(g: &gix::Repository, branch: &str) -> Result<Option<gix::ObjectId>> {
    let name = format!("refs/heads/{branch}");
    let Some(found) = g.try_find_reference(name.as_str()).map_err(gerr)? else { return Ok(None) };
    Ok(Some(found.try_id().ok_or_else(|| VcsError::Git(format!("{name} is a symbolic ref")))?.detach()))
}

pub(crate) fn export_git(repo: &Repo, branch: &str, git_root: &Path) -> Result<String> {
    let head = repo.head(branch)?;
    if head == mlc_protocol::ChangesetId::NULL {
        return Err(VcsError::Other(format!("branch {branch} has no changesets to export")));
    }
    let cs = repo.load_changeset(&head)?;
    let g = gix::open(git_root).map_err(|_| VcsError::NotAGitRepo(git_root.to_path_buf()))?;
    let root_key = git_root.canonicalize().unwrap_or_else(|_| git_root.to_path_buf());
    let prev = tip(&g, &format!("malachite/{branch}"))?;
    let commit = prev.map(|p| g.find_commit(p).map_err(gerr)).transpose()?;
    let known = commit.as_ref().and_then(|c| written_fork(c.message_raw_sloppy()));
    let is_known = |f: &Fork| known.as_ref().is_some_and(|known| known.commit == f.commit);
    let fork = match repo.met_in_git(&g, &head)? {
        Some(met) => Some(met),
        None => fork(repo, &g, &head)?,
    };
    let mut parents: Vec<gix::ObjectId> = prev.into_iter().collect();
    parents.extend(fork.as_ref().filter(|f| !is_known(f)).map(|f| f.commit));
    // Git's log ends some day. The fork that an earlier export has found stays one.
    let fork = fork.or(known);
    let tree = match &fork {
        Some(fork) => check_in(repo, git_root, fork.commit, &changes_since(repo, &g, fork, &cs.tree)?)?,
        None => write_tree(repo, &g, &root_key, &cs.tree)?,
    };
    if let (Some(p), Some(commit)) = (prev, commit)
        && parents.len() == 1
        && commit.tree_id().map_err(gerr)?.detach() == tree
    {
        return Ok(p.to_hex().to_string());
    }
    let mut message = cs.message.trim_end().to_string();
    if message.is_empty() {
        message = format!("malachite: export {branch}");
    }
    let commit = write_commit(&g, branch, (&head, &cs), message, tree, parents, fork.as_ref())?;
    set_branch(&g, branch, prev, commit, &head)?;
    Ok(commit.to_hex().to_string())
}

/// A commit for a change of `branch`. Its last lines say which one.
pub(crate) fn write_commit(
    g: &gix::Repository,
    branch: &str,
    (head, cs): (&ChangesetId, &Changeset),
    mut message: String,
    tree: gix::ObjectId,
    parents: Vec<gix::ObjectId>,
    fork: Option<&Fork>,
) -> Result<gix::ObjectId> {
    message.push_str(&format!(
        "\n\nMalachite-Branch: {branch}\n{CHANGE}{}\nMalachite-Author: {}\n",
        head.to_hex(),
        cs.author
    ));
    if let Some(Fork { commit, folder }) = fork {
        message.push_str(&format!("{FORK}{commit} {}\n", folder.to_hex()));
    }
    write(g, message, tree, parents)
}

/// A commit in the person's name ([`commit_as_person`]).
pub(crate) fn write(g: &gix::Repository, message: String, tree: gix::ObjectId, parents: Vec<gix::ObjectId>) -> Result<gix::ObjectId> {
    let parents: Vec<String> = parents.iter().map(|p| p.to_string()).collect();
    commit_as_person(g.workdir().unwrap_or(g.path()), &message, &tree.to_string(), &parents)?.parse().map_err(gerr)
}

/// Who moved a branch, in git's log of it.
fn signature() -> gix::actor::Signature {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    gix::actor::Signature {
        name: "Malachite".into(),
        email: "malachite@localhost".into(),
        time: gix::date::Time { seconds: now, offset: 0 },
    }
}

/// Move git's branch `malachite/<branch>` from `prev` to `commit`.
pub(crate) fn set_branch(g: &gix::Repository, branch: &str, prev: Option<gix::ObjectId>, commit: gix::ObjectId, head: &ChangesetId) -> Result<()> {
    let mut tb = gix::date::parse::TimeBuf::default();
    let edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: format!("malachite: export {branch} {}", head.short()).into(),
            },
            expected: match prev {
                Some(p) => PreviousValue::MustExistAndMatch(Target::Object(p)),
                None => PreviousValue::MustNotExist,
            },
            new: Target::Object(commit),
        },
        name: format!("refs/heads/malachite/{branch}").as_str().try_into().map_err(gerr)?,
        deref: false,
    };
    g.edit_references_as(Some(edit), Some(signature().to_ref(&mut tb))).map_err(gerr)?;
    Ok(())
}

fn write_tree(repo: &Repo, g: &gix::Repository, root_key: &PathBuf, id: &ObjectId) -> Result<gix::ObjectId> {
    let key = (root_key.clone(), *id);
    if let Some(oid) = repo.inner.git_tree_cache.get(&key)
        && g.has_object(*oid)
    {
        return Ok(*oid);
    }
    let tree = read_tree(&repo.inner.store, id)?;
    let mut entries = Vec::with_capacity(tree.entries.len());
    for e in &tree.entries {
        let (mode, oid) = match e.kind {
            EntryKind::Dir => (GitKind::Tree, write_tree(repo, g, root_key, &e.hash)?),
            EntryKind::File | EntryKind::Symlink => write_file(repo, g, e.kind, e.exec, &e.hash)?,
        };
        entries.push(GitEntry { mode: mode.into(), filename: e.name.as_bytes().as_bstr().into(), oid });
    }
    entries.sort();
    let oid = g.write_object(&gix::objs::Tree { entries }).map_err(gerr)?.detach();
    repo.inner.git_tree_cache.insert(key, oid);
    Ok(oid)
}

fn write_file(repo: &Repo, g: &gix::Repository, kind: EntryKind, exec: bool, content: &ObjectId) -> Result<(GitKind, gix::ObjectId)> {
    let data = repo.store().get_kind(content, ObjectKind::Blob)?;
    let mode = match (kind, exec) {
        (EntryKind::Symlink, _) => GitKind::Link,
        (_, true) => GitKind::BlobExecutable,
        _ => GitKind::Blob,
    };
    Ok((mode, g.write_blob(&data).map_err(gerr)?.detach()))
}
