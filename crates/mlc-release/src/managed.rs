//! Managed defaults: shipped files the user may edit, merged on update (docs/specs/updates.md §11.1).
//! **Owner: work package B (`rel-layout`).**
//!
//! What this module guarantees: the user's file is never overwritten with something they did not have a chance
//! to keep. It is replaced only when it equals the last shipped version Malachite recorded (the user never
//! edited it) or when a 3-way merge of their edits and the new default is clean. Anything else leaves it
//! untouched and writes the new default next to it as `<file>.new`. Every write is atomic (temporary file,
//! fsync, rename) and keeps the target's permission bits; a target that is a symlink or not a regular file is
//! refused rather than written through.
//!
//! Order matters for crash safety: the target is written first and the base recorded second. A crash in
//! between leaves `target == new default` with a stale base, which the next run records as `Unchanged`; the
//! other order would make an edited file look unedited.

use crate::error::{ReleaseError, Result};
use crate::manifest::check_artifact_path;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Managed files are small config and prompt files; refuse anything bigger instead of reading it whole.
const MAX_MANAGED_BYTES: u64 = 16 << 20;

/// What `sync_file` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManagedOutcome {
    /// The target did not exist: written.
    Installed,
    /// Already identical to the new default.
    Unchanged,
    /// The user never edited it: replaced by the new default.
    Updated,
    /// The user's edits and the new default merged cleanly.
    Merged,
    /// Could not merge: the user's file is untouched and the new default is at `new_path`.
    Conflict { new_path: PathBuf },
}

/// Keeps the last shipped version of each managed file under `<home>/defaults-base/`.
#[derive(Clone, Debug)]
pub struct Managed {
    base_dir: PathBuf,
}

/// Largest input (each of the base, the user's file and the new default) that is merged line by line.
const MAX_MERGE_BYTES: usize = 256 << 10;
/// Most lines in one merge input; bounds the worst case of the diff.
const MAX_MERGE_LINES: usize = 8_000;

/// Read a regular file without following a symlink or blocking on a FIFO planted in its place (`O_NONBLOCK`).
/// `None` when it does not exist.
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(ReleaseError::Other(format!("{} is a symlink; managed files must be regular files", path.display()))),
        Err(e) => return Err(e.into()),
    };
    let md = file.metadata()?;
    if !md.is_file() {
        return Err(ReleaseError::Other(format!("{} is not a regular file", path.display())));
    }
    if md.len() > MAX_MANAGED_BYTES {
        return Err(ReleaseError::TooLarge { what: path.display().to_string(), size: md.len(), limit: MAX_MANAGED_BYTES });
    }
    let mut buf = Vec::with_capacity(usize::try_from(md.len()).unwrap_or(0));
    file.take(MAX_MANAGED_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_MANAGED_BYTES {
        return Err(ReleaseError::TooLarge { what: path.display().to_string(), size: buf.len() as u64, limit: MAX_MANAGED_BYTES });
    }
    Ok(Some(buf))
}

/// Atomic replace: write a sibling temporary file, fsync it, give it `mode`, rename over `path`, fsync the
/// directory. A symlink at `path` is replaced, never written through.
fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = parent.join(format!(".{name}.tmp-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_file(&tmp);
    let result = (|| -> Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    if let Ok(d) = fs::File::open(parent) {
        let _ = d.sync_all();
    }
    Ok(())
}

impl Managed {
    pub fn new(home: &Path) -> Self {
        Self { base_dir: home.join("defaults-base") }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Sync one file: `rel_name` identifies it in `defaults-base` (a safe relative path), `target` is the live
    /// file, `new_default` is what this release ships. See §11.1 for the exact decision table. All writes are
    /// atomic; a user's file is never overwritten except when it equals the recorded base.
    ///
    /// One refinement of the table keeps re-runs quiet: when the recorded base already equals `new_default`
    /// nothing new is shipped, so a file the user edited stays as it is and the outcome is `Unchanged` (not
    /// `Merged` on every start).
    pub fn sync_file(&self, rel_name: &str, target: &Path, new_default: &[u8]) -> Result<ManagedOutcome> {
        check_artifact_path(rel_name)?;
        let base_path = self.base_dir.join(rel_name);
        let current = read_optional(target)?;
        let base = read_optional(&base_path)?;
        let record_base = |bytes: &[u8]| -> Result<()> {
            if base.as_deref() == Some(bytes) { Ok(()) } else { write_atomic(&base_path, bytes, 0o644) }
        };
        let mode = match fs::symlink_metadata(target) {
            Ok(md) => md.permissions().mode() & 0o7777,
            Err(_) => 0o644,
        };

        let Some(current) = current else {
            write_atomic(target, new_default, mode)?;
            record_base(new_default)?;
            return Ok(ManagedOutcome::Installed);
        };
        if current == new_default {
            record_base(new_default)?;
            return Ok(ManagedOutcome::Unchanged);
        }
        let conflict = || -> Result<ManagedOutcome> {
            let mut name = target.file_name().map(|n| n.to_os_string()).unwrap_or_default();
            name.push(".new");
            let new_path = target.with_file_name(name);
            write_atomic(&new_path, new_default, 0o644)?;
            Ok(ManagedOutcome::Conflict { new_path })
        };
        let Some(base_bytes) = base.as_deref() else {
            // Written by a Malachite that recorded nothing: we cannot tell an edit from the old default.
            return conflict();
        };
        if current == base_bytes {
            write_atomic(target, new_default, mode)?;
            record_base(new_default)?;
            return Ok(ManagedOutcome::Updated);
        }
        if base_bytes == new_default {
            return Ok(ManagedOutcome::Unchanged);
        }
        // Binary or non-UTF-8 content cannot be merged line by line.
        let (Ok(b), Ok(o), Ok(t)) = (std::str::from_utf8(base_bytes), std::str::from_utf8(&current), std::str::from_utf8(new_default)) else {
            return conflict();
        };
        // The line diff is O(N*D): a file that shares nothing with the base (pasted over, generated) makes it run for
        // minutes on a large input, and mlcd syncs these files while it starts. Managed files are small settings
        // and prompts; anything beyond the bound is kept as a conflict, which is always safe.
        if [b, o, t].iter().any(|text| text.len() > MAX_MERGE_BYTES || text.lines().count() > MAX_MERGE_LINES) {
            return conflict();
        }
        match diffy::merge(b, o, t) {
            Ok(merged) => {
                // A clean line merge can still be a broken file (a key listed twice by two hunks that do not
                // overlap). For a TOML file that the user's copy parsed as, the result must parse too; otherwise the
                // user's file stays untouched and the new default goes next to it.
                if rel_name.ends_with(".toml") && toml::from_str::<toml::Table>(o).is_ok() && toml::from_str::<toml::Table>(&merged).is_err() {
                    return conflict();
                }
                if merged.as_bytes() != current {
                    write_atomic(target, merged.as_bytes(), mode)?;
                }
                record_base(new_default)?;
                Ok(ManagedOutcome::Merged)
            }
            Err(_) => conflict(),
        }
    }
}
