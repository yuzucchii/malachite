//! `Managed::sync_file`: every row of the §11.1 decision table.

use mlc_release::ReleaseError;
use mlc_release::managed::{Managed, ManagedOutcome};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

const V1: &str = "# routing\nalpha = 1\n\n[models]\nfast = \"a\"\n\n[limits]\nmax = 10\n\n[tail]\nend = true\n";

struct Fx {
    home: tempfile::TempDir,
    m: Managed,
    target: PathBuf,
}

fn fx() -> Fx {
    let home = tempfile::tempdir().expect("tempdir");
    let m = Managed::new(home.path());
    let target = home.path().join("cfg").join("routing.toml");
    Fx { home, m, target }
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).expect("read")
}

fn base(f: &Fx, rel: &str) -> Option<String> {
    fs::read_to_string(f.m.base_dir().join(rel)).ok()
}

#[test]
fn missing_target_is_installed_and_the_base_recorded() {
    let f = fx();
    assert_eq!(f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect("sync"), ManagedOutcome::Installed);
    assert_eq!(read(&f.target), V1);
    assert_eq!(base(&f, "routing.toml").as_deref(), Some(V1));
    assert_eq!(f.m.base_dir(), f.home.path().join("defaults-base"));
}

#[test]
fn target_equal_to_the_new_default_records_the_base() {
    let f = fx();
    fs::create_dir_all(f.target.parent().expect("p")).expect("mkdir");
    fs::write(&f.target, V1).expect("write");
    assert_eq!(f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect("sync"), ManagedOutcome::Unchanged);
    assert_eq!(base(&f, "routing.toml").as_deref(), Some(V1), "a file written by an older Malachite becomes managed");
    // ... and the next release then updates it cleanly.
    let v2 = V1.replace("max = 10", "max = 20");
    assert_eq!(f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).expect("sync"), ManagedOutcome::Updated);
    assert_eq!(read(&f.target), v2);
}

#[test]
fn an_unedited_file_is_replaced() {
    let f = fx();
    f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect("install");
    let v2 = V1.replace("fast = \"a\"", "fast = \"b\"");
    assert_eq!(f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).expect("sync"), ManagedOutcome::Updated);
    assert_eq!(read(&f.target), v2);
    assert_eq!(base(&f, "routing.toml").as_deref(), Some(v2.as_str()));
}

#[test]
fn user_and_upstream_edits_in_different_regions_merge() {
    let f = fx();
    f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect("install");
    let mine = V1.replace("alpha = 1", "alpha = 1\nmine = true");
    fs::write(&f.target, &mine).expect("edit");
    let v2 = V1.replace("max = 10", "max = 99");
    assert_eq!(f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).expect("sync"), ManagedOutcome::Merged);
    let merged = read(&f.target);
    assert!(merged.contains("mine = true") && merged.contains("max = 99") && !merged.contains("max = 10"), "{merged}");
    assert_eq!(base(&f, "routing.toml").as_deref(), Some(v2.as_str()), "the base moves to the new default");
    assert!(!f.target.with_file_name("routing.toml.new").exists());
    // A merged file stays quiet on the next run with the same default.
    assert_eq!(f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).expect("sync"), ManagedOutcome::Unchanged);
    assert_eq!(read(&f.target), merged);
    // And the user's lines survive a third release that touches yet another region.
    let v3 = v2.replace("end = true", "end = false");
    assert_eq!(f.m.sync_file("routing.toml", &f.target, v3.as_bytes()).expect("sync"), ManagedOutcome::Merged);
    let merged3 = read(&f.target);
    assert!(merged3.contains("mine = true") && merged3.contains("max = 99") && merged3.contains("end = false"), "{merged3}");
}

#[test]
fn a_user_edit_that_upstream_already_contains_merges_to_the_same_text() {
    let f = fx();
    f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect("install");
    let v2 = V1.replace("max = 10", "max = 20");
    fs::write(&f.target, &v2).expect("the user made the same change");
    assert_eq!(f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).expect("sync"), ManagedOutcome::Unchanged);
    assert_eq!(read(&f.target), v2);
    assert_eq!(base(&f, "routing.toml").as_deref(), Some(v2.as_str()));
}

#[test]
fn a_same_line_conflict_leaves_the_file_and_writes_dot_new() {
    let f = fx();
    f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect("install");
    let mine = V1.replace("max = 10", "max = 1000");
    fs::write(&f.target, &mine).expect("edit");
    let v2 = V1.replace("max = 10", "max = 20");
    let out = f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).expect("sync");
    let new_path = f.target.with_file_name("routing.toml.new");
    assert_eq!(out, ManagedOutcome::Conflict { new_path: new_path.clone() });
    assert_eq!(read(&f.target), mine, "the user's file is untouched");
    assert_eq!(read(&new_path), v2, "the new default is next to it");
    assert_eq!(base(&f, "routing.toml").as_deref(), Some(V1), "nothing is recorded on a conflict");
    // Re-running is idempotent: same outcome, same files.
    assert_eq!(f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).expect("sync"), ManagedOutcome::Conflict { new_path: new_path.clone() });
    assert_eq!(read(&f.target), mine);
    assert_eq!(read(&new_path), v2);
    // After the user resolves it by hand (taking the new default) the next run settles.
    fs::write(&f.target, &v2).expect("resolve");
    assert_eq!(f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).expect("sync"), ManagedOutcome::Unchanged);
    assert_eq!(base(&f, "routing.toml").as_deref(), Some(v2.as_str()));
}

#[test]
fn a_file_without_a_recorded_base_that_differs_is_a_conflict_and_never_overwritten() {
    let f = fx();
    fs::create_dir_all(f.target.parent().expect("p")).expect("mkdir");
    fs::write(&f.target, "written by an older Malachite, maybe edited\n").expect("write");
    let out = f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect("sync");
    let new_path = f.target.with_file_name("routing.toml.new");
    assert_eq!(out, ManagedOutcome::Conflict { new_path: new_path.clone() });
    assert_eq!(read(&f.target), "written by an older Malachite, maybe edited\n");
    assert_eq!(read(&new_path), V1);
    assert_eq!(base(&f, "routing.toml"), None, "no base is invented");
}

#[test]
fn non_utf8_content_cannot_be_merged_and_is_a_conflict() {
    let f = fx();
    f.m.sync_file("blob.bin", &f.target, &[0, 1, 2, 3]).expect("install");
    fs::write(&f.target, [0, 1, 2, 3, 0xff, 0xfe]).expect("edit");
    let out = f.m.sync_file("blob.bin", &f.target, &[0, 1, 2, 9]).expect("sync");
    assert!(matches!(out, ManagedOutcome::Conflict { .. }), "{out:?}");
    assert_eq!(fs::read(&f.target).expect("read"), [0, 1, 2, 3, 0xff, 0xfe]);
}

#[test]
fn mode_is_preserved_on_update_and_merge() {
    let f = fx();
    f.m.sync_file("run.sh", &f.target, b"#!/bin/sh\necho 1\n\n\n\necho tail\n").expect("install");
    fs::set_permissions(&f.target, fs::Permissions::from_mode(0o755)).expect("chmod");
    assert_eq!(f.m.sync_file("run.sh", &f.target, b"#!/bin/sh\necho 2\n\n\n\necho tail\n").expect("sync"), ManagedOutcome::Updated);
    assert_eq!(fs::metadata(&f.target).expect("md").permissions().mode() & 0o7777, 0o755);
    fs::write(&f.target, "#!/bin/sh\necho 2\n\n\n\necho tail\necho mine\n").expect("edit");
    fs::set_permissions(&f.target, fs::Permissions::from_mode(0o750)).expect("chmod");
    assert_eq!(f.m.sync_file("run.sh", &f.target, b"#!/bin/sh\necho 3\n\n\n\necho tail\n").expect("sync"), ManagedOutcome::Merged);
    assert_eq!(fs::metadata(&f.target).expect("md").permissions().mode() & 0o7777, 0o750);
    assert!(read(&f.target).contains("echo mine") && read(&f.target).contains("echo 3"));
    // A read-only target (0444) is still replaced atomically and stays read-only.
    fs::set_permissions(&f.target, fs::Permissions::from_mode(0o444)).expect("chmod");
    fs::write(f.m.base_dir().join("run.sh"), read(&f.target)).expect("base = target");
    assert_eq!(f.m.sync_file("run.sh", &f.target, b"new\n").expect("sync"), ManagedOutcome::Updated);
    assert_eq!(fs::metadata(&f.target).expect("md").permissions().mode() & 0o7777, 0o444);
    // Fresh installs are 0644.
    let t2 = f.home.path().join("fresh.toml");
    f.m.sync_file("fresh.toml", &t2, b"x").expect("install");
    assert_eq!(fs::metadata(&t2).expect("md").permissions().mode() & 0o7777, 0o644);
}

#[test]
fn a_symlink_target_is_refused_and_the_link_is_not_written_through() {
    let f = fx();
    let real = f.home.path().join("real.toml");
    fs::write(&real, "precious\n").expect("write");
    fs::create_dir_all(f.target.parent().expect("p")).expect("mkdir");
    symlink(&real, &f.target).expect("symlink");
    let err = f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect_err("refused");
    assert!(err.to_string().contains("symlink"), "{err}");
    assert_eq!(read(&real), "precious\n");
    // Dangling too, and a directory.
    let dangling = f.home.path().join("dangling.toml");
    symlink(f.home.path().join("nowhere"), &dangling).expect("symlink");
    assert!(f.m.sync_file("d.toml", &dangling, b"x").is_err());
    assert!(!f.home.path().join("nowhere").exists());
    let dir = f.home.path().join("adir");
    fs::create_dir(&dir).expect("mkdir");
    assert!(f.m.sync_file("adir", &dir, b"x").is_err());
}

#[test]
fn a_symlinked_base_is_refused() {
    let f = fx();
    fs::create_dir_all(f.m.base_dir()).expect("mkdir");
    let elsewhere = f.home.path().join("elsewhere");
    fs::write(&elsewhere, V1).expect("write");
    symlink(&elsewhere, f.m.base_dir().join("routing.toml")).expect("symlink");
    fs::create_dir_all(f.target.parent().expect("p")).expect("mkdir");
    fs::write(&f.target, V1).expect("write");
    let v2 = V1.replace("max = 10", "max = 20");
    assert!(f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).is_err());
    assert_eq!(read(&f.target), V1);
    assert_eq!(read(&elsewhere), V1, "not written through");
}

#[test]
fn a_dot_new_symlink_is_replaced_not_followed() {
    let f = fx();
    f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect("install");
    fs::write(&f.target, V1.replace("max = 10", "max = 1000")).expect("edit");
    let victim = f.home.path().join("victim");
    fs::write(&victim, "victim").expect("write");
    let new_path = f.target.with_file_name("routing.toml.new");
    symlink(&victim, &new_path).expect("symlink");
    let v2 = V1.replace("max = 10", "max = 20");
    assert!(matches!(f.m.sync_file("routing.toml", &f.target, v2.as_bytes()).expect("sync"), ManagedOutcome::Conflict { .. }));
    assert_eq!(read(&victim), "victim");
    assert_eq!(read(&new_path), v2);
}

#[test]
fn unsafe_rel_names_are_rejected_and_nothing_is_written() {
    let f = fx();
    for bad in ["", "/abs/path", "../escape", "a/../../b", "a//b", "./x", "a/./b", "has space", "tab\t", "nul\0byte", "semi;colon", "é", &"x".repeat(300)] {
        let err = f.m.sync_file(bad, &f.target, b"x").expect_err(bad);
        assert!(matches!(err, ReleaseError::BadPath(_)), "{bad:?}: {err}");
    }
    assert!(!f.target.exists());
    assert!(!f.m.base_dir().exists(), "no base directory was created for a rejected name");
    assert!(!f.home.path().join("escape").exists());
}

#[test]
fn nested_rel_names_create_their_base_directories() {
    let f = fx();
    let t = f.home.path().join("agents").join("chordinator.md");
    assert_eq!(f.m.sync_file("agents/chordinator.md", &t, b"# agent\n").expect("sync"), ManagedOutcome::Installed);
    assert_eq!(base(&f, "agents/chordinator.md").as_deref(), Some("# agent\n"));
    assert_eq!(read(&t), "# agent\n");
}

#[test]
fn no_temporary_files_are_left_behind() {
    let f = fx();
    f.m.sync_file("routing.toml", &f.target, V1.as_bytes()).expect("install");
    fs::write(&f.target, V1.replace("alpha = 1", "alpha = 2")).expect("edit");
    f.m.sync_file("routing.toml", &f.target, V1.replace("max = 10", "max = 11").as_bytes()).expect("merge");
    for dir in [f.target.parent().expect("p"), f.m.base_dir()] {
        let names: Vec<String> = fs::read_dir(dir).expect("rd").flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(names.iter().all(|n| !n.contains("tmp")), "{names:?}");
    }
}

#[test]
fn an_oversized_target_is_refused_not_read() {
    let f = fx();
    fs::create_dir_all(f.target.parent().expect("p")).expect("mkdir");
    let big = fs::File::create(&f.target).expect("create");
    big.set_len(64 << 20).expect("sparse");
    assert!(matches!(f.m.sync_file("routing.toml", &f.target, b"x"), Err(ReleaseError::TooLarge { .. })));
}

#[test]
fn the_idempotent_rerun_changes_nothing_in_any_state() {
    let f = fx();
    let v1 = V1.to_owned();
    let v2 = V1.replace("max = 10", "max = 20");
    for (step, text) in [("install", &v1), ("update", &v2)] {
        let first = f.m.sync_file("routing.toml", &f.target, text.as_bytes()).expect(step);
        assert!(matches!(first, ManagedOutcome::Installed | ManagedOutcome::Updated), "{step}: {first:?}");
        assert_eq!(f.m.sync_file("routing.toml", &f.target, text.as_bytes()).expect(step), ManagedOutcome::Unchanged);
        assert_eq!(read(&f.target), *text);
    }
}
