//! Typed helpers for the GUI-port requests: forks (`ForkRoom`) and read-only
//! project files (`ListFiles`, `ReadFile`, `Outline`). Additive.

use crate::{Client, ClientError, Result};
use mlc_protocol::files::{FileContents, FileEntry};
use mlc_protocol::manage::ForkResult;
use mlc_protocol::*;

fn unexpected<T>(r: Response) -> Result<T> { Err(ClientError::Unexpected(Box::new(r))) }

impl Client {
    /// `ForkRoom`: copy `room` (up to and including `through`) into `into` or a
    /// new sibling room, with copies of its agents when `agents` (or only `only_agent`).
    pub async fn fork_room(
        &self,
        room: Room,
        through: Option<MessageId>,
        into: Option<Room>,
        agents: bool,
        only_agent: Option<AgentId>,
    ) -> Result<ForkResult> {
        match self.call(Request::ForkRoom { room, through, into, agents, only_agent }).await? {
            Response::Forked(f) => Ok(f),
            other => unexpected(other),
        }
    }

    /// `ListFiles`: the project's files on `branch` (`None` = `main`), sorted by path.
    pub async fn list_files(&self, category: CategoryId, branch: Option<String>) -> Result<Vec<FileEntry>> {
        match self.call(Request::ListFiles { category, branch }).await? {
            Response::Files(v) => Ok(v),
            other => unexpected(other),
        }
    }

    /// `ReadFile`: one file on `branch` (`None` = `main`), text cut at `max_bytes`.
    pub async fn read_file(&self, category: CategoryId, path: impl Into<String>, branch: Option<String>, max_bytes: Option<u64>) -> Result<FileContents> {
        match self.call(Request::ReadFile { category, path: path.into(), branch, max_bytes }).await? {
            Response::FileContents(f) => Ok(f),
            other => unexpected(other),
        }
    }

    /// `Outline`: the symbols defined in one file, in source order.
    pub async fn outline(&self, category: CategoryId, path: impl Into<String>) -> Result<Vec<SymbolHit>> {
        match self.call(Request::Outline { category, path: path.into() }).await? {
            Response::Symbols(v) => Ok(v),
            other => unexpected(other),
        }
    }
}
