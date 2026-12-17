//! `cargo test -p mlc-vcs --release --test stress -- --ignored --nocapture`
use mlc_vcs::{ObjectKind, ObjectStore};
use rayon::prelude::*;
use std::time::Instant;

#[test]
#[ignore]
fn stress_1m_blob_writes() {
    const N: u64 = 1_000_000;
    let t = tempfile::tempdir().unwrap();
    let store = ObjectStore::open(t.path()).unwrap();
    let start = Instant::now();
    (0..N).into_par_iter().for_each(|i| {
        let body = format!("blob number {i} — some typical small file content\nline two {}\n", i * 7);
        store.put(ObjectKind::Blob, body.as_bytes()).unwrap();
    });
    store.sync().unwrap();
    let el = start.elapsed();
    let st = store.stats();
    println!(
        "wrote {N} blobs in {el:?}: {:.0} blobs/s, {:.1} MB written, {} segments",
        N as f64 / el.as_secs_f64(),
        st.bytes_written as f64 / 1e6,
        st.segments
    );
    assert_eq!(st.objects, N);
    let start = Instant::now();
    store.checkpoint().unwrap();
    println!("checkpoint in {:?}", start.elapsed());
    drop(store);
    let start = Instant::now();
    let store = ObjectStore::open(t.path()).unwrap();
    println!("reopen (checkpointed index) in {:?}", start.elapsed());
    assert_eq!(store.len() as u64, N);
    let start = Instant::now();
    (0..N / 10).into_par_iter().map(|i| i * 10).for_each(|i| {
        let body = format!("blob number {i} — some typical small file content\nline two {}\n", i * 7);
        let id = mlc_vcs::ObjectId::compute(ObjectKind::Blob, body.as_bytes());
        assert_eq!(store.get(&id).unwrap().1, body.as_bytes());
    });
    println!("read {} blobs in {:?}", N / 10, start.elapsed());
}

/// Dedup-hit path (`put` of an already-stored object) and session writes:
/// the paths the GC barrier hooks into.
/// `cargo test -p mlc-vcs --release --test stress -- --ignored --nocapture`
#[test]
#[ignore]
fn stress_dedup_hits_and_sessions() {
    const DISTINCT: u64 = 100_000;
    const ROUNDS: u64 = 10;
    let t = tempfile::tempdir().unwrap();
    let store = ObjectStore::open(t.path()).unwrap();
    let bodies: Vec<String> = (0..DISTINCT).map(|i| format!("dedup blob {i} — small file\n")).collect();
    bodies.par_iter().for_each(|b| {
        store.put(ObjectKind::Blob, b.as_bytes()).unwrap();
    });
    let start = Instant::now();
    (0..DISTINCT * ROUNDS).into_par_iter().for_each(|i| {
        store.put(ObjectKind::Blob, bodies[(i % DISTINCT) as usize].as_bytes()).unwrap();
    });
    let el = start.elapsed();
    println!("{} dedup-hit puts in {el:?}: {:.0} puts/s", DISTINCT * ROUNDS, (DISTINCT * ROUNDS) as f64 / el.as_secs_f64());
    // 64 sessions x 4000 new objects each (WriteSession::put new-record path)
    let start = Instant::now();
    (0..64u64).into_par_iter().for_each(|s| {
        let mut w = store.writer();
        for i in 0..4000u64 {
            w.put(ObjectKind::Blob, format!("session {s} object {i}\n").as_bytes()).unwrap();
        }
    });
    let el = start.elapsed();
    println!("256000 session puts in {el:?}: {:.0} puts/s", 256_000f64 / el.as_secs_f64());
    assert_eq!(store.len() as u64, DISTINCT + 256_000);
    // Reopen: everything is now old, so every dedup hit takes the GC barrier
    // path (gate read + log push) — the worst case outside a GC cycle.
    drop(store);
    let store = ObjectStore::open(t.path()).unwrap();
    let start = Instant::now();
    (0..DISTINCT * ROUNDS).into_par_iter().for_each(|i| {
        store.put(ObjectKind::Blob, bodies[(i % DISTINCT) as usize].as_bytes()).unwrap();
    });
    let el = start.elapsed();
    println!(
        "{} dedup-hit puts on old data in {el:?}: {:.0} puts/s",
        DISTINCT * ROUNDS,
        (DISTINCT * ROUNDS) as f64 / el.as_secs_f64()
    );
}
