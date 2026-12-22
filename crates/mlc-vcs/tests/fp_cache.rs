//! Working copies from the shared fingerprint cache (plan F3,
//! `docs/VCS_FINGERPRINT_PLAN.md` §4): per-file clones, transitions that
//! touch only changed paths, entries shared by repositories, and what GC
//! releases.

use mlc_protocol::Author;
use mlc_vcs::{GcOptions, ObjectId, ObjectKind, Repo, RepoOptions};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn open(dir: &Path, cache: &Path) -> Repo {
    Repo::open_with(dir, RepoOptions { fsync: false, fp_cache: Some(cache.to_path_buf()), ..Default::default() }).unwrap()
}

fn entry(cache: &Path, contents: &str) -> PathBuf {
    let fp = ObjectId::compute(ObjectKind::Blob, contents.as_bytes()).to_hex();
    cache.join(&fp[..2]).join(&fp)
}

fn write(root: &Path, rel: &str, data: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
}

fn commit(repo: &Repo, branch: &str, path: &str, content: &str) {
    repo.commit_files(branch, &[(path.to_string(), Some(content.as_bytes().to_vec()))], Author::Human, "c").unwrap();
}

fn age_entries(cache: &Path) {
    let past = SystemTime::now() - 2 * DAY;
    for shard in fs::read_dir(cache).unwrap().filter_map(|e| e.ok()) {
        if shard.file_name().len() != 2 {
            continue;
        }
        for e in fs::read_dir(shard.path()).unwrap().filter_map(|e| e.ok()) {
            fs::File::open(e.path()).unwrap().set_times(fs::FileTimes::new().set_modified(past)).unwrap();
        }
    }
}

async fn sweep(repo: &Repo) -> u64 {
    let r = repo.clone();
    tokio::task::spawn_blocking(move || r.gc(&GcOptions::sweep()).unwrap()).await.unwrap().checkout_bytes_freed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn working_copies_are_per_file_clones_of_shared_read_only_entries() {
    let t = tempfile::tempdir().unwrap();
    let cache = t.path().join("cache/fp");
    let src = t.path().join("project");
    write(&src, "README.md", "readme\n");
    write(&src, "bin/run.sh", "#!/bin/sh\necho hi\n");
    fs::set_permissions(src.join("bin/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("README.md", src.join("link")).unwrap();
    // Two repositories (two projects) with the same README.
    let a = open(&t.path().join("a"), &cache);
    let b = open(&t.path().join("b"), &cache);
    a.import_dir(&src, "main", Author::Human, "import").unwrap();
    b.create_empty_branch("main", None).unwrap();
    commit(&b, "main", "docs/README.md", "readme\n");
    let wa = a.workspace("main", t.path().join("wa")).await.unwrap();
    let wb = b.workspace("main", t.path().join("wb")).await.unwrap();

    let readme = entry(&cache, "readme\n");
    assert_eq!(fs::read_to_string(&readme).unwrap(), "readme\n");
    assert_eq!(mode(&readme), 0o444, "entries are read-only");
    assert_eq!(fs::read_to_string(t.path().join("wa/README.md")).unwrap(), "readme\n");
    assert_eq!(fs::read_to_string(t.path().join("wb/docs/README.md")).unwrap(), "readme\n");
    assert_eq!(mode(&t.path().join("wa/README.md")), 0o644);
    assert_eq!(mode(&t.path().join("wa/bin/run.sh")), 0o755);
    assert_eq!(fs::read_link(t.path().join("wa/link")).unwrap(), Path::new("README.md"));
    assert!(!a.dir().join("checkouts").exists() && !b.dir().join("checkouts").exists());
    assert!(wa.status().await.unwrap().is_empty() && wb.status().await.unwrap().is_empty());

    // A working copy's file is its own: editing it leaves the entry and the
    // other working copy alone.
    fs::write(t.path().join("wa/README.md"), "edited\n").unwrap();
    assert_eq!(fs::read_to_string(&readme).unwrap(), "readme\n");
    assert_eq!(fs::read_to_string(t.path().join("wb/docs/README.md")).unwrap(), "readme\n");
    assert_eq!(wa.status().await.unwrap().len(), 1);
    wa.close().await.unwrap();
    wb.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn moving_to_another_change_relinks_only_changed_paths() {
    let t = tempfile::tempdir().unwrap();
    let cache = t.path().join("cache/fp");
    let repo = open(&t.path().join("vcs"), &cache);
    repo.create_empty_branch("main", None).unwrap();
    let files: Vec<(String, Option<Vec<u8>>)> =
        (0..50).map(|i| (format!("d{}/f{i}.txt", i % 5), Some(format!("file {i}\n").into_bytes()))).collect();
    repo.commit_files("main", &files, Author::Human, "seed").unwrap();
    let wd = t.path().join("wd");
    let ws = repo.workspace("main", &wd).await.unwrap();
    let ino = |p: &str| fs::metadata(wd.join(p)).unwrap().ino();
    let (same, changed) = (ino("d1/f1.txt"), ino("d2/f2.txt"));
    let before = SystemTime::now();
    std::thread::sleep(Duration::from_millis(20));
    repo.commit_files(
        "main",
        &[
            ("d2/f2.txt".into(), Some(b"changed\n".to_vec())),
            ("d3/f3.txt".into(), None),
            ("new/dir/g.txt".into(), Some(b"new\n".to_vec())),
        ],
        Author::Human,
        "move on",
    )
    .unwrap();
    // The working copy is clean, so it follows the branch.
    assert!(ws.status().await.unwrap().is_empty());
    assert_eq!(ws.head().await.unwrap(), repo.head("main").unwrap());
    assert_eq!(ino("d1/f1.txt"), same, "an unchanged file is not touched");
    assert_ne!(ino("d2/f2.txt"), changed);
    assert_eq!(fs::read_to_string(wd.join("d2/f2.txt")).unwrap(), "changed\n");
    assert_eq!(mode(&wd.join("d2/f2.txt")), 0o644);
    assert!(
        fs::metadata(wd.join("d2/f2.txt")).unwrap().modified().unwrap() >= before,
        "a changed file looks changed to build tools"
    );
    assert!(!wd.join("d3/f3.txt").exists());
    assert_eq!(fs::read_to_string(wd.join("new/dir/g.txt")).unwrap(), "new\n");
    assert_eq!(fs::read_to_string(entry(&cache, "changed\n")).unwrap(), "changed\n");
    // Nothing left behind by the atomic replacement.
    assert!(fs::read_dir(wd.join("d2")).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with('.')));
    ws.close().await.unwrap();
}

/// GC releases an entry only once no head or workspace of any repository
/// using the cache needs it, it was not used in the last two intervals, and
/// it is older than the previous cycle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gc_releases_entries_nothing_needs() {
    let t = tempfile::tempdir().unwrap();
    let cache = t.path().join("cache/fp");
    let repo = open(&t.path().join("a"), &cache);
    repo.create_empty_branch("main", None).unwrap();
    commit(&repo, "main", "x.txt", "one\n");
    repo.create_branch("w", "main", None).unwrap();
    let w = repo.workspace("w", t.path().join("w")).await.unwrap();
    // Both the branch and the workspace move on; "one" stays only in history.
    commit(&repo, "main", "x.txt", "two\n");
    let out = w.sync_from("main", Author::Human).await.unwrap();
    assert!(out.fast_forward);
    let (one, two) = (entry(&cache, "one\n"), entry(&cache, "two\n"));
    assert!(one.exists() && two.exists());
    age_entries(&cache);

    // Another repository using the cache, whose head has "one".
    let b_dir = t.path().join("b");
    let b = open(&b_dir, &cache);
    b.create_empty_branch("main", None).unwrap();
    commit(&b, "main", "y.txt", "one\n");

    // 1st cycle: no previous one, everything is young. 2nd: "one" was used
    // in the interval before. 3rd: still claimed by the other repository.
    for _ in 0..3 {
        assert_eq!(sweep(&repo).await, 0);
        assert!(one.exists() && two.exists());
    }
    let claims = cache.join("claims");
    assert_eq!(fs::read_dir(&claims).unwrap().count(), 2, "each repository's claim is written down");
    // Closed, the other repository is known by its claim; deleted, it is not.
    drop(b);
    assert_eq!(sweep(&repo).await, 0);
    assert!(one.exists());
    fs::remove_dir_all(&b_dir).unwrap();
    assert_eq!(sweep(&repo).await, 4);
    assert!(!one.exists(), "nothing needs it any more");
    assert!(two.exists(), "the head and the workspace need it");
    assert_eq!(fs::read_dir(&claims).unwrap().count(), 1);
    // Released entries come back on demand.
    repo.create_branch("old", &repo.log("main", 0).unwrap().last().unwrap().id.to_hex(), None).unwrap();
    let old = repo.workspace("old", t.path().join("old")).await.unwrap();
    assert_eq!(fs::read_to_string(t.path().join("old/x.txt")).unwrap(), "one\n");
    assert!(one.exists());
    assert_eq!(fs::read_to_string(t.path().join("w/x.txt")).unwrap(), "two\n");
    w.close().await.unwrap();
    old.close().await.unwrap();
}

/// An entry this process did not write is checked before its first use: a
/// damaged one (e.g. torn by a power loss) is rewritten.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_entry_is_rewritten_before_use() {
    let t = tempfile::tempdir().unwrap();
    let cache = t.path().join("cache/fp");
    {
        let repo = open(&t.path().join("vcs"), &cache);
        repo.create_empty_branch("main", None).unwrap();
        commit(&repo, "main", "x.txt", "good contents\n");
        let ws = repo.workspace("main", t.path().join("w1")).await.unwrap();
        ws.close().await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await; // actors gone: a new process, as far as the cache knows
    let e = entry(&cache, "good contents\n");
    fs::set_permissions(&e, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&e, "").unwrap();
    let repo = open(&t.path().join("vcs"), &cache);
    let ws = repo.workspace("main", t.path().join("w2")).await.unwrap();
    assert_eq!(fs::read_to_string(t.path().join("w2/x.txt")).unwrap(), "good contents\n");
    assert_eq!(fs::read_to_string(&e).unwrap(), "good contents\n");
    assert_eq!(mode(&e), 0o444);
    ws.close().await.unwrap();
}

/// Real sweeps loop (clock a day ahead, so every entry counts as old, and
/// racing porcelain on purpose) while workspaces are made, committed to,
/// moved to new changes and closed. Every working copy always matches its
/// change, and the cache ends up holding what heads and workspaces need.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sweeps_racing_working_copies_never_break_one() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    const AGENTS: usize = 6;
    const ROUNDS: usize = 12;
    let t = tempfile::tempdir().unwrap();
    let cache = t.path().join("cache/fp");
    let repo = open(&t.path().join("vcs"), &cache);
    repo.create_empty_branch("main", None).unwrap();
    let seed: Vec<(String, Option<Vec<u8>>)> =
        (0..120).map(|i| (format!("d{}/f{i}.txt", i % 6), Some(format!("seed {i}\n").repeat(i % 9 + 1).into_bytes()))).collect();
    repo.commit_files("main", &seed, Author::Human, "seed").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let (cycles, freed) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let collector = {
        let (repo, stop, cycles, freed) = (repo.clone(), stop.clone(), cycles.clone(), freed.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let opts = GcOptions {
                    now: Some(SystemTime::now() + DAY),
                    yield_to_porcelain: false,
                    cruft_ttl: Duration::ZERO,
                    ..GcOptions::sweep()
                };
                let r = repo.gc(&opts).unwrap();
                cycles.fetch_add(1, Ordering::Relaxed);
                freed.fetch_add(r.checkout_bytes_freed, Ordering::Relaxed);
            }
        })
    };
    let check = |repo: &Repo, wd: &Path, head: mlc_protocol::ChangesetId| {
        let files = repo.flat_tree(&head).unwrap();
        for p in files.keys() {
            assert_eq!(fs::read(wd.join(p)).unwrap(), repo.read_file(&head, p).unwrap(), "{p} in {}", wd.display());
        }
    };
    let mut tasks = Vec::new();
    for a in 0..AGENTS {
        let (repo, root) = (repo.clone(), t.path().to_path_buf());
        tasks.push(tokio::spawn(async move {
            let branch = format!("agent/{a}");
            repo.create_branch(&branch, "main", None).unwrap();
            for r in 0..ROUNDS {
                // A fresh working copy each round (the old one is closed and removed).
                let wd = root.join(format!("w{a}-{r}"));
                let ws = repo.workspace(&branch, &wd).await.unwrap();
                check(&repo, &wd, ws.head().await.unwrap());
                write(&wd, &format!("d{}/f{}.txt", r % 6, (a * 7 + r) % 120), &format!("agent {a} round {r}\n"));
                ws.commit(Author::Human, "edit").await.unwrap();
                // Others' work arrives through main.
                let out = ws.sync_from("main", Author::Human).await.unwrap();
                assert!(!out.is_pending());
                check(&repo, &wd, ws.head().await.unwrap());
                assert!(ws.status().await.unwrap().is_empty());
                if r % 3 == 2 {
                    let r2 = repo.clone();
                    let b = branch.clone();
                    tokio::task::spawn_blocking(move || r2.merge(&b, "main").unwrap()).await.unwrap();
                }
                ws.close().await.unwrap();
                if r + 1 < ROUNDS {
                    fs::remove_dir_all(&wd).unwrap();
                }
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    collector.join().unwrap();
    eprintln!("during: {} cycles, {} B released", cycles.load(Ordering::Relaxed), freed.load(Ordering::Relaxed));
    assert!(cycles.load(Ordering::Relaxed) > 3, "sweeps ran meanwhile");
    // Quiet cycles: entries the heads need stay (claims only keep entries,
    // they do not make them), the rest may go.
    let needed: Vec<PathBuf> = repo
        .branches()
        .iter()
        .flat_map(|b| repo.flat_tree(&b.head).unwrap().into_values())
        .map(|m| {
            let fp = m.hash.to_hex();
            cache.join(&fp[..2]).join(&fp)
        })
        .filter(|e| e.is_file())
        .collect();
    assert!(!needed.is_empty());
    for _ in 0..3 {
        let r = repo.clone();
        let rep = tokio::task::spawn_blocking(move || {
            r.gc(&GcOptions { now: Some(SystemTime::now() + DAY), ..GcOptions::sweep() }).unwrap()
        })
        .await
        .unwrap();
        freed.fetch_add(rep.checkout_bytes_freed, Ordering::Relaxed);
    }
    assert!(freed.load(Ordering::Relaxed) > 0, "superseded versions were released");
    for e in &needed {
        assert!(e.is_file(), "{} is needed by a head", e.display());
    }
    let f = repo.fsck().unwrap();
    assert!(f.missing.is_empty() && f.corrupt.is_empty(), "{f:?}");
}

/// Bytes that go when `p` goes: what it shares with a clone does not count.
#[cfg(target_os = "macos")]
fn private_bytes(p: &Path) -> u64 {
    #[repr(C, packed(4))]
    struct Answer {
        len: u32,
        private: u64,
    }
    const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x20;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x8;
    // Blocks are counted once they are on disk.
    unsafe { libc::sync() };
    let path = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: zeroed is a valid attrlist and answer; the buffer is as long as said.
    unsafe {
        let mut ask: libc::attrlist = std::mem::zeroed();
        ask.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        ask.forkattr = ATTR_CMNEXT_PRIVATESIZE;
        let mut out: Answer = std::mem::zeroed();
        let rc = libc::getattrlist(path.as_ptr(), (&raw mut ask).cast(), (&raw mut out).cast(), size_of::<Answer>(), FSOPT_ATTR_CMN_EXTENDED);
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        out.private
    }
}

/// An image an agent made and committed is on disk once, however many working copies have it: the agent's own file and
/// every later copy share their blocks, and changing one changes nobody else's.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_committed_file_is_shared_with_the_working_copy_it_came_from() {
    let t = tempfile::tempdir().unwrap();
    let cache = t.path().join("cache/fp");
    let repo = open(&t.path().join("vcs"), &cache);
    repo.create_empty_branch("main", None).unwrap();
    let first = repo.workspace("main", t.path().join("w0")).await.unwrap();
    let image: String = (0..600_000u32).map(|i| char::from(33 + (i.wrapping_mul(2_654_435_761) >> 25) as u8 % 90)).collect();
    write(&t.path().join("w0"), "art/layer.png", &image);
    write(&t.path().join("w0"), "small.txt", "small\n");
    first.commit(Author::Human, "art").await.unwrap().unwrap();
    let made = t.path().join("w0/art/layer.png");
    assert_eq!(mode(&entry(&cache, &image)), 0o444);
    assert!(!entry(&cache, "small\n").exists() && mode(&made) == 0o644);

    for i in 1..=60 {
        repo.create_branch(&format!("agent/{i}"), "main", None).unwrap();
        let dir = t.path().join(format!("w{i}"));
        repo.workspace(&format!("agent/{i}"), &dir).await.unwrap().close().await.unwrap();
        assert_eq!(fs::read_to_string(dir.join("art/layer.png")).unwrap(), image);
    }
    assert_eq!(private_bytes(&made), 0, "the file it came from shares its blocks");
    assert!((1..=60).all(|i| private_bytes(&t.path().join(format!("w{i}/art/layer.png"))) == 0));
    fs::write(&made, "painted over").unwrap();
    assert_eq!(fs::read_to_string(t.path().join("w7/art/layer.png")).unwrap(), image);
    assert_eq!(fs::read_to_string(entry(&cache, &image)).unwrap(), image);
    first.close().await.unwrap();
}

/// The file may change between the commit's read and the clone: such an entry is never handed to anybody.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_entry_taken_from_a_working_copy_is_checked_before_use() {
    let t = tempfile::tempdir().unwrap();
    let cache = t.path().join("cache/fp");
    let repo = open(&t.path().join("vcs"), &cache);
    repo.create_empty_branch("main", None).unwrap();
    let ws = repo.workspace("main", t.path().join("w0")).await.unwrap();
    let text = "contents\n".repeat(10_000);
    write(&t.path().join("w0"), "big.txt", &text);
    ws.commit(Author::Human, "big").await.unwrap().unwrap();
    let e = entry(&cache, &text);
    fs::set_permissions(&e, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&e, "something else").unwrap();
    let wd = t.path().join("w1");
    repo.create_branch("b", "main", None).unwrap();
    repo.workspace("b", &wd).await.unwrap();
    assert_eq!(fs::read_to_string(wd.join("big.txt")).unwrap(), text);
}

/// Entries dropped to free space come back when a working copy needs them; one in use now stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_entries_are_written_again() {
    let t = tempfile::tempdir().unwrap();
    let cache = t.path().join("cache/fp");
    let dir = t.path().join("vcs");
    let repo = open(&dir, &cache);
    repo.create_empty_branch("main", None).unwrap();
    commit(&repo, "main", "a.txt", "aaa\n");
    repo.workspace("main", t.path().join("w0")).await.unwrap().close().await.unwrap();
    let e = entry(&cache, "aaa\n");
    assert!(repo.drop_cached_files(std::slice::from_ref(&e)).is_empty(), "used a moment ago");
    drop(repo);
    let repo = loop {
        // The actor of the closed working copy lets go of the repository in its own time.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let repo = open(&dir, &cache);
        if repo.drop_cached_files(std::slice::from_ref(&e)) == [e.clone()] {
            break repo;
        }
    };
    assert!(!e.exists());
    assert!(repo.drop_cached_files(&[t.path().join("w0/a.txt"), cache.join("claims")]).is_empty());
    repo.create_branch("b", "main", None).unwrap();
    let wd = t.path().join("w1");
    repo.workspace("b", &wd).await.unwrap();
    assert_eq!(fs::read_to_string(wd.join("a.txt")).unwrap(), "aaa\n");
    assert!(e.exists());
}
