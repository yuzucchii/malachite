//! Build identity, compatibility and the banner (docs/specs/updates.md §3, §9), on the state side.
//!
//! * [`StoreState::daemon_build`] is what the connected mlcd said it is in its `Hello` answer; the store learns
//!   it on every (re)connect ([`StoreState::learn_daemon_build`]). [`StoreState::self_build`] is this app's
//!   own identity (the app may set it, [`StoreState::set_self_build`]).
//! * [`StoreState::compat`] is `compat_with(self, daemon)`; [`StoreState::compat_banner`] turns it into one
//!   [`Banner`] with the action that fixes it. The banner is a state, not a toast: it stays while the
//!   mismatch stays and disappears the moment a reconnect finds a daemon that fits.
//! * Capability gating: an mlcd that reported a `BuildInfo` is believed ([`ManageAction::capability`]); only
//!   an mlcd that sent none is probed and learned from refusals (the old path in `state.rs` and `store.rs`).
//!
//! Nothing here talks to the network, and a banner is only ever raised for a *connected* daemon: while the
//! connection is down or not yet made there is nobody to be incompatible with.

use crate::state::{ManageAction, StoreState};
use mlc_protocol::build::{self, Compat, caps};
use mlc_protocol::{BuildInfo, UpdateStatus};
use std::sync::OnceLock;

/// How loudly a [`Banner`] speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerSeverity {
    /// Worth knowing, nothing is lost (a daemon that runs an older binary than the one on disk).
    Info,
    /// Features are missing or the pair cannot work together.
    Warning,
}

/// What the banner's button does. The app maps it to a store action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerAction {
    /// `AppStore::restart_daemon`: mlcd restarts from the binary that is on disk now.
    RestartDaemon,
    /// Quit and start the app again: a newer app is needed (sub-zero picks the right UI build at launch).
    RelaunchUi,
    /// Open Settings → Updates & About.
    OpenUpdates,
    /// Nothing to press; the text says it all.
    None,
}

/// The compatibility banner (not a toast).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Banner {
    pub message: String,
    pub severity: BannerSeverity,
    pub action: BannerAction,
}

impl ManageAction {
    /// The daemon capability (`mlc_protocol::build::caps`) that provides this action: the ten GUI-port
    /// requests are `manage.v1`, `SetChannelIcon` is `channel-icons`.
    pub fn capability(self) -> &'static str {
        match self {
            ManageAction::SetChannelIcon => caps::CHANNEL_ICONS,
            _ => caps::MANAGE_V1,
        }
    }
}

/// The banner for `compat`, or for a stale daemon when everything else fits. `None` when all is well.
///
/// The text is [`Compat::summary`] about "mlcd". Restarting the daemon fixes a peer that is too old, one that
/// predates the handshake, one that lacks features (it runs an older binary than is installed, or the release
/// that has them is not active yet) and a stale one. Only a too-old *app* is fixed on this side.
pub fn banner_for(compat: &Compat, daemon_stale: bool) -> Option<Banner> {
    if let Some(message) = compat.summary("mlcd") {
        let action = match compat {
            Compat::SelfTooOld { .. } => BannerAction::RelaunchUi,
            _ => BannerAction::RestartDaemon,
        };
        return Some(Banner { message, severity: BannerSeverity::Warning, action });
    }
    daemon_stale.then(|| Banner {
        message: "mlcd is still running the build it started with, and a newer one is installed: restart it to use the new version."
            .into(),
        severity: BannerSeverity::Info,
        action: BannerAction::RestartDaemon,
    })
}

/// This app's identity when the app never set one.
fn default_self_build() -> &'static BuildInfo {
    static DEFAULT: OnceLock<BuildInfo> = OnceLock::new();
    DEFAULT.get_or_init(|| build::current("malachite-ui"))
}

impl StoreState {
    /// This app's identity: what the app set, else `mlc_protocol::build::current("malachite-ui")`.
    pub fn self_build(&self) -> &BuildInfo { self.self_build.as_ref().unwrap_or_else(|| default_self_build()) }

    /// Tell the store which build this app is (the app does at start). Returns whether that is news.
    pub fn set_self_build(&mut self, build: BuildInfo) -> bool {
        if self.self_build() == &build {
            // The default stays implicit, so an app that sets what it would have anyway changes nothing.
            return false;
        }
        self.self_build = Some(build);
        self.touch_meta();
        true
    }

    /// The connected mlcd's identity as it said in its handshake (`None`: it predates `BuildInfo`). Called on
    /// every (re)connect, so an upgraded or downgraded daemon is judged anew. Returns whether it changed.
    pub fn learn_daemon_build(&mut self, build: Option<BuildInfo>) -> bool {
        let changed = self.daemon_build != build;
        if changed {
            self.daemon_build = build;
            self.touch_meta();
        }
        // An mlcd without the update service has no status; an older daemon's must not linger.
        if !self.can_update() && self.update != UpdateStatus::default() {
            self.update = UpdateStatus::default();
            self.touch();
        }
        changed
    }

    /// How this app and the connected mlcd fit (`mlc_protocol::build::compat_with`).
    pub fn compat(&self) -> Compat { build::compat_with(self.self_build(), self.daemon_build.as_ref()) }

    /// The compatibility banner for the connected mlcd, if one is due (see [`banner_for`]). `None` while
    /// there is no connection.
    pub fn compat_banner(&self) -> Option<Banner> {
        if !self.connection.is_connected() {
            return None;
        }
        banner_for(&self.compat(), self.daemon_is_stale())
    }
}
