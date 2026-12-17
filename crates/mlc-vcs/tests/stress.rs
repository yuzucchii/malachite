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
