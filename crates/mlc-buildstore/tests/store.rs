//! A folder comes back as it was, whatever happens in between.

use mlc_buildstore::kinds::{self, Kind};
use mlc_buildstore::{Error, Job, Step, Store};
use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

fn job(folder: &Path) -> Job<'_> { Job { folder, owner: "agent", project: "project", language: "rust", level: 3, leave_out: &[], threads: 4, used_ms: 1 } }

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
        let born = md.created().ok();
        let attrs = if cfg!(target_os = "macos") { xattr(p, &["-s", "-l"]).lines().filter(|l| !l.contains("com.apple.provenance")).collect::<Vec<_>>().join("\n") } else { String::new() };
        // A link of its own has no permissions worth the name.
        let mode = if md.is_symlink() { 0 } else { md.mode() };
        out.insert(rel, format!("{what} {mode:o} {}.{:09} {born:?} {attrs}", md.mtime(), md.mtime_nsec()));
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

#[test]
fn what_is_there_wins_over_its_pack() {
    let p = place();
    build(&p.folder);
    let store = Store::open(&p.store).unwrap();
    put_away(&store, &p.folder);
    write(&p.folder.join("new"), "made by somebody meanwhile");
    assert_eq!(store.unpack(&p.folder, 4).unwrap(), None);
    assert!(!store.has(&p.folder).unwrap());
    assert_eq!(look(&p.folder).len(), 2);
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

fn rust() -> &'static Kind { kinds::shipped().iter().find(|k| k.language == "rust").unwrap() }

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
