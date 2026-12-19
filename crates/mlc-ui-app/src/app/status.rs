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
//! Quotas (5 h / 7 d windows and their countdowns) are demo data and shown
//! only with the mock source; in daemon mode the usage item shows the real
//! token totals of the provider's agents.
mod system;

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, ElementId, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Render, Role, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, WeakEntity, Window, div, px, relative,
};
use mlc_protocol::{ProviderId, Room};
use mlc_ui_kit::{Tooltip, icons};
use mlc_ui_nav::{format_count, provider_label};
use mlc_ui_state::{AppStore, ConnectionState};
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

/// Status-bar sources beyond the store, each its own entity (see the module docs).
pub(super) struct Monitor {
    telemetry: Entity<Telemetry>,
    usage: Entity<Usage>,
}

impl Monitor {
    pub(super) fn new(window: &mut Window, cx: &mut Context<MalachiteRoot>) -> Self {
        let store = AppStore::global(cx);
        let telemetry = cx.new(Telemetry::new);
        let root = cx.entity().downgrade();
        let usage = cx.new(|cx| Usage::new(store, root, cx));
        // The dock exists already but is stored in the root after the monitor:
        // attach it once the root is built.
        cx.defer_in(window, |root, _, cx| {
            let dock = root.dock.clone();
            root.monitor.usage.update(cx, |usage, cx| usage.attach_dock(dock, cx));
        });
        Monitor { telemetry, usage }
    }

    /// Read the system telemetry now (Settings' "Refresh status").
    pub(super) fn refresh(&self, cx: &mut App) {
        self.telemetry.update(cx, |t, cx| t.sample_now(cx));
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
    /// 5 h and 7 d windows: demo subscriptions only (mock source, G6).
    quotas: Option<[WindowUsage; 2]>,
}

/// The account of the active chat's agent (or the pinned one) with its usage.
/// Its own entity: it follows the dock's active tab and the account book,
/// which the root doesn't watch.
pub(super) struct Usage {
    store: Entity<AppStore>,
    book: Entity<accounts::Accounts>,
    root: WeakEntity<MalachiteRoot>,
    dock: Option<Entity<Dock>>,
    view: UsageView,
    /// Demo countdowns: wakes when the next one changes (none on the daemon).
    ticker: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl Usage {
    fn new(store: Entity<AppStore>, root: WeakEntity<MalachiteRoot>, cx: &mut Context<Self>) -> Self {
        let book = accounts::book(cx);
        let mut seen = store.read(cx).meta_revision;
        let subs = vec![
            // Agents, selection and auth are navigation metadata: no work per streamed token.
            cx.observe(&store, move |this, store, cx| {
                let rev = store.read(cx).meta_revision;
                if rev != seen {
                    seen = rev;
                    this.refresh(cx);
                }
            }),
            // Pins, renames, added or removed subscriptions.
            cx.observe(&book, |this, _, cx| this.refresh(cx)),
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
            },
            ticker: None,
            _subs: subs,
        };
        this.view = this.compute(cx);
        this.schedule_tick(cx);
        this
    }

    fn attach_dock(&mut self, dock: Entity<Dock>, cx: &mut Context<Self>) {
        self._subs.push(cx.observe(&dock, |this, _, cx| this.refresh(cx)));
        self.dock = Some(dock);
        self.refresh(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let view = self.compute(cx);
        if view != self.view {
            self.view = view;
            cx.notify();
        }
    }

    /// Demo countdowns tick once a minute: refresh then, and only then.
    fn schedule_tick(&mut self, cx: &mut Context<Self>) {
        let Some(wait) = self.book.read(cx).next_countdown_change() else {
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

    fn compute(&self, cx: &App) -> UsageView {
        let s = self.store.read(cx);
        // The active chat tab's room (a pinned chat can be active without
        // changing the selection), else the selected room.
        let room = self
            .dock
            .as_ref()
            .and_then(|d| d.read(cx).active_widget())
            .and_then(|w| w.downcast::<mlc_ui_chat::ChatWidget>())
            .and_then(|chat| chat.read(cx).room())
            .or(s.selected_room);
        let book = self.book.read(cx);
        let current_agents = !book.is_demo();
        let plan = book.active(s.state(), room);
        let wide = |n: u128| u64::try_from(n).unwrap_or(u64::MAX);
        if let Some(plan) = plan {
            let (input, output) = plan.tokens(s.state());
            return UsageView {
                provider: plan.provider.clone(),
                account: Some(plan.name.clone()),
                pinned: book.pinned.is_some(),
                tokens: (wide(input), wide(output)),
                current_agents,
                quotas: plan.quota(),
            };
        }
        // No account (signed out): the provider of the chat's agent, else the default one.
        let provider = room
            .and_then(|r| s.agent_in_room(r))
            .map(|a| a.spec.provider.clone())
            .or_else(|| s.prefs.preferred_provider.clone())
            .or_else(|| mlc_ui_nav::default_provider(s, s.source_name()).parse().ok())
            .unwrap_or_else(|| ProviderId::Custom("mock".into()));
        let tokens = s
            .agents
            .values()
            .filter(|a| a.spec.provider == provider)
            .fold((0u64, 0u64), |(i, o), a| (i.saturating_add(a.input_tokens), o.saturating_add(a.output_tokens)));
        UsageView { provider, account: None, pinned: false, tokens, current_agents, quotas: None }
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
        let label = match (&v.account, tight) {
            (Some(account), true) => account.clone(),
            (Some(account), false) => format!("{name} · {account}"),
            (None, _) => name.clone(),
        };
        let billing = if v.provider == ProviderId::ClaudeCode { " · subscription" } else { "" };
        let (input, output) = (format_count(v.tokens.0), format_count(v.tokens.1));
        // Daemon totals cover only the agents that exist now: say so.
        let whose = if v.current_agents { format!("{name} · current agents") } else { format!("{name} agents") };
        let tokens_tip = format!("{whose} · {input} input · {output} output tokens{billing}");
        let provider_tip = match &v.quotas {
            Some(_) => format!("{label} · Usage and reset times"),
            None => format!("{label} · {tokens_tip}"),
        };
        let ink = c.text;
        let mut row = div().flex().flex_none().items_center().gap(px(1.)).child(
            clickable("provider", provider_tip, tight, true, t)
                .on_click(open_usage.clone())
                .child(mark)
                .child(div().max_w(px(if tight { 88. } else { 164. })).truncate().text_color(ink).child(label))
                .child(glyph(if v.pinned { icons::PIN } else { icons::CARET_UP }).text_size(px(11.)))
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
                row = row.child(
                    clickable("tokens", tokens_tip, tight, true, t)
                        .on_click(open_usage)
                        .child(div().text_color(ink).child(format!("{input} in")))
                        .child(div().text_color(c.text_faint).child("·"))
                        .child(div().text_color(ink).child(format!("{output} out"))),
                );
            }
            None => {}
        }
        row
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
                    format!("{} pending · Open the request waiting longest · Approvals {}", s.pending, keys::label("secondary-shift-a")),
                    tight,
                    tips,
                    t,
                )
                .child(glyph(icons::SHIELD).text_color(c.warning))
                .child(div().text_color(c.warning).child(count(s.pending, "pending")))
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
