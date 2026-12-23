//! Builds in [`super::MockSource`] (docs/specs/build-store.md), so the row in the settings works in `malachite --mock` and
//! in tests: the first agents have a build each, compressing and deleting only change what is told, and the settings are
//! checked as the daemon checks them. An estimate is asked for before there is one.

use super::{Db, MockInner, not_found, rpc_err};
use mlc_protocol::*;
use std::collections::BTreeSet;

/// Languages and sizes of the builds, one per agent.
const BUILDS: [(&str, u64); 3] = [("rust", 5_376_000_000), ("node", 412_000_000), ("rust", 921_000_000)];

#[derive(Default)]
pub(super) struct MockBuilds {
    compressed: BTreeSet<AgentId>,
    deleted: BTreeSet<AgentId>,
    estimate: Option<BuildEstimate>,
}

fn status(db: &Db) -> BuildsStatus {
    let mut st = BuildsStatus {
        settings: BuildStoreSettings::read(|k| db.settings.get(k).cloned()),
        builds: Vec::new(),
        compressed_from: 0,
        compressed_to: 0,
        estimate: db.builds.estimate.clone(),
        doing: None,
        kept: Vec::new(),
        languages: ["go", "node", "python", "rust", "swift"].map(String::from).to_vec(),
    };
    for (a, (language, bytes)) in db.agents.iter().zip(BUILDS) {
        if db.builds.deleted.contains(&a.id) {
            continue;
        }
        let compressed = db.builds.compressed.contains(&a.id);
        st.builds.push(AgentBuild {
            agent: a.id,
            agent_name: a.spec.name.clone(),
            project: a.category,
            language: language.into(),
            path: format!("/data/target/{}", a.id).into(),
            state: if compressed { BuildState::Compressed } else { BuildState::Plain },
            bytes,
            last_used_ms: a.created_ms,
        });
        if compressed {
            st.compressed_from += bytes;
            st.compressed_to += bytes / 6;
        }
    }
    st
}

impl MockInner {
    pub(super) fn handle_builds(&self, db: &mut Db, what: BuildsRequest) -> Result<Response, String> {
        let known = |db: &Db, id: AgentId| if db.agents.iter().any(|a| a.id == id) { Ok(()) } else { Err(not_found(format!("agent {id}"))) };
        match what {
            BuildsRequest::Status => {}
            BuildsRequest::Estimate => {
                let all: u64 = status(db).builds.iter().map(|b| b.bytes).sum();
                db.builds.estimate = Some(BuildEstimate { at_ms: now_ms(), bytes: [all, all / 6, all / 8, all / 60], sampled: all.min(128 << 20) });
            }
            BuildsRequest::Compress { agent } => {
                if let Some(id) = agent {
                    known(db, id)?;
                }
                let ids: Vec<AgentId> = db.agents.iter().map(|a| a.id).filter(|id| agent.is_none_or(|a| a == *id)).collect();
                db.builds.compressed.extend(ids);
            }
            BuildsRequest::Restore { agent, folder } => {
                if let Some(id) = agent {
                    known(db, id)?;
                }
                let at = |id: &AgentId| folder.as_ref().is_none_or(|f| f.ends_with(id.to_string()));
                db.builds.compressed.retain(|id| agent.is_some_and(|a| a != *id) || !at(id));
            }
            BuildsRequest::Delete { agents } => db.builds.deleted.extend(agents),
        }
        Ok(Response::Builds(status(db)))
    }

    /// `SetSetting` of `storage.builds.*`.
    pub(super) fn set_builds_setting(&self, db: &mut Db, key: String, value: serde_json::Value) -> Result<Response, String> {
        buildstore::check_setting(&key, &value).map_err(|e| rpc_err(ErrorCode::BadRequest, e))?;
        db.settings.insert(key, value);
        Ok(Response::Ok)
    }
}
