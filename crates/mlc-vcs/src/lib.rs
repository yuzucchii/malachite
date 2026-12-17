//! # mlc-vcs — Mercurial-inspired, actor-based VCS for massively concurrent agent edits
//!
//! * [`ObjectStore`]: BLAKE3 content addressing, zstd compression, one
//!   append-only segment file per writer, mmap reads, index checkpoint.
//! * Model: blobs, per-directory [`Tree`]s (structural sharing) and
//!   [`Changeset`]s, rmp-encoded; ids are BLAKE3 of `[kind] ++ encoding`.
//! * Branches: `refs.json` (atomic replace) + append-only op log, with
//!   compare-and-swap per branch ([`Repo::undo`], crash recovery by replay).
//! * [`Repo::merge`]: tree-level 3-way merge, `diffy` for files, conflicts are
//!   recorded (markers + list) and never fatal.
//! * Per-file history (Mercurial filelog style): tree entries name a
//!   [`FileVersion`] `{fingerprint, parents, change, generation}`, written by
//!   commit, import, merge and workspaces; moves carry history (exact-contents
//!   detection, or explicit via [`Repo::commit_changes`] /
//!   [`WorkspaceHandle::move_file`]); [`Repo::file_ancestor`] finds a file's
//!   common ancestor. Trees written before versions read as parentless roots.
//!   See `docs/VCS_FINGERPRINT_PLAN.md` §2.1.
//! * [`Repo::workspace`] → [`WorkspaceHandle`]: an Erlang-style branch actor
//!   owning a working copy (dirstate, commit, delete/restore, sync, supervisor
//!   restart on panic), materialized with APFS `clonefile(2)` when possible.
//! * [`Repo::export_git`]: gix export to `refs/heads/malachite/<branch>`.
//! * [`gc`]: snapshot + parallel mark, write barrier and generations,
//!   [`Repo::fsck`], [`Repo::gc`] (dry run by default; a sweep repacks,
//!   moves retired segments to `objects/cruft/` and expires them, see
//!   `docs/VCS_GC_PLAN.md`), [`Repo::gc_recover`] and [`Repo::pin`]. GC is
//!   plumbing: only the daemon and the developer tool `mlc-vcs-dev` call it,
//!   and it never blocks porcelain (writers wait at most [`gc::GATE_BUDGET`],
//!   [`Repo::porcelain_busy`]).
//! * Recovery by intent (porcelain): [`Repo::undo`], [`Repo::deleted_branches`],
//!   [`Repo::recover_branch`]; a change released by GC is
//!   [`VcsError::NoLongerAvailable`].
//!
//! All [`Repo`] methods are blocking; use `spawn_blocking` from async code.

mod diff;
mod error;
mod filelog;
mod fsutil;
pub mod gc;
mod git;
mod id;
mod merge;
mod object;
mod refs;
mod repo;
mod store;
mod tree_ops;
mod workspace;

pub use diff::{MAX_DIFF_INPUT, MAX_DIFF_OUTPUT, is_binary, unified_diff};
pub use error::{Result, VcsError};
pub use fsutil::normalize_rel_path;
pub use gc::{FsckReport, GcOptions, GcReport, PinGuard};
pub use id::{ObjectId, ObjectKind};
pub use object::{Changeset, EntryKind, FileVersion, Tree, TreeEntry, change_key};
pub use refs::OpLogEntry;
pub use repo::{MAX_IMPORT_FILE, MergeOutcome, Repo, RepoOptions};
pub use store::{ObjectStore, StoreStats, WriteSession};
pub use tree_ops::{FileMeta, FlatTree};
pub use workspace::WorkspaceHandle;

/// Default branch name used by the daemon for imported projects.
pub const MAIN_BRANCH: &str = "main";
