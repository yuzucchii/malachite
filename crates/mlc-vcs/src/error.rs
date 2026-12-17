//! Error type of the VCS.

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
    /// True when the error means "the thing does not exist".
    pub fn is_not_found(&self) -> bool {
        match self {
            VcsError::NotFound(_) | VcsError::NoSuchBranch(_) => true,
            VcsError::Io { source, .. } | VcsError::IoPlain(source) => source.kind() == std::io::ErrorKind::NotFound,
            _ => false,
        }
    }
}
