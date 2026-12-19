//! Concurrent saves of one provider's tokens never leave a torn or empty file behind.

use mlc_auth::{FileTokenStore, TokenSet, TokenStore};
use mlc_protocol::ProviderId;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[test]
fn concurrent_saves_of_one_provider_never_tear() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(FileTokenStore::new(tmp.path().join("auth")));
    let p = ProviderId::OpenAi;
    // Large bodies so a shared, truncated temp file would be caught mid-write.
    let set = |c: char| TokenSet { access_token: c.to_string().repeat(256 * 1024), ..Default::default() };
    store.save(&p, &set('a')).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = ['a', 'b', 'c', 'd']
        .into_iter()
        .map(|c| {
            let (store, p) = (store.clone(), p.clone());
            std::thread::spawn(move || {
                for _ in 0..60 {
                    store.save(&p, &set(c)).expect("save");
                }
            })
        })
        .collect();
    let reader = {
        let (store, p, stop) = (store.clone(), p.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let t = store.load(&p).expect("never a torn file").expect("present");
                let first = t.access_token.chars().next().unwrap();
                assert_eq!(t.access_token.len(), 256 * 1024);
                assert!(t.access_token.chars().all(|c| c == first), "mixed contents");
            }
        })
    };
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    // No temp file is left behind.
    let leftovers: Vec<_> = std::fs::read_dir(store.dir()).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().contains(".tmp")).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
