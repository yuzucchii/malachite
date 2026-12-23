//! A folder comes back as it was, whatever happens in between.

use mlc_buildstore::kinds::Kind;
use mlc_buildstore::{Error, Job, Presets, Step, Store};
use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

fn job(folder: &Path) -> Job<'_> { Job { folder, owner: "agent", project: "project", language: "rust", level: 3, leave_out: &[], again: true, threads: 4, used_ms: 1 } }

fn put_away(store: &Store, folder: &Path) {
    let p = store.pack(&job(folder), &|_| true).unwrap();
    store.swap(&p, &|_| true).unwrap();
    assert!(!folder.exists());
}

fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (x >> 33) as u8
        })
        .collect()
}

fn write(p: &Path, data: impl AsRef<[u8]>) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, data).unwrap();
}

fn xattr(p: &Path, args: &[&str]) -> String {
    let out = Command::new("/usr/bin/xattr").args(args).arg(p).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The lines `ls` shows of its access control list.
fn acl(p: &Path) -> String {
    let out = Command::new("/bin/ls").arg("-lde").arg(p).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().skip(1).filter(|l| l.starts_with(' ')).collect::<Vec<_>>().join("\n")
}

fn allow(p: &Path, rule: &str) { assert!(Command::new("/bin/chmod").args(["+a", rule]).arg(p).status().unwrap().success()); }

/// Everything `ls` and a build tool can see of a folder, but its inode numbers and when that was last changed (`ctime`,
/// which nobody can set).
fn look(root: &Path) -> BTreeMap<PathBuf, String> {
    fn add(root: &Path, p: &Path, first: &mut BTreeMap<u64, PathBuf>, out: &mut BTreeMap<PathBuf, String>) {
        let md = p.symlink_metadata().unwrap();
        let rel = p.strip_prefix(root).unwrap().to_path_buf();
        let what = if md.is_dir() {
            "folder".to_string()
        } else if md.is_symlink() {
            format!("link to {:?}", std::fs::read_link(p).unwrap())
        } else {
            let name = first.entry(md.ino()).or_insert(rel.clone()).clone();
            format!("file {} {} names, the first {name:?}, {}", md.len(), md.nlink(), blake3::hash(&std::fs::read(p).unwrap_or_default()))
        };
        // Linux has no way to set when a file was made.
        let born = md.created().ok().filter(|_| cfg!(target_os = "macos"));
        let acl = if cfg!(target_os = "macos") { acl(p) } else { String::new() };
        let attrs = if cfg!(target_os = "macos") { xattr(p, &["-s", "-l"]).lines().filter(|l| !l.contains("com.apple.provenance")).collect::<Vec<_>>().join("\n") } else { String::new() };
        // A link of its own has no permissions worth the name.
        let mode = if md.is_symlink() { 0 } else { md.mode() };
        out.insert(rel, format!("{what} {mode:o} {}.{:09} {born:?} {attrs} {acl}", md.mtime(), md.mtime_nsec()));
        if md.is_dir() {
            let mut all: Vec<_> = std::fs::read_dir(p).unwrap().map(|e| e.unwrap().path()).collect();
            all.sort();
            for e in all {
                add(root, &e, first, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    add(root, root, &mut BTreeMap::new(), &mut out);
    out
}

fn build(root: &Path) {
    write(&root.join("debug/deps/libbig.rlib"), noise(1, 20 << 20));
    write(&root.join("debug/deps/text.d"), "a: b c\n".repeat(5000));
    write(&root.join("debug/empty"), "");
    write(&root.join("debug/app"), noise(2, 300_000));
    std::fs::set_permissions(root.join("debug/app"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::hard_link(root.join("debug/app"), root.join("debug/deps/app-1234")).unwrap();
    symlink("app", root.join("debug/latest")).unwrap();
    symlink("/no/such/place", root.join("debug/dangling")).unwrap();
    std::fs::create_dir_all(root.join("debug/nothing in it")).unwrap();
    write(&root.join("ro/file"), "read only");
    write(&root.join("ro/ünïcode \n name"), "x");
    std::fs::set_permissions(root.join("ro/file"), std::fs::Permissions::from_mode(0o400)).unwrap();
    if cfg!(target_os = "macos") {
        xattr(&root.join("debug/app"), &["-w", "org.example.mark", "some value"]);
        xattr(&root.join("debug"), &["-w", "org.example.folder", "folder too"]);
    }
    if cfg!(target_os = "macos") {
        allow(&root.join("debug/app"), "everyone deny execute");
        allow(&root.join("debug/nothing in it"), "everyone allow list,search,file_inherit");
    }
    // Times nobody would get by writing now, one of them with nanoseconds.
    for (p, at) in [("debug/deps/text.d", 1_000_000_000u64), ("debug/app", 1_600_000_000), ("debug/deps", 1_500_000_000), ("ro", 1_400_000_000)] {
        let t = std::time::UNIX_EPOCH + std::time::Duration::new(at, 123_456_789);
        std::fs::File::open(root.join(p)).unwrap().set_modified(t).unwrap();
    }
    std::fs::set_permissions(root.join("ro"), std::fs::Permissions::from_mode(0o555)).unwrap();
}

struct Place {
    _dir: tempfile::TempDir,
    store: PathBuf,
    folder: PathBuf,
}

fn place() -> Place {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("project")).unwrap();
    Place { store: root.join("store"), folder: root.join("project/target"), _dir: dir }
}

#[test]
fn a_folder_comes_back_as_it_was() {
    let p = place();
    build(&p.folder);
    let project = || p.folder.parent().unwrap().metadata().map(|m| (m.mtime(), m.mtime_nsec())).unwrap();
    let (before, times) = (look(&p.folder), project());
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    assert_eq!(project(), times, "the project's folder does not show it");
    assert!(store.has(&p.folder).unwrap());
    // An empty folder in the place (the daemon makes the cargo target dir before each command) is nothing.
    std::fs::create_dir(&p.folder).unwrap();
    let back = store.unpack(&p.folder, 4).unwrap().unwrap();
    assert_eq!(back.files, 7, "{back:?}");
    let after = look(&p.folder);
    for (k, v) in &before {
        assert_eq!(after.get(k), Some(v), "{k:?}");
    }
    assert_eq!(after.len(), before.len());
    assert!(!store.has(&p.folder).unwrap());
    // Twice, and from a store that was opened again.
    let times = project();
    put_away(&store, &p.folder);
    drop(store);
    let store = Store::open(&p.store).unwrap();
    store.unpack(&p.folder, 1).unwrap().unwrap();
    assert_eq!(look(&p.folder), before);
    assert_eq!(project(), times);
    store.settle().unwrap();
    assert_eq!(store.totals().unwrap().distinct, 0);
    assert_eq!(std::fs::read_dir(p.store.join("pieces")).unwrap().count(), 0, "nothing is left when nothing is packed");
    assert_eq!(std::fs::read_dir(p.store.join("making")).unwrap().count(), 0);
}

#[test]
fn what_two_builds_have_in_common_is_kept_once_and_as_long_as_one_needs_it() {
    let p = place();
    let other = p.folder.with_file_name("other");
    for (f, own) in [(&p.folder, 7), (&other, 8)] {
        write(&f.join("deps/libshared.rlib"), noise(5, 8 << 20));
        write(&f.join("own"), noise(own, 1 << 20));
    }
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    let one = store.totals().unwrap();
    let prepared = store.pack(&job(&other), &|_| true).unwrap();
    assert!(prepared.added < 1_200_000, "only what is new: {}", prepared.added);
    store.swap(&prepared, &|_| true).unwrap();
    let both = store.totals().unwrap();
    assert_eq!((both.packs, both.len - one.len), (2, 9 << 20));
    assert!(both.distinct - one.distinct <= 1 << 20);

    // The first goes: what the second needs stays, and the rest makes room.
    assert!(store.drop_pack(&p.folder).unwrap());
    store.settle().unwrap();
    assert_eq!(store.totals().unwrap().distinct, 9 << 20);
    store.unpack(&other, 4).unwrap().unwrap();
    assert_eq!(std::fs::read(other.join("deps/libshared.rlib")).unwrap(), noise(5, 8 << 20));
    assert_eq!(std::fs::read(other.join("own")).unwrap(), noise(8, 1 << 20));
}

#[test]
fn space_between_pieces_is_won_back() {
    let p = place();
    let store = Store::open(&p.store).unwrap();
    // Two builds share a tenth of what the first consists of.
    let other = p.folder.with_file_name("other");
    write(&p.folder.join("big"), noise(1, 18 << 20));
    write(&p.folder.join("shared"), noise(2, 2 << 20));
    write(&other.join("shared"), noise(2, 2 << 20));
    put_away(&store, &p.folder);
    put_away(&store, &other);
    store.drop_pack(&p.folder).unwrap();
    store.settle().unwrap();
    let before = store.totals().unwrap().disk;
    assert!(store.tidy(&|_| true).unwrap() > 10 << 20);
    let after = store.totals().unwrap().disk;
    assert!(after + (10 << 20) < before, "{before} -> {after}");
    assert_eq!(store.tidy(&|_| true).unwrap(), 0, "nothing more to win");
    drop(store);
    let store = Store::open(&p.store).unwrap();
    store.unpack(&other, 4).unwrap().unwrap();
    assert_eq!(std::fs::read(other.join("shared")).unwrap(), noise(2, 2 << 20));
}

#[test]
fn a_limit_counts_what_is_left_and_not_what_was_just_deleted() {
    let p = place();
    let store = Store::open(&p.store).unwrap();
    let other = p.folder.with_file_name("other");
    write(&p.folder.join("big"), noise(1, 18 << 20));
    write(&p.folder.join("shared"), noise(2, 2 << 20));
    write(&other.join("shared"), noise(2, 2 << 20));
    put_away(&store, &p.folder);
    put_away(&store, &other);
    let limit = 12 << 20;
    assert!(store.over(limit, 0, &|_| true).unwrap());
    store.drop_pack(&p.folder).unwrap();
    // The other build must not go for space that nobody needs any more.
    assert!(!store.over(limit, 0, &|_| true).unwrap());
    assert!(store.has(&other).unwrap());
    assert!(store.over(limit, 11 << 20, &|_| true).unwrap(), "builds that are not packed count");
    store.drop_pack(&other).unwrap();
    assert!(!store.over(0, 0, &|_| true).unwrap(), "an index of nothing is no build");
}

#[test]
fn the_index_shrinks_when_its_packs_are_gone() {
    let p = place();
    let store = Store::open(&p.store).unwrap();
    for i in 0..12_000u64 {
        write(&p.folder.join(format!("{}/{i}", i % 50)), i.to_le_bytes());
    }
    put_away(&store, &p.folder);
    let full = store.totals().unwrap().disk;
    store.drop_pack(&p.folder).unwrap();
    store.tidy(&|_| true).unwrap();
    let empty = store.totals().unwrap().disk;
    assert!(empty < 200_000 && full > 5 * empty, "{full} -> {empty}");
}

#[test]
fn a_folder_that_changes_while_it_is_packed_stays() {
    let p = place();
    build(&p.folder);
    let store = Store::open(&p.store).unwrap();
    // The same length and the same time: only `ctime` tells.
    let changed = p.folder.join("debug/deps/text.d");
    let packed = store.pack(&job(&p.folder), &|s| {
        if s == Step::Compared {
            let md = changed.metadata().unwrap();
            std::fs::write(&changed, "b: a c\n".repeat(5000)).unwrap();
            std::fs::File::open(&changed).unwrap().set_modified(md.modified().unwrap()).unwrap();
        }
        true
    });
    let before = look(&p.folder);
    assert!(matches!(store.swap(&packed.unwrap(), &|_| true), Err(Error::Changed(_))));
    assert_eq!(look(&p.folder), before);
    assert!(!store.has(&p.folder).unwrap());
    store.settle().unwrap();
    assert_eq!(store.totals().unwrap().distinct, 0);
}

/// Turn one byte around in the middle of every file of pieces.
fn spoil(store: &Path) {
    let mut some = false;
    for f in std::fs::read_dir(store.join("pieces")).unwrap() {
        let path = f.unwrap().path();
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        std::fs::write(&path, bytes).unwrap();
        some = true;
    }
    assert!(some);
}

#[test]
fn a_folder_stays_when_what_was_stored_does_not_read_back() {
    // What was just written.
    let p = place();
    build(&p.folder);
    let before = look(&p.folder);
    let store = Store::open(&p.store).unwrap();
    let out = store.pack(&job(&p.folder), &|s| {
        if s == Step::Written {
            spoil(&p.store);
        }
        true
    });
    assert!(matches!(out, Err(Error::Damaged { .. })));
    assert_eq!((store.has(&p.folder).unwrap(), look(&p.folder)), (false, before));

    // What another pack had stored, and this one relies on.
    let p = place();
    let other = p.folder.with_file_name("other");
    build(&p.folder);
    build(&other);
    let before = look(&other);
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    spoil(&p.store);
    assert!(matches!(store.pack(&job(&other), &|_| true), Err(Error::Damaged { .. })));
    assert_eq!((store.has(&other).unwrap(), look(&other)), (false, before));
}

#[test]
fn stopping_at_any_step_changes_nothing() {
    let p = place();
    build(&p.folder);
    let before = look(&p.folder);
    let store = Store::open(&p.store).unwrap();
    for at in [Step::Working, Step::Written, Step::Compared, Step::Recorded] {
        assert!(matches!(store.pack(&job(&p.folder), &|s| s != at), Err(Error::Stopped)), "{at:?}");
        assert!(!store.has(&p.folder).unwrap(), "{at:?}");
        assert_eq!(look(&p.folder), before, "{at:?}");
    }
    store.settle().unwrap();
    assert_eq!(std::fs::read_dir(p.store.join("pieces")).unwrap().count(), 0);
}

/// The program that is killed in [`a_crash_leaves_the_folder_or_its_pack`]: this test binary itself.
#[test]
fn killed_on_purpose() {
    let Ok(at) = std::env::var("BUILDSTORE_DIES_AT") else { return };
    let (store, folder) = (std::env::var("BUILDSTORE_STORE").unwrap(), std::env::var("BUILDSTORE_FOLDER").unwrap());
    let store = Store::open(Path::new(&store)).unwrap();
    let go = |s: Step| {
        if format!("{s:?}") == at {
            std::process::abort();
        }
        true
    };
    let folder = Path::new(&folder);
    if at == "Back" {
        store.unpack(folder, 4).unwrap().unwrap();
        std::process::abort();
    }
    let p = store.pack(&job(folder), &go).unwrap();
    store.swap(&p, &go).unwrap();
}

#[test]
fn a_crash_leaves_the_folder_or_its_pack() {
    let me = std::env::current_exe().unwrap();
    let dies = |at: &str, p: &Place| {
        let out = Command::new(&me)
            .args(["--exact", "killed_on_purpose", "--nocapture"])
            .env("BUILDSTORE_DIES_AT", at)
            .env("BUILDSTORE_STORE", &p.store)
            .env("BUILDSTORE_FOLDER", &p.folder)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{at}: it was to die");
    };
    for at in ["Working", "Written", "Compared", "Recorded", "Moved"] {
        let p = place();
        build(&p.folder);
        let before = look(&p.folder);
        dies(at, &p);
        assert_eq!(p.folder.exists(), at != "Moved", "{at}");
        let store = Store::open(&p.store).unwrap();
        assert_eq!(store.has(&p.folder).unwrap(), at == "Moved", "{at}: one of the two");
        if at == "Moved" {
            store.unpack(&p.folder, 4).unwrap().unwrap();
        }
        assert_eq!(look(&p.folder), before, "{at}");
        store.settle().unwrap();
        assert_eq!(std::fs::read_dir(p.store.join("pieces")).unwrap().count(), 0, "{at}: nothing is left over");
        assert_eq!(std::fs::read_dir(p.store.join("making")).unwrap().count(), 0, "{at}");
    }
    // Unpacked, and killed before the pack was let go: the folder is what counts.
    let p = place();
    build(&p.folder);
    let before = look(&p.folder);
    put_away(&Store::open(&p.store).unwrap(), &p.folder);
    dies("Back", &p);
    let store = Store::open(&p.store).unwrap();
    assert!(!store.has(&p.folder).unwrap());
    assert_eq!(look(&p.folder), before);
    store.settle().unwrap();
    assert_eq!(store.totals().unwrap().distinct, 0);
}

#[test]
fn a_damaged_pack_is_said_to_be_and_leaves_nothing_wrong() {
    let p = place();
    let other = p.folder.with_file_name("other");
    build(&p.folder);
    write(&other.join("fine"), noise(9, 3 << 20));
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    put_away(&store, &other);
    // One byte in the middle of the first segment.
    let segment = p.store.join("pieces/1");
    let mut bytes = std::fs::read(&segment).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    std::fs::write(&segment, bytes).unwrap();
    assert!(matches!(store.unpack(&p.folder, 4), Err(Error::Damaged { .. })));
    assert!(!p.folder.exists() && !store.has(&p.folder).unwrap());
    store.unpack(&other, 4).unwrap().unwrap();
    assert_eq!(std::fs::read(other.join("fine")).unwrap(), noise(9, 3 << 20));
    // Made again, it is stored anew and not taken for what is damaged.
    build(&p.folder);
    let before = look(&p.folder);
    put_away(&store, &p.folder);
    store.unpack(&p.folder, 4).unwrap().unwrap();
    assert_eq!(look(&p.folder), before);
}

#[test]
fn a_damaged_index_starts_empty() {
    let p = place();
    build(&p.folder);
    put_away(&Store::open(&p.store).unwrap(), &p.folder);
    for f in ["index.db-wal", "index.db-shm"] {
        let _ = std::fs::remove_file(p.store.join(f));
    }
    std::fs::write(p.store.join("index.db"), "this is no database, and long enough to be looked at".repeat(100)).unwrap();
    let store = Store::open(&p.store).unwrap();
    assert!(!store.has(&p.folder).unwrap());
    build(&p.folder);
    put_away(&store, &p.folder);
}

/// Somebody wrote into the place of a packed folder: a merge that brings a file of the project, another agent, the owner.
#[test]
fn what_came_into_the_place_of_a_pack_stays_and_the_rest_comes_back() {
    let p = place();
    build(&p.folder);
    write(&p.folder.join("art/final.png"), noise(4, 90_000));
    let before = look(&p.folder);
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    write(&p.folder.join("new"), "made by somebody meanwhile");
    write(&p.folder.join("debug/deps/text.d"), "changed by somebody meanwhile");
    // Also when the store is opened in between.
    drop(store);
    let store = Store::open(&p.store).unwrap();
    assert!(store.unpack(&p.folder, 4).unwrap().is_some());
    assert!(!store.has(&p.folder).unwrap());
    let after = look(&p.folder);
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(std::fs::read(p.folder.join("new")).unwrap(), b"made by somebody meanwhile");
    assert_eq!(std::fs::read(p.folder.join("debug/deps/text.d")).unwrap(), b"changed by somebody meanwhile");
    for f in ["art/final.png", "debug/app", "debug/latest", "debug/deps/libbig.rlib", "ro/file"] {
        assert_eq!(after.get(Path::new(f)), before.get(Path::new(f)), "{f}");
    }
    store.settle().unwrap();
    assert_eq!(store.totals().unwrap().distinct, 0);
}

#[test]
fn a_link_or_a_file_in_the_place_of_a_pack_loses_nothing() {
    let p = place();
    let elsewhere = p.folder.with_file_name("elsewhere");
    write(&elsewhere.join("theirs"), "theirs");
    for file in [false, true] {
        write(&p.folder.join("art.png"), noise(4, 90_000));
        let store = Store::open(&p.store).unwrap();
        put_away(&store, &p.folder);
        if file { std::fs::write(&p.folder, "a note").unwrap() } else { symlink(&elsewhere, &p.folder).unwrap() }
        drop(store);
        let store = Store::open(&p.store).unwrap();
        assert_eq!(store.unpack(&p.folder, 4).unwrap(), None);
        assert!(store.has(&p.folder).unwrap(), "it waits");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
        std::fs::remove_file(&p.folder).unwrap();
        store.unpack(&p.folder, 4).unwrap().unwrap();
        assert_eq!(std::fs::read(p.folder.join("art.png")).unwrap(), noise(4, 90_000));
        store.settle().unwrap();
        std::fs::remove_dir_all(&p.folder).unwrap();
    }
}

/// What cannot be looked into may hold anything.
#[test]
fn a_folder_that_cannot_be_read_is_not_taken_for_an_empty_one() {
    let p = place();
    write(&p.folder.join("old"), noise(4, 90_000));
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    write(&p.folder.join("mine"), "nowhere else");
    let mode = |m| std::fs::set_permissions(&p.folder, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    let _ = store.unpack(&p.folder, 4);
    drop(store);
    let store = Store::open(&p.store).unwrap();
    mode(0o755);
    assert_eq!(std::fs::read(p.folder.join("mine")).unwrap(), b"nowhere else");
    store.unpack(&p.folder, 4).unwrap();
    assert_eq!(std::fs::read(p.folder.join("old")).unwrap(), noise(4, 90_000));
}

/// A program nobody saw writes one file after the other while the folder is taken away.
#[test]
fn whatever_is_written_while_a_folder_goes_is_there_afterwards() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let p = place();
    for i in 0..4000u64 {
        write(&p.folder.join(format!("{}/{i}", i % 80)), i.to_le_bytes());
    }
    let store = Store::open(&p.store).unwrap();
    for round in 0..6 {
        let packed = store.pack(&job(&p.folder), &|_| true).unwrap();
        let (go, stop) = (AtomicBool::new(false), AtomicBool::new(false));
        let written = std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let mut done = Vec::new();
                go.store(true, Ordering::SeqCst);
                for i in 0u64.. {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    // It makes no folder: once this one is gone, writing fails, and the program knows.
                    let name = p.folder.join(format!("0/written-{round}-{i}"));
                    if std::fs::write(&name, i.to_le_bytes()).is_ok() {
                        done.push((name, i));
                    }
                }
                done
            });
            while !go.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            // The writer began after the store looked: as late as somebody can.
            let _ = store.swap(&packed, &|_| true);
            stop.store(true, Ordering::SeqCst);
            writer.join().unwrap()
        });
        store.unpack(&p.folder, 4).unwrap();
        for (name, i) in written {
            assert_eq!(std::fs::read(&name).ok(), Some(i.to_le_bytes().to_vec()), "round {round}: {}", name.display());
        }
    }
}

/// Whoever has a file open can write in it when the folder is out of its place already, and whoever wants it can come back.
#[test]
fn a_folder_that_somebody_still_writes_in_is_back_in_its_place() {
    use std::io::{Read, Write};
    let p = place();
    build(&p.folder);
    write(&p.folder.join("log"), "one\n");
    let store = Store::open(&p.store).unwrap();
    // This program itself, seen by what changed.
    let mut log = std::fs::File::options().append(true).open(p.folder.join("log")).unwrap();
    let packed = store.pack(&job(&p.folder), &|_| true).unwrap();
    let said = store.swap(&packed, &|s| {
        if s == Step::Aside {
            assert!(!p.folder.exists());
            (&log).write_all(b"two\n").unwrap();
        }
        true
    });
    assert!(matches!(said, Err(Error::Changed(_))), "{said:?}");
    log.write_all(b"three\n").unwrap();
    assert_eq!(std::fs::read(p.folder.join("log")).unwrap(), b"one\ntwo\nthree\n");
    drop(log);

    // Another program, seen by what it has open.
    let mut sh = Command::new("/bin/sh").args(["-c", "exec 5>>log; echo; read x; echo four >&5"]).current_dir(&p.folder).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    sh.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
    let packed = store.pack(&job(&p.folder), &|_| true).unwrap();
    let said = store.swap(&packed, &|_| true);
    drop(sh.stdin.take());
    sh.wait().unwrap();
    assert!(matches!(said, Err(Error::Changed(_))), "{said:?}");
    assert_eq!(std::fs::read(p.folder.join("log")).unwrap(), b"one\ntwo\nthree\nfour\n");

    // Its agent wants it, and somebody was faster with a folder of that name.
    let before = look(&p.folder);
    let packed = store.pack(&job(&p.folder), &|_| true).unwrap();
    let said = store.swap(&packed, &|s| {
        if s == Step::Aside {
            write(&p.folder.join("debug/mine"), "mine");
        }
        s != Step::Aside
    });
    assert!(matches!(said, Err(Error::Changed(_))), "{said:?}");
    let mut after = look(&p.folder);
    assert!(after.remove(Path::new("debug/mine")).is_some());
    assert_eq!(after.keys().collect::<Vec<_>>(), before.keys().collect::<Vec<_>>());
    assert!(!store.has(&p.folder).unwrap());
    put_away(&store, &p.folder);
    store.unpack(&p.folder, 4).unwrap().unwrap();
    assert_eq!(std::fs::read(p.folder.join("debug/mine")).unwrap(), b"mine");
}

#[test]
fn a_crash_while_the_folder_is_out_of_its_place_brings_it_back() {
    let p = place();
    build(&p.folder);
    let before = look(&p.folder);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "killed_on_purpose", "--nocapture"])
        .envs([("BUILDSTORE_DIES_AT", Path::new("Aside")), ("BUILDSTORE_STORE", &p.store), ("BUILDSTORE_FOLDER", &p.folder)])
        .output()
        .unwrap();
    assert!(!out.status.success() && !p.folder.exists());
    // Somebody made something of that name before the store was opened again.
    write(&p.folder.join("new"), "new");
    let store = Store::open(&p.store).unwrap();
    assert_eq!(std::fs::read(p.folder.join("new")).unwrap(), b"new");
    assert_eq!(look(&p.folder).len(), before.len() + 1);
    assert!(!store.has(&p.folder).unwrap());
    store.settle().unwrap();
    assert_eq!(store.totals().unwrap().distinct, 0);
    assert_eq!(std::fs::read_dir(p.store.join("making")).unwrap().count(), 0);
}

/// A file where a folder was: neither is a newer version of the other.
#[test]
fn a_file_with_the_name_of_a_packed_folder_loses_neither() {
    let p = place();
    write(&p.folder.join("art/final.png"), noise(4, 90_000));
    write(&p.folder.join("notes"), "old notes");
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    write(&p.folder.join("art"), "a file");
    write(&p.folder.join("notes/new"), "a folder");
    store.unpack(&p.folder, 4).unwrap().unwrap();
    for (f, text) in [("art", b"a file".to_vec()), ("art (restored)/final.png", noise(4, 90_000)), ("notes/new", b"a folder".to_vec()), ("notes (restored)", b"old notes".to_vec())] {
        assert_eq!(std::fs::read(p.folder.join(f)).unwrap(), text, "{f}");
    }
}

/// Of what nobody can make again, damage takes only the files it is in, and they are named.
#[test]
fn damage_in_a_folder_that_cannot_be_made_again_takes_only_its_files() {
    let p = place();
    for i in 0..12u64 {
        write(&p.folder.join(format!("art/{i:02}.png")), noise(i, 1 << 20));
    }
    std::fs::hard_link(p.folder.join("art/05.png"), p.folder.join("again.png")).unwrap();
    let store = Store::open(&p.store).unwrap();
    let packed = store.pack(&Job { again: false, ..job(&p.folder) }, &|_| true).unwrap();
    store.swap(&packed, &|_| true).unwrap();
    spoil(&p.store);
    let back = store.unpack(&p.folder, 4).unwrap().unwrap();
    assert!(!back.missing.is_empty() && back.missing.len() < 6, "{back:?}");
    for i in 0..12u64 {
        let f = p.folder.join(format!("art/{i:02}.png"));
        if back.missing.contains(&f) {
            assert!(!f.exists());
        } else {
            assert_eq!(std::fs::read(&f).unwrap(), noise(i, 1 << 20));
        }
    }
    assert!(!store.has(&p.folder).unwrap());
}

/// What the disk could not read once is no reason to forget what it was.
#[test]
fn a_piece_that_can_be_read_again_is_whole_again() {
    let p = place();
    let other = p.folder.with_file_name("other");
    write(&p.folder.join("big"), noise(1, 18 << 20));
    write(&other.join("art.png"), noise(2, 2 << 20));
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    put_away(&store, &other);
    write(&p.folder.with_file_name("third").join("x"), noise(2, 2 << 20));
    // Somebody else needs the same pieces while they cannot be read right.
    spoil(&p.store);
    assert!(store.pack(&job(&p.folder.with_file_name("third")), &|_| true).is_err());
    spoil(&p.store);
    store.unpack(&other, 4).unwrap().unwrap();
    assert_eq!(std::fs::read(other.join("art.png")).unwrap(), noise(2, 2 << 20));
}

#[test]
fn a_pack_waits_for_the_part_of_the_project_it_belongs_to() {
    let p = place();
    build(&p.folder);
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    std::fs::remove_dir(p.folder.parent().unwrap()).unwrap();
    assert_eq!(store.unpack(&p.folder, 4).unwrap(), None);
    assert!(store.has(&p.folder).unwrap());
    std::fs::create_dir(p.folder.parent().unwrap()).unwrap();
    assert!(store.unpack(&p.folder, 4).unwrap().is_some());
}

#[test]
fn a_program_listening_in_the_folder_keeps_it() {
    let dir = tempfile::Builder::new().prefix("bs").tempdir_in("/tmp").unwrap();
    let folder = dir.path().join("t");
    write(&folder.join("a"), "a");
    let _listens = std::os::unix::net::UnixListener::bind(folder.join("s")).unwrap();
    let store = Store::open(&dir.path().join("store")).unwrap();
    assert!(matches!(store.pack(&job(&folder), &|_| true), Err(Error::Refused(_))));
    assert!(folder.join("a").exists());
}

fn rust() -> &'static Kind { Presets::shipped().cargo().unwrap() }

#[test]
fn parts_that_only_speed_up_are_left_out_when_asked() {
    let p = place();
    build(&p.folder);
    write(&p.folder.join("debug/incremental/x/y.bin"), noise(3, 1 << 20));
    let store = Store::open(&p.store).unwrap();
    let small = Job { leave_out: &rust().speed, ..job(&p.folder) };
    let packed = store.pack(&small, &|_| true).unwrap();
    store.swap(&packed, &|_| true).unwrap();
    let row = store.packs().unwrap().remove(0);
    assert!(row.left_out >= 1 << 20 && row.freed > row.left_out, "{row:?}");
    store.unpack(&p.folder, 4).unwrap().unwrap();
    assert!(p.folder.join("debug/app").exists() && !p.folder.join("debug/incremental").exists());
}

#[test]
fn finished_results_stay_when_a_build_is_deleted() {
    for packed in [false, true] {
        let p = place();
        build(&p.folder);
        write(&p.folder.join("debug/libapp.rlib"), "no result");
        let store = Store::open(&p.store).unwrap();
        let app = std::fs::read(p.folder.join("debug/app")).unwrap();
        let freed = if packed {
            put_away(&store, &p.folder);
            assert_eq!(store.results_in_pack(&p.folder, rust()).unwrap(), 300_000);
            store.delete_packed(&p.folder, rust(), 4).unwrap()
        } else {
            store.delete(&p.folder, rust(), true).unwrap()
        };
        assert!(freed > 15 << 20, "{freed}");
        assert_eq!(std::fs::read(p.folder.join("debug/app")).unwrap(), app);
        assert_eq!(look(&p.folder).len(), 3, "{:?}", look(&p.folder).keys());
        assert!(!store.has(&p.folder).unwrap());
    }
}

/// The folder comes back exactly, and nothing it was made of can keep it from being moved or removed.
#[test]
fn a_folder_that_may_not_be_written_is_packed_too() {
    let p = place();
    build(&p.folder);
    if cfg!(target_os = "macos") {
        allow(&p.folder.join("debug/deps"), "everyone deny delete,delete_child,writesecurity");
        allow(&p.folder, "everyone deny delete");
    }
    std::fs::set_permissions(&p.folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    let before = look(&p.folder);
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    assert_eq!(std::fs::read_dir(p.store.join("making")).unwrap().count(), 0);
    store.unpack(&p.folder, 4).unwrap().unwrap();
    assert_eq!(look(&p.folder), before);
}

/// macOS and Linux both ask the folder it is in.
#[test]
fn a_folder_that_cannot_be_moved_away_is_no_pack() {
    let p = place();
    write(&p.folder.join("a"), noise(1, 100_000));
    let store = Store::open(&p.store).unwrap();
    let project = p.folder.parent().unwrap();
    std::fs::set_permissions(project, std::fs::Permissions::from_mode(0o555)).unwrap();
    for _ in 0..2 {
        let packed = store.pack(&job(&p.folder), &|_| true).unwrap();
        assert!(matches!(store.swap(&packed, &|_| true), Err(Error::Io { .. })));
        assert!(p.folder.join("a").exists() && !store.has(&p.folder).unwrap());
    }
    std::fs::set_permissions(project, std::fs::Permissions::from_mode(0o755)).unwrap();
    put_away(&store, &p.folder);
}

/// What is no damage loses nothing: the pack waits until it can be read again.
#[test]
fn a_pack_that_cannot_be_read_just_now_stays() {
    let p = place();
    build(&p.folder);
    let before = look(&p.folder);
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    let mode = |m| std::fs::read_dir(p.store.join("pieces")).unwrap().for_each(|e| std::fs::set_permissions(e.unwrap().path(), std::fs::Permissions::from_mode(m)).unwrap());
    mode(0o000);
    assert!(matches!(store.unpack(&p.folder, 4), Err(Error::Io { .. })));
    assert!(store.has(&p.folder).unwrap() && !p.folder.exists());
    mode(0o644);
    store.unpack(&p.folder, 4).unwrap().unwrap();
    assert_eq!(look(&p.folder), before);
}

/// By hand, because it makes a disk of its own: many small files that no longer fit are not begun, and the pack stays.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "by hand: makes a disk image"]
fn a_disk_with_too_little_room_is_no_damage() {
    use std::os::fd::AsRawFd;
    let t = tempfile::tempdir().unwrap();
    let sh = |c: &str| {
        let o = Command::new("sh").args(["-ec", c]).current_dir(t.path()).output().unwrap();
        assert!(o.status.success(), "{c}: {}", String::from_utf8_lossy(&o.stderr));
    };
    sh("hdiutil create -quiet -size 2g -type SPARSE -fs APFS -volname mlcfull d && mkdir m && hdiutil attach -quiet -nobrowse -mountpoint m d.sparseimage");
    let result = std::panic::catch_unwind(|| {
        let m = t.path().canonicalize().unwrap().join("m");
        let folder = m.join("p/target");
        for i in 0..20_000u64 {
            write(&folder.join(format!("{}/{i}", i % 100)), format!("{i:096}"));
        }
        let store = Store::open(&m.join("store")).unwrap();
        put_away(&store, &folder);
        let row = store.packs().unwrap().remove(0);
        let ballast = std::fs::File::create(m.join("ballast")).unwrap();
        // More than its files are long, less than they take.
        while mlc_buildstore::free(&m).unwrap() > 300 << 20 {
            let mut ask = libc::fstore_t { fst_flags: libc::F_ALLOCATEALL, fst_posmode: libc::F_PEOFPOSMODE, fst_offset: 0, fst_length: 16 << 20, fst_bytesalloc: 0 };
            // SAFETY: `ballast` is open, and `ask` lives through the call.
            assert_eq!(unsafe { libc::fcntl(ballast.as_raw_fd(), libc::F_PREALLOCATE, &mut ask) }, 0, "{}", std::io::Error::last_os_error());
        }
        let said = store.unpack(&folder, 4);
        assert!(matches!(said, Err(Error::NoSpace { needs, .. }) if needs == row.takes), "{said:?}");
        assert!(store.has(&folder).unwrap() && !folder.exists());
        drop(ballast);
        std::fs::remove_file(m.join("ballast")).unwrap();
        let free = mlc_buildstore::free(&m).unwrap();
        store.unpack(&folder, 4).unwrap().unwrap();
        Command::new("sync").status().unwrap();
        let took = free - mlc_buildstore::free(&m).unwrap();
        println!("asked for {} MB, took {} MB", row.takes >> 20, took >> 20);
        assert!(row.takes < took * 5 / 4 && took < row.takes + (64 << 20));
    });
    sh("hdiutil detach -quiet -force m");
    result.unwrap();
}

#[test]
fn a_file_with_holes_takes_no_more_than_before() {
    let p = place();
    let (first, last) = (p.folder.join("holes at the end"), p.folder.join("holes between"));
    write(&first, "abc");
    std::fs::File::options().write(true).open(&first).unwrap().set_len(300 << 20).unwrap();
    write(&last, "abc");
    let f = std::fs::File::options().write(true).open(&last).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&f, b"the end", 200 << 20).unwrap();
    f.sync_all().unwrap();
    let before = look(&p.folder);
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    let row = store.packs().unwrap().remove(0);
    assert!(row.takes < 2 << 20, "what it needs to come back: {row:?}");
    store.unpack(&p.folder, 4).unwrap().unwrap();
    assert_eq!(look(&p.folder), before);
    std::fs::File::open(&last).unwrap().sync_all().unwrap();
    let on_disk = |p: &Path| p.metadata().unwrap().blocks() * 512;
    assert!(on_disk(&first) + on_disk(&last) < 2 << 20, "{} and {}", on_disk(&first), on_disk(&last));
}

/// Small files take a whole block each: that is what has to be free.
#[test]
fn what_a_pack_needs_is_what_its_files_take_on_the_disk() {
    let p = place();
    for i in 0..500u64 {
        write(&p.folder.join(i.to_string()), format!("{i:096}"));
    }
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    let row = store.packs().unwrap().remove(0);
    assert!(row.len == 48_000 && row.takes >= 500 * 4096, "{row:?}");
}

/// Whichever part of the index the disk damages: the store opens, works, brings back what it still can and names the rest.
#[test]
fn a_damaged_index_loses_only_what_was_in_the_damage() {
    let p = place();
    let other = p.folder.with_file_name("other");
    build(&p.folder);
    for i in 0..300u64 {
        write(&other.join(format!("{i:0>200}")), noise(i, 20_000));
    }
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    put_away(&store, &other);
    drop(store);
    let parent = p.folder.parent().unwrap();
    let (saved, index) = (parent.with_file_name("saved"), p.store.join("index.db"));
    let copy = |from: &Path, to: &Path| assert!(Command::new("cp").arg("-Rp").arg(from).arg(to).status().unwrap().success());
    copy(&p.store, &saved);
    let pages = index.metadata().unwrap().len() / 4096;
    assert!(pages > 20, "{pages}");
    let mut saved_one = 0;
    for page in 0..pages {
        std::fs::remove_dir_all(&p.store).unwrap();
        copy(&saved, &p.store);
        let f = std::fs::File::options().write(true).open(&index).unwrap();
        std::os::unix::fs::FileExt::write_all_at(&f, &noise(page, 4096), page * 4096).unwrap();
        drop(f);
        let store = Store::open(&p.store).unwrap_or_else(|e| panic!("page {page}: {e}"));
        let lost: Vec<&Path> = store.lost().iter().map(|l| l.folder.as_path()).collect();
        for folder in [&p.folder, &other] {
            let back = store.unpack(folder, 4).unwrap_or_else(|e| panic!("page {page}: {e}")).is_some();
            assert!(back != lost.contains(&folder.as_path()), "page {page}: {} is back: {back}, lost: {lost:?}", folder.display());
            saved_one += usize::from(back && !lost.is_empty());
        }
        store.settle().unwrap_or_else(|e| panic!("page {page}: {e}"));
        store.tidy(&|_| true).unwrap_or_else(|e| panic!("page {page}: {e}"));
        assert_eq!((store.totals().unwrap().distinct, std::fs::read_dir(p.store.join("pieces")).unwrap().count()), (0, 0), "page {page}: the space is back");
        for folder in [&p.folder, &other] {
            if folder.exists() {
                assert!(Command::new("/bin/chmod").arg("-R").arg("u+w").arg(folder).status().unwrap().success());
                std::fs::remove_dir_all(folder).unwrap();
            }
        }
        drop(store);
        assert!(Store::open(&p.store).unwrap().lost().is_empty(), "page {page}: said once");
    }
    assert!(saved_one > 0, "some damage costs one of them only");
}
