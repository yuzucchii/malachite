//! The per-file merge engine and pending merges (F1, `docs/VCS_FINGERPRINT_PLAN.md`
//! §5): each rule, criss-cross histories, moves on one side, binary files,
//! resolve / finish / abort, a restart with a merge pending, GC keeping a
//! pending merge alive, and workspaces (no conflict markers anywhere).

use mlc_protocol::{AgentId, Author, ChangesetId};
use mlc_vcs::{
    FileVersion, GcOptions, MergeChoice, MergeContent, MergePick, MergeSide, MergeVersion, ObjectId, Repo, RepoOptions,
    VcsError,
};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn open(dir: &Path) -> Repo {
    Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap()
}

fn reopen(repo: Repo) -> Repo {
    let dir = repo.dir().to_path_buf();
    drop(repo);
    open(&dir)
}

fn change_as(
    repo: &Repo,
    branch: &str,
    changes: &[(&str, Option<&[u8]>)],
    moves: &[(&str, &str)],
    author: Author,
    message: &str,
) -> ChangesetId {
    let changes: Vec<(String, Option<Vec<u8>>)> = changes.iter().map(|(p, c)| (p.to_string(), c.map(|c| c.to_vec()))).collect();
    let moves: Vec<(String, String)> = moves.iter().map(|(f, t)| (f.to_string(), t.to_string())).collect();
    repo.commit_changes(branch, &changes, &moves, author, message).unwrap().id
}

fn commit(repo: &Repo, branch: &str, path: &str, content: &str) -> ChangesetId {
    change_as(repo, branch, &[(path, Some(content.as_bytes()))], &[], Author::Human, "c")
}

fn ver(repo: &Repo, cs: &ChangesetId, path: &str) -> ObjectId {
    repo.file_version_at(cs, path).unwrap().unwrap_or_else(|| panic!("no {path} at {}", cs.short()))
}

fn fv(repo: &Repo, v: &ObjectId) -> FileVersion {
    repo.file_version(v).unwrap()
}

fn read(repo: &Repo, cs: &ChangesetId, path: &str) -> String {
    String::from_utf8(repo.read_file(cs, path).unwrap()).unwrap()
}

fn assert_clean(repo: &Repo) {
    let f = repo.fsck().unwrap();
    assert!(f.missing.is_empty() && f.corrupt.is_empty(), "{f:?}");
    assert_eq!(f.verified, f.reachable);
}

/// No file on any branch carries conflict markers.
fn assert_no_markers(repo: &Repo) {
    for b in repo.branches() {
        for (path, _) in repo.flat_tree(&b.head).unwrap() {
            let data = repo.read_file(&b.head, &path).unwrap();
            assert!(!data.windows(7).any(|w| w == b"<<<<<<<" || w == b">>>>>>>"), "{}:{path}", b.name);
        }
    }
}

/// main with `files`, plus branches `A` and `B` from it.
fn fork(dir: &Path, files: &[(&str, &str)]) -> (Repo, ChangesetId) {
    let repo = open(dir);
    repo.create_empty_branch("main", None).unwrap();
    let changes: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(p, c)| (*p, Some(c.as_bytes()))).collect();
    let base = change_as(&repo, "main", &changes, &[], Author::Human, "base");
    repo.create_branch("A", "main", None).unwrap();
    repo.create_branch("B", "main", None).unwrap();
    (repo, base)
}

// ───────────────────────────── the rules ─────────────────────────────

/// Rule 1: both sides wrote the same contents.
#[test]
fn rule1_same_contents_on_both_sides_merges_without_a_decision() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "a\n"), ("g", "g\n")]);
    let a = change_as(&repo, "A", &[("f", Some(b"same\n")), ("g", Some(b"ga\n"))], &[], Author::Human, "a");
    let b = commit(&repo, "B", "f", "same\n");
    let out = repo.merge("B", "A").unwrap();
    assert!(!out.is_pending() && out.conflicts.is_empty(), "{out:?}");
    assert_eq!(read(&repo, &out.head, "f"), "same\n");
    assert_eq!(read(&repo, &out.head, "g"), "ga\n");
    // Two histories reached the same text: one version with both as parents.
    assert_eq!(fv(&repo, &ver(&repo, &out.head, "f")).parents, vec![ver(&repo, &a, "f"), ver(&repo, &b, "f")]);
    assert!(repo.pending_merges().unwrap().is_empty());
}

/// Rule 2: a side whose contents equal the file's ancestor did not change
/// it, even if its version did (an edit and its revert): the other side's
/// version is taken as is (no new version).
#[test]
fn rule2_only_one_side_changed_since_the_files_ancestor() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "r\n")]);
    commit(&repo, "A", "f", "x\n");
    let a = commit(&repo, "A", "f", "r\n"); // reverted: new version, ancestor's contents
    let b = commit(&repo, "B", "f", "t\n");
    assert_ne!(fv(&repo, &ver(&repo, &a, "f")).parents, vec![], "the revert is a version of its own");
    let out = repo.merge("B", "A").unwrap();
    assert!(!out.is_pending(), "{out:?}");
    assert_eq!(read(&repo, &out.head, "f"), "t\n");
    assert_eq!(ver(&repo, &out.head, "f"), ver(&repo, &b, "f"), "theirs as is: no premerge, no new version");
}

/// Rules 2 + 3 on a criss-cross project history, where the project merge
/// base misleads one file whichever of the two bases it picks: per file, a
/// descendant wins and the file that only one side changed takes that side.
#[test]
fn rule3_descendant_wins_and_criss_cross_resolves_per_file() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "r\n"), ("g", "r\n")]);
    let a0 = commit(&repo, "A", "g", "a\n");
    let b0 = commit(&repo, "B", "f", "b\n");
    assert!(!repo.merge_changeset(&b0, "A", Author::Human, "B0 into A").unwrap().is_pending());
    assert!(!repo.merge_changeset(&a0, "B", Author::Human, "A0 into B").unwrap().is_pending());
    let a2 = commit(&repo, "A", "f", "b2\n"); // builds on B's f
    let b2 = commit(&repo, "B", "g", "a2\n"); // builds on A's g
    let base = repo.merge_base(&a2, &b2).unwrap();
    assert!(base == a0 || base == b0, "criss-cross: two best project bases");
    let out = repo.merge("B", "A").unwrap();
    assert!(!out.is_pending(), "a single project base would conflict on f or g: {out:?}");
    assert_eq!(read(&repo, &out.head, "f"), "b2\n");
    assert_eq!(read(&repo, &out.head, "g"), "a2\n");
    assert_eq!(ver(&repo, &out.head, "f"), ver(&repo, &a2, "f"), "the descendant, as is");
    assert_eq!(ver(&repo, &out.head, "g"), ver(&repo, &b2, "g"));
    assert_clean(&repo);
}

/// A criss-cross file history whose two ancestors contradict each other
/// (each side resolved an earlier conflict its own way) has no clean
/// virtual ancestor: the file waits for a person rather than guessing.
#[test]
fn contradicting_criss_cross_ancestors_wait_for_a_decision() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "1\n")]);
    let a0 = commit(&repo, "A", "f", "a\n");
    let b0 = commit(&repo, "B", "f", "b\n");
    let m = repo.merge_changeset(&b0, "A", Author::Human, "B0 into A").unwrap().pending.unwrap();
    repo.resolve_merge_file(&m, "f", MergeChoice::Side(MergeSide::Ours), Author::Human, "a").unwrap();
    repo.finish_merge(&m).unwrap();
    let m = repo.merge_changeset(&a0, "B", Author::Human, "A0 into B").unwrap().pending.unwrap();
    repo.resolve_merge_file(&m, "f", MergeChoice::Side(MergeSide::Ours), Author::Human, "b").unwrap();
    repo.finish_merge(&m).unwrap();
    commit(&repo, "A", "f", "a\nA\n");
    commit(&repo, "B", "f", "b\nB\n");
    let (va0, vb0) = (ver(&repo, &a0, "f"), ver(&repo, &b0, "f"));
    let heads = repo.file_common_ancestors(&ver(&repo, &repo.head("A").unwrap(), "f"), &ver(&repo, &repo.head("B").unwrap(), "f")).unwrap();
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert!(heads.contains(&va0) && heads.contains(&vb0));
    let out = repo.merge("B", "A").unwrap();
    assert_eq!(out.conflicts, ["f"]);
    let pm = repo.pending_merge(&out.pending.unwrap()).unwrap();
    let anc = pm.files[0].candidate(MergeSide::Ancestor).unwrap();
    assert_eq!(anc.content.file().unwrap().version, Some(heads[0]), "the best real ancestor is shown");
}

/// Rule 4: non-overlapping edits are premerged into a new version with both
/// sides as parents, introduced by the merge changeset.
#[test]
fn rule4_premerge_writes_a_version_with_both_parents() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "1\n2\n3\n4\n5\n")]);
    let a = commit(&repo, "A", "f", "ONE\n2\n3\n4\n5\n");
    let b = commit(&repo, "B", "f", "1\n2\n3\n4\nFIVE\n");
    let out = repo.merge("B", "A").unwrap();
    assert!(!out.is_pending(), "{out:?}");
    assert_eq!(read(&repo, &out.head, "f"), "ONE\n2\n3\n4\nFIVE\n");
    let v = ver(&repo, &out.head, "f");
    let rec = fv(&repo, &v);
    assert_eq!(rec.parents, vec![ver(&repo, &a, "f"), ver(&repo, &b, "f")]);
    let merge = repo.changeset(&out.head).unwrap();
    assert_eq!(merge.parents, vec![a, b]);
    assert_eq!(repo.file_version_change(&out.head, &v).unwrap(), Some(out.head), "introduced by the merge");
}

/// Rule 5: what's left waits for a decision; the target does not move and
/// nothing is written into any file. Candidates name the change behind
/// them (who, why).
#[test]
fn rule5_unresolved_files_wait_with_candidates_and_their_changes() {
    let t = tempfile::tempdir().unwrap();
    let (repo, base) = fork(t.path(), &[("f", "1\n2\n3\n"), ("g", "g\n")]);
    let agent = AgentId::new();
    let a = change_as(&repo, "A", &[("f", Some(b"1\nours\n3\n")), ("g", Some(b"ga\n"))], &[], Author::Human, "ours: fix 2");
    let b = change_as(&repo, "B", &[("f", Some(b"1\ntheirs\n3\n"))], &[], Author::Agent(agent), "theirs: fix 2");
    let out = repo.merge("B", "A").unwrap();
    assert_eq!(out.conflicts, vec!["f".to_string()]);
    assert_eq!(out.head, a, "A did not move");
    assert_eq!(repo.head("A").unwrap(), a);
    assert!(!out.fast_forward && !out.up_to_date);
    assert_no_markers(&repo);

    let id = out.pending.unwrap();
    let pm = repo.pending_merge(&id).unwrap();
    assert_eq!((pm.into.as_str(), pm.ours, pm.theirs, pm.message.as_str()), ("A", a, b, "merge B into A"));
    assert_eq!(pm.unresolved(), vec!["f".to_string()]);
    assert_eq!(repo.pending_merges().unwrap(), vec![pm.clone()]);
    let f = &pm.files[0];
    let cand = |s| f.candidate(s).unwrap();
    let ours = cand(MergeSide::Ours);
    assert_eq!(ours.content.file().unwrap().version, Some(ver(&repo, &a, "f")));
    let oc = ours.change.as_ref().unwrap();
    assert_eq!((oc.id, oc.author, oc.message.as_str()), (a, Author::Human, "ours: fix 2"));
    let tc = cand(MergeSide::Theirs).change.as_ref().unwrap();
    assert_eq!((tc.id, tc.author, tc.message.as_str()), (b, Author::Agent(agent), "theirs: fix 2"));
    let anc = cand(MergeSide::Ancestor);
    assert_eq!(anc.content.file().unwrap().version, Some(ver(&repo, &base, "f")));
    assert_eq!(anc.change.as_ref().unwrap().id, base);
    assert!(f.resolution.is_none());

    // Asking again returns the same pending merge.
    let again = repo.merge("B", "A").unwrap();
    assert_eq!(again.pending.as_deref(), Some(id.as_str()));
    assert_eq!(repo.pending_merges().unwrap().len(), 1);
}

// ───────────────────────────── resolve / finish / abort ─────────────────────────────

#[test]
fn resolve_records_who_and_why_and_finish_lands_with_cas() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "f\n"), ("g", "g\n"), ("h", "h\n")]);
    let agent = AgentId::new();
    let a = change_as(&repo, "A", &[("f", Some(b"fa\n")), ("g", Some(b"ga\n")), ("h", Some(b"ha\n"))], &[], Author::Human, "a");
    let b = change_as(&repo, "B", &[("f", Some(b"fb\n")), ("g", Some(b"gb\n")), ("h", Some(b"hb\n"))], &[], Author::Human, "b");
    let out = repo.merge("B", "A").unwrap();
    assert_eq!(out.conflicts, ["f", "g", "h"]);
    let id = out.pending.unwrap();
    let (vfa, vfb) = (ver(&repo, &a, "f"), ver(&repo, &b, "f"));

    match repo.finish_merge(&id) {
        Err(VcsError::Unresolved(files)) => assert_eq!(files, ["f", "g", "h"]),
        r => panic!("{r:?}"),
    }
    // f: ours. A new version (both sides changed it) of ours's contents.
    let pm = repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Ours), Author::Agent(agent), "ours supersedes").unwrap();
    let r = pm.files[0].resolution.clone().unwrap();
    assert_eq!((r.pick, r.by, r.why.as_str()), (MergePick::Side(MergeSide::Ours), Author::Agent(agent), "ours supersedes"));
    let fv_new = r.result.file().unwrap().version.unwrap();
    assert_eq!(fv(&repo, &fv_new).parents, vec![vfa, vfb]);
    assert_eq!(pm.unresolved(), ["g", "h"]);
    // g: theirs, then a person chooses another (combined contents).
    repo.resolve_merge_file(&id, "g", MergeChoice::Side(MergeSide::Theirs), Author::Agent(agent), "theirs").unwrap();
    let pm = repo.resolve_merge_file(&id, "g", MergeChoice::Contents(b"ga\ngb\n".to_vec()), Author::Human, "need both").unwrap();
    let r = pm.files[1].resolution.clone().unwrap();
    assert_eq!((r.pick, r.by, r.why.as_str()), (MergePick::Combined, Author::Human, "need both"));
    // h: the common ancestor's contents.
    repo.resolve_merge_file(&id, "h", MergeChoice::Side(MergeSide::Ancestor), Author::Human, "revert both").unwrap();
    assert!(repo.resolve_merge_file(&id, "nope", MergeChoice::Side(MergeSide::Ours), Author::Human, "").is_err());
    assert!(repo.pending_merge(&id).unwrap().unresolved().is_empty());
    assert_eq!(repo.head("A").unwrap(), a, "still nothing on A");

    let done = repo.finish_merge(&id).unwrap();
    assert!(!done.is_pending() && done.conflicts.is_empty());
    assert_eq!(repo.head("A").unwrap(), done.head);
    let m = repo.changeset(&done.head).unwrap();
    assert_eq!((m.parents.clone(), m.message.as_str()), (vec![a, b], "merge B into A"));
    assert_eq!(read(&repo, &done.head, "f"), "fa\n");
    assert_eq!(read(&repo, &done.head, "g"), "ga\ngb\n");
    assert_eq!(read(&repo, &done.head, "h"), "h\n");
    assert_eq!(ver(&repo, &done.head, "f"), fv_new);
    for p in ["f", "g", "h"] {
        let v = ver(&repo, &done.head, p);
        assert_eq!(fv(&repo, &v).parents, vec![ver(&repo, &a, p), ver(&repo, &b, p)], "{p}");
        assert_eq!(repo.file_version_change(&done.head, &v).unwrap(), Some(done.head), "{p}: introduced by the merge");
    }
    assert!(repo.pending_merges().unwrap().is_empty());
    assert!(matches!(repo.finish_merge(&id), Err(e) if e.is_not_found()));
    assert!(matches!(repo.pending_merge(&id), Err(e) if e.is_not_found()));
    assert_no_markers(&repo);
    assert_clean(&repo);
}

#[test]
fn abort_leaves_the_target_untouched() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "f\n")]);
    let a = commit(&repo, "A", "f", "fa\n");
    commit(&repo, "B", "f", "fb\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Contents(b"both\n".to_vec()), Author::Human, "x").unwrap();
    repo.abort_merge(&id).unwrap();
    assert_eq!(repo.head("A").unwrap(), a);
    assert!(repo.pending_merges().unwrap().is_empty());
    assert!(matches!(repo.abort_merge(&id), Err(e) if e.is_not_found()));
    assert!(matches!(repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Ours), Author::Human, ""), Err(e) if e.is_not_found()));
    assert!(matches!(repo.pending_merge("../../etc/passwd"), Err(e) if e.is_not_found()));
    // Merging again starts over. The time is part of the id, in milliseconds.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let again = repo.merge("B", "A").unwrap();
    assert!(again.is_pending() && again.pending.as_deref() != Some(id.as_str()));
}

/// The target moved on while the merge waited: finishing merges the finished
/// merge into the new head (clean here; else a new pending merge).
#[test]
fn finish_after_the_target_moved_merges_into_the_new_head() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "f\n"), ("g", "g\n")]);
    let a = commit(&repo, "A", "f", "fa\n");
    let b = commit(&repo, "B", "f", "fb\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Human, "theirs").unwrap();
    let moved = commit(&repo, "A", "g", "g moved on\n");
    let done = repo.finish_merge(&id).unwrap();
    assert!(!done.is_pending(), "{done:?}");
    assert_eq!(repo.head("A").unwrap(), done.head);
    let top = repo.changeset(&done.head).unwrap();
    assert_eq!(top.parents[0], moved);
    let finished = repo.changeset(&top.parents[1]).unwrap();
    assert_eq!(finished.parents, vec![a, b], "the decided merge, merged into the new head");
    assert_eq!(read(&repo, &done.head, "f"), "fb\n");
    assert_eq!(read(&repo, &done.head, "g"), "g moved on\n");
    assert!(repo.pending_merges().unwrap().is_empty());

    // Moved on with a conflicting change to the same file: a new pending merge.
    let a2 = commit(&repo, "A", "f", "fa2\n");
    commit(&repo, "B", "f", "fb2\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Human, "theirs").unwrap();
    let a3 = commit(&repo, "A", "f", "fa3\n");
    let out = repo.finish_merge(&id).unwrap();
    assert!(out.is_pending() && out.conflicts == ["f"], "{out:?}");
    assert_eq!(repo.head("A").unwrap(), a3);
    let pm = repo.pending_merges().unwrap();
    assert_eq!(pm.len(), 1, "the old record is replaced by the new merge");
    assert_eq!(repo.changeset(&pm[0].theirs).unwrap().parents[0], a2, "theirs: the decided merge");
}

#[test]
fn a_pending_merge_survives_a_restart() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "f\n"), ("g", "g\n")]);
    let a = change_as(&repo, "A", &[("f", Some(b"fa\n")), ("g", Some(b"ga\n"))], &[], Author::Human, "a");
    change_as(&repo, "B", &[("f", Some(b"fb\n")), ("g", Some(b"gb\n"))], &[], Author::Human, "b");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Contents(b"fab\n".to_vec()), Author::Human, "both").unwrap();
    let before = repo.pending_merge(&id).unwrap();

    let repo = reopen(repo);
    let after = repo.pending_merge(&id).unwrap();
    assert_eq!(after, before);
    assert_eq!(after.unresolved(), ["g"]);
    repo.resolve_merge_file(&id, "g", MergeChoice::Side(MergeSide::Ours), Author::Human, "ours").unwrap();
    let repo = reopen(repo);
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(repo.changeset(&done.head).unwrap().parents[0], a);
    assert_eq!(read(&repo, &done.head, "f"), "fab\n");
    assert_eq!(read(&repo, &done.head, "g"), "ga\n");
    assert_clean(&repo);
}

/// A pending merge is a GC root: the side merged in (whose branch is gone
/// and out of the history window) and what decisions wrote stay; once the
/// merge is abandoned they are collected.
#[test]
fn gc_keeps_a_pending_merge_alive() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "f\n")]);
    commit(&repo, "A", "f", "fa\n");
    let b = commit(&repo, "B", "f", "fb\n");
    let vb = ver(&repo, &b, "f");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    let pm = repo.resolve_merge_file(&id, "f", MergeChoice::Contents(b"combined\n".to_vec()), Author::Human, "x").unwrap();
    let combined = *pm.files[0].resolution.as_ref().unwrap().result.file().unwrap();
    repo.delete_branch("B").unwrap();

    let later = SystemTime::now() + 40 * DAY;
    let repo = reopen(repo);
    for _ in 0..2 {
        repo.gc(&GcOptions { now: Some(later), ..GcOptions::sweep() }).unwrap();
        for id in [ObjectId::from(b), vb, combined.hash, combined.version.unwrap()] {
            assert!(repo.store().contains(&id), "{id:?} is held by the pending merge");
        }
        assert_clean(&repo);
    }
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(read(&repo, &done.head, "f"), "combined\n");
    assert_eq!(repo.changeset(&done.head).unwrap().parents[1], b);
    assert_clean(&repo);

    // An abandoned merge's decisions are released.
    let a = commit(&repo, "A", "f", "fa2\n");
    repo.create_branch("C", &a.to_hex(), None).unwrap();
    commit(&repo, "C", "f", "fc\n");
    commit(&repo, "A", "f", "fa3\n");
    let id = repo.merge("C", "A").unwrap().pending.unwrap();
    let pm = repo.resolve_merge_file(&id, "f", MergeChoice::Contents(b"dropped later\n".to_vec()), Author::Human, "x").unwrap();
    let dropped = *pm.files[0].resolution.as_ref().unwrap().result.file().unwrap();
    repo.abort_merge(&id).unwrap();
    let repo = reopen(repo);
    for _ in 0..2 {
        repo.gc(&GcOptions { now: Some(later), ..GcOptions::sweep() }).unwrap();
    }
    assert!(!repo.store().contains(&dropped.hash) && !repo.store().contains(&dropped.version.unwrap()));
    assert_eq!(read(&repo, &repo.head("A").unwrap(), "f"), "fa3\n");
    assert_clean(&repo);
}

// ───────────────────────────── moves, binary, deletions ─────────────────────────────

/// A file moved on one side and edited on the other: the edit follows the
/// move (per-file history), in both directions, with a premerge when the
/// mover edited too.
#[test]
fn a_move_on_one_side_takes_the_other_sides_edit_along() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("src/a.rs", "1\n2\n3\n4\n5\n"), ("x", "x\n")]);
    // Theirs moves, ours edits.
    let a = commit(&repo, "A", "src/a.rs", "ONE\n2\n3\n4\n5\n");
    change_as(&repo, "B", &[], &[("src/a.rs", "lib/b.rs")], Author::Human, "move");
    let out = repo.merge("B", "A").unwrap();
    assert!(!out.is_pending(), "{out:?}");
    assert!(repo.read_file(&out.head, "src/a.rs").unwrap_err().is_not_found());
    assert_eq!(read(&repo, &out.head, "lib/b.rs"), "ONE\n2\n3\n4\n5\n");
    assert_eq!(ver(&repo, &out.head, "lib/b.rs"), ver(&repo, &a, "src/a.rs"), "only ours changed the contents");

    // Ours moves and edits, theirs edits elsewhere in the file: premerged at the new path.
    let (repo, _) = fork(&t.path().join("2"), &[("a", "1\n2\n3\n4\n5\n")]);
    change_as(&repo, "A", &[("b", Some(b"1\n2\n3\n4\nFIVE\n"))], &[("a", "b")], Author::Human, "move + edit");
    commit(&repo, "B", "a", "ONE\n2\n3\n4\n5\n");
    let out = repo.merge("B", "A").unwrap();
    assert!(!out.is_pending(), "{out:?}");
    assert_eq!(repo.list_files(&out.head).unwrap(), ["b"]);
    assert_eq!(read(&repo, &out.head, "b"), "ONE\n2\n3\n4\nFIVE\n");
    assert_eq!(fv(&repo, &ver(&repo, &out.head, "b")).parents.len(), 2);

    // Overlapping edits across a move: one decision, at the new path.
    let (repo, _) = fork(&t.path().join("3"), &[("a", "1\n")]);
    commit(&repo, "A", "a", "ours\n");
    change_as(&repo, "B", &[("b", Some(b"theirs\n"))], &[("a", "b")], Author::Human, "move + edit");
    let out = repo.merge("B", "A").unwrap();
    assert_eq!(out.conflicts, ["b"]);
    let id = out.pending.unwrap();
    repo.resolve_merge_file(&id, "b", MergeChoice::Side(MergeSide::Ours), Author::Human, "ours").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(repo.list_files(&done.head).unwrap(), ["b"]);
    assert_eq!(read(&repo, &done.head, "b"), "ours\n");
    assert_no_markers(&repo);
}

#[test]
fn binary_files_are_never_line_merged() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("img", "\0base\n1\n2\n3\n")]);
    // One side only: taken as is.
    commit(&repo, "B", "img", "\0base\n1\n2\nTHREE\n");
    assert!(!repo.merge("B", "A").unwrap().is_pending());
    // Both sides, edits that would line-merge as text: a decision.
    commit(&repo, "A", "img", "\0BASE\n1\n2\nTHREE\n");
    commit(&repo, "B", "img", "\0base\n1\n2\nTHREE\nfour\n");
    let out = repo.merge("B", "A").unwrap();
    assert_eq!(out.conflicts, ["img"]);
    let id = out.pending.unwrap();
    repo.resolve_merge_file(&id, "img", MergeChoice::Side(MergeSide::Theirs), Author::Human, "theirs").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(repo.read_file(&done.head, "img").unwrap(), b"\0base\n1\n2\nTHREE\nfour\n");
}

#[test]
fn modified_and_deleted_files_wait_unless_the_survivor_is_unchanged() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("keep", "k\n"), ("gone", "g\n"), ("x", "x\n")]);
    // `gone`: deleted on A, untouched on B (but B edited x): the deletion wins.
    change_as(&repo, "A", &[("gone", None), ("keep", None)], &[], Author::Human, "rm");
    change_as(&repo, "B", &[("keep", Some(b"k2\n")), ("x", Some(b"x2\n"))], &[], Author::Human, "edit");
    let out = repo.merge("B", "A").unwrap();
    assert_eq!(out.conflicts, ["keep"]);
    let id = out.pending.unwrap();
    let pm = repo.pending_merge(&id).unwrap();
    assert_eq!(pm.files[0].candidate(MergeSide::Ours).unwrap().content, MergeContent::Missing);
    assert!(pm.files[0].candidate(MergeSide::Ours).unwrap().change.is_some(), "the deleting change");
    repo.resolve_merge_file(&id, "keep", MergeChoice::Side(MergeSide::Ours), Author::Human, "it is obsolete").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(repo.list_files(&done.head).unwrap(), ["x"]);
    assert_eq!(read(&repo, &done.head, "x"), "x2\n");
}

#[test]
fn a_file_folder_clash_can_go_either_way() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("keep", "k\n")]);
    commit(&repo, "A", "x", "file\n");
    commit(&repo, "B", "x/inner", "dir\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    let pm = repo.pending_merge(&id).unwrap();
    assert_eq!(pm.files[0].candidate(MergeSide::Theirs).unwrap().content, MergeContent::Folder);
    repo.resolve_merge_file(&id, "x", MergeChoice::Side(MergeSide::Theirs), Author::Human, "the folder").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(repo.list_files(&done.head).unwrap(), ["keep", "x/inner"]);
}

// ───────────────────────────── workspaces ─────────────────────────────

fn write(root: &Path, rel: &str, data: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// A sync whose merge waits changes neither the branch nor the working copy;
/// finishing the merge moves both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_sync_writes_no_markers() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(&t.path().join("vcs"), &[("f", "f\n")]);
    let agent = AgentId::new();
    let a = commit(&repo, "A", "f", "fa\n");
    commit(&repo, "main", "f", "main\n");
    let wd = t.path().join("wd");
    let ws = repo.workspace("A", &wd).await.unwrap();
    let out = ws.sync_from("main", Author::Agent(agent)).await.unwrap();
    assert_eq!((out.head, out.conflicts.clone()), (a, vec!["f".to_string()]));
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "fa\n");
    assert!(ws.status().await.unwrap().is_empty());
    assert_eq!(ws.head().await.unwrap(), a);

    let id = out.pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Contents(b"fa+main\n".to_vec()), Author::Agent(agent), "both").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert!(ws.status().await.unwrap().is_empty());
    assert_eq!(ws.head().await.unwrap(), done.head);
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "fa+main\n");
}

/// A commit racing a conflicting change to its branch: the commit is kept,
/// the workspace waits (also across a restart), and follows the branch once
/// the merge lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_racing_commit_waits_for_its_merge() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(&t.path().join("vcs"), &[("f", "f\n"), ("g", "g\n")]);
    let agent = AgentId::new();
    let wd = t.path().join("wd");
    let ws = repo.workspace("A", &wd).await.unwrap();
    let base = ws.head().await.unwrap();
    write(&wd, "f", "mine\n");
    let outside = commit(&repo, "A", "f", "outside\n");
    let mine = ws.commit(Author::Agent(agent), "mine").await.unwrap().unwrap();
    assert_eq!(mine.parents, vec![base], "our own commit, not a merge");
    assert_eq!(repo.head("A").unwrap(), outside, "the branch waits for the decision");
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "mine\n");
    assert_eq!(ws.head().await.unwrap(), mine.id);
    assert!(ws.status().await.unwrap().is_empty());
    let pm = repo.pending_merges().unwrap();
    assert_eq!((pm.len(), pm[0].theirs, pm[0].ours), (1, mine.id, outside));
    let id = pm[0].id.clone();

    write(&wd, "g", "more\n");
    assert!(matches!(ws.commit(Author::Agent(agent), "more").await, Err(VcsError::MergePending(m)) if m == id));
    assert!(matches!(ws.sync_from("main", Author::Agent(agent)).await, Err(VcsError::MergePending(_))));
    // Waiting survives the actor going away.
    ws.close().await.unwrap();
    drop(ws);
    let ws = repo.workspace("A", &wd).await.unwrap();
    assert!(matches!(ws.commit(Author::Agent(agent), "more").await, Err(VcsError::MergePending(_))));
    assert_eq!(ws.status().await.unwrap().len(), 1, "g is still being edited");

    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Agent(agent), "mine").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    // g was being edited while the merge landed: as for any head move under
    // a dirty working copy, the commit is merged with the branch.
    let c = ws.commit(Author::Agent(agent), "more").await.unwrap().unwrap();
    assert_eq!(c.parents[0], done.head);
    assert_eq!(repo.head("A").unwrap(), c.id);
    assert_eq!(read(&repo, &c.id, "f"), "mine\n");
    assert_eq!(read(&repo, &c.id, "g"), "more\n");
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "mine\n");
    assert_no_markers(&repo);
}

/// Abandoning the merge a workspace waits on: the working copy follows the
/// branch and keeps the commit's changes as uncommitted edits; the commit
/// stays readable. (More in `merge_followups.rs`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abandoned_merge_releases_the_waiting_workspace() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(&t.path().join("vcs"), &[("f", "f\n")]);
    let agent = AgentId::new();
    let wd = t.path().join("wd");
    let ws = repo.workspace("A", &wd).await.unwrap();
    write(&wd, "f", "mine\n");
    let outside = commit(&repo, "A", "f", "outside\n");
    let mine = ws.commit(Author::Agent(agent), "mine").await.unwrap().unwrap();
    let id = repo.pending_merges().unwrap()[0].id.clone();
    repo.abort_merge(&id).unwrap();
    // The workspace steps back to the commit's parent: the change is an
    // uncommitted edit again, nothing on disk moved.
    let st = ws.status().await.unwrap();
    assert_eq!(st.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), ["f"]);
    assert_eq!(ws.head().await.unwrap(), mine.parents[0]);
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "mine\n");
    ws.restore("f", None).await.unwrap();
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "f\n");
    ws.restore("f", Some(mine.id)).await.unwrap();
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "mine\n");
    // Committing it again merges it with the branch again: it waits rather
    // than overwriting the branch's change.
    let c = ws.commit(Author::Agent(agent), "mine again").await.unwrap().unwrap();
    assert_eq!(c.parents, mine.parents);
    assert_eq!(repo.head("A").unwrap(), outside);
    assert_eq!(repo.pending_merges().unwrap()[0].unresolved(), ["f"]);
}

/// GC sees a pending merge's objects as kinds it expects (a sanity check
/// on the stored record against the store's kinds).
#[test]
fn record_roots_have_the_kinds_the_store_has() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "f\n")]);
    commit(&repo, "A", "f", "fa\n");
    commit(&repo, "B", "f", "fb\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Contents(b"c\n".to_vec()), Author::Human, "x").unwrap();
    // fsck marks from every root with its expected kind: a wrong kind is reported as corrupt.
    assert_clean(&repo);
}

// ───────────────────────────── F2: decisions as porcelain ─────────────────────────────

/// What the merge-decision surfaces need (plan §6): the branch merged in,
/// taking a decision back, and each version's contents
/// on request — across a restart.
#[test]
fn decisions_can_be_taken_back_and_shown() {
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "f\n"), ("g", "g\n")]);
    commit(&repo, "A", "f", "fa\n");
    change_as(&repo, "B", &[("f", Some(b"fb\n")), ("g", None)], &[], Author::Human, "b");
    commit(&repo, "A", "g", "ga\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    let pm = repo.pending_merge(&id).unwrap();
    assert_eq!(pm.from.as_deref(), Some("B"), "the branch merged in is kept");
    assert_eq!(pm.unresolved(), vec!["f".to_string(), "g".to_string()]);

    // Contents of each version, on request; a deletion has none.
    assert_eq!(repo.merge_file_contents(&id, "f", MergeVersion::Side(MergeSide::Ours)).unwrap().unwrap(), b"fa\n");
    assert_eq!(repo.merge_file_contents(&id, "f", MergeVersion::Side(MergeSide::Theirs)).unwrap().unwrap(), b"fb\n");
    assert_eq!(repo.merge_file_contents(&id, "f", MergeVersion::Side(MergeSide::Ancestor)).unwrap().unwrap(), b"f\n");
    assert_eq!(repo.merge_file_contents(&id, "g", MergeVersion::Side(MergeSide::Theirs)).unwrap(), None);
    assert_eq!(repo.merge_file_contents(&id, "f", MergeVersion::Decided).unwrap(), None, "nothing decided yet");
    assert!(matches!(repo.merge_file_contents(&id, "nope", MergeVersion::Decided), Err(e) if e.is_not_found()));

    // Decide, read the decided version, take the decision back.
    repo.resolve_merge_file(&id, "f", MergeChoice::Contents(b"fa\nfb\n".to_vec()), Author::Human, "both").unwrap();
    assert_eq!(repo.merge_file_contents(&id, "f", MergeVersion::Decided).unwrap().unwrap(), b"fa\nfb\n");
    let pm = repo.clear_merge_decision(&id, "f").unwrap();
    assert_eq!(pm.unresolved(), vec!["f".to_string(), "g".to_string()]);
    assert!(matches!(repo.finish_merge(&id), Err(VcsError::Unresolved(_))));
    repo.clear_merge_decision(&id, "f").unwrap();

    // All of it survives a restart.
    let repo = reopen(repo);
    let pm = repo.pending_merge(&id).unwrap();
    assert_eq!(pm.from.as_deref(), Some("B"));
    assert_eq!(pm.unresolved(), vec!["f".to_string(), "g".to_string()]);
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Human, "B's").unwrap();
    repo.resolve_merge_file(&id, "g", MergeChoice::Side(MergeSide::Ours), Author::Human, "keep it").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(read(&repo, &done.head, "f"), "fb\n");
    assert_eq!(read(&repo, &done.head, "g"), "ga\n");
    assert_clean(&repo);
}

// ───────────────────────────── conflict by conflict, over several sittings ─────────────────────────────

/// What a person chose in half a file is kept: over a restart, and when the merge is made again because its branch moved
/// (as long as the file's versions are the same). Only a file with nothing open is decided.
#[test]
fn choices_in_half_a_file_are_kept() {
    use mlc_protocol::merge::PartPick::{Both, Ours, Theirs};
    let t = tempfile::tempdir().unwrap();
    let (repo, _) = fork(t.path(), &[("f", "1\n2\n3\n4\n5\n"), ("g", "g\n")]);
    commit(&repo, "A", "f", "a\n2\n3\n4\na\n");
    commit(&repo, "B", "f", "b\n2\n3\n4\nb\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    assert_eq!(repo.merge_file_parts(&id, "f").unwrap().picks, [None, None]);
    let pm = repo.pick_merge_parts(&id, "f", vec![None, Some(Both)], Author::Human, "").unwrap();
    assert_eq!(pm.unresolved(), ["f"], "one conflict is open");
    assert!(repo.pick_merge_parts(&id, "f", vec![Some(Ours)], Author::Human, "").is_err(), "a place per conflict");
    drop(repo);
    let repo = open(t.path());
    assert_eq!(repo.merge_file_parts(&id, "f").unwrap().picks, [None, Some(Both)]);

    // The branch gets another change and is merged again.
    commit(&repo, "B", "h", "h\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    assert_eq!(repo.merge_file_parts(&id, "f").unwrap().picks, [None, Some(Both)]);

    // The last choice decides the file, the choices stay readable, and one can be taken back.
    let pm = repo.pick_merge_parts(&id, "f", vec![Some(Theirs), Some(Both)], Author::Human, "").unwrap();
    assert!(pm.unresolved().is_empty());
    assert_eq!(repo.merge_file_contents(&id, "f", MergeVersion::Decided).unwrap().unwrap(), b"b\n2\n3\n4\na\nb\n");
    assert_eq!(repo.merge_file_parts(&id, "f").unwrap().picks, [Some(Theirs), Some(Both)]);
    let pm = repo.pick_merge_parts(&id, "f", vec![None, Some(Both)], Author::Human, "").unwrap();
    assert_eq!(pm.unresolved(), ["f"]);
    // A decision on the whole file replaces them.
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Ours), Author::Human, "").unwrap();
    assert_eq!(repo.merge_file_parts(&id, "f").unwrap().picks, [None, None]);
    // Left to the agent: it waits, and says so; taken back, nothing is left of it.
    assert_eq!(repo.leave_merge_file(&id, "f").unwrap().unresolved(), ["f"]);
    assert!(repo.merge_file_parts(&id, "f").unwrap().to_agent);
    repo.clear_merge_decision(&id, "f").unwrap();
    assert!(!repo.merge_file_parts(&id, "f").unwrap().to_agent);
    repo.pick_merge_parts(&id, "f", vec![Some(Ours), Some(Theirs)], Author::Human, "").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert_eq!(read(&repo, &done.head, "f"), "a\n2\n3\n4\nb\n");
    assert_clean(&repo);
}

/// What a merge would do is known before it is made, and looking changes nothing.
#[test]
fn a_merge_can_be_looked_at_before_it_is_made() {
    let t = tempfile::tempdir().unwrap();
    let (repo, base) = fork(t.path(), &[("f", "f\n"), ("g", "g\n"), ("h", "h\n")]);
    assert_eq!(repo.preview_merge(&repo.head("A").unwrap(), "main").unwrap(), None, "main has all of it");
    change_as(&repo, "A", &[("f", Some(b"fa\n")), ("g", None)], &[], Author::Human, "a");
    let p = repo.preview_merge(&repo.head("A").unwrap(), "main").unwrap().unwrap();
    assert_eq!((p.files, p.conflicts), (vec!["f".to_string(), "g".into()], vec![]), "main only has to move forward");
    change_as(&repo, "B", &[("f", Some(b"fb\n")), ("h", Some(b"hb\n"))], &[], Author::Human, "b");
    let p = repo.preview_merge(&repo.head("B").unwrap(), "A").unwrap().unwrap();
    assert_eq!((p.files, p.conflicts), (vec!["f".to_string(), "h".into()], vec!["f".to_string()]));
    let stored = repo.store().len();
    repo.preview_merge(&repo.head("B").unwrap(), "A").unwrap();
    assert_eq!(repo.store().len(), stored, "asking again stores nothing new");
    assert_eq!(repo.head("main").unwrap(), base);
    assert!(repo.pending_merges().unwrap().is_empty());
}

/// The result before it lands: files decided so far and files combined on their own, against the target.
#[test]
fn the_result_of_a_waiting_merge_can_be_read() {
    let t = tempfile::tempdir().unwrap();
    let ten = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
    let (repo, _) = fork(t.path(), &[("f", "f\n"), ("g", "g\n"), ("both", ten), ("mine", "m\n")]);
    change_as(&repo, "A", &[("f", Some(b"fa\n")), ("g", Some(b"ga\n")), ("both", Some(ten.replace("1\n2", "one\n2").as_bytes()))], &[], Author::Human, "a");
    change_as(&repo, "B", &[("f", Some(b"fb\n")), ("g", None), ("both", Some(ten.replace("9\n", "nine\n").as_bytes())), ("mine", Some(b"mb\n"))], &[], Author::Human, "b");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    let paths = |id: &str| repo.merge_result(id).unwrap().into_iter().map(|c| c.path).collect::<Vec<_>>();
    assert_eq!(paths(&id), ["both"]);
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Human, "").unwrap();
    repo.resolve_merge_file(&id, "g", MergeChoice::Side(MergeSide::Theirs), Author::Human, "").unwrap();
    let r = repo.merge_result(&id).unwrap();
    assert_eq!(r.iter().map(|c| (c.path.as_str(), c.kind)).collect::<Vec<_>>(), [
        ("both", mlc_protocol::FileChangeKind::Modified),
        ("f", mlc_protocol::FileChangeKind::Modified),
        ("g", mlc_protocol::FileChangeKind::Removed),
    ]);
    assert!(r[0].diff.as_ref().unwrap().contains("+nine") && !r[0].diff.as_ref().unwrap().contains("+one"));
    assert!(r[1].diff.as_ref().unwrap().contains("-fa\n+fb"));
    // What stays as the target has it is no change.
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Ours), Author::Human, "").unwrap();
    assert_eq!(paths(&id), ["both", "g"]);
}
