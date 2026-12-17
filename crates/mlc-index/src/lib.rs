//! Codebase index: file manifest, tree-sitter symbols, fuzzy AST search, grep, token-budgeted repo map.
//!
//! ```no_run
//! # fn main() -> mlc_index::Result<()> {
//! let index = mlc_index::CodeIndex::open("/tmp/idx", "/path/to/project")?;
//! let stats = index.refresh()?;                  // incremental (mtime/size → BLAKE3 → parse)
//! let hits = index.search_symbols("parse", 20);  // fuzzy symbol search
//! let map = index.repo_map(2_000, Some("parser"));
//! # let _ = (stats, hits, map); Ok(()) }
//! ```

mod extract;
pub mod fuzzy;
mod grep;
mod index;
mod lang;
mod repomap;
mod search;
mod watch;

pub use extract::{Symbol, extract_symbols};
pub use fuzzy::{FuzzyMatcher, FuzzyQuery};
pub use grep::GrepOptions;
pub use index::{CodeIndex, RefreshReport, SNAPSHOT_FILE};
pub use lang::Lang;
pub use repomap::{RepoMap, estimate_tokens};
pub use search::FileHit;
pub use watch::{DEFAULT_DEBOUNCE, IndexWatcher};

/// Re-exported protocol types returned by the index.
pub use mlc_protocol::{GrepHit, IndexStats, SymbolHit, SymbolKind};

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("io error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("snapshot: {0}")]
    Snapshot(String),
    #[error("invalid regex: {0}")]
    Regex(#[from] regex::Error),
    #[error("not indexed: {0}")]
    NotFound(String),
    #[error("watch: {0}")]
    Watch(#[from] notify::Error),
    #[error("task: {0}")]
    Join(String),
}

impl IndexError {
    pub(crate) fn io(path: impl AsRef<std::path::Path>, source: std::io::Error) -> Self {
        IndexError::Io { path: path.as_ref().display().to_string(), source }
    }
}

pub type Result<T, E = IndexError> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    #[test]
    fn handle_is_send_sync() {
        fn assert_send_sync<T: Send + Sync + Clone + 'static>() {}
        assert_send_sync::<super::CodeIndex>();
        fn assert_send<T: Send>() {}
        assert_send::<super::IndexWatcher>();
    }
}
