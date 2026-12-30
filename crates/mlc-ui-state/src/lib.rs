//! UI view-model: entities fed by a [`DataSource`] (daemon via mlc-client, or mock).
//!
//! * [`DataSource`] — `call(Request)` + `events()`; implemented by
//!   [`DaemonSource`] (dedicated Tokio thread, auto-start + reconnect) and
//!   [`MockSource`] (in-memory protocol with a fake streaming agent; its
//!   data is a [`MockSeed`]: the tests' demo by default,
//!   [`MockSource::showcase`] for `malachite --mock`, or
//!   [`MockSource::empty`]; every mock project serves a fixture file tree).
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
//! * Compatibility and updates — [`StoreState::daemon_build`] (what mlcd said in its handshake, learned on
//!   every (re)connect), [`StoreState::compat`] / [`StoreState::compat_banner`] ([`Banner`], with the
//!   [`BannerAction`] that fixes it) and capability gating from the daemon's `caps` (an mlcd that sent no build
//!   is probed the old way); [`StoreState::update`] (mlcd's `UpdateStatus`) with `AppStore::update_status`,
//!   `update_check`, `update_download`, `update_apply`, `update_rollback`, `update_cancel`,
//!   `restart_daemon`; the sub-zero slice also holds the installed releases and the rollback / UI-fallback /
//!   stale-daemon notices (docs/specs/updates.md).
//! * Management — rename / remove by [`Surface`] (`AppStore::rename`,
//!   `AppStore::remove`), `clear_room`, `update_agent`, `fork_room`,
//!   `set_channel_icon` (a text channel's icon and/or its color) and the
//!   read-only project files (`list_files`, `read_file`, `outline`).
//!   [`StoreState::can`] turns false for a [`ManageAction`] an older mlcd
//!   does not implement: all of them at once when the store's probe on each
//!   (re)connect (a `ListFiles` of a project that cannot exist) finds an mlcd
//!   that predates them, or one by one as requests are refused.
//! * Copies — `AppStore::replicate` (channel, post, agent, message, forum;
//!   structure only or with history) and `AppStore::clone_project` (a new
//!   project on a folder the person chooses), composed from `Create*` /
//!   `SpawnAgent` / `ForkRoom`.
//! * Delivery queue — [`QueueMode`] jobs per conversation (`AppStore::enqueue`,
//!   `pause_queue`, `move_job`, `remove_job`, `queue`, `active_queues`,
//!   `latest_delivery`), session only, posted like `post_message` and
//!   followed through events; [`AppStore::queue_revision`] /
//!   [`StoreEvent::QueueChanged`] signal changes.
//! * Workflows — [`StoreState::workflows`] ([`WorkflowsState`]): phases of focused agents, fed by
//!   `Event::WorkflowChanged`; actions `start_workflow`, `steer_workflow`, `cancel_workflow`, `refresh_workflows`.
//! * Skills and cards — [`StoreState::skills`] ([`SkillsState`]): per-agent shelves (`Event::SkillsChanged`), plans / questions /
//!   skill grants (`Event::DecisionChanged`), `skills_for`, `skill_commands_for`, `pending_decisions*`, `decision_revision`;
//!   actions `refresh_skills`, `skill_install`, `skill_load`, `skill_override`, `skill_remove`, `skill_show`,
//!   `answer_decision`, `fresh_agent_without_skills` (`skills.rs`, docs/specs/skills.md).
//! * Usage — [`StoreState::usage`] ([`UsageState`]): provider meters (`Event::UsageChanged`), caps and the pause
//!   setting, fetched on (re)connect from an mlcd with `usage.v1`; holds and spend are read from `AgentInfo.meta`
//!   (`hold_of`, `held_agents`, `spend_of`); words for the surfaces (`meter_text`, `meter_lines`, `hold_text`,
//!   `hold_status`, `hold_label`, `spend_text`, `next_usage_change`); actions `refresh_usage_status`,
//!   `refresh_usage`, `resume_hold`, `cancel_hold`, `set_spend_cap`, `set_pause_on_warning` (`usage.rs`,
//!   docs/specs/usage.md).
//! * Image feed — [`StoreState::media_items`] ([`MediaItem`]): every image of a project's rooms, loaded or not,
//!   newest first, one item per attachment (a relayed copy is the same item), captioned with its prompt; capped at
//!   [`MAX_MEDIA_PER_CATEGORY`], [`StoreState::media_revision`]. Actions `load_media` (bounded history backfill),
//!   `send_verdict` (a reject goes at once to the owning agent with the image and the note; approvals wait),
//!   `send_approvals`, `mark_media_seen` (`media_feed.rs`).
//! * [`UiPrefs`] — client-side preferences in [`StoreState::prefs`] with
//!   `AppStore` setters; [`show_menu`] / [`ContextMenu`] — context menus
//!   raised by nav and chat, handled by the app.
//!
//! ```ignore
//! let source: Arc<dyn DataSource> = if mock { Arc::new(MockSource::new()) } else { Arc::new(DaemonSource::start()?) };
//! let store = AppStore::init(source, cx);
//! store.update(cx, |s, cx| s.select_room(Some(room), cx));
//! let task = store.update(cx, |s, cx| s.send_message(room, "hi".into(), cx));
//! ```

pub mod agentic;
mod autonomy;
pub use autonomy::{AutonomyChip, AutonomyState, DeadlineChip, MAX_FIRES_KEPT, WatchFire, deadline_chip, deadline_chip_in, redraw_in};
mod agent_settings; pub use agent_settings::{COMPACT_THRESHOLD_RANGE, CompactionSettings};
mod builds;
mod capabilities;
pub use capabilities::{
    AgentCapabilities, CapChip, CapFilter, CapRoute, CapState, CapabilitySettings, capability_words, chips, event_changes_services, file_text_value,
    grouped, matches_capability_word, picker_chips, resolve_route, route_caps, route_services, setting_changes_services, short_name, summary,
};
mod compat;
mod daemon;
mod media_feed;
mod menu;
mod mock;
mod pragma; pub use pragma::{PragmaState, PragmaTerms};
mod prefs;
mod providers;
mod queue;
mod replicate;
mod skills;
mod source;
mod state;
mod storage; pub use storage::StorageState;
mod store;
mod updates;
mod usage;
mod workflows;

pub use compat::{Banner, BannerAction, BannerSeverity, banner_for};
pub use updates::{MLCD, ReleaseRollbackNotice, StaleNotice, UiFallbackNotice};
pub use usage::{UsageState, Zone, clock_text, countdown_text, payer_name};
pub use daemon::{DaemonOptions, DaemonSource, find_mlcd};
pub use media_feed::{
    MAX_CAPTION_CHARS, MAX_MEDIA_PER_CATEGORY, MEDIA_BACKFILL_PAGES, MEDIA_BACKFILL_ROOMS, MediaCopy, MediaItem, Verdict, VerdictPost, caption_of,
};
pub use menu::{ContextMenu, MenuHandler, Surface, show_menu};
pub use mock::{MockBeat, MockOptions, MockSeed, MockSource, demo_spec};
pub use queue::{Delivery, MAX_RECENT_DELIVERIES, QueueJob, QueueJobId, QueueMode, QueueSnapshot};
pub use providers::ProvidersState;
pub use workflows::WorkflowsState;
pub use skills::{ChipTone, InstallProgress, ShelfSummary, SkillActions, SkillChip, SkillsState, SourceHint, override_enabled, risk_word, source_hint};
pub use prefs::{FAVORITE_MODELS_SETTING, ModelAccount, PREFERRED_PROVIDER_SETTING, UiPrefs};
pub use source::{BoxFuture, ConnectionState, DataSource, SourceEvent};
pub use state::{
    AttentionReason, EnforcementNotice, Followup, HISTORY_PAGE, LoadState, ManageAction, PREVIEW_CHARS, REFRESH_PAGE, RollbackNotice,
    RoomHistory, RoomMeta, StoreState, SubzeroLink, SubzeroState,
};
pub use agentic::{CommandReply, ComposerToken, MentionCandidate, PostNotice, SlashSuggestion};
pub use store::{AppStore, GlobalAppStore, RoomInterest, StoreEvent, is_not_found, is_unsupported};

use std::sync::Arc;

/// `path` of mlcd as this computer names it: on Windows mlcd runs in a Linux of its own, and `/projects/x` there is
/// `D:\projects\x` here. Elsewhere a path is what it is.
pub fn local_path(path: &std::path::Path) -> std::path::PathBuf {
    #[cfg(windows)]
    return mlc_client::linux::on_windows(path);
    #[cfg(not(windows))]
    path.to_path_buf()
}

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
