//! Disk and time cost of working copies (plan F3, `docs/VCS_FINGERPRINT_PLAN.md` §4).
//!
//! `cargo test -p mlc-vcs --release --test working_copies_bench -- --ignored --nocapture`
//!
//! Disk use is the drop in the volume's free space (after `sync(2)`), so it
//! counts shared blocks once, as APFS does. Other activity on the volume adds
//! noise: compare runs taken on a quiet machine.
use mlc_protocol::Author;
use mlc_vcs::{Repo, RepoOptions};
use std::path::Path;
use std::time::Instant;

const FILES: usize = 3000;
const BASES: usize = 20;
const CHANGED_PER_COMMIT: usize = 10;

fn free_bytes(p: &Path) -> i64 {
    // SAFETY: plain syscalls on a valid path and a zeroed out-struct.
    unsafe {
        libc::sync();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        let mut s: libc::statfs = std::mem::zeroed();
        assert_eq!(libc::statfs(c.as_ptr(), &mut s), 0);
        s.f_bavail as i64 * s.f_bsize as i64
    }
}

fn mb(b: i64) -> f64 {
    b as f64 / 1e6
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn file(&mut self) -> Vec<u8> {
        let len = 512 + (self.next() % 24_000) as usize;
        (0..len).map(|_| b"abcdefghijklmnopqrstuvwxyz0123456789 \n"[(self.next() % 38) as usize]).collect()
    }
}

fn path_of(i: usize) -> String {
    format!("d{}/e{}/f{i}.txt", i % 12, (i / 12) % 5)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn bench_twenty_working_copies() {
    let t = tempfile::tempdir().unwrap();
    let repo = Repo::open_with(t.path().join("vcs"), RepoOptions { fsync: false, ..Default::default() }).unwrap();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let files: Vec<(String, Option<Vec<u8>>)> =
        (0..FILES).map(|i| (path_of(i), Some(rng.file()))).collect();
    let total: usize = files.iter().map(|f| f.1.as_ref().unwrap().len()).sum();
    repo.create_empty_branch("main", None).unwrap();
    repo.commit_files("main", &files, Author::Human, "import").unwrap();
    println!("tree: {FILES} files, {:.1} MB", total as f64 / 1e6);

    // 1. Twenty working copies of the same change.
    let before = free_bytes(t.path());
    let start = Instant::now();
    let mut handles = Vec::new();
    let mut first = None;
    for i in 0..BASES {
        repo.create_branch(&format!("same/{i}"), "main", None).unwrap();
        handles.push(repo.workspace(&format!("same/{i}"), t.path().join(format!("work/same{i}"))).await.unwrap());
        first.get_or_insert(start.elapsed());
    }
    let el = start.elapsed();
    let used = before - free_bytes(t.path());
    println!(
        "same base:      {BASES} working copies in {el:?} (first {:?}, then {:?} each), disk {:.1} MB",
        first.unwrap(),
        (el - first.unwrap()) / (BASES as u32 - 1),
        mb(used)
    );

    // 2. Twenty working copies of twenty different changes.
    let mut ids = Vec::new();
    for c in 0..BASES {
        let changes: Vec<(String, Option<Vec<u8>>)> = (0..CHANGED_PER_COMMIT)
            .map(|k| (path_of((c * 97 + k * 13) % FILES), Some(rng.file())))
            .collect();
        ids.push(repo.commit_files("main", &changes, Author::Human, &format!("change {c}")).unwrap().id);
    }
    let before = free_bytes(t.path());
    let start = Instant::now();
    for (i, id) in ids.iter().enumerate() {
        repo.create_branch(&format!("diff/{i}"), &id.to_hex(), None).unwrap();
        handles.push(repo.workspace(&format!("diff/{i}"), t.path().join(format!("work/diff{i}"))).await.unwrap());
    }
    let el = start.elapsed();
    let used = before - free_bytes(t.path());
    println!(
        "distinct bases: {BASES} working copies in {el:?} ({:?} each), disk {:.1} MB",
        el / BASES as u32,
        mb(used)
    );

    // 3. Move every working copy of (2) to the newest change.
    let before = free_bytes(t.path());
    let start = Instant::now();
    for h in &handles[BASES..] {
        let out = h.sync_from("main", Author::Human).await.unwrap();
        assert!(!out.is_pending());
    }
    let el = start.elapsed();
    let used = before - free_bytes(t.path());
    println!("follow main:    {BASES} working copies moved in {el:?}, disk {:.1} MB", mb(used));
    for h in &handles {
        h.close().await.unwrap();
    }
}
