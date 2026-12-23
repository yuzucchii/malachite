//! Disk space in the store (`mlc_protocol::storage`): mlcd's last word on what its data folder uses, and the requests of
//! Settings → Storage.
//!
//! Nothing is asked before a page asks: `Request::Storage` makes mlcd count. From then on `Event::StorageChanged` keeps
//! [`StorageState::status`] current, also while mlcd counts. An answer that was overtaken by an event is dropped, as with
//! the updates: a late answer must not turn a finished count back into a running one.

use crate::state::StoreState;
use crate::store::{AppStore, unexpected};
use gpui::{AppContext as _, Context, Task};
use mlc_protocol::build::caps;
use mlc_protocol::storage::settings;
use mlc_protocol::{AutoClean, CategoryId, CleanPlan, CleanReport, CleanWhat, Request, Response, StorageKind, StorageShare, StorageStatus};
use serde_json::Value;

/// The part of the store about disk space.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StorageState {
    /// `None`: nobody asked, or mlcd has not answered yet.
    pub status: Option<StorageStatus>,
    /// The store's `revision` when `status` last changed.
    pub revision: u64,
    /// How many `StorageChanged` events were applied.
    pub(crate) events: u64,
}

impl StoreState {
    /// The connected mlcd counts disk space (`storage.v1`).
    pub fn can_storage(&self) -> bool { self.daemon_build.as_ref().is_some_and(|b| b.provides(caps::STORAGE_V1)) }

    /// Replace the numbers. Returns whether they changed (the sidebar's metadata does not move).
    pub fn set_storage(&mut self, status: StorageStatus) -> bool {
        if self.storage.status.as_ref() == Some(&status) {
            return false;
        }
        self.storage.status = Some(status);
        self.touch();
        self.storage.revision = self.revision;
        true
    }
}

impl AppStore {
    /// Ask for the numbers. mlcd answers with what it knows and looks at what changed; `refresh`: also when the last
    /// look was a moment ago. An mlcd without `storage.v1` is not asked.
    pub fn refresh_storage(&mut self, refresh: bool, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        if !self.state.can_storage() {
            return Task::ready(Ok(()));
        }
        let seen = self.state.storage.events;
        let answer = self.source.call(Request::Storage { refresh });
        cx.spawn(async move |this, cx| {
            let status = match answer.await? {
                Response::Storage(s) => s,
                other => return Err(unexpected(other)),
            };
            let _ = this.update(cx, |s, cx| {
                if s.state.storage.events == seen && s.state.set_storage(status) {
                    cx.notify();
                }
            });
            Ok(())
        })
    }

    /// Who holds how much: of one kind or of all, in one project or in all.
    pub fn storage_shares(&mut self, kind: Option<StorageKind>, category: Option<CategoryId>, cx: &mut Context<Self>) -> Task<Result<Vec<StorageShare>, String>> {
        let answer = self.source.call(Request::StorageDetail { kind, category });
        cx.background_spawn(async move {
            match answer.await? {
                Response::StorageShares(s) => Ok(s),
                other => Err(unexpected(other)),
            }
        })
    }

    /// The list of what a cleaning would remove. Nothing goes.
    pub fn plan_cleaning(&mut self, what: CleanWhat, cx: &mut Context<Self>) -> Task<Result<CleanPlan, String>> {
        let answer = self.source.call(Request::PlanCleaning { what: vec![what], agents: Vec::new() });
        cx.background_spawn(async move {
            match answer.await? {
                Response::CleanPlan(p) => Ok(p),
                other => Err(unexpected(other)),
            }
        })
    }

    /// The owner said yes to the list called `plan`: remove what is on it.
    pub fn clean_storage(&mut self, plan: String, cx: &mut Context<Self>) -> Task<Result<CleanReport, String>> {
        let answer = self.source.call(Request::CleanStorage { plan, items: Vec::new() });
        cx.background_spawn(async move {
            match answer.await? {
                Response::Cleaned(r) => Ok(r),
                other => Err(unexpected(other)),
            }
        })
    }

    /// Change the cleaning by itself: only what differs from what mlcd holds is written, the switch last, so that it
    /// never cleans by a limit that is about to change.
    pub fn set_auto_clean(&mut self, new: AutoClean, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let old = self.state.storage.status.as_ref().map(|s| s.auto).unwrap_or_default();
        let writes: Vec<(&str, Value)> = [
            (settings::AFTER_DAYS, Value::from(new.after_days), new.after_days != old.after_days),
            (settings::BELOW_GB, Value::from(new.below_gb), new.below_gb != old.below_gb),
            (settings::AUTO, Value::Bool(new.on), new.on != old.on),
        ]
        .into_iter()
        .filter_map(|(key, value, differs)| differs.then_some((key, value)))
        .collect();
        let source = self.source.clone();
        cx.background_spawn(async move {
            for (key, value) in writes {
                match source.call(Request::SetSetting { key: key.into(), value }).await? {
                    Response::Ok => {}
                    other => return Err(unexpected(other)),
                }
            }
            Ok(())
        })
    }
}
