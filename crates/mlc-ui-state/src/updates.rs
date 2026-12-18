//! Updates in the store (docs/specs/updates.md §8, §9): the update service's status, the releases sub-zero
//! reports and the actions that drive them.
//!
//! * [`StoreState::update`] is mlcd's [`UpdateStatus`]; `Event::UpdateChanged` replaces it and the `update_*`
//!   actions apply the answer they get. An answer to a request is dropped when an `UpdateChanged` event
//!   arrived while it was in flight: the event is at least as new, and a late answer must never roll the
//!   progress bar back.
//! * The sub-zero slice learns [`ReleaseInfo`]s (`SzResponse::Release(s)`, `SzEvent::ReleaseChanged`), and keeps
//!   plain notices, like [`crate::RollbackNotice`], for `ReleaseRolledBack` and `UiFellBack`, shown until
//!   dismissed. `SzEvent::DaemonStale` and `DaemonInfo::stale` feed [`StoreState::daemon_is_stale`].
//! * Actions return `Task<Result<(), String>>`. `update_status` and `update_check` are *quiet*: their error
//!   (`Unavailable: no update feed is configured: set updates.url`) is only returned, because the caller shows
//!   it next to the button; the others also report it like any action.
//! * Which daemon can do this at all is [`StoreState::can_update`]: it provides `updates.v1`. An mlcd that
//!   reported no capabilities has no update service and is never asked.

use crate::state::{StoreState, SubzeroState};
use crate::store::{AppStore, unexpected};
use gpui::{Context, Task};
use mlc_protocol::build::caps;
use mlc_protocol::subzero::{ReleaseInfo, ReleaseStatus};
use mlc_protocol::{ApplyWhen, Millis, Request, Response, UpdatePhase, UpdateStatus, now_ms};

/// The daemon whose staleness the GUI reports.
pub const MLCD: &str = "mlcd";

/// `SzEvent::ReleaseRolledBack`: sub-zero went back to the previous release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseRollbackNotice {
    pub from: String,
    pub to: String,
    pub reason: String,
    pub at_ms: Millis,
}

/// `SzEvent::UiFellBack`: a custom UI no longer fit the active release, the shipped UI took over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiFallbackNotice {
    pub from: String,
    pub to: String,
    pub reason: String,
    pub at_ms: Millis,
}

/// `SzEvent::DaemonStale`: the binary a daemon runs was replaced on disk after the process started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaleNotice {
    pub running_since_ms: Millis,
    pub binary_mtime_ms: Millis,
}

impl SubzeroState {
    pub fn release(&self, id: &str) -> Option<&ReleaseInfo> { self.releases.iter().find(|r| r.id == id) }

    /// The release `releases/current` points at.
    pub fn active_release(&self) -> Option<&ReleaseInfo> { self.releases.iter().find(|r| r.active) }

    /// The release `releases/previous` points at.
    pub fn previous_release(&self) -> Option<&ReleaseInfo> { self.releases.iter().find(|r| r.previous) }

    /// Replace the release list (sub-zero's `ListReleases`).
    pub fn set_releases(&mut self, mut releases: Vec<ReleaseInfo>) -> bool {
        sort_releases(&mut releases);
        if self.releases == releases {
            return false;
        }
        self.releases = releases;
        self.bump()
    }

    /// Insert or replace a release. Only one is `active` and one `previous`.
    pub fn upsert_release(&mut self, r: ReleaseInfo) -> bool {
        if self.releases.contains(&r) {
            return false;
        }
        for x in self.releases.iter_mut().filter(|x| x.id != r.id) {
            if r.active {
                x.active = false;
            }
            if r.previous {
                x.previous = false;
            }
        }
        match self.releases.iter_mut().find(|x| x.id == r.id) {
            Some(x) => *x = r,
            None => self.releases.push(r),
        }
        sort_releases(&mut self.releases);
        self.bump()
    }

    /// `SzEvent::ReleaseRolledBack`: `from` is marked bad, `to` is the active release again.
    pub(crate) fn release_rolled_back(&mut self, from: &str, to: &str, reason: &str) -> bool {
        self.release_rollback = Some(ReleaseRollbackNotice { from: from.into(), to: to.into(), reason: reason.into(), at_ms: now_ms() });
        for r in self.releases.iter_mut() {
            if r.id == from {
                r.status = ReleaseStatus::Bad;
                r.active = false;
            } else if r.id == to {
                r.active = true;
                r.previous = false;
            }
        }
        self.bump()
    }

    /// `SzEvent::UiFellBack`.
    pub(crate) fn ui_fell_back(&mut self, from: &str, to: &str, reason: &str) -> bool {
        self.ui_fallback = Some(UiFallbackNotice { from: from.into(), to: to.into(), reason: reason.into(), at_ms: now_ms() });
        self.bump()
    }

    /// `SzEvent::DaemonStale`: remember it, and flag the daemon in the list when it is there.
    pub(crate) fn daemon_stale(&mut self, name: &str, running_since_ms: Millis, binary_mtime_ms: Millis) -> bool {
        let notice = StaleNotice { running_since_ms, binary_mtime_ms };
        let mut changed = self.stale_daemons.insert(name.to_string(), notice) != Some(notice);
        if let Some(d) = self.daemons.iter_mut().find(|d| d.name == name)
            && !d.stale
        {
            d.stale = true;
            changed = true;
        }
        if changed { self.bump() } else { false }
    }

    pub fn clear_release_rollback(&mut self) -> bool {
        if self.release_rollback.take().is_some() { self.bump() } else { false }
    }

    pub fn clear_ui_fallback(&mut self) -> bool {
        if self.ui_fallback.take().is_some() { self.bump() } else { false }
    }
}

/// Newest first.
fn sort_releases(list: &mut [ReleaseInfo]) {
    list.sort_by(|a, b| b.installed_ms.cmp(&a.installed_ms).then(b.id.cmp(&a.id)));
}

impl StoreState {
    /// The connected mlcd provides the update service (`updates.v1`). False for an mlcd that sent no
    /// `BuildInfo`: it predates the service.
    pub fn can_update(&self) -> bool { self.daemon_build.as_ref().is_some_and(|b| b.provides(caps::UPDATES_V1)) }

    /// Replace the update status. Returns whether it changed (the sidebar's metadata does not move: progress
    /// events are frequent and only the update views care).
    pub fn set_update(&mut self, status: UpdateStatus) -> bool {
        if self.update == status {
            return false;
        }
        self.update = status;
        self.touch();
        true
    }

    /// A release is downloaded, verified and waits for a human (status-bar chip "Update ready").
    pub fn update_ready(&self) -> bool { self.update.staged.is_some() && !matches!(self.update.phase, UpdatePhase::Applying) }

    /// The update service is working (checking, downloading or switching releases).
    pub fn update_busy(&self) -> bool {
        matches!(self.update.phase, UpdatePhase::Checking | UpdatePhase::Downloading { .. } | UpdatePhase::Applying)
    }

    /// The running mlcd was started from a binary that has been replaced since (restart it to run the
    /// current code). Learned from the daemon list's `stale` flag and from `SzEvent::DaemonStale`.
    pub fn daemon_is_stale(&self) -> bool {
        self.subzero.daemon(MLCD).is_some_and(|d| d.stale) || self.subzero.stale_daemons.contains_key(MLCD)
    }
}

impl AppStore {
    /// One of the update requests; every one answers `Response::Update`. `report` toasts a failure.
    fn update_request(&mut self, request: Request, report: bool, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let seen = self.state.update_events;
        let fut = self.source.call(request);
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(|r| match r {
                Response::Update(s) => Ok(s),
                other => Err(unexpected(other)),
            });
            let out = res.as_ref().map(|_| ()).map_err(|e| e.clone());
            let _ = this.update(cx, |store, cx| match res {
                // An event that came meanwhile is at least as new as this answer.
                Ok(status) if store.state.update_events == seen => {
                    if store.state.set_update(status) {
                        cx.notify();
                    }
                }
                Ok(_) => {}
                Err(e) if report => store.report_error(e, cx),
                Err(_) => {}
            });
            out
        })
    }

    /// Fetch the update status (on connect and after a lag). Quiet.
    pub fn update_status(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> { self.update_request(Request::UpdateStatus, false, cx) }

    /// Ask the feed now. The answer (and, later, the result) arrive as the status; the error of a daemon without
    /// a feed (`Unavailable: no update feed is configured: set updates.url`) is returned, not toasted.
    pub fn update_check(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> { self.update_request(Request::UpdateCheck, false, cx) }

    /// Download and verify the available release.
    pub fn update_download(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> { self.update_request(Request::UpdateDownload, true, cx) }

    /// Switch to the staged release: now (draining busy agents) or once nothing is busy.
    pub fn update_apply(&mut self, when: ApplyWhen, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.update_request(Request::UpdateApply { when }, true, cx)
    }

    /// Go back to the previous release.
    pub fn update_rollback(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> { self.update_request(Request::UpdateRollback, true, cx) }

    /// Stop a running check or download.
    pub fn update_cancel(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> { self.update_request(Request::UpdateCancel, true, cx) }

    /// Ask sub-zero to restart mlcd (the compatibility banner's button): it comes back from the binary on disk
    /// (`releases/current/bin` when installed). The connection drops and returns; the store re-learns the build.
    pub fn restart_daemon(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> { self.daemon_restart(MLCD.into(), cx) }

    /// Hide the "release rolled back" notice (local only).
    pub fn dismiss_release_rollback(&mut self, cx: &mut Context<Self>) {
        if self.state.update_subzero(|sz| sz.clear_release_rollback()) {
            cx.notify();
        }
    }

    /// Hide the "custom UI replaced by the default UI" notice (local only).
    pub fn dismiss_ui_fallback(&mut self, cx: &mut Context<Self>) {
        if self.state.update_subzero(|sz| sz.clear_ui_fallback()) {
            cx.notify();
        }
    }

    /// Tell the store which build this app is.
    pub fn set_self_build(&mut self, build: mlc_protocol::BuildInfo, cx: &mut Context<Self>) {
        if self.state.set_self_build(build) {
            cx.notify();
        }
    }
}
