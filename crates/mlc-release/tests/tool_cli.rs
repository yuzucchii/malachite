//! The `mlc-release` binary end to end (work package I): keygen -> manifest -> sign -> verify through the real
//! executable, the secret key never in its output, refusals and exit codes.
#![cfg(feature = "sign")]

mod tool_support;

use mlc_release::keys::TrustedKeys;
use mlc_release::verify::verify_key_statement;
use serde_json::Value;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tool_support::*;

struct Run {
    code: i32,
    out: String,
    err: String,
}

impl Run {
    fn all(&self) -> String {
        format!("{}\n{}", self.out, self.err)
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {}", self.out))
    }
}

/// Everything runs against temp paths: a temp MLC_HOME, no autostart, no real data dir or socket in reach.
fn run(home: &Path, args: &[&str]) -> Run {
    let o: Output = Command::new(env!("CARGO_BIN_EXE_mlc-release"))
        .args(args)
        .env("MLC_HOME", home.join("home"))
        .env("MLC_SOCKET", home.join("home/test.sock"))
        .env("MLC_NO_AUTOSTART", "1")
        .output()
        .unwrap();
    Run { code: o.status.code().unwrap_or(-1), out: String::from_utf8_lossy(&o.stdout).into_owned(), err: String::from_utf8_lossy(&o.stderr).into_owned() }
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// A temp area: the key set (a copy of the repository's), bin and assets dirs.
struct Env {
    tmp: tempfile::TempDir,
    trusted: PathBuf,
    secret: PathBuf,
    bin: PathBuf,
    assets: PathBuf,
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let trusted = tmp.path().join("trusted-keys.json");
        std::fs::copy(repo_trusted_keys_path(), &trusted).unwrap();
        let (bin, assets) = (tmp.path().join("bin"), tmp.path().join("assets"));
        write_bins(&bin, &Ident::stable());
        write_assets(&assets);
        Env { secret: tmp.path().join("keys/release.key"), trusted, bin, assets, tmp }
    }

    fn home(&self) -> &Path {
        self.tmp.path()
    }

    fn keygen(&self) -> Run {
        run(self.home(), &["keygen", "--out", p(&self.secret), "--comment", "test key", "--append-trusted", p(&self.trusted)])
    }

    fn feed(&self) -> PathBuf {
        self.tmp.path().join("feed/stable/macos-aarch64")
    }

    fn manifest(&self, extra: &[&str]) -> Run {
        let feed = self.feed();
        let mut args = vec![
            "manifest",
            "--bin-dir",
            p(&self.bin),
            "--assets-dir",
            p(&self.assets),
            "--channel",
            "stable",
            "--platform",
            "macos-aarch64",
            "--store-schema",
            "4",
            "-o",
            p(&feed),
        ];
        args.extend_from_slice(extra);
        run(self.home(), &args)
    }

    /// Lay the artifact files out as the feed does: files/<version>/{bin,assets}/...
    fn publish_files(&self) {
        let root = self.feed().join("files/0.3.0");
        for name in mlc_release::manifest::BINARIES {
            std::fs::create_dir_all(root.join("bin")).unwrap();
            std::fs::copy(self.bin.join(name), root.join("bin").join(name)).unwrap();
        }
        std::fs::create_dir_all(root.join("assets/defaults/widgets")).unwrap();
        std::fs::copy(self.assets.join("defaults/readme.txt"), root.join("assets/defaults/readme.txt")).unwrap();
        std::fs::copy(self.assets.join("defaults/widgets/hello.kdl"), root.join("assets/defaults/widgets/hello.kdl")).unwrap();
    }

    fn sign(&self) -> Run {
        run(self.home(), &["sign", "--key", p(&self.secret), p(&self.feed().join("release.json"))])
    }

    fn verify(&self, extra: &[&str]) -> Run {
        let feed = self.feed();
        let mut args = vec!["verify", p(&feed), "--trusted", p(&self.trusted)];
        args.extend_from_slice(extra);
        run(self.home(), &args)
    }

    /// keygen, manifest, publish files, sign: a complete verified-able release.
    fn full_release(&self) {
        assert_eq!(self.keygen().code, 0);
        let m = self.manifest(&[]);
        assert_eq!(m.code, 0, "{}", m.all());
        self.publish_files();
        let s = self.sign();
        assert_eq!(s.code, 0, "{}", s.all());
    }
}

fn secret_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap().trim().to_owned()
}

// ───────────────────────────── the round trip ─────────────────────────────

#[test]
fn keygen_manifest_sign_verify_through_the_binary() {
    let env = Env::new();
    let k = env.keygen();
    assert_eq!(k.code, 0, "{}", k.all());
    let secret = secret_text(&env.secret);
    assert!(k.out.contains("keyid:") && k.out.contains("fingerprint:") && k.out.contains("public:"), "{}", k.out);
    assert_eq!(std::fs::metadata(&env.secret).unwrap().mode() & 0o777, 0o600);
    let set = TrustedKeys::parse(&std::fs::read(&env.trusted).unwrap()).unwrap();
    assert_eq!((set.serial, set.keys.len()), (1, 1));
    assert_eq!(set.keys[0].comment, "test key");
    assert!(k.out.contains(&set.keys[0].keyid) && k.out.contains(&set.keys[0].public));

    let m = env.manifest(&["--notes", "hello", "--expires-days", "30", "--min-updater", "0.1.0"]);
    assert_eq!(m.code, 0, "{}", m.all());
    env.publish_files();
    let s = env.sign();
    assert_eq!(s.code, 0, "{}", s.all());
    assert!(s.out.contains(&set.keys[0].keyid));

    let v = env.verify(&[]);
    assert_eq!(v.code, 0, "{}", v.all());
    assert!(v.out.starts_with("OK:") && v.out.contains("0.3.0+a1b2c3d4e5f6") && v.out.contains(&set.keys[0].keyid), "{}", v.out);

    // The manifest says what was asked for.
    let manifest: Value = serde_json::from_slice(&std::fs::read(env.feed().join("release.json")).unwrap()).unwrap();
    assert_eq!(manifest["notes"], "hello");
    assert_eq!(manifest["min_updater"], "0.1.0");
    assert_eq!((manifest["api"].as_u64(), manifest["min_peer_api"].as_u64(), manifest["store_schema"].as_u64()), (Some(3), Some(2), Some(4)));
    assert_eq!(manifest["artifacts"].as_array().unwrap().len(), 7);
    let span = manifest["expires_ms"].as_u64().unwrap() - manifest["published_ms"].as_u64().unwrap();
    assert_eq!(span, 30 * 86_400_000);

    // The secret key is in none of the output of any of these commands.
    for r in [&k, &m, &s, &v] {
        assert!(!r.all().contains(&secret), "the secret key leaked: {}", r.all());
    }
}

#[test]
fn json_output_parses_and_has_no_secret() {
    let env = Env::new();
    let k = run(env.home(), &["keygen", "--out", p(&env.secret), "--append-trusted", p(&env.trusted), "--json"]);
    assert_eq!(k.code, 0, "{}", k.all());
    let kj = k.json();
    assert_eq!(kj["fingerprint"].as_str().unwrap().len(), 64);
    assert_eq!(kj["serial"], 1);
    assert_eq!(kj["trusted_entry"]["alg"], "ed25519");
    let secret = secret_text(&env.secret);
    assert!(!k.all().contains(&secret));

    let m = env.manifest(&["--json"]);
    assert_eq!(m.code, 0, "{}", m.all());
    assert_eq!(m.json()["artifacts"], 7);
    env.publish_files();
    let s = run(env.home(), &["sign", "--key", p(&env.secret), p(&env.feed().join("release.json")), "--json"]);
    assert_eq!(s.code, 0, "{}", s.all());
    assert_eq!(s.json()["keyids"][0], kj["keyid"]);
    let v = env.verify(&["--json"]);
    assert_eq!(v.code, 0, "{}", v.all());
    let vj = v.json();
    assert_eq!((vj["ok"].clone(), vj["artifacts"].clone()), (Value::Bool(true), Value::from(7)));
    assert_eq!(vj["signed_by"][0], kj["keyid"]);
    for r in [&m, &s, &v] {
        assert!(!r.all().contains(&secret));
    }
}

// ───────────────────────────── keygen ─────────────────────────────

#[test]
fn keygen_refuses_to_overwrite_a_key() {
    let env = Env::new();
    assert_eq!(env.keygen().code, 0);
    let before = std::fs::read(&env.secret).unwrap();
    let set_before = std::fs::read(&env.trusted).unwrap();
    let again = env.keygen();
    assert_eq!(again.code, 1);
    assert!(again.err.contains("already exists"), "{}", again.err);
    assert_eq!(std::fs::read(&env.secret).unwrap(), before, "the key is untouched");
    assert_eq!(std::fs::read(&env.trusted).unwrap(), set_before, "no second key was added");
    assert!(!again.all().contains(&secret_text(&env.secret)));
}

#[test]
fn keygen_with_a_bad_key_set_makes_no_orphan_secret() {
    let env = Env::new();
    let missing = env.home().join("nope.json");
    let r = run(env.home(), &["keygen", "--out", p(&env.secret), "--append-trusted", p(&missing)]);
    assert_eq!(r.code, 1);
    assert!(!env.secret.exists(), "no secret was left behind");
    std::fs::write(env.home().join("junk.json"), "[]").unwrap();
    let r = run(env.home(), &["keygen", "--out", p(&env.secret), "--append-trusted", p(&env.home().join("junk.json"))]);
    assert_eq!(r.code, 1);
    assert!(!env.secret.exists());
}

#[test]
fn keygen_without_append_leaves_the_key_sets_alone() {
    let env = Env::new();
    let before = std::fs::read(&env.trusted).unwrap();
    let r = run(env.home(), &["keygen", "--out", p(&env.secret)]);
    assert_eq!(r.code, 0, "{}", r.all());
    assert!(r.out.contains("not added to any key set"), "{}", r.out);
    assert_eq!(std::fs::read(&env.trusted).unwrap(), before);
}

#[test]
fn appending_keys_bumps_the_serial_and_the_repository_file_stays_empty() {
    let repo_before = std::fs::read(repo_trusted_keys_path()).unwrap();
    let env = Env::new();
    assert_eq!(env.keygen().code, 0);
    let second = env.home().join("second.key");
    let r = run(env.home(), &["keygen", "--out", p(&second), "--append-trusted", p(&env.trusted)]);
    assert_eq!(r.code, 0, "{}", r.all());
    let set = TrustedKeys::parse(&std::fs::read(&env.trusted).unwrap()).unwrap();
    assert_eq!((set.serial, set.keys.len()), (2, 2));
    assert_eq!(std::fs::read(repo_trusted_keys_path()).unwrap(), repo_before);
    let repo_set = TrustedKeys::parse(&repo_before).unwrap();
    assert_eq!((repo_set.serial, repo_set.keys.len()), (0, 0), "release/trusted-keys.json stays empty in the repository");
}

// ───────────────────────────── verify refuses ─────────────────────────────

#[test]
fn verify_fails_on_a_tampered_artifact() {
    let env = Env::new();
    env.full_release();
    let victim = env.feed().join("files/0.3.0/bin/mlcd");
    let mut data = std::fs::read(&victim).unwrap();
    let last = data.len() - 1;
    data[last] ^= 0xff;
    std::fs::write(&victim, data).unwrap();
    let v = env.verify(&[]);
    assert_eq!(v.code, 1, "{}", v.all());
    assert!(v.out.starts_with("FAILED:") && v.out.contains("mlcd"), "{}", v.out);
    let j = env.verify(&["--json"]);
    assert_eq!(j.code, 1);
    assert_eq!(j.json()["ok"], false);
    assert_eq!(j.json()["problems"].as_array().unwrap().len(), 1);
}

#[test]
fn verify_fails_on_a_missing_artifact_and_a_symlinked_one() {
    let env = Env::new();
    env.full_release();
    let victim = env.feed().join("files/0.3.0/assets/defaults/readme.txt");
    std::fs::remove_file(&victim).unwrap();
    assert_eq!(env.verify(&[]).code, 1);
    std::os::unix::fs::symlink(env.assets.join("defaults/readme.txt"), &victim).unwrap();
    let v = env.verify(&[]);
    assert_eq!(v.code, 1);
    assert!(v.out.contains("symbolic link"), "{}", v.out);
}

#[test]
fn verify_fails_on_a_tampered_manifest_and_a_wrong_key_set() {
    let env = Env::new();
    env.full_release();
    // A different trusted key set does not verify it.
    let other = Env::new();
    assert_eq!(other.keygen().code, 0);
    let v = run(env.home(), &["verify", p(&env.feed()), "--trusted", p(&other.trusted)]);
    assert_eq!(v.code, 1);
    assert!(v.err.contains("signature verification failed"), "{}", v.err);
    // An empty key set cannot verify anything.
    let empty = Env::new();
    let v = run(env.home(), &["verify", p(&env.feed()), "--trusted", p(&empty.trusted)]);
    assert_eq!(v.code, 1);
    assert!(v.err.contains("no trusted release key"), "{}", v.err);
    // Edit the manifest after signing.
    let path = env.feed().join("release.json");
    let text = std::fs::read_to_string(&path).unwrap().replace("\"hello\"", "\"HELLO\"").replace("0.3.0", "0.3.1");
    std::fs::write(&path, text).unwrap();
    let v = env.verify(&[]);
    assert_eq!(v.code, 1);
    assert!(v.err.contains("signature verification failed"), "{}", v.err);
}

#[test]
fn verify_fails_on_an_expired_manifest_and_wrong_target() {
    let env = Env::new();
    env.full_release();
    let far = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() + 100 * 86_400_000).to_string();
    let v = env.verify(&["--now-ms", &far]);
    assert_eq!(v.code, 1);
    assert!(v.err.contains("expired"), "{}", v.err);
    let v = env.verify(&["--platform", "macos-x86_64"]);
    assert_eq!(v.code, 1);
    assert!(v.err.contains("macos-x86_64"), "{}", v.err);
    let v = env.verify(&["--channel", "beta"]);
    assert_eq!(v.code, 1);
    let v = env.verify(&["--updater-version", "0.0.1"]);
    assert_eq!(v.code, 0, "no min_updater was set in this release: {}", v.all());
}

#[test]
fn verify_enforces_min_updater() {
    let env = Env::new();
    assert_eq!(env.keygen().code, 0);
    assert_eq!(env.manifest(&["--min-updater", "9.0.0"]).code, 0);
    env.publish_files();
    assert_eq!(env.sign().code, 0);
    let v = env.verify(&[]);
    assert_eq!(v.code, 1);
    assert!(v.err.contains("older than the release requires"), "{}", v.err);
    assert_eq!(env.verify(&["--updater-version", "9.0.0"]).code, 0);
}

#[test]
fn verify_without_a_signature_or_manifest_fails_cleanly() {
    let env = Env::new();
    assert_eq!(env.keygen().code, 0);
    assert_eq!(env.manifest(&[]).code, 0);
    let v = env.verify(&[]);
    assert_eq!(v.code, 1);
    assert!(v.err.contains("release.json.sig"), "{}", v.err);
    let v = run(env.home(), &["verify", p(&env.home().join("empty")), "--trusted", p(&env.trusted)]);
    assert_eq!(v.code, 1);
}

#[test]
fn verify_can_check_an_installed_release_layout() {
    // The installed-release layout: release.json, release.json.sig and bin/ + assets/ in one directory.
    let env = Env::new();
    env.full_release();
    let installed = env.home().join("installed");
    std::fs::create_dir_all(&installed).unwrap();
    for f in ["release.json", "release.json.sig"] {
        std::fs::copy(env.feed().join(f), installed.join(f)).unwrap();
    }
    let root = env.feed().join("files/0.3.0");
    let status = Command::new("cp").args(["-R", p(&root.join("bin")), p(&root.join("assets")), p(&installed)]).status().unwrap();
    assert!(status.success());
    let v = run(env.home(), &["verify", p(&installed), "--trusted", p(&env.trusted)]);
    assert_eq!(v.code, 0, "{}", v.all());
}

// ───────────────────────────── manifest refuses ─────────────────────────────

#[test]
fn manifest_refuses_mismatched_or_missing_binaries_and_writes_nothing() {
    let env = Env::new();
    let odd = Ident { version: "0.3.1".into(), ..Ident::stable() };
    write_bin(&env.bin, "mlc", &odd);
    let m = env.manifest(&[]);
    assert_eq!(m.code, 1);
    assert!(m.err.contains("do not belong together") && m.err.contains("version"), "{}", m.err);
    assert!(!env.feed().join("release.json").exists());

    write_bin(&env.bin, "mlc", &Ident::stable());
    std::fs::remove_file(env.bin.join("subzero")).unwrap();
    let m = env.manifest(&[]);
    assert_eq!(m.code, 1);
    assert!(m.err.contains("subzero") && m.err.contains("does not exist"), "{}", m.err);

    // The version the maintainer states must be the one the binaries carry.
    write_bin(&env.bin, "subzero", &Ident::stable());
    let m = env.manifest(&["--version", "0.9.9"]);
    assert_eq!(m.code, 1);
    assert!(m.err.contains("declared as"), "{}", m.err);
    // And so must the channel.
    let m = run(
        env.home(),
        &["manifest", "--bin-dir", p(&env.bin), "--platform", "macos-aarch64", "--channel", "beta", "--store-schema", "4", "-o", p(&env.feed())],
    );
    assert_eq!(m.code, 1);
    assert!(m.err.contains("channel"), "{}", m.err);
    assert!(!env.feed().join("release.json").exists());
}

#[test]
fn manifest_removes_a_stale_signature() {
    let env = Env::new();
    env.full_release();
    assert!(env.feed().join("release.json.sig").exists());
    let m = env.manifest(&["--notes", "changed"]);
    assert_eq!(m.code, 0, "{}", m.all());
    assert!(!env.feed().join("release.json.sig").exists(), "an old signature must not sit next to a new manifest");
    assert!(m.out.contains("removed the old release.json.sig"));
}

#[test]
fn manifest_option_errors() {
    let env = Env::new();
    for extra in [
        &["--expires-days", "0"][..],
        &["--expires-days", "9999"],
        &["--expires-days", "x"],
        &["--notes", "a", "--notes-file", "b"],
        &["--min-updater", "not-semver"],
    ] {
        let m = env.manifest(extra);
        assert_eq!(m.code, 2, "{extra:?}: {}", m.all());
    }
    let m = run(env.home(), &["manifest", "--bin-dir", p(&env.bin), "--channel", "dev", "--store-schema", "4", "-o", p(&env.feed())]);
    assert_eq!(m.code, 2);
    let m = run(env.home(), &["manifest", "--bin-dir", p(&env.bin), "--channel", "stable", "-o", p(&env.feed())]);
    assert_eq!(m.code, 2, "--store-schema is required");
    assert!(!env.feed().join("release.json").exists());
}

#[test]
fn reuse_carries_notes_schema_and_min_updater_into_a_reissue() {
    let env = Env::new();
    assert_eq!(env.manifest(&["--notes", "kept", "--min-updater", "0.2.0"]).code, 0);
    let old = env.feed().join("release.json");
    let kept = env.home().join("old-release.json");
    std::fs::copy(&old, &kept).unwrap();
    // A re-issue: no --store-schema, no notes.
    let feed = env.feed();
    let r = run(env.home(), &["manifest", "--bin-dir", p(&env.bin), "--assets-dir", p(&env.assets), "--channel", "stable", "--platform", "macos-aarch64", "--reuse", p(&kept), "-o", p(&feed), "--published-ms", "1900000000000"]);
    assert_eq!(r.code, 0, "{}", r.all());
    let new: Value = serde_json::from_slice(&std::fs::read(&old).unwrap()).unwrap();
    assert_eq!((new["notes"].as_str(), new["min_updater"].as_str(), new["store_schema"].as_u64()), (Some("kept"), Some("0.2.0"), Some(4)));
    assert_eq!(new["published_ms"], 1_900_000_000_000_u64, "the dates are fresh");
    // Explicit options win.
    let r = run(env.home(), &["manifest", "--bin-dir", p(&env.bin), "--assets-dir", p(&env.assets), "--channel", "stable", "--platform", "macos-aarch64", "--reuse", p(&kept), "--notes", "new", "--store-schema", "5", "-o", p(&feed)]);
    assert_eq!(r.code, 0, "{}", r.all());
    let new: Value = serde_json::from_slice(&std::fs::read(&old).unwrap()).unwrap();
    assert_eq!((new["notes"].as_str(), new["store_schema"].as_u64()), (Some("new"), Some(5)));
    // A broken --reuse file is refused.
    std::fs::write(&kept, "{}").unwrap();
    let r = run(env.home(), &["manifest", "--bin-dir", p(&env.bin), "--channel", "stable", "--reuse", p(&kept), "-o", p(&feed)]);
    assert_eq!(r.code, 1);
}

#[test]
fn manifest_notes_file_is_read() {
    let env = Env::new();
    let notes = env.home().join("notes.md");
    std::fs::write(&notes, "# 0.3.0\n- things\n").unwrap();
    assert_eq!(env.manifest(&["--notes-file", p(&notes)]).code, 0);
    let manifest: Value = serde_json::from_slice(&std::fs::read(env.feed().join("release.json")).unwrap()).unwrap();
    assert_eq!(manifest["notes"], "# 0.3.0\n- things\n");
    std::fs::write(&notes, [0xff, 0xfe]).unwrap();
    assert_eq!(env.manifest(&["--notes-file", p(&notes)]).code, 1);
}

// ───────────────────────────── sign refuses ─────────────────────────────

#[test]
fn sign_refuses_junk_expired_manifests_and_bad_keys() {
    let env = Env::new();
    assert_eq!(env.keygen().code, 0);
    let junk = env.home().join("release.json");
    std::fs::write(&junk, "{\"hello\":1}").unwrap();
    let s = run(env.home(), &["sign", "--key", p(&env.secret), p(&junk)]);
    assert_eq!(s.code, 1);
    assert!(s.err.contains("nothing was signed"), "{}", s.err);
    assert!(!env.home().join("release.json.sig").exists());

    // Expired: published 200 days ago, valid for 45.
    let past = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() - 200 * 86_400_000).to_string();
    assert_eq!(env.manifest(&["--published-ms", &past]).code, 0);
    let s = env.sign();
    assert_eq!(s.code, 1);
    assert!(s.err.contains("expired"), "{}", s.err);
    assert!(!env.feed().join("release.json.sig").exists());

    // A file that is not a key.
    assert_eq!(env.manifest(&[]).code, 0);
    let notkey = env.home().join("notkey");
    std::fs::write(&notkey, "hunter2\n").unwrap();
    let s = run(env.home(), &["sign", "--key", p(&notkey), p(&env.feed().join("release.json"))]);
    assert_eq!(s.code, 1);
    assert!(!s.all().contains("hunter2") && s.err.contains("secret key"), "{}", s.all());
    assert!(!env.feed().join("release.json.sig").exists());

    // No --key at all is a usage error.
    let s = run(env.home(), &["sign", p(&env.feed().join("release.json"))]);
    assert_eq!(s.code, 2);
}

#[test]
fn sign_warns_about_a_world_readable_key_but_signs() {
    let env = Env::new();
    env.full_release();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&env.secret, std::fs::Permissions::from_mode(0o644)).unwrap();
    let s = env.sign();
    assert_eq!(s.code, 0, "{}", s.all());
    assert!(s.err.contains("readable by other users"), "{}", s.err);
}

// ───────────────────────────── rotate ─────────────────────────────

#[test]
fn rotate_produces_a_statement_clients_accept() {
    let env = Env::new();
    assert_eq!(env.keygen().code, 0);
    let current = env.home().join("current.json");
    std::fs::copy(&env.trusted, &current).unwrap();
    // Add the second key to the working copy: this is the new, complete set (serial 2).
    let new_secret = env.home().join("new.key");
    assert_eq!(run(env.home(), &["keygen", "--out", p(&new_secret), "--append-trusted", p(&env.trusted)]).code, 0);
    let out = env.home().join("rot");
    let r = run(env.home(), &["rotate", "--old-key", p(&env.secret), "--keys-file", p(&env.trusted), "--current", p(&current), "-o", p(&out)]);
    assert_eq!(r.code, 0, "{}", r.all());
    assert!(!r.all().contains(&secret_text(&env.secret)));

    let bytes = std::fs::read(out.join("keys.json")).unwrap();
    let sig = std::fs::read(out.join("keys.json.sig")).unwrap();
    let client_view = TrustedKeys::parse(&std::fs::read(&current).unwrap()).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let statement = verify_key_statement(&client_view, &bytes, &sig, now).expect("clients accept it");
    assert_eq!((statement.serial, statement.keys.len()), (2, 2));
    assert_eq!(statement.into_trusted(), TrustedKeys::parse(&std::fs::read(&env.trusted).unwrap()).unwrap());

    // And a release signed by the new key verifies against the rotated set.
    let rotated = env.home().join("rotated.json");
    std::fs::write(&rotated, &bytes).unwrap();
    assert_eq!(run(env.home(), &["manifest", "--bin-dir", p(&env.bin), "--channel", "stable", "--platform", "macos-aarch64", "--store-schema", "4", "-o", p(&env.feed())]).code, 0);
    env.publish_files();
    assert_eq!(run(env.home(), &["sign", "--key", p(&new_secret), p(&env.feed().join("release.json"))]).code, 0);
    let v = run(env.home(), &["verify", p(&env.feed()), "--trusted", p(&rotated)]);
    assert_eq!(v.code, 0, "{}", v.all());
}

#[test]
fn rotate_refuses_a_wrong_signer_a_stale_serial_and_writes_nothing() {
    let env = Env::new();
    assert_eq!(env.keygen().code, 0);
    let current = env.home().join("current.json");
    std::fs::copy(&env.trusted, &current).unwrap();
    let new_secret = env.home().join("new.key");
    assert_eq!(run(env.home(), &["keygen", "--out", p(&new_secret), "--append-trusted", p(&env.trusted)]).code, 0);
    let out = env.home().join("rot");

    // The key given is not in the current set.
    let stranger = env.home().join("stranger.key");
    assert_eq!(run(env.home(), &["keygen", "--out", p(&stranger)]).code, 0);
    let r = run(env.home(), &["rotate", "--old-key", p(&stranger), "--keys-file", p(&env.trusted), "--current", p(&current), "-o", p(&out)]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("would not be accepted"), "{}", r.err);
    assert!(!out.exists() || !out.join("keys.json").exists());

    // The new set is not newer than the one clients have.
    let r = run(env.home(), &["rotate", "--old-key", p(&env.secret), "--keys-file", p(&current), "--current", p(&current), "-o", p(&out)]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("serial"), "{}", r.err);
    assert!(!out.join("keys.json").exists());

    // Without --current the old key alone is the check; the right key passes.
    let r = run(env.home(), &["rotate", "--old-key", p(&env.secret), "--keys-file", p(&env.trusted), "-o", p(&out)]);
    assert_eq!(r.code, 0, "{}", r.all());
}

#[test]
fn rotate_refuses_serial_zero_and_empty_sets() {
    let env = Env::new();
    assert_eq!(env.keygen().code, 0);
    let zero = env.home().join("zero.json");
    std::fs::write(&zero, r#"{"format":1,"serial":0,"threshold":1,"keys":[]}"#).unwrap();
    let r = run(env.home(), &["rotate", "--old-key", p(&env.secret), "--keys-file", p(&zero), "-o", p(&env.home().join("rot"))]);
    assert_eq!(r.code, 1, "{}", r.all());
}

// ───────────────────────────── fingerprint ─────────────────────────────

#[test]
fn fingerprint_shows_what_keygen_printed() {
    let env = Env::new();
    let k = run(env.home(), &["keygen", "--out", p(&env.secret), "--append-trusted", p(&env.trusted), "--json"]);
    let kj = k.json();
    let f = run(env.home(), &["fingerprint", "--trusted", p(&env.trusted), "--json"]);
    assert_eq!(f.code, 0, "{}", f.all());
    let fj = f.json();
    assert_eq!(fj["serial"], 1);
    assert_eq!(fj["keys"][0]["keyid"], kj["keyid"]);
    assert_eq!(fj["keys"][0]["fingerprint"], kj["fingerprint"]);
    assert_eq!(fj["keys"][0]["valid"], true);

    let human = run(env.home(), &["fingerprint", "--trusted", p(&env.trusted)]);
    let fp = kj["fingerprint"].as_str().unwrap();
    let spaced: Vec<&str> = (0..8).map(|i| &fp[i * 8..i * 8 + 8]).collect();
    assert!(human.out.contains(&spaced.join(" ")), "{}", human.out);

    let by_secret = run(env.home(), &["fingerprint", "--key", p(&env.secret), "--json"]);
    assert_eq!(by_secret.code, 0);
    assert_eq!(by_secret.json()["keys"][0]["public"], kj["public"]);
    assert!(!by_secret.all().contains(&secret_text(&env.secret)));
}

#[test]
fn fingerprint_flags_a_malformed_key_and_an_empty_set() {
    let env = Env::new();
    let empty = run(env.home(), &["fingerprint", "--trusted", p(&env.trusted)]);
    assert_eq!(empty.code, 0);
    assert!(empty.out.contains("empty"), "{}", empty.out);
    let bad = env.home().join("bad.json");
    std::fs::write(&bad, r#"{"format":1,"serial":3,"threshold":1,"keys":[{"keyid":"0000000000000000","alg":"ed25519","public":"AAAA"}]}"#).unwrap();
    let r = run(env.home(), &["fingerprint", "--trusted", p(&bad)]);
    assert_eq!(r.code, 0);
    assert!(r.out.contains("MALFORMED"), "{}", r.out);
    assert_eq!(run(env.home(), &["fingerprint", "--trusted", p(&env.home().join("missing"))]).code, 1);
}

// ───────────────────────────── usage ─────────────────────────────

#[test]
fn usage_errors_exit_2_and_help_exits_0() {
    let tmp = tempfile::tempdir().unwrap();
    let h = tmp.path();
    assert_eq!(run(h, &[]).code, 2);
    assert_eq!(run(h, &["frobnicate"]).code, 2);
    for cmd in ["keygen", "manifest", "sign", "verify", "rotate", "fingerprint"] {
        let help = run(h, &[cmd, "--help"]);
        assert_eq!(help.code, 0, "{cmd}: {}", help.all());
        assert!(help.out.contains("mlc-release"), "{cmd}: {}", help.out);
        let help2 = run(h, &["help", cmd]);
        assert_eq!(help2.out, help.out);
        let bad = run(h, &[cmd, "--no-such-flag"]);
        assert_eq!(bad.code, 2, "{cmd}: {}", bad.all());
        assert!(bad.err.contains("unknown option"), "{cmd}: {}", bad.err);
    }
    assert_eq!(run(h, &["keygen"]).code, 2, "--out is required");
    assert_eq!(run(h, &["verify"]).code, 2);
    assert_eq!(run(h, &["--help"]).code, 0);
    assert_eq!(run(h, &["help"]).code, 0);
    assert_eq!(run(h, &["sign", "--key"]).code, 2);
}
