//! The daemon's identity for `Hello` (docs/specs/updates.md §3.4). **Owner: work package D (`buildinfo`).**

use mlc_protocol::BuildInfo;

/// What mlcd says about itself: the build, every capability it provides and its store schema.
pub(crate) fn build_info() -> BuildInfo {
    let mut b = mlc_protocol::build::current("mlcd");
    b.store_schema = mlc_store::SCHEMA_VERSION;
    b
}
