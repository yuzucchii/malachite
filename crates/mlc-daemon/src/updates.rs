//! The daemon's update service (docs/specs/updates.md §8). **Owner: work package K (`daemon-updates`).**
//!
//! One state machine per daemon, held in `Core::updates`, persisted through `mlc_release::state` and pushed to
//! clients as `Event::UpdateChanged`. What it does and what it never does:
//!
//! * **It stages, it never switches.** A check finds a newer release, staging downloads and verifies it into
//!   `releases/<id>` (`Staged`). Only sub-zero switches `releases/current` (`SzRequest::ActivateRelease`), because
//!   mlcd cannot safely replace its own binary. `apply` forwards that request over the daemon's existing sub-zero
//!   link and answers at once with phase `Applying`; the *new* mlcd reports how it ended (`last_outcome`).
//! * **Trust is the updater's.** Every signature, freshness and rollback decision is made by
//!   `mlc_release::updater`; this module only reports its typed refusals in `last_error` and keeps the previous
//!   good state (a failed check never forgets a staged release, a failed download never forgets an available one).
//! * **Settings are read when used**, never cached: `updates.url|channel|check|apply|drain_minutes` are looked up
//!   in the settings table on every request and every scheduler tick, so a change needs no restart. A value that
//!   is not usable falls back to its default and is reported in `last_error`; nothing here panics on a setting.
//! * **When it runs by itself.** The scheduler task always runs but acts only when updates are *enabled*: a feed
//!   URL is set, `releases/current` exists (installed mode) and a trusted key is usable. It checks shortly after
//!   start and then about every 6 h (+-10 % jitter, `updates.check`), stages what it finds, and with
//!   `updates.apply = when-idle` (or a pending `UpdateApply { WhenIdle }`) applies a staged release once no
//!   agent is busy, looked at once a minute.
//! * **Feeds.** `updates.url` is an `https://` URL (`HttpFeed`) or an absolute `file:///dir` URL (`FileFeed`, for
//!   local mirrors and tests). A file feed is verified exactly like an https one. Plain `http` is never accepted.
//! * **Restarts.** At start the service restores the staged release (if it is still on disk and still newer),
//!   reads `releases/last-activation.json` (written by sub-zero before it restarts mlcd) and deletes it after
//!   reporting it, and resolves the marker `updates/applying.json` that was written before the switch.
//!
//! Test knobs. Environment, read once at `start`: `MLC_UPDATES_TICK_MS` (scheduler tick, default 5000),
//! `MLC_UPDATES_START_DELAY_MS` (first check, 10000), `MLC_UPDATES_INTERVAL_MS` (between checks, 6 h) and
//! `MLC_UPDATES_IDLE_POLL_MS` (when-idle look, 60000). Per daemon, as a setting: `updates.debug.stage_delay_ms`
//! (a pause before a download, so that a test can cancel one; unset = none).

use crate::core::{Core, RpcResult};
use mlc_protocol::subzero::{ReleaseStatus, SzEvent, SzRequest, SzResponse};
use mlc_protocol::update::{ApplyPolicy, CheckEvery};
use mlc_protocol::*;
use mlc_release::error::ReleaseError;
use mlc_release::feed::{Feed, FileFeed, HttpFeed, file_url_path};
use mlc_release::layout::Releases;
use mlc_release::manifest::{ArtifactKind, MAX_MANIFEST_BYTES, Manifest, ReleaseId};
use mlc_release::state::{UpdateState, updates_dir};
use mlc_release::updater::{Available, CheckOutcome, Updater, effective_keys};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};

const URL_SETTING: &str = "updates.url";
const CHANNEL_SETTING: &str = "updates.channel";
const CHECK_SETTING: &str = "updates.check";
const APPLY_SETTING: &str = "updates.apply";
const DRAIN_SETTING: &str = "updates.drain_minutes";
/// Test hook, see the module docs.
const STAGE_DELAY_SETTING: &str = "updates.debug.stage_delay_ms";

/// Most minutes an activation may wait for agents (mlcd's quiesce never waits longer, see `quiesce::MAX_DEADLINE`).
const MAX_DRAIN_MINUTES: u32 = 30;
/// Release notes shown in a status are cut here (every event carries them).
const MAX_NOTES_BYTES: usize = 64 << 10;
const MAX_ERROR_CHARS: usize = 2000;
/// The marker and `last-activation.json` are tiny; anything bigger is not ours.
const MAX_SMALL_FILE: u64 = 64 << 10;
const MARKER_FILE: &str = "applying.json";
const LAST_ACTIVATION_FILE: &str = "last-activation.json";
/// How often a download's progress is pushed to clients.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// After the switch was committed, mlcd is restarted within this long (on top of the drain) or the activation
/// is considered lost (an unsupervised mlcd is only resumed, never restarted).
const APPLY_GRACE: Duration = Duration::from_secs(10 * 60);
/// How long the start-up resolution waits for sub-zero to show up.
const SUBZERO_WAIT: Duration = Duration::from_secs(30);

// ───────────────────────────────────── state ─────────────────────────────────────

/// State of the update service of one daemon (a field of `Core`).
pub(crate) struct State {
    inner: Mutex<Inner>,
    /// One check or download at a time; held for the whole operation.
    op: tokio::sync::Mutex<()>,
    /// Bumped by `UpdateCancel`; a running operation subscribes before it starts and stops on a change.
    cancel: watch::Sender<u64>,
}

impl Default for State {
    fn default() -> Self {
        Self { inner: Mutex::new(Inner::default()), op: tokio::sync::Mutex::new(()), cancel: watch::channel(0).0 }
    }
}

#[derive(Default)]
struct Inner {
    phase: UpdatePhase,
    /// Newer than installed and not downloaded. Kept whole: `stage` re-verifies from its signed bytes.
    available: Option<Box<Available>>,
    staged: Option<ReleaseSummary>,
    last_check_ms: Option<Millis>,
    next_check_ms: Option<Millis>,
    last_error: Option<String>,
    last_outcome: Option<UpdateOutcome>,
    /// `UpdateApply { WhenIdle }` is waiting for the agents to go idle.
    armed: bool,
    applying_since: Option<Instant>,
    /// The staged release an automatic apply was refused for (not retried every minute).
    refused: Option<String>,
    last_progress: Option<Instant>,
    /// The installed release's summary, keyed by its id (re-read only when `current` moves).
    installed: Option<(String, Option<ReleaseSummary>)>,
    timing: Timing,
}

impl Inner {
    /// The phase when nothing is running.
    fn resting(&self) -> UpdatePhase {
        if self.staged.is_some() { UpdatePhase::Staged } else { UpdatePhase::Idle }
    }
}

#[derive(Clone, Copy, Debug)]
struct Timing {
    tick: Duration,
    start_delay: Duration,
    interval: Duration,
    idle_poll: Duration,
    /// How long `apply`/`rollback` wait for sub-zero to refuse before they answer `Applying`.
    early: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(5),
            start_delay: Duration::from_secs(10),
            interval: Duration::from_secs(6 * 3600),
            idle_poll: Duration::from_secs(60),
            early: Duration::from_millis(1500),
        }
    }
}

impl Timing {
    fn from_env() -> Self {
        let d = Self::default();
        let ms = |name: &str, default: Duration| {
            std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok()).map_or(default, Duration::from_millis)
        };
        Self {
            tick: ms("MLC_UPDATES_TICK_MS", d.tick).max(Duration::from_millis(10)),
            start_delay: ms("MLC_UPDATES_START_DELAY_MS", d.start_delay),
            interval: ms("MLC_UPDATES_INTERVAL_MS", d.interval).max(Duration::from_millis(10)),
            idle_poll: ms("MLC_UPDATES_IDLE_POLL_MS", d.idle_poll).max(Duration::from_millis(10)),
            early: d.early,
        }
    }
}

fn timing(core: &Core) -> Timing {
    core.updates.inner.lock().timing
}

// ───────────────────────────────────── settings ─────────────────────────────────────

/// The `updates.*` settings as they are now, plus what was wrong with them.
struct Resolved {
    settings: UpdateSettings,
    /// One sentence per setting that could not be used (its default is in effect).
    notes: Vec<String>,
}

fn read_setting(core: &Core, key: &str, notes: &mut Vec<String>) -> Option<serde_json::Value> {
    match core.store.get_setting(key) {
        Ok(Some(serde_json::Value::Null)) | Ok(None) => None,
        Ok(Some(v)) => Some(v),
        Err(e) => {
            notes.push(format!("cannot read the setting {key}: {e}"));
            None
        }
    }
}

fn shown(v: &serde_json::Value) -> String {
    let s = v.to_string();
    if s.chars().count() > 80 { s.chars().take(79).collect::<String>() + "…" } else { s }
}

/// A word setting: lower case, `_` and `-` alike.
fn word(v: &serde_json::Value) -> Option<String> {
    v.as_str().map(|s| s.trim().to_ascii_lowercase().replace('_', "-"))
}

fn resolve_settings(core: &Core) -> Resolved {
    let mut notes = Vec::new();
    let mut s = UpdateSettings::default();

    if let Some(v) = read_setting(core, URL_SETTING, &mut notes) {
        match v.as_str().map(str::trim) {
            Some("") => {}
            Some(url) => match make_feed(url) {
                Ok(_) => s.url = Some(url.to_owned()),
                Err(why) => notes.push(format!("{URL_SETTING} is not usable ({why}); remote updates stay off")),
            },
            None => notes.push(format!("{URL_SETTING} must be text, not {}; remote updates stay off", shown(&v))),
        }
    }
    if let Some(v) = read_setting(core, CHANNEL_SETTING, &mut notes) {
        match word(&v).as_deref() {
            Some(c @ ("stable" | "beta")) => s.channel = c.to_owned(),
            _ => notes.push(format!("{CHANNEL_SETTING} {} is not one of stable, beta; using {}", shown(&v), s.channel)),
        }
    }
    if let Some(v) = read_setting(core, CHECK_SETTING, &mut notes) {
        match word(&v).as_deref() {
            Some("daily") => s.check = CheckEvery::Daily,
            Some("startup") => s.check = CheckEvery::Startup,
            Some("never") => s.check = CheckEvery::Never,
            _ => notes.push(format!("{CHECK_SETTING} {} is not one of daily, startup, never; using daily", shown(&v))),
        }
    }
    if let Some(v) = read_setting(core, APPLY_SETTING, &mut notes) {
        match word(&v).as_deref() {
            Some("ask") => s.apply = ApplyPolicy::Ask,
            Some("when-idle") => s.apply = ApplyPolicy::WhenIdle,
            _ => notes.push(format!("{APPLY_SETTING} {} is not one of ask, when-idle; using ask", shown(&v))),
        }
    }
    if let Some(v) = read_setting(core, DRAIN_SETTING, &mut notes) {
        let n = v.as_u64().or_else(|| v.as_str().and_then(|t| t.trim().parse().ok()));
        match n.and_then(|n| u32::try_from(n).ok()).filter(|n| *n <= MAX_DRAIN_MINUTES) {
            Some(n) => s.drain_minutes = n,
            None => notes.push(format!(
                "{DRAIN_SETTING} {} is not a number of minutes from 0 to {MAX_DRAIN_MINUTES}; using {}",
                shown(&v),
                s.drain_minutes
            )),
        }
    }
    Resolved { settings: s, notes }
}

/// The feed an `updates.url` names. Only `https://` and absolute `file:///` URLs; nothing is contacted here.
fn make_feed(url: &str) -> Result<Box<dyn Feed>, String> {
    if url.len() > 2048 {
        return Err("it is longer than 2048 bytes".into());
    }
    if let Some(rest) = url.strip_prefix("file://") {
        let path = file_url_path(rest)?;
        return Ok(Box::new(FileFeed::new(path)));
    }
    if url.starts_with("https://") {
        return HttpFeed::new(url).map(|f| Box::new(f) as Box<dyn Feed>).map_err(|e| e.to_string());
    }
    if url.starts_with("http://") {
        return Err("plain http is never accepted; use https".into());
    }
    Err("it must start with https:// (or file:/// for a local mirror)".into())
}

// ───────────────────────────────────── status ─────────────────────────────────────

fn home(core: &Core) -> &Path {
    &core.cfg.data_dir
}

/// A summary from what is on disk. `baseline` is the installed release's manifest: `changes` lists the
/// binaries that differ from it.
fn summary_of(releases: &Releases, id: &ReleaseId, baseline: Option<&Manifest>) -> Option<ReleaseSummary> {
    let info = releases.get(id).ok()?;
    let manifest = read_manifest(&releases.dir(id));
    let (notes, published_ms, changes) = match &manifest {
        Some(m) => (cap_notes(&m.notes), m.published_ms, changed_binaries(m, baseline)),
        None => (String::new(), 0, Vec::new()),
    };
    Some(ReleaseSummary {
        id: info.id,
        version: info.version,
        commit: info.commit,
        channel: info.channel,
        notes,
        published_ms,
        download_bytes: 0,
        api: info.api,
        store_schema: info.store_schema,
        changes,
        signed: info.signed,
        signed_by: info.signed_by,
    })
}

fn cap_notes(notes: &str) -> String {
    if notes.len() <= MAX_NOTES_BYTES {
        return notes.to_owned();
    }
    let mut end = MAX_NOTES_BYTES;
    while !notes.is_char_boundary(end) {
        end -= 1;
    }
    notes.get(..end).unwrap_or_default().to_owned()
}

fn changed_binaries(m: &Manifest, baseline: Option<&Manifest>) -> Vec<String> {
    let Some(base) = baseline else { return Vec::new() };
    m.artifacts
        .iter()
        .filter(|a| a.kind == ArtifactKind::Binary)
        .filter(|a| !base.artifacts.iter().any(|b| b.name == a.name && b.sha256 == a.sha256))
        .map(|a| a.name.clone())
        .collect()
}

/// `releases/<id>/release.json`: regular file, no symlink, bounded.
fn read_manifest(dir: &Path) -> Option<Manifest> {
    let bytes = read_small(&dir.join("release.json"), u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX))?;
    Manifest::parse(&bytes).ok()
}

/// Read a regular file of at most `limit` bytes; `None` for anything else (a symlink, a FIFO, a directory, too
/// big). The type is checked before the open, so nothing can block, and again on the open file.
fn read_small(path: &Path, limit: u64) -> Option<Vec<u8>> {
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes).ok()?;
    (u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= limit).then_some(bytes)
}

fn installed_summary(core: &Core, releases: &Releases, current: Option<&ReleaseId>) -> Option<ReleaseSummary> {
    let id = current?;
    let key = id.to_string();
    if let Some((cached, summary)) = &core.updates.inner.lock().installed
        && *cached == key
    {
        return summary.clone();
    }
    let summary = summary_of(releases, id, None);
    core.updates.inner.lock().installed = Some((key, summary.clone()));
    summary
}

/// How many trusted keys are usable now, and what is wrong with the key set (if anything).
fn key_state(core: &Core) -> (u32, Option<String>) {
    let state = match UpdateState::load(home(core)) {
        Ok(s) => s,
        Err(e) => return (0, Some(describe(&e))),
    };
    match effective_keys(home(core), &state) {
        Ok(keys) => {
            let usable = u32::try_from(keys.usable(now_ms()).len()).unwrap_or(u32::MAX);
            (usable, None)
        }
        Err(e) => (0, Some(describe(&e))),
    }
}

/// The full status, as `UpdateStatus` answers and `UpdateChanged` carries.
pub(crate) fn status(core: &Arc<Core>) -> UpdateStatus {
    let resolved = resolve_settings(core);
    let releases = Releases::new(home(core));
    let current = releases.current();
    let installed = installed_summary(core, &releases, current.as_ref());
    let (trusted_keys, key_problem) = key_state(core);
    let installed_mode = current.is_some();
    let feed_configured = resolved.settings.url.is_some();

    let g = core.updates.inner.lock();
    let mut problems: Vec<String> = Vec::new();
    problems.extend(g.last_error.clone());
    if feed_configured && installed_mode {
        match key_problem {
            Some(p) => problems.push(p),
            None if trusted_keys == 0 => problems.push(
                "updates are off: no trusted release key is usable (this build ships none, or every key has expired)".into(),
            ),
            None => {}
        }
    }
    problems.extend(resolved.notes);
    UpdateStatus {
        installed,
        installed_mode,
        feed_configured,
        trusted_keys,
        phase: g.phase.clone(),
        available: g.available.as_ref().map(|a| a.summary.clone()),
        staged: g.staged.clone(),
        last_check_ms: g.last_check_ms,
        next_check_ms: g.next_check_ms,
        last_error: (!problems.is_empty()).then(|| problems.join("; ")),
        last_outcome: g.last_outcome.clone(),
        settings: Some(resolved.settings),
    }
}

/// Tell every client the status as it is now (also after a change of an `updates.*` setting, which the status embeds).
pub(crate) fn publish(core: &Arc<Core>) {
    core.publish(Event::UpdateChanged(status(core)));
}

/// Change the state, then tell the clients.
fn mutate<R>(core: &Arc<Core>, f: impl FnOnce(&mut Inner) -> R) -> R {
    let r = f(&mut core.updates.inner.lock());
    publish(core);
    r
}

/// The message people see for an updater refusal.
fn describe(e: &ReleaseError) -> String {
    let text = match e {
        ReleaseError::Locked => "another update or activation is running (the release lock is held); it will be tried again later".to_owned(),
        ReleaseError::Network(m) => format!("could not reach the update feed ({m}); it will be tried again later"),
        other => other.to_string(),
    };
    text.chars().take(MAX_ERROR_CHARS).collect()
}

/// Persist the staged/notified fields (and whatever else `f` changes) in `updates/state.json`.
async fn persist(core: &Arc<Core>, f: impl FnOnce(&mut UpdateState) + Send + 'static) {
    let home = home(core).to_path_buf();
    let done = tokio::task::spawn_blocking(move || -> Result<(), ReleaseError> {
        let mut st = UpdateState::load(&home)?;
        f(&mut st);
        st.save(&home)
    })
    .await;
    match done {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!("update state not saved: {e}"),
        Err(e) => tracing::warn!("update state not saved: {e}"),
    }
}

// ───────────────────────────────────── start and restore ─────────────────────────────────────

/// Start the service: restore what a restart must not lose, report how the last activation ended, and spawn the
/// scheduler. Called once at daemon start.
pub(crate) fn start(core: &Arc<Core>) {
    core.updates.inner.lock().timing = Timing::from_env();
    let marker_pending = restore(core);
    let weak = Arc::downgrade(core);
    tokio::spawn(scheduler(weak.clone()));
    tokio::spawn(watch_subzero(weak.clone(), core.signals.subscribe()));
    if marker_pending {
        tokio::spawn(resolve_marker(weak));
    }
}

/// Load the persisted state and the outcome files. `true` when the marker could not be settled without asking
/// sub-zero (`ListReleases`).
fn restore(core: &Arc<Core>) -> bool {
    let home = home(core).to_path_buf();
    let releases = Releases::new(&home);
    let current = releases.current();
    let baseline = current.as_ref().and_then(|id| read_manifest(&releases.dir(id)));
    let mut clear_staged = false;
    let mut staged = None;
    let (last_check_ms, last_error): (Option<Millis>, Option<String>);

    match UpdateState::load(&home) {
        Ok(st) => {
            last_check_ms = st.last_check_ms;
            last_error = st.last_error.clone();
            if let Some(raw) = st.staged.as_deref() {
                match staged_still_valid(&releases, raw, current.as_ref(), baseline.as_ref()) {
                    Some(s) => staged = Some(s),
                    None => clear_staged = true,
                }
            }
        }
        Err(e) => {
            last_check_ms = None;
            last_error = Some(describe(&e));
        }
    }

    // How the last activation ended: sub-zero's file first, then the marker mlcd wrote before asking.
    let marker = read_marker(&home);
    let mut outcome = read_last_activation(&home);
    let mut pending = false;
    if outcome.is_none()
        && let Some(m) = &marker
    {
        match marker_outcome(m, current.as_ref()) {
            Settled::Outcome(o) => outcome = Some(o),
            Settled::Nothing => {}
            Settled::AskSubzero if core.cfg.subzero => pending = true,
            Settled::AskSubzero => {}
        }
    }
    if marker.is_some() && !pending {
        remove_marker(&home);
    }
    if let Some(o) = &outcome {
        // A release that went live (or was rolled back from) is no longer "staged".
        let id = match o {
            UpdateOutcome::Applied { id, .. } => id,
            UpdateOutcome::RolledBack { from, .. } => from,
        };
        if staged.as_ref().is_some_and(|s| s.id == *id) {
            staged = None;
            clear_staged = true;
        }
    }

    {
        let mut g = core.updates.inner.lock();
        g.last_check_ms = last_check_ms;
        g.last_error = last_error;
        g.staged = staged;
        g.last_outcome = outcome;
        g.phase = g.resting();
    }
    if clear_staged {
        // Best effort and synchronous: a stale "staged" must not come back at the next start.
        let cleared = UpdateState::load(&home).and_then(|mut st| {
            st.staged = None;
            st.save(&home)
        });
        if let Err(e) = cleared {
            tracing::warn!("update state not saved: {e}");
        }
    }
    pending
}

/// The staged release `raw` names, if it is still installed, still `Staged|Good`, not the current release and
/// newer than what runs.
fn staged_still_valid(releases: &Releases, raw: &str, current: Option<&ReleaseId>, baseline: Option<&Manifest>) -> Option<ReleaseSummary> {
    let id = ReleaseId::parse(raw).ok()?;
    if current == Some(&id) {
        return None;
    }
    let info = releases.get(&id).ok()?;
    if !matches!(info.status, ReleaseStatus::Staged | ReleaseStatus::Good) {
        return None;
    }
    // Never offer an older release than the one that runs: a switch to it would be a downgrade.
    if let Some(base) = baseline {
        let staged_version = read_manifest(&releases.dir(&id))?.version().ok()?;
        if staged_version.cmp_precedence(&base.version().ok()?) != std::cmp::Ordering::Greater {
            return None;
        }
    }
    summary_of(releases, &id, baseline)
}

// ── the activation marker (`updates/applying.json`) and sub-zero's `last-activation.json` ──

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MarkerKind {
    Apply,
    Rollback,
}

/// Written before the switch is asked for: what mlcd was doing when it was restarted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Marker {
    /// The release the request aims at (the one to activate, or the one to go back to).
    id: String,
    /// The release that was current when it was asked.
    #[serde(default)]
    from: Option<String>,
    kind: MarkerKind,
    at_ms: Millis,
}

fn marker_path(home: &Path) -> PathBuf {
    updates_dir(home).join(MARKER_FILE)
}

fn read_marker(home: &Path) -> Option<Marker> {
    serde_json::from_slice(&read_small(&marker_path(home), MAX_SMALL_FILE)?).ok()
}

fn remove_marker(home: &Path) {
    let _ = std::fs::remove_file(marker_path(home));
}

fn write_marker(home: &Path, m: &Marker) -> std::io::Result<()> {
    let dir = updates_dir(home);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let tmp = dir.join(format!(".{MARKER_FILE}.tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let bytes = serde_json::to_vec_pretty(m).map_err(std::io::Error::other)?;
    let result = (|| {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, marker_path(home))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// What sub-zero writes to `releases/last-activation.json` (its own type lives in `mlc-subzero`, which mlcd does
/// not depend on).
#[derive(Deserialize)]
struct LastActivation {
    id: String,
    outcome: String,
    #[serde(default)]
    reason: String,
    ms: Millis,
    #[serde(default)]
    to: Option<String>,
}

/// Read, delete and translate `releases/last-activation.json`. The file is removed whatever it holds: a damaged
/// one would otherwise be read again at every start.
fn read_last_activation(home: &Path) -> Option<UpdateOutcome> {
    let path = mlc_release::layout::releases_root(home).join(LAST_ACTIVATION_FILE);
    if std::fs::symlink_metadata(&path).is_err() {
        return None;
    }
    let parsed = read_small(&path, MAX_SMALL_FILE).and_then(|b| serde_json::from_slice::<LastActivation>(&b).ok());
    if let Err(e) = std::fs::remove_file(&path) {
        tracing::warn!("cannot remove {}: {e}", path.display());
    }
    let Some(a) = parsed else {
        tracing::warn!("{} was not a valid activation report; ignored", path.display());
        return None;
    };
    match a.outcome.as_str() {
        "applied" => Some(UpdateOutcome::Applied { id: a.id, at_ms: a.ms }),
        "rolled_back" => Some(UpdateOutcome::RolledBack { from: a.id, to: a.to.unwrap_or_default(), reason: a.reason, at_ms: a.ms }),
        other => {
            tracing::warn!("activation report with an unknown outcome {other:?}; ignored");
            None
        }
    }
}

enum Settled {
    Outcome(UpdateOutcome),
    /// The request did not change anything (or cannot be judged): nothing to report.
    Nothing,
    /// The current release is neither of the two: only sub-zero knows (`ListReleases`).
    AskSubzero,
}

fn marker_outcome(m: &Marker, current: Option<&ReleaseId>) -> Settled {
    let cur = current.map(ToString::to_string);
    match m.kind {
        MarkerKind::Apply if cur.as_deref() == Some(m.id.as_str()) => Settled::Outcome(UpdateOutcome::Applied { id: m.id.clone(), at_ms: now_ms() }),
        MarkerKind::Rollback if cur.as_deref() == Some(m.id.as_str()) => Settled::Outcome(UpdateOutcome::RolledBack {
            from: m.from.clone().unwrap_or_default(),
            to: m.id.clone(),
            reason: "rolled back on request".into(),
            at_ms: now_ms(),
        }),
        // Still on the release it started from: the switch never happened.
        _ if cur == m.from => Settled::Nothing,
        MarkerKind::Apply => Settled::AskSubzero,
        MarkerKind::Rollback => Settled::Nothing,
    }
}

/// Ask sub-zero what became of an activation whose marker no file could settle: a release it marked `Bad` was
/// rolled back from; one that is merely `Staged` was never switched to.
async fn resolve_marker(core: std::sync::Weak<Core>) {
    let deadline = Instant::now() + SUBZERO_WAIT;
    loop {
        let Some(core) = core.upgrade() else { return };
        if core.is_shutting_down() {
            return;
        }
        let home = home(&core).to_path_buf();
        let Some(marker) = read_marker(&home) else { return };
        match crate::subzero::request(&core, SzRequest::ListReleases).await {
            Ok(SzResponse::Releases(list)) => {
                let current = Releases::new(&home).current().map(|c| c.to_string()).unwrap_or_default();
                let outcome = list.iter().find(|r| r.id == marker.id).and_then(|r| match r.status {
                    ReleaseStatus::Bad => Some(UpdateOutcome::RolledBack {
                        from: marker.id.clone(),
                        to: current,
                        reason: "sub-zero marked the release as failed and went back".into(),
                        at_ms: now_ms(),
                    }),
                    ReleaseStatus::Active | ReleaseStatus::Good if r.active => Some(UpdateOutcome::Applied { id: marker.id.clone(), at_ms: now_ms() }),
                    _ => None,
                });
                remove_marker(&home);
                if let Some(o) = outcome {
                    mutate(&core, |g| g.last_outcome = Some(o));
                }
                return;
            }
            Ok(_) => {
                remove_marker(&home);
                return;
            }
            Err(e) => {
                if Instant::now() >= deadline {
                    tracing::debug!("the last activation could not be resolved: {}", e.message);
                    return;
                }
            }
        }
        drop(core);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// A rollback announced by sub-zero while this mlcd still runs becomes the outcome right away.
async fn watch_subzero(core: std::sync::Weak<Core>, mut bus: tokio::sync::broadcast::Receiver<Event>) {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match bus.recv().await {
            Ok(Event::Subzero(SzEvent::ReleaseRolledBack { from, to, reason })) => {
                let Some(core) = core.upgrade() else { return };
                remove_marker(home(&core));
                let cleared = mutate(&core, |g| {
                    g.last_outcome = Some(UpdateOutcome::RolledBack { from: from.clone(), to, reason, at_ms: now_ms() });
                    g.applying_since = None;
                    let cleared = g.staged.as_ref().is_some_and(|s| s.id == from);
                    if cleared {
                        g.staged = None;
                    }
                    if g.phase == UpdatePhase::Applying {
                        g.phase = g.resting();
                    }
                    cleared
                });
                if cleared {
                    persist(&core, |st| st.staged = None).await;
                }
            }
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return,
        }
    }
}

// ───────────────────────────────────── scheduler ─────────────────────────────────────

async fn scheduler(core: std::sync::Weak<Core>) {
    let (mut shutdown, t) = {
        let Some(c) = core.upgrade() else { return };
        (c.shutdown_tx.subscribe(), timing(&c))
    };
    let started_ms = now_ms();
    let mut first_done = false;
    let mut next_idle = Instant::now();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(t.tick) => {}
            _ = shutdown.wait_for(|v| *v) => return,
        }
        let Some(core) = core.upgrade() else { return };
        if core.is_shutting_down() {
            return;
        }
        // A long check or download ends with the daemon: dropping the future cleans up its staging directory.
        tokio::select! {
            _ = tick(&core, &t, started_ms, &mut first_done, &mut next_idle) => {}
            _ = shutdown.wait_for(|v| *v) => return,
        }
    }
}

/// Is the service allowed to act on its own? A feed, an installed release and a usable key.
fn enabled(core: &Core, r: &Resolved) -> bool {
    r.settings.url.is_some() && Releases::new(home(core)).current().is_some() && key_state(core).0 > 0
}

/// Jitter of -10 % .. +10 % of `interval`, from `seed`.
fn jittered(interval: Duration, seed: u64) -> Duration {
    let mix = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 33;
    let permille = 900 + mix % 201; // 900..=1100
    let ms = u128::from(u64::try_from(interval.as_millis()).unwrap_or(u64::MAX)).saturating_mul(u128::from(permille)) / 1000;
    Duration::from_millis(u64::try_from(ms).unwrap_or(u64::MAX))
}

fn jittered_ms(interval: Duration) -> u64 {
    let seed = now_ms() ^ u64::from(std::process::id()).rotate_left(32);
    u64::try_from(jittered(interval, seed).as_millis()).unwrap_or(u64::MAX)
}

fn set_next_check(core: &Arc<Core>, next: Option<Millis>) {
    let changed = {
        let mut g = core.updates.inner.lock();
        let changed = g.next_check_ms != next;
        g.next_check_ms = next;
        changed
    };
    if changed {
        publish(core);
    }
}

async fn tick(core: &Arc<Core>, t: &Timing, started_ms: Millis, first_done: &mut bool, next_idle: &mut Instant) {
    watchdog(core);
    let r = resolve_settings(core);
    if !enabled(core, &r) {
        set_next_check(core, None);
        return;
    }
    let now = now_ms();
    let due = {
        let g = core.updates.inner.lock();
        match r.settings.check {
            CheckEvery::Never => None,
            _ if !*first_done => Some(started_ms.saturating_add(u64::try_from(t.start_delay.as_millis()).unwrap_or(u64::MAX))),
            CheckEvery::Startup => None,
            CheckEvery::Daily => Some(g.next_check_ms.unwrap_or_else(|| g.last_check_ms.map_or(now, |l| l.saturating_add(jittered_ms(t.interval))))),
        }
    };
    set_next_check(core, due);
    if due.is_some_and(|d| now_ms() >= d) {
        *first_done = true;
        match do_check(core).await {
            Ok(true) => {
                let _ = do_stage(core).await;
            }
            Ok(false) => {}
            Err(e) => tracing::debug!("scheduled update check skipped: {}", e.message),
        }
        let next = (r.settings.check == CheckEvery::Daily).then(|| now_ms().saturating_add(jittered_ms(t.interval)));
        set_next_check(core, next);
    }

    if Instant::now() >= *next_idle {
        *next_idle = Instant::now() + t.idle_poll;
        let armed = core.updates.inner.lock().armed;
        if r.settings.apply == ApplyPolicy::WhenIdle || armed {
            idle_apply(core).await;
        }
    }
}

/// An activation that was committed but never restarted mlcd (an unsupervised mlcd is only resumed) must not
/// leave the service in `Applying` forever.
fn watchdog(core: &Arc<Core>) {
    heal_orphaned_phase(core);
    let drain = Duration::from_secs(u64::from(resolve_settings(core).settings.drain_minutes) * 60);
    let lost = core.updates.inner.lock().applying_since.is_some_and(|s| s.elapsed() > drain + APPLY_GRACE);
    if lost {
        remove_marker(home(core));
        mutate(core, |g| {
            g.applying_since = None;
            g.last_error = Some("the activation was committed, but mlcd was not restarted: it still runs the old release (is sub-zero supervising mlcd?)".into());
            g.phase = g.resting();
        });
    }
}

/// A check or download runs under `State::op`. A phase of `Checking`/`Downloading` while nobody holds it belongs
/// to an operation that is gone (it panicked); the service must not stay there for good (Apply is refused, Check
/// is disabled in that phase).
fn heal_orphaned_phase(core: &Arc<Core>) {
    let Ok(_op) = core.updates.op.try_lock() else { return };
    let orphaned = matches!(core.updates.inner.lock().phase, UpdatePhase::Checking | UpdatePhase::Downloading { .. });
    if orphaned {
        mutate(core, |g| g.phase = g.resting());
    }
}

/// How long to wait for sub-zero's answer to an activation: its drain of busy agents, then the time it has to
/// restart mlcd (the same bound the watchdog uses).
fn activation_deadline(drain_minutes: u32) -> Duration {
    Duration::from_secs(u64::from(drain_minutes) * 60) + APPLY_GRACE
}

/// Apply the staged release if no agent is working and nothing else is going on.
async fn idle_apply(core: &Arc<Core>) {
    let id = {
        let g = core.updates.inner.lock();
        let ready = matches!(g.phase, UpdatePhase::Staged | UpdatePhase::Failed { .. });
        match g.staged.as_ref() {
            Some(s) if ready && g.refused.as_deref() != Some(s.id.as_str()) => s.id.clone(),
            _ => return,
        }
    };
    if crate::quiesce::is_quiesced(core) || crate::quiesce::busy_agents(core) > 0 {
        return;
    }
    if let Err(e) = begin(core, Kind::Apply).await {
        tracing::info!("automatic update apply: {}", e.message);
        // sub-zero not being there (yet) is worth trying again at the next look; a refusal is not.
        if e.code != ErrorCode::Unavailable {
            mutate(core, |g| g.refused = Some(id));
        }
    }
}

// ───────────────────────────────────── check ─────────────────────────────────────

fn require_feed(r: &Resolved) -> RpcResult<()> {
    if r.settings.url.is_some() {
        return Ok(());
    }
    let mut message = String::from("no update feed is configured: set updates.url");
    if !r.notes.is_empty() {
        message.push_str(&format!(" ({})", r.notes.join("; ")));
    }
    Err(RpcError::new(ErrorCode::Unavailable, message))
}

fn require_installed(core: &Core) -> RpcResult<()> {
    if Releases::new(home(core)).current().is_some() {
        return Ok(());
    }
    Err(RpcError::new(
        ErrorCode::Unavailable,
        "this mlcd runs from a development build, not from an installed release, so updates do not apply to it (import a build with `mlc update install-local <bin-dir>`)",
    ))
}

fn refuse_while_applying(core: &Core) -> RpcResult<()> {
    if core.updates.inner.lock().phase == UpdatePhase::Applying {
        return Err(RpcError::new(ErrorCode::Conflict, "a release is being switched in right now; wait for mlcd to restart"));
    }
    Ok(())
}

fn make_updater(core: &Core, r: &Resolved) -> Result<Updater, String> {
    let url = r.settings.url.as_deref().ok_or("no update feed is configured: set updates.url")?;
    let feed = make_feed(url).map_err(|why| format!("{URL_SETTING} is not usable: {why}"))?;
    Ok(Updater::new(home(core), feed, crate::hello::build_info(), &r.settings.channel))
}

/// Ask the feed. `Ok(true)` when it offers a release that is newer than what runs and not staged yet. The
/// updater's refusals are `Ok(false)` with `last_error` set (they are state, not request failures); `Err` is
/// only "cannot even try" (no feed, dev mode, an activation in progress).
async fn do_check(core: &Arc<Core>) -> RpcResult<bool> {
    let r = resolve_settings(core);
    require_feed(&r)?;
    require_installed(core)?;
    let _op = core.updates.op.lock().await;
    refuse_while_applying(core)?;
    let mut cancel = core.updates.cancel.subscribe();
    let updater = match make_updater(core, &r) {
        Ok(u) => u,
        Err(message) => {
            mutate(core, |g| g.last_error = Some(message));
            return Ok(false);
        }
    };
    mutate(core, |g| g.phase = UpdatePhase::Checking);
    let result = tokio::select! {
        r = updater.check() => Some(r),
        _ = cancel.changed() => None,
    };
    // The time the updater recorded in `state.json` (it is what a restart reads back).
    let now = UpdateState::load(home(core)).ok().and_then(|st| st.last_check_ms).unwrap_or_else(now_ms);
    let found = mutate(core, |g| {
        g.phase = g.resting();
        match result {
            None => false,
            Some(Ok(CheckOutcome::UpToDate { .. })) => {
                g.available = None;
                g.last_error = None;
                g.last_check_ms = Some(now);
                false
            }
            Some(Ok(CheckOutcome::Available(a))) => {
                g.last_error = None;
                g.last_check_ms = Some(now);
                let staged_already = g.staged.as_ref().is_some_and(|s| s.id == a.summary.id);
                if staged_already {
                    g.available = None;
                    false
                } else {
                    g.available = Some(a);
                    true
                }
            }
            // Whatever was available or staged before stays: a bad answer is not a reason to forget a good one.
            Some(Err(e)) => {
                g.last_error = Some(describe(&e));
                g.last_check_ms = Some(now);
                false
            }
        }
    });
    Ok(found)
}

// ───────────────────────────────────── download ─────────────────────────────────────

/// Download and verify the available release, then record it as staged. `Ok` also when the updater refuses
/// (see [`do_check`]); `Err` when there is nothing to download.
async fn do_stage(core: &Arc<Core>) -> RpcResult<()> {
    let r = resolve_settings(core);
    require_feed(&r)?;
    require_installed(core)?;
    let _op = core.updates.op.lock().await;
    refuse_while_applying(core)?;
    let found = {
        let g = core.updates.inner.lock();
        match g.available.clone() {
            Some(a) => a,
            None if g.staged.is_some() => return Ok(()),
            None => return Err(RpcError::new(ErrorCode::NotFound, "no release is available to download: check for updates first")),
        }
    };
    let id = found.summary.id.clone();
    // A release that was activated and failed is installed as `Bad`. Staging would hand it back as new.
    if let Ok(rid) = ReleaseId::parse(&id)
        && Releases::new(home(core)).get(&rid).is_ok_and(|i| i.status == ReleaseStatus::Bad)
    {
        mutate(core, |g| {
            g.last_error = Some(format!("release {id} failed to run earlier and was rolled back; it is not offered again, a newer release is needed"));
        });
        return Ok(());
    }
    let updater = match make_updater(core, &r) {
        Ok(u) => u,
        Err(message) => {
            mutate(core, |g| g.last_error = Some(message));
            return Ok(());
        }
    };
    let mut cancel = core.updates.cancel.subscribe();
    let total: u64 = found.manifest.artifacts.iter().fold(0u64, |a, x| a.saturating_add(x.size));
    mutate(core, |g| {
        g.phase = UpdatePhase::Downloading { done: 0, total };
        g.last_progress = Some(Instant::now());
    });

    let per_artifact: Mutex<HashMap<String, u64>> = Mutex::new(HashMap::new());
    let progress_core = core.clone();
    let progress = move |name: &str, done: u64, _of: u64| {
        let overall = {
            let mut m = per_artifact.lock();
            m.insert(name.to_owned(), done);
            m.values().fold(0u64, |a, v| a.saturating_add(*v)).min(total)
        };
        let publish_now = {
            let mut g = progress_core.updates.inner.lock();
            if matches!(g.phase, UpdatePhase::Downloading { .. }) {
                g.phase = UpdatePhase::Downloading { done: overall, total };
            }
            let due = g.last_progress.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY);
            if due {
                g.last_progress = Some(Instant::now());
            }
            due
        };
        if publish_now {
            publish(&progress_core);
        }
    };

    let delay = core
        .store
        .get_setting(STAGE_DELAY_SETTING)
        .ok()
        .flatten()
        .and_then(|v| v.as_u64())
        .map_or(Duration::ZERO, |ms| Duration::from_millis(ms.min(60_000)));
    let result = tokio::select! {
        r = async {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            updater.stage(&found, &progress).await
        } => Some(r),
        _ = cancel.changed() => None,
    };

    match result {
        None => {
            mutate(core, |g| g.phase = g.resting());
        }
        Some(Ok(_info)) => {
            let mut summary = found.summary.clone();
            summary.download_bytes = 0;
            let (id, version) = (summary.id.clone(), summary.version.clone());
            // Durable first: a status that says "staged" has already been written down.
            persist(core, move |st| {
                st.staged = Some(id);
                st.notified = Some(version);
            })
            .await;
            mutate(core, |g| {
                g.staged = Some(summary);
                g.available = None;
                g.last_error = None;
                g.refused = None;
                // A "when idle" request was for the release the person saw, not for this one.
                g.armed = false;
                g.phase = UpdatePhase::Staged;
            });
        }
        Some(Err(e)) => {
            let message = describe(&e);
            mutate(core, |g| {
                g.last_error = Some(message.clone());
                g.phase = UpdatePhase::Failed { message };
            });
        }
    }
    Ok(())
}

// ───────────────────────────────────── apply and rollback ─────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Apply,
    Rollback,
}

/// Ask sub-zero to switch (`Apply`: to the staged release; `Rollback`: back to `previous`) and answer with
/// phase `Applying` at once. The request runs on in the background: sub-zero answers when the switch is
/// committed, and restarts mlcd (and with it this process) right after. What can be known quickly is reported
/// to the caller: sub-zero not connected, or refusing, within [`Timing::early`] is an `Err`.
async fn begin(core: &Arc<Core>, kind: Kind) -> RpcResult<()> {
    let r = resolve_settings(core);
    require_installed(core)?;
    let releases = Releases::new(home(core));
    let current = releases.current().map(|c| c.to_string());
    let (request, marker) = match kind {
        Kind::Apply => {
            let staged = core.updates.inner.lock().staged.clone();
            let staged = staged.ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no release is staged: check for updates first"))?;
            let on_disk = ReleaseId::parse(&staged.id).ok().and_then(|id| releases.get(&id).ok());
            if on_disk.is_none() {
                mutate(core, |g| {
                    g.staged = None;
                    g.phase = g.resting();
                });
                persist(core, |st| st.staged = None).await;
                return Err(RpcError::new(ErrorCode::NotFound, format!("the staged release {} is no longer installed; check for updates again", staged.id)));
            }
            let drain_ms = u64::from(r.settings.drain_minutes).saturating_mul(60_000);
            (SzRequest::ActivateRelease { id: staged.id.clone(), drain_ms }, Marker { id: staged.id, from: current, kind: MarkerKind::Apply, at_ms: now_ms() })
        }
        Kind::Rollback => {
            let previous = releases.previous().ok_or_else(|| RpcError::new(ErrorCode::Conflict, "there is no previous release to go back to"))?;
            // sub-zero will not go back to a release that failed an earlier activation: say so without claiming
            // `Applying` (nothing is attempted, so nothing failed).
            if releases.get(&previous).is_ok_and(|i| i.status == ReleaseStatus::Bad) {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    format!("the previous release {previous} failed an earlier activation and is marked bad, so there is nothing to go back to; install another release instead"),
                ));
            }
            (SzRequest::RollbackRelease, Marker { id: previous.to_string(), from: current, kind: MarkerKind::Rollback, at_ms: now_ms() })
        }
    };

    // Claim the machine: only one activation at a time, and not while a check or download runs.
    {
        let mut g = core.updates.inner.lock();
        match g.phase {
            UpdatePhase::Applying => return Err(RpcError::new(ErrorCode::Conflict, "a release is already being switched in")),
            UpdatePhase::Checking | UpdatePhase::Downloading { .. } => {
                return Err(RpcError::new(ErrorCode::Conflict, "a check or download is running; wait for it or cancel it first"));
            }
            _ => {}
        }
        g.phase = UpdatePhase::Applying;
        g.applying_since = Some(Instant::now());
        g.armed = false;
    }
    publish(core);
    if let Err(e) = write_marker(home(core), &marker) {
        tracing::warn!("cannot write the activation marker: {e}");
    }

    let (tx, rx) = oneshot::channel::<Result<(), RpcError>>();
    let task_core = core.clone();
    // sub-zero answers an activation only after it drained busy agents: wait as long as that may take.
    let deadline = activation_deadline(r.settings.drain_minutes);
    tokio::spawn(async move {
        let result = crate::subzero::request_within(&task_core, request, deadline).await;
        match result {
            Ok(_) => {
                let _ = tx.send(Ok(()));
            }
            Err(e) => {
                remove_marker(home(&task_core));
                mutate(&task_core, |g| {
                    g.applying_since = None;
                    g.last_error = Some(e.message.clone());
                    g.phase = UpdatePhase::Failed { message: e.message.clone() };
                });
                let _ = tx.send(Err(e));
            }
        }
    });
    match tokio::time::timeout(timing(core).early, rx).await {
        Ok(Ok(Err(e))) => Err(e),
        _ => Ok(()),
    }
}

// ───────────────────────────────────── requests ─────────────────────────────────────

/// Serve `UpdateStatus | UpdateCheck | UpdateDownload | UpdateApply | UpdateRollback | UpdateCancel`.
pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::UpdateStatus => {}
        Request::UpdateCheck => {
            if detached(core, |c| async move { do_check(&c).await }).await? {
                // The check found something: fetch it in the background, as the scheduler would. The answer does
                // not wait for the download; its progress and end arrive as `UpdateChanged`.
                let c = core.clone();
                tokio::spawn(async move {
                    if let Err(e) = do_stage(&c).await {
                        tracing::debug!("download after a check: {}", e.message);
                    }
                });
            }
        }
        Request::UpdateDownload => detached(core, |c| async move { do_stage(&c).await }).await?,
        Request::UpdateApply { when } => apply_request(core, when).await?,
        Request::UpdateRollback => begin(core, Kind::Rollback).await?,
        Request::UpdateCancel => {
            core.updates.cancel.send_modify(|n| *n = n.wrapping_add(1));
            mutate(core, |g| g.armed = false);
            // Nothing is running but the phase says so (an operation that died): Cancel is how a person heals it.
            heal_orphaned_phase(core);
        }
        _ => return Err(RpcError::bad_request("not an update request")),
    }
    Ok(Response::Update(status(core)))
}

/// Run a check or download as a task of its own and wait for it. The operation must not be tied to the request
/// that asked for it: the server drops a request when its client's connection closes, and a future dropped at an
/// await would leave the phase at `Checking`/`Downloading` for good.
async fn detached<T, F, Fut>(core: &Arc<Core>, f: F) -> RpcResult<T>
where
    T: Send + 'static,
    F: FnOnce(Arc<Core>) -> Fut,
    Fut: std::future::Future<Output = RpcResult<T>> + Send + 'static,
{
    tokio::spawn(f(core.clone())).await.map_err(|e| RpcError::internal(format!("the update operation did not finish: {e}")))?
}

async fn apply_request(core: &Arc<Core>, when: ApplyWhen) -> RpcResult<()> {
    match when {
        ApplyWhen::Now => begin(core, Kind::Apply).await,
        ApplyWhen::WhenIdle => {
            if core.updates.inner.lock().staged.is_none() {
                return Err(RpcError::new(ErrorCode::NotFound, "no release is staged: check for updates first"));
            }
            if !crate::quiesce::is_quiesced(core) && crate::quiesce::busy_agents(core) == 0 {
                return begin(core, Kind::Apply).await;
            }
            // The scheduler looks again every minute and switches once the agents are idle.
            mutate(core, |g| g.armed = true);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_urls_are_absolute_plain_paths() {
        assert_eq!(file_url_path("/srv/feed").unwrap(), PathBuf::from("/srv/feed"));
        assert_eq!(file_url_path("/a%20b/c").unwrap(), PathBuf::from("/a b/c"));
        assert!(file_url_path("host/srv").is_err(), "a host part");
        assert!(file_url_path("relative").is_err());
        assert!(file_url_path("/a/../b").is_err(), "parent components");
        assert!(file_url_path("/a/./b").is_err());
        assert!(file_url_path("/a%zz").is_err(), "bad escape");
        assert!(file_url_path("/a%").is_err(), "truncated escape");
        assert!(file_url_path("/a%00b").is_err(), "NUL");
        assert!(file_url_path("/a%ff").is_err(), "not UTF-8");
    }

    #[test]
    fn feed_urls_are_https_or_file_never_http() {
        assert!(make_feed("https://updates.example.com/malachite").is_ok());
        assert!(make_feed("file:///tmp/feed").is_ok());
        for bad in ["http://updates.example.com", "http://127.0.0.1:8000", "ftp://x", "updates.example.com", "file://host/x", "file://relative", "", "javascript:alert(1)"] {
            assert!(make_feed(bad).is_err(), "{bad} must be refused");
        }
        assert!(make_feed(&format!("https://x/{}", "a".repeat(3000))).is_err(), "bounded length");
    }

    #[test]
    fn jitter_stays_within_ten_percent() {
        let base = Duration::from_secs(6 * 3600);
        for seed in (0..2000u64).map(|i| i.wrapping_mul(0x1234_5678_9abc_def1)) {
            let j = jittered(base, seed);
            assert!(j >= base.mul_f64(0.9) && j <= base.mul_f64(1.1), "{j:?}");
        }
        assert_eq!(jittered(Duration::ZERO, 7), Duration::ZERO);
        // Not constant: different seeds give different delays.
        assert_ne!(jittered(base, 1), jittered(base, 2));
    }

    #[test]
    fn notes_are_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_NOTES_BYTES);
        let cut = cap_notes(&long);
        assert!(cut.len() <= MAX_NOTES_BYTES);
        assert!(cut.chars().all(|c| c == 'é'));
        assert_eq!(cap_notes("short"), "short");
    }

    #[test]
    fn words_ignore_case_and_underscores() {
        assert_eq!(word(&serde_json::json!(" When_Idle ")).as_deref(), Some("when-idle"));
        assert_eq!(word(&serde_json::json!(3)), None);
    }

    #[test]
    fn markers_settle_by_the_current_release() {
        let id = |s: &str| ReleaseId::parse(s).unwrap();
        let m = Marker { id: "0.3.0+aaaaaaa".into(), from: Some("0.2.0+bbbbbbb".into()), kind: MarkerKind::Apply, at_ms: 1 };
        assert!(matches!(marker_outcome(&m, Some(&id("0.3.0+aaaaaaa"))), Settled::Outcome(UpdateOutcome::Applied { .. })));
        assert!(matches!(marker_outcome(&m, Some(&id("0.2.0+bbbbbbb"))), Settled::Nothing), "never switched");
        assert!(matches!(marker_outcome(&m, Some(&id("0.1.0+ccccccc"))), Settled::AskSubzero));
        let back = Marker { kind: MarkerKind::Rollback, id: "0.2.0+bbbbbbb".into(), from: Some("0.3.0+aaaaaaa".into()), at_ms: 1 };
        assert!(matches!(marker_outcome(&back, Some(&id("0.2.0+bbbbbbb"))), Settled::Outcome(UpdateOutcome::RolledBack { .. })));
        assert!(matches!(marker_outcome(&back, Some(&id("0.3.0+aaaaaaa"))), Settled::Nothing));
    }

    #[test]
    fn updater_errors_are_worded_for_people() {
        assert!(describe(&ReleaseError::Locked).contains("will be tried again"));
        assert!(describe(&ReleaseError::Network("timeout".into())).contains("could not reach the update feed (timeout)"));
        assert!(describe(&ReleaseError::BadSignature("x".into())).contains("signature"));
        let long = describe(&ReleaseError::Other("x".repeat(10_000)));
        assert_eq!(long.chars().count(), MAX_ERROR_CHARS);
    }

    #[test]
    fn changes_list_the_binaries_that_differ() {
        use mlc_release::manifest::Artifact;
        let art = |name: &str, sha: &str, kind| Artifact { name: name.into(), kind, path: format!("bin/{name}"), size: 1, sha256: sha.repeat(64), mode: 0o755, url: None };
        let mk = |arts: Vec<Artifact>| Manifest {
            format: 1,
            product: "malachite".into(),
            channel: "stable".into(),
            platform: "macos-aarch64".into(),
            version: "1.0.0".into(),
            commit: "abcdef0".into(),
            published_ms: 0,
            expires_ms: 1,
            api: 1,
            min_peer_api: 1,
            store_schema: 1,
            min_updater: None,
            notes: String::new(),
            artifacts: arts,
        };
        let old = mk(vec![art("mlcd", "a", ArtifactKind::Binary), art("mlc", "b", ArtifactKind::Binary)]);
        let new = mk(vec![art("mlcd", "c", ArtifactKind::Binary), art("mlc", "b", ArtifactKind::Binary), art("x", "d", ArtifactKind::Asset)]);
        assert_eq!(changed_binaries(&new, Some(&old)), vec!["mlcd".to_string()]);
        assert!(changed_binaries(&new, None).is_empty());
    }
}
