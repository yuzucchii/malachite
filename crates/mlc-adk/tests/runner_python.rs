//! The runner's own Python unit test (`runner/test_malachite_adk_runner.py`) against a stub `google.adk`.
//! Runs only with `MLC_ADK_PYTHON_TESTS=1` (it needs a `python3`, 3.8 or newer; no ADK, no network).

use std::process::Command;

#[test]
fn the_runner_passes_its_python_tests() {
    if std::env::var("MLC_ADK_PYTHON_TESTS").as_deref() != Ok("1") {
        eprintln!("skipped: set MLC_ADK_PYTHON_TESTS=1 to run the runner's Python tests");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let test = concat!(env!("CARGO_MANIFEST_DIR"), "/runner/test_malachite_adk_runner.py");
    let out = Command::new(std::env::var("MLC_ADK_PYTHON").unwrap_or_else(|_| "python3".into()))
        .arg("-I")
        .arg(test)
        .current_dir(home.path())
        .env("MLC_HOME", home.path())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("python3");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "runner tests failed:\n{err}");
    assert!(err.contains("OK"), "{err}");
}
