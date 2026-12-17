//! Export to git with gix: writes blobs/trees/a commit into the target
//! repository's object database and moves `refs/heads/malachite/<branch>`.
//! HEAD, the index and the worktree are never touched.

use crate::error::{Result, VcsError};
use crate::id::{ObjectId, ObjectKind};
use crate::object::EntryKind;
use crate::repo::Repo;
use crate::tree_ops::read_tree;
use gix::bstr::ByteSlice;
use gix::objs::tree::{Entry as GitEntry, EntryKind as GitKind};
use gix::refs::Target;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use std::path::{Path, PathBuf};

fn gerr(e: impl std::fmt::Display) -> VcsError {
    VcsError::Git(e.to_string())
}

pub(crate) fn export_git(repo: &Repo, branch: &str, git_root: &Path) -> Result<String> {
    let head = repo.head(branch)?;
    if head == mlc_protocol::ChangesetId::NULL {
        return Err(VcsError::Other(format!("branch {branch} has no changesets to export")));
    }
    let cs = repo.load_changeset(&head)?;
    let g = gix::open(git_root).map_err(|_| VcsError::NotAGitRepo(git_root.to_path_buf()))?;
    let root_key = git_root.canonicalize().unwrap_or_else(|_| git_root.to_path_buf());
    let ref_name = format!("refs/heads/malachite/{branch}");

    let tree_oid = write_tree(repo, &g, &root_key, &cs.tree)?;

    let prev: Option<gix::ObjectId> = match g.try_find_reference(ref_name.as_str()).map_err(gerr)? {
        Some(r) => Some(
            r.try_id()
                .ok_or_else(|| VcsError::Git(format!("{ref_name} is a symbolic ref")))?
                .detach(),
        ),
        None => None,
    };
    if let Some(p) = prev {
        let commit = g.find_commit(p).map_err(gerr)?;
        if commit.tree_id().map_err(gerr)?.detach() == tree_oid {
            return Ok(p.to_hex().to_string());
        }
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let sig = gix::actor::Signature {
        name: "Malachite".into(),
        email: "malachite@localhost".into(),
        time: gix::date::Time { seconds: now, offset: 0 },
    };
    let mut message = cs.message.trim_end().to_string();
    if message.is_empty() {
        message = format!("malachite: export {branch}");
    }
    message.push_str(&format!(
        "\n\nMalachite-Branch: {branch}\nMalachite-Changeset: {}\nMalachite-Author: {}\n",
        head.to_hex(),
        cs.author
    ));
    let commit = gix::objs::Commit {
        tree: tree_oid,
        parents: prev.into_iter().collect(),
        author: sig.clone(),
        committer: sig.clone(),
        encoding: None,
        message: message.into(),
        extra_headers: Vec::new(),
    };
    let commit_id = g.write_object(&commit).map_err(gerr)?.detach();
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
            new: Target::Object(commit_id),
        },
        name: ref_name.as_str().try_into().map_err(gerr)?,
        deref: false,
    };
    g.edit_references_as(Some(edit), Some(sig.to_ref(&mut tb))).map_err(gerr)?;
    Ok(commit_id.to_hex().to_string())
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
            EntryKind::File | EntryKind::Symlink => {
                let data = repo.inner.store.get_kind(&e.hash, ObjectKind::Blob)?;
                let oid = g.write_blob(&data).map_err(gerr)?.detach();
                let mode = match (e.kind, e.exec) {
                    (EntryKind::Symlink, _) => GitKind::Link,
                    (_, true) => GitKind::BlobExecutable,
                    _ => GitKind::Blob,
                };
                (mode, oid)
            }
        };
        entries.push(GitEntry { mode: mode.into(), filename: e.name.as_bytes().as_bstr().into(), oid });
    }
    entries.sort();
    let oid = g.write_object(&gix::objs::Tree { entries }).map_err(gerr)?.detach();
    repo.inner.git_tree_cache.insert(key, oid);
    Ok(oid)
}
