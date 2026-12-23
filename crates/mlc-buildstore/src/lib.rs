//! The build store: a build folder nobody uses takes little space (docs/specs/build-store.md).
//!
//! A folder is cut into pieces by content ([`cut`]); each distinct piece is kept once for all agents and projects, and
//! about a megabyte of new pieces at a time is compressed together (a frame). [`Store::unpack`] makes the folder again
//! as it was: contents, times, permissions, links and extended attributes, so that the build tool finds nothing to do.
//!
//! * The original goes only after everything it consists of was read back from the store and compared, and only when it did
//!   not change meanwhile ([`Store::pack`], then [`Store::swap`]).
//! * Whatever happens at whatever moment, the folder or its pack is whole. What somebody put in the place of a packed
//!   folder stays, and what is packed comes in beside it. A folder that was unpacked keeps its pack until its files are on
//!   the disk itself, not only in memory.
//! * Only what is damaged is lost: when a piece is not what was stored, a build that is made again ([`Job::again`]) goes, and
//!   of any other folder only the files with that piece ([`Unpacked::missing`]); or when the index has lost something of a
//!   pack ([`Store::lost`]). Any other error keeps it.
//! * A piece goes when no pack refers to it ([`Store::settle`]); space inside of a file of pieces is won back by writing
//!   what is left of it again.
//!
//! [`Presets`] say which folders are builds ([`kinds::find`]). The caller sees to it that nobody uses them ([`in_use`]).

pub mod cut;
mod estimate;
mod in_use;
pub mod kinds;
pub mod learn;
mod pack;
pub mod presets;
mod repair;
mod store;
mod sys;
mod tidy;
mod tree;
mod unpack;

pub use estimate::{Folder, estimate};
pub use in_use::in_use;
pub use kinds::Kind;
pub use learn::Learner;
pub use pack::{Job, Prepared};
pub use presets::Presets;
pub use store::{Lost, Pack, Store, Totals};
pub use tree::{matches, sizes};
pub use unpack::Unpacked;

use std::path::{Path, PathBuf};

/// Where a long piece of work is. The caller's answer `false` stops it, and nothing has changed then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Working,
    /// Every piece is written.
    Written,
    /// Every piece was read back and compared.
    Compared,
    /// The store knows the pack; the folder is still there.
    Recorded,
    /// The folder is out of its place, and goes back when the answer is `false`.
    Aside,
    /// Only the store counts now; the folder is not yet removed.
    Moved,
}

pub type Go<'a> = &'a (dyn Fn(Step) -> bool + Sync);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("build store: {0}")]
    Index(#[from] rusqlite::Error),
    /// The folder is one that is not packed; the reason, in words.
    #[error("{0}")]
    Refused(String),
    #[error("{} changed while it was compressed", .0.display())]
    Changed(PathBuf),
    #[error("stopped")]
    Stopped,
    /// The pack is not what was stored. A build that can be made again is gone from the store.
    #[error("the compressed build {} is damaged ({why})", folder.display())]
    Damaged { folder: PathBuf, why: String },
    #[error("{needs} bytes are needed and {free} are free")]
    NoSpace { needs: u64, free: u64 },
}

impl Error {
    /// What does not fit on the disk (`needs` bytes in `dir`) is told apart from everything else that can go wrong there.
    fn full(self, dir: &Path, needs: u64) -> Error {
        let full = match &self {
            Error::Io { source, .. } => matches!(source.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)),
            Error::Index(e) => e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull),
            _ => false,
        };
        if full { Error::NoSpace { needs, free: free(dir).unwrap_or(0) } } else { self }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

fn at(path: &Path) -> impl FnOnce(std::io::Error) -> Error { move |source| Error::Io { path: path.to_path_buf(), source } }

/// Bytes free on the volume of `p`.
pub fn free(p: &Path) -> Option<u64> {
    let path = sys::c_path(p).ok()?;
    // SAFETY: a zeroed statvfs is valid, the path ends in NUL and both live through the call.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(path.as_ptr(), &mut st) };
    #[allow(clippy::unnecessary_cast)]
    (rc == 0).then(|| st.f_bavail as u64 * st.f_frsize as u64)
}

/// `threads` for one piece of work. `quiet`: they step back for everybody else.
fn pool(threads: usize, quiet: bool) -> Result<rayon::ThreadPool> {
    let b = rayon::ThreadPoolBuilder::new().num_threads(threads.max(1)).thread_name(|i| format!("buildstore-{i}"));
    let b = if quiet { b.start_handler(|_| sys::step_back()) } else { b };
    b.build().map_err(|e| Error::Refused(format!("no threads: {e}")))
}
