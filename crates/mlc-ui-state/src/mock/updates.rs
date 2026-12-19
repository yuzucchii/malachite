//! The update service and releases in [`super::MockSource`] (docs/specs/updates.md §8), so the GUI's update
//! views work in `malachite --mock`.
//!
//! A believable fake, with one newer release in the "feed": the installed build is the current one, a check
//! finds `0.2.0`, a download walks through progress events to `Staged`, an apply goes through `Applying` and
//! ends `Idle` with outcome `Applied` (the new release is then installed and the old one is `previous`), and
//! a rollback goes back. Every change is announced as `Event::UpdateChanged`, and sub-zero's view of the
//! releases (`ListReleases`, `SzEvent::ReleaseChanged` / `ReleaseRolledBack`) follows. The work after a
//! request runs on a short-lived thread that paces itself by the mock's `word_delay` (none in tests); a
//! newer request or a cancel makes an older thread give up (`generation`). Nothing is downloaded or run.
//!
//! The feed is "configured" unless the setting `updates.url` was set to an empty value, so the
//! `no update feed is configured` path can be shown too. It answers like mlcd does (the codes are pinned by
//! `mlc-daemon`'s tests): nothing to download and nothing staged are `NotFound`, a busy or draining mlcd keeps
//! an `Apply { WhenIdle }` waiting until no agent is busy, and a rollback leaves the release that was left
//! as `previous`, marked bad (which `Rollback` then refuses).
//!
//! Defaults and switches. A fresh mock is an *installed*, *signed-release-capable* mlcd with one trusted key
//! (so the whole flow can be walked); two settings change that, for showing the other states (the mock has
//! no other way to reach them): `mock.dev_build = true` makes it a development build (no installed release:
//! every update request is refused as mlcd does) and `mock.trusted_keys = 0` a build that ships no key.
//! Differences that remain on purpose: a rollback is instant (the real one restarts mlcd, so the connection
//! drops and the phase is `Applying` in between), and there is no `applying.json` or health check.

use super::{Db, MockInner, rpc_err};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::subzero::{ReleaseInfo, ReleaseStatus, SzEvent};
use mlc_protocol::update::{ApplyPolicy, CheckEvery};
use mlc_protocol::*;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// The feed the mock pretends to have until the setting says otherwise.
const FEED_URL: &str = "https://updates.malachite.example/feed";
/// The database schema the mock's releases claim. A test pins it to `mlc_store::SCHEMA_VERSION` (this crate
/// does not depend on the store).
const STORE_SCHEMA: u32 = 4;
/// What the one newer release weighs.
const DOWNLOAD_BYTES: u64 = 41_943_040;
/// Progress events of a download.
const DOWNLOAD_STEPS: u64 = 5;

pub(super) struct MockUpdates {
    /// The release that is active.
    installed: ReleaseSummary,
    /// The one before it (what a rollback goes back to).
    previous: Option<ReleaseSummary>,
    available: Option<ReleaseSummary>,
    staged: Option<ReleaseSummary>,
    phase: UpdatePhase,
    last_check_ms: Option<Millis>,
    last_error: Option<String>,
    last_outcome: Option<UpdateOutcome>,
    /// What sub-zero would list, newest first.
    releases: Vec<ReleaseInfo>,
    /// Bumped by every new operation and by a cancel: a thread of an older one stops.
    generation: u64,
    /// `Apply { WhenIdle }` is waiting for the agents to go idle.
    armed: bool,
}

fn summary_of(build: &BuildInfo, notes: &str, changes: &[&str], signed: bool, published_ms: Millis) -> ReleaseSummary {
    ReleaseSummary {
        id: build.release_id(),
        version: build.version.clone(),
        commit: build.commit.clone(),
        channel: build.channel.clone(),
        notes: notes.into(),
        published_ms,
        download_bytes: 0,
        api: build.api,
        store_schema: STORE_SCHEMA,
        changes: changes.iter().map(|c| c.to_string()).collect(),
        signed,
        signed_by: if signed { vec!["a1b2c3d4e5f60718".into()] } else { Vec::new() },
    }
}

fn release_info(s: &ReleaseSummary, status: ReleaseStatus, active: bool, previous: bool, installed_ms: Millis) -> ReleaseInfo {
    ReleaseInfo {
        id: s.id.clone(),
        version: s.version.clone(),
        commit: s.commit.clone(),
        channel: s.channel.clone(),
        status,
        active,
        previous,
        installed_ms,
        activated_ms: (active || previous).then_some(installed_ms),
        api: s.api,
        store_schema: s.store_schema,
        signed: s.signed,
        signed_by: s.signed_by.clone(),
        subzero_differs: false,
    }
}

impl Default for MockUpdates {
    fn default() -> Self {
        let now = now_ms();
        // What a developer runs: a local build (never signed), installed from `target/release`.
        let installed = summary_of(&mlc_protocol::build::current("mlcd"), "", &[], false, now.saturating_sub(5 * DAY_MS));
        let releases = vec![release_info(&installed, ReleaseStatus::Good, true, false, now.saturating_sub(5 * DAY_MS))];
        Self {
            installed,
            previous: None,
            available: None,
            staged: None,
            phase: UpdatePhase::Idle,
            last_check_ms: None,
            last_error: None,
            last_outcome: None,
            releases,
            generation: 0,
            armed: false,
        }
    }
}

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// The release the feed offers.
fn feed_release() -> ReleaseSummary {
    let build = BuildInfo {
        version: "0.2.0".into(),
        commit: "0a1b2c3d4e5f".into(),
        channel: "stable".into(),
        ..mlc_protocol::build::current("mlcd")
    };
    let notes = "## 0.2.0\n\n- Pick an icon and a color for every text channel.\n- The app tells you when mlcd is older than it is, and restarts it for you.\n- Updates are signed and verified before they run; a failed update rolls back by itself.\n";
    ReleaseSummary { download_bytes: DOWNLOAD_BYTES, ..summary_of(&build, notes, &["mlcd", "malachite-ui"], true, now_ms().saturating_sub(DAY_MS)) }
}

/// The `updates.*` settings as the mock keeps them (see the module docs for the feed).
fn settings(db: &Db) -> UpdateSettings {
    let text = |key: &str| db.settings.get(key).and_then(Value::as_str).map(str::to_string);
    let url = match db.settings.get("updates.url") {
        None => Some(FEED_URL.to_string()),
        Some(v) => v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
    };
    let parsed = |key: &str| db.settings.get(key).cloned();
    UpdateSettings {
        url,
        channel: text("updates.channel").unwrap_or_else(|| "stable".into()),
        check: parsed("updates.check").and_then(|v| serde_json::from_value::<CheckEvery>(v).ok()).unwrap_or_default(),
        apply: parsed("updates.apply").and_then(|v| serde_json::from_value::<ApplyPolicy>(v).ok()).unwrap_or_default(),
        drain_minutes: db.settings.get("updates.drain_minutes").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(10),
    }
}

/// `mock.dev_build`: the mock plays a development build (see the module docs).
fn dev_build(db: &Db) -> bool { db.settings.get("mock.dev_build").and_then(Value::as_bool).unwrap_or(false) }

fn trusted_keys(db: &Db) -> u32 { db.settings.get("mock.trusted_keys").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(1) }

/// The refusal of mlcd's `require_installed`.
fn require_installed(db: &Db) -> Result<(), String> {
    if dev_build(db) {
        return Err(rpc_err(
            ErrorCode::Unavailable,
            "this mlcd runs from a development build, not from an installed release, so updates do not apply to it (import a build with `mlc update install-local <bin-dir>`)",
        ));
    }
    Ok(())
}

fn require_feed(db: &Db) -> Result<(), String> {
    if settings(db).url.is_none() {
        return Err(rpc_err(ErrorCode::Unavailable, "no update feed is configured: set updates.url"));
    }
    Ok(())
}

fn any_agent_busy(db: &Db) -> bool { db.agents.iter().any(|a| a.state.lifecycle() == Lifecycle::Busy) }

fn status(db: &Db) -> UpdateStatus {
    let u = &db.updates;
    let settings = settings(db);
    let dev = dev_build(db);
    UpdateStatus {
        installed: (!dev).then(|| u.installed.clone()),
        installed_mode: !dev,
        feed_configured: settings.url.is_some(),
        trusted_keys: trusted_keys(db),
        phase: u.phase.clone(),
        available: u.available.clone(),
        staged: u.staged.clone(),
        last_check_ms: u.last_check_ms,
        next_check_ms: u.last_check_ms.map(|t| t + 6 * 60 * 60 * 1000),
        last_error: u.last_error.clone(),
        last_outcome: u.last_outcome.clone(),
        settings: Some(settings),
    }
}

/// How long one step of the fake work takes (nothing when the mock runs without delays).
fn pace(inner: &MockInner) -> Duration { inner.opts.word_delay * 4 }

impl MockInner {
    fn announce_update(&self, db: &Db) { self.emit(Event::UpdateChanged(status(db))); }

    /// Run `step` on a thread, after `delay`, if no newer operation started and the mock still exists.
    fn later(this: &Arc<MockInner>, generation: u64, delay: Duration, step: impl FnOnce(&MockInner, &mut Db) + Send + 'static) {
        let weak = Arc::downgrade(this);
        let spawned = std::thread::Builder::new().name("mock-update".into()).spawn(move || {
            std::thread::sleep(delay);
            let Some(inner) = weak.upgrade() else { return };
            let mut db = inner.db.lock();
            if db.updates.generation == generation {
                step(&inner, &mut db);
            }
        });
        if let Err(e) = spawned {
            tracing::warn!("mock: cannot start an update step: {e}");
        }
    }

    /// Answer one of the `Update*` requests.
    pub(super) fn handle_update(&self, this: &Arc<MockInner>, db: &mut Db, request: Request) -> Result<Response, String> {
        let busy = |db: &Db| matches!(db.updates.phase, UpdatePhase::Checking | UpdatePhase::Downloading { .. } | UpdatePhase::Applying);
        match request {
            Request::UpdateStatus => {}
            Request::UpdateCheck => {
                require_feed(db)?;
                require_installed(db)?;
                if busy(db) {
                    return Err(rpc_err(ErrorCode::Conflict, "an update operation is already running"));
                }
                db.updates.generation += 1;
                let generation = db.updates.generation;
                db.updates.phase = UpdatePhase::Checking;
                db.updates.last_error = None;
                self.announce_update(db);
                Self::later(this, generation, pace(self) * 5, |inner, db| {
                    let u = &mut db.updates;
                    u.phase = if u.staged.is_some() { UpdatePhase::Staged } else { UpdatePhase::Idle };
                    u.last_check_ms = Some(now_ms());
                    let newer = feed_release();
                    // The feed's release counts when it is not what is installed or staged already.
                    let known = u.installed.version == newer.version || u.staged.as_ref().is_some_and(|s| s.version == newer.version);
                    u.available = (!known).then_some(newer);
                    inner.announce_update(db);
                });
            }
            Request::UpdateDownload => {
                require_feed(db)?;
                require_installed(db)?;
                if busy(db) {
                    return Err(rpc_err(ErrorCode::Conflict, "an update operation is already running"));
                }
                let Some(release) = db.updates.available.clone() else {
                    // Like mlcd: with a release staged already there is nothing to do, with none it is NotFound.
                    if db.updates.staged.is_some() {
                        return Ok(Response::Update(status(db)));
                    }
                    return Err(rpc_err(ErrorCode::NotFound, "no release is available to download: check for updates first"));
                };
                db.updates.generation += 1;
                let generation = db.updates.generation;
                let total = release.download_bytes.max(1);
                db.updates.phase = UpdatePhase::Downloading { done: 0, total };
                db.updates.last_error = None;
                self.announce_update(db);
                // One thread walks the steps, re-checking its generation before each (a cancel stops it).
                let weak = Arc::downgrade(this);
                let step = pace(self) * 2;
                let spawned = std::thread::Builder::new().name("mock-update".into()).spawn(move || {
                    for i in 1..=DOWNLOAD_STEPS {
                        std::thread::sleep(step);
                        let Some(inner) = weak.upgrade() else { return };
                        let mut db = inner.db.lock();
                        if db.updates.generation != generation {
                            return;
                        }
                        if i < DOWNLOAD_STEPS {
                            db.updates.phase = UpdatePhase::Downloading { done: total / DOWNLOAD_STEPS * i, total };
                        } else {
                            db.updates.phase = UpdatePhase::Staged;
                            db.updates.available = None;
                            db.updates.staged = Some(release.clone());
                            // A "when idle" request was for the release the person saw.
                            db.updates.armed = false;
                        }
                        inner.announce_update(&db);
                    }
                });
                if let Err(e) = spawned {
                    tracing::warn!("mock: cannot start a download: {e}");
                }
            }
            Request::UpdateApply { when } => {
                require_installed(db)?;
                if db.updates.staged.is_none() {
                    return Err(rpc_err(ErrorCode::NotFound, "no release is staged: check for updates first"));
                }
                if busy(db) {
                    return Err(rpc_err(ErrorCode::Conflict, "an update operation is already running"));
                }
                db.updates.generation += 1;
                let generation = db.updates.generation;
                if when == ApplyWhen::WhenIdle && any_agent_busy(db) {
                    // Like mlcd: nothing changes in the status; the apply starts once no agent is busy.
                    db.updates.armed = true;
                    Self::wait_for_idle(this, generation);
                } else {
                    db.updates.armed = false;
                    db.updates.phase = UpdatePhase::Applying;
                    self.announce_update(db);
                    Self::later(this, generation, pace(self) * 6, |inner, db| inner.finish_apply(db));
                }
            }
            Request::UpdateRollback => {
                require_installed(db)?;
                if db.updates.releases.iter().any(|r| r.previous && r.status == ReleaseStatus::Bad) {
                    return Err(rpc_err(
                        ErrorCode::Conflict,
                        "the previous release failed an earlier activation and is marked bad, so there is nothing to go back to; install another release instead",
                    ));
                }
                if busy(db) {
                    return Err(rpc_err(ErrorCode::Conflict, "an update operation is already running"));
                }
                let Some(previous) = db.updates.previous.take() else {
                    return Err(rpc_err(ErrorCode::Conflict, "there is no previous release to go back to"));
                };
                db.updates.generation += 1;
                let now = now_ms();
                let from = std::mem::replace(&mut db.updates.installed, previous.clone());
                db.updates.last_outcome = Some(UpdateOutcome::RolledBack {
                    from: from.id.clone(),
                    to: previous.id.clone(),
                    reason: "rolled back on request".into(),
                    at_ms: now,
                });
                for r in db.updates.releases.iter_mut() {
                    if r.id == from.id {
                        // What sub-zero does: the release that was left is `previous` again, and bad.
                        r.status = ReleaseStatus::Bad;
                        r.active = false;
                        r.previous = true;
                    } else if r.id == previous.id {
                        r.active = true;
                        r.previous = false;
                    }
                }
                self.announce_update(db);
                if let Some(r) = db.updates.releases.iter().find(|r| r.id == previous.id) {
                    self.sz_emit(SzEvent::ReleaseChanged(r.clone()));
                }
                let left = db.updates.releases.iter().find(|r| r.id == from.id).cloned();
                if let Some(r) = left {
                    self.sz_emit(SzEvent::ReleaseChanged(r));
                }
                self.sz_emit(SzEvent::ReleaseRolledBack { from: from.id, to: previous.id, reason: "rolled back on request".into() });
            }
            Request::UpdateCancel => {
                if db.updates.armed {
                    db.updates.armed = false;
                    db.updates.generation += 1;
                }
                if matches!(db.updates.phase, UpdatePhase::Checking | UpdatePhase::Downloading { .. }) {
                    db.updates.generation += 1;
                    db.updates.phase = if db.updates.staged.is_some() { UpdatePhase::Staged } else { UpdatePhase::Idle };
                    self.announce_update(db);
                }
            }
            other => return Err(rpc_err(ErrorCode::BadRequest, format!("not an update request: {other:?}"))),
        }
        Ok(Response::Update(status(db)))
    }

    /// Poll until no agent is busy, then apply (a cancel, a download or another apply ends the wait).
    fn wait_for_idle(this: &Arc<MockInner>, generation: u64) {
        let weak = Arc::downgrade(this);
        let poll = Duration::from_millis(50).max(pace(this));
        let spawned = std::thread::Builder::new().name("mock-update".into()).spawn(move || {
            loop {
                std::thread::sleep(poll);
                let Some(inner) = weak.upgrade() else { return };
                let mut db = inner.db.lock();
                if db.updates.generation != generation || !db.updates.armed {
                    return;
                }
                if any_agent_busy(&db) {
                    continue;
                }
                db.updates.armed = false;
                db.updates.phase = UpdatePhase::Applying;
                inner.announce_update(&db);
                drop(db);
                std::thread::sleep(pace(&inner) * 6);
                let mut db = inner.db.lock();
                if db.updates.generation == generation {
                    inner.finish_apply(&mut db);
                }
                return;
            }
        });
        if let Err(e) = spawned {
            tracing::warn!("mock: cannot wait for idle agents: {e}");
        }
    }

    /// The end of an apply: the staged release becomes the installed one.
    fn finish_apply(&self, db: &mut Db) {
        let now = now_ms();
        let Some(new) = db.updates.staged.take() else {
            db.updates.phase = UpdatePhase::Idle;
            return;
        };
        let old = std::mem::replace(&mut db.updates.installed, new.clone());
        db.updates.previous = Some(old.clone());
        db.updates.phase = UpdatePhase::Idle;
        db.updates.last_outcome = Some(UpdateOutcome::Applied { id: new.id.clone(), at_ms: now });
        for r in db.updates.releases.iter_mut() {
            r.active = false;
            r.previous = r.id == old.id;
        }
        let active = release_info(&new, ReleaseStatus::Active, true, false, now);
        db.updates.releases.retain(|r| r.id != active.id);
        db.updates.releases.insert(0, active.clone());
        self.announce_update(db);
        if let Some(r) = db.updates.releases.iter().find(|r| r.id == old.id) {
            self.sz_emit(SzEvent::ReleaseChanged(r.clone()));
        }
        self.sz_emit(SzEvent::ReleaseChanged(active));
    }

    /// What `ListReleases` answers.
    pub(super) fn mock_releases(db: &Db) -> Vec<ReleaseInfo> { db.updates.releases.clone() }
}
