//! Separate test binary: mutates the process environment (`MLC_HOME`).

#[test]
fn open_default_uses_mlc_home() {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: this test binary contains a single test, so no other thread reads the env.
    unsafe { std::env::set_var("MLC_HOME", dir.path()) };
    let store = mlc_store::Store::open_default().unwrap();
    assert_eq!(store.path(), mlc_protocol::paths::db_path());
    assert!(store.path().starts_with(dir.path()));
    assert!(dir.path().join("malachite.db").exists());
}
