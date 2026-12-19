//! The perception cache (capabilities.md §5): what a helper or an extractor made of a file, by content hash, under
//! `<data>/perceive/cache/<2>/<64 hex>.json`. The same bytes, route, model, question and pages give the same answer
//! without asking again. An entry unused for [`MAX_AGE`] goes; past [`MAX_BYTES`] the least recently used go first.
//! Entries hold the answer's text only: never the file's bytes, never a key.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// An entry not used for this long is removed.
pub const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
/// The cache is kept under this size.
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Upkeep runs at most this often per cache (after a write).
const GC_EVERY: Duration = Duration::from_secs(600);
/// An entry larger than this is not a real answer: it is ignored and removed.
const MAX_ENTRY: u64 = 4 * 1024 * 1024;
/// A temporary file older than this is left over from a crash.
const STALE_TMP: Duration = Duration::from_secs(3600);

/// What is kept of an answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub text: String,
    pub route: String,
    #[serde(default)]
    pub tokens: u32,
}

/// The hash of everything an answer depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key(String);

/// The key of `data` read the way `parts` say (kind, route, model, question, pages, …). Each part is
/// length-prefixed, so no two different lists hash alike.
pub(crate) fn key(parts: &[&str], data: &[u8]) -> Key {
    let mut h = blake3::Hasher::new_derive_key("malachite 2026-12-19 perceive cache v1");
    h.update(&(parts.len() as u64).to_le_bytes());
    for p in parts {
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    h.update(&(data.len() as u64).to_le_bytes());
    h.update(data);
    Key(h.finalize().to_hex().to_string())
}

/// One cache folder.
#[derive(Clone, Debug)]
pub(crate) struct Cache {
    root: PathBuf,
}

impl Cache {
    pub fn new(root: impl Into<PathBuf>) -> Self { Cache { root: root.into() } }

    fn path(&self, k: &Key) -> PathBuf { self.root.join(&k.0[..2]).join(format!("{}.json", k.0)) }

    /// The answer kept under `k`, if any (and marks it used).
    pub fn get(&self, k: &Key) -> Option<Entry> {
        let p = self.path(k);
        let meta = std::fs::symlink_metadata(&p).ok()?;
        if !meta.file_type().is_file() || meta.len() > MAX_ENTRY {
            let _ = std::fs::remove_file(&p);
            return None;
        }
        let bytes = std::fs::read(&p).ok()?;
        match serde_json::from_slice::<Entry>(&bytes) {
            Ok(e) => {
                // Used now: least recently used goes first.
                if let Ok(f) = std::fs::File::options().write(true).open(&p) {
                    let _ = f.set_modified(SystemTime::now());
                }
                Some(e)
            }
            Err(_) => {
                let _ = std::fs::remove_file(&p);
                None
            }
        }
    }

    /// Keep `e` under `k` (best effort: a cache that cannot be written only costs a second look), then tidy up when
    /// that is due.
    pub fn put(&self, k: &Key, e: &Entry) {
        if let Err(err) = self.write(k, e) {
            tracing::debug!("perception cache not written: {err}");
        }
        if due(&self.root) {
            let removed = gc(&self.root, MAX_BYTES, MAX_AGE);
            if removed > 0 {
                tracing::debug!("perception cache: removed {removed} old entries");
            }
        }
    }

    fn write(&self, k: &Key, e: &Entry) -> std::io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let p = self.path(k);
        let shard = p.parent().expect("sharded path");
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(shard)?;
        let bytes = serde_json::to_vec(e).map_err(std::io::Error::other)?;
        let tmp = shard.join(format!(".tmp-{}-{}", std::process::id(), seq()));
        let res = (|| {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            f.write_all(&bytes)?;
            std::fs::rename(&tmp, &p)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }
}

fn seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

/// Is upkeep of `root` due (and if so, mark it done now)?
fn due(root: &Path) -> bool {
    static LAST: Mutex<Option<HashMap<PathBuf, Instant>>> = Mutex::new(None);
    let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    match map.get(root) {
        Some(t) if t.elapsed() < GC_EVERY => false,
        _ => {
            map.insert(root.to_path_buf(), Instant::now());
            true
        }
    }
}

/// Remove entries unused for `max_age`, then the least recently used until the cache is at most `max_bytes`, and
/// temporary files left by a crash. Returns how many files went.
pub(crate) fn gc(root: &Path, max_bytes: u64, max_age: Duration) -> usize {
    let mut kept: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut removed = 0;
    let Ok(shards) = std::fs::read_dir(root) else { return 0 };
    for shard in shards.flatten() {
        if !shard.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(shard.path()) else { continue };
        for f in files.flatten() {
            let Ok(meta) = f.metadata() else { continue };
            let age = meta.modified().ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
            let name = f.file_name();
            let name = name.to_string_lossy();
            let tmp = name.starts_with(".tmp-");
            if (tmp && age > STALE_TMP) || (!tmp && (age > max_age || meta.len() > MAX_ENTRY)) {
                if std::fs::remove_file(f.path()).is_ok() {
                    removed += 1;
                }
                continue;
            }
            if !tmp && meta.is_file() {
                kept.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), f.path()));
            }
        }
    }
    let mut total: u64 = kept.iter().map(|k| k.1).sum();
    if total > max_bytes {
        kept.sort_by_key(|k| k.0);
        for (_, len, p) in kept {
            if total <= max_bytes {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(len);
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> Entry { Entry { text: text.into(), route: "r".into(), tokens: 3 } }

    #[test]
    fn keys_depend_on_every_part_and_the_bytes() {
        let a = key(&["image", "p", "m", ""], b"x");
        assert_eq!(a, key(&["image", "p", "m", ""], b"x"));
        assert_ne!(a, key(&["image", "p", "m", "what?"], b"x"));
        assert_ne!(a, key(&["image", "p", "n", ""], b"x"));
        assert_ne!(a, key(&["image", "p", "m", ""], b"y"));
        // Length prefixes: moving text from one part to the next is another key.
        assert_ne!(key(&["ab", "c"], b""), key(&["a", "bc"], b""));
        assert_eq!(a.0.len(), 64);
    }

    #[test]
    fn entries_round_trip_and_bad_ones_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let k = key(&["t"], b"1");
        assert_eq!(c.get(&k), None);
        c.put(&k, &entry("hello"));
        assert_eq!(c.get(&k), Some(entry("hello")));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(c.path(&k)).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(c.path(&k), b"not json").unwrap();
        assert_eq!(c.get(&k), None);
        assert!(!c.path(&k).exists(), "a damaged entry is removed");
    }

    #[test]
    fn upkeep_removes_old_entries_then_the_least_recently_used() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let keys: Vec<Key> = (0..4).map(|i| key(&["t"], &[i])).collect();
        for (i, k) in keys.iter().enumerate() {
            c.write(k, &entry(&"x".repeat(100))).unwrap();
            // Oldest first: 0 was used 40 days ago, 1 three days ago, 2 two days ago, 3 one day ago.
            let days = if i == 0 { 40 } else { 4 - i as u64 };
            let f = std::fs::File::options().write(true).open(c.path(k)).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(days * 24 * 3600)).unwrap();
        }
        let one = std::fs::metadata(c.path(&keys[1])).unwrap().len();
        // Room for two entries: the 40-day-old one goes for its age, then the least recently used.
        assert_eq!(gc(dir.path(), one * 2, MAX_AGE), 2);
        assert!(!c.path(&keys[0]).exists() && !c.path(&keys[1]).exists());
        assert!(c.path(&keys[2]).exists() && c.path(&keys[3]).exists());
        // A hit marks the entry used: it survives the next squeeze.
        assert!(c.get(&keys[2]).is_some());
        assert_eq!(gc(dir.path(), one, MAX_AGE), 1);
        assert!(c.path(&keys[2]).exists() && !c.path(&keys[3]).exists());
    }
}
