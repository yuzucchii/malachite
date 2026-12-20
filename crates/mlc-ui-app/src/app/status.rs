//! The status bar under the dock, left to right: connection, the active chat's
//! provider and usage, then (or an error in their place) queued deliveries,
//! pending approvals, online agents, sub-zero processes, the terminal chip
//! and the system telemetry (memory, disk, process tree, clock).
//!
//! Entry points (wired from `app.rs`):
//! * [`StatusSnapshot`] — the store data the root renders; `MalachiteRoot`
//!   re-renders only when [`StatusSnapshot::of`] changes.
//! * [`Monitor::new`] — created once per window in `MalachiteRoot::new`. It
//!   owns the parts that change on their own, each in its own entity so a
//!   change re-renders only that entity, never the root: [`Telemetry`]
//!   (sampled every 5 s by [`system::Sample::read`], notifies only when what
//!   it shows changed) and [`Usage`] (follows the active chat tab).
//! * `MalachiteRoot::render_status_bar` — called from the root's `render`; its
//!   height is `mlc_ui_system::status_bar_height(theme)` (the system overlay
//!   keeps its cards above it).
//!
//! The usage item (docs/specs/usage.md §5): when mlcd keeps usage
//! (`usage.v1`) it says what `StoreState::meter_text` says for the active
//! chat's provider and agent ("Claude · weekly 90% · resets Fri 2:00 pm",
//! "Claude: limit reached · resumes 2:00 pm", "xAI · $1.24 of $5.00 (est.)",
//! "mock · 3 turns in the last 5 h (estimate)") with a small bar when the
//! window has a number; every meter of the provider and the tokens are in its
//! tooltip, and a click opens Settings → Usage. Without anything from mlcd it
//! shows the tokens of the provider's agents; the made-up 5 h / 7 d quota
//! windows only on a mock without `usage.v1`, never beside mlcd's meter.
mod system;

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AnyView, App, AppContext as _, Context, Div, ElementId, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Render, Role, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, WeakEntity, Window, div, px, relative,
};
use mlc_protocol::usage::LimitStatus;
use mlc_protocol::{AgentId, Millis, ProviderId, Room, now_ms};
use mlc_ui_kit::{Tooltip, icons};
use mlc_ui_nav::{format_count, provider_label};
use mlc_ui_state::{AppStore, ConnectionState, StoreState, payer_name};
use mlc_ui_theme::{ActiveTheme as _, Theme, keys};
use mlc_ui_workspace::Dock;

use super::MalachiteRoot;
use super::accounts::{self, WindowUsage};
use system::Sample;

/// How often the system telemetry is read.
const SAMPLE_EVERY: Duration = Duration::from_secs(5);

/// What the root renders from the store (the status bar): it re-renders only
/// when this changes. Everything here is cheap to derive and changes only on
/// real events (no streaming deltas, no clock).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StatusSnapshot {
    pub(super) source: &'static str,
    pub(super) connection: ConnectionState,
    pub(super) error: Option<String>,
    /// Pending permission requests.
    pub(super) pending: usize,
    /// Room of the agent whose request has waited longest.
    pub(super) oldest_pending: Option<Room>,
    /// The soonest deadline of a pending permission or card (approval timeouts, autonomy.md §5.5). The text
    /// counting down to it is made when the bar renders; [`Monitor`] re-renders the root while there is one.
    pub(super) soonest_deadline: Option<Millis>,
    /// Agents that are online (busy or idle).
    pub(super) agents_online: usize,
    pub(super) agents: usize,
    /// Jobs in the delivery queue.
    pub(super) queued: usize,
    /// `(supervised processes, processes that need you)` while sub-zero is linked.
    pub(super) subzero: Option<(usize, usize)>,
    /// The compatibility banner under the titlebar (`compat_banner.rs`).
    pub(super) banner: Option<mlc_ui_state::Banner>,
    /// The "Update ready" / "Update available" / "mlcd needs restart" chip (`updates.rs`).
    pub(super) update: Option<super::updates::Chip>,
    /// A check, download or activation is running: mlcd and the UI are being restarted by it or may be, so the
    /// buttons that restart them are disabled (`MalachiteRoot::restart_blocked`; the snapshot makes the root re-draw them).
    pub(super) update_busy: bool,
}

impl StatusSnapshot {
    pub(super) fn of(store: &AppStore) -> Self {
        let pending = store.pending_permissions(None);
        let cards = store.pending_decisions(None);
        // The oldest of the permissions and the cards (plans, questions, skill grants) is the one to open.
        let oldest_card = cards.first().map(|d| (d.created_ms, d.room));
        let oldest_perm = pending.iter().find_map(|p| store.agents.get(&p.agent).map(|a| (p.created_ms, a.room)));
        let oldest = [oldest_perm, oldest_card].into_iter().flatten().min_by_key(|(ms, _)| *ms).map(|(_, room)| room);
        StatusSnapshot {
            source: store.source_name(),
            connection: store.connection.clone(),
            error: store.last_error.clone(),
            pending: store.pending_attention_count(None),
            oldest_pending: oldest,
            soonest_deadline: pending.iter().filter_map(|p| p.deadline_ms).chain(cards.iter().filter_map(|d| d.deadline_ms)).min(),
            agents_online: store.agents.values().filter(|a| a.state.lifecycle().is_online()).count(),
            agents: store.agents.len(),
            queued: store.queue_count(),
            subzero: store.subzero.is_connected().then(|| (store.subzero.procs.len(), store.subzero.attention().len())),
            banner: store.compat_banner(),
            update: super::updates::Chip::of(store),
            update_busy: store.update_busy(),
        }
    }
}

/// How long until the soonest deadline's text changes: a second in its last minute, else at its next whole minute
/// (at most 30 s, so a deadline that arrives later is picked up).
pub(in crate::app) fn deadline_tick(deadlines: &[Millis], now_ms: Millis) -> Duration {
    let soonest = deadlines.iter().map(|d| d.saturating_sub(now_ms)).min();
    let ms = match soonest {
        None => 30_000,
        Some(0) => 30_000,
        Some(left) if left <= 60_000 => 1_000,
        Some(left) => match left % 60_000 {
            0 => 60_000,
            rest => rest,
        }
        .min(30_000),
    };
    Duration::from_millis(ms.max(250))
}

/// "2 waiting" or "2 waiting · next decides in 4 min" (autonomy.md §5.5): the soonest deadline of a pending prompt.
pub(super) fn waiting_text(count: usize, soonest: Option<Millis>, now_ms: Millis) -> String {
    match soonest {
        Some(at) if at <= now_ms => format!("{count} waiting · next decides now"),
        Some(at) => format!("{count} waiting · next decides in {}", mlc_protocol::decision::timeout_text::left(at - now_ms)),
        None => format!("{count} waiting"),
    }
}

/// Status-bar sources beyond the store, each its own entity (see the module docs).
pub(super) struct Monitor {
    telemetry: Entity<Telemetry>,
    usage: Entity<Usage>,
    /// Settings → Usage on a daemon that keeps usage (`settings/usage.rs`): one per window, kept here so its
    /// inputs and open editor outlive the dialog's pages.
    pub(super) usage_page: AnyView,
    /// Re-renders the root while a prompt has a deadline, so "next decides in …" counts down.
    _deadlines: Task<()>,
}

impl Monitor {
    pub(super) fn new(window: &mut Window, cx: &mut Context<MalachiteRoot>) -> Self {
        let store = AppStore::global(cx);
        let telemetry = cx.new(Telemetry::new);
        let root = cx.entity().downgrade();
        let usage = cx.new(|cx| Usage::new(store, root, cx));
        let usage_page = MalachiteRoot::new_usage_page(window, cx);
        // The dock exists already but is stored in the root after the monitor:
        // attach it once the root is built.
        cx.defer_in(window, |root, _, cx| {
            let dock = root.dock.clone();
            root.monitor.usage.update(cx, |usage, cx| usage.attach_dock(dock, cx));
        });
        let deadlines = cx.spawn(async move |root, cx| {
            loop {
                let Ok(wait) = root.update(cx, |root, cx| {
                    let soonest = root.status.soonest_deadline;
                    if soonest.is_some() {
                        cx.notify();
                    }
                    deadline_tick(&soonest.into_iter().collect::<Vec<_>>(), now_ms())
                }) else {
                    return;
                };
                cx.background_executor().timer(wait).await;
            }
        });
        Monitor { telemetry, usage, usage_page, _deadlines: deadlines }
    }

    /// Read the system telemetry now (Settings' "Refresh status"), and mlcd's
    /// usage with fresh numbers from the providers that can be asked
    /// (OpenRouter's credits). Quiet: a failure leaves the last numbers, whose
    /// "Updated" time says how old they are.
    pub(super) fn refresh(&self, cx: &mut App) {
        self.telemetry.update(cx, |t, cx| t.sample_now(cx));
        AppStore::global(cx).update(cx, |s, cx| {
            if s.can_usage() {
                s.refresh_usage(None, cx).detach();
            }
        });
    }
}

fn size_label(n: u64) -> String {
    if n >= 1 << 30 { format!("{:.1} GB", n as f64 / 1073741824.) } else { format!("{} MB", n.div_ceil(1 << 20)) }
}

impl Sample {
    fn clock(&self) -> String {
        self.time.map(|m| format!("{:02}:{:02}", m / 60, m % 60)).unwrap_or_else(|| "—".into())
    }
    fn memory_label(&self) -> String {
        self.memory.map(size_label).unwrap_or_else(|| "—".into())
    }
    fn disk_label(&self) -> String {
        self.volume
            .as_ref()
            .map(|(name, used, total)| format!("{name} {}%", system::percent(*used, *total)))
            .unwrap_or_else(|| "—".into())
    }
    fn disk_usage(&self) -> String {
        self.volume
            .as_ref()
            .map(|(_, used, total)| format!("{} / {}", size_label(*used), size_label(*total)))
            .unwrap_or_else(|| "Unavailable".into())
    }
    fn processes_label(&self) -> (String, String) {
        self.processes.map(|(all, direct)| (all.to_string(), direct.to_string())).unwrap_or_else(|| ("—".into(), "—".into()))
    }
}

/// `(compact, tight)`: drop the process tree when compact, the disk and
/// labels when tight. Wider thresholds at larger text sizes.
fn breakpoints(window: &Window, t: &Theme) -> (bool, bool) {
    let zoom = f32::from(t.metrics.text_base) - 14.;
    let width = window.viewport_size().width;
    let compact = width < px(1220. + 70. * zoom);
    let tight = compact && width < px(1080. + 50. * zoom.max(0.));
    (compact, tight)
}

/// A status-bar indicator with a tooltip (also its accessible label).
fn item(id: impl Into<ElementId>, tip: impl Into<SharedString>, tight: bool, tips: bool, t: &Theme) -> Stateful<Div> {
    let tip = tip.into();
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .gap(px(if tight { 4. } else { 6. }))
        .h(t.metrics.control_height())
        .px(px(if tight { 4. } else { 6. }))
        .rounded(px(5.))
        .aria_label(tip.clone())
        .when(tips, |d| d.tooltip(Tooltip::text(tip)))
        // The bar's own context menu would be the workspace menu: keep it out.
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
}

/// An [`item`] that is a button (add `on_click`).
fn clickable(id: impl Into<ElementId>, tip: impl Into<SharedString>, tight: bool, tips: bool, t: &Theme) -> Stateful<Div> {
    let (hover, selected, ink) = (t.colors.hover, t.colors.selected, t.colors.text);
    item(id, tip, tight, tips, t)
        .role(Role::Button)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .hover(move |d| d.bg(hover).text_color(ink))
        .focus_visible(move |d| d.bg(selected).text_color(ink))
}

fn glyph(symbol: &'static str) -> Div {
    div().flex_none().font_family(icons::FONT).text_size(px(16.)).child(symbol)
}

fn divider(t: &Theme) -> Div {
    div().flex_none().w(px(1.)).h(px(13.)).mx(px(5.)).bg(t.colors.border_strong)
}

fn meter(percent: u8, fill: Hsla, track: Hsla) -> Div {
    div().w_full().h(px(6.)).bg(track).rounded_full().child(div().h_full().w(relative(percent as f32 / 100.)).bg(fill).rounded_full())
}

/// Memory, disk, process tree and clock, sampled every [`SAMPLE_EVERY`] on the
/// background executor. Re-renders (notifies) only when what it shows changed
/// ([`Sample::key`]): the clock once a minute, memory per MB, disk per %.
pub(super) struct Telemetry {
    sample: Sample,
    _sampler: Task<()>,
}

impl Telemetry {
    fn new(cx: &mut Context<Self>) -> Self {
        let sampler = cx.spawn(async move |this, cx| {
            loop {
                let sample = cx.background_executor().spawn(async { Sample::read() }).await;
                if this.update(cx, |t, cx| t.set_sample(sample, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(SAMPLE_EVERY).await;
            }
        });
        Telemetry { sample: Sample::default(), _sampler: sampler }
    }

    /// Keep `sample`, re-rendering only if it shows differently.
    fn set_sample(&mut self, sample: Sample, cx: &mut Context<Self>) {
        if sample.key() != self.sample.key() {
            self.sample = sample;
            cx.notify();
        }
    }

    fn sample_now(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let sample = cx.background_executor().spawn(async { Sample::read() }).await;
            let _ = this.update(cx, |t, cx| t.set_sample(sample, cx));
        })
        .detach();
    }
}

impl Render for Telemetry {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let (compact, tight) = breakpoints(window, t);
        let s = &self.sample;
        let (processes, children) = s.processes_label();
        let memory = s.memory_label();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(1.))
            .child(
                item("ram", format!("Malachite · {memory} of memory · PID {}", std::process::id()), tight, true, t)
                    .child(glyph(icons::MEMORY))
                    .child(memory),
            )
            .when(!tight, |d| {
                d.child(
                    item("drive", format!("Disk usage · {} · {}", s.disk_label(), s.disk_usage()), tight, true, t)
                        .child(glyph(icons::DISK))
                        .child(s.disk_label()),
                )
            })
            .when(!compact, |d| {
                d.child(
                    item("processes", format!("Processes · {processes} total · {children} direct children"), tight, true, t)
                        .child(glyph(icons::PROCESS_TREE))
                        .child(match children.as_str() {
                            "0" | "—" => processes.clone(),
                            "1" => format!("{processes} · 1 child"),
                            _ => format!("{processes} · {children} children"),
                        }),
                )
            })
            .child(divider(t))
            .child(
                item("local-time", format!("Local time · {}", s.clock()), tight, true, t)
                    .child(div().font_family(t.fonts.mono.clone()).child(s.clock())),
            )
    }
}

/// What the usage item shows.
#[derive(Clone, Debug, PartialEq)]
struct UsageView {
    provider: ProviderId,
    /// The account (subscription) shown: [`accounts::Accounts::active`].
    account: Option<String>,
    /// The account is pinned to the status bar (else it follows the chat).
    pinned: bool,
    /// Input / output tokens of the account's agents (of the provider's
    /// agents when there is no account).
    tokens: (u64, u64),
    /// The tokens sum only the agents that exist now (daemon: the protocol
    /// has no historical totals); the demo's include its seeded history.
    current_agents: bool,
    /// 5 h and 7 d windows: demo subscriptions of a mock without `usage.v1`
    /// only (G6), never beside mlcd's meter.
    quotas: Option<[WindowUsage; 2]>,
    /// mlcd's meter for the provider and the chat's agent (`usage.v1`).
    meter: Option<Meter>,
}

/// The status bar's meter: `StoreState::meter_text` and how to draw it.
#[derive(Clone, Debug, PartialEq)]
struct Meter {
    /// "Claude · weekly 90% · resets Fri 2:00 pm", "Claude: limit reached · resumes 2:00 pm",
    /// "xAI · $1.24 of $5.00 (est.)", "mock · 3 turns in the last 5 h (estimate)".
    text: String,
    /// For a tight bar: a window's text without its reset time.
    short: String,
    tone: Tone,
    /// Share of the shown window used (0–100), for the small bar; `None` when the provider gave no number.
    used: Option<f32>,
    /// Every meter of the provider, for the tooltip (`StoreState::meter_lines`).
    lines: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
    Plain,
    /// The window is near its limit.
    Warning,
    /// Agents wait (a limit, a pause, a cap), or the window is at its limit.
    Held,
}

impl Meter {
    fn of(s: &StoreState, provider: &ProviderId, agent: Option<AgentId>, now: Millis) -> Option<Self> {
        let text = s.meter_text(provider, agent, now)?;
        let name = payer_name(provider);
        // `meter_text` writes "Claude: …" for a hold or a refused window, "Claude · …" for the rest.
        let held = text.starts_with(&format!("{name}: "));
        let window = s.binding_window(provider, now).filter(|w| !held && text == format!("{name} · {}", s.window_text(w, now)));
        let tone = match window.map(|w| w.status) {
            _ if held => Tone::Held,
            Some(LimitStatus::Rejected) => Tone::Held,
            Some(LimitStatus::Warning) => Tone::Warning,
            _ => Tone::Plain,
        };
        // A window whose reset passed says so; its old number would make a wrong bar.
        let used = window.filter(|w| w.resets_at_ms.is_none_or(|t| t > now)).and_then(|w| w.used_pct);
        let short = match (window, text.rfind(" · resets ")) {
            (Some(_), Some(at)) => text[..at].to_string(),
            _ => text.clone(),
        };
        Some(Meter { text, short, tone, used, lines: s.meter_lines(provider, now) })
    }
}

impl UsageView {
    /// "Claude Code · Work" (the account's name alone when `tight`).
    fn label(&self, tight: bool) -> String {
        let name = provider_label(&self.provider);
        match (&self.account, tight) {
            (Some(account), true) => account.clone(),
            (Some(account), false) => format!("{name} · {account}"),
            (None, _) => name,
        }
    }

    /// The tokens of the account's agents, for tooltips.
    fn tokens_tip(&self) -> String {
        let name = provider_label(&self.provider);
        let billing = if self.provider == ProviderId::ClaudeCode && self.meter.is_none() { " · subscription" } else { "" };
        let (input, output) = (format_count(self.tokens.0), format_count(self.tokens.1));
        // Daemon totals cover only the agents that exist now: say so.
        let whose = if self.current_agents { format!("{name} · current agents") } else { format!("{name} agents") };
        format!("{whose} · {input} input · {output} output tokens{billing}")
    }

    /// What the item says on a wide bar: the meter, the demo windows or the tokens.
    fn shown(&self) -> String {
        if let Some(m) = &self.meter {
            return m.text.clone();
        }
        match self.quotas {
            Some([session, week]) => {
                format!("5h {}% left {} · 7d {}% left {}", session.remaining(), session.countdown(), week.remaining(), week.countdown())
            }
            None => format!("{} in · {} out", format_count(self.tokens.0), format_count(self.tokens.1)),
        }
    }

    /// The tooltip of the provider item (also its accessible label).
    fn tip(&self) -> String {
        let label = self.label(false);
        match (&self.meter, &self.quotas) {
            (Some(m), _) => {
                let pinned = if self.pinned { " · pinned to the status bar" } else { "" };
                let mut lines = vec![format!("{label}{pinned}")];
                lines.extend(m.lines.iter().cloned());
                lines.push(self.tokens_tip());
                lines.push("Limits, costs and caps: Settings → Usage".into());
                lines.join("\n")
            }
            (None, Some(_)) => format!("{label} · Usage and reset times"),
            (None, None) => format!("{label} · {}", self.tokens_tip()),
        }
    }
}

/// The longest the usage item waits before it reads the clock again (a Mac
/// that slept shows no old time for long).
const USAGE_TICK_MAX: Duration = Duration::from_secs(60);

/// The account of the active chat's agent (or the pinned one) with its usage.
/// Its own entity: it follows the dock's active tab, the account book and
/// mlcd's usage, which the root doesn't watch, and the minute (reset and
/// resume times, demo countdowns).
pub(super) struct Usage {
    store: Entity<AppStore>,
    book: Entity<accounts::Accounts>,
    root: WeakEntity<MalachiteRoot>,
    dock: Option<Entity<Dock>>,
    view: UsageView,
    /// Wakes when what the item says changes by the clock alone.
    ticker: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl Usage {
    fn new(store: Entity<AppStore>, root: WeakEntity<MalachiteRoot>, cx: &mut Context<Self>) -> Self {
        let book = accounts::book(cx);
        let s = store.read(cx);
        let mut seen = (s.meta_revision, s.usage.revision, s.can_usage());
        let subs = vec![
            // Agents, selection, auth and usage: no work per streamed token.
            cx.observe(&store, move |this, store, cx| {
                let s = store.read(cx);
                let now = (s.meta_revision, s.usage.revision, s.can_usage());
                if now != seen {
                    seen = now;
                    this.refresh(cx);
                    this.schedule_tick(cx);
                }
            }),
            // Pins, renames, added or removed subscriptions.
            cx.observe(&book, |this, _, cx| {
                this.refresh(cx);
                this.schedule_tick(cx);
            }),
        ];
        let mut this = Usage {
            store,
            book,
            root,
            dock: None,
            view: UsageView {
                provider: ProviderId::Custom("mock".into()),
                account: None,
                pinned: false,
                tokens: (0, 0),
                current_agents: false,
                quotas: None,
                meter: None,
            },
            ticker: None,
            _subs: subs,
        };
        this.view = this.compute(cx);
        this.schedule_tick(cx);
        this
    }

    fn attach_dock(&mut self, dock: Entity<Dock>, cx: &mut Context<Self>) {
        // Another chat may show another provider, with or without a meter: its own clock.
        self._subs.push(cx.observe(&dock, |this, _, cx| {
            if this.refresh(cx) {
                this.schedule_tick(cx);
            }
        }));
        self.dock = Some(dock);
        if self.refresh(cx) {
            self.schedule_tick(cx);
        }
    }

    /// Recompute what the item says; true when that changed.
    fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        let view = self.compute(cx);
        if view == self.view {
            return false;
        }
        self.view = view;
        cx.notify();
        true
    }

    /// Wake when the clock alone changes what the item says: mlcd's reset and
    /// resume times (`StoreState::next_usage_change`), demo countdowns; at
    /// least once a minute while either shows.
    fn schedule_tick(&mut self, cx: &mut Context<Self>) {
        let now = now_ms();
        let usage = self.view.meter.as_ref().and(self.store.read(cx).next_usage_change(now));
        let usage = usage.map(|at| Duration::from_millis(at.saturating_sub(now) + 20));
        let demo = self.view.quotas.and(self.book.read(cx).next_countdown_change());
        let Some(wait) = [usage, demo].into_iter().flatten().min().map(|wait| wait.min(USAGE_TICK_MAX)) else {
            self.ticker = None;
            return;
        };
        self.ticker = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                this.refresh(cx);
                this.schedule_tick(cx);
            });
        }));
    }

    /// The active chat tab's room (a pinned chat can be active without
    /// changing the selection), else the selected room.
    fn room(&self, cx: &App) -> Option<Room> {
        let chat = self.dock.as_ref().and_then(|d| d.read(cx).active_widget()).and_then(|w| w.downcast::<mlc_ui_chat::ChatWidget>());
        chat.and_then(|chat| chat.read(cx).pinned_room()).or(self.store.read(cx).selected_room)
    }

    fn compute(&self, cx: &App) -> UsageView {
        let s = self.store.read(cx);
        let room = self.room(cx);
        let book = self.book.read(cx);
        let current_agents = !book.is_demo();
        let agent = room.and_then(|r| s.agent_in_room(r));
        let wide = |n: u128| u64::try_from(n).unwrap_or(u64::MAX);
        // mlcd keeps usage: its meter, and never the demo windows beside it.
        let live = s.can_usage();
        let (provider, account, pinned, tokens, quotas) = match book.active(s.state(), room) {
            Some(plan) => {
                let (input, output) = plan.tokens(s.state());
                let quotas = if live { None } else { plan.quota() };
                (plan.provider.clone(), Some(plan.name.clone()), book.pinned.is_some(), (wide(input), wide(output)), quotas)
            }
            // No account (signed out): the provider of the chat's agent, else the default one.
            None => {
                let provider = agent
                    .map(|a| a.spec.provider.clone())
                    .or_else(|| s.prefs.preferred_provider.clone())
                    .or_else(|| mlc_ui_nav::default_provider(s, s.source_name()).parse().ok())
                    .unwrap_or_else(|| ProviderId::Custom("mock".into()));
                let tokens = s
                    .agents
                    .values()
                    .filter(|a| a.spec.provider == provider)
                    .fold((0u64, 0u64), |(i, o), a| (i.saturating_add(a.input_tokens), o.saturating_add(a.output_tokens)));
                (provider, None, false, tokens, None)
            }
        };
        let meter = Meter::of(s.state(), &provider, agent.map(|a| a.id), now_ms());
        UsageView { provider, account, pinned, tokens, current_agents, quotas, meter }
    }
}

impl Render for Usage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let (compact, tight) = breakpoints(window, t);
        let v = &self.view;
        let name = provider_label(&v.provider);
        let tint = c.accent;
        let mark = mlc_ui_kit::provider_mark::provider_mark(&v.provider.mark_key(), &name, px(18.), cx);
        let open_usage = {
            let root = self.root.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                let _ = root.update(cx, |root, cx| root.open_settings(super::settings::Page::Usage, window, cx));
            }
        };
        let ink = c.text;
        let caret = glyph(if v.pinned { icons::PIN } else { icons::CARET_UP }).text_size(px(11.));
        let row = div().flex().flex_none().items_center().gap(px(1.));
        // mlcd's meter: the provider's mark, what it says and, when the window has a number, a small bar.
        if let Some(m) = &v.meter {
            let fill = match m.tone {
                Tone::Held => c.danger,
                Tone::Warning => c.warning,
                Tone::Plain => tint,
            };
            let text = if tight { m.short.clone() } else { m.text.clone() };
            return row
                .child(
                    clickable("provider", v.tip(), tight, true, t)
                        .debug_selector(|| "status:usage".into())
                        .on_click(open_usage)
                        .child(mark)
                        .child(
                            div()
                                .min_w_0()
                                .max_w(px(if tight { 180. } else if compact { 280. } else { 360. }))
                                .truncate()
                                .text_color(if m.tone == Tone::Held { c.warning } else { ink })
                                .child(text),
                        )
                        .when_some(m.used.filter(|_| !tight), |d, used| {
                            d.child(
                                div()
                                    .debug_selector(|| "status:usage-bar".into())
                                    .ml(px(3.))
                                    .w(px(if compact { 46. } else { 62. }))
                                    .child(meter(used.clamp(0., 100.).round() as u8, fill, c.border_strong)),
                            )
                        })
                        .child(caret),
                )
                .into_any_element();
        }
        let label = v.label(tight);
        let mut row = row.child(
            clickable("provider", v.tip(), tight, true, t)
                .debug_selector(|| "status:usage".into())
                .on_click(open_usage.clone())
                .child(mark)
                .child(div().max_w(px(if tight { 88. } else { 164. })).truncate().text_color(ink).child(label))
                .child(caret)
                .when_some(v.quotas.filter(|_| !tight), |d, [session, _]| {
                    d.child(div().ml(px(3.)).w(px(if compact { 46. } else { 62. })).child(meter(session.remaining(), tint, c.border_strong)))
                }),
        );
        match v.quotas {
            Some([session, week]) => {
                let quota = |id: &'static str, short: &'static str, usage: WindowUsage, long: &str| {
                    clickable(id, format!("{} · Demo", usage.label(long)), tight, true, t)
                        .on_click(open_usage.clone())
                        .child(div().text_color(c.text_faint).child(short))
                        .child(div().font_weight(FontWeight::SEMIBOLD).text_color(ink).child(format!("{}% left", usage.remaining())))
                        .child(div().text_color(c.text_faint).child(usage.countdown()))
                };
                row = row
                    .child(quota("session-usage", "5h", session, "5 hours"))
                    .child(divider(t))
                    .child(quota("week-usage", "7d", week, "7 days"));
            }
            None if !tight => {
                let (input, output) = (format_count(v.tokens.0), format_count(v.tokens.1));
                row = row.child(
                    clickable("tokens", v.tokens_tip(), tight, true, t)
                        .on_click(open_usage)
                        .child(div().text_color(ink).child(format!("{input} in")))
                        .child(div().text_color(c.text_faint).child("·"))
                        .child(div().text_color(ink).child(format!("{output} out"))),
                );
            }
            None => {}
        }
        row.into_any_element()
    }
}

impl MalachiteRoot {
    /// What the status bar's usage item says on a wide bar and its tooltip
    /// (which is also its accessible label). For tests.
    pub fn status_usage(&self, cx: &App) -> (String, String) {
        let usage = self.monitor.usage.read(cx);
        (usage.view.shown(), usage.view.tip())
    }
}

impl MalachiteRoot {
    pub(super) fn render_status_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let s = &self.status;
        let (compact, tight) = breakpoints(window, t);
        // Tooltips would float over an open menu or dialog.
        let tips = self.popup.is_none() && self.settings.is_none() && !self.overlay.read(cx).is_open();
        let (dot, short, long): (Hsla, &str, String) = match &s.connection {
            ConnectionState::Connected if s.source == "mock" => (c.info, "Mock data", "Mock data (no daemon)".into()),
            ConnectionState::Connected => (c.success, "mlcd", "Connected to mlcd".into()),
            ConnectionState::Connecting => (c.warning, "Connecting…", "Connecting to mlcd…".into()),
            ConnectionState::Disconnected { error } => (c.danger, "Disconnected", format!("Disconnected: {error}")),
        };
        let bar = div()
            .id("status-bar")
            .role(Role::Status)
            .aria_label("Status and resources")
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(1.))
            .h(mlc_ui_system::status_bar_height(t))
            .px(px(10.))
            .text_size(t.metrics.text_xs)
            .font_weight(FontWeight::MEDIUM)
            .text_color(c.text_muted)
            .whitespace_nowrap()
            .child(
                item("connection", long, tight, tips, t)
                    .child(div().flex_none().size(px(7.)).rounded_full().bg(dot))
                    .when(!tight, |d| d.child(short)),
            )
            .child(divider(t))
            .child(self.monitor.usage.clone())
            .child(div().flex_1().min_w_0());

        // An error takes the place of the indicators on the right.
        let error = s.error.clone().map(|e| (e, true)).or_else(|| match &s.connection {
            ConnectionState::Disconnected { error } => Some((error.clone(), false)),
            _ => None,
        });
        if let Some((error, dismissible)) = error {
            let short: String = error.lines().next().unwrap_or_default().chars().take(160).collect();
            return bar
                .child(div().min_w_0().truncate().text_color(c.danger).child(short))
                .when(dismissible, |d| {
                    d.child(
                        clickable("dismiss-error", "Dismiss", tight, tips, t)
                            .text_color(c.text_faint)
                            .child(glyph(icons::CLOSE))
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss_error(cx))),
                    )
                })
                .into_any_element();
        }

        let queue_keys = keys::label(if cfg!(target_os = "macos") { "cmd-shift-o" } else { "ctrl-shift-q" });
        let count = |n: usize, what: &str| if compact { n.to_string() } else { format!("{n} {what}") };
        bar.when(s.queued > 0, |d| {
            d.child(
                clickable("queue", format!("Delivery queue · {} queued · {queue_keys}", s.queued), tight, tips, t)
                    .child(glyph(icons::PROCESS_TREE).text_color(c.accent))
                    .child(count(s.queued, "queued"))
                    .on_click(cx.listener(|this, _, w, cx| this.reveal_kind("outbox", w, cx))),
            )
        })
        .when(s.pending > 0, |d| {
            d.child(
                clickable(
                    "permissions",
                    format!("{} · Open the request waiting longest · Approvals {}", waiting_text(s.pending, s.soonest_deadline, now_ms()), keys::label("secondary-shift-a")),
                    tight,
                    tips,
                    t,
                )
                .child(glyph(icons::SHIELD).text_color(c.warning))
                .child(div().debug_selector(|| "status:waiting".into()).text_color(c.warning).child(if compact {
                    s.pending.to_string()
                } else {
                    waiting_text(s.pending, s.soonest_deadline, now_ms())
                }))
                .on_click(cx.listener(|this, _, w, cx| match this.status.oldest_pending {
                    Some(room) => this.open_room(room, w, cx),
                    None => this.reveal_kind("approvals", w, cx),
                })),
            )
        })
        .children(s.update.as_ref().map(|chip| {
            let (icon, tint) = (chip.icon(), if chip.urgent() { c.warning } else { c.accent });
            clickable("update", chip.tip(), tight, tips, t)
                .debug_selector(|| "status:update".into())
                .child(glyph(icon).text_color(tint))
                .when(!tight, |d| d.child(div().text_color(tint).child(chip.label())))
                .on_click(cx.listener(|this, _, w, cx| this.open_settings(super::settings::Page::Updates, w, cx)))
        }))
        .child(
            clickable("agents", format!("{} of {} agents online", s.agents_online, s.agents), tight, tips, t)
                .child(glyph(icons::AGENT))
                .child(count(s.agents_online, "online"))
                .on_click(cx.listener(|this, _, w, cx| this.reveal_kind("agents", w, cx))),
        )
        .when_some(s.subzero, |d, (processes, attention)| {
            let label = match (compact, attention) {
                (true, 0) => processes.to_string(),
                (true, n) => format!("{processes} · {n}"),
                (false, 0) => format!("{processes} processes"),
                (false, n) => format!("{processes} processes · {n} need you"),
            };
            d.child(
                clickable("subzero", format!("Sub-zero · {processes} supervised processes · {attention} need you"), tight, tips, t)
                    .child(glyph(icons::PULSE).when(attention > 0, |g| g.text_color(c.warning)))
                    .child(div().when(attention > 0, |l| l.text_color(c.warning)).child(label))
                    .on_click(cx.listener(|this, _, w, cx| this.show_kind("processes", w, cx))),
            )
        })
        .child(divider(t))
        .child(
            // Open or focus a terminal widget; accent while one has focus.
            clickable("terminal", format!("Open terminal · {}", keys::label("secondary-shift-t")), tight, tips, t)
                .when(self.terminal_has_focus(window, cx), |d| d.text_color(c.accent).bg(c.accent_subtle))
                .child(glyph(icons::TERMINAL))
                .when(!tight, |d| d.child("Terminal"))
                .on_click(cx.listener(|this, _, w, cx| this.show_terminal(w, cx))),
        )
        .child(divider(t))
        .child(self.monitor.telemetry.clone())
        .into_any_element()
    }

    /// Show `room`'s chat: select it, or reveal it if it already is selected.
    fn open_room(&mut self, room: Room, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).selected_room == Some(room) {
            self.reveal_room(room, window, cx);
        } else {
            self.store.update(cx, |s, cx| s.select_room(Some(room), cx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn the_waiting_count_says_when_the_next_one_decides() {
        assert_eq!(waiting_text(2, None, 1_000), "2 waiting");
        assert_eq!(waiting_text(2, Some(1_000 + 4 * 60_000), 1_000), "2 waiting · next decides in 4 min");
        assert_eq!(waiting_text(1, Some(1_000 + 59_000), 1_000), "1 waiting · next decides in 59 s");
        assert_eq!(waiting_text(1, Some(1_000), 1_000), "1 waiting · next decides now");
        // The tick: once a second in the last minute, else at the next whole minute (at most 30 s).
        assert_eq!(deadline_tick(&[], 0), Duration::from_secs(30));
        assert_eq!(deadline_tick(&[59_000], 0), Duration::from_secs(1));
        assert_eq!(deadline_tick(&[4 * 60_000 + 10_000], 0), Duration::from_secs(10));
        assert_eq!(deadline_tick(&[4 * 60_000 + 50_000, 30 * 60_000], 0), Duration::from_secs(30));
    }

    #[test]
    fn unavailable_does_not_look_like_zero() {
        let empty = Sample::default();
        assert_eq!(empty.processes_label().1, "—");
        assert_eq!(empty.memory_label(), "—");
        assert_eq!(empty.disk_label(), "—");
        assert_eq!(empty.clock(), "—");
        let sample = Sample {
            memory: Some(128 << 20),
            processes: Some((1, 0)),
            volume: Some(("Disk".into(), 15, 20)),
            time: Some(9 * 60 + 5),
        };
        assert_eq!(sample.processes_label().1, "0");
        assert_eq!(sample.memory_label(), "128 MB");
        assert_eq!(sample.disk_label(), "Disk 75%");
        assert_eq!(sample.clock(), "09:05");
        assert_eq!(size_label(3 << 29), "1.5 GB");
    }

    /// A parent that embeds the telemetry the way the root does.
    struct Host {
        telemetry: Entity<Telemetry>,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().child(self.telemetry.clone())
        }
    }

    /// A tick re-renders the telemetry only when what it shows changed, and
    /// never its parent.
    #[gpui::test]
    fn telemetry_ticks_do_not_rerender_the_parent(cx: &mut TestAppContext) {
        cx.update(mlc_ui_theme::init);
        let (host, vcx) = cx.add_window_view(|_, cx| Host { telemetry: cx.new(Telemetry::new) });
        vcx.run_until_parked();
        let telemetry = host.read_with(vcx, |h, _| h.telemetry.clone());
        let (parent, own) = (Rc::new(Cell::new(0usize)), Rc::new(Cell::new(0usize)));
        let (p, o) = (parent.clone(), own.clone());
        let _subs = vcx.update(|_, cx| (cx.observe(&host, move |_, _| p.set(p.get() + 1)), cx.observe(&telemetry, move |_, _| o.set(o.get() + 1))));

        // Several sampling periods: the sampler keeps running.
        vcx.executor().advance_clock(SAMPLE_EVERY * 3);
        vcx.run_until_parked();
        assert_eq!(parent.get(), 0);

        let base = Sample { memory: Some(64 << 20), volume: Some(("Disk".into(), 40, 100)), processes: Some((99_999, 7)), time: Some(600) };
        own.set(0);
        telemetry.update(vcx, |t, cx| t.set_sample(base.clone(), cx));
        // Jitter below what is shown: no re-render at all.
        telemetry.update(vcx, |t, cx| t.set_sample(Sample { memory: Some((64 << 20) + 4096), ..base.clone() }, cx));
        vcx.run_until_parked();
        assert_eq!(own.get(), 1);
        // The next minute: the telemetry re-renders, its parent doesn't.
        telemetry.update(vcx, |t, cx| t.set_sample(Sample { time: Some(601), ..base.clone() }, cx));
        vcx.run_until_parked();
        assert_eq!(own.get(), 2);
        assert_eq!(parent.get(), 0);
    }
}
