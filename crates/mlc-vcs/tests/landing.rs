//! How a branch reaches another one and how that is taken back: landing only
//! what was tried ([`Repo::land`]), turning a waiting merge around, conflicts
//! one by one, undoing a landed change, and a working copy that follows its
//! branch without losing uncommitted edits.

use mlc_protocol::merge::{ConflictPart, PartPick};
use mlc_protocol::{AgentId, Author, ChangesetId};
use mlc_vcs::{MergeChoice, MergePick, MergeSide, Repo, RepoOptions, VcsError};
use std::fs;
use std::path::Path;

fn open(dir: &Path) -> Repo {
    Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap()
}

fn change(repo: &Repo, branch: &str, changes: &[(&str, Option<&[u8]>)], moves: &[(&str, &str)]) -> ChangesetId {
    let changes: Vec<(String, Option<Vec<u8>>)> = changes.iter().map(|(p, c)| (p.to_string(), c.map(|c| c.to_vec()))).collect();
    let moves: Vec<(String, String)> = moves.iter().map(|(f, t)| (f.to_string(), t.to_string())).collect();
    repo.commit_changes(branch, &changes, &moves, Author::Human, &format!("work on {branch}")).unwrap().id
}

fn commit(repo: &Repo, branch: &str, path: &str, content: &str) -> ChangesetId {
    change(repo, branch, &[(path, Some(content.as_bytes()))], &[])
}

fn read(repo: &Repo, branch: &str, path: &str) -> Option<String> {
    let head = repo.head(branch).unwrap();
    match repo.read_file(&head, path) {
        Ok(d) => Some(String::from_utf8(d).unwrap()),
        Err(e) if e.is_not_found() => None,
        Err(e) => panic!("{e}"),
    }
}

fn fork(dir: &Path, files: &[(&str, &str)]) -> Repo {
    let repo = open(dir);
    repo.create_empty_branch("main", None).unwrap();
    let changes: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(p, c)| (*p, Some(c.as_bytes()))).collect();
    change(&repo, "main", &changes, &[]);
    repo.create_branch("A", "main", None).unwrap();
    repo.create_branch("B", "main", None).unwrap();
    repo
}

fn assert_sound(repo: &Repo) {
    let f = repo.fsck().unwrap();
    assert!(f.missing.is_empty() && f.corrupt.is_empty(), "{f:?}");
}

const TEN: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";

// ───────────────────────────── landing ─────────────────────────────

#[test]
fn a_branch_lands_only_with_everything_its_target_has() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n")]);
    let a = commit(&repo, "A", "a", "a\n");
    let out = repo.land(&a, "A", "main", "merge A into main").unwrap().unwrap();
    assert_eq!((out.head, repo.head("main").unwrap(), out.before == out.head), (a, a, false));
    let again = repo.land(&a, "A", "main", "again").unwrap().unwrap();
    assert_eq!(again.before, again.head);
    // B never saw A's work: nothing moves until it takes main in.
    let b = commit(&repo, "B", "b", "b\n");
    assert!(repo.land(&b, "B", "main", "merge B into main").unwrap().is_none());
    assert_eq!(repo.head("main").unwrap(), a);
    let b = repo.merge("main", "B").unwrap().head;
    assert_eq!(repo.land(&b, "B", "main", "merge B into main").unwrap().unwrap().head, b);
    assert_eq!((read(&repo, "main", "a"), read(&repo, "main", "b")), (Some("a\n".into()), Some("b\n".into())));
    assert_sound(&repo);
}

/// Many branches landing at once: nobody's work is lost, whoever comes
/// second takes the first in and tries again.
#[test]
fn branches_landing_at_once_all_arrive() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n")]);
    std::thread::scope(|s| {
        for n in 0..6 {
            let repo = repo.clone();
            s.spawn(move || {
                let name = format!("agent/{n}");
                repo.create_branch(&name, "main", None).unwrap();
                commit(&repo, &name, &format!("file{n}"), "x\n");
                loop {
                    let head = repo.head(&name).unwrap();
                    if repo.land(&head, &name, "main", "land").unwrap().is_some() {
                        break;
                    }
                    assert!(!repo.merge("main", &name).unwrap().is_pending());
                }
            });
        }
    });
    let files = repo.list_files(&repo.head("main").unwrap()).unwrap();
    assert_eq!(files.len(), 7, "{files:?}");
    assert_sound(&repo);
}

// ───────────────────────────── turning a merge around ─────────────────────────────

/// The owner began to merge A into main and decided some files; the rest is
/// settled on A, with the owner's picks kept and each side meaning the same.
#[test]
fn a_waiting_merge_turns_around_with_its_decisions() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n"), ("g", "g\n"), ("h", "h\n")]);
    for f in ["f", "g", "h"] {
        commit(&repo, "A", f, &format!("{f} of A\n"));
        commit(&repo, "main", f, &format!("{f} of main\n"));
    }
    let id = repo.merge("A", "main").unwrap().pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Ours), Author::Human, "main's f").unwrap();
    repo.resolve_merge_file(&id, "g", MergeChoice::Contents(b"both g\n".to_vec()), Author::Human, "both").unwrap();
    let main = repo.head("main").unwrap();
    let agent = AgentId::new();
    let out = repo.turn_merge(&id, Author::Agent(agent), false).unwrap();
    assert_eq!((out.conflicts.clone(), out.replaced.clone()), (vec!["h".to_string()], vec![id.clone()]));
    let waiting = repo.pending_merges().unwrap();
    assert_eq!(waiting.len(), 1);
    let m = &waiting[0];
    assert_eq!((m.into.as_str(), m.from.as_deref(), m.author), ("A", Some("main"), Author::Agent(agent)));
    let f = m.files[0].resolution.clone().unwrap();
    assert_eq!((f.pick, f.by, f.why.as_str()), (MergePick::Side(MergeSide::Theirs), Author::Human, "main's f"));
    repo.resolve_merge_file(&m.id, "h", MergeChoice::Side(MergeSide::Ours), Author::Agent(agent), "A's h").unwrap();
    let done = repo.finish_merge(&m.id).unwrap();
    assert_eq!(repo.head("main").unwrap(), main, "main has not moved yet");
    repo.land(&done.head, "A", "main", "land").unwrap().unwrap();
    for (f, want) in [("f", "f of main\n"), ("g", "both g\n"), ("h", "h of A\n")] {
        assert_eq!(read(&repo, "main", f).as_deref(), Some(want));
    }
    assert_sound(&repo);
}

#[test]
fn a_fully_decided_merge_is_done_when_it_turns_around() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n")]);
    commit(&repo, "A", "f", "A\n");
    commit(&repo, "main", "f", "main\n");
    let id = repo.merge("A", "main").unwrap().pending.unwrap();
    repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Human, "").unwrap();
    let out = repo.turn_merge(&id, Author::System, false).unwrap();
    assert!(!out.is_pending());
    assert!(repo.pending_merges().unwrap().is_empty());
    assert_eq!(read(&repo, "A", "f").as_deref(), Some("A\n"));
    assert!(repo.land(&out.head, "A", "main", "land").unwrap().is_some());
}

/// An agent brings main in while a person decides the merge the other way
/// round: the agent gets the decisions, and the person's merge is not touched.
/// It cannot be swept away by a landing either once something is chosen in it.
#[test]
fn a_persons_merge_stays_while_the_branch_goes_on() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", TEN), ("g", "g\n")]);
    for (b, n) in [("A", "a"), ("main", "m")] {
        change(&repo, b, &[("f", Some(TEN.replace("2\n", &format!("{n}2\n")).replace("9\n", &format!("{n}9\n")).as_bytes())), ("g", Some(format!("{n}\n").as_bytes()))], &[]);
    }
    let id = repo.merge("A", "main").unwrap().pending.unwrap();
    assert!(!repo.pending_merge(&id).unwrap().chosen);
    repo.resolve_merge_file(&id, "g", MergeChoice::Side(MergeSide::Ours), Author::Human, "").unwrap();
    repo.pick_merge_parts(&id, "f", vec![Some(PartPick::Theirs), None], Author::Human, "").unwrap();
    let before = repo.pending_merge(&id).unwrap();
    assert!(before.chosen);
    let out = repo.turn_merge(&id, Author::System, true).unwrap();
    assert_eq!((out.conflicts.clone(), out.replaced.clone()), (vec!["f".to_string()], vec![]));
    assert_eq!(repo.pending_merge(&id).unwrap(), before);
    assert_eq!(repo.merge_file_parts(&id, "f").unwrap().picks, [Some(PartPick::Theirs), None]);
    // A settles its side and would land over the person's choices.
    let next = out.pending.unwrap();
    repo.resolve_merge_file(&next, "f", MergeChoice::Side(MergeSide::Ours), Author::System, "").unwrap();
    let head = repo.finish_merge(&next).unwrap().head;
    let main = repo.head("main").unwrap();
    assert!(matches!(repo.land(&head, "A", "main", "land"), Err(VcsError::MergeBegun { from, into }) if from == "A" && into == "main"));
    assert_eq!((repo.head("main").unwrap(), repo.pending_merge(&id).unwrap()), (main, before));
    // Choices taken back: nothing of anybody's is lost, so it lands.
    repo.clear_merge_decision(&id, "f").unwrap();
    repo.clear_merge_decision(&id, "g").unwrap();
    assert_eq!(repo.land(&head, "A", "main", "land").unwrap().unwrap().replaced, [id]);
}

// ───────────────────────────── conflicts one by one ─────────────────────────────

#[test]
fn a_file_is_settled_conflict_by_conflict() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", TEN), ("bin", "x"), ("gone", "g\n")]);
    commit(&repo, "A", "f", "1\nA2\n3\n4\n5\n6\n7\n8\nA9\n10\n");
    commit(&repo, "B", "f", "1\nB2\n3\n4\nB5\n6\n7\n8\nB9\n10\n");
    change(&repo, "A", &[("bin", Some(b"\0a")), ("gone", None), ("new", Some(b"same\nA\n"))], &[]);
    change(&repo, "B", &[("bin", Some(b"\0b")), ("gone", Some(b"kept\n")), ("new", Some(b"same\nB\n"))], &[]);
    let look = repo.preview_merge(&repo.head("B").unwrap(), "A").unwrap().unwrap();
    assert_eq!((look.conflicts.len(), look.places), (4, 5), "two in f, and one for each file that goes as a whole or has one");
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    let p = repo.merge_file_parts(&id, "f").unwrap();
    assert_eq!(p.conflicts(), 2, "B's line 5 is no conflict: {p:?}");
    assert!(matches!(&p.parts[1], ConflictPart::Conflict { ours, theirs, ancestor: Some(a), ours_line: 2, .. } if ours == "A2\n" && theirs == "B2\n" && a == "2\n"));
    let text = p.assemble(&[PartPick::Both, PartPick::Theirs]).unwrap();
    assert_eq!(text, "1\nA2\nB2\n3\n4\nB5\n6\n7\n8\nB9\n10\n");
    // Two files of one name that never had a common version: what they share is no question.
    let new = repo.merge_file_parts(&id, "new").unwrap();
    assert_eq!(new.parts[0], ConflictPart::Same { text: "same\n".into() });
    assert_eq!(new.conflicts(), 1);
    assert_eq!(repo.merge_file_parts(&id, "bin").unwrap().whole.as_deref(), Some("it is a binary file"));
    assert_eq!(repo.merge_file_parts(&id, "gone").unwrap().whole.as_deref(), Some("the target has no such file"));
}

// ───────────────────────────── undo of one change ─────────────────────────────

/// What was undone stays undone: the work is still on the branch it was made
/// on, and that branch takes the undo in before it lands again.
#[test]
fn an_undone_landing_does_not_come_back_with_the_next_one() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n")]);
    commit(&repo, "A", "f", "one\n");
    let a = commit(&repo, "A", "bad", "two\n");
    repo.land(&a, "A", "main", "land").unwrap().unwrap();
    // Also when main had not moved since: the same thing happens every time.
    let undo = repo.undo_change("main", &a, Author::Human).unwrap();
    assert_eq!((repo.head("main").unwrap(), repo.changeset(&undo).unwrap().parents), (undo, vec![a]));
    assert_eq!((read(&repo, "main", "f").as_deref(), read(&repo, "main", "bad")), (Some("f\n"), None));
    assert_eq!(repo.head("A").unwrap(), a, "the branch it was made on is left alone");
    assert!(matches!(repo.undo_change("main", &a, Author::Human), Err(VcsError::AlreadyUndone { change, .. }) if change == a));
    // Merging A would do nothing, and the reason is known.
    assert_eq!((repo.preview_merge(&a, "main").unwrap(), repo.taken_off(&a, "main").unwrap()), (None, Some(undo)));
    // A goes on and lands something else.
    let a2 = commit(&repo, "A", "good", "g\n");
    assert!(repo.land(&a2, "A", "main", "land").unwrap().is_none(), "main has something A has not: the undo");
    let a2 = repo.merge("main", "A").unwrap();
    assert!(!a2.is_pending());
    repo.land(&a2.head, "A", "main", "land").unwrap().unwrap();
    assert_eq!((read(&repo, "main", "f").as_deref(), read(&repo, "main", "bad"), read(&repo, "main", "good").as_deref()), (Some("f\n"), None, Some("g\n")));
    assert!(matches!(repo.undo_change("main", &ChangesetId([9; 32]), Author::Human), Err(e) if e.is_not_found()));
    assert_sound(&repo);
}

/// The same for a landing that needed a merge: the merge itself is on no
/// other branch, but what it brought is.
#[test]
fn an_undone_merge_does_not_come_back_either() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n")]);
    commit(&repo, "A", "bad", "bad\n");
    commit(&repo, "main", "m", "m\n");
    let m = repo.merge("A", "main").unwrap().head;
    let a = repo.head("A").unwrap();
    assert_eq!(repo.taken_off(&a, "main").unwrap(), None);
    let undo = repo.undo_change("main", &m, Author::Human).unwrap();
    assert_eq!((repo.taken_off(&a, "main").unwrap(), repo.taken_off(&repo.changeset(&m).unwrap().parents[0], "main").unwrap()), (Some(undo), None), "only what came with it");
    commit(&repo, "A", "good", "g\n");
    assert!(!repo.merge("A", "main").unwrap().is_pending());
    assert_eq!((read(&repo, "main", "bad"), read(&repo, "main", "good").as_deref(), read(&repo, "main", "m").as_deref()), (None, Some("g\n"), Some("m\n")));
}

/// After others landed on top, the change alone is taken out: moved, added
/// and removed files come back, later work stays, and undoing the undo
/// brings it back.
#[test]
fn an_older_landing_is_taken_out_from_under_later_work() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", TEN), ("old", "moved\n"), ("gone", "gone\n"), ("img", "\u{1}a")]);
    change(&repo, "A", &[("f", Some(b"1\nA\n3\n4\n5\n6\n7\n8\n9\n10\n")), ("add", Some(b"new\n")), ("gone", None), ("img", Some(b"\0\x02b"))], &[("old", "dir/new")]);
    let a = repo.head("A").unwrap();
    repo.land(&a, "A", "main", "land").unwrap().unwrap();
    commit(&repo, "main", "f", "1\nA\n3\n4\n5\n6\n7\n8\n9\nTEN\n");
    commit(&repo, "main", "later", "l\n");
    let undo = repo.undo_change("main", &a, Author::Human).unwrap();
    assert_eq!(read(&repo, "main", "f").as_deref(), Some("1\n2\n3\n4\n5\n6\n7\n8\n9\nTEN\n"));
    assert_eq!(repo.list_files(&undo).unwrap(), ["f", "gone", "img", "later", "old"]);
    assert_eq!(read(&repo, "main", "img").as_deref(), Some("\u{1}a"));
    assert!(matches!(repo.undo_change("main", &a, Author::Human), Err(VcsError::AlreadyUndone { .. })));
    assert_eq!(repo.taken_off(&a, "main").unwrap(), Some(undo));
    // A branch that had it takes the undo in, not the change back.
    repo.create_branch("C", "A", None).unwrap();
    assert!(!repo.merge("main", "C").unwrap().is_pending());
    assert_eq!(read(&repo, "C", "add"), None);
    // Undo the undo.
    let back = repo.undo_change("main", &undo, Author::Human).unwrap();
    let says = |id: &ChangesetId| repo.changeset(id).unwrap().message;
    assert!(says(&undo).starts_with("undo \"") && says(&back).starts_with("bring back \""), "{} / {}", says(&undo), says(&back));
    assert_eq!((read(&repo, "main", "add").as_deref(), repo.taken_off(&a, "main").unwrap()), (Some("new\n"), None));
    assert_eq!(read(&repo, "main", "f").as_deref(), Some("1\nA\n3\n4\n5\n6\n7\n8\n9\nTEN\n"));
    assert_sound(&repo);
}

#[test]
fn an_undo_that_would_take_later_work_with_it_is_refused() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n"), ("d", "file\n")]);
    change(&repo, "A", &[("f", Some(b"A\n")), ("add", Some(b"new\n")), ("d", None)], &[]);
    let a = repo.head("A").unwrap();
    repo.land(&a, "A", "main", "land").unwrap().unwrap();
    commit(&repo, "main", "f", "A and more\n");
    commit(&repo, "main", "add", "new\nand more\n");
    let head = commit(&repo, "main", "d/inside", "x\n");
    match repo.undo_change("main", &a, Author::Human) {
        Err(VcsError::BuiltOn(files)) => assert_eq!(files, ["add", "d", "f"]),
        r => panic!("{r:?}"),
    }
    assert_eq!(repo.head("main").unwrap(), head, "nothing happened");
}

/// Another branch has taken the change in: the undo reaches it like any other
/// change.
#[test]
fn an_undo_reaches_the_branches_that_took_the_change_in() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(t.path(), &[("f", "f\n")]);
    let a = commit(&repo, "A", "f", "A\n");
    repo.land(&a, "A", "main", "land").unwrap().unwrap();
    commit(&repo, "B", "b", "b\n");
    repo.merge("main", "B").unwrap();
    let undo = repo.undo_change("main", &a, Author::Human).unwrap();
    assert_eq!(repo.changeset(&undo).unwrap().parents, [a]);
    assert_eq!(repo.changeset(&undo).unwrap().message, "undo \"work on A\"");
    let b = repo.merge("main", "B").unwrap().head;
    repo.land(&b, "B", "main", "land").unwrap().unwrap();
    assert_eq!((read(&repo, "main", "f").as_deref(), read(&repo, "main", "b").as_deref()), (Some("f\n"), Some("b\n")));
}

// ───────────────────────────── working copies ─────────────────────────────

fn write(root: &Path, rel: &str, data: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// A merge lands on a branch while its working copy has uncommitted edits
/// (say, the combined file its agent just wrote): the working copy gets the
/// rest of the merge at once, so what is tried there is the merged state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_working_copy_follows_its_branch_around_uncommitted_edits() {
    let t = tempfile::tempdir().unwrap();
    let repo = fork(&t.path().join("vcs"), &[("f", "f\n"), ("g", "g\n"), ("h", "h\n"), ("k", "k\n")]);
    let wd = t.path().join("wd");
    let ws = repo.workspace("A", &wd).await.unwrap();
    commit(&repo, "A", "f", "fa\n");
    ws.status().await.unwrap();
    change(&repo, "B", &[("f", Some(b"fb\n")), ("g", Some(b"gb\n")), ("k", None), ("new/x", Some(b"x\n"))], &[]);
    let id = repo.merge("B", "A").unwrap().pending.unwrap();
    write(&wd, "f", "fa+fb\n");
    write(&wd, "h", "mine\n");
    write(&wd, "mine/y", "y\n");
    repo.resolve_merge_file(&id, "f", MergeChoice::Contents(b"fa+fb\n".to_vec()), Author::Human, "").unwrap();
    let done = repo.finish_merge(&id).unwrap();
    let changed: Vec<String> = ws.status().await.unwrap().into_iter().map(|c| c.path).collect();
    assert_eq!(ws.head().await.unwrap(), done.head);
    assert_eq!(changed, ["h", "mine/y"], "only what was never committed");
    assert_eq!(fs::read_to_string(wd.join("g")).unwrap(), "gb\n");
    assert_eq!(fs::read_to_string(wd.join("new/x")).unwrap(), "x\n");
    assert_eq!(fs::read_to_string(wd.join("h")).unwrap(), "mine\n");
    assert!(!wd.join("k").exists());
}

/// An edit of a file the branch changed too stays, and so does the whole
/// working copy, until its commit merges the two. So does a file the branch
/// wants to put a folder at.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_working_copy_with_a_clashing_edit_is_left_alone() {
    async fn followed(ws: &mlc_vcs::WorkspaceHandle) -> ChangesetId {
        ws.status().await.unwrap();
        ws.head().await.unwrap()
    }
    let t = tempfile::tempdir().unwrap();
    let repo = fork(&t.path().join("vcs"), &[("f", TEN), ("g", "g\n"), ("p", "p\n")]);
    let wd = t.path().join("wd");
    let ws = repo.workspace("A", &wd).await.unwrap();
    let base = followed(&ws).await;
    write(&wd, "f", "mine\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
    change(&repo, "A", &[("f", Some(b"1\n2\n3\n4\n5\n6\n7\n8\n9\ntheirs\n")), ("g", Some(b"g2\n"))], &[]);
    assert_eq!(followed(&ws).await, base);
    assert_eq!(fs::read_to_string(wd.join("g")).unwrap(), "g\n");
    let mine = ws.commit(Author::Human, "mine").await.unwrap().unwrap();
    assert_eq!(mine.parents.len(), 2);
    assert_eq!(fs::read_to_string(wd.join("f")).unwrap(), "mine\n2\n3\n4\n5\n6\n7\n8\n9\ntheirs\n");
    let base = followed(&ws).await;
    write(&wd, "d", "a file\n");
    commit(&repo, "A", "d/x", "in a folder\n");
    assert_eq!(followed(&ws).await, base);
    assert_eq!(fs::read_to_string(wd.join("d")).unwrap(), "a file\n");
    fs::remove_file(wd.join("d")).unwrap();
    assert_ne!(followed(&ws).await, base);
    // The branch removes a file that became a folder here.
    fs::remove_file(wd.join("p")).unwrap();
    write(&wd, "p/inside", "keep me\n");
    let head = change(&repo, "A", &[("p", None)], &[]);
    assert_eq!(followed(&ws).await, head);
    assert_eq!(fs::read_to_string(wd.join("p/inside")).unwrap(), "keep me\n");
}
