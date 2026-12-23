//! The numbers, on folders made for it. Cleaning with real agents: `cleaning`.

use super::*;
use std::fs;
use std::path::PathBuf;

const PROJECT: &str = "01J00000000000000000000001";
const A: &str = "01J0000000000000000000000A";
const B: &str = "01J0000000000000000000000B";

struct Folder(tempfile::TempDir);

impl Folder {
    fn new() -> Self { Self(tempfile::tempdir().unwrap()) }
    fn at(&self, p: &str) -> PathBuf { self.0.path().join(p) }
    /// `blocks` blocks of 4 KB that no other file has.
    fn file(&self, p: &str, blocks: usize) {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut x = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut data = Vec::with_capacity(blocks * 4096);
        while data.len() < blocks * 4096 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            data.extend(x.to_le_bytes());
        }
        self.text(p, &data);
    }
    fn text(&self, p: &str, data: &[u8]) {
        let p = self.at(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }
    /// A copy that shares its blocks (`std::fs::copy` clones on APFS).
    fn clone(&self, from: &str, to: &str) {
        fs::create_dir_all(self.at(to).parent().unwrap()).unwrap();
        fs::copy(self.at(from), self.at(to)).unwrap();
    }
    fn whole(&self) -> (Index, Counted) {
        settle();
        let i = Index::all(&Known::shipped(), self.0.path(), Spot::Root, &mut |_| true).unwrap();
        let mut c = sum::count(&i, 0);
        judge(&Known::shipped(), self.0.path(), &mut c.tools, &[]);
        (i, c)
    }
    fn look(&self) -> (Index, Counted) {
        settle();
        look(&Known::shipped(), self.0.path(), &mut |_| true).unwrap()
    }
}

/// Blocks are counted once they are on disk.
fn settle() {
    // SAFETY: no arguments.
    unsafe { libc::sync() }
}

fn blocks(k: &Kinds, kind: StorageKind) -> u64 { k[kind as usize].bytes / 4096 }

fn share<'a>(c: &'a Counted, agent: Option<&str>, kind: Option<StorageKind>) -> &'a sum::Share {
    let agent = agent.map(|a| a.parse::<AgentId>().unwrap());
    c.shares.iter().find(|s| s.category.is_some() && s.agent == agent && s.kind == kind).unwrap()
}

/// Each block once, at the smallest place that holds everybody who has it, and the parts add up to the whole.
#[cfg(target_os = "macos")]
#[test]
fn shared_blocks_count_once_where_they_belong() {
    let f = Folder::new();
    let (a, b) = (format!("categories/{PROJECT}/work/{A}"), format!("categories/{PROJECT}/work/{B}"));
    f.file(&format!("{a}/own.png"), 10);
    f.file(&format!("{a}/twice/1.png"), 20);
    f.clone(&format!("{a}/twice/1.png"), &format!("{a}/twice/2.png"));
    f.file(&format!("{a}/both.png"), 40);
    f.clone(&format!("{a}/both.png"), &format!("{b}/both.png"));
    f.file(&format!("{b}/linked.mov"), 80);
    fs::hard_link(f.at(&format!("{b}/linked.mov")), f.at(&format!("{b}/again.mov"))).unwrap();
    // As a working copy has it: the file, and the one it was cloned from.
    f.file("cache/fp/ab/entry", 160);
    f.clone("cache/fp/ab/entry", &format!("{a}/base.txt"));
    f.file("cache/fp/ab/unused", 320);
    f.file("malachite.db", 640);
    // Somebody outside has it too: removing it here frees nothing.
    let outside = Folder::new();
    outside.file("photo.jpg", 1280);
    fs::copy(outside.at("photo.jpg"), f.at(&format!("{b}/photo.jpg"))).unwrap();

    let (index, c) = f.whole();
    use StorageKind as K;
    assert_eq!(blocks(&share(&c, Some(A), None).items_kinds(&c), K::Images), 30);
    assert_eq!(share(&c, Some(B), Some(K::Video)).sum, Sum { bytes: 80 * 4096, files: 2 });
    assert_eq!(share(&c, None, Some(K::Images)).sum.bytes, 40 * 4096, "two agents have it: it is the project's");
    assert_eq!(share(&c, None, Some(K::Documents)).sum.bytes, 160 * 4096);
    assert_eq!((blocks(&c.kinds, K::Caches), blocks(&c.kinds, K::Chats)), (320, 640));
    assert_eq!(c.outside, 1280 * 4096);
    assert_eq!(total(&c.kinds).bytes, (10 + 20 + 40 + 80 + 160 + 320 + 640) * 4096);
    let parts: u64 = c.shares.iter().filter(|s| s.kind.is_none()).map(|s| s.sum.bytes).sum();
    assert_eq!(parts, total(&c.kinds).bytes);
    assert_eq!(c.projects.iter().map(|(_, k)| total(k).bytes).sum::<u64>(), total(&c.kinds).bytes);
    // Both agents' copies together free what neither does alone.
    let dir = |p: &str| index.find(p).0;
    assert_eq!(sum::freed(&index, &[dir(&a)]).bytes, 30 * 4096);
    assert_eq!(sum::freed(&index, &[dir(&a), dir(&b)]).bytes, (30 + 40 + 80) * 4096);
}

/// A clone that is written to where it is (databases are) shares the rest of its blocks with the others still.
#[cfg(target_os = "macos")]
#[test]
fn a_clone_that_changed_shares_the_rest() {
    use std::os::unix::fs::FileExt;
    let change = |p: PathBuf, block: u64| fs::OpenOptions::new().write(true).open(p).unwrap().write_all_at(&[1; 4096], block * 4096).unwrap();
    let f = Folder::new();
    let (a, b) = (format!("categories/{PROJECT}/work/{A}"), format!("categories/{PROJECT}/work/{B}"));
    f.file(&format!("{a}/a.db"), 10_000);
    f.look();
    // One look later, so that the short look has to notice it too.
    f.clone(&format!("{a}/a.db"), &format!("{a}/b.db"));
    change(f.at(&format!("{a}/b.db")), 5000);
    // How much APFS gives a changed block: no more than 16 KB each time.
    let near = |c: &Counted, n: u64, what: &str| {
        let all = total(&c.projects.iter().find(|(p, _)| p.is_some()).unwrap().1).bytes / 4096;
        assert!((n..n + 16).contains(&all) && c.outside == 0, "{what}: {all} blocks, {} outside", c.outside / 4096);
    };
    near(&f.whole().1, 10_001, "one agent has both");
    let short = f.look();
    assert!(short.0.look > 1);
    near(&short.1, 10_001, "the short look");

    // Another agent, and two files that are whole clones of each other.
    for (from, to, block) in [("a.db", "c.db", Some(7000)), ("c.db", "d.db", None)] {
        f.clone(&format!("{}/{from}", if from == "a.db" { &a } else { &b }), &format!("{b}/{to}"));
        block.into_iter().for_each(|n| change(f.at(&format!("{b}/{to}")), n));
    }
    let (index, c) = f.look();
    near(&c, 10_002, "two agents have it");
    let project = share(&c, None, None).sum.bytes / 4096;
    assert!((9_900..=10_000).contains(&project), "what both have is the project's: {project}");
    let dir = |p: &str| index.find(p).0;
    let (one, both) = (sum::freed(&index, &[dir(&a)]).bytes / 4096, sum::freed(&index, &[dir(&a), dir(&b)]).bytes / 4096);
    assert!(one < 32 && both >= 10_000, "{one} {both}");

    // The others go: what is left is one file's alone.
    fs::remove_dir_all(f.at(&b)).unwrap();
    fs::remove_file(f.at(&format!("{a}/a.db"))).unwrap();
    near(&f.look().1, 10_000, "one file is left");

    // A file outside is what it was cloned from.
    let outside = Folder::new();
    fs::copy(f.at(&format!("{a}/b.db")), outside.at("b.db")).unwrap();
    change(outside.at("b.db"), 1);
    let c = f.whole().1;
    assert!(c.outside / 4096 > 9_900 && total(&c.kinds).bytes / 4096 < 100, "{} {}", c.outside, total(&c.kinds).bytes);
}

/// What cannot be read is said to be missing, and counted once it can be read.
#[test]
fn a_folder_that_cannot_be_read_is_named() {
    use std::os::unix::fs::PermissionsExt;
    let f = Folder::new();
    let w = format!("categories/{PROJECT}/work/{A}");
    f.file(&format!("{w}/open/a.png"), 10);
    f.file(&format!("{w}/shut/b.png"), 100);
    let mode = |m: u32| fs::set_permissions(f.at(&format!("{w}/shut")), fs::Permissions::from_mode(m)).unwrap();
    let images = |c: &Counted| blocks(&c.kinds, StorageKind::Images);
    mode(0o000);
    let first = f.look().1;
    mode(0o755);
    let then = f.look().1;
    assert_eq!((images(&first), &first.unread), (10, &vec![format!("{w}/shut")]));
    assert_eq!((images(&then), then.unread.len()), (110, 0));
}

impl sum::Share {
    /// The sizes by kind of whoever this is of.
    fn items_kinds(&self, c: &Counted) -> Kinds {
        let mut k = Kinds::default();
        for s in c.shares.iter().filter(|s| (s.category, s.agent) == (self.category, self.agent)) {
            if let Some(kind) = s.kind {
                k[kind as usize] = s.sum;
            }
        }
        k
    }
}

#[test]
fn folders_of_tools_are_found_in_any_language() {
    let f = Folder::new();
    let w = format!("categories/{PROJECT}/work/{A}");
    for (manifest, inside) in [
        ("rust/Cargo.toml", "rust/target/debug/app"),
        ("web/package.json", "web/node_modules/left/target/index.js"),
        ("py/requirements.txt", "py/env/pyvenv.cfg"),
        ("py/requirements.txt", "py/env/lib/site.py"),
        ("py/main.py", "py/__pycache__/main.pyc"),
        ("notes/target/plan.md", "notes/target/goal.md"),
        // `dist` of a JavaScript project is a finished result; what else is left out nobody knows.
        ("site/package.json", "site/dist/index.js"),
        ("film/render.py", "film/dist/film.mov"),
        // Nobody knows the folder, but what is in it.
        ("work/a/Cargo.toml", "work/a/target/debug/a"),
        ("work/b.txt", "work/c.txt"),
        // The project keeps it: it is no result, whatever it is called.
        ("lib/package.json", "lib/build/index.js"),
    ] {
        f.file(&format!("{w}/{manifest}"), 1);
        f.file(&format!("{w}/{inside}"), 1);
    }
    f.text(&format!("{w}/.gitignore"), b"dist/\n__pycache__/\n/work\n");
    f.file(&format!("categories/{PROJECT}/target/{A}/debug/x"), 1);
    let (_, c) = f.whole();
    let mut found: Vec<(&str, Option<&str>)> = c.tools.iter().map(|t| (t.name.as_str(), t.again.as_deref())).collect();
    found.sort();
    assert_eq!(
        found,
        [
            ("Build folder", Some("Cargo builds it again.")),
            ("film/dist", None),
            ("py/__pycache__", Some("Python makes it again.")),
            ("py/env", Some("Made again from the project's list of packages (uv sync, pip install).")),
            ("rust/target", Some("Cargo builds it again.")),
            ("site/dist", None),
            ("web/node_modules", Some("The package manager installs it again (npm ci).")),
            ("work/a/target", Some("Cargo builds it again.")),
        ]
    );
    // What nobody knows is counted as what its files are.
    let kinds = share(&c, Some(A), None).items_kinds(&c);
    assert_eq!((blocks(&kinds, StorageKind::Video), blocks(&kinds, StorageKind::Builds)), (1, 8));
    let copy = f.at(&w);
    let again = |p: &str| Known::shipped().made_again(&copy, PROJECT, A, p).is_some();
    assert!(["py/env", "rust/target", "web/node_modules"].iter().all(|p| again(p)));
    assert!(!["film/dist", "notes/target", "web", "web/node_modules/left", "none"].iter().any(|p| again(p)));
    fs::remove_file(f.at(&format!("{w}/rust/Cargo.toml"))).unwrap();
    assert!(!again("rust/target"), "it is asked again");
}

/// What a folder is depends on what is beside it: that comes and goes without anything happening in the folder itself.
#[test]
fn a_folder_becomes_a_build_when_its_project_does() {
    let f = Folder::new();
    let w = format!("categories/{PROJECT}/work/{A}");
    f.file(&format!("{w}/app/target/debug/x"), 5);
    let builds = |c: &Counted| blocks(&c.kinds, StorageKind::Builds);
    assert_eq!(builds(&f.look().1), 0);
    f.file(&format!("{w}/app/Cargo.toml"), 1);
    let (i, c) = f.look();
    assert_eq!((builds(&c), c.tools.len()), (5, 1), "look {}", i.look);
    fs::remove_file(f.at(&format!("{w}/app/Cargo.toml"))).unwrap();
    let (i, c) = f.look();
    assert_eq!((builds(&c), c.tools.len()), (0, 0), "look {}", i.look);
}

/// What was learned or written about a tool holds for the folders that were looked at before.
#[test]
fn a_new_preset_is_asked_about_everything() {
    let f = Folder::new();
    f.file(&format!("categories/{PROJECT}/work/{A}/kout/x"), 5);
    let own = tempfile::tempdir().unwrap();
    let now = || Known { presets: Arc::new(mlc_buildstore::Presets::load(own.path())), ..Known::shipped() };
    let builds = |known: &Known| {
        settle();
        blocks(&look(known, f.0.path(), &mut |_| true).unwrap().1.kinds, StorageKind::Builds)
    };
    assert_eq!(builds(&now()), 0);
    fs::write(own.path().join("kc.toml"), "name = \"kc\"\ntitle = \"K\"\n[[folder]]\npath = \"kout\"\nis = \"build\"\ninside = [\"x\"]\n").unwrap();
    assert_eq!(builds(&now()), 5);
}

#[test]
fn the_largest_things_say_where_to_look() {
    let f = Folder::new();
    let w = format!("categories/{PROJECT}/work/{A}");
    f.file(&format!("{w}/art/deep/down/big.png"), 3100);
    for i in 0..30 {
        f.file(&format!("{w}/art/frames/{i}.png"), 100);
        f.file(&format!("{w}/small/{i}.png"), 1);
    }
    f.file(&format!("{w}/notes.txt"), 400);
    let (_, c) = f.whole();
    let s = share(&c, Some(A), Some(StorageKind::Images));
    let names: Vec<(&str, bool, u64)> = s.items.iter().map(|i| (i.name.as_str(), i.folder, i.sum.bytes / 4096)).collect();
    assert_eq!(names, [("art/deep/down/big.png", false, 3100), ("art/frames", true, 3000), ("small", true, 30)]);
    assert!(s.items.iter().all(|i| f.at(&i.path).exists()));
}

fn write_into(p: &Path, block: u64) {
    use std::os::unix::fs::FileExt;
    fs::OpenOptions::new().write(true).open(p).unwrap().write_all_at(&[3; 100], block * 4096).unwrap();
}

/// After any mix of changes, the short look says exactly what a look at everything says.
#[test]
fn a_second_look_sees_what_a_first_one_would() {
    let f = Folder::new();
    let w = |a: &str| format!("categories/{PROJECT}/work/{a}");
    for a in [A, B] {
        for i in 0..40 {
            f.file(&format!("{}/d{}/{i}.png", w(a), i % 7), if i % 5 == 0 { 40 } else { 1 + i % 3 });
        }
    }
    f.look();
    let mut x = 88_172_645_463_325_252u64 ^ std::process::id() as u64;
    println!("dice from {x}");
    let mut dice = |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    let mut shorts = 0;
    for round in 0..30 {
        for n in 0..12 {
            let some = |n: u64| format!("{}/d{}", w(if n.is_multiple_of(2) { A } else { B }), n / 2 % 7);
            let (dir, other) = (some(dice(14)), some(dice(14)));
            let first = fs::read_dir(f.at(&dir)).ok().and_then(|mut d| d.find_map(|e| e.ok().filter(|e| e.path().is_file()))).map(|e| e.path());
            let new = f.at(&format!("{other}/n{}.png", dice(1_000_000)));
            fs::create_dir_all(new.parent().unwrap()).unwrap();
            match (dice(11), first) {
                // Written to where it is, or a copy of it is: they share the rest.
                (9, Some(p)) => write_into(&p, dice(3)),
                (10, Some(p)) => {
                    fs::copy(p, &new).unwrap();
                    write_into(&new, dice(3));
                }
                (0, Some(p)) => fs::remove_file(p).unwrap(),
                (1, Some(p)) => drop(fs::copy(p, new).unwrap()),
                // Last, so that a look sees both names: see the limit in `Index::again`.
                (_, Some(p)) if n == 11 => fs::hard_link(p, new).unwrap(),
                (2, Some(p)) => fs::rename(p, new).unwrap(),
                (3, Some(p)) => fs::write(p, vec![dice(200) as u8; 9000]).unwrap(),
                (4, _) if f.at(&dir).exists() => fs::remove_dir_all(f.at(&dir)).unwrap(),
                (5, _) if f.at(&dir).exists() => {
                    let _ = fs::rename(f.at(&dir), f.at(&format!("{}/moved{}", w(A), dice(1_000_000))));
                }
                // A folder becomes one of a tool, and what is in it with it.
                (6, _) => {
                    f.file(&format!("{other}/p/package.json"), 1);
                    f.file(&format!("{other}/p/node_modules/x/icon.png"), 2);
                }
                (7, _) if dice(4) == 0 => f.text(&format!("{}/.gitignore", w(B)), if dice(2) == 0 { b"d*/\n" } else { b"\n" }),
                _ => f.file(new.strip_prefix(f.0.path()).unwrap().to_str().unwrap(), 2),
            }
        }
        let (short, a) = f.look();
        // Its own files change with every look.
        let there = |c: &Counted| {
            let k = c.projects.iter().find(|(p, _)| p.is_some()).map(|(_, k)| *k);
            let shares: std::collections::BTreeMap<_, _> = c.shares.iter().filter(|s| s.category.is_some()).map(|s| (format!("{:?}{:?}", s.agent, s.kind), s.sum)).collect();
            let mut tools: Vec<_> = c.tools.iter().map(|t| (t.path.clone(), t.again.clone(), t.ours.is_some(), t.results, t.sum)).collect();
            tools.sort_by(|a, b| a.0.cmp(&b.0));
            (k, shares, tools)
        };
        // The system may lose its record under load; then everything is looked at.
        shorts += usize::from(short.look > 1);
        let (long, b) = f.whole();
        // By folder: what the files of each say.
        let folders = |i: &Index| {
            let mut all = std::collections::BTreeMap::new();
            let mut stack = vec![0u32];
            while let Some(d) = stack.pop() {
                let it = &i.dirs[d as usize];
                stack.extend(&it.dirs);
                let mut files: Vec<_> = it.files.iter().map(|r| (r.inode, r.size(), r.own(), r.links, r.refs, r.clone)).collect();
                files.sort();
                all.insert(i.path(d), (it.read, files));
            }
            all
        };
        let (x, y) = (folders(&short), folders(&long));
        let other: Vec<_> = x.keys().chain(y.keys()).filter(|k| k.starts_with("cat") && x.get(*k).map(|v| &v.1) != y.get(*k).map(|v| &v.1)).map(|k| (k, x.get(k), y.get(k))).collect();
        assert!(there(&a) == there(&b), "round {round}, look {}: {other:?}", short.look);
    }
    assert!(cfg!(not(target_os = "macos")) || shorts > 20, "only {shorts} looks were short");
}

/// macOS may name the folder of another name than the one that went (seen with files that have several).
#[test]
fn a_name_that_went_is_noticed_though_another_folder_is_reported() {
    let f = Folder::new();
    let (one, two) = (format!("categories/{PROJECT}/work/{A}/one"), format!("categories/{PROJECT}/work/{A}/two"));
    f.file(&format!("{one}/x.png"), 5);
    f.file(&format!("{two}/y.png"), 1);
    fs::hard_link(f.at(&format!("{one}/x.png")), f.at(&format!("{two}/x.png"))).unwrap();
    let (mut i, _) = f.whole();
    let mut images = |reported: &str| {
        settle();
        assert_eq!(i.again(&Known::shipped(), f.0.path(), changes::Changed::Folders(vec![(reported.into(), false)]), &mut |_| true), Ok(true));
        let k = sum::count(&i, 0).kinds[StorageKind::Images as usize];
        (k.files, k.bytes / 4096)
    };
    assert_eq!(images(&one), (3, 6));
    fs::remove_file(f.at(&format!("{one}/x.png"))).unwrap();
    assert_eq!(images(&two), (2, 6), "the other name still holds it");
    fs::remove_file(f.at(&format!("{two}/x.png"))).unwrap();
    assert_eq!(images(&one), (1, 1), "both names are gone");
}

/// 400,000 files of 40 agents; 60 % builds and packages, about 12 files in a folder like the real ones.
pub(super) fn many_files(dir: &Path) {
    for n in 0..400_000 {
        let (agent, i) = (n % 40, n / 40);
        let w = dir.join(format!("categories/{PROJECT}/work/01J000000000000000000000{agent:02}"));
        let p = if i % 5 < 3 { w.join(format!("web/node_modules/p{}/lib/f{i}.js", i / 20)) } else { w.join(format!("src/m{}/f{i}.rs", i / 30)) };
        if !p.parent().unwrap().exists() {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(w.join("web/package.json"), "{}").unwrap();
        }
        fs::write(p, [1u8; 100]).unwrap();
    }
}

/// `cargo test -p mlc-daemon --lib storage::tests::measure -- --ignored --nocapture`. With `MLC_STORAGE_DIR` it looks at
/// that folder (reads only) instead of making 400,000 files.
#[test]
#[ignore = "makes 400,000 files"]
fn measure() {
    let made = Folder::new();
    let dir = match std::env::var_os("MLC_STORAGE_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            many_files(made.0.path());
            made.0.path().to_path_buf()
        }
    };
    fn peak() -> f64 {
        // SAFETY: zeroed is a valid rusage.
        unsafe {
            let mut r: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_SELF, &mut r);
            r.ru_maxrss as f64 / 1e6
        }
    }
    settle();
    disk::behave(Manners::Waited);
    let before = peak();
    let t = Instant::now();
    let i = Index::all(&Known::shipped(), &dir, Spot::Root, &mut |_| true).unwrap();
    let read = t.elapsed();
    let c = sum::count(&i, 0);
    println!("everything: read {read:?}, added up {:?}; {} files, {} folders", t.elapsed() - read, total(&c.kinds).files, i.dirs.len());
    println!("honest {:.2} GB, shared outside {:.2} GB; memory {:.0} -> {:.0} MB", total(&c.kinds).bytes as f64 / 1e9, c.outside as f64 / 1e9, before, peak());
    for k in StorageKind::ALL {
        println!("  {:<24} {:>8.2} GB {:>8} files", k.label(), c.kinds[k as usize].bytes as f64 / 1e9, c.kinds[k as usize].files);
    }
    let same: u64 = i.dirs.iter().flat_map(|d| &d.files).map(index::Rec::size).sum();
    println!("as du counts (each file whole): {:.2} GB", same as f64 / 1e9);
    drop((i, c));
    if std::env::var_os("MLC_STORAGE_DIR").is_some() {
        return;
    }
    for what in ["first", "second, nothing changed"] {
        let t = Instant::now();
        let (i, _) = look(&Known::shipped(), &dir, &mut |_| true).unwrap();
        println!("{what}: {:?} (look {}); memory {:.0} MB", t.elapsed(), i.look, peak());
    }
    for n in 0..500 {
        fs::write(dir.join(format!("categories/{PROJECT}/work/01J00000000000000000000001/src/m{n}/new.rs")), "x").ok();
    }
    settle();
    let t = Instant::now();
    let (i, c) = look(&Known::shipped(), &dir, &mut |_| true).unwrap();
    println!("after 500 new files: {:?} (look {}, {} files)", t.elapsed(), i.look, total(&c.kinds).files);
    println!("kept on disk: {:.1} MB", fs::metadata(dir.join("cache/storage/index")).unwrap().len() as f64 / 1e6);
}
