//! What arrives from outside is refused, or harmless for everything that reads it later.

use bytes::Bytes;
use futures::stream;
use mlc_protocol::{Author, ChangesetId};
use mlc_vcs::EntryKind::{Dir, File, Symlink};
use mlc_vcs::{Changeset, EntryKind, ObjectId, ObjectKind, RefUpdate, Repo, RepoOptions, Result, Tree, TreeEntry, VcsError};
use std::{fmt::Debug, fs, path::Path};

fn open(dir: &Path) -> Repo { Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap() }

/// An object as it travels, packed as `flags` and `payload` say.
fn packed(kind: ObjectKind, body: &[u8], flags: u8, payload: &[u8]) -> (ObjectId, Vec<u8>) {
    let (id, len) = (ObjectId::compute(kind, body), payload.len() as u32);
    (id, [&id.0[..], &len.to_le_bytes(), &[(kind as u8) << 4 | flags], payload].concat())
}
fn record(kind: ObjectKind, body: &[u8]) -> (ObjectId, Vec<u8>) { packed(kind, body, 0, body) }
fn dir(entries: &[(&str, EntryKind, ObjectId)]) -> (ObjectId, Vec<u8>) {
    let entry = |&(name, kind, hash): &(&str, _, _)| TreeEntry { name: name.into(), kind, hash, exec: false, version: None };
    record(ObjectKind::Tree, &Tree { entries: entries.iter().map(entry).collect() }.encode())
}
fn pack(records: &[Vec<u8>]) -> Vec<u8> { [b"MLCPACK1", &(records.len() as u64).to_le_bytes()[..], &records.concat()].concat() }

fn push(repo: &Repo, branch: &str, new: ChangesetId) -> Result<()> {
    repo.push(&[RefUpdate { branch: branch.into(), old: ChangesetId::NULL, new, force: true }]).map(|_| ())
}
fn commit(repo: &Repo, branch: &str, files: &[(&str, &str)]) {
    let files: Vec<_> = files.iter().map(|(p, c)| (p.to_string(), Some(c.as_bytes().to_vec()))).collect();
    repo.commit_files(branch, &files, Author::Human, "edit").unwrap();
}

/// The upload is refused; it is stored, but no branch moves there; or all is well.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer { Refused, Unused, Fine }
use Answer::*;

/// Upload `pack`, push `head` from it, then do with every branch what branches are for.
async fn upload(pack: Vec<u8>, head: ObjectId) -> (Answer, String) {
    let tmp = tempfile::tempdir().unwrap();
    let path = |name: &str| tmp.path().join(name);
    let (repo, sent) = (open(&path("vcs")), open(&path("sent")));
    repo.create_empty_branch("start", None).unwrap();
    commit(&repo, "start", &[("f", "start"), ("docs/y", "start")]);
    let received = repo.receive_pack(stream::iter([Ok(Bytes::from(pack))])).await.map(|_| ());
    // What came before a bad byte is stored, so try to use it even then.
    let pushed = push(&repo, "new", head.into());
    let answer = if received.is_err() { Refused } else if pushed.is_err() { Unused } else { Fine };
    assert_eq!(repo.has_branch("new"), pushed.is_ok());
    let errors: Vec<_> = [received, pushed].into_iter().filter_map(Result::err).collect();
    assert!(errors.iter().all(|e| matches!(e, VcsError::Invalid(_) | VcsError::TooLarge(_) | VcsError::Incomplete(_))), "{errors:?}");

    fs::create_dir(path("outside")).unwrap();
    repo.create_branch("merged", "start", None).unwrap();
    for b in repo.branches() {
        repo.compare(&repo.head("merged").unwrap(), &b.head).unwrap();
        repo.merge(&b.name, "merged").unwrap();
    }
    for b in repo.branches() {
        let to = path("checkouts").join(&b.name);
        repo.workspace(&b.name, &to).await.unwrap().close().await.unwrap();
        for file in repo.list_files(&b.head).unwrap() {
            repo.read_file(&b.head, &file).unwrap();
            repo.list_dir(&b.head, file.rsplit_once('/').map_or("", |(parent, _)| parent)).unwrap();
            assert!(fs::symlink_metadata(to.join(&file)).is_ok(), "{file:?} is not on disk");
        }
        repo.log(&b.name, 0).unwrap().iter().for_each(|c| drop(repo.diff(&c.id).unwrap()));
    }
    let head = repo.head("merged").unwrap();
    let objects = repo.objects(&repo.range(&[head], &[]).unwrap()).unwrap();
    sent.receive_pack(Box::pin(repo.send_pack(objects))).await.unwrap();
    push(&sent, "main", head).unwrap();
    assert_eq!(sent.flat_tree(&head).unwrap(), repo.flat_tree(&head).unwrap());
    let count = |dir: &str| fs::read_dir(path(dir)).unwrap().count();
    assert_eq!((count(""), count("checkouts"), count("outside")), (4, repo.branches().len(), 0));
    (answer, format!("{errors:?}"))
}

#[tokio::test]
async fn every_field_is_checked() {
    let ((x, blob), (y, other)) = (record(ObjectKind::Blob, b"x"), record(ObjectKind::Blob, b"y"));
    let mut cases: Vec<(String, Vec<Vec<u8>>, Changeset, Answer)> = Vec::new();
    let (author, branch, message) = ("human".to_string(), "main".to_string(), "m".to_string());
    let plain = Changeset { parents: vec![], tree: x, author, branch, message, time_ms: 1, generation: 1, files_changed: 1, conflicts: vec![] };
    let root = |tree| Changeset { tree, ..plain.clone() };
    let mut files = |what: &dyn Debug, more: &[Vec<u8>], entries: &[(&str, EntryKind, ObjectId)], answer| {
        let (top, rec) = dir(entries);
        cases.push((format!("files: {what:?}"), [more, &[blob.clone(), other.clone(), rec]].concat(), root(top), answer));
    };
    let long = "n".repeat(255);
    let good = ["dot.", "space ", "a\nb", "\u{1b}[31m", "Icon\r", "C:", "-rf", "%2e%2e", "...", ".gitignore", "git~2", &long];
    let bad = [".git.", ".git ", ".git . .", "git~1", "GIT~1.", ".git::$INDEX_ALLOCATION", ".Git:x", "\u{200d}.Git\u{feff}"];
    for (name, answer) in good.map(|n| (n, Fine)).into_iter().chain(bad.map(|n| (n, Refused))) {
        files(&name, &[], &[(name, File, x)], answer);
    }
    files(&"differ in case", &[], &[("A", File, x), ("a", File, y)], Fine);
    files(&"differ in how an accent is composed", &[], &[("e\u{301}", File, x), ("é", Symlink, y)], Fine);
    files(&"a file as a directory, too", &[], &[("a", File, x), ("b", Dir, x)], Unused);
    let (sub, rec) = dir(&[("f", File, x)]);
    files(&"a directory as a file, too", &[rec], &[("a", Dir, sub), ("b", File, sub)], Unused);
    for (target, answer) in [("", Unused), ("a\0b", Unused), (&*"t".repeat(1024), Unused), (&"t".repeat(1023), Fine), ("../../outside", Fine)] {
        let (to, rec) = record(ObjectKind::Blob, target.as_bytes());
        files(&("symlink", target), &[rec], &[("a", File, to), ("l", Symlink, to)], answer);
    }
    let (one, r1) = dir(&[(&long, File, x)]);
    let (two, r2) = dir(&[(&long, Dir, one)]);
    let (three, r3) = dir(&[(&long, Dir, two)]);
    let (lower, r4) = dir(&[("bb", Dir, three)]);
    files(&"the same directory again, but too far down", &[r1, r2, r3, r4], &[("a", Dir, three), (&long, Dir, lower)], Unused);
    let text = b"to be packed ".repeat(300);
    let (len, zip) = (text.len() as u32, |body: &[u8]| zstd::bulk::compress(body, 3).unwrap());
    let sized = |len: u32, frames: &[&[u8]]| [&len.to_le_bytes()[..], &frames.concat()].concat();
    for (how, flags, payload, answer) in [
        ("as we do", 1, sized(len, &[&zip(&text)]), Fine),
        ("not at all", 0, text.clone(), Fine),
        ("in two frames", 1, sized(len, &[&zip(&text[..999]), &zip(&text[999..])]), Refused),
        ("behind junk that zstd skips", 1, sized(len, &[b"\x50\x2a\x4d\x18\x04\0\0\0junk", &zip(&text)]), Refused),
        ("with bytes behind it", 1, sized(len, &[&zip(&text), b"more"]), Refused),
        ("as less than it is", 1, sized(len - 1, &[&zip(&text)]), Refused),
        ("as more than it is", 1, sized(len + 1, &[&zip(&text)]), Refused),
        ("with no size", 1, vec![0; 3], Refused),
        ("with unknown flags", 2, text.clone(), Refused),
        ("as another kind", 0x30, text.clone(), Refused),
    ] {
        let (id, rec) = packed(ObjectKind::Blob, &text, flags, &payload);
        files(&("packed", how), &[rec], &[("f", File, id)], answer);
    }
    let ((id, rec), (_, again)) = (record(ObjectKind::Blob, &text), packed(ObjectKind::Blob, &text, 0x32, &text));
    files(&"what is here already, as another kind", &[rec, again], &[("f", File, id)], Fine);
    let (id, rec) = packed(ObjectKind::Blob, b"z", 1, &sized(1, &[&zip(b"z")]));
    files(&"packed bigger than it is", &[rec], &[("f", File, id)], Refused);
    let (top, rec) = dir(&[("f", File, x)]);
    let (lie, lying) = record(ObjectKind::Changeset, &Changeset { generation: u64::MAX, ..root(top) }.encode());
    let (first, before) = record(ObjectKind::Changeset, &Changeset { message: "first".into(), ..root(top) }.encode());
    let records = [blob, rec, lying, before];
    let mut field = |what: &dyn Debug, cs, answer| cases.push((format!("changeset: {what:?}"), records.to_vec(), cs, answer));
    for (parents, generation, answer) in [(&[][..], 0, Unused), (&[lie], 0, Unused), (&[x], 2, Unused), (&[first], 3, Unused), (&[first, first], 2, Fine)] {
        field(&(parents, generation), Changeset { parents: parents.iter().map(|p| (*p).into()).collect(), generation, ..root(top) }, answer);
    }
    let agents = [("agent:01ARZ3NDEKTSV4RRFFQ69G5FAV", Fine), ("agent:ag_01ARZ3NDEKTSV4RRFFQ69G5FAV", Refused), ("agent:", Refused)];
    for (author, answer) in [("system", Fine), ("", Refused), ("me", Refused), ("human\n", Refused)].into_iter().chain(agents) {
        field(&("author", author), Changeset { author: author.into(), ..root(top) }, answer);
    }
    for branch in ["", "a b", "../x", "\u{1b}[31m", &"b".repeat(201)] {
        field(&("made on", branch), Changeset { branch: branch.into(), ..root(top) }, Refused);
    }
    for (paths, answer) in [(["", ""], Refused), (["b", "a"], Refused), (["../nowhere", "f"], Fine)] {
        field(&("conflicts", paths), Changeset { conflicts: paths.map(Into::into).into(), ..root(top) }, answer);
    }
    for (n, answer) in [(20_000, Fine), (20_001, Refused)] {
        field(&("conflicts", n), Changeset { conflicts: (0..n).map(|n| format!("{n:05}")).collect(), ..root(top) }, answer);
    }
    field(&"wrong number of files", Changeset { files_changed: u32::MAX, ..root(top) }, Fine);
    field(&"long message", Changeset { message: "\u{1b}[2J\0\n".repeat(20_000), ..root(top) }, Fine);
    for (size, answer) in [((1 << 20) - 1000, Fine), (1 << 20, Refused)] {
        field(&("message of", size), Changeset { message: "m".repeat(size), ..root(top) }, answer);
    }
    for (what, mut records, cs, answer) in cases {
        let (id, rec) = record(ObjectKind::Changeset, &cs.encode());
        records.push(rec);
        let (got, errors) = upload(pack(&records), id).await;
        assert_eq!(got, answer, "{what}: {errors}");
    }
    assert_eq!(upload([pack(&[]), vec![0]].concat(), x).await.0, Refused, "more after the end");
}

/// A copy of directory `id` with one thing changed in it or below, as records in `out`.
fn change(repo: &Repo, id: ObjectId, ids: &[ObjectId], random: &mut dyn FnMut(usize) -> usize, out: &mut Vec<Vec<u8>>) -> ObjectId {
    let mut tree = Tree::decode(&repo.store().get(&id).unwrap().1).unwrap();
    let n = random(tree.entries.len());
    let e = &mut tree.entries[n];
    match random(8) {
        0 => e.name = ["new", "docs", "a\nb", "..", ".git ", "x/y", "", "é"][random(8)].into(),
        1 => e.kind = [File, Dir, Symlink][random(3)],
        2 => e.exec = !e.exec,
        3 => drop(tree.entries.remove(n)),
        _ if e.kind == Dir => e.hash = change(repo, e.hash, ids, random, out),
        _ => e.hash = ids[random(ids.len())],
    }
    tree.entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut body = tree.encode();
    let at = random(body.len() * 8); // one in eight gets a wrong bit
    body.get_mut(at).into_iter().for_each(|b| *b ^= 1 << random(8));
    let (id, rec) = record(ObjectKind::Tree, &body);
    out.push(rec);
    id
}

#[tokio::test]
async fn random_changes_are_refused_or_harmless() {
    let source = tempfile::tempdir().unwrap();
    let from = open(source.path());
    from.create_empty_branch("main", None).unwrap();
    commit(&from, "main", &[("a", "../outside"), ("docs/deep/er/x", "x\n"), ("docs/y", "y\n"), ("src/z", "")]);
    from.create_branch("topic", "main", None).unwrap();
    commit(&from, "topic", &[("docs/y", "topic\n"), ("link/in", "in")]);
    commit(&from, "main", &[("src/z", "main\n")]);
    let head = from.load_changeset(&from.merge("topic", "main").unwrap().head).unwrap();
    let ids = from.objects(&from.range(&[head.id()], &[]).unwrap()).unwrap();
    let raw = |id| from.store().get(id).map(|(kind, body)| record(kind, &body).1).unwrap();
    let records: Vec<_> = ids.iter().map(raw).collect();
    let mut state = 7u64;
    let mut random = |below: usize| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (state >> 33) as usize % below
    };
    let (mut accepted, rounds) = (0, 300);
    for _ in 0..rounds {
        let (mut out, mut cs) = (records.clone(), Changeset::clone(&head));
        cs.tree = change(&from, cs.tree, &ids, &mut random, &mut out);
        match random(20) {
            0 => cs.generation = [0, 1, cs.generation + 1, u64::MAX][random(4)],
            1 => cs.parents[random(2)] = ids[random(ids.len())].into(),
            2 => cs.parents.truncate(random(2)),
            3 => cs.author = ["system", "", "agent:", "\u{1b}"][random(4)].into(),
            4 => cs.branch = ["topic", "", "a b", "é"][random(4)].into(),
            _ => cs.files_changed = random(9) as u32,
        }
        let (id, rec) = record(ObjectKind::Changeset, &cs.encode());
        out.push(rec);
        let mut pack = pack(&out);
        let at = random(pack.len() * 8);
        pack.get_mut(at).into_iter().for_each(|b| *b ^= 1 << random(8));
        accepted += usize::from(upload(pack, id).await.0 == Fine);
    }
    assert!((rounds / 5..rounds * 4 / 5).contains(&accepted), "{accepted} of {rounds} accepted: only one side is tested");
}
