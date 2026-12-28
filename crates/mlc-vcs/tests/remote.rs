//! Exchanging history between two repositories, with honest and hostile peers.

use bytes::Bytes;
use futures::{StreamExt, future, stream};
use mlc_protocol::{Author, ChangesetId, FileChangeKind};
use mlc_vcs::{Changeset, EntryKind, FileVersion, MAX_IMPORT_FILE, ObjectId, ObjectKind, RefUpdate, Repo, RepoOptions, Result, Tree, TreeEntry, VcsError};
use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::timeout;

const NONE: ChangesetId = ChangesetId::NULL;

fn repo() -> (tempfile::TempDir, Repo) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repo::init_or_open(tmp.path().join("vcs")).unwrap();
    (tmp, repo)
}

/// One that merges for others, and gives up when that takes too long.
fn hub() -> (tempfile::TempDir, Repo) {
    let tmp = tempfile::tempdir().unwrap();
    let options = RepoOptions { max_work: 10_000_000_000, ..Default::default() };
    let repo = Repo::open_with(tmp.path().join("vcs"), options).unwrap();
    (tmp, repo)
}

/// Commit `path = content` pairs to `branch` (created if missing).
fn commit(repo: &Repo, branch: &str, files: &[(&str, &str)]) -> ChangesetId {
    if !repo.has_branch(branch) {
        repo.create_empty_branch(branch, None).unwrap();
    }
    let files: Vec<_> = files.iter().map(|(p, c)| (p.to_string(), Some(c.as_bytes().to_vec()))).collect();
    repo.commit_files(branch, &files, Author::Human, "edit").unwrap().id
}

fn update(branch: &str, old: ChangesetId, new: ChangesetId) -> RefUpdate {
    RefUpdate { branch: branch.into(), old, new, force: false }
}

/// Send what `to` lacks of `want`, given that it has `have`. Returns the number of objects.
async fn transfer(from: &Repo, to: &Repo, want: ChangesetId, have: &[ChangesetId]) -> usize {
    let objects = from.objects(&from.range(&[want], have).unwrap()).unwrap();
    let n = objects.len();
    assert_eq!(to.receive_pack(Box::pin(from.send_pack(objects))).await.unwrap(), n as u64);
    n
}

// ───────────────────────────── honest peers ─────────────────────────────

#[tokio::test]
async fn history_travels_whole_and_then_in_small_steps() {
    let ((_a, a), (_b, b)) = (repo(), repo());
    let big = "0123456789abcdef".repeat(40_000);
    commit(&a, "main", &[("README", "hi\n"), ("src/deep/x.rs", "x\n"), ("src/y.rs", "y\n"), ("big", &big)]);
    a.create_branch("topic", "main", None).unwrap();
    commit(&a, "topic", &[("src/t.rs", "t\n")]);
    commit(&a, "main", &[("src/y.rs", "y2\n")]);
    let head = a.merge("topic", "main").unwrap().head;

    transfer(&a, &b, head, &[]).await;
    b.push(&[update("main", NONE, head)]).unwrap();
    assert_eq!(b.log("main", 0).unwrap(), a.log("main", 0).unwrap());
    assert_eq!(b.flat_tree(&head).unwrap(), a.flat_tree(&head).unwrap());
    assert_eq!(b.read_file(&head, "big").unwrap(), big.as_bytes());

    // One changed file: its content and version, the three directories above it and the changeset.
    let next = commit(&a, "main", &[("src/deep/x.rs", "x2\n")]);
    assert_eq!(transfer(&a, &b, next, &[head]).await, 6);
    b.push(&[update("main", head, next)]).unwrap();
    // Nothing new, unknown ids on the other side, and sending it all again are fine too.
    assert_eq!(transfer(&a, &b, next, &[next]).await, 0);
    assert_eq!(a.range(&[next], &[ChangesetId([9; 32]), head]).unwrap(), vec![next]);
    let stored = b.store().len();
    transfer(&a, &b, next, &[]).await;
    assert_eq!(b.store().len(), stored);

    // Everything survives a restart.
    let dir = b.dir().to_path_buf();
    drop(b);
    let b = Repo::init_or_open(dir).unwrap();
    assert_eq!(b.read_file(&b.head("main").unwrap(), "src/deep/x.rs").unwrap(), b"x2\n");
}

#[tokio::test]
async fn a_merge_does_not_bring_along_what_the_other_side_has() {
    let (_a, a) = repo();
    commit(&a, "main", &[("m/0", "0\n")]);
    a.create_branch("topic", "main", None).unwrap();
    commit(&a, "topic", &[("t/1", "1\n")]);
    let files: Vec<(String, String)> = (0..50).map(|i| (format!("m/{i}"), format!("new {i}\n"))).collect();
    let main = commit(&a, "main", &files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect::<Vec<_>>());
    let topic = a.merge("main", "topic").unwrap().head;
    let range = a.range(&[topic], &[main]).unwrap();
    assert_eq!(range.len(), 2);
    // Topic's own file and its version, its directory and top directory, its changeset; merged top directory and merge.
    assert_eq!(a.objects(&range).unwrap().len(), 7);
}

/// Renaming a directory is an everyday thing, however much is in it.
#[tokio::test]
async fn what_only_moved_does_not_travel_again() {
    let ((_a, a), (_b, b)) = (repo(), repo());
    let start = commit(&a, "main", &[("img/big/1", "1"), ("img/big/2", "2"), ("img/x", "x"), ("old", "text"), ("z/f", "z")]);
    transfer(&a, &b, start, &[]).await;
    b.push(&[update("main", NONE, start)]).unwrap();
    let mv = |from: &str, to: &str, text: &str| [(from.to_string(), None), (to.to_string(), Some(text.as_bytes().to_vec()))];
    let files = [mv("img/big/1", "a/img/big/1", "1"), mv("img/big/2", "a/img/big/2", "2"), mv("img/x", "a/img/x", "edited"), mv("old", "new", "text")];
    let next = a.commit_files("main", &files.concat(), Author::Human, "move").unwrap().id;
    // The edited file, a version for each of the four, their directories and the changeset.
    assert_eq!(transfer(&a, &b, next, &[start]).await, 1 + 4 + 4 + 1);
    b.push(&[update("main", start, next)]).unwrap();
    assert_eq!(b.flat_tree(&next).unwrap(), a.flat_tree(&next).unwrap());
}

/// Where every file comes from, through edits, moves, merges and an undo.
#[tokio::test]
async fn the_history_of_each_file_travels_too() {
    let ((_a, a), (_hub, hub), (_late, late)) = (repo(), repo(), repo());
    let lines = |edits: &[(usize, &str)]| (0..30).map(|n| edits.iter().find(|e| e.0 == n).map_or(format!("{n}\n"), |e| format!("{}\n", e.1))).collect::<String>();
    let undone = commit(&a, "main", &[("f", &lines(&[])), ("d/g", "g\n"), ("same", "g\n")]);
    a.create_branch("topic", "main", None).unwrap();
    commit(&a, "topic", &[("f", &lines(&[(2, "topic")])), ("d/g", "topic\n")]);
    commit(&a, "topic", &[("f", &lines(&[(2, "topic 2")]))]);
    let mut heads = vec![undone, commit(&a, "main", &[("f", &lines(&[(20, "main")]))])];
    let merged = a.merge("topic", "main").unwrap();
    assert_eq!((merged.premerged, merged.conflicts), (vec!["f".to_string()], vec![]));
    heads.push(merged.head);
    let moved = a.commit_changes("main", &[], &[("f".into(), "moved/f".into()), ("same".into(), "e".into())], Author::Human, "move").unwrap();
    heads.push(moved.id);
    heads.push(commit(&a, "main", &[("moved/f", "edited\n")]));
    heads.push(a.commit_files("main", &[("d/g".into(), None)], Author::Human, "remove").unwrap().id);
    heads.push(a.undo_change("main", heads.last().unwrap(), Author::Human).unwrap());

    let mut have = NONE;
    for head in heads {
        transfer(&a, &hub, head, &[have]).await;
        hub.push(&[update("main", have, head)]).unwrap();
        have = head;
    }
    // Somebody who comes later gets all of it at once, from the hub.
    transfer(&hub, &late, have, &[]).await;
    late.push(&[update("main", NONE, have)]).unwrap();
    for r in [&hub, &late] {
        assert_eq!(r.flat_tree(&have).unwrap(), a.flat_tree(&have).unwrap());
        for path in r.list_files(&have).unwrap() {
            let mut todo = vec![r.file_version_at(&have, &path).unwrap().unwrap()];
            while let Some(id) = todo.pop() {
                let version = r.file_version(&id).unwrap();
                assert_eq!(version, a.file_version(&id).unwrap(), "{path}");
                assert_eq!(r.file_version_change(&have, &id).unwrap(), a.file_version_change(&have, &id).unwrap());
                r.store().get(&version.fingerprint).unwrap();
                todo.extend(version.parents);
            }
        }
        let check = r.fsck().unwrap();
        assert!(check.missing.is_empty() && check.corrupt.is_empty(), "{check:?}");
    }
    let depth = late.file_version(&late.file_version_at(&have, "moved/f").unwrap().unwrap()).unwrap().generation;
    assert_eq!(depth, 6, "added, twice edited on topic, merged, moved, edited");
}

#[test]
fn pages_of_history_add_up_to_the_log() {
    let (_a, a) = repo();
    commit(&a, "main", &[("0", "0")]);
    for i in 0..12 {
        let topic = format!("t{}", i % 4);
        if a.has_branch(&topic) {
            a.merge("main", &topic).unwrap();
        } else {
            a.create_branch(&topic, "main", None).unwrap();
        }
        commit(&a, &topic, &[(&topic, &i.to_string())]);
        commit(&a, "main", &[("m", &i.to_string())]);
        if i % 3 == 0 {
            a.merge(&topic, "main").unwrap();
        }
    }
    let all: Vec<ChangesetId> = a.log("main", 0).unwrap().iter().map(|c| c.id).collect();
    for size in [1, 3, 7, 1000] {
        let mut paged = Vec::new();
        let mut from = vec![a.head("main").unwrap()];
        while !from.is_empty() {
            let page = a.log_page(&from, size).unwrap();
            assert!((1..=size).contains(&page.changesets.len()));
            paged.extend(page.changesets.iter().map(|(id, _)| *id));
            from = page.next;
        }
        assert_eq!(paged, all, "pages of {size}");
    }
}

// ───────────────────────────── branches ─────────────────────────────

#[test]
fn push_drops_nothing_unless_forced() {
    let (_a, a) = repo();
    let one = commit(&a, "main", &[("f", "1")]);
    let two = commit(&a, "main", &[("f", "2")]);
    a.push(&[update("x", NONE, two)]).unwrap();
    let i = a.inspect(&[update("x", two, one), update("y", NONE, two)]).unwrap();
    assert_eq!((i[0].fast_forward, i[1].fast_forward), (false, true));
    assert!(i[0].changesets.is_empty() && i[1].changesets.is_empty());
    // What another branch has already is still new to this one: that is how a merge shows.
    a.create_branch("topic", "main", None).unwrap();
    let three = commit(&a, "topic", &[("f", "3")]);
    let i = a.inspect(&[update("main", two, three), update("y", NONE, three)]).unwrap();
    assert_eq!((&i[0].changesets, &i[1].changesets), (&vec![three], &vec![three]));

    // One refused update holds back the others.
    let r = a.push(&[update("y", NONE, two), update("x", two, one)]);
    assert!(matches!(r, Err(VcsError::NotFastForward(b)) if b == "x"));
    assert!(!a.has_branch("y"));
    assert!(matches!(a.push(&[update("x", one, two)]), Err(VcsError::Stale { .. })));
    a.push(&[RefUpdate { force: true, ..update("x", two, one) }]).unwrap();
    assert_eq!(a.head("x").unwrap(), one);
    a.push(&[update("x", one, NONE)]).unwrap();
    assert!(!a.has_branch("x"));
    // A name that reads like an id would hide that changeset.
    assert!(matches!(a.push(&[update(&one.to_hex(), NONE, two)]), Err(VcsError::InvalidBranchName(_))));
}

#[test]
fn only_one_of_many_racing_pushes_wins() {
    let (_a, a) = repo();
    let mut head = commit(&a, "main", &[("f", "start")]);
    for round in 0..20 {
        let rivals: Vec<ChangesetId> = (0..8)
            .map(|i| {
                let name = format!("r{round}-{i}");
                a.create_branch(&name, "main", None).unwrap();
                commit(&a, &name, &[("f", &name)])
            })
            .collect();
        let won: Vec<ChangesetId> = std::thread::scope(|s| {
            let push = |new: &ChangesetId| a.push(&[update("main", head, *new)]).is_ok().then_some(*new);
            let threads: Vec<_> = rivals.iter().map(|new| s.spawn(move || push(new))).collect();
            threads.into_iter().filter_map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(won, [a.head("main").unwrap()]);
        head = won[0];
    }
}

#[test]
fn a_clean_merge_moves_the_branch_and_any_other_leaves_it_alone() {
    let (_a, a) = repo();
    let base = commit(&a, "main", &[("f", "a\nb\nc\n"), ("g", "1\n")]);
    for topic in ["clean", "clash"] {
        a.create_branch(topic, "main", None).unwrap();
    }
    let clean = commit(&a, "clean", &[("g", "2\n")]);
    let clash = commit(&a, "clash", &[("f", "a\nTHEIRS\nc\n")]);
    let main = commit(&a, "main", &[("f", "a\nOURS\nc\n")]);
    let merge = |src, expected| a.merge_clean(src, "main", expected, Author::Human, "merge it");

    let look = || {
        assert!(a.compare(&main, &clean).unwrap().conflicts.is_empty());
        (a.compare(&main, &clash).unwrap(), a.store().len())
    };
    let (_, stored) = look();
    let (c, again) = look();
    assert_eq!(again, stored, "looking twice stores nothing more");
    assert_eq!((c.merge_base, c.changesets, c.conflicts), (base, vec![clash], vec!["f".to_string()]));
    assert_eq!(c.files.len(), 1);
    assert_eq!((c.files[0].path.as_str(), c.files[0].kind), ("f", FileChangeKind::Modified));

    assert!(matches!(merge(&clash, main), Err(VcsError::Conflict(paths)) if paths == ["f"]));
    assert!(matches!(merge(&clean, base), Err(VcsError::Stale { .. })));
    assert_eq!(a.head("main").unwrap(), main);
    let done = merge(&clean, main).unwrap();
    assert_eq!(a.changeset(&done.head).unwrap().parents, [main, clean]);
    assert_eq!(a.read_file(&done.head, "f").unwrap(), b"a\nOURS\nc\n");
    assert_eq!(a.read_file(&done.head, "g").unwrap(), b"2\n");
    assert!(merge(&clean, done.head).unwrap().up_to_date);
    let ahead = commit(&a, "clean", &[("g", "3\n")]);
    a.merge("main", "clean").unwrap();
    assert!(merge(&a.head("clean").unwrap(), done.head).unwrap().fast_forward);
    assert!(a.is_ancestor(&ahead, &a.head("main").unwrap()).unwrap());
}

/// Random lines out of two different ones: the worst there is for a line diff.
#[test]
fn hostile_content_does_not_keep_the_diff_busy() {
    let (_a, a) = hub();
    let noise = |mut x: u64| -> String {
        let mut next = || {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            if x >> 63 == 0 { "a\n" } else { "b\n" }
        };
        (0..1_000_000).map(|_| next()).collect()
    };
    commit(&a, "main", &[("noise", &noise(1))]);
    a.create_branch("topic", "main", None).unwrap();
    let topic = commit(&a, "topic", &[("noise", &noise(2))]);
    let main = commit(&a, "main", &[("noise", &noise(3))]);
    let started = std::time::Instant::now();
    let c = a.compare(&main, &topic).unwrap();
    assert!(started.elapsed().as_secs() < 20, "took {:?}", started.elapsed());
    assert_eq!(c.conflicts, ["noise"]);
    assert!(c.files[0].diff.as_ref().unwrap().contains("too large to diff"));
}

/// Files rewritten from top to bottom on both sides take quadratic time to
/// merge: they have to be given up as conflicts, and quickly.
#[test]
fn a_merge_that_would_take_forever_is_a_conflict() {
    let (_a, a) = hub();
    let lines = |side: &str| (0..60_000).map(|i| format!("{side}{i}\n")).collect::<String>();
    commit(&a, "main", &[("huge", &lines("base")), ("small", "1\n2\n3\n")]);
    a.create_branch("topic", "main", None).unwrap();
    let topic = commit(&a, "topic", &[("huge", &lines("theirs")), ("small", "1\n2\nthree\n")]);
    let main = commit(&a, "main", &[("huge", &lines("ours")), ("small", "one\n2\n3\n")]);
    let started = std::time::Instant::now();
    assert_eq!(a.compare(&main, &topic).unwrap().conflicts, ["huge"]);
    assert!(started.elapsed().as_secs() < 20, "took {:?}", started.elapsed());
    // A few changes in a file of the same size are merged.
    let edited = |n: usize, with: &str| lines("base").replacen(&format!("base{n}\n"), with, 1);
    commit(&a, "topic", &[("huge", &edited(100, "x\n")), ("small", "1\n2\n3\n")]);
    commit(&a, "main", &[("huge", &edited(50_000, "y\n")), ("small", "1\n2\n3\n")]);
    let merged = a.merge("topic", "main").unwrap();
    assert_eq!(merged.conflicts, Vec::<String>::new());
    let text = String::from_utf8(a.read_file(&merged.head, "huge").unwrap()).unwrap();
    assert_eq!((text.lines().nth(100), text.lines().nth(50_000)), (Some("x"), Some("y")));
    // So are changes at the top and at the bottom on both sides, though a diff may
    // have to compare all the lines in between.
    a.merge("main", "topic").unwrap();
    let ends = |top: usize| text.replacen(&format!("base{top}\n"), "x\n", 1).replacen(&format!("base{}\n", 59_999 - top), "x\n", 1);
    commit(&a, "topic", &[("huge", &ends(10))]);
    commit(&a, "main", &[("huge", &ends(20))]);
    assert_eq!(a.merge("topic", "main").unwrap().conflicts, Vec::<String>::new());
}

#[test]
fn a_huge_changeset_lists_every_file_but_not_every_diff() {
    let (_a, a) = repo();
    let big = "0123456789\n".repeat(400_000);
    let id = commit(&a, "main", &[("a", &big), ("b", &big), ("c", "small\n")]);
    let files = a.list_changes(&NONE, &id).unwrap();
    let has_diff: Vec<(&str, bool)> = files.iter().map(|f| (f.path.as_str(), f.diff.is_some())).collect();
    assert_eq!(has_diff, [("a", true), ("b", false), ("c", true)]);
}

#[test]
fn directories_are_listed_with_sizes() {
    let (_a, a) = repo();
    let id = commit(&a, "main", &[("dir/sub/x", "12345"), ("dir/long", &"z".repeat(9000)), ("top", "")]);
    let list = |path: &str| -> Vec<(String, EntryKind, u64)> {
        a.list_dir(&id, path).unwrap().into_iter().map(|(e, n)| (e.name, e.kind, n)).collect()
    };
    assert_eq!(list(""), [("dir".into(), EntryKind::Dir, 0), ("top".into(), EntryKind::File, 0)]);
    assert_eq!(list("dir"), [("long".into(), EntryKind::File, 9000), ("sub".into(), EntryKind::Dir, 0)]);
    assert!(a.list_dir(&id, "top").unwrap_err().is_not_found());
    assert!(a.list_dir(&id, "nope").unwrap_err().is_not_found());
}

// ───────────────────────────── hostile peers ─────────────────────────────

/// An uncompressed record as it travels.
fn record(kind: ObjectKind, body: &[u8]) -> (ObjectId, Vec<u8>) {
    let id = ObjectId::compute(kind, body);
    let mut r = id.0.to_vec();
    r.extend((body.len() as u32).to_le_bytes());
    r.push((kind as u8) << 4);
    r.extend(body);
    (id, r)
}

async fn receive(repo: &Repo, records: &[Vec<u8>]) -> Result<u64> {
    let mut pack = b"MLCPACK1".to_vec();
    pack.extend((records.len() as u64).to_le_bytes());
    pack.extend(records.concat());
    receive_raw(repo, pack).await
}

async fn receive_raw(repo: &Repo, bytes: Vec<u8>) -> Result<u64> {
    // In pieces, as a network would deliver them.
    let pieces: Vec<_> = bytes.chunks(1000).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
    repo.receive_pack(stream::iter(pieces)).await
}

fn entry(name: &str, kind: EntryKind, hash: ObjectId) -> TreeEntry {
    TreeEntry { name: name.into(), kind, hash, exec: false, version: None }
}

fn tree(entries: Vec<TreeEntry>) -> (ObjectId, Vec<u8>) {
    record(ObjectKind::Tree, &Tree { entries }.encode())
}

fn changeset(tree: ObjectId, parents: Vec<ChangesetId>, generation: u64) -> (ChangesetId, Vec<u8>) {
    changeset_at(1, tree, parents, generation)
}

fn changeset_at(time_ms: u64, tree: ObjectId, parents: Vec<ChangesetId>, generation: u64) -> (ChangesetId, Vec<u8>) {
    let cs = Changeset {
        parents,
        tree,
        author: "human".into(),
        branch: "main".into(),
        message: "m".into(),
        time_ms,
        generation,
        files_changed: 1,
        conflicts: vec![],
    };
    let (id, r) = record(ObjectKind::Changeset, &cs.encode());
    (id.into(), r)
}

#[tokio::test]
async fn malformed_and_unsafe_objects_are_refused() {
    let (_a, a) = repo();
    let (blob, blob_rec) = record(ObjectKind::Blob, b"data");
    let file = |name: &str| entry(name, EntryKind::File, blob);
    let long = "n".repeat(256);
    let names = ["", ".", "..", "a/b", "../x", "a\\b", "a\0b", ".git", ".GIT", ".g\u{200c}it", &long];
    let mut bad: Vec<(String, Vec<u8>)> = names.iter().map(|n| (format!("name {n:?}"), tree(vec![file(n)]).1)).collect();
    let mut add = |what: &str, rec: Vec<u8>| bad.push((what.into(), rec));
    add("unsorted", tree(vec![file("b"), file("a")]).1);
    add("twice", tree(vec![file("a"), file("a")]).1);
    add("empty tree", tree(vec![]).1);
    add("more than 16 MiB", tree((0..370_000).map(|n| file(&format!("{n:06}"))).collect()).1);
    add("null entry", tree(vec![entry("a", EntryKind::File, ObjectId::NULL)]).1);
    add("executable directory", tree(vec![TreeEntry { exec: true, ..entry("a", EntryKind::Dir, blob) }]).1);
    let mut padded = Tree { entries: vec![file("a")] }.encode();
    padded.push(0);
    add("trailing bytes", record(ObjectKind::Tree, &padded).1);
    add("not a tree", record(ObjectKind::Tree, b"nonsense").1);
    add("not a changeset", record(ObjectKind::Changeset, b"nonsense").1);
    add("three parents", changeset(blob, vec![ChangesetId([1; 32]), ChangesetId([2; 32]), ChangesetId([3; 32])], 2).1);
    add("null parent", changeset(blob, vec![NONE], 2).1);
    add("after the end of time", changeset_at(8_640_000_000_000_001, blob, vec![], 1).1);
    let mut lie = blob_rec.clone();
    lie[0] ^= 1;
    add("wrong id", lie);
    let mut kind = blob_rec.clone();
    kind[36] = 0x70;
    add("unknown kind", kind);
    // A few bytes that claim to unpack to 4 GiB, and a frame that lies about its size.
    let mut bomb = blob_rec[..32].to_vec();
    bomb.extend(8u32.to_le_bytes());
    bomb.push(0x11);
    bomb.extend([0xff; 8]);
    add("bomb", bomb);
    for (what, rec) in &bad {
        let r = receive(&a, std::slice::from_ref(rec)).await;
        assert!(matches!(r, Err(VcsError::Invalid(_) | VcsError::TooLarge(_))), "{what}: {r:?}");
        assert!(a.store().is_empty(), "{what} was stored");
    }

    // The same things in order are fine, so the checks above failed for the right reason.
    let (_, good) = tree(vec![file(".gitignore"), file("a"), file("b")]);
    assert_eq!(receive(&a, &[blob_rec, good]).await.unwrap(), 2);
}

#[tokio::test]
async fn a_transfer_that_breaks_off_is_an_error() {
    let (_a, a) = repo();
    let (blob, rec) = record(ObjectKind::Blob, &[7; 5000]);
    let mut pack = b"MLCPACK1".to_vec();
    pack.extend(1u64.to_le_bytes());
    pack.extend(&rec);
    for cut in [0, 5, 15, 16, 40, 53, pack.len() - 1] {
        let r = receive_raw(&a, pack[..cut].to_vec()).await;
        assert!(matches!(r, Err(VcsError::Invalid(_))), "cut at {cut}: {r:?}");
        assert!(!a.store().contains(&blob));
    }
    assert!(matches!(receive_raw(&a, b"GIF89a.. whatever".to_vec()).await, Err(VcsError::Invalid(_))));
    let mut huge = pack.clone();
    huge[16 + 32..16 + 36].copy_from_slice(&(MAX_IMPORT_FILE as u32 + 1).to_le_bytes());
    assert!(matches!(receive_raw(&a, huge).await, Err(VcsError::TooLarge(_))));
    let failing = stream::iter([Ok(Bytes::from(pack[..60].to_vec())), Err(std::io::Error::other("reset"))]);
    assert!(matches!(a.receive_pack(failing).await, Err(VcsError::Invalid(_))));
    assert_eq!(receive_raw(&a, pack).await.unwrap(), 1);
}

/// If each of them held a thread, a few would stop everybody else.
#[test]
fn slow_senders_do_not_hold_up_others() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(2).build().unwrap();
    rt.block_on(async {
        let (_a, a) = repo();
        let silent = Arc::new(Semaphore::new(0));
        for _ in 0..20 {
            let (a, silent) = (a.clone(), silent.clone());
            let silence = stream::once(async move {
                silent.add_permits(1);
                future::pending().await
            });
            let chunks = stream::iter([Ok(Bytes::from_static(b"MLCPACK1"))]).chain(silence);
            tokio::spawn(async move { a.receive_pack(Box::pin(chunks)).await });
        }
        let _all = timeout(Duration::from_secs(20), silent.acquire_many(20)).await.expect("slow senders wait in line");
        let (blob, rec) = record(ObjectKind::Blob, b"data");
        timeout(Duration::from_secs(20), receive(&a, &[rec])).await.expect("waits for slow senders").unwrap();
        assert!(a.store().contains(&blob));
    });
}

/// A record of `size` bytes that takes a few KB to send.
fn bomb(n: usize, size: usize) -> Vec<u8> {
    let mut body = vec![0; size];
    body[n] = 1;
    let id = blake3::Hasher::new().update(&[ObjectKind::Blob as u8]).update_rayon(&body).finalize();
    let frame = zstd::bulk::compress(&body, 1).unwrap();
    [&id.as_bytes()[..], &(frame.len() as u32 + 4).to_le_bytes(), &[0x11], &(size as u32).to_le_bytes(), &frame].concat()
}

#[tokio::test]
async fn an_upload_does_not_unpack_without_end() {
    let tmp = tempfile::tempdir().unwrap();
    let open = |name: &str, max_unpacked| Repo::open_with(tmp.path().join(name), RepoOptions { max_unpacked, ..Default::default() }).unwrap();
    let (hub, clone) = (open("hub", 3 << 20), open("clone", RepoOptions::default().max_unpacked));
    // 100 KB that do not compress, so 50 times the size of it all is almost 5 MiB. The rest is 1 MiB each.
    let mut noise = vec![0; 100_000];
    blake3::Hasher::new().finalize_xof().fill(&mut noise);
    let mut records = vec![record(ObjectKind::Blob, &noise).1];
    records.extend((0..9).map(|n| bomb(n, 1 << 20)));
    assert!(matches!(receive(&hub, &records).await, Err(VcsError::TooLarge(_))));
    assert_eq!(hub.store().len(), 1 + 8, "it went on until it was too much");
    // What is here already does not count, so a second try gets further.
    assert_eq!(receive(&hub, &records).await.unwrap(), 10);
    // Whoever clones gets all of that at once.
    assert_eq!(receive(&clone, &records).await.unwrap(), 10);
}

/// The index makes the next start faster, nothing else.
#[tokio::test]
async fn a_transfer_does_not_fail_because_the_index_cannot_be_saved() {
    let (_a, a) = repo();
    fs::create_dir(a.store().dir().join("index.ckpt")).unwrap();
    let records: Vec<Vec<u8>> = (0..10_001u32).map(|n| record(ObjectKind::Blob, &n.to_le_bytes()).1).collect();
    assert_eq!(receive(&a, &records).await.unwrap(), 10_001);
    assert!(a.store().checkpoint().is_err());
    // The next one saves it, and after that there is nothing to save for a while.
    fs::remove_dir(a.store().dir().join("index.ckpt")).unwrap();
    for (n, unsaved) in [(10_001u32, 0), (10_002, 1)] {
        receive(&a, &[record(ObjectKind::Blob, &n.to_le_bytes()).1]).await.unwrap();
        assert_eq!(a.store().objects_since_checkpoint(), unsaved);
    }
}

/// Counts what is on the heap.
struct Heap;
static USED: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static HEAP: Heap = Heap;

// SAFETY: the system's allocator does it all.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        PEAK.fetch_max(USED.fetch_add(layout.size(), Relaxed) + layout.size(), Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        USED.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn a_transfer_costs_little_memory() {
    // The other tests use memory too, so this one runs in a process of its own.
    if std::env::var_os("MLC_TEST_ALONE").is_none() {
        let mut alone = Command::new(std::env::current_exe().unwrap());
        let run = alone.args(["--exact", "a_transfer_costs_little_memory"]).env("MLC_TEST_ALONE", "1").output().unwrap();
        return assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stdout));
    }
    const MIB: usize = 1 << 20;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    rt.block_on(async {
        let (_a, a) = repo();
        let mut noise = vec![0; 64 * MIB];
        blake3::Hasher::new().finalize_xof().fill(&mut noise);
        let (id, rec) = record(ObjectKind::Blob, &noise);
        let pack = Bytes::from([b"MLCPACK1", &1u64.to_le_bytes()[..], &rec].concat());
        let pieces = |upto: usize| stream::iter((0..upto).step_by(MIB).map({
            let pack = pack.clone();
            move |at| Ok(pack.slice(at..pack.len().min(at + MIB)))
        }));
        let start = USED.load(Relaxed);
        let most = || (PEAK.swap(USED.load(Relaxed), Relaxed) - start) / MIB;

        most();
        a.receive_pack(pieces(pack.len())).await.unwrap();
        assert!(most() < 2, "one file of 64 MiB");
        let (_, mut file) = a.store().open_blob(&id).unwrap();
        std::io::copy(&mut file, &mut std::io::sink()).unwrap();
        assert!(most() < 2, "reading it");

        // Ten directories of 14 MiB, one in the other, instead of ten others. They
        // are in two places, so the lengths of their paths are looked at, too.
        let file = a.store().put(ObjectKind::Blob, b"x").unwrap();
        let ten = |n: usize| nested(&a, 10, long_names(48_000, file), put_tree(&a, vec![entry(&n.to_string(), EntryKind::File, file)]));
        let top = |dir| put_tree(&a, vec![entry("a", EntryKind::Dir, dir), entry("bb", EntryKind::Dir, dir)]);
        let before = put_changeset(&a, top(ten(1)), &[], 1);
        let after = put_changeset(&a, top(ten(2)), &[before], 2);
        a.push(&[update("main", NONE, before)]).unwrap();
        most();
        a.push(&[update("main", before, after)]).unwrap();
        assert!(most() < 100, "only the one that is looked into");

        let silent = Arc::new(Semaphore::new(0));
        for _ in 0..50 {
            let (a, silent) = (a.clone(), silent.clone());
            let silence = stream::once(async move {
                silent.add_permits(1);
                future::pending().await
            });
            let chunks = pieces(2 * MIB).chain(silence);
            tokio::spawn(async move { a.receive_pack(Box::pin(chunks)).await });
        }
        let _all = silent.acquire_many(50).await.unwrap();
        assert!(most() < 10, "50 that sent 2 MiB each and fell silent");
    });
}

#[tokio::test]
async fn a_branch_never_moves_to_history_with_holes_or_lies() {
    let (_a, a) = repo();
    let start = commit(&a, "main", &[("f", "1")]);
    let (blob, blob_rec) = record(ObjectKind::Blob, b"content");
    let (gone, _) = record(ObjectKind::Blob, b"never sent");
    let (top, top_rec) = tree(vec![entry("f", EntryKind::File, blob)]);
    let (holed, holed_rec) = tree(vec![entry("f", EntryKind::File, blob), entry("g", EntryKind::File, gone)]);
    let (mislabeled, mislabeled_rec) = tree(vec![entry("d", EntryKind::File, top)]);
    let (upside, upside_rec) = tree(vec![entry("d", EntryKind::Dir, blob)]);
    receive(&a, &[blob_rec, top_rec, holed_rec, mislabeled_rec, upside_rec]).await.unwrap();

    // 600 levels are too many, half of them are fine. In two places of three those
    // are at the top, so when it is about the last one, they are known already.
    let half = nested(&a, 300, vec![], top);
    let deep = nested(&a, 300, vec![], half);
    let three = put_tree(&a, [("x", deep), ("y", half), ("z", half)].map(|(name, dir)| entry(name, EntryKind::Dir, dir)).into());
    let cases = [
        ("missing file", changeset(holed, vec![start], 2)),
        ("missing tree", changeset(gone, vec![start], 2)),
        ("tree called a file", changeset(mislabeled, vec![start], 2)),
        ("file called a tree", changeset(upside, vec![start], 2)),
        ("unknown parent", changeset(top, vec![ChangesetId([5; 32])], 2)),
        ("generation too low", changeset(top, vec![start], 1)),
        ("generation too high", changeset(top, vec![start], 9)),
        ("root with a wrong generation", changeset(top, vec![], 2)),
        ("path too long", changeset(deep, vec![start], 2)),
        ("path too long in one place of three", changeset(three, vec![start], 2)),
    ];
    for (what, (id, rec)) in cases {
        receive(&a, &[rec]).await.unwrap();
        for force in [false, true] {
            let r = a.push(&[RefUpdate { force, ..update("main", start, id) }, update("new", NONE, start)]);
            assert!(matches!(r, Err(VcsError::Incomplete(_) | VcsError::Invalid(_))), "{what}: {r:?}");
        }
        let r = a.merge_clean(&id, "main", start, Author::Human, "merge it");
        assert!(matches!(r, Err(VcsError::Incomplete(_) | VcsError::Invalid(_))), "{what}: {r:?}");
        assert_eq!((a.head("main").unwrap(), a.has_branch("new")), (start, false), "{what}");
    }
    assert!(matches!(a.push(&[update("main", start, ChangesetId([6; 32]))]), Err(VcsError::Incomplete(_))));
    let (good, rec) = changeset(top, vec![start], 2);
    receive(&a, &[rec]).await.unwrap();
    a.push(&[update("main", start, good)]).unwrap();
}

/// A version says which content it is and where that comes from. Merges rely on it.
#[tokio::test]
async fn a_version_has_to_fit_its_file() {
    let (_a, a) = repo();
    let start = commit(&a, "main", &[("f", "1")]);
    let [(one, r1), (two, r2)] = [b"one", b"two"].map(|text| record(ObjectKind::Blob, text));
    let first = FileVersion { fingerprint: one, parents: vec![], change: ObjectId([1; 32]), generation: 1 };
    let second = FileVersion { fingerprint: two, parents: vec![first.id()], change: ObjectId([2; 32]), generation: 2 };
    let versions = [&first, &second].map(|v| record(ObjectKind::FileVersion, &v.encode()).1);
    receive(&a, &[vec![r1, r2], versions.to_vec()].concat()).await.unwrap();
    let push = async |hash, version| {
        let (top, r) = tree(vec![TreeEntry { version: Some(version), ..entry("f", EntryKind::File, hash) }]);
        let (id, c) = changeset(top, vec![start], 2);
        receive(&a, &[r, c]).await.unwrap();
        a.push(&[update("main", start, id)]).map(|_| id)
    };
    assert!(matches!(push(one, second.id()).await, Err(VcsError::Invalid(_))), "the version of other content");
    assert!(matches!(push(one, ObjectId([7; 32])).await, Err(VcsError::Incomplete(_))), "nobody has sent it");
    assert!(matches!(push(one, two).await, Err(VcsError::Invalid(_) | VcsError::Incomplete(_))), "that is a file");
    assert_eq!(a.head("main").unwrap(), start);
    let head = push(two, second.id()).await.unwrap();
    assert_eq!(a.file_version_at(&head, "f").unwrap(), Some(second.id()));
}

/// A few kilobytes that describe a billion files must not keep anybody busy.
#[tokio::test]
async fn directories_nested_in_copies_of_themselves_do_not_blow_up() {
    let (tmp, a) = repo();
    let mut heads = Vec::new();
    for side in ["base", "ours", "theirs"] {
        let (blob, rec) = record(ObjectKind::Blob, side.as_bytes());
        receive(&a, &[rec]).await.unwrap();
        let mut dir = tree(vec![entry("f", EntryKind::File, blob)]);
        for _ in 0..30 {
            receive(&a, &[dir.1]).await.unwrap();
            dir = tree(vec![entry("a", EntryKind::Dir, dir.0), entry("b", EntryKind::Dir, dir.0)]);
        }
        receive(&a, &[dir.1]).await.unwrap();
        let parents = heads.first().copied().into_iter().collect::<Vec<_>>();
        let (id, rec) = changeset(dir.0, parents.clone(), parents.len() as u64 + 1);
        receive(&a, &[rec]).await.unwrap();
        a.push(&[update(side, NONE, id)]).unwrap();
        heads.push(id);
    }
    too_large("diff", || a.diff(&heads[1]));
    too_large("compare", || a.compare(&heads[1], &heads[2]));
    too_large("merge", || a.merge("ours", "theirs"));
    // New on one side only: nothing to merge, but its files are counted.
    a.create_branch("plain", "base", None).unwrap();
    commit(&a, "plain", &[("x", "1")]);
    too_large("merge into something else", || a.merge("ours", "plain"));
    let opened = a.workspace("ours", tmp.path().join("work")).await.map(drop);
    assert!(matches!(opened, Err(VcsError::TooLarge(_))), "{opened:?}");
}

/// What takes a second at most when it is optimized, and a few in a test. Without
/// a limit it would be minutes, or never end.
fn soon<T>(what: &str, work: impl FnOnce() -> T) -> T {
    // The time that this thread works. How long that takes depends on what else is running.
    let worked = || {
        let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `t` is valid for a write.
        assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) }, 0);
        Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
    };
    let before = worked();
    let done = work();
    let took = worked() - before;
    eprintln!("{what}: {took:?}");
    assert!(took.as_secs() < 10, "{what} took {took:?}");
    done
}

fn too_large<T>(what: &str, work: impl FnOnce() -> Result<T>) {
    let refused = soon(what, work).err();
    assert!(matches!(refused, Some(VcsError::TooLarge(_))), "{what}: {refused:?}");
}

fn put_tree(repo: &Repo, entries: Vec<TreeEntry>) -> ObjectId {
    repo.store().put(ObjectKind::Tree, &Tree { entries }.encode()).unwrap()
}

/// A changeset that is stored, but on no branch.
fn put_changeset(repo: &Repo, tree: ObjectId, parents: &[ChangesetId], generation: u64) -> ChangesetId {
    let (_, rec) = changeset(tree, parents.to_vec(), generation);
    repo.store().put(ObjectKind::Changeset, &rec[37..]).unwrap().into()
}

/// `n` files with the longest names there are: 300 bytes for each.
fn long_names(n: usize, file: ObjectId) -> Vec<TreeEntry> {
    (0..n).map(|n| entry(&format!("{n:0255}"), EntryKind::File, file)).collect()
}

/// 300,000 files take 200 KB to send, and a few bytes for every place they are in.
#[tokio::test]
async fn a_huge_directory_is_not_read_again_and_again() {
    let ((_a, a), (_b, b)) = (repo(), repo());
    let file = a.store().put(ObjectKind::Blob, b"x").unwrap();
    let huge = put_tree(&a, (0..300_000).map(|n| entry(&format!("{n:06}"), EntryKind::File, file)).collect());
    let mut places: Vec<TreeEntry> = (0..100).map(|n| entry(&format!("{n:02}"), EntryKind::Dir, huge)).collect();
    let before = put_changeset(&a, put_tree(&a, places.clone()), &[], 1);
    a.push(&[update("main", NONE, before)]).unwrap();
    for (n, place) in places.iter_mut().enumerate() {
        place.hash = put_tree(&a, vec![entry(&n.to_string(), EntryKind::File, file)]);
    }
    let after = put_changeset(&a, put_tree(&a, places), &[before], 2);
    soon("replacing a huge directory in 100 places", || a.push(&[update("main", before, after)])).unwrap();
    // What was accepted is never refused to those who clone it.
    transfer(&a, &b, after, &[]).await;
    soon("checking all of it", || b.push(&[update("main", NONE, after)])).unwrap();
    assert_eq!(b.flat_tree(&after).unwrap().len(), 100);
}

/// `levels` directories, one in the other, each with `files` next to the next one.
fn nested(repo: &Repo, levels: usize, mut files: Vec<TreeEntry>, bottom: ObjectId) -> ObjectId {
    files.push(entry("d", EntryKind::Dir, bottom));
    let mut dir = Tree { entries: files }.encode();
    (0..levels).fold(bottom, |below, _| {
        // The last entry ends with the id of its directory and `exec`.
        let at = dir.len() - 33;
        dir[at..at + 32].copy_from_slice(&below.0);
        repo.store().put(ObjectKind::Tree, &dir).unwrap()
    })
}

/// Directories may be as deep as a path is long, and one that nobody has looked
/// into yet could be deeper.
#[test]
fn a_directory_that_goes_down_for_ever_is_refused() {
    let (_a, a) = repo();
    let bottom = put_tree(&a, vec![entry("f", EntryKind::File, a.store().put(ObjectKind::Blob, b"x").unwrap())]);
    let deep = nested(&a, 20_000, vec![], bottom);
    let twice = put_changeset(&a, put_tree(&a, vec![entry("a", EntryKind::Dir, deep), entry("b", EntryKind::Dir, deep)]), &[], 1);
    let refused = soon("20,000 directories, one in the other", || a.push(&[update("main", NONE, twice)]));
    assert!(matches!(refused, Err(VcsError::Invalid(_))), "{refused:?}");
}

#[test]
fn lists_paths_and_merges_have_a_budget() {
    let (_a, a) = repo();
    let [file, ours, theirs] = [&b"x"[..], b"ours", b"theirs"].map(|text| a.store().put(ObjectKind::Blob, text).unwrap());
    let huge = put_tree(&a, long_names(48_000, file));
    let places = |n: usize, dir| put_tree(&a, (0..n).map(|n| entry(&format!("{n:02}"), EntryKind::Dir, dir)).collect());

    // Every path that is listed counts: a few places are fine, but not far down.
    let far_down = (0..3).fold(places(10, huge), |dir, _| put_tree(&a, vec![entry(&"n".repeat(230), EntryKind::Dir, dir)]));
    let [near, far] = [places(10, huge), far_down].map(|top| put_changeset(&a, top, &[], 1));
    assert_eq!(a.flat_tree(&near).unwrap().len(), 480_000);
    too_large("a list of long paths", || a.flat_tree(&far));
    commit(&a, "main", &[("f", "1")]);
    too_large("counting long paths", || a.merge_changeset(&far, "main", Author::Human, "merge"));

    let bottom = put_tree(&a, vec![entry("f", EntryKind::File, file)]);
    let deep = put_changeset(&a, nested(&a, 40, long_names(48_000, file), bottom), &[], 1);
    too_large("a file below forty huge directories", || a.read_file(&deep, &format!("{}f", "d/".repeat(40))));
    // Each takes 100 bytes, but reading one is work, too.
    let tiny = put_changeset(&a, (0..18).fold(bottom, |dir, _| places(2, dir)), &[], 1);
    too_large("500,000 tiny directories", || a.flat_tree(&tiny));

    // Each side changed one file in each place.
    let changed = |to| put_tree(&a, long_names(48_000, file).into_iter().chain([entry("changed", EntryKind::File, to)]).collect());
    let sides = [file, ours, theirs].map(changed);
    let base = put_changeset(&a, places(14, sides[0]), &[], 1);
    let [ours, theirs] = [1, 2].map(|side| put_changeset(&a, places(14, sides[side]), &[base], 2));
    a.create_branch("ours", &ours.to_hex(), None).unwrap();
    too_large("merging huge directories", || a.merge_changeset(&theirs, "ours", Author::Human, "merge"));
}

/// Two people edit a directory of 36 MB. If that used up the budget for what new
/// directories replace, what is there already would be sent once more.
#[test]
fn edits_never_use_up_the_budget() {
    let (_a, a) = repo();
    let [old, ours, theirs] = [&b"old"[..], b"ours", b"theirs"].map(|text| a.store().put(ObjectKind::Blob, text).unwrap());
    let dir = |first, last| {
        let mut files = long_names(120_000, old);
        (files[0].hash, files[119_999].hash) = (first, last);
        put_tree(&a, files)
    };
    let start = put_changeset(&a, dir(old, old), &[], 1);
    let sides = [dir(ours, old), dir(old, theirs)].map(|dir| put_changeset(&a, dir, &[start], 2));
    let merge = put_changeset(&a, dir(ours, theirs), &sides, 3);
    let sent = |have: &[ChangesetId]| a.objects(&a.range(&[merge], have).unwrap()).unwrap().len();
    // A changeset, a directory and a file for each side. The merge brings no file.
    assert_eq!((sent(&[start]), sent(&sides)), (3 + 3 + 2, 2));
}

#[test]
fn a_push_moves_twenty_branches_at_most() {
    let (_a, a) = repo();
    let head = commit(&a, "main", &[("f", "1")]);
    let updates: Vec<_> = (0..21).map(|n| update(&format!("b{n}"), NONE, head)).collect();
    too_large("21 branches", || a.push(&updates));
    assert_eq!(a.push(&updates[1..]).unwrap().len(), 20);
    assert_eq!(a.branches().len(), 21);
}

/// 50,000 files in 3,000 directories.
fn commit_big_project(repo: &Repo) -> ChangesetId {
    let path = |n: usize| format!("src/package{}/module{}/file{n}.rs", n % 100, n % 3_000 / 100);
    let files: Vec<_> = (0..50_000).map(|n| (path(n), Some(format!("// {n}\n").into_bytes()))).collect();
    repo.create_empty_branch("main", None).unwrap();
    repo.commit_files("main", &files, Author::Human, "everything").unwrap().id
}

#[tokio::test]
async fn a_project_of_50_000_files_is_pushed_and_cloned() {
    let ((_a, a), (_hub, hub), (_clone, clone)) = (repo(), repo(), repo());
    let head = commit_big_project(&a);
    for (from, to) in [(&a, &hub), (&hub, &clone)] {
        transfer(from, to, head, &[]).await;
        to.push(&[update("main", NONE, head)]).unwrap();
    }
    assert_eq!(clone.list_files(&head).unwrap().len(), 50_000);

    // A renamed package brings the file that was edited and the changeset. Of the others
    // just the new versions, which say where they come from, and with them the
    // directories: 30 modules and the three above them.
    let mv = |at: ChangesetId, from: &str, to: &str| {
        let files = a.list_files(&at).unwrap().into_iter().filter(|f| f.starts_with(from));
        files.flat_map(|f| [(f.replacen(from, to, 1), Some(a.read_file(&at, &f).unwrap())), (f, None)]).collect::<Vec<_>>()
    };
    let mut package = mv(head, "src/package0/", "src/zero/");
    package[0].1 = Some(b"edited".to_vec());
    let renamed = a.commit_files("main", &package, Author::Human, "rename").unwrap().id;
    assert_eq!((package.len(), transfer(&a, &hub, renamed, &[head]).await), (2 * 500, 1 + 1 + 500 + 33));
    // What has moved is found wherever it was: here the version of the file, the three
    // directories above its old place, the top one and the changeset.
    let last = a.commit_files("main", &mv(renamed, "src/zero/module9/file9900.rs", "x"), Author::Human, "move").unwrap().id;
    assert_eq!(transfer(&a, &hub, last, &[renamed]).await, 6);
}

#[tokio::test]
async fn a_project_of_50_000_files_has_a_working_copy() {
    let (tmp, a) = repo();
    commit_big_project(&a);
    let work = tmp.path().join("work");
    a.workspace("main", &work).await.unwrap();
    assert_eq!(fs::read(work.join("src/package99/module19/file49999.rs")).unwrap(), b"// 49999\n");
}

/// Where `A` and `a` are the same name (a Mac), a symlink `A` next to a directory
/// `a/` could lead a working copy anywhere.
#[tokio::test]
async fn a_working_copy_stays_inside_its_directory() {
    let (tmp, a) = repo();
    let outside = tmp.path().canonicalize().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("key"), "s3cret").unwrap();
    let (target, r1) = record(ObjectKind::Blob, outside.to_str().unwrap().as_bytes());
    let (evil, r2) = record(ObjectKind::Blob, b"evil");
    let (dir, r3) = tree(vec![entry("key", EntryKind::File, evil), entry("link", EntryKind::Symlink, evil), entry("new", EntryKind::File, evil)]);
    let (link_only, r4) = tree(vec![entry("A", EntryKind::Symlink, target)]);
    let (both, r5) = tree(vec![entry("A", EntryKind::Symlink, target), entry("a", EntryKind::Dir, dir)]);
    let (one, c1) = changeset(link_only, vec![], 1);
    let (two, c2) = changeset(both, vec![one], 2);
    let (three, c3) = changeset(link_only, vec![two], 3);
    receive(&a, &[r1, r2, r3, r4, r5, c1, c2, c3]).await.unwrap();
    let untouched = || {
        let names: Vec<_> = fs::read_dir(&outside).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["key"]);
        assert_eq!(fs::read(outside.join("key")).unwrap(), b"s3cret");
    };

    a.push(&[update("evil", NONE, one), update("next", NONE, two), update("last", NONE, three)]).unwrap();
    a.workspace("next", tmp.path().join("fresh")).await.unwrap();
    untouched();
    // The same step by step.
    let ws = a.workspace("evil", tmp.path().join("work")).await.unwrap();
    for branch in ["next", "last"] {
        ws.sync_from(branch, Author::Human).await.unwrap();
        untouched();
        assert!(!format!("{:?}", ws.diff().await.unwrap()).contains("s3cret"));
        if ws.commit(Author::Human, "whatever the disk made of it").await.unwrap().is_some() {
            let files = a.list_files(&a.head("evil").unwrap()).unwrap();
            for f in files {
                assert_ne!(a.read_file(&a.head("evil").unwrap(), &f).unwrap(), b"s3cret", "{f}");
            }
        }
    }
}
