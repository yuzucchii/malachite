//! Shared fixtures for the `layout_*` tests: fake releases built in a temp home.
#![allow(dead_code)]

use mlc_release::layout::{Releases, Source, Staging};
use mlc_release::manifest::{Artifact, ArtifactKind, BINARIES, Manifest, ReleaseId, current_platform};
use mlc_release::verify::sha256_hex;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const SIG: &[u8] = br#"{"format":1,"signatures":[]}"#;

pub struct Fx {
    pub home: tempfile::TempDir,
    pub rel: Releases,
}

impl Fx {
    pub fn new() -> Self {
        let home = tempfile::tempdir().expect("tempdir");
        let rel = Releases::new(home.path());
        Fx { home, rel }
    }
}

/// What a staged release is made of: file bytes by manifest path.
pub struct Files {
    pub files: Vec<(String, ArtifactKind, Vec<u8>)>,
}

impl Files {
    /// The five binaries (distinct bytes per `tag`) plus the given assets.
    pub fn new(tag: &str, assets: &[(&str, &[u8])]) -> Self {
        let mut files: Vec<(String, ArtifactKind, Vec<u8>)> =
            BINARIES.iter().map(|n| (format!("bin/{n}"), ArtifactKind::Binary, format!("fake {n} binary {tag}\n").into_bytes())).collect();
        for (p, b) in assets {
            files.push(((*p).to_owned(), ArtifactKind::Asset, b.to_vec()));
        }
        Files { files }
    }

    pub fn manifest(&self, version: &str, commit: &str) -> Manifest {
        let artifacts = self
            .files
            .iter()
            .map(|(path, kind, bytes)| Artifact {
                name: path.strip_prefix("bin/").map(str::to_owned).unwrap_or_else(|| path.clone()),
                kind: *kind,
                path: path.clone(),
                size: bytes.len() as u64,
                sha256: sha256_hex(bytes),
                mode: if *kind == ArtifactKind::Binary { 0o755 } else { 0o644 },
                url: None,
            })
            .collect();
        Manifest {
            format: 1,
            product: "malachite".into(),
            channel: "stable".into(),
            platform: current_platform(),
            version: version.into(),
            commit: commit.into(),
            published_ms: 1_766_000_000_000,
            expires_ms: 1_868_592_000_000,
            api: 1,
            min_peer_api: 1,
            store_schema: 4,
            min_updater: None,
            notes: String::new(),
            artifacts,
        }
    }

    pub fn write_into(&self, dir: &Path) {
        for (path, _, bytes) in &self.files {
            let p = dir.join(path);
            fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            fs::write(&p, bytes).expect("write");
        }
    }
}

pub fn commit_ok(fx: &Fx, version: &str, commit: &str, tag: &str) -> mlc_protocol::subzero::ReleaseInfo {
    let files = Files::new(tag, &[("assets/defaults/widgets/hello.kdl", b"widget { }\n")]);
    let (staging, m, bytes) = stage(fx, &files, version, commit);
    staging.commit(&fx.rel, &m, &bytes, SIG, Source::Signed { keyids: vec!["0123456789abcdef".into()] }).expect("commit")
}

pub fn stage(fx: &Fx, files: &Files, version: &str, commit: &str) -> (Staging, Manifest, Vec<u8>) {
    let m = files.manifest(version, commit);
    let id = m.id().expect("id");
    let staging = fx.rel.begin_staging(&id).expect("begin_staging");
    files.write_into(staging.dir());
    let bytes = serde_json::to_vec_pretty(&m).expect("json");
    (staging, m, bytes)
}

pub fn id(s: &str) -> ReleaseId {
    ReleaseId::parse(s).expect("release id")
}

/// Directory entries of `dir`, sorted.
pub fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    v.sort();
    v
}

pub fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).expect("stat").permissions().mode() & 0o7777
}

/// Make a read-only installed file writable and overwrite it (a test playing the attacker or bit rot).
pub fn force_write(path: &Path, bytes: &[u8]) {
    let parent: PathBuf = path.parent().expect("parent").to_path_buf();
    let pmode = mode(&parent);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).expect("chmod dir");
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).expect("chmod file");
    fs::write(path, bytes).expect("write");
    fs::set_permissions(&parent, fs::Permissions::from_mode(pmode)).expect("chmod dir back");
}
