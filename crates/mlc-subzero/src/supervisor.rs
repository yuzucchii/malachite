//! The supervisor: one scan thread (proc table + kqueue + enforcement) and the
//! socket server, sharing state behind a mutex. Emits [`SzEvent`]s on a broadcast bus.
//!
//! Each tick: `ProcTable::scan` → estimate deadlines for new processes →
//! lifetimes (bounded past `deadline × grace` / lapsed lease → NeedsAttention +
//! `ProcState::Overdue`; unbounded → NeedsAttention once) → budget violations →
//! `Enforcer::escalate`/`relax`/`tick` → daemons/UI ticks → events.
//! Exited processes feed `Estimator::record` (normal exits only).
//! Shutdown: stop the UI, stop daemons, then TERM/KILL everything still tracked.

use crate::config::Config;
use mlc_protocol::subzero::*;
use mlc_protocol::RpcError;
use tokio::sync::broadcast;

pub struct SubZero;

impl SubZero {
    /// Start supervising and serving `cfg.socket`. Must be called in a Tokio runtime.
    pub async fn start(_cfg: Config) -> anyhow::Result<SubZeroHandle> { todo!("supervisor workstream") }
}

/// Cloneable handle (in-process tests, the binary's main).
#[derive(Clone)]
pub struct SubZeroHandle {
    _private: std::sync::Arc<()>,
}

impl SubZeroHandle {
    pub fn socket_path(&self) -> &std::path::Path { todo!("supervisor workstream") }
    pub fn run_id(&self) -> &str { todo!("supervisor workstream") }
    /// Handle a request in-process, exactly as the server would.
    pub async fn request(&self, _req: SzRequest) -> Result<SzResponse, RpcError> { todo!("supervisor workstream") }
    pub fn subscribe(&self) -> broadcast::Receiver<SzEvent> { todo!("supervisor workstream") }
    pub async fn shutdown(&self) { todo!("supervisor workstream") }
    pub async fn wait(&self) { todo!("supervisor workstream") }
}
