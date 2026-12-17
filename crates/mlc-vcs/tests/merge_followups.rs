//! Regression tests for the review of the merge engine and pending merges
//! (F1/F2, `docs/VCS_FINGERPRINT_PLAN.md` §5.1 "Review notes"): files that
//! share a version, files edited before and after per-file history, a finish
//! after the target was undone, a raced commit whose merge is abandoned or
//! replaced, merging a moved branch again, a decision racing a finish, and a
//! merge into a deleted branch.

use mlc_protocol::{AgentId, Author, ChangesetId};
use mlc_vcs::{
    Changeset, EntryKind, GcOptions, MergeChoice, MergePick, MergeSide, ObjectId, ObjectKind, Repo, RepoOptions, Tree,
    TreeEntry, VcsError,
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

fn change(repo: &Repo, branch: &str, changes: &[(&str, Option<&str>)], moves: &[(&str, &str)]) -> ChangesetId {
    let changes: Vec<(String, Option<Vec<u8>>)> =
        changes.iter().map(|(p, c)| (p.to_string(), c.map(|c| c.as_bytes().to_vec()))).collect();
    let moves: Vec<(String, String)> = moves.iter().map(|(f, t)| (f.to_string(), t.to_string())).collect();
    repo.commit_changes(branch, &changes, &moves, Author::Human, "c").unwrap().id
}

fn commit(repo: &Repo, branch: &str, path: &str, content: &str) -> ChangesetId {
    change(repo, branch, &[(path, Some(content))], &[])
}

fn read(repo: &Repo, cs: &ChangesetId, path: &str) -> Option<String> {
    repo.read_file(cs, path).ok().map(|b| String::from_utf8(b).unwrap())
}

/// main with `files`, plus branches `A` and `B` from it.
fn fork(dir: &Path, files: &[(&str, &str)]) -> Repo {
    let repo = open(dir);
    repo.create_empty_branch("main", None).unwrap();
    let ch: Vec<(&str, Option<&str>)> = files.iter().map(|(p, c)| (*p, Some(*c))).collect();
    change(&repo, "main", &ch, &[]);
    repo.create_branch("A", "main", None).unwrap();
    repo.create_branch("B", "main", None).unwrap();
    repo
}

fn write(root: &Path, rel: &str, data: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

// ───────────────────────────── the engine ─────────────────────────────

/// Two files with the same contents written by one change share one file
/// version (a version's identity has no path). Which of them a move on the
/// deleting side came from is then unknown: the modified/deleted file waits
/// for a decision instead of following "a" move into another file.
#[test]
fn a_version_shared_by_several_removed_files_is_not_followed_as_a_move() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("a/k.txt", "x\n"), ("b/k.txt", "x\n")]);
    let h = repo.head("main").unwrap();
    assert_eq!(repo.file_version_at(&h, "a/k.txt").unwrap(), repo.file_version_at(&h, "b/k.txt").unwrap());
    // B deletes a/k.txt and moves b/k.txt to c/k.txt; A edits a/k.txt.
    change(&repo, "B", &[("a/k.txt", None)], &[("b/k.txt", "c/k.txt")]);
    commit(&repo, "A", "a/k.txt", "x\nA's edit to a\n");
    let out = repo.merge("B", "A").unwrap();
    assert!(out.is_pending(), "{out:?}");
    assert_eq!(out.conflicts, ["a/k.txt"]);
    let pm = repo.pending_merge(out.pending.as_deref().unwrap()).unwrap();
    let f = &pm.files[0];
    assert_eq!(f.candidate(MergeSide::Theirs).unwrap().content, mlc_vcs::MergeContent::Missing);
    // c/k.txt was not touched by A's edit.
    let draft = repo.head("A").unwrap();
    assert_eq!(read(&repo, &draft, "a/k.txt").unwrap(), "x\nA's edit to a\n");

    // One removed source: the move is followed as before.
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("a/k.txt", "x\n"), ("b/k.txt", "x\n")]);
    change(&repo, "B", &[], &[("a/k.txt", "c/k.txt")]);
    commit(&repo, "A", "a/k.txt", "x\nA's edit to a\n");
    let out = repo.merge("B", "A").unwrap();
    assert!(!out.is_pending(), "{out:?}");
    assert_eq!(read(&repo, &out.head, "c/k.txt").unwrap(), "x\nA's edit to a\n");
    assert_eq!(read(&repo, &out.head, "b/k.txt").unwrap(), "x\n");
    assert_eq!(read(&repo, &out.head, "a/k.txt"), None);
}

/// A changeset written the way trees were before file versions existed.
fn legacy_cs(repo: &Repo, parents: Vec<ChangesetId>, f: &str, generation: u64, branch: &str) -> ChangesetId {
    let store = repo.store();
    let blob = store.put(ObjectKind::Blob, f.as_bytes()).unwrap();
    let entry = TreeEntry { name: "f".into(), kind: EntryKind::File, hash: blob, exec: false, version: None };
    let tree = store.put(ObjectKind::Tree, &Tree { entries: vec![entry] }.encode()).unwrap();
    let cs = Changeset {
        parents,
        tree,
        author: "human".into(),
        branch: branch.into(),
        message: "old".into(),
        time_ms: generation,
        generation,
        files_changed: 1,
        conflicts: vec![],
    };
    store.put(ObjectKind::Changeset, &cs.encode()).unwrap().into()
}

/// A branch that edited a file before per-file history existed, merged with
/// an edit made since: the histories share no version, so the project base
/// is the file's ancestor and the two edits combine line by line.
#[test]
fn an_edit_from_before_file_versions_merges_against_the_project_base() {
    let t = tempfile::tempdir().unwrap();
    let repo = open(t.path());
    let base = legacy_cs(&repo, vec![], "1\n2\n3\n4\n5\n", 1, "main");
    let b = legacy_cs(&repo, vec![base], "1\nB\n3\n4\n5\n", 2, "B");
    repo.create_empty_branch("main", None).unwrap();
    repo.reset_branch("main", base).unwrap();
    repo.create_branch("A", "main", None).unwrap();
    repo.create_branch("B", "main", None).unwrap();
    repo.reset_branch("B", b).unwrap();
    commit(&repo, "A", "f", "1\n2\n3\n4\nA\n");
    let out = repo.merge("B", "A").unwrap();
    assert!(!out.is_pending(), "{out:?}");
    assert_eq!(read(&repo, &out.head, "f").unwrap(), "1\nB\n3\n4\nA\n");

    // Both sides with versions and no shared history (deleted and added
    // again) still merge against an empty file: a decision.
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "1\n2\n3\n")]);
    change(&repo, "A", &[("f", None)], &[]);
    commit(&repo, "A", "f", "1\n2\n3\nA\n");
    change(&repo, "B", &[("f", None)], &[]);
    commit(&repo, "B", "f", "B\n1\n2\n3\n");
    assert!(repo.merge("B", "A").unwrap().is_pending());
}

// ───────────────────────────── finishing ─────────────────────────────

/// A merge waits; meanwhile a person undoes the target's last change.
/// Finishing does not bring the undone change back: the merge is made again
/// against the target as it is now, and decisions on files whose versions
/// did not change are kept (so it lands at once here).
#[test]
fn finishing_after_the_target_was_undone_keeps_the_undo() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n"), ("g", "g\n")]);
    commit(&repo, "A", "f", "fa\n");
    commit(&repo, "B", "f", "fb\n");
    let bad = commit(&repo, "A", "g", "BAD\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    let undone = repo.undo("A").unwrap();
    assert_ne!(undone, bad);
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Human, "theirs").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    assert!(!done.is_pending() && !done.fast_forward, "{done:?}");
    let head = repo.head("A").unwrap();
    assert_eq!(head, done.head);
    assert_eq!(read(&repo, &head, "g").unwrap(), "g\n", "the undone change came back");
    assert_eq!(read(&repo, &head, "f").unwrap(), "fb\n", "the decision was kept");
    assert_eq!(repo.changeset(&head).unwrap().parents[0], undone);
    assert!(repo.pending_merges().unwrap().is_empty());

    // Undone, and the file changed on the target since: it waits again.
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n"), ("g", "g\n")]);
    commit(&repo, "A", "f", "fa\n");
    commit(&repo, "B", "f", "fb\n");
    commit(&repo, "A", "g", "BAD\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Human, "theirs").unwrap();
    repo.undo("A").unwrap();
    let fa2 = commit(&repo, "A", "f", "fa2\n");
    let out = repo.finish_merge(&id).unwrap();
    assert!(out.is_pending() && out.conflicts == ["f"], "{out:?}");
    assert_eq!(repo.head("A").unwrap(), fa2);
    assert_eq!(out.replaced, std::slice::from_ref(&id));
    let pm = repo.pending_merges().unwrap();
    assert_eq!(pm.len(), 1);
    assert_eq!(pm[0].ours, fa2);
    assert_eq!(read(&repo, &pm[0].theirs, "g").unwrap(), "g\n", "theirs is B, not the undone change");
}

/// finish_merge must not let a decision slip in between building the merge
/// and landing it: a decision acknowledged during a finish is the one that
/// lands, or it fails (the merge is no longer waiting).
#[test]
fn a_decision_taken_during_a_finish_is_never_lost() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let t = tempfile::tempdir().unwrap();
    let mut files: Vec<(String, String)> = (0..3000).map(|i| (format!("d{}/f{i}.txt", i % 50), format!("{i}\n"))).collect();
    files.push(("f".into(), "f\n".into()));
    let fr: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let repo = fork(t.path(), &fr);
    commit(&repo, "A", "f", "fa\n");
    commit(&repo, "B", "f", "fb\n");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Contents(b"v0\n".to_vec()), Author::Human, "x").unwrap();
    // Move the target with changes everywhere so the merge into it takes a while.
    let ch: Vec<(String, String)> = (0..3000).map(|i| (format!("d{}/f{i}.txt", i % 50), format!("{i} moved\n"))).collect();
    let chr: Vec<(&str, Option<&str>)> = ch.iter().map(|(a, b)| (a.as_str(), Some(b.as_str()))).collect();
    change(&repo, "A", &chr, &[]);
    let stop = Arc::new(AtomicBool::new(false));
    let last_ok = Arc::new(AtomicUsize::new(0));
    let (r2, s2, l2, id2) = (repo.clone(), stop.clone(), last_ok.clone(), id.clone());
    let h = std::thread::spawn(move || {
        let mut i = 1;
        while !s2.load(Ordering::SeqCst) {
            let pick = MergeChoice::Contents(format!("v{i}\n").into_bytes());
            match r2.resolve_merge_file(&id2, "f", pick, Author::Human, "x") {
                Ok(_) => l2.store(i, Ordering::SeqCst),
                Err(e) => {
                    assert!(e.is_not_found(), "{e}");
                    break;
                }
            }
            i += 1;
        }
    });
    std::thread::sleep(Duration::from_millis(5));
    let out = repo.finish_merge(&id).unwrap();
    stop.store(true, Ordering::SeqCst);
    h.join().unwrap();
    assert!(!out.is_pending(), "{out:?}");
    let landed = read(&repo, &out.head, "f").unwrap();
    let k: usize = landed.trim().trim_start_matches('v').parse().unwrap();
    assert_eq!(k, last_ok.load(Ordering::SeqCst), "the last acknowledged decision is the one that landed");
    assert!(repo.pending_merges().unwrap().is_empty());
}

// ───────────────────────────── merging again ─────────────────────────────

/// The branch merged in moves on while its merge waits; merging it again
/// replaces the waiting merge (one per branch pair) and keeps the decisions
/// of files whose versions did not change.
#[test]
fn merging_a_moved_branch_again_replaces_the_waiting_merge() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n"), ("g", "g\n"), ("h", "h\n")]);
    commit(&repo, "A", "f", "fa\n");
    commit(&repo, "A", "h", "ha\n");
    commit(&repo, "B", "f", "fb\n");
    commit(&repo, "B", "h", "hb\n");
    let first = repo.merge("B", "A").unwrap().pending.unwrap();
    repo.resolve_merge_file(&first, "f", MergeChoice::Contents(b"fab\n".to_vec()), Author::Human, "both").unwrap();
    repo.resolve_merge_file(&first, "h", MergeChoice::Side(MergeSide::Ours), Author::Human, "ours").unwrap();
    repo.ask_merge_file(&first, "h", Author::Human, "really?").unwrap();
    // B keeps working: g changes, and h changes again.
    commit(&repo, "B", "g", "gb\n");
    commit(&repo, "B", "h", "hb2\n");
    let second = repo.merge("B", "A").unwrap();
    assert!(second.is_pending(), "{second:?}");
    assert_eq!(second.replaced, std::slice::from_ref(&first));
    assert_eq!(second.conflicts, ["h"], "f keeps its decision, h's incoming version changed");
    let pm = repo.pending_merges().unwrap();
    assert_eq!(pm.len(), 1, "one waiting merge of B into A");
    assert_eq!(pm[0].id, second.pending.clone().unwrap());
    let f = pm[0].files.iter().find(|f| f.path == "f").unwrap();
    let r = f.resolution.as_ref().unwrap();
    assert_eq!((r.pick, r.why.as_str(), r.by), (MergePick::Combined, "both", Author::Human));
    let h = pm[0].files.iter().find(|f| f.path == "h").unwrap();
    assert!(h.resolution.is_none() && h.question.is_none());
    assert!(matches!(repo.pending_merge(&first), Err(e) if e.is_not_found()));
    // The kept decision is written for the new merge: it lands and names it.
    repo.resolve_merge_file(second.pending.as_deref().unwrap(), "h", MergeChoice::Side(MergeSide::Theirs), Author::Human, "")
        .unwrap();
    let done = repo.finish_merge(second.pending.as_deref().unwrap()).unwrap();
    assert_eq!(read(&repo, &done.head, "f").unwrap(), "fab\n");
    assert_eq!(read(&repo, &done.head, "g").unwrap(), "gb\n");
    assert_eq!(read(&repo, &done.head, "h").unwrap(), "hb2\n");
    let v = repo.file_version_at(&done.head, "f").unwrap().unwrap();
    assert_eq!(repo.file_version_change(&done.head, &v).unwrap(), Some(done.head));

    // A merge of the moved branch that lands on its own drops the waiting one.
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n")]);
    commit(&repo, "A", "f", "fa\n");
    commit(&repo, "B", "f", "fb\n");
    let first = repo.merge("B", "A").unwrap().pending.unwrap();
    commit(&repo, "B", "f", "fa\n"); // B gives in
    let out = repo.merge("B", "A").unwrap();
    assert!(!out.is_pending(), "{out:?}");
    assert_eq!(out.replaced, [first]);
    assert!(repo.pending_merges().unwrap().is_empty());
}

/// Deleting a branch abandons the merges waiting to land on it (nothing
/// could finish them, and they would keep their history forever).
#[test]
fn deleting_a_branch_abandons_the_merges_waiting_to_land_on_it() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n")]);
    commit(&repo, "A", "f", "fa\n");
    commit(&repo, "B", "f", "fb\n");
    let into_a = repo.merge("B", "A").unwrap().pending.unwrap();
    let into_b = repo.merge("A", "B").unwrap().pending.unwrap();
    repo.delete_branch("A").unwrap();
    let pm = repo.pending_merges().unwrap();
    assert_eq!(pm.iter().map(|m| m.id.clone()).collect::<Vec<_>>(), [into_b], "{into_a} is gone");
    assert!(!repo.dir().join("merges").join(format!("{into_a}.merge")).exists());
    // A record left behind (e.g. a crash during the deletion) is dropped too.
    let rec = repo.dir().join("merges").join(format!("{}.merge", pm[0].id));
    let bytes = fs::read(&rec).unwrap();
    repo.delete_branch("B").unwrap();
    fs::write(&rec, bytes).unwrap();
    assert!(repo.pending_merges().unwrap().is_empty());
    assert!(!rec.exists());
}

// ───────────────────────────── workspaces ─────────────────────────────

/// A raced commit whose merge is abandoned: the workspace steps back to the
/// commit's parent, so its changes are uncommitted edits again (nothing on
/// disk moves), and the commit stays (GC root of the workspace) until the
/// next commit. That commit merges them with the branch again: the file both
/// changed waits for a decision instead of being overwritten.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abandoned_raced_commit_stays_in_the_working_copy() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(&t.path().join("vcs"), &[("f", "f\n"), ("g", "g\n"), ("h", "h\n")]);
    let agent = AgentId::new();
    let wd = t.path().join("wd");
    let ws = repo.workspace("A", &wd).await.unwrap();
    write(&wd, "f", "hours of agent work\n");
    write(&wd, "n", "new file\n");
    let outside = change(&repo, "A", &[("f", Some("outside\n")), ("g", Some("g outside\n"))], &[]);
    let mine = ws.commit(Author::Agent(agent), "mine").await.unwrap().unwrap();
    let id = repo.pending_merges().unwrap()[0].id.clone();
    write(&wd, "h", "h being edited\n");
    repo.abort_merge(&id).unwrap();

    let mut st: Vec<String> = ws.status().await.unwrap().into_iter().map(|c| c.path).collect();
    st.sort();
    assert_eq!(st, ["f", "h", "n"], "the commit's changes and the edit in progress");
    assert_eq!(ws.head().await.unwrap(), mine.parents[0]);
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "hours of agent work\n");
    assert_eq!(fs::read_to_string(wd.join("g")).unwrap(), "g\n", "the branch's changes arrive with the next commit");
    assert_eq!(fs::read_to_string(wd.join("h")).unwrap(), "h being edited\n");
    assert_eq!(fs::read_to_string(wd.join("n")).unwrap(), "new file\n");

    // GC keeps the commit while the workspace holds it, also after a restart.
    ws.close().await.unwrap();
    drop(ws);
    let later = SystemTime::now() + 40 * DAY;
    let repo = reopen(repo);
    for _ in 0..3 {
        repo.gc(&GcOptions { now: Some(later), ..GcOptions::sweep() }).unwrap();
    }
    assert!(repo.store().contains(&ObjectId::from(mine.id)), "the abandoned commit was collected");
    let ws = repo.workspace("A", &wd).await.unwrap();
    ws.restore("f", Some(mine.id)).await.unwrap();
    let c = ws.commit(Author::Agent(agent), "again").await.unwrap().unwrap();
    assert_eq!(c.parents, mine.parents);
    assert_eq!(repo.head("A").unwrap(), outside, "the branch's change to f is not overwritten");
    let pm = repo.pending_merges().unwrap();
    assert_eq!(pm.len(), 1);
    assert_eq!(pm[0].unresolved(), ["f"]);
    repo.resolve_merge_file(&pm[0].id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Agent(agent), "mine").unwrap();
    let head = repo.finish_merge(&pm[0].id).unwrap().head;
    assert_eq!(read(&repo, &head, "f").unwrap(), "hours of agent work\n");
    assert_eq!(read(&repo, &head, "g").unwrap(), "g outside\n");
    assert_eq!(read(&repo, &head, "h").unwrap(), "h being edited\n");
    assert_eq!(read(&repo, &head, "n").unwrap(), "new file\n");
    ws.close().await.unwrap();
}

/// A raced commit waits on merge M1. The branch moves again with another
/// conflicting change, and M1 is finished: the finish merges into the new
/// head and opens M2, which holds the agent's commit. The workspace waits
/// on M2 and keeps the agent's files; once M2 lands it follows the branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_waits_on_the_merge_that_replaced_its_own() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(&t.path().join("vcs"), &[("f", "f\n")]);
    let agent = AgentId::new();
    let wd = t.path().join("wd");
    let ws = repo.workspace("A", &wd).await.unwrap();
    write(&wd, "f", "agent work\n");
    commit(&repo, "A", "f", "outside 1\n");
    let mine = ws.commit(Author::Agent(agent), "mine").await.unwrap().unwrap();
    let m1 = repo.pending_merges().unwrap()[0].id.clone();
    repo.resolve_merge_file(&m1, "f", MergeChoice::Side(MergeSide::Theirs), Author::Agent(agent), "mine").unwrap();
    commit(&repo, "A", "f", "outside 2\n");
    let out = repo.finish_merge(&m1).unwrap();
    let m2 = out.pending.clone().expect("waits again");
    assert!(ws.status().await.unwrap().is_empty());
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "agent work\n");
    assert_eq!(ws.head().await.unwrap(), mine.id);
    write(&wd, "g", "next\n");
    assert!(matches!(ws.commit(Author::Agent(agent), "next").await, Err(VcsError::MergePending(m)) if m == m2));
    // Landing M2 releases the workspace; it follows the branch.
    repo.resolve_merge_file(&m2, "f", MergeChoice::Side(MergeSide::Theirs), Author::Agent(agent), "mine").unwrap();
    let done = repo.finish_merge(&m2).unwrap();
    assert!(!done.is_pending());
    let c = ws.commit(Author::Agent(agent), "next").await.unwrap().unwrap();
    assert_eq!(c.parents[0], done.head);
    assert_eq!(read(&repo, &c.id, "f").unwrap(), "agent work\n");
    assert_eq!(read(&repo, &c.id, "g").unwrap(), "next\n");
    ws.close().await.unwrap();
}
