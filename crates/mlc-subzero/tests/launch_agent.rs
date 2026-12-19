//! `subzero install` must write the STABLE `releases/current/bin/subzero` path into the LaunchAgent
//! when it is run from inside a release (docs/specs/updates.md §7.9), never a versioned `releases/<id>/bin`
//! path that `prune` deletes after two more activations (then launchd cannot start sub-zero at all: no
//! sub-zero, no mlcd, no UI).
//!
//! `releases::launch_agent_binary` implements that rule; `install()` in `main.rs` must hand the path it
//! returns (not `current_exe().canonicalize()`) to `launchd::install`. `install()` writes the real
//! `~/Library/LaunchAgents` plist and bootstraps launchd, so it cannot be run from a test; the wiring is checked
//! on the source and the helper's own behaviour is shown on a temp dir.

use std::path::PathBuf;

#[test]
fn the_helper_would_pick_the_stable_path_for_an_exe_inside_a_release() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let id = "1.0.0+aaaaaaaaaaaa";
    let bin = home.join("releases").join(id).join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("subzero"), b"x").unwrap();
    std::os::unix::fs::symlink(id, home.join("releases/current")).unwrap();
    // `current_exe().canonicalize()` of a subzero started through `releases/current/bin/subzero`:
    let canonical = bin.join("subzero");
    assert_eq!(mlc_subzero::releases::launch_agent_binary(&home, &canonical), home.join("releases/current/bin/subzero"));
}

#[test]
fn install_uses_the_stable_path() {
    let main_rs: PathBuf = [env!("CARGO_MANIFEST_DIR"), "src", "main.rs"].iter().collect();
    let src = std::fs::read_to_string(&main_rs).unwrap();
    let install = src.split("fn install(").nth(1).and_then(|rest| rest.split("\nfn ").next()).expect("fn install in main.rs");
    let wired = install.find("launch_agent_binary").expect("install() must call releases::launch_agent_binary");
    let installs = install.find("launchd::install(").expect("install() calls launchd::install");
    assert!(wired < installs, "the stable path must be chosen before the plist is written");
}
