//! # mlc — the Malachite command line client
//!
//! A thin client of `mlcd` over [`mlc_client`]. Every command that needs
//! `mlcd` first requires sub-zero, Malachite's init system, and refuses to run
//! without it (see [`subzero`]). The binary (`src/main.rs`)
//! only parses arguments and calls [`run`]. Modules are public so the pure
//! pieces (room addressing, formatting, live rendering) can be reused and
//! tested.
//!
//! Every invocation has a defined end (create-wait-delete, see [`lifetime`]):
//! one-shot commands have a 30 s deadline, follow and REPL modes leave after
//! 10 minutes without activity, `--for` overrides both, and `mlc mcp` ends with
//! its stdin, its parent or its mlcd connection.

pub mod adk;
pub mod agentx;
pub mod chat;
pub mod cli;
pub mod commands;
pub mod daemon;
pub mod format;
pub mod goal;
pub mod hub;
pub mod import; // T3 Code history (mlc_protocol::history)
pub mod keys;
pub mod lifetime;
pub mod live;
pub mod mcp;
pub mod mcp_servers;
pub mod nudge;
pub mod storage;
pub mod storage_builds;
pub mod policy;
pub mod memory;
pub mod merge;
pub mod merges;
pub mod providers;
pub mod room;
pub mod schedule; // C3
pub mod skills; // D2
pub mod style;
pub mod subzero;
pub mod update;
pub mod version;
pub mod watch;
pub mod workflow;

pub use cli::Cli;
pub use commands::{Ctx, run};

use std::io::Write;

/// Write to stdout and flush. Exits quietly if stdout is gone (EPIPE).
pub fn out(s: &str) {
    if s.is_empty() {
        return;
    }
    let mut so = std::io::stdout().lock();
    if so.write_all(s.as_bytes()).and_then(|_| so.flush()).is_err() {
        std::process::exit(0);
    }
}

/// [`out`] plus a newline.
pub fn outln(s: &str) {
    let mut line = String::with_capacity(s.len() + 1);
    line.push_str(s);
    line.push('\n');
    out(&line);
}

/// Pretty JSON to stdout.
pub fn out_json<T: serde::Serialize + ?Sized>(v: &T) {
    match serde_json::to_string_pretty(v) {
        Ok(s) => outln(&s),
        Err(e) => eprintln!("error: cannot encode JSON: {e}"),
    }
}
