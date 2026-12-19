//! The pin: a content hash over a canonical walk of a skill tree (docs/specs/skills.md section 3.3).
//!
//! `hash = blake3` over a magic prefix and, for every regular file in byte order of its `/`-separated relative path,
//! the fields `(path, executable flag, content)` where the path and the content are length-prefixed (u64 little
//! endian) and the flag is one byte. Directories are not hashed (the tree is copied without empty ones). Anything but
//! regular files and directories (a symlink, a fifo, a `.git` directory counts as files) makes the tree unpinnable: a
//! shelf tree never has them, so their presence means somebody changed it.

use crate::walk::{open_regular, walk, Kind};
use mlc_protocol::skills::{MAX_FILES, MAX_FILE_BYTES};
use mlc_protocol::SkillFile;
use std::io::{self, Read};
use std::path::Path;

const MAGIC: &[u8] = b"mlc-skill-pin-v1\0";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeSummary {
    /// 64 lowercase hex characters.
    pub hash: String,
    pub files: Vec<SkillFile>,
    pub bytes: u64,
}

fn bad(msg: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, msg.into()) }

/// Hash the tree at `dir`. Errors when the tree holds a symlink or special file, more than twice `MAX_FILES`
/// entries, a file over `MAX_FILE_BYTES`, or a name that is not UTF-8.
pub fn hash_tree(dir: &Path) -> io::Result<TreeSummary> {
    let w = walk(dir, MAX_FILES * 2 + 64, &[])?;
    if w.truncated {
        return Err(bad("the tree has too many entries"));
    }
    let mut h = blake3::Hasher::new();
    h.update(MAGIC);
    let mut files = Vec::new();
    let mut bytes = 0u64;
    for e in &w.entries {
        if !e.name_ok {
            return Err(bad(format!("a name is not valid UTF-8: {}", e.rel)));
        }
        match e.kind {
            Kind::Dir => continue,
            Kind::Symlink => return Err(bad(format!("`{}` is a symlink", e.rel))),
            Kind::Other => return Err(bad(format!("`{}` is not a regular file", e.rel))),
            Kind::File => {}
        }
        if e.size > MAX_FILE_BYTES {
            return Err(bad(format!("`{}` is too large", e.rel)));
        }
        let mut f = open_regular(&dir.join(&e.rel))?;
        h.update(&(e.rel.len() as u64).to_le_bytes());
        h.update(e.rel.as_bytes());
        h.update(&[u8::from(e.executable())]);
        let mut content = Vec::with_capacity(e.size as usize);
        (&mut f).take(MAX_FILE_BYTES + 1).read_to_end(&mut content)?;
        if content.len() as u64 > MAX_FILE_BYTES {
            return Err(bad(format!("`{}` is too large", e.rel)));
        }
        h.update(&(content.len() as u64).to_le_bytes());
        h.update(&content);
        bytes += content.len() as u64;
        files.push(SkillFile { path: e.rel.clone(), size: content.len() as u64, executable: e.executable() });
    }
    Ok(TreeSummary { hash: h.finalize().to_hex().to_string(), files, bytes })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinCheck {
    Match,
    /// The tree reads fine and hashes to something else.
    Mismatch { actual: String },
    /// The tree cannot be hashed at all (missing, a symlink inside, too large): treat as tampered.
    Unreadable(String),
}

impl PinCheck {
    pub fn is_match(&self) -> bool { matches!(self, PinCheck::Match) }
}

/// Recompute the hash of `dir` and compare with the pin `expected` (64 hex characters). Never trusts a prefix: a
/// shortened pin does not match.
pub fn verify_pin(dir: &Path, expected: &str) -> PinCheck {
    match hash_tree(dir) {
        Ok(s) if s.hash == expected => PinCheck::Match,
        Ok(s) => PinCheck::Mismatch { actual: s.hash },
        Err(e) => PinCheck::Unreadable(e.to_string()),
    }
}

/// First 12 characters of a pin (what `SkillEntry.hash` shows).
pub fn short_pin(hash: &str) -> String { hash.chars().take(12).collect() }

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tree(files: &[(&str, &str, u32)]) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        for (rel, content, mode) in files {
            let p = t.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, content).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(*mode)).unwrap();
        }
        t
    }

    #[test]
    fn stable_across_copies_and_creation_order() {
        let a = tree(&[("SKILL.md", "x", 0o644), ("scripts/a.sh", "#!/bin/sh\n", 0o755), ("b/c.txt", "c", 0o644)]);
        let b = tree(&[("b/c.txt", "c", 0o600), ("scripts/a.sh", "#!/bin/sh\n", 0o700), ("SKILL.md", "x", 0o444)]);
        let (ha, hb) = (hash_tree(a.path()).unwrap(), hash_tree(b.path()).unwrap());
        assert_eq!(ha.hash, hb.hash, "only the executable flag counts, not the exact mode");
        assert_eq!(ha.hash.len(), 64);
        assert_eq!(ha.files.len(), 3);
        assert_eq!(short_pin(&ha.hash).len(), 12);
    }

    #[test]
    fn one_byte_one_bit_one_name_changes_it() {
        let base = tree(&[("SKILL.md", "abc", 0o644), ("run.sh", "echo", 0o755)]);
        let h0 = hash_tree(base.path()).unwrap().hash;
        let byte = tree(&[("SKILL.md", "abd", 0o644), ("run.sh", "echo", 0o755)]);
        let exec = tree(&[("SKILL.md", "abc", 0o644), ("run.sh", "echo", 0o644)]);
        let name = tree(&[("SKILL.md", "abc", 0o644), ("run2.sh", "echo", 0o755)]);
        let extra = tree(&[("SKILL.md", "abc", 0o644), ("run.sh", "echo", 0o755), ("x", "", 0o644)]);
        for (what, t) in [("byte", &byte), ("exec bit", &exec), ("name", &name), ("extra empty file", &extra)] {
            assert_ne!(hash_tree(t.path()).unwrap().hash, h0, "{what}");
        }
    }

    #[test]
    fn boundaries_between_fields_cannot_be_shifted() {
        // "ab" + "c" must not hash like "a" + "bc" (length prefixes)
        let a = tree(&[("a", "bc", 0o644)]);
        let b = tree(&[("ab", "c", 0o644)]);
        assert_ne!(hash_tree(a.path()).unwrap().hash, hash_tree(b.path()).unwrap().hash);
    }

    #[test]
    fn verify_detects_tamper_symlink_and_prefix() {
        let t = tree(&[("SKILL.md", "abc", 0o644)]);
        let pin = hash_tree(t.path()).unwrap().hash;
        assert!(verify_pin(t.path(), &pin).is_match());
        assert!(!verify_pin(t.path(), &pin[..12]).is_match(), "a short pin never matches");
        std::fs::write(t.path().join("SKILL.md"), "abX").unwrap();
        assert!(matches!(verify_pin(t.path(), &pin), PinCheck::Mismatch { .. }));
        std::fs::write(t.path().join("SKILL.md"), "abc").unwrap();
        assert!(verify_pin(t.path(), &pin).is_match());
        std::os::unix::fs::symlink("/etc/passwd", t.path().join("evil")).unwrap();
        assert!(matches!(verify_pin(t.path(), &pin), PinCheck::Unreadable(_)));
        assert!(matches!(verify_pin(&t.path().join("gone"), &pin), PinCheck::Unreadable(_)));
    }

    #[test]
    fn git_dir_inside_a_shelf_tree_counts() {
        let t = tree(&[("SKILL.md", "abc", 0o644)]);
        let pin = hash_tree(t.path()).unwrap().hash;
        std::fs::create_dir(t.path().join(".git")).unwrap();
        std::fs::write(t.path().join(".git/hooks"), "x").unwrap();
        assert!(matches!(verify_pin(t.path(), &pin), PinCheck::Mismatch { .. }), "nothing is skipped when pinning");
    }
}
