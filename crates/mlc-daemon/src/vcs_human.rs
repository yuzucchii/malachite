//! A person commits: `mlc vcs status` and `mlc vcs commit -m "..."` (`Request::VcsStatus`, `Request::VcsCommit`).
//!
//! # Decision (docs/VCS_EXPERIENCE_SPEC.md §4.2, "what are a human's outstanding changes")
//!
//! Agents work in private working copies and the daemon alone touches the person's project folder. The person
//! edits that folder with their own tools. So the person's "outstanding changes" are **the project folder
//! against what the VCS last took from it**. That adds one concept ("what the folder looked like when it was
//! last committed") and no new place for the person to work in.
//!
//! * **The record.** A branch, `human`, is the person's own line of work. It starts at the import that made the
//!   project (found from `main`'s history, so projects made before this feature work too) and moves only when
//!   the person commits. Its head is "the folder as last committed". It is a branch, not a setting, so the
//!   changeset it names stays reachable for storage upkeep and a pending merge can name its source. It is the
//!   same shape as the `upstream` branch of the default widgets (`crate::defaults`).
//! * **status** compares the folder (read only: hashing, nothing stored) with the head of `human`, per path:
//!   added, modified, deleted. That is exactly the person's own delta. Work agents merged into `main` and never
//!   copied to the folder is not in it, so a folder that is behind `main` never looks like the person deleting
//!   it. Files too large or unreadable are never read as deletions.
//! * **commit** records that delta on `human` (author: the person, the given message; with paths, only those
//!   files, the rest stays outstanding) and then merges `human` into the target branch (default `main`) with
//!   the VCS's own merge. `main` untouched since the last commit: a fast-forward, so the change on `main` is the
//!   person's own, message and author included. `main` moved meanwhile: a merge changeset by the person with
//!   their message whose difference from `main`'s old head is only the person's delta. A file both sides changed
//!   is combined by the engine's per-file rules when it can be, and otherwise the merge waits as a pending
//!   merge (`Event::MergePending`, `mlc vcs conflicts` / `pick` / `finish`): nothing reaches the branch, no
//!   file is overwritten, and the answer lists the files. A second commit while one waits replaces that merge
//!   and keeps its decisions on files that did not change again.
//! * **The folder is only read.** No code here, nor the two library calls it makes (`scan_dir`,
//!   `import_dir_paths`), writes into it.
//! * **A commit onto another branch** (`--branch`) records the same delta and merges `human` into that branch.
//!   `human` still moves, so `status` for the other branch reports "an earlier commit is not on it" until it is
//!   merged there; `mlc vcs merge human` brings it.
//! * **Not covered, on purpose:** an undone or abandoned commit stays recorded on `human` (the folder still has
//!   the edit, and committing it again needs `mlc vcs merge human`, which `status` points to); a file the person
//!   puts in `.gitignore` after it was committed reads as deleted, because the walk is the import's walk.
//!
//! Commits of one project run one at a time (a lock per project); everything blocking runs off the async
//! threads, and the commit itself in a detached task so a client that disconnects does not stop it halfway.

use crate::core::{Core, RpcResult, blocking, vcs_err};
use mlc_protocol::*;
use mlc_vcs::{FileMeta, FlatTree, MAIN_BRANCH, Repo};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock};

/// The person's own line of work: its head is the project folder as last committed.
pub(crate) const PERSON_BRANCH: &str = "human";
/// Most paths one commit may name.
const MAX_SELECTORS: usize = 10_000;
/// Longest path a selector may be.
const MAX_SELECTOR_LEN: usize = 4096;

/// One commit at a time per project: two would both read the same head of `human`.
static LOCKS: LazyLock<parking_lot::Mutex<HashMap<CategoryId, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);

fn lock_of(id: CategoryId) -> Arc<tokio::sync::Mutex<()>> {
    LOCKS.lock().entry(id).or_default().clone()
}

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::VcsStatus { category, branch } => status(core, category, branch).await.map(Response::FolderChanges),
        Request::VcsCommit { category, branch, message, paths } => {
            let c = core.clone();
            crate::handlers::detached(async move { commit(&c, category, branch, message, paths).await }).await.map(Response::PersonCommitted)
        }
        other => Err(RpcError::internal(format!("not a person-commit request: {other:?}"))),
    }
}

// ───────────────────────────── comparing the folder ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Added,
    Modified,
    Deleted,
}

/// The person's own delta: the folder now against the folder as last committed.
struct Delta {
    /// The head of `human` (or what it would start from); `NULL` when the project has no import to start from.
    line: ChangesetId,
    /// The folder as last committed.
    base: FlatTree,
    /// The folder now, as an import would record it.
    now: FlatTree,
    /// Sorted by path.
    items: Vec<(String, Kind)>,
    skipped: u32,
}

/// The oldest change on `main`'s own line, when it is the import that made the project (made by the system, no
/// parent). Projects created before `human` existed have no other record of what their folder looked like.
fn first_import(repo: &Repo) -> RpcResult<Option<ChangesetId>> {
    if !repo.has_branch(MAIN_BRANCH) {
        return Ok(None);
    }
    let mut id = repo.head(MAIN_BRANCH).map_err(vcs_err)?;
    while id != ChangesetId::NULL {
        let info = repo.changeset(&id).map_err(vcs_err)?;
        match info.parents.first().copied().filter(|p| *p != ChangesetId::NULL) {
            Some(parent) => id = parent,
            None => return Ok((info.author == Author::System).then_some(id)),
        }
    }
    Ok(None)
}

/// Where the person's line stands, without creating it.
fn line_head(repo: &Repo) -> RpcResult<ChangesetId> {
    if repo.has_branch(PERSON_BRANCH) {
        return repo.head(PERSON_BRANCH).map_err(vcs_err);
    }
    Ok(first_import(repo)?.unwrap_or(ChangesetId::NULL))
}

/// [`line_head`], creating the branch at the import on first use. With no import to start from, the first
/// commit creates it.
fn ensure_line(repo: &Repo) -> RpcResult<ChangesetId> {
    if repo.has_branch(PERSON_BRANCH) {
        return repo.head(PERSON_BRANCH).map_err(vcs_err);
    }
    match first_import(repo)? {
        Some(id) => {
            repo.create_branch(PERSON_BRANCH, &id.to_hex(), None).map_err(vcs_err)?;
            Ok(id)
        }
        None => Ok(ChangesetId::NULL),
    }
}

fn person_delta(repo: &Repo, root: &Path) -> RpcResult<Delta> {
    if !root.is_dir() {
        return Err(RpcError::new(ErrorCode::Unavailable, format!("the project folder {} is not there, so there is nothing to compare", root.display())));
    }
    let line = line_head(repo)?;
    let base = repo.flat_tree(&line).map_err(vcs_err)?;
    let scan = repo.scan_dir(root).map_err(vcs_err)?;
    let mut items = Vec::new();
    for (path, meta) in &scan.files {
        match base.get(path) {
            None => items.push((path.clone(), Kind::Added)),
            Some(was) if !was.same_content(meta) => items.push((path.clone(), Kind::Modified)),
            Some(_) => {}
        }
    }
    for path in base.keys() {
        // A file that is there but could not be read is not a deletion.
        if !scan.files.contains_key(path) && scan.skipped.binary_search(path).is_err() {
            items.push((path.clone(), Kind::Deleted));
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Delta { line, base, now: scan.files, items, skipped: u32::try_from(scan.skipped.len()).unwrap_or(u32::MAX) })
}

fn same(a: Option<&FileMeta>, b: Option<&FileMeta>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same_content(b),
        _ => false,
    }
}

/// The branch a commit goes on: given, or `main`. Never the person's own line.
fn target_branch(repo: &Repo, branch: Option<String>) -> RpcResult<String> {
    let b = branch.map(|b| b.trim().to_string()).filter(|b| !b.is_empty()).unwrap_or_else(|| MAIN_BRANCH.to_string());
    if b == PERSON_BRANCH {
        return Err(RpcError::bad_request(format!("`{PERSON_BRANCH}` is where your own commits are kept; commit onto `{MAIN_BRANCH}` or another branch")));
    }
    if !repo.has_branch(&b) {
        return Err(RpcError::not_found(format!("a branch named `{b}`")));
    }
    Ok(b)
}

// ───────────────────────────── status ─────────────────────────────

async fn status(core: &Arc<Core>, category: CategoryId, branch: Option<String>) -> RpcResult<FolderChanges> {
    let rt = core.cat_rt(category)?;
    blocking(move || {
        let repo = &rt.repo;
        let target = target_branch(repo, branch)?;
        let delta = person_delta(repo, &rt.root)?;
        let head = repo.head(&target).map_err(vcs_err)?;
        let there = repo.flat_tree(&head).map_err(vcs_err)?;
        let mut out = FolderChanges { branch: target.clone(), skipped: delta.skipped, ..Default::default() };
        let cap = FOLDER_CHANGES_LISTED;
        for (path, kind) in &delta.items {
            let (list, count) = match kind {
                Kind::Added => (&mut out.added, &mut out.added_count),
                Kind::Modified => (&mut out.modified, &mut out.modified_count),
                Kind::Deleted => (&mut out.deleted, &mut out.deleted_count),
            };
            *count = count.saturating_add(1);
            if list.len() < cap {
                list.push(path.clone());
            } else {
                out.truncated = true;
            }
            // Changed on the branch since the person's last commit, to something the folder does not have.
            let (s, r, t) = (delta.base.get(path), delta.now.get(path), there.get(path));
            if !same(t, s) && !same(t, r) {
                if out.shared.len() < cap {
                    out.shared.push(path.clone());
                } else {
                    out.truncated = true;
                }
            }
        }
        out.earlier_missing = delta.line != ChangesetId::NULL && !repo.is_ancestor(&delta.line, &head).map_err(vcs_err)?;
        out.waiting_merge = repo
            .pending_merges()
            .map_err(vcs_err)?
            .into_iter()
            .find(|m| m.from.as_deref() == Some(PERSON_BRANCH) && m.into == target)
            .map(|m| m.id);
        Ok(out)
    })
    .await
}

// ───────────────────────────── commit ─────────────────────────────

/// What the blocking half of a commit leaves for the async half to announce.
struct Done {
    result: PersonCommit,
    landed: Option<ChangesetInfo>,
    /// Waiting merges this one replaced.
    replaced: Vec<String>,
    waiting: Option<PendingMerge>,
}

async fn commit(core: &Arc<Core>, category: CategoryId, branch: Option<String>, message: String, paths: Vec<String>) -> RpcResult<PersonCommit> {
    let message = message.trim().to_string();
    if message.is_empty() {
        return Err(RpcError::bad_request("a commit needs a message: say what you changed"));
    }
    if message.len() > COMMIT_MESSAGE_MAX {
        return Err(RpcError::bad_request(format!("the message is longer than {COMMIT_MESSAGE_MAX} bytes; keep a commit message short and put the detail in the files")));
    }
    if paths.len() > MAX_SELECTORS {
        return Err(RpcError::bad_request(format!("too many paths ({}); name a folder instead, or commit everything", paths.len())));
    }
    let rt = core.cat_rt(category)?;
    let _one_at_a_time = lock_of(category).lock_owned().await;
    let done = blocking(move || commit_blocking(&rt.repo, &rt.root, branch, &message, &paths)).await?;
    // Announced like every other change on a branch (`crate::merges::merge`), in the same order.
    if let Some(changeset) = done.landed {
        core.publish(Event::Committed { category, changeset });
    }
    let into = done.result.branch.clone();
    for id in done.replaced {
        core.publish(Event::MergeFinished { category, merge: id, into: into.clone(), landed: None });
    }
    if let Some(m) = done.waiting {
        crate::merges::opened(core, category, m);
    }
    Ok(done.result)
}

fn commit_blocking(repo: &Repo, root: &Path, branch: Option<String>, message: &str, paths: &[String]) -> RpcResult<Done> {
    let target = target_branch(repo, branch)?;
    let nothing = |target: &str| Done {
        result: PersonCommit { branch: target.to_string(), ..Default::default() },
        landed: None,
        replaced: vec![],
        waiting: None,
    };
    let delta = person_delta(repo, root)?;
    let chosen = select(&delta.items, paths)?;
    if chosen.is_empty() {
        return Ok(nothing(&target));
    }
    let before = ensure_line(repo)?;
    let only: BTreeSet<String> = chosen.iter().map(|(p, _)| p.clone()).collect();
    // The delta is recorded on the person's own line, on top of what they last committed.
    let recorded = repo.import_dir_paths(root, PERSON_BRANCH, Author::Human, message, &only).map_err(vcs_err)?;
    if recorded.id == before {
        // The folder changed back between the comparison and the read.
        return Ok(nothing(&target));
    }
    // What was recorded, counted from the result itself.
    let after = repo.flat_tree(&recorded.id).map_err(vcs_err)?;
    let (mut added, mut modified, mut deleted) = (0u32, 0u32, 0u32);
    for path in &only {
        match (delta.base.get(path), after.get(path)) {
            (None, Some(_)) => added += 1,
            (Some(_), None) => deleted += 1,
            (Some(was), Some(now)) if !was.same_content(now) => modified += 1,
            _ => {}
        }
    }
    let mut result = PersonCommit { branch: target.clone(), committed: true, added, modified, deleted, ..Default::default() };
    // The VCS's own merge: a fast-forward when the branch has not moved since the last commit, the per-file rules
    // otherwise. Whatever it cannot decide waits; nothing is overwritten.
    let outcome = repo.merge_branch_with(PERSON_BRANCH, &target, Author::Human, message).map_err(vcs_err)?;
    let mut landed = None;
    let mut waiting = None;
    if outcome.is_pending() {
        result.waiting = outcome.conflicts.clone();
        result.merge = outcome.pending.clone();
        if let Some(id) = &outcome.pending {
            waiting = Some(crate::merges::present(repo.pending_merge(id).map_err(vcs_err)?));
        }
    } else if !outcome.up_to_date {
        let info = repo.changeset(&outcome.head).map_err(vcs_err)?;
        result.landed = Some(info.clone());
        landed = Some(info);
    }
    let replaced = outcome.replaced.iter().filter(|id| outcome.pending.as_ref() != Some(*id)).cloned().collect();
    tracing::info!("a person committed {} change(s) onto {target}", only.len());
    Ok(Done { result, landed, replaced, waiting })
}

/// The changes the person chose: all of them, or those at or under the named paths. A name with no change
/// under it is refused (a typo must not commit less than meant).
fn select(items: &[(String, Kind)], paths: &[String]) -> RpcResult<Vec<(String, Kind)>> {
    if paths.is_empty() {
        return Ok(items.to_vec());
    }
    let mut wanted: HashSet<String> = HashSet::new();
    let mut named: Vec<(&String, String)> = Vec::new();
    for p in paths {
        if p.len() > MAX_SELECTOR_LEN {
            return Err(RpcError::bad_request("a path is too long"));
        }
        let clean = mlc_vcs::normalize_rel_path(p).map_err(|_| RpcError::bad_request(format!("`{p}` is not a path inside the project folder")))?;
        wanted.insert(clean.clone());
        named.push((p, clean));
    }
    let mut hit: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for (path, kind) in items {
        // The path itself, or any folder above it.
        let mut at = Some(path.as_str());
        let mut matched = false;
        while let Some(prefix) = at {
            if let Some(w) = wanted.get(prefix) {
                hit.insert(w.as_str());
                matched = true;
            }
            at = prefix.rsplit_once('/').map(|(head, _)| head);
        }
        if matched {
            out.push((path.clone(), *kind));
        }
    }
    let missing: Vec<String> = named.iter().filter(|(_, c)| !hit.contains(c.as_str())).map(|(p, _)| format!("`{p}`")).collect();
    if !missing.is_empty() {
        return Err(RpcError::bad_request(format!("nothing has changed under {}; `mlc vcs status` lists what changed", missing.join(", "))));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<(String, Kind)> {
        [("a.txt", Kind::Added), ("src/lib.rs", Kind::Modified), ("src/deep/x.rs", Kind::Deleted), ("srcs/other", Kind::Added)]
            .into_iter()
            .map(|(p, k)| (p.to_string(), k))
            .collect()
    }

    #[test]
    fn a_folder_selects_what_is_under_it_and_not_a_sibling_with_the_same_prefix() {
        let got = select(&items(), &["src".into()]).unwrap();
        assert_eq!(got.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(), ["src/lib.rs", "src/deep/x.rs"]);
        let got = select(&items(), &["./a.txt".into(), "src/deep/".into()]).unwrap();
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn a_path_with_no_change_or_outside_the_folder_is_refused() {
        assert!(select(&items(), &["nope".into()]).unwrap_err().message.contains("`nope`"));
        for bad in ["../x", "/etc/passwd", "", "a/../../b"] {
            assert_eq!(select(&items(), &[bad.into()]).unwrap_err().code, ErrorCode::BadRequest, "{bad}");
        }
        // No selection means everything.
        assert_eq!(select(&items(), &[]).unwrap().len(), 4);
    }
}
