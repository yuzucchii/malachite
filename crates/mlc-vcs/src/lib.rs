//! # mlc-vcs — Mercurial-inspired, actor-based VCS for massively concurrent agent edits
//!
//! * [`ObjectStore`]: BLAKE3 content addressing, zstd compression, one
//!   append-only segment file per writer, mmap reads, index checkpoint.
//! * Model: blobs, per-directory [`Tree`]s (structural sharing) and
//!   [`Changeset`]s, rmp-encoded; ids are BLAKE3 of `[kind] ++ encoding`.
//! * Branches: `refs.json` (atomic replace) + append-only op log, with
//!   compare-and-swap per branch ([`Repo::undo`], crash recovery by replay).
//! * [`Repo::merge`]: per-file merge engine (plan §5): a file both sides
//!   changed is decided along its own history (same contents, one side
//!   changed since the file's ancestor, descendant wins, `diffy` premerge);
//!   moves on one side are followed. Anything left is a **pending merge**
//!   stored off the target branch ([`Repo::pending_merges`],
//!   [`Repo::resolve_merge_file`] with who and why, [`Repo::finish_merge`],
//!   [`Repo::abort_merge`], [`Repo::clear_merge_decision`],
//!   [`Repo::merge_file_parts`], [`Repo::merge_file_contents`] for "pull
//!   code"); no conflict markers are ever written. See
//!   `docs/VCS_FINGERPRINT_PLAN.md` §5.1.
//! * Per-file history (Mercurial filelog style): tree entries name a
//!   [`FileVersion`] `{fingerprint, parents, change, generation}`, written by
//!   commit, import, merge and workspaces; moves carry history (exact-contents
//!   detection, or explicit via [`Repo::commit_changes`] /
//!   [`WorkspaceHandle::move_file`]); [`Repo::file_ancestor`] finds a file's
//!   common ancestor. Trees written before versions read as parentless roots.
//!   See `docs/VCS_FINGERPRINT_PLAN.md` §2.1.
//! * [`Repo::workspace`] → [`WorkspaceHandle`]: an Erlang-style branch actor
//!   owning a working copy (dirstate, commit, delete/restore, sync, supervisor
//!   restart on panic). Each file of a working copy is an APFS `clonefile(2)`
//!   clone of its entry in the shared fingerprint cache
//!   (`<cache>/<aa>/<fingerprint>`, written once, read-only;
//!   [`RepoOptions::fp_cache`]), so copies share disk blocks; moving to
//!   another change re-links only the changed paths. GC releases entries no
//!   head or workspace needs. See `docs/VCS_FINGERPRINT_PLAN.md` §4.
//! * [`Repo::export_git`]: gix export to `refs/heads/malachite/<branch>`, on top of
//!   the commit the project's folder had when Malachite took it over.
//!   [`Repo::sync_git`]: a git branch and `main` stay the same by themselves.
//! * Exchange with other repositories (`docs/specs/remotes.md`): [`Repo::range`]
//!   and [`Repo::objects`] find what the other side lacks, [`Repo::send_pack`] and
//!   [`Repo::receive_pack`] carry it over, [`Repo::push`] moves the branches.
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
mod folder;
mod fpcache;
mod fsutil;
pub mod gc;
mod git;
mod git_run;
mod git_sync;
mod id;
mod lines;
mod merge;
mod object;
mod pending;
mod refs;
mod remote;
mod repo;
mod store;
mod tree_ops;
mod workspace;

pub use diff::{MAX_DIFF_INPUT, MAX_DIFF_OUTPUT, is_binary, unified_diff};
pub use error::{Result, VcsError};
pub use folder::PERSON_BRANCH;
pub use fsutil::{is_ignored, is_there, normalize_rel_path, recorded_in};
pub use gc::{FsckReport, GcOptions, GcReport, PinGuard};
pub use git_run::find_git_in;
pub use git_sync::{GIT_BRANCH, GitSync};
pub use id::{ObjectId, ObjectKind};
pub use merge::MergeContent;
pub use object::{Changeset, EntryKind, FileVersion, Tree, TreeEntry, change_key};
pub use pending::{
    MergeCandidate, MergeChoice, MergeFile, MergePick, MergeQuestion, MergeResolution, MergeSide, MergeVersion, PendingMerge,
};
pub use refs::OpLogEntry;
pub use remote::{Inspected, PACK_TYPE, RefUpdate};
pub use repo::{
    Comparison, FolderScan, Landed, LogPage, MAX_DIFF_FILES, MAX_IMPORT_FILE, MergeOutcome, MergePreview, Repo, RepoOptions,
};
pub use store::{ObjectStore, StoreStats, WriteSession};
pub use tree_ops::{FileMeta, FlatTree};
pub use workspace::{PutAway, UnsavedIn, WorkspaceHandle};

/// Default branch name used by the daemon for imported projects.
pub const MAIN_BRANCH: &str = "main";
