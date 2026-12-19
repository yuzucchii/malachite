//! Updates in the app (docs/specs/updates.md §9): Settings → *Updates & About* and the status-bar chip.
//!
//! * [`Chip`] is the status-bar indicator: "Updating…" (a release is being switched in, which can take the whole
//!   drain of busy agents), "Update ready" (a verified release waits to be applied), "Update
//!   available" (a newer release was found, not downloaded yet) or "mlcd needs restart" (the running daemon
//!   was started from a binary that has been replaced). It opens the page. The root renders it from its
//!   `StatusSnapshot`, so deriving it must stay cheap ([`Chip::of`] reads flags and clones one version string).
//! * The page (`MalachiteRoot::updates_view`, hooked into `settings.rs` as `Page::Updates`, cmd-4) shows what
//!   runs (the app, mlcd, sub-zero, whether they fit each other), the active release and whether it is signed,
//!   the feed and the last check, the release notes of what is available or staged, the controls (Check now,
//!   Download, Apply now / when idle, Roll back, Cancel), progress while downloading, how the last activation
//!   ended, and which UI is current (default or custom, and whether the custom one is behind).
//! * Everything is read from the store ([`mlc_ui_state::StoreState::update`], the sub-zero slice, the build
//!   identities); the actions are the store's `update_*` and `restart_daemon`. Nothing here talks to the
//!   network or the disk, so it works the same on the mock (`malachite --mock`), whose fake release walks
//!   through Check → Download → Apply → Roll back.
//! * The root re-renders only for status-bar changes, and the update status moves without touching the store's
//!   navigation metadata (download progress is frequent), so the open page compares what it shows itself
//!   ([`PageState::watch`]) and notifies only when that changed.
//! * Release notes are text from a signed manifest, but still outside input: they are cut at
//!   [`NOTES_LIMIT`] characters before they are parsed and a link opens only when it is `https`.
//! * Rolling back asks first (it restarts mlcd and interrupts agents); Escape cancels the question.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, ElementId, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, Window, div, px, relative,
};
use mlc_protocol::build::Compat;
use mlc_protocol::subzero::{ReleaseInfo, ReleaseStatus, SUBZERO_PROTOCOL_VERSION, SzRequest, SzResponse, UiBuild, UiOrigin};
use mlc_protocol::{ApplyWhen, BuildInfo, Millis, ReleaseSummary, Request, Response, UpdateOutcome, UpdatePhase, UpdateStatus, now_ms};
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, Markdown, icons as ic};
use mlc_ui_state::{AppStore, StoreState};
use mlc_ui_theme::{ActiveTheme as _, Colors};

use super::MalachiteRoot;
use super::settings::{PAGE_VERTICAL, ROW_HEIGHT, ROW_INSET, SECTION_GAP, SECTION_INNER, Settings, cell, glyph, line, page_heading, stack, table};

/// Release notes longer than this are cut (characters, before parsing).
pub(super) const NOTES_LIMIT: usize = 16_000;

// ───────────────────────────── the status-bar chip ─────────────────────────────

/// The status-bar indicator for updates. At most one is shown; the order is the order of what a person can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Chip {
    /// A release is being switched in (carries its version). mlcd restarts and the app may reload.
    Applying(String),
    /// A verified release waits for [Apply] (carries its version).
    Ready(String),
    /// A newer release exists (carries its version).
    Available(String),
    /// The running mlcd predates the binary on disk.
    DaemonStale,
}

impl Chip {
    /// What the status bar shows for `s`: nothing while there is no connection (the update state would be stale).
    pub(super) fn of(s: &StoreState) -> Option<Chip> {
        if !s.connection.is_connected() {
            return None;
        }
        if s.update.phase == UpdatePhase::Applying {
            let version = s.update.staged.as_ref().map(|r| r.version.clone()).unwrap_or_default();
            return Some(Chip::Applying(version));
        }
        if s.update_ready()
            && let Some(staged) = &s.update.staged
        {
            return Some(Chip::Ready(staged.version.clone()));
        }
        if s.daemon_is_stale() {
            return Some(Chip::DaemonStale);
        }
        s.update.available.as_ref().map(|a| Chip::Available(a.version.clone()))
    }

    pub(super) fn label(&self) -> &'static str {
        match self {
            Chip::Applying(_) => "Updating…",
            Chip::Ready(_) => "Update ready",
            Chip::Available(_) => "Update available",
            Chip::DaemonStale => "mlcd needs restart",
        }
    }

    pub(super) fn icon(&self) -> &'static str {
        match self {
            Chip::Applying(_) => ic::REFRESH,
            Chip::Ready(_) => ic::CHECK,
            Chip::Available(_) => ic::DOWNLOAD,
            Chip::DaemonStale => ic::REFRESH,
        }
    }

    /// Whether it asks for attention (warning colour) instead of offering something.
    pub(super) fn urgent(&self) -> bool { matches!(self, Chip::DaemonStale) }

    /// Tooltip and accessible label.
    pub(super) fn tip(&self) -> String {
        match self {
            Chip::Applying(v) if v.is_empty() => "A release is being applied · mlcd restarts and the app may reload · Open Updates & About".into(),
            Chip::Applying(v) => format!("Applying {v} · mlcd restarts and the app may reload · Open Updates & About"),
            Chip::Ready(v) => format!("Update ready · {v} is downloaded and verified · Open Updates & About"),
            Chip::Available(v) => format!("Update available · {v} · Open Updates & About"),
            Chip::DaemonStale => "mlcd is running an older build than the one installed · Open Updates & About to restart it".into(),
        }
    }
}

// ───────────────────────────── page state ─────────────────────────────

/// A control of the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Do {
    Check,
    Download,
    ApplyNow,
    ApplyWhenIdle,
    /// Ask whether to roll back (the question has [`Do::Rollback`] as its answer).
    AskRollback,
    Rollback,
    /// Answer "no" to the rollback question.
    KeepRelease,
    Cancel,
    RestartDaemon,
    DismissRollbackNotice,
    DismissFallbackNotice,
}

/// What the page needs besides the store (it lives in the open Settings dialog and goes with it).
#[derive(Default)]
pub(super) struct PageState {
    /// The facts the page last rendered; the store observer re-renders when they change.
    seen: Option<Watched>,
    /// The request that is running (its button is disabled, and so is every other that would race it).
    busy: Option<Do>,
    /// The question waiting for an answer (rolling back).
    confirm: Option<Do>,
    /// How the last request ended, when it failed (shown next to the controls).
    error: Option<SharedString>,
    /// sub-zero's identity, asked once through mlcd's proxy when the page opens.
    subzero: Option<BuildInfo>,
    asked_subzero: bool,
}

/// Everything the page renders that the root does not already watch. Compared, never stored long.
#[derive(Clone, PartialEq)]
struct Watched {
    update: UpdateStatus,
    can_update: bool,
    connected: bool,
    stale: bool,
    daemon: Option<BuildInfo>,
    /// sub-zero's slice (releases, UI builds, notices): its own change counter.
    subzero: u64,
}

impl PageState {
    /// Whether what the page shows differs from what it last showed (and remember it).
    pub(super) fn watch(&mut self, s: &AppStore) -> bool {
        let now = Watched {
            update: s.update.clone(),
            can_update: s.can_update(),
            connected: s.connection.is_connected(),
            stale: s.daemon_is_stale(),
            daemon: s.daemon_build.clone(),
            subzero: s.subzero.revision,
        };
        if self.seen.as_ref() == Some(&now) {
            return false;
        }
        self.seen = Some(now);
        true
    }

    pub(super) fn confirming(&self) -> bool { self.confirm.is_some() }

    pub(super) fn cancel_confirm(&mut self) { self.confirm = None; }
}

impl MalachiteRoot {
    /// The page was opened (or switched to): refresh the status and ask who sub-zero is.
    pub(super) fn updates_opened(&mut self, cx: &mut Context<Self>) {
        let (can_update, subzero) = {
            let s = self.store.read(cx);
            (s.can_update(), s.subzero.is_connected())
        };
        if can_update {
            self.store.update(cx, |s, cx| s.update_status(cx)).detach();
        }
        let Some(d) = self.settings.as_mut() else { return };
        if !subzero || d.updates.subzero.is_some() || d.updates.asked_subzero {
            return;
        }
        d.updates.asked_subzero = true;
        let hello = Request::Subzero { request: SzRequest::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, client: "malachite-ui".into() } };
        let task = self.store.update(cx, |s, cx| s.call(hello, cx));
        cx.spawn(async move |this, cx| {
            let build = match task.await {
                Ok(Response::Subzero(SzResponse::Hello { build, .. })) => build,
                _ => None,
            };
            let _ = this.update(cx, |root, cx| {
                if let Some(d) = root.settings.as_mut() {
                    d.updates.subzero = build;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// A button of the page.
    pub(super) fn updates_action(&mut self, action: Do, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_mut() else { return };
        // These controls are gone (or replaced) once they have acted: a focused element that disappears
        // would leave the keyboard with nobody, and Escape would no longer reach the dialog.
        if !matches!(action, Do::Check | Do::RestartDaemon) {
            window.focus(&d.focus, cx);
        }
        let ui = &mut d.updates;
        match action {
            Do::AskRollback => {
                if ui.busy.is_none() {
                    ui.confirm = Some(Do::Rollback);
                    cx.notify();
                }
                return;
            }
            Do::KeepRelease => {
                ui.confirm = None;
                cx.notify();
                return;
            }
            Do::DismissRollbackNotice => return self.store.update(cx, |s, cx| s.dismiss_release_rollback(cx)),
            Do::DismissFallbackNotice => return self.store.update(cx, |s, cx| s.dismiss_ui_fallback(cx)),
            _ => {}
        }
        // One request at a time, except the one that stops a running check or download.
        if ui.busy.is_some() && action != Do::Cancel {
            return;
        }
        ui.confirm = None;
        ui.error = None;
        ui.busy = Some(action);
        let task: Task<Result<(), String>> = self.store.update(cx, |s, cx| match action {
            Do::Check => s.update_check(cx),
            Do::Download => s.update_download(cx),
            Do::ApplyNow => s.update_apply(ApplyWhen::Now, cx),
            Do::ApplyWhenIdle => s.update_apply(ApplyWhen::WhenIdle, cx),
            Do::Rollback => s.update_rollback(cx),
            Do::Cancel => s.update_cancel(cx),
            Do::RestartDaemon => s.restart_daemon(cx),
            Do::AskRollback | Do::KeepRelease | Do::DismissRollbackNotice | Do::DismissFallbackNotice => unreachable!("handled above"),
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |root, cx| {
                if let Some(d) = root.settings.as_mut() {
                    if d.updates.busy == Some(action) {
                        d.updates.busy = None;
                    }
                    // A cancel that works does not clear the error of the request it stopped, and vice versa.
                    if let Err(e) = result {
                        d.updates.error = Some(e.into());
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}

// ───────────────────────────── plain helpers (unit tested) ─────────────────────────────

/// `"5 minutes ago"`, `"just now"`, `"in 2 hours"` for a moment relative to `now`.
fn ago(ms: Millis, now: Millis) -> String {
    let (secs, future) = if ms > now { ((ms - now) / 1000, true) } else { ((now - ms) / 1000, false) };
    let unit = |n: u64, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    let span = match secs {
        0..=44 => return if future { "any moment".into() } else { "just now".into() },
        45..=3_599 => unit((secs + 30) / 60, "minute"),
        3_600..=86_399 => unit((secs + 1_800) / 3_600, "hour"),
        _ => unit((secs + 43_200) / 86_400, "day"),
    };
    if future { format!("in {span}") } else { format!("{span} ago") }
}

/// `"40 MB"`, `"1.5 GB"`, `"12 KB"`, `"0 B"`.
fn size(bytes: u64) -> String {
    const KB: u64 = 1 << 10;
    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{} MB", bytes.div_ceil(MB))
    } else if bytes >= KB {
        format!("{} KB", bytes.div_ceil(KB))
    } else {
        format!("{bytes} B")
    }
}

/// Whole percent of `done` in `total`, `None` when the total is not known.
fn percent(done: u64, total: u64) -> Option<u8> {
    if total == 0 {
        return None;
    }
    Some(((u128::from(done.min(total)) * 100) / u128::from(total)) as u8)
}

/// The notes as they are rendered: cut at [`NOTES_LIMIT`] characters (at a character boundary), flagged when cut.
fn notes_text(notes: &str) -> (String, bool) {
    match notes.char_indices().nth(NOTES_LIMIT) {
        Some((end, _)) => (notes.get(..end).unwrap_or_default().to_string(), true),
        None => (notes.to_string(), false),
    }
}

/// Links in release notes open only when they are `https`.
fn safe_link(url: &str) -> bool { url.trim().get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) }

/// How the active release is signed, in words a person can check against what the maintainer published.
fn signature_label(release: Option<(&str, bool)>) -> String {
    match release {
        Some((_, true)) => "Signed by a trusted release key".into(),
        Some((_, false)) => "Local dev build (not signed)".into(),
        None => "Local dev build (not signed)".into(),
    }
}

/// Most key ids named in a line (a release is signed by one key, rarely by a few).
const MAX_KEYS_SHOWN: usize = 4;

/// [`signature_label`] naming the keys that signed it, so that it can be compared with the fingerprint the
/// maintainer publishes (`mlc update status` prints the same ids).
fn signature_text(signed: bool, signed_by: &[String], id: &str) -> String {
    let label = signature_label(Some((id, signed)));
    if !signed || signed_by.is_empty() {
        return label;
    }
    let shown: Vec<&str> = signed_by.iter().take(MAX_KEYS_SHOWN).map(String::as_str).collect();
    let more = signed_by.len().saturating_sub(MAX_KEYS_SHOWN);
    let mut text = format!("{label} (key {}", shown.join(", "));
    if more > 0 {
        text.push_str(&format!(" and {more} more"));
    }
    text.push(')');
    text
}

/// A build of the UI in words: what it is based on, its note, or (for an id sub-zero no longer lists) a short
/// tail of the id. Build ids are ULIDs, which say nothing to a person.
fn ui_build_label(builds: &[UiBuild], id: &str) -> String {
    let short = |id: &str| if id.chars().count() > 12 { format!("…{}", id.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<String>()) } else { id.to_string() };
    let Some(b) = builds.iter().find(|b| b.id == id) else { return short(id) };
    if let Some(built) = &b.built_against {
        return format!("based on {}", built.version);
    }
    match b.note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(note) => note.chars().take(60).collect(),
        None => short(id),
    }
}

/// The custom-UI line (spec §10.3): which UI is current and, for a custom one, what it is based on and
/// whether the default has moved on. `None` while sub-zero has told us of no current build.
fn ui_line(builds: &[UiBuild], release_version: Option<&str>) -> Option<String> {
    let current = builds.iter().find(|b| b.current)?;
    let based_on = current.built_against.as_ref().map(|b| b.version.as_str());
    Some(match current.origin {
        UiOrigin::Shipped => match based_on.or(release_version) {
            Some(version) => format!("Default UI {version}"),
            None => "Default UI".into(),
        },
        UiOrigin::Staged => {
            let mut line = match based_on {
                Some(version) => format!("Custom UI based on {version}"),
                None => "Custom UI (its base version is unknown)".into(),
            };
            if let Some(newer) = &current.behind_release {
                line.push_str(&format!(", behind the default UI {newer}"));
            }
            line
        }
    })
}

/// How serious a line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
    Neutral,
    Good,
    Warn,
    Bad,
}

fn tone_color(tone: Tone, c: &Colors) -> Hsla {
    match tone {
        Tone::Neutral => c.text_muted,
        Tone::Good => c.success,
        Tone::Warn => c.warning,
        Tone::Bad => c.danger,
    }
}

/// The one-line state of the update service.
#[derive(Debug, PartialEq, Eq)]
struct Headline {
    icon: &'static str,
    tone: Tone,
    title: String,
    detail: String,
}

fn headline(connected: bool, can_update: bool, st: &UpdateStatus) -> Headline {
    let h = |icon, tone, title: &str, detail: String| Headline { icon, tone, title: title.into(), detail };
    if !connected {
        return h(ic::WARNING, Tone::Warn, "Not connected to mlcd", "Updates are checked by mlcd. Reconnect to see their state.".into());
    }
    if !can_update {
        return h(
            ic::WARNING,
            Tone::Warn,
            "This mlcd has no update service",
            "It predates updates. Restart mlcd so it runs the build that is installed.".into(),
        );
    }
    if !st.installed_mode {
        return h(
            ic::INFO,
            Tone::Neutral,
            "This is a development build",
            "Remote updates apply to installed releases only. To try them, import a build with: mlc update install-local <bin-dir>".into(),
        );
    }
    let restarts = |r: &ReleaseSummary| {
        if r.changes.is_empty() { String::new() } else { format!(" Restarts: {}.", r.changes.join(", ")) }
    };
    match &st.phase {
        UpdatePhase::Failed { message } => h(ic::WARNING, Tone::Bad, "The update failed", message.clone()),
        UpdatePhase::Checking => h(ic::REFRESH, Tone::Neutral, "Checking for updates…", "Asking the feed for the latest release.".into()),
        UpdatePhase::Downloading { done, total } => {
            let version = st.available.as_ref().map(|r| r.version.as_str()).unwrap_or("the release");
            let progress = match percent(*done, *total) {
                Some(p) => format!("{} of {} ({p}%)", size(*done), size(*total)),
                None => size(*done),
            };
            h(ic::DOWNLOAD, Tone::Neutral, &format!("Downloading {version}…"), format!("{progress}. Every file is verified before it is kept."))
        }
        UpdatePhase::Applying => {
            let version = st.staged.as_ref().map(|r| r.version.as_str()).unwrap_or("the release");
            h(
                ic::REFRESH,
                Tone::Neutral,
                &format!("Applying {version}…"),
                "mlcd restarts and the app may reload. If the new release does not come up healthy it is rolled back.".into(),
            )
        }
        UpdatePhase::Staged | UpdatePhase::Idle if st.staged.is_some() => {
            let r = st.staged.as_ref().map(|r| (r.version.clone(), restarts(r))).unwrap_or_default();
            h(ic::CHECK, Tone::Good, &format!("{} is ready to apply", r.0), format!("Downloaded and verified.{}", r.1))
        }
        UpdatePhase::Staged | UpdatePhase::Idle => match &st.available {
            Some(r) => h(
                ic::DOWNLOAD,
                Tone::Good,
                &format!("{} is available", r.version),
                format!("{} to download.{}", size(r.download_bytes), restarts(r)),
            ),
            None if !st.feed_configured => h(
                ic::INFO,
                Tone::Neutral,
                "Remote updates are off",
                "No update feed is configured. Set updates.url to a feed to turn them on.".into(),
            ),
            None if st.trusted_keys == 0 => h(
                ic::SHIELD_SLASH,
                Tone::Warn,
                "Updates cannot be verified",
                "This build trusts no release keys, so no download would be accepted.".into(),
            ),
            None if st.last_check_ms.is_none() => h(ic::INFO, Tone::Neutral, "Not checked yet", "Use Check now to ask the feed.".into()),
            None => h(ic::CHECK, Tone::Good, "Malachite is up to date", String::new()),
        },
    }
}

/// Which controls apply to `st`.
#[derive(Debug, PartialEq, Eq)]
struct Controls {
    check: bool,
    download: bool,
    apply: bool,
    cancel: bool,
}

fn controls(connected: bool, can_update: bool, st: &UpdateStatus) -> Controls {
    // A development build (no installed release) is refused every update request by mlcd.
    let ready = connected && can_update && st.installed_mode;
    let at_rest = matches!(st.phase, UpdatePhase::Idle | UpdatePhase::Staged | UpdatePhase::Failed { .. });
    Controls {
        check: ready && st.feed_configured && at_rest,
        download: ready && st.available.is_some() && matches!(st.phase, UpdatePhase::Idle | UpdatePhase::Failed { .. }),
        apply: ready && st.staged.is_some() && at_rest,
        cancel: ready && matches!(st.phase, UpdatePhase::Checking | UpdatePhase::Downloading { .. }),
    }
}

/// How the last activation ended.
fn outcome_line(o: &UpdateOutcome, now: Millis) -> (Tone, String) {
    match o {
        UpdateOutcome::Applied { id, at_ms } => (Tone::Good, format!("Applied {id} {}.", ago(*at_ms, now))),
        UpdateOutcome::RolledBack { from, to, reason, at_ms } => {
            (Tone::Warn, format!("Rolled back from {from} to {to} {}: {reason}", ago(*at_ms, now)))
        }
    }
}

// ───────────────────────────── the page ─────────────────────────────

/// One labelled fact: `label` on the left, `value` on the right, `extra` (a button) after it.
fn fact(first: bool, label: &'static str, value: impl Into<SharedString>, tone: Tone, mono: bool, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let value: SharedString = value.into();
    line()
        .min_h(px(46.))
        .px(px(ROW_INSET))
        .py(px(8.))
        .gap(px(12.))
        .when(!first, |r| r.border_t_1().border_color(c.border))
        .child(div().flex_none().w(px(140.)).text_size(t.metrics.text_sm).text_color(c.text_muted).child(label))
        .child(
            div()
                .id(ElementId::Name(format!("updates-fact-{label}").into()))
                .role(Role::Group)
                .aria_label(format!("{label}: {value}"))
                .flex_1()
                .min_w_0()
                .text_color(if tone == Tone::Neutral { c.text } else { tone_color(tone, c) })
                .when(mono, |d| d.font_family(t.fonts.mono.clone()))
                .child(value),
        )
}

fn section(title: &'static str, content: Div, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    stack()
        .flex_none()
        .gap(px(SECTION_INNER))
        .child(line().h(px(32.)).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child(title))
        .child(content)
}

/// What a page button looks like and does.
struct Btn {
    selector: &'static str,
    label: &'static str,
    icon: &'static str,
    action: Do,
    primary: bool,
    enabled: bool,
    tip: SharedString,
}

impl Btn {
    fn new(selector: &'static str, label: &'static str, icon: &'static str, action: Do, tip: impl Into<SharedString>) -> Self {
        Btn { selector, label, icon, action, primary: false, enabled: true, tip: tip.into() }
    }
    fn primary(mut self) -> Self {
        self.primary = true;
        self
    }
    fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// A button wrapped for tests to find (the kit button is an element without a selector of its own).
fn tagged(selector: &'static str, button: Button) -> Div {
    div().flex_none().debug_selector(move || selector.into()).child(button)
}

impl MalachiteRoot {
    /// A page button that runs its action; disabled while that request runs.
    fn update_button(&self, b: Btn, cx: &Context<Self>) -> Div {
        let busy = self.settings.as_ref().is_some_and(|d| d.updates.busy == Some(b.action));
        let action = b.action;
        tagged(
            b.selector,
            Button::new(ElementId::Name(b.selector.into()), b.label)
                .variant(if b.primary { ButtonVariant::Primary } else { ButtonVariant::Outline })
                .size(ButtonSize::Sm)
                .icon(b.icon)
                .disabled(!b.enabled || busy)
                .tooltip(b.tip)
                .on_click(cx.listener(move |root, _, window, cx| root.updates_action(action, window, cx))),
        )
    }

    pub(super) fn updates_view(&self, d: &Settings, inset: f32, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let now = now_ms();
        let st = &s.update;
        let connected = s.connection.is_connected();
        let can_update = s.can_update();
        let busy = d.updates.busy.is_some();
        let head = headline(connected, can_update, st);
        let ctl = controls(connected, can_update, st);
        let drain = st.settings.as_ref().map(|x| x.drain_minutes).unwrap_or(10);

        let mut body = stack()
            .id("updates-body")
            .debug_selector(|| "settings-page:updates".into())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(inset))
            .py(px(PAGE_VERTICAL))
            .gap(px(SECTION_GAP))
            .child(page_heading(
                "Updates & About",
                "What is running, whether it is signed, and the releases waiting for you.",
                cx,
            ));

        // sub-zero's own notices: a release that was rolled back, a custom UI that gave way to the default.
        if let Some(n) = &s.subzero.release_rollback {
            let text = format!("Release {} was rolled back to {} {}: {}", n.from, n.to, ago(n.at_ms, now), n.reason);
            body = body.child(self.notice_row(("updates:rollback-notice", "updates:rollback-notice-dismiss"), ic::WARNING, Tone::Warn, text, Do::DismissRollbackNotice, cx));
        }
        if let Some(n) = &s.subzero.ui_fallback {
            let (from, to) = (ui_build_label(&s.subzero.ui_builds, &n.from), ui_build_label(&s.subzero.ui_builds, &n.to));
            let text = format!("Your custom UI ({from}) no longer fits this release, so the default UI ({to}) runs instead {}: {}", ago(n.at_ms, now), n.reason);
            body = body.child(self.notice_row(("updates:fallback-notice", "updates:fallback-notice-dismiss"), ic::INFO, Tone::Neutral, text, Do::DismissFallbackNotice, cx));
        }

        // ── the update service ──
        let mut service = table(c).child(
            line()
                .id("updates-headline")
                .debug_selector(|| "updates:headline".into())
                .role(Role::Status)
                .aria_label(format!("{}. {}", head.title, head.detail))
                .min_h(px(ROW_HEIGHT))
                .px(px(ROW_INSET))
                .py(px(10.))
                .gap(px(12.))
                .child(glyph(head.icon).text_size(px(20.)).text_color(tone_color(head.tone, c)))
                .child(
                    cell()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(head.title.clone()))
                        .when(!head.detail.is_empty(), |v| {
                            v.child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(head.detail.clone()))
                        }),
                ),
        );
        if let UpdatePhase::Downloading { done, total } = &st.phase {
            let p = percent(*done, *total);
            service = service.child(
                line().px(px(ROW_INSET)).pb(px(12.)).child(
                    div()
                        .id("updates-progress")
                        .debug_selector(|| "updates:progress".into())
                        .role(Role::ProgressIndicator)
                        .aria_label("Download progress")
                        // No number while the total is unknown: the bar is indeterminate, not at 0 %.
                        .when_some(p, |d, p| d.aria_numeric_value(f64::from(p)).aria_min_numeric_value(0.).aria_max_numeric_value(100.))
                        .w_full()
                        .h(px(6.))
                        .rounded_full()
                        .bg(c.border_strong)
                        .overflow_hidden()
                        .child(div().h_full().w(relative(f32::from(p.unwrap_or(0)) / 100.)).rounded_full().bg(c.accent)),
                ),
            );
        }
        let how = |text: &'static str| format!("{text} Busy agents get up to {drain} minutes to finish first.");
        let actions = line()
            .flex_wrap()
            .gap(px(8.))
            .px(px(ROW_INSET))
            .py(px(10.))
            .border_t_1()
            .border_color(c.border)
            .child(self.update_button(Btn::new("updates:check", "Check now", ic::REFRESH, Do::Check, "Ask the feed for the latest release").enabled(ctl.check && !busy), cx))
            .when(ctl.download, |r| {
                let size_text = st.available.as_ref().map(|a| size(a.download_bytes)).unwrap_or_default();
                r.child(self.update_button(
                    Btn::new("updates:download", "Download", ic::DOWNLOAD, Do::Download, format!("Download and verify the release ({size_text})")).primary().enabled(!busy),
                    cx,
                ))
            })
            .when(ctl.apply, |r| {
                r.child(self.update_button(
                    Btn::new("updates:apply", "Apply now", ic::CHECK, Do::ApplyNow, how("Switch to the new release now.")).primary().enabled(!busy),
                    cx,
                ))
                .child(self.update_button(
                    Btn::new("updates:apply-idle", "Apply when idle", ic::CLOCK, Do::ApplyWhenIdle, "Switch as soon as no agent is busy").enabled(!busy),
                    cx,
                ))
            })
            .when(ctl.cancel, |r| r.child(self.update_button(Btn::new("updates:cancel", "Cancel", ic::STOP, Do::Cancel, "Stop the running check or download"), cx)))
            .when(!connected || !can_update || !st.installed_mode || !st.feed_configured, |r| {
                let why = if !connected {
                    "Not connected to mlcd"
                } else if !can_update {
                    "This mlcd has no update service"
                } else if !st.installed_mode {
                    "A development build does not take remote updates (mlc update install-local)"
                } else {
                    "No update feed is configured: set updates.url"
                };
                r.child(div().flex_1().min_w_0().text_size(t.metrics.text_xs).text_color(c.text_muted).child(why))
            });
        service = service.child(actions);
        if let Some(error) = &d.updates.error {
            service = service.child(self.problem_row("updates:error", error.clone(), cx));
        }
        if let (Some(error), true) = (&st.last_error, d.updates.error.is_none() && !matches!(st.phase, UpdatePhase::Failed { .. })) {
            service = service.child(self.problem_row("updates:last-error", format!("The last attempt failed: {error}").into(), cx));
        }
        // When did it last look, and what does it do on its own.
        let checks = match st.settings.as_ref().map(|x| x.check) {
            Some(mlc_protocol::update::CheckEvery::Never) => "Automatic checks are off.".to_string(),
            _ => match st.next_check_ms {
                Some(next) => format!("Next check {}.", ago(next, now)),
                None => String::new(),
            },
        };
        let last = match st.last_check_ms {
            Some(ms) => format!("Last checked {}. {checks}", ago(ms, now)),
            None => format!("Never checked. {checks}"),
        };
        service = service.child(
            line()
                .min_h(px(40.))
                .px(px(ROW_INSET))
                .border_t_1()
                .border_color(c.border)
                .text_size(t.metrics.text_sm)
                .text_color(c.text_muted)
                .child(div().id("updates-last-check").debug_selector(|| "updates:last-check".into()).child(last.trim().to_string())),
        );
        if let Some(outcome) = &st.last_outcome {
            let (tone, text) = outcome_line(outcome, now);
            service = service.child(
                line()
                    .min_h(px(40.))
                    .px(px(ROW_INSET))
                    .py(px(8.))
                    .gap(px(8.))
                    .border_t_1()
                    .border_color(c.border)
                    .text_size(t.metrics.text_sm)
                    .text_color(tone_color(tone, c))
                    .child(glyph(if tone == Tone::Good { ic::CHECK } else { ic::WARNING }).text_size(px(16.)))
                    .child(div().id("updates-outcome").debug_selector(|| "updates:outcome".into()).flex_1().min_w_0().child(text)),
            );
        }
        // Rolling back: to the release before the active one.
        let previous = s.subzero.previous_release();
        // sub-zero never goes back to a release that failed an earlier activation (it is `previous` after every
        // rollback, marked bad): offering it could only fail.
        let previous_is_bad = previous.is_some_and(|p| p.status == ReleaseStatus::Bad);
        let rollback_ok = connected
            && can_update
            && previous.is_some_and(|p| p.status != ReleaseStatus::Bad)
            && !busy
            && matches!(st.phase, UpdatePhase::Idle | UpdatePhase::Staged | UpdatePhase::Failed { .. });
        let rollback_text = match previous {
            Some(p) if previous_is_bad => format!(
                "The earlier release {} failed when it was last tried and is marked bad, so there is nothing safe to go back to. Install another release instead.",
                p.id
            ),
            Some(p) => format!("Go back to {}. mlcd restarts and the database is restored if the last update changed it.", p.id),
            None => "There is no earlier release to go back to.".into(),
        };
        let confirming = d.updates.confirm == Some(Do::Rollback);
        service = service.child(
            line()
                .flex_wrap()
                .min_h(px(52.))
                .px(px(ROW_INSET))
                .py(px(8.))
                .gap(px(12.))
                .border_t_1()
                .border_color(c.border)
                .child(div().flex_1().min_w(px(200.)).text_size(t.metrics.text_sm).text_color(c.text_muted).child(rollback_text))
                .child(if confirming {
                    line()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("updates-rollback-question")
                                .role(Role::Alert)
                                .aria_label("Roll back now? mlcd restarts and agents are interrupted.")
                                .text_size(t.metrics.text_sm)
                                .font_weight(FontWeight::MEDIUM)
                                .child("Roll back now?"),
                        )
                        .child(tagged(
                            "updates:rollback-no",
                            Button::new("updates-rollback-no", "Keep this release")
                                .variant(ButtonVariant::Outline)
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(|root, _, window, cx| root.updates_action(Do::KeepRelease, window, cx))),
                        ))
                        .child(self.update_button(Btn::new("updates:rollback-yes", "Roll back", ic::UNDO, Do::Rollback, "Restart mlcd on the previous release").enabled(rollback_ok), cx))
                } else {
                    line().child(self.update_button(Btn::new("updates:rollback", "Roll back", ic::UNDO, Do::AskRollback, "Go back to the previous release").enabled(rollback_ok), cx))
                }),
        );
        body = body.child(section("Updates", service, cx));

        // ── what is new ──
        if let Some(release) = st.staged.as_ref().or(st.available.as_ref()) {
            body = body.child(section("What's new", self.notes_card(release, st.staged.is_some(), cx), cx));
        }

        // ── what is running ──
        let app = s.self_build();
        let release = st.installed.as_ref().map(|r| (r.id.clone(), r.signed, r.channel.clone(), r.signed_by.clone())).or_else(|| {
            s.subzero.active_release().map(|r: &ReleaseInfo| (r.id.clone(), r.signed, r.channel.clone(), r.signed_by.clone()))
        });
        let stale = s.daemon_is_stale();
        let (daemon_text, daemon_tone) = match (&s.daemon_build, connected) {
            (_, false) => ("Not connected".to_string(), Tone::Warn),
            (Some(b), true) => (identity(b), if stale { Tone::Warn } else { Tone::Neutral }),
            (None, true) => ("Version not reported (it predates version reporting)".into(), Tone::Warn),
        };
        let compat = s.compat();
        let (compat_text, compat_tone) = match (&compat, connected) {
            (_, false) => ("Not connected".to_string(), Tone::Neutral),
            (Compat::Ok, _) => ("The app and mlcd fit each other".into(), Tone::Good),
            (other, _) => (other.summary("mlcd").unwrap_or_default(), Tone::Warn),
        };
        let subzero_text = match (&d.updates.subzero, s.subzero.is_connected()) {
            (Some(b), _) => identity(b),
            (None, true) => "Running (version not reported)".into(),
            (None, false) => "Not connected".into(),
        };
        let release_version = st.installed.as_ref().map(|r| r.version.as_str());
        let ui = ui_line(&s.subzero.ui_builds, release_version).unwrap_or_else(|| "Not reported by sub-zero".into());
        let mut versions = table(c)
            .child(fact(true, "Malachite app", format!("{} · {}", identity(app), app.channel), Tone::Neutral, false, cx))
            .child(
                fact(false, "mlcd", daemon_text, daemon_tone, false, cx).when(stale || matches!(compat, Compat::PeerUnknown | Compat::PeerTooOld { .. } | Compat::Degraded { .. }), |r| {
                    r.child(self.update_button(
                        Btn::new(
                            "updates:restart-mlcd",
                            "Restart mlcd",
                            ic::REFRESH,
                            Do::RestartDaemon,
                            if s.update_busy() { super::compat_banner::RESTART_BLOCKED } else { "Restart mlcd so it runs the build on disk" },
                        )
                        .enabled(connected && !busy && !s.update_busy()),
                        cx,
                    ))
                }),
            )
            .child(fact(false, "sub-zero", subzero_text, Tone::Neutral, false, cx))
            .child(fact(false, "Compatibility", compat_text, compat_tone, false, cx));
        let (release_text, signed_tone) = match &release {
            Some((id, signed, channel, keys)) => (format!("{id} · {channel} channel · {}", signature_text(*signed, keys, id)), if *signed { Tone::Good } else { Tone::Neutral }),
            None => (format!("No installed release · {}", signature_label(None)), Tone::Neutral),
        };
        versions = versions.child(fact(false, "Active release", release_text, signed_tone, false, cx));
        let feed = match &st.settings {
            Some(x) if st.feed_configured => format!(
                "Configured · {} channel · checks {} · {} · {} trusted key{}",
                x.channel,
                match x.check {
                    mlc_protocol::update::CheckEvery::Daily => "daily",
                    mlc_protocol::update::CheckEvery::Startup => "at start",
                    mlc_protocol::update::CheckEvery::Never => "never",
                },
                match x.apply {
                    mlc_protocol::update::ApplyPolicy::Ask => "asks before applying",
                    mlc_protocol::update::ApplyPolicy::WhenIdle => "applies when idle",
                },
                st.trusted_keys,
                if st.trusted_keys == 1 { "" } else { "s" },
            ),
            _ if st.feed_configured => format!("Configured · {} trusted keys", st.trusted_keys),
            _ => "Not configured: set updates.url".into(),
        };
        versions = versions.child(fact(false, "Update feed", feed, if st.feed_configured { Tone::Neutral } else { Tone::Warn }, false, cx));
        versions = versions.child(fact(false, "Interface", ui, Tone::Neutral, false, cx));
        body = body.child(section("About", versions, cx));
        body.into_any_element()
    }

    /// A notice with a dismiss button.
    fn notice_row(&self, ids: (&'static str, &'static str), icon: &'static str, tone: Tone, text: String, dismiss: Do, cx: &Context<Self>) -> gpui::Stateful<Div> {
        // (the row's selector, its dismiss button's)
        let (selector, dismiss_selector) = ids;
        let t = cx.theme();
        let c = &t.colors;
        line()
            .id(ElementId::Name(selector.into()))
            .debug_selector(move || selector.into())
            .role(Role::Group)
            .aria_label(text.clone())
            .flex_none()
            .gap(px(10.))
            .px(px(ROW_INSET))
            .py(px(10.))
            .rounded(px(12.))
            .border_1()
            .border_color(tone_color(tone, c).opacity(0.5))
            .bg(tone_color(tone, c).opacity(0.1))
            .text_size(t.metrics.text_sm)
            .child(glyph(icon).text_color(tone_color(tone, c)))
            .child(div().flex_1().min_w_0().child(text))
            .child(tagged(
                dismiss_selector,
                Button::new(ElementId::Name(dismiss_selector.into()), "Dismiss")
                    .variant(ButtonVariant::Ghost)
                    .size(ButtonSize::Sm)
                    .on_click(cx.listener(move |root, _, window, cx| root.updates_action(dismiss, window, cx))),
            ))
    }

    /// A failure, next to the controls.
    fn problem_row(&self, selector: &'static str, text: SharedString, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let t = cx.theme();
        line()
            .id(ElementId::Name(selector.into()))
            .debug_selector(move || selector.into())
            .role(Role::Alert)
            .aria_label(text.clone())
            .min_h(px(40.))
            .px(px(ROW_INSET))
            .py(px(8.))
            .gap(px(8.))
            .border_t_1()
            .border_color(t.colors.border)
            .text_size(t.metrics.text_sm)
            .text_color(t.colors.danger)
            .child(glyph(ic::WARNING).text_size(px(16.)))
            .child(div().flex_1().min_w_0().child(text))
    }

    /// The notes of a release, with what it changes.
    fn notes_card(&self, release: &ReleaseSummary, staged: bool, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let (notes, cut) = notes_text(&release.notes);
        let mut meta = vec![format!("Version {} ({})", release.version, release.commit)];
        if !release.channel.is_empty() {
            meta.push(format!("{} channel", release.channel));
        }
        if !staged && release.download_bytes > 0 {
            meta.push(format!("{} to download", size(release.download_bytes)));
        }
        if !release.changes.is_empty() {
            meta.push(format!("restarts {}", release.changes.join(", ")));
        }
        meta.push(match (release.signed, release.signed_by.is_empty()) {
            (true, false) => format!("signed by key {}", release.signed_by.iter().take(MAX_KEYS_SHOWN).cloned().collect::<Vec<_>>().join(", ")),
            (true, true) => "signed".into(),
            (false, _) => "not signed".to_string(),
        });
        table(c)
            .child(
                stack()
                    .px(px(ROW_INSET))
                    .py(px(10.))
                    .gap(px(3.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(if staged { format!("{} is ready", release.version) } else { format!("{} is available", release.version) }))
                    .child(div().id("updates-release-meta").text_size(t.metrics.text_sm).text_color(c.text_muted).child(meta.join(" · "))),
            )
            .child(
                div()
                    .id("updates-notes")
                    .debug_selector(|| "updates:notes".into())
                    .role(Role::Group)
                    .aria_label(format!("Release notes for {}", release.version))
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .px(px(ROW_INSET))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(c.border)
                    .bg(c.code_bg)
                    .child(if notes.trim().is_empty() {
                        div().text_size(t.metrics.text_sm).text_color(c.text_muted).child("This release has no notes.").into_any_element()
                    } else {
                        Markdown::new("updates-release-notes", &notes)
                            .text_size(t.metrics.text_sm)
                            .code_copy_buttons(false)
                            .on_link(|url, _, cx| {
                                if safe_link(url) {
                                    cx.open_url(url);
                                }
                            })
                            .into_any_element()
                    })
                    .when(cut, |d| d.child(div().mt(px(8.)).text_size(t.metrics.text_xs).text_color(c.text_muted).child("The notes were cut short."))),
            )
    }
}

/// `"0.2.0 (a1b2c3d4e5f6)"`.
fn identity(b: &BuildInfo) -> String { format!("{} ({})", b.version, b.commit) }

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::subzero::UiBuildStatus;

    fn release(version: &str) -> ReleaseSummary {
        ReleaseSummary { id: format!("{version}+abc"), version: version.into(), commit: "abc".into(), channel: "stable".into(), ..Default::default() }
    }

    #[test]
    fn relative_time_reads_like_a_sentence() {
        let now = 10_000_000_000;
        assert_eq!(ago(now, now), "just now");
        assert_eq!(ago(now - 30_000, now), "just now");
        assert_eq!(ago(now - 90_000, now), "2 minutes ago");
        assert_eq!(ago(now - 60_000 * 59, now), "59 minutes ago");
        assert_eq!(ago(now - 3_600_000, now), "1 hour ago");
        assert_eq!(ago(now - 5 * 86_400_000, now), "5 days ago");
        assert_eq!(ago(now + 6 * 3_600_000, now), "in 6 hours");
        assert_eq!(ago(now + 10_000, now), "any moment");
        // The clock going backwards, or garbage: no panic, no overflow.
        assert!(ago(u64::MAX, 0).starts_with("in ") && ago(u64::MAX, 0).ends_with(" days"));
        assert!(ago(0, u64::MAX).ends_with(" days ago"));
    }

    #[test]
    fn sizes_and_percentages_are_safe() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(1_000), "1000 B");
        assert_eq!(size(2_048), "2 KB");
        assert_eq!(size(41_943_040), "40 MB");
        assert_eq!(size(3 << 29), "1.5 GB");
        assert_eq!(size(u64::MAX), "17179869184.0 GB");
        assert_eq!(percent(1, 0), None);
        assert_eq!(percent(0, 10), Some(0));
        assert_eq!(percent(5, 10), Some(50));
        assert_eq!(percent(20, 10), Some(100), "more than the total does not overflow the bar");
        assert_eq!(percent(u64::MAX, u64::MAX), Some(100));
    }

    #[test]
    fn long_notes_are_cut_at_a_character_boundary() {
        assert_eq!(notes_text("short"), ("short".into(), false));
        let long = "é".repeat(NOTES_LIMIT + 5);
        let (cut, flagged) = notes_text(&long);
        assert!(flagged);
        assert_eq!(cut.chars().count(), NOTES_LIMIT);
        let exact = "x".repeat(NOTES_LIMIT);
        assert_eq!(notes_text(&exact), (exact, false));
    }

    #[test]
    fn only_https_links_open() {
        assert!(safe_link("https://example.com/changes"));
        assert!(safe_link("  HTTPS://example.com"));
        for url in ["http://example.com", "file:///etc/passwd", "javascript:alert(1)", "", "https:/x", "é", "ssh://host"] {
            assert!(!safe_link(url), "{url}");
        }
    }

    #[test]
    fn the_signature_is_stated_plainly() {
        assert_eq!(signature_label(Some(("0.2.0+abc", true))), "Signed by a trusted release key");
        assert!(signature_label(Some(("0.1.0+dev", false))).starts_with("Local dev build"));
        assert!(signature_label(None).starts_with("Local dev build"));
    }

    #[test]
    fn the_signature_names_the_keys_that_made_it() {
        let keys = vec!["a1b2c3d4e5f60718".to_string()];
        assert_eq!(signature_text(true, &keys, "0.2.0+abc"), "Signed by a trusted release key (key a1b2c3d4e5f60718)");
        assert_eq!(signature_text(true, &[], "0.2.0+abc"), "Signed by a trusted release key");
        assert!(signature_text(false, &keys, "0.2.0+abc").starts_with("Local dev build"), "an unsigned build names no key");
        let many: Vec<String> = (0..7).map(|i| format!("k{i}")).collect();
        let text = signature_text(true, &many, "x");
        assert!(text.contains("k0, k1, k2, k3") && text.ends_with("and 3 more)"), "{text}");
    }

    #[test]
    fn ui_builds_are_named_for_people_not_by_their_ulid() {
        let mut based = ui(UiOrigin::Staged, false, Some("0.2.0"), None);
        based.id = "01J9ZK3Q8W5X7R2T4V6Y8A0BCD".into();
        let mut noted = ui(UiOrigin::Staged, false, None, None);
        noted.id = "01J9ZK3Q8W5X7R2T4V6Y8A0XYZ".into();
        noted.note = Some("  my tweaks ".into());
        let builds = [based, noted];
        assert_eq!(ui_build_label(&builds, "01J9ZK3Q8W5X7R2T4V6Y8A0BCD"), "based on 0.2.0");
        assert_eq!(ui_build_label(&builds, "01J9ZK3Q8W5X7R2T4V6Y8A0XYZ"), "my tweaks");
        assert_eq!(ui_build_label(&builds, "01J9ZK3Q8W5X7R2T4V6Y8A0QQQ"), "…8A0QQQ", "a build that is gone: the tail of its id");
        assert_eq!(ui_build_label(&builds, "default"), "default", "a short id stays as it is");
    }

    #[test]
    fn the_chip_shows_a_release_being_applied() {
        assert_eq!(Chip::Applying("0.2.0".into()).label(), "Updating…");
        assert!(Chip::Applying("0.2.0".into()).tip().contains("0.2.0"));
        assert!(!Chip::Applying(String::new()).urgent());
    }

    fn ui(origin: UiOrigin, current: bool, base: Option<&str>, behind: Option<&str>) -> UiBuild {
        let mut built = mlc_protocol::build::current("malachite-ui");
        if let Some(v) = base {
            built.version = v.into();
        }
        UiBuild {
            id: "b".into(),
            path: "/b".into(),
            created_ms: 1,
            status: UiBuildStatus::Good,
            current,
            previous: false,
            note: None,
            origin,
            built_against: base.map(|_| built),
            release: None,
            behind_release: behind.map(String::from),
        }
    }

    #[test]
    fn the_ui_line_says_default_or_custom_and_behind() {
        assert_eq!(ui_line(&[], None), None);
        assert_eq!(ui_line(&[ui(UiOrigin::Shipped, false, None, None)], None), None, "nothing is current");
        assert_eq!(ui_line(&[ui(UiOrigin::Shipped, true, Some("0.3.0"), None)], Some("0.9.9")).as_deref(), Some("Default UI 0.3.0"));
        assert_eq!(ui_line(&[ui(UiOrigin::Shipped, true, None, None)], Some("0.3.0")).as_deref(), Some("Default UI 0.3.0"));
        assert_eq!(ui_line(&[ui(UiOrigin::Shipped, true, None, None)], None).as_deref(), Some("Default UI"));
        assert_eq!(ui_line(&[ui(UiOrigin::Staged, true, Some("0.2.0"), None)], None).as_deref(), Some("Custom UI based on 0.2.0"));
        assert_eq!(
            ui_line(&[ui(UiOrigin::Staged, true, Some("0.2.0"), Some("0.3.0"))], None).as_deref(),
            Some("Custom UI based on 0.2.0, behind the default UI 0.3.0")
        );
        assert_eq!(ui_line(&[ui(UiOrigin::Staged, true, None, None)], None).as_deref(), Some("Custom UI (its base version is unknown)"));
    }

    #[test]
    fn the_headline_follows_the_state_of_the_service() {
        let idle = UpdateStatus { installed_mode: true, feed_configured: true, trusted_keys: 1, ..Default::default() };
        assert_eq!(headline(false, true, &idle).tone, Tone::Warn);
        assert_eq!(headline(true, false, &idle).title, "This mlcd has no update service");
        let installed = UpdateStatus { installed_mode: true, ..Default::default() };
        assert_eq!(headline(true, true, &installed).title, "Remote updates are off");
        assert_eq!(headline(true, true, &UpdateStatus { feed_configured: true, ..installed }).title, "Updates cannot be verified");
        // A development build says so, and points to install-local, whatever else is configured.
        let dev = UpdateStatus { installed_mode: false, feed_configured: true, trusted_keys: 1, ..Default::default() };
        let h = headline(true, true, &dev);
        assert_eq!(h.title, "This is a development build");
        assert!(h.detail.contains("mlc update install-local"), "{}", h.detail);
        assert_eq!(headline(true, true, &idle).title, "Not checked yet");
        assert_eq!(headline(true, true, &UpdateStatus { last_check_ms: Some(1), ..idle.clone() }).title, "Malachite is up to date");
        let found = UpdateStatus { available: Some(ReleaseSummary { download_bytes: 41_943_040, changes: vec!["mlcd".into()], ..release("0.2.0") }), ..idle.clone() };
        let h = headline(true, true, &found);
        assert_eq!(h.title, "0.2.0 is available");
        assert!(h.detail.contains("40 MB") && h.detail.contains("Restarts: mlcd"), "{}", h.detail);
        let downloading = UpdateStatus { phase: UpdatePhase::Downloading { done: 10 << 20, total: 40 << 20 }, ..found.clone() };
        let h = headline(true, true, &downloading);
        assert!(h.title.starts_with("Downloading 0.2.0") && h.detail.contains("10 MB of 40 MB (25%)"), "{h:?}");
        let staged = UpdateStatus { staged: Some(release("0.2.0")), available: None, phase: UpdatePhase::Staged, ..idle.clone() };
        assert_eq!(headline(true, true, &staged).title, "0.2.0 is ready to apply");
        let applying = UpdateStatus { phase: UpdatePhase::Applying, ..staged.clone() };
        assert!(headline(true, true, &applying).title.starts_with("Applying 0.2.0"));
        let failed = UpdateStatus { phase: UpdatePhase::Failed { message: "disk full".into() }, ..idle };
        let h = headline(true, true, &failed);
        assert_eq!((h.tone, h.detail.as_str()), (Tone::Bad, "disk full"));
    }

    #[test]
    fn the_controls_follow_the_phase() {
        let base = UpdateStatus { installed_mode: true, feed_configured: true, trusted_keys: 1, ..Default::default() };
        assert_eq!(controls(true, true, &base), Controls { check: true, download: false, apply: false, cancel: false });
        let dev = UpdateStatus { installed_mode: false, available: Some(release("0.2.0")), staged: Some(release("0.2.0")), ..base.clone() };
        assert_eq!(controls(true, true, &dev), Controls { check: false, download: false, apply: false, cancel: false }, "mlcd refuses all of them in a dev build");
        assert!(!controls(false, true, &base).check && !controls(true, false, &base).check, "no connection / no service");
        assert!(!controls(true, true, &UpdateStatus::default()).check, "no feed");
        let available = UpdateStatus { available: Some(release("0.2.0")), ..base.clone() };
        assert!(controls(true, true, &available).download);
        let checking = UpdateStatus { phase: UpdatePhase::Checking, ..available.clone() };
        assert_eq!(controls(true, true, &checking), Controls { check: false, download: false, apply: false, cancel: true });
        let downloading = UpdateStatus { phase: UpdatePhase::Downloading { done: 1, total: 2 }, ..available };
        assert_eq!(controls(true, true, &downloading), Controls { check: false, download: false, apply: false, cancel: true });
        let staged = UpdateStatus { staged: Some(release("0.2.0")), phase: UpdatePhase::Staged, ..base.clone() };
        assert_eq!(controls(true, true, &staged), Controls { check: true, download: false, apply: true, cancel: false });
        let applying = UpdateStatus { phase: UpdatePhase::Applying, ..staged };
        assert_eq!(controls(true, true, &applying), Controls { check: false, download: false, apply: false, cancel: false });
    }

    #[test]
    fn the_last_outcome_names_what_happened() {
        let now = 100_000_000;
        let (tone, text) = outcome_line(&UpdateOutcome::Applied { id: "0.2.0+abc".into(), at_ms: now - 120_000 }, now);
        assert_eq!((tone, text.as_str()), (Tone::Good, "Applied 0.2.0+abc 2 minutes ago."));
        let (tone, text) = outcome_line(
            &UpdateOutcome::RolledBack { from: "0.3.0+x".into(), to: "0.2.0+abc".into(), reason: "mlcd did not come up".into(), at_ms: now },
            now,
        );
        assert_eq!(tone, Tone::Warn);
        assert!(text.contains("0.3.0+x") && text.contains("0.2.0+abc") && text.contains("mlcd did not come up"), "{text}");
    }
}
