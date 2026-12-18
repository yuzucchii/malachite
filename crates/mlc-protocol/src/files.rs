//! Read-only project files for the Files explorer, the terminal's file view and
//! per-file symbols (`ListFiles`, `ReadFile`, `Outline`).
//!
//! Files come from the project's VCS: `branch: None` means `main` (what every
//! agent starts from), `Some(b)` the head of branch `b` (an agent's branch).
//! The daemon serves them from its store under the data dir, so clients never
//! read the user's project root themselves.

use serde::{Deserialize, Serialize};

/// Cap for [`crate::Request::ReadFile`] when `max_bytes` is `None` (1 MiB).
pub const MAX_READ_FILE_TEXT: u64 = 1024 * 1024;

/// Hard upper bound a daemon applies to `max_bytes` (requests travel in JSON
/// frames of at most [`crate::wire::MAX_FRAME`] bytes, and text inflates when escaped).
pub const MAX_READ_FILE_LIMIT: u64 = 8 * 1024 * 1024;

/// One file of a project tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Project-relative path, `/`-separated, no leading `/`.
    pub path: String,
    /// Size in bytes, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// One file's contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileContents {
    pub path: String,
    /// The branch it was read from (`None` = `main`).
    #[serde(default)]
    pub branch: Option<String>,
    /// UTF-8 text, cut at `max_bytes` (on a character boundary). `None` when the
    /// file is binary (a NUL byte in its first 8 KiB, or not UTF-8).
    #[serde(default)]
    pub text: Option<String>,
    /// Full size in bytes.
    pub size: u64,
    /// `text` holds less than the whole file.
    #[serde(default)]
    pub truncated: bool,
}

/// Normalize a project-relative path: `\` → `/`, no empty / `.` segments. `None`
/// for absolute paths, `..` segments or an empty result. Daemon and mock use it
/// to refuse paths that would leave the project.
pub fn normalize_rel_path(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if path.starts_with('/') || path.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => return None,
            s => parts.push(s),
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

/// True when `bytes` look binary (a NUL in the first 8 KiB).
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8192)].contains(&0)
}

/// Build [`FileContents`] from raw bytes with the binary / UTF-8 / cap rules.
pub fn contents_from_bytes(path: String, branch: Option<String>, bytes: &[u8], max_bytes: Option<u64>) -> FileContents {
    let size = bytes.len() as u64;
    let cap = max_bytes.unwrap_or(MAX_READ_FILE_TEXT).min(MAX_READ_FILE_LIMIT) as usize;
    if looks_binary(bytes) {
        return FileContents { path, branch, text: None, size, truncated: false };
    }
    let (slice, truncated) = if bytes.len() > cap { (&bytes[..cap], true) } else { (bytes, false) };
    let text = match std::str::from_utf8(slice) {
        Ok(s) => Some(s.to_string()),
        // Cut inside a multi-byte character: drop the partial tail.
        Err(e) if truncated && e.error_len().is_none() => Some(String::from_utf8_lossy(&slice[..e.valid_up_to()]).into_owned()),
        Err(_) => None,
    };
    FileContents { path, branch, text, size, truncated: truncated && size > 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_normalized_and_confined() {
        assert_eq!(normalize_rel_path("src/./main.rs").as_deref(), Some("src/main.rs"));
        assert_eq!(normalize_rel_path("src\\lib.rs").as_deref(), Some("src/lib.rs"));
        assert_eq!(normalize_rel_path("a//b/").as_deref(), Some("a/b"));
        assert_eq!(normalize_rel_path("/etc/passwd"), None);
        assert_eq!(normalize_rel_path("../x"), None);
        assert_eq!(normalize_rel_path("a/../../x"), None);
        assert_eq!(normalize_rel_path(""), None);
        assert_eq!(normalize_rel_path("."), None);
    }

    #[test]
    fn contents_follow_the_binary_and_cap_rules() {
        let c = contents_from_bytes("a.txt".into(), None, b"hello", None);
        assert_eq!(c.text.as_deref(), Some("hello"));
        assert!(!c.truncated);
        let c = contents_from_bytes("a.bin".into(), None, b"he\0llo", None);
        assert_eq!(c.text, None);
        assert_eq!(c.size, 6);
        let c = contents_from_bytes("a.txt".into(), Some("b".into()), "héllo".as_bytes(), Some(2));
        // "h" + the first byte of "é": the partial character is dropped.
        assert_eq!(c.text.as_deref(), Some("h"));
        assert!(c.truncated);
        let c = contents_from_bytes("bad.txt".into(), None, &[0xff, 0xfe, b'a'], None);
        assert_eq!(c.text, None);
    }
}
