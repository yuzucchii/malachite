//! mlcd raises its limit of open files when it starts (`mlc_daemon::open_files`): the real binary, started with a low one.

/// The log of an mlcd that was started with these limits. It ends by itself: its data dir is taken.
fn log_with(ulimit: &str) -> String {
    let home = tempfile::Builder::new().prefix("mlcfiles").tempdir().unwrap();
    let lock = std::fs::File::create(home.path().join(mlc_daemon::LOCK_FILE)).unwrap();
    lock.try_lock().unwrap();
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("{ulimit} && exec \"$0\" --log info"), env!("CARGO_BIN_EXE_mlcd")])
        .env("MLC_HOME", home.path())
        .env("HOME", home.path())
        .env("MLC_SOCKET", home.path().join("never.sock"))
        .env("MLC_SUBZERO", "inproc")
        .output()
        .unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("another mlcd is running"), "{out:?}");
    std::fs::read_to_string(home.path().join("mlcd.log")).unwrap()
}

#[test]
fn a_low_limit_is_raised_as_far_as_it_goes() {
    let log = log_with("ulimit -S -n 256");
    assert!(log.contains("open files: the limit was raised from 256 to "), "{log}");
    // The hard limit is respected, and nothing fails over it.
    let log = log_with("ulimit -S -n 256 && ulimit -H -n 700");
    assert!(log.contains("open files: the limit was raised from 256 to 700"), "{log}");
    let log = log_with("ulimit -S -n 300 && ulimit -H -n 300");
    assert!(log.contains("open files: the limit is 300"), "{log}");
}
