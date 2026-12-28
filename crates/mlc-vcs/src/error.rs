//! Error type of the VCS.

use mlc_protocol::ChangesetId;
use std::path::PathBuf;

/// Every fallible VCS operation returns this error.
#[derive(Debug, thiserror::Error)]
pub enum VcsError {
    #[error("io error at {path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error("io error: {0}")]
    IoPlain(#[from] std::io::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("no such branch: {0}")]
    NoSuchBranch(String),
    #[error("branch already exists: {0}")]
    BranchExists(String),
    #[error("invalid branch name: {0}")]
    InvalidBranchName(String),
    #[error("invalid path: {0}")]
    InvalidPath(String),
    /// Compare-and-swap of a branch head failed (somebody else moved it).
    #[error("branch {branch} moved concurrently (expected {expected}, found {found})")]
    Stale { branch: String, expected: String, found: String },
    /// The working copy has uncommitted changes and the operation needs it clean.
    #[error("working copy has uncommitted changes")]
    Dirty,
    #[error("corrupt repository data: {0}")]
    Corrupt(String),
    /// A merge that has to be clean is not: the conflicting paths.
    #[error("conflicts in {}", .0.join(", "))]
    Conflict(Vec<String>),
    #[error("branch {0} has changesets that this would drop (not a fast-forward)")]
    NotFastForward(String),
    /// History from outside refers to something that was not sent.
    #[error("incomplete history: {0}")]
    Incomplete(String),
    /// Data from outside that is malformed or unsafe to use.
    #[error("refused: {0}")]
    Invalid(String),
    #[error("too large: {0}")]
    TooLarge(String),
    #[error("git: {0}")]
    Git(String),
    #[error("not a git repository: {0}")]
    NotAGitRepo(PathBuf),
    /// The branch actor is gone (closed).
    #[error("workspace actor is closed")]
    ActorClosed,
    /// The branch actor panicked while handling this request; it has been restarted.
    #[error("workspace actor crashed while handling the request (restarted)")]
    ActorCrashed,
    /// A change that existed once but was released by storage upkeep after
    /// its history window. Shown to people as "this change is no longer available".
    #[error("this change is no longer available ({0})")]
    NoLongerAvailable(String),
    /// Undo has nothing left on the branch (creation, deletion or the history window).
    #[error("nothing more to undo on {0}")]
    NothingToUndo(String),
    /// The last step of `main` brought commits of the project's git repository ([`crate::Repo::sync_git`]).
    #[error("the last change came from git")]
    CameFromGit,
    /// The branch has nothing of this change any more: it was undone before.
    #[error("{branch} has nothing of change {} any more", .change.short())]
    AlreadyUndone { branch: String, change: ChangesetId },
    /// A change cannot be undone on its own: later changes built on these files.
    #[error("later changes built on files of it: {}", .0.join(", "))]
    BuiltOn(Vec<String>),
    /// The deleted branch is outside the history window (or was never deleted).
    #[error("{0} can no longer be recovered")]
    NotRecoverable(String),
    /// A pending merge cannot land yet: these files still need a decision.
    #[error("files that still need a decision: {}", .0.join(", "))]
    Unresolved(Vec<String>),
    /// Somebody merges `from` into `into` and has chosen something in that
    /// waiting merge already: it is theirs to finish.
    #[error("somebody is merging {from} into {into} and has decided a part of it")]
    MergeBegun { from: String, into: String },
    /// The working copy's last change waits for a decision on merge `.0`
    /// (it raced a concurrent change to its branch); commit and sync wait too.
    #[error("this working copy's last change is waiting for a merge decision ({0})")]
    MergePending(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T, E = VcsError> = std::result::Result<T, E>;

pub(crate) trait IoCtx<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T>;
}

impl<T> IoCtx<T> for std::io::Result<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T> {
        self.map_err(|source| VcsError::Io { path: path.into(), source })
    }
}

impl VcsError {
    /// True when the error means "the thing does not exist" (including a
    /// change released by storage upkeep, [`VcsError::NoLongerAvailable`]).
    pub fn is_not_found(&self) -> bool {
        match self {
            VcsError::NotFound(_) | VcsError::NoSuchBranch(_) | VcsError::NoLongerAvailable(_) => true,
            VcsError::Io { source, .. } | VcsError::IoPlain(source) => source.kind() == std::io::ErrorKind::NotFound,
            _ => false,
        }
    }
}
