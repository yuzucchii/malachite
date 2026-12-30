//! The file manifest: incremental refresh, snapshot persistence, and the `CodeIndex` handle.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ignore::{WalkBuilder, WalkState};
use mlc_protocol::{IndexStats, SymbolHit, now_ms};
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::extract::{Symbol, extract_symbols, ident_hashes};
use crate::lang::Lang;
use crate::{IndexError, Result};

/// File name of the persisted snapshot inside `index_dir`.
pub const SNAPSHOT_FILE: &str = "snapshot.bin";
const SNAPSHOT_VERSION: u32 = 1;

/// Files larger than this are hashed (mmap) but neither parsed nor grepped.
pub(crate) const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;
/// Files larger than this are not parsed for symbols.
const MAX_PARSE_BYTES: u64 = 1024 * 1024;
/// mtimes this close to the previous refresh start are not trusted (racy-git rule).
const RACY_SLACK_NS: u64 = 2_000_000_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileEntry {
    pub path: String,
    pub size: u64,
    pub mtime_ns: u64,
    pub hash: [u8; 32],
    pub lang: Option<Lang>,
    /// Not binary and small enough to grep.
    pub text: bool,
    pub symbols: Vec<Symbol>,
    /// Sorted, deduplicated FNV hashes of identifier-like words (language files only).
    pub idents: Vec<u64>,
}

impl FileEntry {
    pub fn mentions(&self, hash: u64) -> bool {
        self.idents.binary_search(&hash).is_ok()
    }
}

/// Immutable view of the index; replaced wholesale on refresh (readers hold an `Arc`).
pub(crate) struct IndexData {
    pub files: Vec<Arc<FileEntry>>,
    pub by_path: HashMap<String, usize>,
    pub started_ns: u64,
    pub last_indexed_ms: u64,
    pub symbols: u64,
    pub bytes: u64,
    derived: OnceLock<Derived>,
}

/// Lazily computed whole-index aggregates.
pub(crate) struct Derived {
    /// identifier hash → number of files mentioning it.
    pub df: HashMap<u64, u32>,
}

impl IndexData {
    fn new(mut files: Vec<Arc<FileEntry>>, started_ns: u64, last_indexed_ms: u64) -> Self {
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        files.dedup_by(|a, b| a.path == b.path);
        let by_path = files.iter().enumerate().map(|(i, f)| (f.path.clone(), i)).collect();
        let symbols = files.iter().map(|f| f.symbols.len() as u64).sum();
        let bytes = files.iter().map(|f| f.size).sum();
        IndexData { files, by_path, started_ns, last_indexed_ms, symbols, bytes, derived: OnceLock::new() }
    }

    pub fn get(&self, path: &str) -> Option<&Arc<FileEntry>> {
        self.by_path.get(path).map(|&i| &self.files[i])
    }

    pub fn stats(&self) -> IndexStats {
        IndexStats {
            files: self.files.len() as u64,
            symbols: self.symbols,
            bytes: self.bytes,
            last_indexed_ms: self.last_indexed_ms,
        }
    }

    pub fn derived(&self) -> &Derived {
        self.derived.get_or_init(|| {
            let mut df: HashMap<u64, u32> = HashMap::new();
            for f in &self.files {
                for &h in &f.idents {
                    *df.entry(h).or_insert(0) += 1;
                }
            }
            Derived { df }
        })
    }
}

#[derive(Serialize)]
struct SnapshotRef<'a> {
    version: u32,
    root: &'a str,
    started_ns: u64,
    last_indexed_ms: u64,
    files: &'a [Arc<FileEntry>],
}

#[derive(Deserialize)]
struct SnapshotOwned {
    version: u32,
    root: String,
    started_ns: u64,
    last_indexed_ms: u64,
    files: Vec<Arc<FileEntry>>,
}

/// What a refresh did.
#[derive(Clone, Debug, PartialEq)]
pub struct RefreshReport {
    pub stats: IndexStats,
    /// New files.
    pub added: u64,
    /// Files whose content changed (re-parsed).
    pub modified: u64,
    /// Files that disappeared.
    pub removed: u64,
    /// Files skipped by the (mtime, size) fast path or whose hash was unchanged.
    pub unchanged: u64,
    /// Files whose content was read and hashed.
    pub hashed: u64,
    pub elapsed_ms: u64,
}

impl RefreshReport {
    pub fn changed(&self) -> bool {
        self.added + self.modified + self.removed > 0
    }
}

struct Inner {
    root: PathBuf,
    index_dir: PathBuf,
    data: RwLock<Arc<IndexData>>,
    refresh_lock: Mutex<()>,
    /// Save `snapshot.bin` after refreshes (false for in-memory forks).
    persist: bool,
}

/// Handle to one project's code index. Cheap to clone; all methods take `&self` and
/// are safe to call concurrently (refreshes are serialized; queries never block on them).
#[derive(Clone)]
pub struct CodeIndex {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for CodeIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeIndex").field("root", &self.inner.root).finish_non_exhaustive()
    }
}

struct Found {
    rel: String,
    size: u64,
    mtime_ns: u64,
}

enum Outcome {
    Reused(Arc<FileEntry>),
    SameContent(Arc<FileEntry>),
    Added(Arc<FileEntry>),
    Modified(Arc<FileEntry>),
    Gone,
}

impl CodeIndex {
    /// Open (or create) the index stored in `index_dir` for the project at `root`.
    /// Loads `snapshot.bin` if present; does not touch the project files (call
    /// [`CodeIndex::refresh`] for that).
    pub fn open(index_dir: impl AsRef<Path>, root: impl AsRef<Path>) -> Result<CodeIndex> {
        let root = root.as_ref();
        let root = root.canonicalize().map_err(|e| IndexError::io(root, e))?;
        let index_dir = index_dir.as_ref().to_path_buf();
        fs::create_dir_all(&index_dir).map_err(|e| IndexError::io(&index_dir, e))?;
        let index_dir = index_dir.canonicalize().unwrap_or(index_dir);
        let data = match load_snapshot(&index_dir.join(SNAPSHOT_FILE), &root) {
            Ok(Some(d)) => d,
            Ok(None) => IndexData::new(Vec::new(), 0, 0),
            Err(e) => {
                tracing::warn!("mlc-index: ignoring unreadable snapshot: {e}");
                IndexData::new(Vec::new(), 0, 0)
            }
        };
        Ok(CodeIndex {
            inner: Arc::new(Inner {
                root,
                index_dir,
                data: RwLock::new(Arc::new(data)),
                refresh_lock: Mutex::new(()),
                persist: true,
            }),
        })
    }

    /// An in-memory index of another checkout of the same project (e.g. an
    /// agent's working copy at `root`), seeded with this index's entries so
    /// that unchanged files are recognised by content hash instead of being
    /// re-parsed. The fork starts unrefreshed (call [`refresh`](Self::refresh)
    /// before querying it); it never writes a snapshot and shares nothing
    /// mutable with `self`.
    pub fn fork(&self, root: impl AsRef<Path>) -> Result<CodeIndex> {
        let root = root.as_ref();
        let root = root.canonicalize().map_err(|e| IndexError::io(root, e))?;
        let base = self.data();
        // started_ns = 0: no entry passes the (mtime, size) fast path, so the
        // first refresh verifies every file by hash (reusing parsed symbols).
        let data = IndexData::new(base.files.clone(), 0, base.last_indexed_ms);
        Ok(CodeIndex {
            inner: Arc::new(Inner {
                root,
                index_dir: self.inner.index_dir.clone(),
                data: RwLock::new(Arc::new(data)),
                refresh_lock: Mutex::new(()),
                persist: false,
            }),
        })
    }

    /// Canonical project root.
    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    pub fn index_dir(&self) -> &Path {
        &self.inner.index_dir
    }

    pub(crate) fn data(&self) -> Arc<IndexData> {
        self.inner.data.read().clone()
    }

    /// Current statistics (from the last refresh or loaded snapshot).
    pub fn stats(&self) -> IndexStats {
        self.data().stats()
    }

    /// Indexed paths (relative to root, `/`-separated, sorted).
    pub fn files(&self) -> Vec<String> {
        self.data().files.iter().map(|f| f.path.clone()).collect()
    }

    pub fn contains(&self, path: &str) -> bool {
        let path = self.normalize_rel(path);
        self.data().get(&path).is_some()
    }

    /// Incrementally refresh the whole tree. Returns the new stats.
    pub fn refresh(&self) -> Result<IndexStats> {
        Ok(self.refresh_report()?.stats)
    }

    /// Like [`CodeIndex::refresh`] but async: runs on Tokio's blocking pool.
    pub async fn refresh_async(&self) -> Result<IndexStats> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.refresh())
            .await
            .map_err(|e| IndexError::Join(e.to_string()))?
    }

    /// Incrementally refresh the whole tree: parallel `ignore` walk (honours .gitignore,
    /// skips hidden files), (mtime, size) fast path, BLAKE3 content check, rayon parsing.
    /// Saves the snapshot when anything changed.
    pub fn refresh_report(&self) -> Result<RefreshReport> {
        let _guard = self.inner.refresh_lock.lock();
        let t0 = Instant::now();
        let started_ns = now_ns();
        let old = self.data();
        let found = walk(&self.inner.root, &self.inner.index_dir);

        let outcomes: Vec<Outcome> =
            found.par_iter().map(|f| self.process(&old, &f.rel, f.size, f.mtime_ns)).collect();

        let mut report = RefreshReport {
            stats: old.stats(),
            added: 0,
            modified: 0,
            removed: 0,
            unchanged: 0,
            hashed: 0,
            elapsed_ms: 0,
        };
        let mut files = Vec::with_capacity(outcomes.len());
        for o in outcomes {
            match o {
                Outcome::Reused(e) => {
                    report.unchanged += 1;
                    files.push(e);
                }
                Outcome::SameContent(e) => {
                    report.unchanged += 1;
                    report.hashed += 1;
                    files.push(e);
                }
                Outcome::Added(e) => {
                    report.added += 1;
                    report.hashed += 1;
                    files.push(e);
                }
                Outcome::Modified(e) => {
                    report.modified += 1;
                    report.hashed += 1;
                    files.push(e);
                }
                Outcome::Gone => {}
            }
        }
        let seen: HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
        report.removed = old.files.iter().filter(|f| !seen.contains(f.path.as_str())).count() as u64;
        drop(seen);

        let snapshot_missing = !self.inner.index_dir.join(SNAPSHOT_FILE).exists();
        let touched = report.hashed > (report.added + report.modified);
        let data = IndexData::new(files, started_ns, now_ms());
        report.stats = data.stats();
        let data = Arc::new(data);
        *self.inner.data.write() = data.clone();
        if (report.changed() || touched || snapshot_missing)
            && let Err(e) = self.save_data(&data) {
                tracing::warn!("mlc-index: failed to save snapshot: {e}");
            }
        report.elapsed_ms = t0.elapsed().as_millis() as u64;
        Ok(report)
    }

    /// Refresh only the given paths (relative to root or absolute under root). Missing
    /// paths are removed; new files are added if they are not hidden or ignored by the
    /// root `.gitignore`/`.ignore`. Used by the watcher; a full [`refresh`](Self::refresh)
    /// remains the source of truth.
    pub fn refresh_paths<P: AsRef<Path>>(&self, paths: &[P]) -> Result<RefreshReport> { self.update_paths(paths, true) }

    /// [`CodeIndex::refresh_paths`]; without `save` the caller saves later ([`CodeIndex::save`]).
    pub(crate) fn update_paths<P: AsRef<Path>>(&self, paths: &[P], save: bool) -> Result<RefreshReport> {
        let _guard = self.inner.refresh_lock.lock();
        let t0 = Instant::now();
        let old = self.data();
        let mut rels: Vec<String> = paths
            .iter()
            .filter_map(|p| self.rel_of(p.as_ref()))
            .filter(|r| !r.is_empty())
            .collect();
        rels.sort();
        rels.dedup();

        // A path that no longer exists and is not an indexed file may be a
        // directory that was deleted or moved away: drop everything below it.
        let mut gone_dirs: Vec<String> = Vec::new();
        for rel in &rels {
            if old.get(rel).is_none() && fs::symlink_metadata(self.inner.root.join(rel)).is_err() {
                let prefix = format!("{rel}/");
                gone_dirs.extend(
                    old.files.iter().filter(|f| f.path.starts_with(&prefix)).map(|f| f.path.clone()),
                );
            }
        }

        let gitignore = root_gitignore(&self.inner.root);
        let outcomes: Vec<(String, Option<Outcome>)> = rels
            .par_iter()
            .map(|rel| {
                let abs = self.inner.root.join(rel);
                let meta = match fs::symlink_metadata(&abs) {
                    Ok(m) if m.is_file() => m,
                    _ => return (rel.clone(), if old.get(rel).is_some() { Some(Outcome::Gone) } else { None }),
                };
                if old.get(rel).is_none() && !self.eligible_new(rel, &gitignore) {
                    return (rel.clone(), None);
                }
                let o = self.process(&old, rel, meta.len(), mtime_ns(&meta));
                (rel.clone(), Some(o))
            })
            .collect();

        let mut report = RefreshReport {
            stats: old.stats(),
            added: 0,
            modified: 0,
            removed: 0,
            unchanged: 0,
            hashed: 0,
            elapsed_ms: 0,
        };
        let mut replace: HashMap<String, Option<Arc<FileEntry>>> = HashMap::new();
        for path in gone_dirs {
            if replace.insert(path, None).is_none() {
                report.removed += 1;
            }
        }
        for (rel, o) in outcomes {
            match o {
                None => {}
                Some(Outcome::Gone) => {
                    if replace.insert(rel, None).is_none() {
                        report.removed += 1;
                    }
                }
                Some(Outcome::Reused(_)) => report.unchanged += 1,
                Some(Outcome::SameContent(e)) => {
                    report.unchanged += 1;
                    report.hashed += 1;
                    replace.insert(rel, Some(e));
                }
                Some(Outcome::Added(e)) => {
                    report.added += 1;
                    report.hashed += 1;
                    replace.insert(rel, Some(e));
                }
                Some(Outcome::Modified(e)) => {
                    report.modified += 1;
                    report.hashed += 1;
                    replace.insert(rel, Some(e));
                }
            }
        }
        if replace.is_empty() {
            report.elapsed_ms = t0.elapsed().as_millis() as u64;
            return Ok(report);
        }
        let mut files: Vec<Arc<FileEntry>> = Vec::with_capacity(old.files.len() + replace.len());
        for f in &old.files {
            match replace.remove(&f.path) {
                Some(Some(new)) => files.push(new),
                Some(None) => {}
                None => files.push(f.clone()),
            }
        }
        files.extend(replace.into_values().flatten());
        let data = Arc::new(IndexData::new(files, old.started_ns, now_ms()));
        report.stats = data.stats();
        *self.inner.data.write() = data.clone();
        if save && let Err(e) = self.save_data(&data) {
            tracing::warn!("mlc-index: failed to save snapshot: {e}");
        }
        report.elapsed_ms = t0.elapsed().as_millis() as u64;
        Ok(report)
    }

    /// Write the current state to `index_dir/snapshot.bin` (atomic replace).
    pub fn save(&self) -> Result<()> {
        let _guard = self.inner.refresh_lock.lock();
        let data = self.data();
        self.save_data(&data)
    }

    fn save_data(&self, data: &IndexData) -> Result<()> {
        if !self.inner.persist {
            return Ok(());
        }
        let path = self.inner.index_dir.join(SNAPSHOT_FILE);
        let tmp = self.inner.index_dir.join(format!("{SNAPSHOT_FILE}.tmp.{}", std::process::id()));
        let snap = SnapshotRef {
            version: SNAPSHOT_VERSION,
            root: self.inner.root.to_str().unwrap_or(""),
            started_ns: data.started_ns,
            last_indexed_ms: data.last_indexed_ms,
            files: &data.files,
        };
        let write = || -> Result<()> {
            let f = fs::File::create(&tmp).map_err(|e| IndexError::io(&tmp, e))?;
            let mut w = BufWriter::with_capacity(1 << 20, f);
            rmp_serde::encode::write(&mut w, &snap).map_err(|e| IndexError::Snapshot(e.to_string()))?;
            w.flush().map_err(|e| IndexError::io(&tmp, e))?;
            fs::rename(&tmp, &path).map_err(|e| IndexError::io(&path, e))?;
            Ok(())
        };
        let r = write();
        if r.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        r
    }

    /// Symbols of one file in source order (`score` = 0).
    pub fn outline(&self, path: &str) -> Result<Vec<SymbolHit>> {
        let rel = self.normalize_rel(path);
        let data = self.data();
        let f = data.get(&rel).ok_or_else(|| IndexError::NotFound(rel.clone()))?;
        Ok(f.symbols.iter().map(|s| to_hit(&f.path, s, 0)).collect())
    }

    /// Human/LLM-readable outline of one file: `line: signature`, indented by nesting,
    /// with header lines for scopes that are not symbols themselves (Rust `impl`).
    pub fn outline_text(&self, path: &str) -> Result<String> {
        let rel = self.normalize_rel(path);
        let data = self.data();
        let f = data.get(&rel).ok_or_else(|| IndexError::NotFound(rel.clone()))?;
        let mut out = format!("{} ({} symbols)\n", f.path, f.symbols.len());
        let mut last_header: Option<&str> = None;
        for s in &f.symbols {
            if s.header {
                if let Some(scope) = s.scope.as_deref()
                    && last_header != Some(scope) {
                        let indent = "  ".repeat(s.depth.saturating_sub(1) as usize);
                        out.push_str(&format!("{:>6}  {indent}{scope}\n", ""));
                        last_header = Some(scope);
                    }
            } else if s.depth == 0 {
                last_header = None;
            }
            let indent = "  ".repeat(s.depth as usize);
            out.push_str(&format!("{:>6}  {indent}{}\n", s.line, s.signature));
        }
        Ok(out)
    }

    /// Normalize a user-supplied path into an index key: strips `./`, the root prefix
    /// for absolute paths, and converts `\` to `/`.
    pub(crate) fn normalize_rel(&self, path: &str) -> String {
        let p = Path::new(path);
        if p.is_absolute()
            && let Some(rel) = self.rel_of(p) {
                return rel;
            }
        let s = path.replace('\\', "/");
        let mut s = s.as_str();
        while let Some(rest) = s.strip_prefix("./") {
            s = rest;
        }
        s.trim_start_matches('/').to_string()
    }

    pub(crate) fn rel_of(&self, p: &Path) -> Option<String> {
        if !p.is_absolute() {
            return p.to_str().map(|s| s.trim_start_matches("./").to_string());
        }
        let rel = p.strip_prefix(&self.inner.root).ok().map(Path::to_path_buf).or_else(|| {
            // e.g. /var/… vs /private/var/… on macOS
            let parent = p.parent()?.canonicalize().ok()?;
            let full = parent.join(p.file_name()?);
            full.strip_prefix(&self.inner.root).ok().map(Path::to_path_buf)
        })?;
        rel.to_str().map(|s| s.to_string())
    }

    fn eligible_new(&self, rel: &str, gi: &Option<ignore::gitignore::Gitignore>) -> bool {
        if rel.split('/').any(|c| c.starts_with('.') || SKIP_DIRS.contains(&c)) {
            return false;
        }
        let abs = self.inner.root.join(rel);
        if abs.starts_with(&self.inner.index_dir) {
            return false;
        }
        if let Some(gi) = gi
            && gi.matched_path_or_any_parents(rel, false).is_ignore() {
                return false;
            }
        true
    }

    /// Bring one file up to date relative to `old`.
    fn process(&self, old: &IndexData, rel: &str, size: u64, mtime: u64) -> Outcome {
        let prev = old.get(rel);
        if let Some(p) = prev {
            let trusted = mtime.saturating_add(RACY_SLACK_NS) < old.started_ns;
            if p.size == size && p.mtime_ns == mtime && trusted {
                return Outcome::Reused(p.clone());
            }
        }
        let abs = self.inner.root.join(rel);
        let entry = if size > MAX_TEXT_BYTES {
            let mut h = blake3::Hasher::new();
            let hashed = fs::File::open(&abs).and_then(|f| h.update_reader(f).map(|_| ()));
            if hashed.is_err() {
                return Outcome::Gone;
            }
            let hash = *h.finalize().as_bytes();
            if let Some(p) = prev.filter(|p| p.hash == hash) {
                return Outcome::SameContent(Arc::new(FileEntry { size, mtime_ns: mtime, ..(**p).clone() }));
            }
            FileEntry {
                path: rel.to_string(),
                size,
                mtime_ns: mtime,
                hash,
                lang: None,
                text: false,
                symbols: Vec::new(),
                idents: Vec::new(),
            }
        } else {
            let bytes = match fs::read(&abs) {
                Ok(b) => b,
                Err(_) => return Outcome::Gone,
            };
            let hash = *blake3::hash(&bytes).as_bytes();
            if let Some(p) = prev.filter(|p| p.hash == hash) {
                return Outcome::SameContent(Arc::new(FileEntry {
                    size: bytes.len() as u64,
                    mtime_ns: mtime,
                    ..(**p).clone()
                }));
            }
            build_entry(rel, &bytes, mtime, hash)
        };
        if prev.is_some() { Outcome::Modified(Arc::new(entry)) } else { Outcome::Added(Arc::new(entry)) }
    }
}

fn build_entry(rel: &str, bytes: &[u8], mtime: u64, hash: [u8; 32]) -> FileEntry {
    let head = &bytes[..bytes.len().min(8192)];
    let text = memchr::memchr(0, head).is_none();
    let lang = if text { Lang::from_path(rel) } else { None };
    let size = bytes.len() as u64;
    let (symbols, idents) = match lang {
        Some(lang) if size <= MAX_PARSE_BYTES && !looks_minified(bytes) => {
            (extract_symbols(lang, bytes), ident_hashes(bytes))
        }
        _ => (Vec::new(), Vec::new()),
    };
    FileEntry { path: rel.to_string(), size, mtime_ns: mtime, hash, lang, text, symbols, idents }
}

fn looks_minified(bytes: &[u8]) -> bool {
    if bytes.len() < 32 * 1024 {
        return false;
    }
    let lines = memchr::memchr_iter(b'\n', bytes).count() + 1;
    bytes.len() / lines > 400
}

pub(crate) fn to_hit(path: &str, s: &Symbol, score: u32) -> SymbolHit {
    SymbolHit {
        name: s.name.clone(),
        kind: s.kind,
        path: path.to_string(),
        line: s.line,
        signature: s.signature.clone(),
        scope: s.scope.clone(),
        score,
    }
}

/// Directory names that are never indexed, regardless of ignore files.
const SKIP_DIRS: &[&str] = &[".git", ".hg", ".svn", "node_modules", "__pycache__", ".venv", ".mypy_cache"];

fn walk(root: &Path, index_dir: &Path) -> Vec<Found> {
    let out: Mutex<Vec<Found>> = Mutex::new(Vec::new());
    let index_dir = index_dir.to_path_buf();
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .require_git(false)
        .follow_links(false)
        .threads(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(12))
        .filter_entry(move |e| {
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            if !is_dir {
                return true;
            }
            let name = e.file_name().to_str().unwrap_or("");
            if SKIP_DIRS.contains(&name) {
                return false;
            }
            if name == "target" && e.path().join("CACHEDIR.TAG").exists() {
                return false;
            }
            !e.path().starts_with(&index_dir)
        });

    struct Sink<'a> {
        local: Vec<Found>,
        out: &'a Mutex<Vec<Found>>,
    }
    impl Drop for Sink<'_> {
        fn drop(&mut self) {
            self.out.lock().append(&mut self.local);
        }
    }

    builder.build_parallel().run(|| {
        let mut sink = Sink { local: Vec::new(), out: &out };
        Box::new(move |res| {
            let Ok(entry) = res else { return WalkState::Continue };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                return WalkState::Continue;
            }
            let Ok(rel) = entry.path().strip_prefix(root) else { return WalkState::Continue };
            let Some(rel) = rel.to_str() else { return WalkState::Continue };
            if rel.is_empty() {
                return WalkState::Continue;
            }
            let Ok(meta) = entry.metadata() else { return WalkState::Continue };
            sink.local.push(Found { rel: rel.replace('\\', "/"), size: meta.len(), mtime_ns: mtime_ns(&meta) });
            WalkState::Continue
        })
    });
    let mut v = out.into_inner();
    v.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    v
}

fn root_gitignore(root: &Path) -> Option<ignore::gitignore::Gitignore> {
    let mut b = ignore::gitignore::GitignoreBuilder::new(root);
    let mut any = false;
    for name in [".gitignore", ".ignore"] {
        let p = root.join(name);
        if p.exists() {
            any |= b.add(p).is_none();
        }
    }
    if !any {
        return None;
    }
    b.build().ok()
}

fn mtime_ns(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

fn load_snapshot(path: &Path, root: &Path) -> Result<Option<IndexData>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(IndexError::io(path, e)),
    };
    let snap: SnapshotOwned =
        rmp_serde::from_slice(&bytes).map_err(|e| IndexError::Snapshot(e.to_string()))?;
    if snap.version != SNAPSHOT_VERSION {
        return Ok(None);
    }
    if snap.root != root.to_str().unwrap_or("") {
        tracing::info!("mlc-index: snapshot root {} differs from {}, starting fresh", snap.root, root.display());
        return Ok(None);
    }
    Ok(Some(IndexData::new(snap.files, snap.started_ns, snap.last_indexed_ms)))
}
