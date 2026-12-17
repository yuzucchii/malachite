use mlc_protocol::{ErrorCode, RpcError};

/// Errors returned by [`crate::Store`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The addressed entity does not exist (e.g. renaming an unknown channel).
    #[error("{0} not found")]
    NotFound(String),
    /// A UNIQUE / FOREIGN KEY / NOT NULL constraint failed
    /// (duplicate id on insert, parent row missing, …).
    #[error("constraint violation: {0}")]
    Constraint(String),
    /// The database was written by a newer Malachite.
    #[error("database schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: u32, supported: u32 },
    #[error("sqlite: {0}")]
    Sqlite(rusqlite::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            StoreError::Constraint(e.to_string())
        } else {
            StoreError::Sqlite(e)
        }
    }
}

impl StoreError {
    pub fn is_not_found(&self) -> bool { matches!(self, StoreError::NotFound(_)) }
    pub fn is_constraint(&self) -> bool { matches!(self, StoreError::Constraint(_)) }
    pub(crate) fn not_found(what: impl std::fmt::Display) -> Self { StoreError::NotFound(what.to_string()) }
}

impl From<StoreError> for RpcError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound(what) => RpcError::not_found(what),
            StoreError::Constraint(m) => RpcError::new(ErrorCode::Conflict, m),
            other => RpcError::internal(other),
        }
    }
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;
