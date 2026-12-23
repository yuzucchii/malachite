//! `mlc update …`: status, check, download, apply, rollback, install-local, verify and keys
//! (docs/specs/updates.md §6, §9).
//!
//! What is guaranteed:
//!
//! * **The CLI never needs mlcd to update.** `check` and `download` run [`mlc_release::updater::Updater`]
//!   in this process and `apply` / `rollback` talk to sub-zero, so an mlcd that is down or too old to know any
//!   update request cannot get in the way. mlcd is asked only for what only it knows (the `updates.*`
//!   settings, its own update status) and only when it answers within a few seconds without being started.
//! * **Nothing unverified is trusted or shown as trusted.** The feed's bytes are judged by `mlc-release`
//!   (signature, freshness, rollback floor, per-artifact digests); this module prints what that library
//!   accepted. `verify` runs the same verification over a directory. `codesign` is a diagnostic (a warning)
//!   and `gpg` is a second check that can only add a refusal, never replace the Ed25519 one.
//! * **Where the feed comes from, in this order:** `MLC_UPDATE_FEED_DIR` (a directory laid out like the HTTP
//!   feed: tests, mirrors, a USB stick), `MLC_UPDATE_URL`, then mlcd's
//!   `updates.url` (either one https, or `file:///dir` for a local mirror, like mlcd). The channel is `MLC_UPDATE_CHANNEL`, then `updates.channel`, then `stable`. Nothing is
//!   compiled in: without a feed, updates are off.
//! * **Every child process has an end.** `codesign` and `gpg` run in their own process group, tagged for
//!   sub-zero, reported, with a hard timeout after which the group is killed.
//! * **`apply` is a request, not a gamble.** It names the release it will activate before asking, waits for
//!   sub-zero's verdict (`ReleaseChanged` to `Good`, or a rollback) and exits non-zero when the release did
//!   not stay. The activation itself keeps running if this command is interrupted.

use crate::commands::Ctx;
use crate::daemon::CLIENT_NAME;
use crate::format::{ago, bytes, tilde};
use crate::lifetime::{self, Kind};
use crate::style::*;
use crate::{out_json, outln, subzero, version};
use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use mlc_client::Client;
use mlc_client::subzero::SzClient;
use mlc_protocol::subzero::{
    LifetimeKind, ProcOwner, ReleaseInfo, ReleaseStatus, Spawned, SzEvent, SzRequest, SzResponse,
    report_spawn, tag_env_here,
};
use mlc_protocol::update::{UpdatePhase, UpdateStatus};
use mlc_protocol::{ErrorCode, Lifecycle, ReleaseSummary, Request, Response, now_ms, paths};
use mlc_release::error::ReleaseError;
use mlc_release::feed::{Feed, FileFeed, HttpFeed, file_url_path};
use mlc_release::keys::{TrustedKey, TrustedKeys};
use mlc_release::layout::Releases;
use mlc_release::manifest::{self, ArtifactKind, Manifest};
use mlc_release::state::UpdateState;
use mlc_release::updater::{Available, CheckOutcome, Updater, effective_keys, stored_keys_path};
use mlc_release::verify::{
    VerifyContext, sha256_hex, verify_artifact_file, verify_manifest, verify_signature,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Directory feed for tests and mirrors (same layout as the HTTP feed).
pub const ENV_FEED_DIR: &str = "MLC_UPDATE_FEED_DIR";
/// Feed base URL (https; plain http only for localhost with `MLC_UPDATE_ALLOW_LOCALHOST_HTTP=1`).
pub const ENV_FEED_URL: &str = "MLC_UPDATE_URL";
/// Channel (`stable` | `beta`).
pub const ENV_CHANNEL: &str = "MLC_UPDATE_CHANNEL";
/// Test-only: how often `apply --when-idle` looks at the agents, in milliseconds (needs `MLC_HOME`).
pub const ENV_POLL_MS: &str = "MLC_UPDATE_POLL_MS";

/// How long mlcd gets to answer a question that is only asked to enrich the output.
const MLCD_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest one external tool (`codesign`, `gpg`) may run.
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// Extra time over `--drain-minutes` that sub-zero gets to answer `ActivateRelease`.
const ACTIVATE_HEADROOM: Duration = Duration::from_secs(90);
/// sub-zero never drains longer than this (docs/specs/updates.md §7.3, its own cap).
const MAX_DRAIN_MINUTES: u32 = 30;
const DEFAULT_DRAIN_MINUTES: u32 = 10;
/// Lines of release notes shown by `check` before the rest is left to `--json`.
const NOTES_LINES: usize = 40;
/// Longest fingerprint file we read.
const MAX_FINGERPRINT_FILE: u64 = 64 << 10;

/// Release updates: look, download, activate, undo.
#[derive(Subcommand, Debug)]
pub enum UpdateCmd {
    /// Installed release and mode, feed, trusted keys, staged release and last check. Works with mlcd down.
    Status,
    /// Ask the feed (updates.url / MLC_UPDATE_URL / MLC_UPDATE_FEED_DIR) whether a newer release exists.
    Check,
    /// Check, then download and verify the newer release into releases/ (it is not activated).
    Download,
    /// Switch to the staged release through sub-zero: drain agents, restart mlcd, health check, probation.
    Apply {
        /// Wait until no agent is busy before switching.
        #[arg(long)]
        when_idle: bool,
        /// How long sub-zero lets busy agents finish before it restarts mlcd (0-30; default: updates.drain_minutes, 10).
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(0..=30))]
        drain_minutes: Option<u32>,
    },
    /// Go back to the previous release.
    Rollback,
    /// Import a build directory on this machine (mlcd, mlc, malachite, malachite-ui, subzero) as an unsigned local release.
    InstallLocal {
        /// A directory with the five binaries, e.g. target/release.
        bin_dir: PathBuf,
    },
    /// Verify a release directory (release.json + .sig, every artifact) against the trusted keys.
    Verify {
        /// A release directory: releases/<id>, or a feed directory holding release.json and files/<version>/.
        release_dir: PathBuf,
        /// Also run `gpg --verify release.json.asc` and require its key to be one of the fingerprints in this file.
        #[arg(long, value_name = "FINGERPRINT_FILE")]
        gpg: Option<PathBuf>,
    },
    /// The trusted release keys in effect: key ids, fingerprints, serial.
    Keys,
}

/// How long a command may run before it is given up (`--for` replaces it). The default 30 s is too short to
/// download a release or wait for a probation.
pub fn kind(cmd: &UpdateCmd) -> Kind {
    let min = |m: u64| Kind::OneShot(Duration::from_secs(m * 60));
    match cmd {
        UpdateCmd::Status | UpdateCmd::Keys => Kind::OneShot(lifetime::one_shot_deadline()),
        UpdateCmd::Check => min(2),
        UpdateCmd::Download => min(60),
        UpdateCmd::InstallLocal { .. } | UpdateCmd::Verify { .. } => min(5),
        UpdateCmd::Rollback => min(10),
        // Drain (up to 30 min) + health check + probation; or an unbounded wait for idle agents, which
        // `--for` can lengthen up to 24 h.
        UpdateCmd::Apply {
            when_idle: true, ..
        } => min(120),
        UpdateCmd::Apply { .. } => min(50),
    }
}

pub async fn cmd_update(ctx: &Ctx, cmd: UpdateCmd) -> Result<i32> {
    match cmd {
        UpdateCmd::Status => cmd_status(ctx).await,
        UpdateCmd::Check => cmd_check(ctx).await,
        UpdateCmd::Download => cmd_download(ctx).await,
        UpdateCmd::Apply {
            when_idle,
            drain_minutes,
        } => cmd_apply(ctx, when_idle, drain_minutes).await,
        UpdateCmd::Rollback => cmd_rollback(ctx).await,
        UpdateCmd::InstallLocal { bin_dir } => cmd_install_local(ctx, &bin_dir).await,
        UpdateCmd::Verify { release_dir, gpg } => {
            cmd_verify(ctx, &release_dir, gpg.as_deref()).await
        }
        UpdateCmd::Keys => cmd_keys(ctx),
    }
}

// ───────────────────────────────────── small helpers ─────────────────────────────────────

fn home() -> PathBuf {
    paths::data_dir()
}

/// Text from the outside world (release notes, tool output) for a terminal: control characters other than
/// newline and tab are dropped, so a feed cannot move the cursor or retitle the window.
fn plain(s: &str) -> String {
    s.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
}

/// `s` cut to `max` characters, on one line.
fn short(s: &str, max: usize) -> String {
    let one: String = plain(s).split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        one
    } else {
        format!("{}…", one.chars().take(max).collect::<String>())
    }
}

fn hint_for(e: &ReleaseError) -> Option<&'static str> {
    match e {
        ReleaseError::BadKeys(_) | ReleaseError::BadSignature(_) => Some(
            "If the feed publishes a key rotation (keys.json), the failure may be in that statement: compare `mlc update keys` with the fingerprint the maintainer published.",
        ),
        ReleaseError::Locked => Some("Wait for it to finish, then run this again."),
        _ => None,
    }
}

/// A release error as a command error, with the next step when there is one.
fn explain(e: ReleaseError) -> anyhow::Error {
    match hint_for(&e) {
        Some(h) => anyhow!("{e}\n  {h}"),
        None => anyhow!("{e}"),
    }
}

fn summary_of(info: &ReleaseInfo) -> ReleaseSummary {
    ReleaseSummary {
        id: info.id.clone(),
        version: info.version.clone(),
        commit: info.commit.clone(),
        channel: info.channel.clone(),
        api: info.api,
        store_schema: info.store_schema,
        signed: info.signed,
        signed_by: info.signed_by.clone(),
        ..ReleaseSummary::default()
    }
}

/// `signed by <keyid>` / `local build, not signed`.
fn signature_text(signed: bool, signed_by: &[String]) -> String {
    match (signed, signed_by.is_empty()) {
        (true, false) => format!("signed by {}", signed_by.join(", ")),
        (true, true) => "signed".into(),
        (false, _) => "local build, not signed".into(),
    }
}

/// The identity the updater compares the feed with: this binary, with the version and commit of the active
/// release when one is installed (the running `mlc` may be a dev build next to an installed release).
fn installed_build(home: &Path) -> mlc_protocol::BuildInfo {
    let mut b = version::this_build();
    let releases = Releases::new(home);
    if let Some(id) = releases.current()
        && let Ok(info) = releases.get(&id)
    {
        b.version = info.version;
        b.commit = info.commit;
    }
    b
}

/// The staged release: the one `state.json` names if it is still installed and waiting, else the newest
/// installed release that was never activated (what `install-local` just imported).
///
/// The fallback never picks a release that is older than the active one: a release that was staged earlier and
/// then overtaken (0.2.5 waits, 0.3.0 is applied) stays `Staged` on disk, and applying it would be a downgrade the
/// updater itself refuses. A release named by `state.json` (or just imported by `install-local`) is taken as asked.
fn staged_release<'a>(list: &'a [ReleaseInfo], named: Option<&str>) -> Option<&'a ReleaseInfo> {
    let waiting = |r: &&ReleaseInfo| r.status == ReleaseStatus::Staged && !r.active;
    let active = list.iter().find(|r| r.active);
    // Equal versions stay eligible: rebuilt local development builds all share the crate's version.
    let not_older = |r: &&ReleaseInfo| {
        active.is_none_or(|a| manifest::compare_versions(&r.version, &a.version) != Some(std::cmp::Ordering::Less))
    };
    named
        .and_then(|n| list.iter().filter(waiting).find(|r| r.id == n))
        .or_else(|| list.iter().filter(waiting).find(not_older))
}

/// Record the staged release for mlcd and the GUI. A failure only costs them the notice.
fn record_staged(home: &Path, id: &str) {
    let saved = UpdateState::load(home).and_then(|mut s| {
        s.staged = Some(id.to_owned());
        s.save(home)
    });
    if let Err(e) = saved {
        eprintln!(
            "{} the release is staged, but updates/state.json could not record it: {e}",
            yellow("warning:")
        );
    }
}

fn poll_interval() -> Duration {
    std::env::var_os("MLC_HOME")
        .filter(|h| !h.is_empty())
        .and_then(|_| std::env::var(ENV_POLL_MS).ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map_or(Duration::from_secs(5), Duration::from_millis)
}

// ───────────────────────────────────── mlcd, asked politely ─────────────────────────────────────

/// A connection to a running mlcd (never started for this), with its answer to a few settings.
struct Daemon {
    client: Client,
}

impl Daemon {
    async fn connect(ctx: &Ctx) -> Option<Daemon> {
        let attempt = Client::connect_as(&ctx.socket, CLIENT_NAME, Some(version::this_build()));
        let client = tokio::time::timeout(MLCD_TIMEOUT, attempt)
            .await
            .ok()?
            .ok()?;
        Some(Daemon { client })
    }

    /// A setting as text, `None` when unset, not text, or mlcd does not answer.
    async fn setting(&self, key: &str) -> Option<Value> {
        let call = self.client.call(Request::GetSetting { key: key.into() });
        match tokio::time::timeout(MLCD_TIMEOUT, call).await {
            Ok(Ok(Response::Setting(v))) => v.filter(|v| !v.is_null()),
            _ => None,
        }
    }

    async fn text_setting(&self, key: &str) -> Option<String> {
        match self.setting(key).await? {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            _ => None,
        }
    }

    /// mlcd's own update status, when it is new enough to have one.
    async fn update_status(&self) -> Option<UpdateStatus> {
        if !self
            .client
            .daemon_build()?
            .provides(mlc_protocol::build::caps::UPDATES_V1)
        {
            return None;
        }
        match tokio::time::timeout(MLCD_TIMEOUT, self.client.call(Request::UpdateStatus)).await {
            Ok(Ok(Response::Update(s))) => Some(s),
            _ => None,
        }
    }

    /// Names of the agents that are working right now.
    async fn busy_agents(&self) -> Result<Vec<String>> {
        let rows = self
            .client
            .agent_status(None)
            .await
            .context("asking mlcd which agents are busy")?;
        Ok(rows
            .into_iter()
            .filter(|r| r.lifecycle == Lifecycle::Busy)
            .map(|r| r.agent.spec.name)
            .collect())
    }
}

// ───────────────────────────────────── the feed ─────────────────────────────────────

/// Where a check looks and which channel.
struct Source {
    feed: Box<dyn Feed>,
    /// For people: a path or a URL.
    label: String,
    channel: String,
}

/// The feed and channel this run uses (see the module docs for the order).
async fn open_source(ctx: &Ctx) -> Result<Source> {
    let env = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let dir = env(ENV_FEED_DIR);
    let url_env = env(ENV_FEED_URL);
    let channel_env = env(ENV_CHANNEL);
    // mlcd is only asked for what the environment did not say.
    let need_daemon = (dir.is_none() && url_env.is_none()) || channel_env.is_none();
    let daemon = if need_daemon {
        Daemon::connect(ctx).await
    } else {
        None
    };
    let (daemon_url, daemon_channel) = match &daemon {
        Some(d) => (
            d.text_setting("updates.url").await,
            d.text_setting("updates.channel").await,
        ),
        None => (None, None),
    };
    let channel = channel_env
        .or(daemon_channel)
        .unwrap_or_else(|| "stable".into());
    let (feed, label): (Box<dyn Feed>, String) = if let Some(dir) = dir {
        (Box::new(FileFeed::new(&dir)), dir)
    } else if let Some(url) = url_env.or(daemon_url) {
        // mlcd accepts `file:///dir` (a local mirror) in `updates.url`; the same setting must work here.
        if let Some(rest) = url.strip_prefix("file://") {
            let path = file_url_path(rest).map_err(|why| anyhow!("the update feed URL {url} cannot be used: {why}"))?;
            (Box::new(FileFeed::new(&path)), url)
        } else {
            (Box::new(HttpFeed::new(&url).map_err(explain)?), url)
        }
    } else {
        let why = if daemon.is_none() {
            " (mlcd is not running, so `updates.url` could not be read)"
        } else {
            ""
        };
        bail!(
            "no update feed is configured: run `mlc setting updates.url <https url>`, or set {ENV_FEED_URL} / {ENV_FEED_DIR} for one run{why}"
        );
    };
    Ok(Source {
        feed,
        label,
        channel,
    })
}

/// What a check found, with the updater that found it (it stages the release too) and where it looked.
struct Checked {
    updater: Updater,
    label: String,
    channel: String,
    outcome: CheckOutcome,
}

async fn run_check(ctx: &Ctx) -> Result<Checked> {
    let Source {
        feed,
        label,
        channel,
    } = open_source(ctx).await?;
    let home = home();
    let updater = Updater::new(&home, feed, installed_build(&home), &channel);
    let outcome = updater.check().await.map_err(explain)?;
    Ok(Checked {
        updater,
        label,
        channel,
        outcome,
    })
}

// ───────────────────────────────────── check / download ─────────────────────────────────────

fn print_notes(notes: &str) {
    let notes = plain(notes);
    let lines: Vec<&str> = notes.lines().collect();
    if lines.iter().all(|l| l.trim().is_empty()) {
        return;
    }
    outln("  notes:");
    for l in lines.iter().take(NOTES_LINES) {
        outln(&format!("    {l}"));
    }
    if lines.len() > NOTES_LINES {
        outln(&dim(&format!(
            "    … {} more lines (`mlc update check --json` has them all)",
            lines.len() - NOTES_LINES
        )));
    }
}

fn print_available(s: &ReleaseSummary) {
    outln(&format!(
        "{} {} ({}, published {}, download {})",
        green("update available:"),
        bold(&s.id),
        signature_text(s.signed, &s.signed_by),
        ago(s.published_ms, now_ms()),
        bytes(s.download_bytes),
    ));
    if !s.changes.is_empty() {
        outln(&format!("  restarts: {}", s.changes.join(", ")));
    }
    print_notes(&s.notes);
}

async fn cmd_check(ctx: &Ctx) -> Result<i32> {
    let Checked {
        updater,
        label,
        channel,
        outcome,
    } = run_check(ctx).await?;
    match outcome {
        CheckOutcome::UpToDate { feed_version } => {
            if ctx.json {
                out_json(&json!({
                    "outcome": "up_to_date",
                    "installed": updater.installed.version,
                    "feed_version": feed_version,
                    "channel": channel,
                    "feed": label,
                }));
            } else {
                outln(&format!(
                    "up to date: installed {}, the {} feed offers {}",
                    updater.installed.version,
                    channel,
                    plain(&feed_version)
                ));
            }
        }
        CheckOutcome::Available(found) => {
            if ctx.json {
                out_json(&json!({
                    "outcome": "available",
                    "installed": updater.installed.version,
                    "channel": channel,
                    "feed": label,
                    "release": found.summary,
                }));
            } else {
                print_available(&found.summary);
                outln(&dim("download it with `mlc update download`"));
            }
        }
    }
    Ok(0)
}

async fn cmd_download(ctx: &Ctx) -> Result<i32> {
    let Checked {
        updater,
        label,
        outcome,
        ..
    } = run_check(ctx).await?;
    let found: Box<Available> = match outcome {
        CheckOutcome::UpToDate { feed_version } => {
            if ctx.json {
                out_json(
                    &json!({ "outcome": "up_to_date", "installed": updater.installed.version, "feed_version": feed_version }),
                );
            } else {
                outln(&format!(
                    "nothing to download: installed {} is the newest ({})",
                    updater.installed.version,
                    plain(&feed_version)
                ));
            }
            return Ok(0);
        }
        CheckOutcome::Available(found) => found,
    };
    if !ctx.json {
        print_available(&found.summary);
    }
    // One line per artifact when it is complete: the callback also fires at the start and every 256 KiB.
    let shown: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let json_mode = ctx.json;
    let progress = move |name: &str, done: u64, total: u64| {
        if json_mode || done < total {
            return;
        }
        let first = shown
            .lock()
            .map(|mut s| s.insert(name.to_owned()))
            .unwrap_or(true);
        if first {
            eprintln!(
                "  {} {}",
                dim(&format!("{:>10}", bytes(total))),
                plain(name)
            );
        }
    };
    let info = updater.stage(&found, &progress).await.map_err(explain)?;
    record_staged(&home(), &info.id);
    if ctx.json {
        out_json(
            &json!({ "outcome": "staged", "release": info, "summary": found.summary, "feed": label }),
        );
    } else {
        outln(&format!(
            "{} {} ({}); activate it with `mlc update apply`",
            green("staged"),
            bold(&info.id),
            signature_text(info.signed, &info.signed_by)
        ));
    }
    Ok(0)
}

// ───────────────────────────────────── status ─────────────────────────────────────

/// What the files on disk say, as an [`UpdateStatus`], plus what could not be read.
struct Local {
    status: UpdateStatus,
    releases: Vec<ReleaseInfo>,
    keys: Option<TrustedKeys>,
    highest_seen: BTreeMap<String, String>,
    problems: Vec<String>,
}

fn read_local(home: &Path) -> Local {
    let mut problems = Vec::new();
    let releases_dir = Releases::new(home);
    let releases = releases_dir.list().unwrap_or_else(|e| {
        problems.push(format!("the releases directory cannot be read: {e}"));
        Vec::new()
    });
    let state = UpdateState::load(home).unwrap_or_else(|e| {
        problems.push(e.to_string());
        UpdateState::default()
    });
    let keys = match effective_keys(home, &state) {
        Ok(k) => Some(k),
        Err(e) => {
            problems.push(e.to_string());
            None
        }
    };
    let now = now_ms();
    let installed = releases.iter().find(|r| r.active);
    let staged = staged_release(&releases, state.staged.as_deref());
    let status = UpdateStatus {
        installed: installed.map(summary_of),
        installed_mode: installed.is_some(),
        trusted_keys: keys.as_ref().map_or(0, |k| {
            u32::try_from(k.usable(now).len()).unwrap_or(u32::MAX)
        }),
        staged: staged.map(summary_of),
        last_check_ms: state.last_check_ms,
        last_error: state.last_error.clone(),
        ..UpdateStatus::default()
    };
    Local {
        status,
        releases,
        keys,
        highest_seen: state.highest_seen.clone(),
        problems,
    }
}

fn feed_from_env() -> bool {
    [ENV_FEED_DIR, ENV_FEED_URL]
        .iter()
        .any(|v| std::env::var(v).is_ok_and(|s| !s.trim().is_empty()))
}

async fn cmd_status(ctx: &Ctx) -> Result<i32> {
    let home = home();
    let local = read_local(&home);
    let mut status = local.status.clone();
    let daemon = Daemon::connect(ctx).await;
    let mut from_mlcd = false;
    let mut mlcd_build = None;
    if let Some(d) = &daemon {
        mlcd_build = d.client.daemon_build();
        status.feed_configured = d.text_setting("updates.url").await.is_some();
        if let Some(theirs) = d.update_status().await {
            // What only mlcd knows: its phase, what it found, when it looks next, how the last activation ended.
            from_mlcd = true;
            status.feed_configured = theirs.feed_configured;
            status.phase = theirs.phase;
            status.available = theirs.available;
            status.next_check_ms = theirs.next_check_ms;
            status.last_outcome = theirs.last_outcome;
            status.settings = theirs.settings;
            status.last_check_ms = status.last_check_ms.max(theirs.last_check_ms);
            status.last_error = status.last_error.or(theirs.last_error);
        }
    }
    status.feed_configured |= feed_from_env();

    if ctx.json {
        let mut v = serde_json::to_value(&status)?;
        if let Value::Object(o) = &mut v {
            o.insert(
                "mode".into(),
                json!(if status.installed_mode {
                    "installed"
                } else {
                    "dev"
                }),
            );
            o.insert("build".into(), json!(version::this_build()));
            o.insert(
                "source".into(),
                json!(if from_mlcd { "files+mlcd" } else { "files" }),
            );
            o.insert("mlcd_running".into(), json!(daemon.is_some()));
            o.insert("mlcd_build".into(), json!(mlcd_build));
            o.insert(
                "keys_serial".into(),
                json!(local.keys.as_ref().map(|k| k.serial)),
            );
            o.insert("highest_seen".into(), json!(local.highest_seen));
            o.insert("releases".into(), json!(local.releases));
            o.insert("problems".into(), json!(local.problems));
        }
        out_json(&v);
        return Ok(0);
    }

    let now = now_ms();
    match status
        .installed
        .as_ref()
        .and_then(|s| local.releases.iter().find(|r| r.id == s.id))
    {
        Some(r) => outln(&format!(
            "mode:         {} {} ({}, {})",
            bold("installed"),
            r.id,
            signature_text(r.signed, &r.signed_by),
            status_word(r.status)
        )),
        None => outln(&format!(
            "mode:         {} (no releases/current: the binaries run from where they were built; `mlc update install-local <dir>` imports a build)",
            bold("dev")
        )),
    }
    outln(&format!(
        "this mlc:     {}",
        version::version_line(&version::this_build())
    ));
    outln(&format!(
        "feed:         {}",
        feed_text(&status, daemon.is_some())
    ));
    match &local.keys {
        Some(k) => outln(&format!(
            "trusted keys: {} (serial {})",
            status.trusted_keys, k.serial
        )),
        None => outln("trusted keys: unknown (see the problem below)"),
    }
    match &status.staged {
        Some(s) => outln(&format!(
            "staged:       {} ({}); activate with `mlc update apply`",
            bold(&s.id),
            signature_text(s.signed, &s.signed_by)
        )),
        None => outln("staged:       nothing"),
    }
    if let Some(a) = &status.available {
        outln(&format!(
            "available:    {} ({}, download {})",
            bold(&a.id),
            signature_text(a.signed, &a.signed_by),
            bytes(a.download_bytes)
        ));
    }
    outln(&format!(
        "last check:   {}",
        status
            .last_check_ms
            .map_or_else(|| "never".into(), |ms| ago(ms, now))
    ));
    if let Some(e) = &status.last_error {
        outln(&format!("last error:   {}", red(&short(e, 300))));
    }
    if from_mlcd {
        outln(&format!("mlcd phase:   {}", phase_text(&status.phase)));
        if let Some(o) = &status.last_outcome {
            outln(&format!("last outcome: {}", outcome_text(o)));
        }
    } else if daemon.is_some() {
        outln(&dim(
            "mlcd is too old to report update progress (restart it: `mlc daemon --restart`)",
        ));
    } else {
        outln(&dim(
            "mlcd is not running: showing what the files on disk say",
        ));
    }
    if let Some(w) = version::compat_warning(mlcd_build.as_ref()).filter(|_| daemon.is_some()) {
        outln(&format!("{} {w}", yellow("warning:")));
    }
    for p in &local.problems {
        outln(&format!("{} {}", red("problem:"), short(p, 400)));
    }
    Ok(0)
}

fn status_word(s: ReleaseStatus) -> &'static str {
    match s {
        ReleaseStatus::Staged => "staged",
        ReleaseStatus::Active => "active, in probation",
        ReleaseStatus::Good => "good",
        ReleaseStatus::Bad => "bad",
    }
}

fn feed_text(status: &UpdateStatus, mlcd_up: bool) -> String {
    if !status.feed_configured {
        return if mlcd_up {
            "not configured (updates are off; set updates.url)".into()
        } else {
            format!(
                "unknown: mlcd is not running and neither {ENV_FEED_URL} nor {ENV_FEED_DIR} is set"
            )
        };
    }
    match &status.settings {
        Some(s) => format!(
            "{} (channel {})",
            s.url.as_deref().unwrap_or("set by the environment"),
            s.channel
        ),
        None => "configured".into(),
    }
}

fn phase_text(p: &UpdatePhase) -> String {
    match p {
        UpdatePhase::Idle => "idle".into(),
        UpdatePhase::Checking => "checking".into(),
        UpdatePhase::Downloading { done, total } => {
            format!("downloading {} of {}", bytes(*done), bytes(*total))
        }
        UpdatePhase::Staged => "a release is staged".into(),
        UpdatePhase::Applying => "applying".into(),
        UpdatePhase::Failed { message } => red(&format!("failed: {}", short(message, 200))),
    }
}

fn outcome_text(o: &mlc_protocol::UpdateOutcome) -> String {
    match o {
        mlc_protocol::UpdateOutcome::Applied { id, at_ms } => {
            format!("applied {id} {}", ago(*at_ms, now_ms()))
        }
        mlc_protocol::UpdateOutcome::RolledBack {
            from,
            to,
            reason,
            at_ms,
        } => {
            format!(
                "rolled back {from} to {to} {}: {}",
                ago(*at_ms, now_ms()),
                short(reason, 200)
            )
        }
    }
}

// ───────────────────────────────────── keys ─────────────────────────────────────

/// 64 hex characters in groups of eight, for reading aloud.
fn spaced(fingerprint: &str) -> String {
    fingerprint
        .as_bytes()
        .chunks(8)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn key_json(k: &TrustedKey, now: u64) -> Value {
    let fingerprint = k.public_bytes().map(|p| sha256_hex(&p));
    json!({
        "keyid": k.keyid,
        "alg": k.alg,
        "fingerprint": fingerprint,
        "well_formed": fingerprint.is_some(),
        "valid_now": k.valid_at(now),
        "not_before_ms": k.not_before_ms,
        "not_after_ms": k.not_after_ms,
        "comment": k.comment,
    })
}

fn cmd_keys(ctx: &Ctx) -> Result<i32> {
    let home = home();
    let state = UpdateState::load(&home).map_err(explain)?;
    let keys = effective_keys(&home, &state).map_err(explain)?;
    let now = now_ms();
    let rotated = keys.serial > TrustedKeys::embedded().serial;
    if ctx.json {
        out_json(&json!({
            "serial": keys.serial,
            "threshold": keys.threshold,
            "source": if rotated { "rotated" } else { "embedded" },
            "stored_keys": stored_keys_path(&home),
            "accepted_serial": state.keys_serial,
            "keys": keys.keys.iter().map(|k| key_json(k, now)).collect::<Vec<_>>(),
        }));
        return Ok(0);
    }
    if keys.keys.is_empty() {
        outln(&format!(
            "no release key is trusted (serial {}): remote updates stay off until the maintainer's public key is shipped",
            keys.serial
        ));
        return Ok(0);
    }
    outln(&format!(
        "{} trusted release key(s), serial {}, {} of them must sign ({})",
        keys.keys.len(),
        keys.serial,
        keys.threshold.max(1),
        if rotated {
            format!("rotated set stored in {}", tilde(&stored_keys_path(&home)))
        } else {
            "embedded in this binary".into()
        }
    ));
    for k in &keys.keys {
        let window = match (k.valid_at(now), k.not_after_ms) {
            (true, _) => green("valid"),
            (false, Some(end)) if now >= end => red("expired"),
            _ => red("not valid yet"),
        };
        outln(&format!(
            "  {}  {}  {}",
            bold(&plain(&k.keyid)),
            k.alg,
            window
        ));
        match k.public_bytes() {
            Some(p) => outln(&format!("    fingerprint {}", spaced(&sha256_hex(&p)))),
            None => outln(&format!(
                "    {}",
                red("malformed key entry (ignored when verifying)")
            )),
        }
        if !k.comment.is_empty() {
            outln(&format!("    {}", dim(&short(&k.comment, 200))));
        }
    }
    outln(&dim(
        "compare a fingerprint with the one the maintainer published out of band",
    ));
    Ok(0)
}

// ───────────────────────────────────── install-local ─────────────────────────────────────

async fn cmd_install_local(ctx: &Ctx, dir: &Path) -> Result<i32> {
    let shown = dir.display().to_string();
    if shown.contains("://") {
        bail!(
            "install-local takes a directory on this machine, never a URL ({shown}); a release from the network goes through `mlc update download`"
        );
    }
    let meta = std::fs::metadata(dir).with_context(|| format!("{shown}: no such directory"))?;
    if !meta.is_dir() {
        bail!(
            "{shown} is not a directory: install-local needs the directory that holds mlcd, mlc, malachite, malachite-ui and subzero (e.g. target/release)"
        );
    }
    let home = home();
    let dir = dir.to_path_buf();
    let info = tokio::task::spawn_blocking(move || {
        let releases = Releases::new(&home);
        // Held until the import is committed: an activation or a download must not interleave with it.
        let _lock = releases.lock()?;
        releases.import_local(&dir)
    })
    .await
    .context("the import was interrupted")?
    .map_err(explain)?;
    if ctx.json {
        out_json(&info);
    } else {
        outln(&format!(
            "{} {} as a local release ({}); activate it with `mlc update apply`",
            green("imported"),
            bold(&info.id),
            signature_text(info.signed, &info.signed_by)
        ));
    }
    Ok(0)
}

// ───────────────────────────────────── apply / rollback ─────────────────────────────────────

async fn sz_call_for(sz: &SzClient, request: SzRequest, limit: Duration) -> Result<SzResponse> {
    match tokio::time::timeout(limit, sz.call(request)).await {
        Ok(r) => Ok(r?),
        Err(_) => bail!("sub-zero did not answer within {}", lifetime::human(limit)),
    }
}

async fn wait_until_idle(ctx: &Ctx) -> Result<()> {
    let Some(daemon) = Daemon::connect(ctx).await else {
        eprintln!("{}", dim("mlcd is not running, so no agent is busy"));
        return Ok(());
    };
    let mut last: Option<Vec<String>> = None;
    loop {
        let busy = daemon.busy_agents().await?;
        if busy.is_empty() {
            return Ok(());
        }
        if last.as_ref() != Some(&busy) {
            if !ctx.json {
                eprintln!(
                    "{}",
                    dim(&format!(
                        "waiting for {}: {}",
                        mlc_protocol::plural(busy.len(), "busy agent"),
                        busy.join(", ")
                    ))
                );
            }
            last = Some(busy);
        }
        tokio::time::sleep(poll_interval()).await;
    }
}

fn refusal_hint(e: &anyhow::Error) -> Option<&'static str> {
    let rpc = e.downcast_ref::<mlc_client::ClientError>()?;
    match rpc {
        mlc_client::ClientError::Rpc(r) if r.code == ErrorCode::NotFound => {
            Some("`mlc update status` lists what is installed")
        }
        _ => None,
    }
}

async fn cmd_apply(ctx: &Ctx, when_idle: bool, drain_minutes: Option<u32>) -> Result<i32> {
    let home = home();
    let list = Releases::new(&home).list().map_err(explain)?;
    let state = UpdateState::load(&home).map_err(explain)?;
    let Some(target) = staged_release(&list, state.staged.as_deref()).cloned() else {
        bail!(
            "no release is staged: run `mlc update check` and `mlc update download`, or `mlc update install-local <dir>`"
        );
    };
    let sz = match subzero::require().await {
        Ok(sz) => sz,
        Err(code) => return Ok(code),
    };
    if when_idle {
        wait_until_idle(ctx).await?;
    }
    let drain = match drain_minutes {
        Some(n) => n,
        None => match Daemon::connect(ctx).await {
            Some(d) => d
                .setting("updates.drain_minutes")
                .await
                .and_then(|v| v.as_u64())
                .map_or(DEFAULT_DRAIN_MINUTES, |n| {
                    u32::try_from(n)
                        .unwrap_or(MAX_DRAIN_MINUTES)
                        .min(MAX_DRAIN_MINUTES)
                }),
            None => DEFAULT_DRAIN_MINUTES,
        },
    };
    if !ctx.json {
        eprintln!(
            "{}",
            dim(&format!(
                "activating {} ({}); busy agents get up to {drain} min to finish",
                target.id,
                signature_text(target.signed, &target.signed_by)
            ))
        );
    }
    // Subscribed before the request, so the outcome cannot slip past between the answer and the wait.
    sz.call(SzRequest::Subscribe)
        .await
        .context("subscribing to sub-zero events")?;
    let mut events = sz.events();
    let drain_ms = u64::from(drain) * 60_000;
    let limit = Duration::from_millis(drain_ms) + ACTIVATE_HEADROOM;
    let switched = match sz_call_for(
        &sz,
        SzRequest::ActivateRelease {
            id: target.id.clone(),
            drain_ms,
        },
        limit,
    )
    .await
    {
        Ok(SzResponse::Release(info)) => info,
        Ok(other) => bail!("unexpected sub-zero answer to activate_release: {other:?}"),
        Err(e) => {
            return Err(match refusal_hint(&e) {
                Some(h) => e.context(h),
                None => e,
            });
        }
    };
    if !ctx.json {
        eprintln!(
            "{}",
            dim(&format!(
                "switched to {}; waiting for mlcd's health check and the probation",
                switched.id
            ))
        );
    }
    let verdict = await_verdict(&mut events, &target.id, ctx.json).await?;
    match verdict {
        Verdict::Good(info) => {
            let differs = info.subzero_differs;
            if ctx.json {
                out_json(&json!({ "result": "applied", "release": info }));
            } else {
                outln(&format!(
                    "{} {}: mlcd and the app run it (health check and probation passed)",
                    green("applied"),
                    bold(&info.id)
                ));
                if differs {
                    outln(&yellow(
                        "sub-zero itself is not replaced in place: run `mlc subzero install` to point the LaunchAgent at this release's subzero",
                    ));
                }
            }
            Ok(0)
        }
        Verdict::RolledBack { to, reason } => {
            if ctx.json {
                out_json(
                    &json!({ "result": "rolled_back", "release": target.id, "to": to, "reason": reason }),
                );
            } else {
                eprintln!(
                    "{} {} did not stay: rolled back to {to}: {}",
                    red("error:"),
                    target.id,
                    plain(&reason)
                );
            }
            Ok(1)
        }
    }
}

enum Verdict {
    Good(ReleaseInfo),
    RolledBack { to: String, reason: String },
}

/// Follow sub-zero's events until release `id` is `Good` or is rolled back.
async fn await_verdict(
    events: &mut tokio::sync::broadcast::Receiver<SzEvent>,
    id: &str,
    quiet: bool,
) -> Result<Verdict> {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match events.recv().await {
            Ok(SzEvent::ReleaseChanged(info)) if info.id == id => match info.status {
                ReleaseStatus::Good => return Ok(Verdict::Good(info)),
                // The reason follows in `ReleaseRolledBack`, which sub-zero sends right after marking the release.
                ReleaseStatus::Bad => return Ok(rolled_back_reason(events, id).await),
                ReleaseStatus::Active | ReleaseStatus::Staged => {}
            },
            Ok(SzEvent::ReleaseRolledBack { from, to, reason }) if from == id => {
                return Ok(Verdict::RolledBack { to, reason });
            }
            Ok(SzEvent::UiFellBack { from, to, reason }) if !quiet => {
                eprintln!(
                    "{}",
                    dim(&format!(
                        "the custom UI {from} no longer fits; the default UI {to} took over ({})",
                        short(&reason, 200)
                    ))
                );
            }
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => {
                bail!(
                    "sub-zero went away before release {id} finished its probation; `mlc update status` shows where it stands"
                )
            }
        }
    }
}

/// A release was marked bad: wait a moment for the event that says why.
async fn rolled_back_reason(
    events: &mut tokio::sync::broadcast::Receiver<SzEvent>,
    id: &str,
) -> Verdict {
    let wait = async {
        while let Ok(ev) = events.recv().await {
            if let SzEvent::ReleaseRolledBack { from, to, reason } = ev
                && from == id
            {
                return Some(Verdict::RolledBack { to, reason });
            }
        }
        None
    };
    tokio::time::timeout(Duration::from_secs(3), wait)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| Verdict::RolledBack {
            to: "the previous release".into(),
            reason: "the release was marked bad".into(),
        })
}

async fn cmd_rollback(ctx: &Ctx) -> Result<i32> {
    let sz = match subzero::require().await {
        Ok(sz) => sz,
        Err(code) => return Ok(code),
    };
    let info =
        match sz_call_for(&sz, SzRequest::RollbackRelease, Duration::from_secs(9 * 60)).await? {
            SzResponse::Release(info) => info,
            other => bail!("unexpected sub-zero answer to rollback_release: {other:?}"),
        };
    if ctx.json {
        out_json(&json!({ "result": "rolled_back", "release": info }));
    } else {
        outln(&format!(
            "{} to {} ({})",
            green("rolled back"),
            bold(&info.id),
            signature_text(info.signed, &info.signed_by)
        ));
    }
    Ok(0)
}

// ───────────────────────────────────── verify ─────────────────────────────────────

/// Read a regular file of at most `max` bytes.
fn read_small(path: &Path, max: u64) -> Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        // `O_NONBLOCK`, so a FIFO in place of a file cannot hang the command on `open`.
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    if !file
        .metadata()
        .with_context(|| format!("cannot inspect {}", path.display()))?
        .is_file()
    {
        bail!("{} is not a regular file", path.display());
    }
    let mut buf = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut buf)
        .with_context(|| format!("cannot read {}", path.display()))?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max {
        bail!("{} is larger than {max} bytes", path.display());
    }
    Ok(buf)
}

/// `channel` and `platform` a manifest claims, to choose what the verifier is told to expect; the verifier
/// compares them with the signed document afterwards.
fn claimed_target(bytes: &[u8]) -> (String, String) {
    let v: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    let get = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    (get("channel"), get("platform"))
}

#[derive(Debug)]
struct ToolOut {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Run an external tool: own process group, tagged and reported for sub-zero, killed (whole group) after
/// [`TOOL_TIMEOUT`].
async fn run_tool(bin: &Path, args: &[&OsStr]) -> Result<ToolOut> {
    let name = bin
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("tool")
        .to_owned();
    let deadline =
        now_ms().saturating_add(u64::try_from(TOOL_TIMEOUT.as_millis()).unwrap_or(30_000));
    let signature = format!("mlc update: {name}");
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    for (k, v) in tag_env_here(
        &ProcOwner::Cli,
        LifetimeKind::Bounded,
        Some(deadline),
        Some(&signature),
    ) {
        cmd.env(k, v);
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("cannot run {}", bin.display()))?;
    let pid = child.id();
    if let Some(pid) = pid {
        report_spawn(Spawned {
            pid,
            owner: ProcOwner::Cli,
            lifetime: LifetimeKind::Bounded,
            deadline_ms: Some(deadline),
            signature: Some(signature),
        });
    }
    match tokio::time::timeout(TOOL_TIMEOUT, child.wait_with_output()).await {
        Ok(out) => {
            let out = out.with_context(|| format!("waiting for {name}"))?;
            Ok(ToolOut {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            })
        }
        Err(_) => {
            if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
                // SAFETY: killpg only sends a signal to the group this call started (process_group(0) above).
                unsafe { libc::killpg(pid, libc::SIGKILL) };
            }
            bail!(
                "{name} did not finish within {} and was stopped",
                lifetime::human(TOOL_TIMEOUT)
            )
        }
    }
}

/// `codesign --verify` over the release's binaries: a diagnostic, never authenticity.
async fn codesign_report(manifest: &Manifest, root: &Path) -> Value {
    let Some(bin) = find_in_path("codesign") else {
        return json!({ "state": "skipped", "detail": "codesign is not available on this machine", "warnings": [] });
    };
    let mut warnings = Vec::new();
    let mut checked = 0usize;
    for art in manifest
        .artifacts
        .iter()
        .filter(|a| a.kind == ArtifactKind::Binary)
    {
        let path = root.join(&art.path);
        checked += 1;
        match run_tool(
            &bin,
            &[
                OsStr::new("--verify"),
                OsStr::new("--strict"),
                path.as_os_str(),
            ],
        )
        .await
        {
            Ok(o) if o.code == Some(0) => {}
            Ok(o) => warnings.push(format!(
                "{}: codesign --verify failed: {}",
                plain(&art.name),
                short(&format!("{} {}", o.stderr, o.stdout), 300)
            )),
            Err(e) => warnings.push(format!("{}: {e}", plain(&art.name))),
        }
    }
    json!({ "state": if warnings.is_empty() { "ok" } else { "warning" }, "checked": checked, "warnings": warnings })
}

/// Fingerprints in a file: one per line (spaces and `0x` ignored, `#` comments), 40 or 64 hex characters.
fn parse_fingerprints(text: &str) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let flat: String = line
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .trim_start_matches("0x")
            .to_ascii_uppercase();
        if flat.is_empty() {
            continue;
        }
        if !matches!(flat.len(), 40 | 64) || !flat.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!(
                "{:?} is not a GPG fingerprint (40 or 64 hex characters)",
                short(line, 80)
            );
        }
        out.insert(flat);
    }
    if out.is_empty() {
        bail!("the file holds no fingerprint");
    }
    Ok(out)
}

/// The fingerprints of every `[GNUPG:] VALIDSIG` line (the signing key and its primary key).
fn validsig_fingerprints(status: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in status.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.first() == Some(&"[GNUPG:]") && fields.get(1) == Some(&"VALIDSIG") {
            for idx in [2usize, 11] {
                if let Some(f) = fields.get(idx).filter(|f| {
                    matches!(f.len(), 40 | 64) && f.bytes().all(|b| b.is_ascii_hexdigit())
                }) {
                    out.insert(f.to_ascii_uppercase());
                }
            }
        }
    }
    out
}

/// The second check: `gpg --verify release.json.asc release.json`, with the signer pinned to the fingerprint file.
async fn gpg_report(dir: &Path, fingerprint_file: &Path) -> Value {
    let wanted = match read_small(fingerprint_file, MAX_FINGERPRINT_FILE)
        .and_then(|b| parse_fingerprints(&String::from_utf8_lossy(&b)))
    {
        Ok(w) => w,
        Err(e) => {
            return json!({ "state": "failed", "detail": format!("{}: {e:#}", fingerprint_file.display()) });
        }
    };
    let Some(gpg) = find_in_path("gpg") else {
        return json!({ "state": "skipped", "detail": "gpg is not installed, so the GPG signature was not checked (the Ed25519 check above does not depend on it)" });
    };
    let asc = dir.join("release.json.asc");
    let manifest = dir.join("release.json");
    if !asc.is_file() {
        return json!({ "state": "failed", "detail": format!("{} is missing", asc.display()) });
    }
    let args = [
        OsStr::new("--batch"),
        OsStr::new("--no-tty"),
        OsStr::new("--status-fd=1"),
        OsStr::new("--verify"),
        asc.as_os_str(),
        manifest.as_os_str(),
    ];
    let out = match run_tool(&gpg, &args).await {
        Ok(o) => o,
        Err(e) => return json!({ "state": "failed", "detail": format!("{e:#}") }),
    };
    let signers = validsig_fingerprints(&out.stdout);
    if out.code != Some(0) || signers.is_empty() {
        return json!({ "state": "failed", "detail": format!("gpg does not accept the signature: {}", short(&format!("{} {}", out.stderr, out.stdout), 300)) });
    }
    match signers.iter().find(|s| wanted.contains(*s)) {
        Some(fp) => json!({ "state": "ok", "fingerprint": fp }),
        None => json!({
            "state": "failed",
            "detail": format!("the GPG signature is valid, but its key ({}) is not one of the fingerprints in {}", signers.iter().cloned().collect::<Vec<_>>().join(", "), fingerprint_file.display()),
        }),
    }
}

/// When `dir` is an installed release (`releases/<id>`: a readable `meta.json` that names this very directory),
/// the time it was installed.
fn installed_at(dir: &Path) -> Option<u64> {
    let raw = read_small(&dir.join("meta.json"), 64 << 10).ok()?;
    let meta: mlc_release::layout::ReleaseMeta = serde_json::from_slice(&raw).ok()?;
    let name = dir.canonicalize().ok()?.file_name()?.to_str()?.to_owned();
    (meta.id == name).then_some(meta.installed_ms)
}

async fn cmd_verify(ctx: &Ctx, dir: &Path, gpg: Option<&Path>) -> Result<i32> {
    let home = home();
    let state = UpdateState::load(&home).map_err(explain)?;
    let keys = effective_keys(&home, &state).map_err(explain)?;
    let now = now_ms();
    // An installed release keeps its manifest for audit, and a manifest is only fresh for ~45 days: judged at
    // today's date every installed release would one day "expire" although its signature and files are fine. It
    // is judged at the moment it was installed, which is when freshness mattered, and the output says so.
    let installed_ms = installed_at(dir);
    let at = installed_ms.unwrap_or(now);
    let manifest_path = dir.join("release.json");
    let manifest_raw = read_small(&manifest_path, manifest::MAX_MANIFEST_BYTES as u64)?;
    let sig_raw = read_small(
        &dir.join("release.json.sig"),
        manifest::MAX_SIGNATURE_BYTES as u64,
    )
    .context("release.json.sig is needed to verify a release")?;
    let (channel, platform) = claimed_target(&manifest_raw);
    // The updater's own version: `parse` infers the library's version type, which this crate need not name.
    let updater_version = env!("CARGO_PKG_VERSION")
        .parse()
        .map_err(|e| anyhow!("this build's version is not valid: {e}"))?;
    let ctx_v = VerifyContext::new(at, &platform, &channel, updater_version);

    let manifest = match verify_manifest(&keys, &manifest_raw, &sig_raw, &ctx_v) {
        Ok(m) => m,
        Err(e) => {
            if ctx.json {
                out_json(&json!({ "ok": false, "stage": "manifest", "error": e.to_string() }));
                return Ok(1);
            }
            // Plain error: the hint about key rotation is for feeds, not for a directory.
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("{} does not verify", manifest_path.display()));
        }
    };
    let signers = verify_signature(&keys, &manifest_raw, &sig_raw, at).unwrap_or_default();

    // The files: an installed release keeps them beside release.json; a feed tree keeps them under files/<version>/.
    let feed_layout = dir.join("files").join(&manifest.version);
    let root = if feed_layout.is_dir() {
        feed_layout
    } else {
        dir.to_path_buf()
    };
    let mut problems: Vec<String> = Vec::new();
    for art in &manifest.artifacts {
        // The manifest passed validation: every path is relative, normalised and free of `..`.
        if let Err(e) = verify_artifact_file(&root.join(&art.path), art, &manifest) {
            problems.push(e.to_string());
        }
    }
    let mut warnings: Vec<String> = Vec::new();
    if manifest.platform != manifest::current_platform() {
        warnings.push(format!(
            "the release is for {}, this machine is {}",
            manifest.platform,
            manifest::current_platform()
        ));
    }
    let codesign = if problems.is_empty() {
        codesign_report(&manifest, &root).await
    } else {
        json!({ "state": "skipped", "detail": "the files did not verify", "warnings": [] })
    };
    warnings.extend(
        codesign["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str().map(str::to_owned)),
    );
    let gpg_result = match gpg {
        Some(f) if problems.is_empty() => Some(gpg_report(dir, f).await),
        Some(_) => Some(json!({ "state": "skipped", "detail": "the files did not verify" })),
        None => None,
    };
    let gpg_failed = gpg_result.as_ref().is_some_and(|g| g["state"] == "failed");
    if let Some(g) = &gpg_result
        && g["state"] == "skipped"
        && problems.is_empty()
    {
        warnings.push(g["detail"].as_str().unwrap_or_default().to_owned());
    }
    let ok = problems.is_empty() && !gpg_failed;

    if ctx.json {
        out_json(&json!({
            "ok": ok,
            "version": manifest.version,
            "commit": manifest.commit,
            "channel": manifest.channel,
            "platform": manifest.platform,
            "expires_ms": manifest.expires_ms,
            "verified_at_ms": at,
            "installed_ms": installed_ms,
            "signed_by": signers,
            "keys_serial": keys.serial,
            "artifacts": manifest.artifacts.len(),
            "bytes": manifest.total_size(),
            "files_root": root,
            "problems": problems,
            "warnings": warnings,
            "codesign": codesign,
            "gpg": gpg_result,
        }));
        return Ok(i32::from(!ok));
    }
    let head = format!(
        "release {}+{} ({} / {})",
        manifest.version, manifest.commit, manifest.channel, manifest.platform
    );
    outln(&if ok {
        format!("{} {head}", green("OK:"))
    } else {
        format!("{} {head}", red("FAILED:"))
    });
    outln(&format!(
        "signed by {}",
        if signers.is_empty() {
            "(unknown)".to_owned()
        } else {
            signers.join(", ")
        }
    ));
    if installed_ms.is_some() {
        outln(&format!(
            "installed release: the manifest was judged as of its installation ({}), when it was fresh",
            ago(at, now)
        ));
    } else {
        outln(&format!(
            "expires in {} days",
            manifest.expires_ms.saturating_sub(now) / 86_400_000
        ));
    }
    outln(&format!(
        "{} artifacts, {}, under {}",
        manifest.artifacts.len(),
        bytes(manifest.total_size()),
        tilde(&root)
    ));
    for p in &problems {
        outln(&format!("  {} {}", red("problem:"), short(p, 400)));
    }
    if codesign["state"] == "ok" {
        outln(&format!(
            "codesign: {} binaries verified",
            codesign["checked"]
        ));
    }
    if let Some(g) = &gpg_result {
        match g["state"].as_str() {
            Some("ok") => outln(&format!(
                "gpg: signature valid, key {}",
                g["fingerprint"].as_str().unwrap_or_default()
            )),
            Some("failed") => outln(&format!(
                "  {} gpg: {}",
                red("problem:"),
                g["detail"].as_str().unwrap_or_default()
            )),
            _ => {}
        }
    }
    for w in &warnings {
        outln(&format!("  {} {}", yellow("warning:"), short(w, 400)));
    }
    Ok(i32::from(!ok))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(id: &str, status: ReleaseStatus, active: bool) -> ReleaseInfo {
        ReleaseInfo {
            id: id.into(),
            status,
            active,
            ..ReleaseInfo::default()
        }
    }

    #[test]
    fn staged_prefers_the_named_release_then_the_newest_waiting_one() {
        let list = vec![
            rel("0.3.0+b", ReleaseStatus::Staged, false),
            rel("0.2.0+a", ReleaseStatus::Staged, false),
            rel("0.1.0+z", ReleaseStatus::Good, true),
        ];
        assert_eq!(
            staged_release(&list, Some("0.2.0+a")).map(|r| r.id.as_str()),
            Some("0.2.0+a")
        );
        assert_eq!(
            staged_release(&list, None).map(|r| r.id.as_str()),
            Some("0.3.0+b")
        );
        // A name that is gone, or that is not waiting any more, falls back.
        assert_eq!(
            staged_release(&list, Some("9.9.9+q")).map(|r| r.id.as_str()),
            Some("0.3.0+b")
        );
        assert_eq!(
            staged_release(&list, Some("0.1.0+z")).map(|r| r.id.as_str()),
            Some("0.3.0+b")
        );
        // Active, good and bad releases are never "staged".
        let none = vec![
            rel("1+a", ReleaseStatus::Active, true),
            rel("0+b", ReleaseStatus::Bad, false),
        ];
        assert!(staged_release(&none, None).is_none());
    }

    #[test]
    fn the_fallback_never_applies_a_release_older_than_the_active_one() {
        fn versioned(id: &str, version: &str, status: ReleaseStatus, active: bool) -> ReleaseInfo {
            ReleaseInfo { version: version.into(), ..rel(id, status, active) }
        }
        // 0.2.5 was staged while 0.2.0 ran, then 0.3.0 was staged and applied; 0.2.5 still waits on disk.
        let list = vec![
            versioned("0.3.0+a", "0.3.0", ReleaseStatus::Good, true),
            versioned("0.2.5+b", "0.2.5", ReleaseStatus::Staged, false),
        ];
        assert!(staged_release(&list, None).is_none());
        // Nor does a stale name from state.json bring it back through the fallback...
        assert!(staged_release(&list, Some("9.9.9+q")).is_none());
        // ...while a deliberate choice (install-local records its import) is honoured.
        assert_eq!(staged_release(&list, Some("0.2.5+b")).map(|r| r.id.as_str()), Some("0.2.5+b"));
        // A newer release and a rebuild with the same version are still found.
        let mut list = list;
        list.push(versioned("0.3.1+c", "0.3.1", ReleaseStatus::Staged, false));
        list.push(versioned("0.3.0+d", "0.3.0", ReleaseStatus::Staged, false));
        assert_eq!(staged_release(&list, None).map(|r| r.id.as_str()), Some("0.3.1+c"));
        list.remove(2);
        assert_eq!(staged_release(&list, None).map(|r| r.id.as_str()), Some("0.3.0+d"));
    }

    #[test]
    fn text_from_a_feed_cannot_carry_terminal_escapes() {
        assert_eq!(plain("a\x1b[31mred\x07\nb\tc"), "a[31mred\nb\tc");
        assert_eq!(short("one\n  two\x1b three", 100), "one two three");
        assert_eq!(short("abcdef", 3), "abc…");
    }

    #[test]
    fn fingerprint_files_are_forgiving_about_layout_and_strict_about_content() {
        let fp40 = "AAAA BBBB CCCC DDDD EEEE FFFF 0000 1111 2222 3333";
        let got = parse_fingerprints(&format!(
            "# maintainer\n{fp40}  # main key\n\n0x{}\n",
            "ab".repeat(20)
        ))
        .unwrap();
        assert!(got.contains(&"AAAABBBBCCCCDDDDEEEEFFFF000011112222 3333".replace(' ', "")));
        assert!(got.contains(&"AB".repeat(20)));
        assert!(parse_fingerprints("# nothing\n\n").is_err());
        assert!(parse_fingerprints("not-a-fingerprint").is_err());
        assert!(parse_fingerprints(&"a".repeat(39)).is_err());
        assert!(parse_fingerprints(&"g".repeat(40)).is_err());
    }

    #[test]
    fn only_valid_signature_lines_name_a_signer() {
        let fp = "A".repeat(40);
        let primary = "B".repeat(40);
        let status = format!(
            "[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG 1234 someone\n[GNUPG:] VALIDSIG {fp} 2026-01-01 1 0 4 0 1 10 00 {primary}\n[GNUPG:] BADSIG zz x\n"
        );
        let got = validsig_fingerprints(&status);
        assert_eq!(got, BTreeSet::from([fp, primary]));
        // GOODSIG alone, or a short or non-hex "fingerprint", is not enough.
        assert!(validsig_fingerprints("[GNUPG:] GOODSIG 1234 someone\n").is_empty());
        assert!(validsig_fingerprints("[GNUPG:] VALIDSIG nothex 1 2\n").is_empty());
        assert!(validsig_fingerprints("[GNUPG:] VALIDSIG").is_empty());
    }

    #[test]
    fn claimed_target_survives_garbage() {
        assert_eq!(claimed_target(b"not json"), (String::new(), String::new()));
        assert_eq!(
            claimed_target(br#"{"channel":"beta","platform":"macos-aarch64"}"#),
            ("beta".into(), "macos-aarch64".into())
        );
        assert_eq!(
            claimed_target(br#"{"channel":5}"#),
            (String::new(), String::new())
        );
    }

    #[test]
    fn commands_get_the_time_they_need() {
        assert!(
            matches!(kind(&UpdateCmd::Download), Kind::OneShot(d) if d >= Duration::from_secs(30 * 60))
        );
        assert!(
            matches!(kind(&UpdateCmd::Apply { when_idle: false, drain_minutes: None }), Kind::OneShot(d) if d > Duration::from_secs(40 * 60))
        );
        assert!(
            matches!(kind(&UpdateCmd::Status), Kind::OneShot(d) if d <= Duration::from_secs(60))
        );
    }
}
