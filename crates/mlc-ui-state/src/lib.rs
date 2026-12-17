//! UI view-model: entities fed by a [`DataSource`] (daemon via mlc-client, or mock).
//!
//! * [`DataSource`] — `call(Request)` + `events()`; implemented by
//!   [`DaemonSource`] (dedicated Tokio thread, auto-start + reconnect) and
//!   [`MockSource`] (in-memory protocol with a fake streaming agent).
//! * [`StoreState`] — plain data + event reducer (gpui-free, unit tested).
//! * [`AppStore`] — the gpui entity views read (`Deref<Target = StoreState>`)
//!   and call actions on. Install with [`AppStore::init`], fetch with
//!   [`AppStore::global`].
//!
//! ```ignore
//! let source: Arc<dyn DataSource> = if mock { Arc::new(MockSource::new()) } else { Arc::new(DaemonSource::start()?) };
//! let store = AppStore::init(source, cx);
//! store.update(cx, |s, cx| s.select_room(Some(room), cx));
//! let task = store.update(cx, |s, cx| s.send_message(room, "hi".into(), cx));
//! ```

mod daemon;
mod mock;
mod source;
mod state;
mod store;

pub use daemon::{DaemonOptions, DaemonSource, find_mlcd};
pub use mock::{MockOptions, MockSource};
pub use source::{BoxFuture, ConnectionState, DataSource, SourceEvent};
pub use state::{Followup, HISTORY_PAGE, LoadState, REFRESH_PAGE, RoomHistory, StoreState};
pub use store::{AppStore, GlobalAppStore, StoreEvent};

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
