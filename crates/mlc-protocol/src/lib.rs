//! # mlc-protocol — the Malachite contract
//!
//! Every other crate depends on this one; it depends on nothing internal.
//! It defines:
//! * [`ids`]   — strongly typed ULID ids.
//! * [`model`] — the domain: categories (= projects), text channels, forums,
//!   forum threads, messages made of [`model::Part`]s, agents, permissions,
//!   VCS and index summaries.
//! * [`rpc`]   — `Request` / `Response` / `Event` exchanged between the daemon
//!   (`mlcd`) and clients (CLI, GPUI app, MCP bridge).
//! * [`wire`]  — length‑prefixed JSON framing over a Unix socket.
//! * [`paths`] — on-disk locations (data dir, socket path).
//! * [`subzero`] — the sub-zero init system protocol (process supervision).
//! * [`memory`] — memory records and retrieval results.
//! * [`merge`] — merges waiting for decisions (per-file versions, who and why).
//!
//! Changing anything here is a cross-team change: keep it additive.

pub mod ids;
pub mod memory;
pub mod merge;
pub mod model;
pub mod paths;
pub mod rpc;
pub mod subzero;
pub mod wire;

pub use ids::*;
pub use memory::*;
pub use merge::*;
pub use model::*;
pub use rpc::*;

/// Bumped on any incompatible wire change. Checked in `Request::Hello`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Milliseconds since the Unix epoch.
pub type Millis = u64;

/// Current time in [`Millis`].
pub fn now_ms() -> Millis {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
