//! `import_local`: an unsigned local release from a build directory (§4.2).

mod layout_common;
use layout_common::*;
use mlc_protocol::subzero::ReleaseStatus;
use mlc_release::ReleaseError;
use mlc_release::layout::Source;
use mlc_release::manifest::BINARIES;
use mlc_release::verify::sha256_hex;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

/// A fake binary that carries an embedded identity the way `embed_build_info!` writes it.
fn blob(component: &str, version: &str, commit: &str) -> Vec<u8> {
    format!(
        "garbage before\0{}{{\"product\":\"malachite\",\"component\":\"{component}\",\"version\":\"{version}\",\"commit\":\"{commit}\",\"channel\":\"dev\",\"api\":3,\"min_peer_api\":2}}{}\0padding after {component}\n",
        mlc_protocol::build::BLOB_START,
        mlc_protocol::build::BLOB_END
    )
    .into_bytes()
}

fn build_dir(dir: &Path, version: &str, commit: &str, salt: &str) {
    fs::create_dir_all(dir).expect("mkdir");
    for n in BINARIES {
        let mut b = blob(n, version, commit);
        b.extend_from_slice(salt.as_bytes());
        fs::write(dir.join(n), b).expect("write");
    }
}

fn dev_id(version: &str, dir: &Path) -> String {
    let shas: Vec<(String, String)> = mlc_release::manifest::BINARIES.iter().map(|n| (n.to_string(), sha256_hex(&fs::read(dir.join(n)).expect("read")))).collect();
    format!("{version}+dev{}", mlc_release::layout::local_digest12(shas.iter().map(|(n, s)| (n.as_str(), s.as_str()))))
}

#[test]
fn imports_a_build_directory_as_an_unsigned_local_release() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    let info = fx.rel.import_local(src.path()).expect("import");
    let want = dev_id("0.7.3", src.path());
    assert_eq!(info.id, want);
    assert_eq!((info.version.as_str(), info.commit.as_str(), info.channel.as_str()), ("0.7.3", "abcdef123456", "dev"));
    assert_eq!((info.api, info.store_schema), (3, 0));
    assert!(!info.signed && !info.active);
    assert_eq!(info.status, ReleaseStatus::Staged);

    let dir = fx.rel.dir(&id(&want));
    assert!(!dir.join("release.json.sig").exists(), "a local release has no signature file");
    assert!(dir.join("release.json").is_file());
    let meta: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).expect("read")).expect("json");
    assert!(meta["source"]["local"]["dir"].as_str().is_some_and(|d| d.contains(src.path().file_name().and_then(|n| n.to_str()).unwrap_or("?"))), "{meta}");
    for n in BINARIES {
        assert_eq!(mode(&dir.join("bin").join(n)), 0o555);
        assert_eq!(fs::read(dir.join("bin").join(n)).expect("read"), fs::read(src.path().join(n)).expect("read"), "{n}");
    }
    let m: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("release.json")).expect("read")).expect("json");
    assert_eq!(m["channel"], "dev");
    fx.rel.reverify(&id(&want)).expect("reverify");
    assert_eq!(fx.rel.list().expect("list").len(), 1);
    // Usable as current like any other release.
    fx.rel.switch_current(&id(&want)).expect("switch");
    assert!(fx.rel.bin_dir(&id(&want)).join("mlcd").is_file());
}

#[test]
fn importing_the_same_build_twice_is_a_no_op() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    let first = fx.rel.import_local(src.path()).expect("import");
    fx.rel.set_status(&id(&first.id), ReleaseStatus::Good).expect("status");
    let second = fx.rel.import_local(src.path()).expect("import again");
    assert_eq!(second.id, first.id);
    assert_eq!(second.status, ReleaseStatus::Good, "kept as installed");
    assert_eq!(fx.rel.list().expect("list").len(), 1);
    assert!(names(fx.rel.root()).iter().all(|n| !n.starts_with(".staging")));
}

#[test]
fn any_rebuilt_binary_is_a_new_release() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    let first = fx.rel.import_local(src.path()).expect("import");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s2");
    let second = fx.rel.import_local(src.path()).expect("import rebuilt");
    assert_ne!(first.id, second.id);
    assert_eq!(fx.rel.list().expect("list").len(), 2);
    // Only `mlc` (or the UI) changed: the id covers every binary, so it is a release of its own and
    // `mlc update install-local` works after rebuilding just the CLI or the GUI.
    let mut b = blob("mlc", "0.7.3", "abcdef123456");
    b.extend_from_slice(b"changed");
    fs::write(src.path().join("mlc"), b).expect("write");
    let third = fx.rel.import_local(src.path()).expect("import with only mlc changed");
    assert_ne!(third.id, second.id);
    assert_eq!(fx.rel.list().expect("list").len(), 3);
    assert!(names(fx.rel.root()).iter().all(|n| !n.starts_with(".staging")));
}

#[test]
fn without_an_embedded_identity_the_crates_version_is_used_and_the_notes_say_so() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    for n in BINARIES {
        fs::write(src.path().join(n), format!("plain {n}")).expect("write");
    }
    let info = fx.rel.import_local(src.path()).expect("import");
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert!(info.id.starts_with(&format!("{}+dev", env!("CARGO_PKG_VERSION"))), "{}", info.id);
    assert_eq!(info.api, mlc_protocol::build::API_LEVEL);
    assert_eq!(info.commit.len(), 12, "the digest prefix stands in for the commit: {}", info.commit);
    let m: serde_json::Value = serde_json::from_slice(&fs::read(fx.rel.dir(&id(&info.id)).join("release.json")).expect("read")).expect("json");
    let notes = m["notes"].as_str().unwrap_or_default();
    assert!(notes.contains("no embedded build identity") && notes.contains(env!("CARGO_PKG_VERSION")), "{notes}");
}

#[test]
fn an_embedded_commit_of_unknown_is_replaced_by_the_digest() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "unknown", "s1");
    let info = fx.rel.import_local(src.path()).expect("import");
    assert!(info.commit.bytes().all(|b| b.is_ascii_hexdigit()) && info.commit.len() == 12, "{}", info.commit);
}

#[test]
fn refuses_a_missing_binary() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    fs::remove_file(src.path().join("subzero")).expect("rm");
    assert!(fx.rel.import_local(src.path()).is_err());
    assert!(fx.rel.import_local(&src.path().join("does-not-exist")).is_err());
    assert_eq!(names(fx.rel.root()), Vec::<String>::new(), "nothing was installed or left behind");
}

#[test]
fn refuses_a_symlink_as_an_input_file() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    let real = src.path().join("real-mlc");
    fs::rename(src.path().join("mlc"), &real).expect("mv");
    symlink(&real, src.path().join("mlc")).expect("symlink");
    let err = fx.rel.import_local(src.path()).expect_err("refused");
    assert!(err.to_string().contains("symlink"), "{err}");
    assert_eq!(names(fx.rel.root()), Vec::<String>::new());
}

#[test]
fn refuses_a_directory_or_a_dangling_link_in_place_of_a_binary() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    fs::remove_file(src.path().join("malachite")).expect("rm");
    fs::create_dir(src.path().join("malachite")).expect("mkdir");
    assert!(fx.rel.import_local(src.path()).is_err());
    fs::remove_dir(src.path().join("malachite")).expect("rmdir");
    symlink("/nonexistent/target", src.path().join("malachite")).expect("symlink");
    assert!(fx.rel.import_local(src.path()).is_err());
}

#[test]
fn a_symlinked_build_directory_itself_is_fine_but_its_files_must_be_plain() {
    // target/release is often reached through a link; only the five input files are held to "no symlinks".
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(&src.path().join("real"), "0.7.3", "abcdef123456", "s1");
    symlink(src.path().join("real"), src.path().join("release")).expect("symlink");
    fx.rel.import_local(&src.path().join("release")).expect("import through a linked directory");
}

#[test]
fn refuses_binaries_that_identify_as_different_versions_or_components() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    // `mlc` is really from another build.
    fs::write(src.path().join("mlc"), blob("mlc", "0.6.0", "abcdef123456")).expect("write");
    let err = fx.rel.import_local(src.path()).expect_err("inconsistent");
    assert!(matches!(err, ReleaseError::ArtifactMismatch { ref name, .. } if name == "mlc"), "{err}");
    // A binary dropped into the wrong slot.
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    fs::write(src.path().join("mlc"), blob("mlcd", "0.7.3", "abcdef123456")).expect("write");
    assert!(fx.rel.import_local(src.path()).is_err());
    assert_eq!(names(fx.rel.root()), Vec::<String>::new());
}

#[test]
fn only_the_local_source_can_be_unsigned() {
    // Source is data in meta.json; make sure a Local one round-trips and a Signed one is not confused with it.
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    let local = fx.rel.import_local(src.path()).expect("import");
    let signed = commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    assert!(!local.signed && signed.signed);
    let meta: mlc_release::layout::ReleaseMeta = serde_json::from_slice(&fs::read(fx.rel.dir(&id(&local.id)).join("meta.json")).expect("read")).expect("json");
    assert!(matches!(meta.source, Source::Local { .. }));
}

#[test]
fn importing_the_same_build_again_repairs_a_damaged_release() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    let info = fx.rel.import_local(src.path()).expect("import");
    let id = id(&info.id);
    fx.rel.reverify(&id).expect("clean");

    // Bit rot (or anything else with the user's rights): one installed binary no longer matches.
    force_write(&fx.rel.dir(&id).join("bin/mlcd"), b"rotten");
    assert!(fx.rel.reverify(&id).is_err(), "precondition: the installed copy is damaged");

    // The source build is intact: installing it again must leave an intact, activatable release.
    let again = fx.rel.import_local(src.path()).expect("re-import");
    assert_eq!(again.id, info.id);
    fx.rel.reverify(&id).expect("the re-import replaced the damaged files");
    assert!(!names(fx.rel.root()).iter().any(|n| n.starts_with('.') && n != ".lock"), "no leftovers: {:?}", names(fx.rel.root()));

    // An intact release is simply handed back (and keeps its history).
    fx.rel.set_status(&id, ReleaseStatus::Good).expect("status");
    assert_eq!(fx.rel.import_local(src.path()).expect("again").status, ReleaseStatus::Good);
}

#[test]
fn a_damaged_release_that_is_current_is_not_replaced_under_its_processes() {
    let fx = Fx::new();
    let src = tempfile::tempdir().expect("tempdir");
    build_dir(src.path(), "0.7.3", "abcdef123456", "s1");
    let info = fx.rel.import_local(src.path()).expect("import");
    let id = id(&info.id);
    fx.rel.switch_current(&id).expect("switch");
    force_write(&fx.rel.dir(&id).join("bin/mlcd"), b"rotten");
    assert!(fx.rel.import_local(src.path()).is_err());
    assert!(fx.rel.remove(&id).is_err());
    assert_eq!(fs::read(fx.rel.dir(&id).join("bin/mlcd")).expect("read"), b"rotten");
}
