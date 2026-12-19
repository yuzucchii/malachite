//! Adversarial review 4: `mlc-release manifest --reuse` (what `script/release.sh --reissue` uses) is a signing
//! oracle for whatever sits in the published tree.
//!
//! A re-issue is supposed to change only the dates (docs/RELEASING.md 5: "A re-issue changes only dates"). The
//! tool takes notes, schema and min_updater from the previous manifest but hashes whatever files are in
//! `--bin-dir` today and never compares them with the digests the previous (signed) manifest vouches for.
//! If the feed tree was altered after publication (the very scenario of RELEASING.md 8.1: a hijacked host), the
//! maintainer's re-issue signs the altered binaries with the offline-protected key and fresh dates.
#![cfg(feature = "sign")]

mod tool_support;

use serde_json::Value;
use std::path::Path;
use std::process::Command;
use tool_support::*;

fn run(home: &Path, args: &[&str]) -> (i32, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_mlc-release"))
        .args(args)
        .env("MLC_HOME", home.join("home"))
        .env("MLC_NO_AUTOSTART", "1")
        .output()
        .unwrap();
    (o.status.code().unwrap_or(-1), format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn a_reissue_must_refuse_files_that_differ_from_the_previously_signed_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let (bin, out) = (tmp.path().join("bin"), tmp.path().join("feed"));
    write_bins(&bin, &Ident::stable());

    // The original release: built, manifest written (this is what was signed and published).
    let (code, text) = run(tmp.path(), &["manifest", "--bin-dir", p(&bin), "--channel", "stable", "--platform", "macos-aarch64", "--store-schema", "4", "-o", p(&out)]);
    assert_eq!(code, 0, "{text}");
    let published = std::fs::read(out.join("release.json")).unwrap();
    let published_json: Value = serde_json::from_slice(&published).unwrap();
    let kept = tmp.path().join("previous-release.json");
    std::fs::write(&kept, &published).unwrap();

    // Later the published tree is tampered with: mlcd is replaced (same identity blob, same version).
    std::fs::write(bin.join("mlcd"), binary_bytes("mlcd", &Ident::stable(), "TAMPERED-AFTER-PUBLICATION")).unwrap();

    // The maintainer re-issues, exactly like script/release.sh --reissue does.
    let (code, text) = run(
        tmp.path(),
        &["manifest", "--bin-dir", p(&bin), "--channel", "stable", "--platform", "macos-aarch64", "--reuse", p(&kept), "-o", p(&out), "--published-ms", "1900000000000"],
    );
    let new_json: Value = serde_json::from_slice(&std::fs::read(out.join("release.json")).unwrap()).unwrap();
    let digest = |v: &Value| v["artifacts"].as_array().unwrap().iter().find(|a| a["name"] == "mlcd").unwrap()["sha256"].clone();
    assert!(
        code != 0 && digest(&new_json) == digest(&published_json),
        "the re-issue exited {code} and wrote a manifest whose mlcd digest is {} instead of the signed {}: a re-issue must \
         refuse binaries that differ from the previous manifest ({text})",
        digest(&new_json),
        digest(&published_json)
    );
}
