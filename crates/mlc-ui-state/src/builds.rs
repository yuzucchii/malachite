//! The builds of agents in the store (docs/specs/build-store.md). Nothing is kept here: only the row in the settings shows
//! them, and only while it is open.

use crate::source::DataSource;
use crate::state::StoreState;
use crate::store::{AppStore, unexpected};
use gpui::{Context, Task};
use mlc_protocol::build::caps;
use mlc_protocol::{BuildsRequest, BuildsStatus, Request, Response};
use serde_json::Value;

impl StoreState {
    /// The daemon compresses builds.
    pub fn can_compress_builds(&self) -> bool { self.daemon_build.as_ref().is_some_and(|b| b.provides(caps::BUILDS_V1)) }
}

impl AppStore {
    /// Ask about the builds, or have something done with them: it is done when the answer comes.
    pub fn builds(&self, what: BuildsRequest, cx: &mut Context<Self>) -> Task<Result<BuildsStatus, String>> {
        let source = self.source.clone();
        cx.background_executor().spawn(async move { ask(&*source, what).await })
    }

    /// Write settings of the build store ([`mlc_protocol::BuildStoreSettings::change`]), one after the other, and ask what
    /// holds then. The first refusal ends it.
    pub fn set_builds(&self, writes: Vec<(&'static str, Value)>, cx: &mut Context<Self>) -> Task<Result<BuildsStatus, String>> {
        let source = self.source.clone();
        cx.background_executor().spawn(async move {
            for (key, value) in writes {
                match source.call(Request::SetSetting { key: key.into(), value }).await? {
                    Response::Ok => {}
                    other => return Err(unexpected(other)),
                }
            }
            ask(&*source, BuildsRequest::Status).await
        })
    }
}

async fn ask(source: &dyn DataSource, what: BuildsRequest) -> Result<BuildsStatus, String> {
    match source.call(Request::Builds(what)).await? {
        Response::Builds(s) => Ok(s),
        other => Err(unexpected(other)),
    }
}
