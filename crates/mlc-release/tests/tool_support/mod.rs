//! Shared fixtures of the `tool_*` tests (work package I): fake release binaries that carry a build-identity
//! blob exactly like the real ones, and assets.
#![allow(dead_code)]

use mlc_protocol::build::{BLOB_END, BLOB_START};
use mlc_release::manifest::BINARIES;
use std::path::{Path, PathBuf};

/// What a fake binary says about itself.
#[derive(Clone, Debug)]
pub struct Ident {
    pub version: String,
    pub commit: String,
    pub channel: String,
    pub api: u32,
    pub min_peer_api: u32,
}

impl Ident {
    pub fn stable() -> Self {
        Ident { version: "0.3.0".into(), commit: "a1b2c3d4e5f6".into(), channel: "stable".into(), api: 3, min_peer_api: 2 }
    }
}

/// The bytes of a fake binary: padding, the identity blob, more padding, `salt` to make files differ.
pub fn binary_bytes(component: &str, id: &Ident, salt: &str) -> Vec<u8> {
    let json = format!(
        "{{\"product\":\"malachite\",\"component\":\"{component}\",\"version\":\"{}\",\"commit\":\"{}\",\"channel\":\"{}\",\"api\":{},\"min_peer_api\":{}}}",
        id.version, id.commit, id.channel, id.api, id.min_peer_api
    );
    let mut out = vec![0xcf, 0xfa, 0xed, 0xfe];
    out.extend(std::iter::repeat_n(0u8, 3000));
    out.extend_from_slice(BLOB_START.as_bytes());
    out.extend_from_slice(json.as_bytes());
    out.extend_from_slice(BLOB_END.as_bytes());
    out.extend(std::iter::repeat_n(7u8, 5000));
    out.extend_from_slice(salt.as_bytes());
    out
}

/// A binary without any identity.
pub fn anonymous_bytes() -> Vec<u8> {
    vec![0x42; 9000]
}

pub fn write_bin(dir: &Path, component: &str, id: &Ident) -> PathBuf {
    let path = dir.join(component);
    std::fs::write(&path, binary_bytes(component, id, component)).unwrap();
    path
}

/// A bin dir with all five binaries of `id`.
pub fn write_bins(dir: &Path, id: &Ident) {
    std::fs::create_dir_all(dir).unwrap();
    for name in BINARIES {
        write_bin(dir, name, id);
    }
}

/// An assets dir with two nested files, and a `.DS_Store` that must be skipped.
pub fn write_assets(dir: &Path) {
    std::fs::create_dir_all(dir.join("defaults/widgets")).unwrap();
    std::fs::write(dir.join("defaults/widgets/hello.kdl"), b"widget \"hello\"\n").unwrap();
    std::fs::write(dir.join("defaults/readme.txt"), b"read me\n").unwrap();
    std::fs::write(dir.join(".DS_Store"), b"junk").unwrap();
}

/// The repository's `release/trusted-keys.json` (read-only here: tests only ever write to copies).
pub fn repo_trusted_keys_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/trusted-keys.json")
}
