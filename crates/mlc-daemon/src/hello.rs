//! The daemon's identity for `Hello` (docs/specs/updates.md §3.4). **Owner: work package D (`buildinfo`).**
//!
//! mlcd tells every client who it is ([`build_info`]) and notes who the client is ([`note_client`]). The note
//! is a debug log line and nothing else: a client is never refused because of its build, however old or new
//! (the client decides what to do with the daemon's answer, §3.3).

use mlc_protocol::BuildInfo;
use mlc_protocol::build::{self, Compat};

/// What mlcd says about itself: the build, every capability it provides and its store schema.
pub(crate) fn build_info() -> BuildInfo {
    let mut b = mlc_protocol::build::current("mlcd");
    b.store_schema = mlc_store::SCHEMA_VERSION;
    b
}

/// How `client`'s build fits this daemon, for the log. `None` is a client that predates the handshake.
pub(crate) fn compat_of(client_build: Option<&BuildInfo>) -> Compat {
    // `compat(me, peer)`: the daemon is `me`, so `PeerTooOld` below reads "the client is too old for mlcd".
    build::compat_with(&build_info(), client_build)
}

/// Log a client's `Hello` at debug with its compatibility result. Never fails and never refuses.
pub(crate) fn note_client(client: &str, client_build: Option<&BuildInfo>) {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let compat = compat_of(client_build);
    match client_build {
        Some(b) => tracing::debug!(
            client,
            component = %b.component,
            version = %b.version,
            commit = %b.commit,
            api = b.api,
            compat = ?compat,
            "client connected"
        ),
        None => tracing::debug!(client, compat = ?compat, "client connected without a build (it predates the handshake)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daemon_provides_everything_and_knows_its_schema() {
        let b = build_info();
        assert_eq!(b.component, "mlcd");
        assert_eq!(b.store_schema, mlc_store::SCHEMA_VERSION);
        for cap in build::caps::DAEMON {
            assert!(b.provides(cap), "missing {cap}");
        }
    }

    #[test]
    fn clients_are_judged_but_never_refused() {
        // A GUI build fits a daemon that provides what it wants; a client without a build is "unknown".
        assert_eq!(compat_of(Some(&build::current("malachite-ui"))), Compat::Ok);
        assert_eq!(compat_of(None), Compat::PeerUnknown);
        let mut old = build::current("mlc");
        old.api = 0;
        assert!(matches!(compat_of(Some(&old)), Compat::PeerTooOld { .. }));
        // Logging a client of any shape does not panic.
        note_client("t", Some(&old));
        note_client("t", None);
    }
}
