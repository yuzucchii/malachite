//! UI view-model: entities fed by a [`DataSource`] (daemon via mlc-client, or mock).
//!
//! * [`DataSource`] — `call(Request)` + `events()`; implemented by
//!   [`DaemonSource`] (dedicated Tokio thread, auto-start + reconnect) and
//!   [`MockSource`] (in-memory protocol with a fake streaming agent).
//! * [`StoreState`] — plain data + event reducer (gpui-free, unit tested).
//! * [`AppStore`] — the gpui entity views read (`Deref<Target = StoreState>`)
//!   and call actions on. Install with [`AppStore::init`], fetch with
//!   [`AppStore::global`].
//! * sub-zero slice — [`StoreState::subzero`] ([`SubzeroState`]): supervised
//!   processes, budget, daemons, UI builds and the "Needs you" list, fed by
//!   `Event::Subzero` and fetched on (re)connect
//!   ([`AppStore::refresh_subzero`]; [`SubzeroLink::Unavailable`] when the
//!   daemon has no sub-zero). Actions: `sz_kill`, `sz_extend`, `sz_ack`,
//!   `sz_promote`, `daemon_enable/disable/restart`, `ui_apply`, `ui_rollback`.
//!   The store notifies observers only when the state really changed.
//! * Resource discipline — a room's history is kept only while something
//!   displays it: views hold a [`RoomInterest`] from
//!   [`AppStore::watch_room`] (the selected room is kept too). When the last
//!   guard drops, the messages are evicted; only [`RoomMeta`] (last
//!   activity, preview), unread counts and agent infos stay. Reasoning parts
//!   live only while their message streams.
//! * Change detection — [`StoreState::revision`] (anything),
//!   [`StoreState::meta_revision`] (navigation metadata, not message
//!   content), [`RoomHistory::revision`] (one room's history) and
//!   [`SubzeroState::revision`]. Views compare the ones they render before
//!   calling `cx.notify()`.
//!
//! ```ignore
//! let source: Arc<dyn DataSource> = if mock { Arc::new(MockSource::new()) } else { Arc::new(DaemonSource::start()?) };
//! let store = AppStore::init(source, cx);
//! store.update(cx, |s, cx| s.select_room(Some(room), cx));
//! let task = store.update(cx, |s, cx| s.send_message(room, "hi".into(), cx));
//! ```

pub mod agentic;
mod daemon;
mod mock;
mod source;
mod state;
mod store;

pub use daemon::{DaemonOptions, DaemonSource, find_mlcd};
pub use mock::{MockOptions, MockSource};
pub use source::{BoxFuture, ConnectionState, DataSource, SourceEvent};
pub use state::{
    AttentionReason, EnforcementNotice, Followup, HISTORY_PAGE, LoadState, PREVIEW_CHARS, REFRESH_PAGE, RollbackNotice, RoomHistory,
    RoomMeta, StoreState, SubzeroLink, SubzeroState,
};
pub use agentic::{CommandReply, ComposerToken, MentionCandidate, PostNotice, SlashSuggestion};
pub use store::{AppStore, FinishedMerge, GlobalAppStore, RoomInterest, StoreEvent, is_not_found};

use std::sync::Arc;

/// Pick the data source the app should use: [`MockSource`] when `mock` is
/// true or `MLC_UI_MOCK=1`, otherwise a [`DaemonSource`] (falls back to the
/// mock if the runtime thread cannot be created).
pub fn default_source(mock: bool) -> Arc<dyn DataSource> {
    let env_mock = std::env::var("MLC_UI_MOCK").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if mock || env_mock {
        return Arc::new(MockSource::new());
    }
    match DaemonSource::start() {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::error!("cannot start daemon source ({e}); using mock data");
            Arc::new(MockSource::new())
        }
    }
}
