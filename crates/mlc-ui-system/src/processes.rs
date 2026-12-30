//! `ProcessesWidget` (`"processes"`): every process sub-zero supervises.
//!
//! * The pane header says how many there are; its menu refreshes, and opens or closes all groups.
//! * A [`BudgetMeter`] (CPU cores, RAM, GPU memory budget), rendered as a
//!   cached sub-view so per-second ticks never re-render it.
//! * "Needs you": unbounded / overdue / flagged processes with Extend 10m,
//!   Acknowledge, Kill and Make daemon… (inline name editor).
//! * Then every process grouped by owner (agent names come from the store)
//!   in a virtualized `uniform_list`: argv, lifetime, time left / elapsed,
//!   memory, CPU, state, and a kill button while the pointer is on the row; the
//!   right-click menu has the rest. Owner groups collapse.
//!
//! Rows are rebuilt only when the sub-zero slice (or an agent name) changed,
//! and the widget re-renders on a clock tick only when a visible time value
//! changes (seconds are shown only for values under 10 minutes).
//!
//! # Layout
//!
//! The widget is a `container_query`: what depends on the box it is given (the table's columns,
//! whether there is room for the budget meter, how much height "Needs you" may take) is decided in
//! [`Page::build`] from the size layout hands over, in the same frame. Nothing is measured after
//! layout and fed back through `notify`, so no frame is drawn for one size with the layout of
//! another (that was the overlap while a pane or the window was resized). Every section clips
//! its own content, every table cell is one line, and `tests/layout.rs` sweeps all of it.

use crate::format::{
    TimeTone, estimate_label, format_argv, format_bytes, format_cores, fraction, lifetime_label, state_label,
    suggest_daemon_name, time_column, truncate, validate_daemon_name,
};
use crate::glyph;
use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, ClipboardItem, Context, Div, Entity, EntityId, FocusHandle, FontWeight, Hsla, MouseButton, Pixels, Point,
    ScrollHandle, SharedString, Size, Stateful, StyleRefinement, Subscription, Task, UniformListScrollHandle, WeakEntity, Window, container_query, div,
    px, relative, uniform_list,
};
use mlc_protocol::subzero::{BudgetUsage, LifetimeKind, ProcInfo, ProcKey, ProcOwner, ProcState};
use mlc_protocol::{AgentId, now_ms};
use mlc_ui_kit::panel::{self, GAP, INSET};
use mlc_ui_kit::{
    Button, ButtonSize, ButtonVariant, IconButton, InputEvent, Label, ListScrollbar, Menu, ScrollArea, ScrollExt, TextInput, Tooltip,
    UniformListScrollExt, icons,
};
use mlc_ui_state::{AppStore, AttentionReason, StoreState, SubzeroLink};
use mlc_ui_theme::{ActiveTheme, Theme, color_for};
use mlc_ui_workspace::{MenuChoice, MenuGroup, Widget, WidgetControls};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::time::Duration;

/// Minimum height of one row of the virtualized process list (owner headers too); rows
/// grow with larger text but always share one height.
pub const ROW_HEIGHT: f32 = 32.;
/// Height of the cached budget meter.
pub const METER_HEIGHT: f32 = 56.;
/// "Extend" pushes a deadline out by this much.
pub const EXTEND_BY: Duration = Duration::from_secs(10 * 60);
/// Max argv characters shown in a row.
const ARGV_CHARS: usize = 96;

// ───────────────────────────── model (pure) ─────────────────────────────

/// One row of the process list.
#[derive(Clone, Debug, PartialEq)]
pub enum ProcRow {
    /// Owner group header.
    Owner { owner: ProcOwner, label: String, procs: usize, cpu_cores: f32, mem_bytes: u64, collapsed: bool },
    Proc(ProcInfo),
}

/// One card of the "Needs you" section.
#[derive(Clone, Debug, PartialEq)]
pub struct AttentionItem {
    pub proc: ProcInfo,
    pub owner_label: String,
    pub reason: AttentionReason,
}

/// Flatten the slice into list rows (headers + processes of expanded groups).
/// `collapsed` holds owner tags ([`ProcOwner::tag`]).
pub fn process_rows(state: &StoreState, collapsed: &BTreeSet<String>) -> Vec<ProcRow> {
    let mut rows = Vec::new();
    for (owner, procs) in state.subzero.by_owner() {
        let is_collapsed = collapsed.contains(&owner.tag());
        rows.push(ProcRow::Owner {
            label: state.owner_name(&owner),
            procs: procs.len(),
            cpu_cores: procs.iter().map(|p| p.cpu_cores).sum(),
            mem_bytes: procs.iter().map(|p| p.mem_bytes).sum(),
            collapsed: is_collapsed,
            owner,
        });
        if !is_collapsed {
            rows.extend(procs.into_iter().map(|p| ProcRow::Proc(p.clone())));
        }
    }
    rows
}

/// The "Needs you" items, in [`mlc_ui_state::SubzeroState::attention`] order.
pub fn attention_items(state: &StoreState) -> Vec<AttentionItem> {
    let z = &state.subzero;
    z.attention()
        .into_iter()
        .filter_map(|p| {
            Some(AttentionItem { reason: z.attention_reason(p)?, owner_label: state.owner_name(&p.owner), proc: p.clone() })
        })
        .collect()
}

/// Order-independent fingerprint of agent names (owner labels depend on them).
fn agent_names_fingerprint(state: &StoreState) -> u64 {
    state.agents.values().fold(0u64, |acc, a| {
        let mut h = DefaultHasher::new();
        (a.id, &a.spec.name).hash(&mut h);
        acc ^ h.finish()
    })
}

/// `now / 1s` while any visible time shows seconds, else `now / 1min`.
fn display_epoch(rows: &[ProcRow], attention: &[AttentionItem], now: u64) -> u64 {
    let seconds = rows.iter().any(|r| matches!(r, ProcRow::Proc(p) if time_column(p, now).2))
        || attention.iter().any(|a| time_column(&a.proc, now).2);
    if seconds { now / 1000 } else { now / 60_000 + (1 << 62) }
}

fn tone_color(tone: &TimeTone, t: &Theme) -> Hsla {
    match tone {
        TimeTone::Normal => t.colors.text_muted,
        TimeTone::Warning => t.colors.warning,
        TimeTone::Danger => t.colors.danger,
    }
}

fn state_color(s: &ProcState, t: &Theme) -> Hsla {
    match s {
        ProcState::Running => t.colors.success,
        ProcState::Deprioritized => t.colors.info,
        ProcState::Overdue => t.colors.danger,
        ProcState::Terminating => t.colors.warning,
        ProcState::Exited { .. } => t.colors.text_faint,
    }
}

fn key_id(prefix: &str, key: ProcKey) -> SharedString { SharedString::from(format!("{prefix}-{}-{}", key.pid, key.start_us)) }

/// Glyph of an owner group.
fn owner_glyph(owner: &ProcOwner) -> &'static str {
    match owner {
        ProcOwner::Agent(_) => icons::AGENT,
        ProcOwner::Daemon(_) => icons::DAEMON,
        ProcOwner::SubZero => icons::SHIELD,
        ProcOwner::Ui => icons::LAYOUT,
        ProcOwner::Cli => icons::TERMINAL,
        ProcOwner::Other(_) => icons::TOOL,
    }
}

/// Row height at the theme's text size (never below [`ROW_HEIGHT`]).
fn row_height(t: &Theme) -> Pixels { px(ROW_HEIGHT).max(t.metrics.text_sm + px(19.)) }

/// Height of the table's column header at the theme's text size.
fn colhead_height(t: &Theme) -> Pixels { px(24.).max(t.metrics.text_xs + px(10.)) }

// ───────────────────────────── table columns ─────────────────────────────

// Column widths in px at text size 12 (scaled up with larger text).
const W_DOT: f32 = 10.;
const W_LIFETIME: f32 = 72.;
const W_TIME: f32 = 96.;
const W_MEM: f32 = 64.;
const W_CPU: f32 = 44.;
const W_STATE: f32 = 76.;
const W_KILL: f32 = 24.;
/// The command column never gets narrower than this to make room for optional columns.
const MIN_COMMAND: f32 = 140.;
/// Below this the time column gives way too (only a few characters of the command would show).
const TINY_COMMAND: f32 = 64.;
const COL_GAP: f32 = 8.;
/// Left inset of the list rows (the right one is the scrollbar's [`INSET`]).
const LIST_LEFT: f32 = 12.;
/// Inner padding of a row (its hover background).
const ROW_PAD: f32 = 6.;

/// Which optional columns the process table shows. They are dropped (lifetime first,
/// CPU last, then the time) when the list is too narrow to show them beside a readable
/// command; the row tooltip always has everything.
///
/// The set is a pure function of the width the layout gave the widget ([`Columns::fit`]),
/// evaluated in the same frame by a `container_query`, so no frame ever draws rows with the
/// columns of another width.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Columns {
    lifetime: bool,
    state: bool,
    mem: bool,
    cpu: bool,
    /// The time column goes only when the command would be left with less than [`TINY_COMMAND`].
    time: bool,
    /// Text-size scale of the fixed widths.
    scale: f32,
}

impl Columns {
    const ALL: Columns = Columns { lifetime: true, state: true, mem: true, cpu: true, time: true, scale: 1. };

    /// The columns that fit a list `width` px wide at text size `text_xs`.
    fn fit(width: f32, text_xs: f32) -> Self {
        let scale = (text_xs / 12.).max(1.);
        let all = Columns { scale, ..Self::ALL };
        let candidates = [
            all,
            Columns { lifetime: false, ..all },
            Columns { lifetime: false, state: false, ..all },
            Columns { lifetime: false, state: false, mem: false, ..all },
        ];
        let narrowest = Columns { lifetime: false, state: false, mem: false, cpu: false, ..all };
        candidates.into_iter().find(|c| c.needed() <= width).unwrap_or(Columns {
            // Even the time alone leaves a command a few characters wide: the time goes too.
            time: narrowest.needed_with(TINY_COMMAND) <= width,
            ..narrowest
        })
    }

    /// Width a row needs to show these columns with the minimum command width.
    fn needed(&self) -> f32 { self.needed_with(MIN_COMMAND) }

    /// Width a row needs to show these columns beside a command `command` px wide.
    fn needed_with(&self, command: f32) -> f32 {
        let optional =
            [(self.lifetime, W_LIFETIME), (self.state, W_STATE), (self.mem, W_MEM), (self.cpu, W_CPU), (self.time, W_TIME)];
        let shown = optional.iter().filter(|(on, _)| *on);
        let n = 3 + shown.clone().count();
        let widths = W_DOT + command + W_KILL + shown.map(|(_, w)| w).sum::<f32>();
        LIST_LEFT + INSET + ROW_PAD * 2. + widths * self.scale + COL_GAP * (n - 1) as f32
    }

    fn w(&self, base: f32) -> Pixels { px(base * self.scale) }
}

// ───────────────────────────── budget meter ─────────────────────────────

/// CPU / RAM / GPU-memory meter. A separate entity so the process widget
/// can embed it with `AnyView::cached`: it re-renders only when the budget
/// (or the usage totals) change.
pub struct BudgetMeter {
    store: Entity<AppStore>,
    snapshot: (Option<BudgetUsage>, f32, u64),
    _sub: Subscription,
}

impl BudgetMeter {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let snapshot = Self::snapshot_of(store.read(cx));
        let sub = cx.observe(&store, |this, store, cx| {
            let snap = Self::snapshot_of(store.read(cx));
            if snap != this.snapshot {
                this.snapshot = snap;
                cx.notify();
            }
        });
        Self { store, snapshot, _sub: sub }
    }

    fn snapshot_of(s: &StoreState) -> (Option<BudgetUsage>, f32, u64) {
        let (cpu, mem) = s.subzero.usage();
        (s.subzero.budget.clone(), cpu, mem)
    }

    pub fn store(&self) -> &Entity<AppStore> { &self.store }
}

fn meter(key: &'static str, label: &'static str, value: String, frac: Option<f32>, t: &Theme) -> impl IntoElement {
    let c = &t.colors;
    let color = match frac {
        Some(f) if f >= 0.95 => c.danger,
        Some(f) if f >= 0.8 => c.warning,
        _ => c.accent,
    };
    div()
        .debug_selector(move || format!("sz-meter-{key}"))
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(t.metrics.text_xs)
                .child(
                    // Shrinks (and ends in an ellipsis) before it can spill out of its column.
                    div()
                        .debug_selector(move || format!("sz-meter-{key}-label"))
                        .min_w_0()
                        .truncate()
                        .text_color(c.text_muted)
                        .font_weight(FontWeight::MEDIUM)
                        .child(label),
                )
                .child(
                    div()
                        .debug_selector(move || format!("sz-meter-{key}-value"))
                        .flex_1()
                        .min_w_0()
                        .text_right()
                        .text_color(c.text_faint)
                        .truncate()
                        .child(value),
                ),
        )
        .child(
            div()
                .debug_selector(move || format!("sz-meter-{key}-bar"))
                .h(px(5.))
                .w_full()
                .rounded_full()
                .bg(c.border)
                .when_some(frac, |d, f| d.child(div().h_full().w(relative(f)).rounded_full().bg(color))),
        )
}

impl Render for BudgetMeter {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let (budget, cpu, mem) = &self.snapshot;
        let row = div()
            .id("sz-budget")
            .debug_selector(|| "sz-budget".into())
            .role(gpui::Role::Group)
            .aria_label("Resource budget")
            .size_full()
            .flex()
            .items_center()
            .gap(px(16.))
            .px(px(12.))
            .rounded(t.metrics.radius)
            .bg(t.colors.code_bg)
            .font_family(t.fonts.ui.clone());
        match budget {
            Some(b) => row
                .child(meter(
                    "cpu",
                    "CPU",
                    format!("{} / {} cores", format_cores(*cpu), format_cores(b.budget.cpu_cores)),
                    Some(fraction(*cpu as f64, b.budget.cpu_cores as f64)),
                    &t,
                ))
                .child(meter(
                    "ram",
                    "RAM",
                    format!("{} / {}", format_bytes(*mem), format_bytes(b.budget.mem_bytes)),
                    Some(fraction(*mem as f64, b.budget.mem_bytes as f64)),
                    &t,
                ))
                .child(meter(
                    "gpu",
                    "GPU memory",
                    format!("budget {} (counted in RAM)", format_bytes(b.budget.gpu_mem_bytes)),
                    None,
                    &t,
                )),
            None => row.child(Label::faint("No budget reported yet.").small()),
        }
    }
}

// ───────────────────────────── the widget ─────────────────────────────

struct PromoteEditor {
    key: ProcKey,
    input: Entity<TextInput>,
    error: Option<String>,
    busy: bool,
    _sub: Subscription,
}

pub struct ProcessesWidget {
    store: Entity<AppStore>,
    meter: Entity<BudgetMeter>,
    rows: Rc<Vec<ProcRow>>,
    attention: Vec<AttentionItem>,
    link: SubzeroLink,
    collapsed: BTreeSet<String>,
    /// (sub-zero revision, agent-name fingerprint) the rows were built from.
    built_from: (u64, u64),
    epoch: u64,
    promote: Option<PromoteEditor>,
    /// The right-click menu of a row, and where it is.
    menu: Option<(ProcKey, Point<Pixels>)>,
    scroll: UniformListScrollHandle,
    /// Of the "Needs you" cards. Both live here so that the widget keeps its place when the dock draws it somewhere else
    /// in the tree (when it fills the dock, and back).
    attention_scroll: ScrollHandle,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
    _tick: Task<()>,
}

impl ProcessesWidget {
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let collapsed: BTreeSet<String> = state
            .get("collapsed")
            .and_then(Value::as_array)
            .map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let meter = cx.new(BudgetMeter::new);
        let subs = vec![cx.observe(&store, |this, _, cx| this.sync(false, cx))];
        let tick = cx.spawn(async move |this: WeakEntity<Self>, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |w, cx| w.on_tick(cx)).is_err() {
                    break;
                }
            }
        });
        let mut w = Self {
            store,
            meter,
            rows: Rc::new(Vec::new()),
            attention: Vec::new(),
            link: SubzeroLink::Unknown,
            collapsed,
            built_from: (u64::MAX, 0),
            epoch: 0,
            promote: None,
            menu: None,
            scroll: UniformListScrollHandle::new(),
            attention_scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _subs: subs,
            _tick: tick,
        };
        w.sync(true, cx);
        w
    }

    /// Rebuild rows when the slice or agent names changed; notify only on change.
    fn sync(&mut self, force: bool, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        let key = (s.subzero.revision, agent_names_fingerprint(s));
        if !force && key == self.built_from {
            return;
        }
        self.built_from = key;
        let rows = process_rows(s, &self.collapsed);
        let attention = attention_items(s);
        let link = s.subzero.link.clone();
        // Close the promote editor when its process went away.
        let promote_gone = self.promote.as_ref().is_some_and(|p| s.subzero.proc(p.key).is_none());
        let changed = force || *self.rows != rows || self.attention != attention || self.link != link || promote_gone;
        if promote_gone {
            self.promote = None;
        }
        if changed {
            if attention.is_empty() {
                // The section goes: the next one starts at its title.
                self.attention_scroll.set_offset(Point::default());
            }
            self.rows = Rc::new(rows);
            self.attention = attention;
            self.link = link;
            self.epoch = display_epoch(&self.rows, &self.attention, now_ms());
            cx.notify();
        }
    }

    fn on_tick(&mut self, cx: &mut Context<Self>) {
        let epoch = display_epoch(&self.rows, &self.attention, now_ms());
        if epoch != self.epoch {
            self.epoch = epoch;
            cx.notify();
        }
    }

    /// Rows currently listed (headers + processes).
    pub fn rows(&self) -> &[ProcRow] { &self.rows }

    /// Items of the "Needs you" section.
    pub fn attention(&self) -> &[AttentionItem] { &self.attention }

    pub fn budget_meter(&self) -> &Entity<BudgetMeter> { &self.meter }

    pub fn toggle_group(&mut self, owner: &ProcOwner, cx: &mut Context<Self>) {
        let tag = owner.tag();
        if !self.collapsed.remove(&tag) {
            self.collapsed.insert(tag);
        }
        self.sync(true, cx);
    }

    fn collapse_all(&mut self, collapse: bool, cx: &mut Context<Self>) {
        self.collapsed.clear();
        if collapse {
            let owners = self.rows.iter().filter_map(|r| if let ProcRow::Owner { owner, .. } = r { Some(owner.tag()) } else { None });
            self.collapsed.extend(owners);
        }
        self.sync(true, cx);
    }

    fn open_menu(&mut self, key: ProcKey, pos: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = Some((key, pos));
        cx.notify();
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    /// The right-click menu of a process (gone with it): what its "Needs you" card has, for every row.
    fn row_menu(&self, cx: &mut Context<Self>) -> Option<Div> {
        let (key, pos) = self.menu?;
        let command = format_argv(&self.store.read(cx).subzero.proc(key)?.argv, usize::MAX);
        let flagged = self.attention.iter().any(|a| a.proc.key == key);
        let act = |f: fn(&mut Self, ProcKey, &mut Window, &mut Context<Self>)| {
            cx.listener(move |this: &mut Self, _: &gpui::ClickEvent, window: &mut Window, cx: &mut Context<Self>| {
                this.close_menu(cx);
                f(this, key, window, cx);
            })
        };
        let copy = cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
            this.close_menu(cx);
            cx.write_to_clipboard(ClipboardItem::new_string(command.clone()));
        });
        let mut menu = Menu::new("sz-row-menu")
            .min_width(px(200.))
            .on_dismiss(cx.listener(|this, _, _, cx| this.close_menu(cx)))
            .item_with(Some(icons::COPY.into()), "Copy command", None, copy)
            .item_with(
                Some(icons::CLOCK.into()),
                "Extend 10 minutes",
                None,
                act(|this, key, _, cx| this.store.update(cx, |s, cx| s.sz_extend(key, EXTEND_BY, cx)).detach()),
            );
        if flagged {
            menu = menu
                .item_with(
                    Some(icons::CHECK.into()),
                    "Let it run",
                    None,
                    act(|this, key, _, cx| this.store.update(cx, |s, cx| s.sz_ack(key, cx)).detach()),
                )
                .item_with(Some(icons::DAEMON.into()), "Make daemon…", None, act(|this, key, window, cx| this.begin_promote(key, window, cx)));
        }
        let kill = act(|this, key, _, cx| this.store.update(cx, |s, cx| s.sz_kill(key, cx)).detach());
        Some(panel::over(menu.separator().danger_item("Kill", kill), pos))
    }

    /// Open the inline "Make daemon…" editor for `key`.
    pub fn begin_promote(&mut self, key: ProcKey, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.store.read(cx).subzero.proc(key) else { return };
        let suggestion = suggest_daemon_name(p);
        let input = cx.new(|cx| TextInput::single_line(cx).with_text(suggestion).placeholder("daemon-name").mono(true));
        let sub = cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev {
            InputEvent::Submit(_) => this.submit_promote(cx),
            InputEvent::Changed => {
                if let Some(p) = this.promote.as_mut()
                    && p.error.take().is_some()
                {
                    cx.notify();
                }
            }
        });
        input.update(cx, |i, cx| i.select_all_text(cx));
        input.update(cx, |i, cx| i.focus(window, cx));
        self.promote = Some(PromoteEditor { key, input, error: None, busy: false, _sub: sub });
        cx.notify();
    }

    pub fn cancel_promote(&mut self, cx: &mut Context<Self>) {
        if self.promote.take().is_some() {
            cx.notify();
        }
    }

    /// The process the "Make daemon…" editor is open for.
    pub fn promoting(&self) -> Option<ProcKey> { self.promote.as_ref().map(|p| p.key) }

    pub fn submit_promote(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.promote.as_mut() else { return };
        if p.busy {
            return;
        }
        let name = p.input.read(cx).text().trim().to_string();
        if let Err(e) = validate_daemon_name(&name) {
            p.error = Some(e.to_string());
            cx.notify();
            return;
        }
        p.busy = true;
        let key = p.key;
        let task = self.store.update(cx, |s, cx| s.sz_promote(key, name, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |w, cx| {
                match res {
                    Ok(_) => w.promote = None,
                    Err(e) => {
                        if let Some(p) = w.promote.as_mut() {
                            p.busy = false;
                            p.error = Some(e);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_banner(&self, t: &Theme) -> Option<AnyElement> {
        let c = &t.colors;
        let (title, detail, color) = match &self.link {
            SubzeroLink::Connected => return None,
            SubzeroLink::Unknown => ("Connecting to sub-zero…".to_string(), None, c.text_muted),
            SubzeroLink::Unavailable(reason) => ("sub-zero not connected".to_string(), Some(reason.clone()), c.warning),
        };
        let store = self.store.clone();
        Some(
            div()
                .id("sz-link")
                .debug_selector(|| "sz-banner".into())
                .flex()
                .flex_none()
                .items_center()
                .gap(px(10.))
                .pl(px(12.))
                .pr(px(6.))
                .py(px(8.))
                .rounded(t.metrics.radius)
                .border_1()
                .border_color(color.opacity(0.35))
                .bg(color.opacity(0.08))
                .role(gpui::Role::Alert)
                .child(glyph(icons::WARNING, px(16.)).text_color(color))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(div().font_weight(FontWeight::SEMIBOLD).text_color(color).child(title))
                        .when_some(detail, |d, r| {
                            d.child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).truncate().child(r))
                        }),
                )
                .child(
                    Button::subtle("sz-retry", "Try again")
                        .icon(icons::REFRESH)
                        .size(ButtonSize::Sm)
                        .on_click(move |_, _, cx| store.update(cx, |s, cx| s.refresh_subzero(cx)).detach()),
                )
                .into_any_element(),
        )
    }

    /// The "Needs you" section: title and one card per item, scrolling in the height it gets. It is built
    /// without a height rule: the page gives it one ([`Page::build`]), since how much room it may take
    /// depends on the height of the whole widget.
    fn render_attention(&self, t: &Theme, now: u64, cx: &mut Context<Self>) -> Option<ScrollArea> {
        if self.attention.is_empty() {
            return None;
        }
        let c = &t.colors;
        let cards: Vec<AnyElement> =
            self.attention.iter().enumerate().map(|(ix, item)| self.render_attention_card(ix, item, t, now, cx)).collect();
        Some(
            div()
                .debug_selector(|| "sz-attention".into())
                .flex()
                .flex_col()
                .gap(px(12.))
                .px(px(INSET))
                .pb(px(GAP))
                .scroll_y("sz-needs-you")
                .track_scroll(&self.attention_scroll)
                .role(gpui::Role::Group)
                .aria_label(format!("{} processes need you", self.attention.len()))
                .child(
                    div()
                        .debug_selector(|| "sz-att-title".into())
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(6.))
                        .text_size(t.metrics.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c.warning)
                        .child(glyph(icons::WARNING, px(16.)))
                        .child(format!("Needs you ({})", self.attention.len())),
                )
                .children(cards),
        )
    }

    fn render_attention_card(&self, ix: usize, item: &AttentionItem, t: &Theme, now: u64, cx: &mut Context<Self>) -> AnyElement {
        let c = &t.colors;
        let p = &item.proc;
        let key = p.key;
        let (time, tone, _) = time_column(p, now);
        let why = match item.reason {
            AttentionReason::Overdue => format!("Overdue ({}) · {}", time, estimate_label(&p.estimate)),
            AttentionReason::Unbounded => format!("No predictable end · running {time} · never auto-closed"),
            AttentionReason::Flagged => format!("Flagged by sub-zero · {time}"),
        };
        let accent = if item.reason == AttentionReason::Overdue { c.danger } else { c.warning };
        let store = self.store.clone();
        let (s1, s2, s3) = (store.clone(), store.clone(), store);
        let editor = self.promote.as_ref().filter(|e| e.key == key);
        let command = format_argv(&p.argv, usize::MAX);
        let shown = truncate(&command, ARGV_CHARS);
        div()
            .id(key_id("sz-att", key))
            .debug_selector(move || format!("sz-att-card-{ix}"))
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(8.))
            .when(ix > 0, |d| d.pt(px(12.)).border_t_1().border_color(c.border))
            .child(
                div()
                    .debug_selector(move || format!("sz-att-head-{ix}"))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_none().size(px(8.)).rounded_full().bg(accent))
                    .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(item.owner_label.clone()))
                    .child(div().flex_none().text_size(t.metrics.text_xs).text_color(tone_color(&tone, t)).child(time.clone())),
            )
            .child(div().debug_selector(move || format!("sz-att-why-{ix}")).text_size(t.metrics.text_sm).text_color(c.text_muted).child(why))
            .child(
                div()
                    .debug_selector(move || format!("sz-att-cmd-{ix}"))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .pl(px(10.))
                    .pr(px(4.))
                    .py(px(4.))
                    .rounded(t.metrics.radius_sm)
                    .bg(c.code_bg)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(t.fonts.mono.clone())
                            .text_size(t.metrics.text_sm)
                            .text_color(c.code_text)
                            .child(shown),
                    )
                    .child(
                        IconButton::new(key_id("sz-copy", key), icons::COPY)
                            .size(ButtonSize::Sm)
                            .tooltip("Copy command")
                            .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(command.clone()))),
                    ),
            )
            .child(match editor {
                Some(e) => self.render_promote_editor(e, t, cx),
                None => div()
                    .debug_selector(move || format!("sz-att-actions-{ix}"))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        Button::subtle(key_id("sz-extend", key), "Extend 10m")
                            .icon(icons::CLOCK)
                            .size(ButtonSize::Sm)
                            .tooltip("Push the deadline out by 10 minutes")
                            .on_click(move |_, _, cx| s1.update(cx, |s, cx| s.sz_extend(key, EXTEND_BY, cx)).detach()),
                    )
                    .child(
                        Button::ghost(key_id("sz-ack", key), "Acknowledge")
                            .size(ButtonSize::Sm)
                            .tooltip("Let it run; stop flagging it")
                            .on_click(move |_, _, cx| s2.update(cx, |s, cx| s.sz_ack(key, cx)).detach()),
                    )
                    .child(
                        Button::ghost(key_id("sz-promote", key), "Make daemon…")
                            .size(ButtonSize::Sm)
                            .tooltip("Write a bash daemon that runs this command (not enabled)")
                            .on_click(cx.listener(move |w, _, window, cx| w.begin_promote(key, window, cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        div().flex_none().debug_selector(move || format!("sz-kill-att-{}", key.pid)).child(
                            Button::danger(key_id("sz-kill-att", key), "Kill")
                                .icon(icons::STOP)
                                .size(ButtonSize::Sm)
                                .tooltip("SIGTERM the process group, then SIGKILL")
                                .on_click(move |_, _, cx| s3.update(cx, |s, cx| s.sz_kill(key, cx)).detach()),
                        ),
                    )
                    .into_any_element(),
            })
            .into_any_element()
    }

    fn render_promote_editor(&self, e: &PromoteEditor, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let c = &t.colors;
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().flex_none().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs).text_color(c.text_muted).child("daemons/"))
                    .child(div().flex_1().min_w_0().child(e.input.clone()))
                    .child(div().flex_none().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs).text_color(c.text_muted).child(".bash")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(match &e.error {
                        Some(err) => div().flex_1().min_w_0().text_size(t.metrics.text_xs).text_color(c.danger).child(mlc_ui_kit::select::words("promote-error", err.clone())),
                        None => div()
                            .flex_1()
                            .min_w_0()
                            .text_size(t.metrics.text_xs)
                            .text_color(c.text_faint)
                            .child("The daemon is written but not enabled; enable it in Daemons."),
                    })
                    .child(
                        Button::ghost("sz-promote-cancel", "Cancel")
                            .size(ButtonSize::Sm)
                            .on_click(cx.listener(|w, _, _, cx| w.cancel_promote(cx))),
                    )
                    .child(
                        Button::primary("sz-promote-create", if e.busy { "Creating…" } else { "Create" })
                            .size(ButtonSize::Sm)
                            .disabled(e.busy)
                            .on_click(cx.listener(|w, _, _, cx| w.submit_promote(cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_column_header(cols: Columns, t: &Theme) -> impl IntoElement {
        let c = &t.colors;
        let head = |w: f32, selector: &'static str| div().flex_none().w(cols.w(w)).debug_selector(move || selector.into());
        div()
            .debug_selector(|| "sz-colhead".into())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(COL_GAP))
            .h(colhead_height(t))
            .pl(px(LIST_LEFT + ROW_PAD))
            .pr(px(INSET + ROW_PAD))
            .text_size(t.metrics.text_xs)
            .font_weight(FontWeight::MEDIUM)
            .text_color(c.text_faint)
            .child(div().debug_selector(|| "sz-col-dot".into()).flex_none().w(cols.w(W_DOT)))
            .child(div().debug_selector(|| "sz-col-command".into()).flex_1().min_w_0().truncate().child("Command"))
            .when(cols.lifetime, |d| d.child(head(W_LIFETIME, "sz-col-lifetime").child("Lifetime")))
            .when(cols.time, |d| d.child(head(W_TIME, "sz-col-time").child("Time")))
            .when(cols.mem, |d| d.child(head(W_MEM, "sz-col-mem").text_right().child("Memory")))
            .when(cols.cpu, |d| d.child(head(W_CPU, "sz-col-cpu").text_right().child("CPU")))
            .when(cols.state, |d| d.child(head(W_STATE, "sz-col-state").child("State")))
            .child(div().debug_selector(|| "sz-col-kill".into()).flex_none().w(cols.w(W_KILL)))
    }

    fn render_empty(cx: &App) -> AnyElement {
        let detail = "What Malachite and its agents start shows up here until it ends, with what it uses and a way to stop it.";
        div()
            .debug_selector(|| "sz-empty".into())
            .flex_shrink(1.)
            .min_h_0()
            .overflow_hidden()
            .child(panel::empty(icons::PROCESSES, "Nothing is running", detail, cx))
            .into_any_element()
    }
}

/// Render rows `range` of the list (called by `uniform_list`).
fn render_rows(
    rows: &[ProcRow],
    range: std::ops::Range<usize>,
    cols: Columns,
    store: &Entity<AppStore>,
    this: &WeakEntity<ProcessesWidget>,
    now: u64,
    cx: &mut App,
) -> Vec<AnyElement> {
    let t = cx.theme().clone();
    let c = &t.colors;
    let height = row_height(&t);
    let start = range.start.min(rows.len());
    let end = range.end.min(rows.len());
    // Every row: the list's left inset, the scrollbar's inset on the right, and a rounded
    // hover background inside.
    let frame = |ix: usize| {
        div().debug_selector(move || format!("sz-row-{ix}")).flex().items_center().w_full().h(height).pl(px(LIST_LEFT)).pr(px(INSET))
    };
    // A cell is one line of fixed width: text that does not fit ends in an ellipsis. It never wraps
    // (a taller cell would spill into the next row: the list assumes every row is as tall as the first).
    let cell = |w: f32, ix: usize, name: &'static str| {
        div().debug_selector(move || format!("sz-cell-{ix}-{name}")).flex_none().w(cols.w(w)).text_size(t.metrics.text_xs).truncate()
    };
    rows[start..end]
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let ix = start + i;
            match row {
                ProcRow::Owner { owner, label, procs, cpu_cores, mem_bytes, collapsed } => {
                    let this = this.clone();
                    let owner2 = owner.clone();
                    let tint = match owner {
                        ProcOwner::Agent(_) => color_for(label),
                        _ => c.text_muted,
                    };
                    let noun = if *procs == 1 { "process" } else { "processes" };
                    frame(ix)
                        .child(
                            div()
                                .id(("sz-group", ix))
                                .debug_selector(move || format!("sz-group-{ix}"))
                                .role(gpui::Role::Button)
                                .aria_label(format!("{label}, {procs} {noun}"))
                                .aria_expanded(!*collapsed)
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .items_center()
                                .gap(px(COL_GAP))
                                .px(px(ROW_PAD))
                                .rounded(t.metrics.radius_sm)
                                .cursor_pointer()
                                .hover(|s| s.bg(c.hover))
                                .on_click(move |_, _, cx| {
                                    let _ = this.update(cx, |w, cx| w.toggle_group(&owner2, cx));
                                })
                                .child(
                                    div()
                                        .debug_selector(move || format!("sz-cell-{ix}-dot"))
                                        .flex_none()
                                        .w(cols.w(W_DOT))
                                        .text_color(c.text_faint)
                                        .child(glyph(if *collapsed { icons::CARET_RIGHT } else { icons::CARET_DOWN }, px(12.))),
                                )
                                .child(
                                    div()
                                        .debug_selector(move || format!("sz-cell-{ix}-command"))
                                        .flex()
                                        .flex_1()
                                        .min_w_0()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(glyph(owner_glyph(owner), px(16.)).text_color(tint))
                                        .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(label.clone()))
                                        .child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_faint).child(format!("{procs}"))),
                                )
                                .when(cols.mem, |d| {
                                    d.child(cell(W_MEM, ix, "mem").text_right().text_color(c.text_muted).child(format_bytes(*mem_bytes)))
                                })
                                .when(cols.cpu, |d| {
                                    d.child(cell(W_CPU, ix, "cpu").text_right().text_color(c.text_muted).child(format_cores(*cpu_cores)))
                                })
                                .when(cols.state, |d| d.child(cell(W_STATE, ix, "state")))
                                .child(cell(W_KILL, ix, "kill")),
                        )
                        .into_any_element()
                }
                ProcRow::Proc(p) => {
                    let (time, tone, _) = time_column(p, now);
                    let key = p.key;
                    let store = store.clone();
                    let this = this.clone();
                    let group = SharedString::from(format!("sz-proc-{ix}"));
                    let argv = format_argv(&p.argv, ARGV_CHARS);
                    let unbounded = p.lifetime == LifetimeKind::Unbounded;
                    let details = format!(
                        "{}\n{} · {} · {} · {} · {} cores",
                        format_argv(&p.argv, ARGV_CHARS * 4),
                        state_label(&p.state),
                        lifetime_label(p.lifetime),
                        time,
                        format_bytes(p.mem_bytes),
                        format_cores(p.cpu_cores)
                    );
                    frame(ix)
                        .child(
                            div()
                                .id(key_id("sz-row", key))
                                .debug_selector(move || format!("sz-rowbox-{ix}"))
                                .group(group.clone())
                                .on_mouse_down(MouseButton::Right, move |ev, _, cx| {
                                    cx.stop_propagation();
                                    let _ = this.update(cx, |w, cx| w.open_menu(key, ev.position, cx));
                                })
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .items_center()
                                .gap(px(COL_GAP))
                                .px(px(ROW_PAD))
                                .rounded(t.metrics.radius_sm)
                                .hover(|s| s.bg(c.hover))
                                .tooltip(Tooltip::text(details))
                                .child(
                                    div()
                                        .debug_selector(move || format!("sz-cell-{ix}-dot"))
                                        .flex_none()
                                        .w(cols.w(W_DOT))
                                        .flex()
                                        .justify_center()
                                        .child(div().size(px(7.)).rounded_full().bg(state_color(&p.state, &t))),
                                )
                                .child(
                                    div()
                                        .debug_selector(move || format!("sz-cell-{ix}-command"))
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(t.fonts.mono.clone())
                                        .text_size(t.metrics.text_xs)
                                        .child(argv),
                                )
                                .when(cols.lifetime, |d| {
                                    d.child(
                                        cell(W_LIFETIME, ix, "lifetime")
                                            .text_color(if unbounded { c.warning } else { c.text_faint })
                                            .child(lifetime_label(p.lifetime)),
                                    )
                                })
                                .when(cols.time, |d| d.child(cell(W_TIME, ix, "time").text_color(tone_color(&tone, &t)).child(time)))
                                .when(cols.mem, |d| {
                                    d.child(cell(W_MEM, ix, "mem").text_right().text_color(c.text_muted).child(format_bytes(p.mem_bytes)))
                                })
                                .when(cols.cpu, |d| {
                                    d.child(cell(W_CPU, ix, "cpu").text_right().text_color(c.text_muted).child(format_cores(p.cpu_cores)))
                                })
                                .when(cols.state, |d| {
                                    d.child(cell(W_STATE, ix, "state").text_color(state_color(&p.state, &t)).truncate().child(state_label(&p.state)))
                                })
                                .child(
                                    div().debug_selector(move || format!("sz-cell-{ix}-kill")).flex_none().w(cols.w(W_KILL)).child(
                                        panel::row_actions(group, false).child(
                                            IconButton::new(key_id("sz-kill", key), icons::STOP)
                                                .variant(ButtonVariant::Ghost)
                                                .size(ButtonSize::Xs)
                                                .tooltip("Kill it (it may save first; then it is stopped)")
                                                .on_click(move |_, _, cx| store.update(cx, |s, cx| s.sz_kill(key, cx)).detach()),
                                        ),
                                    ),
                                ),
                        )
                        .into_any_element()
                }
            }
        })
        .collect()
}

/// Below this pane height the budget meter makes room for the table:
/// 78 (the meter) + 96 (the "Needs you" title and the top of its first card) + 88 (the
/// table's header and two rows) = 262.
const COMPACT_BELOW: f32 = 262.;
/// "Needs you" keeps at least its title line however short the pane is (it scrolls).
const ATTENTION_MIN: f32 = 32.;
/// From this pane height the table keeps room for two rows, below it for one.
const TWO_ROWS_FROM: f32 = 170.;

/// What the widget draws that does not depend on the box it is given. `render` builds it (it
/// needs the widget's state and its listeners); [`Page::build`] turns it into the element tree
/// once layout has said how big the box is.
struct Page {
    rows: Rc<Vec<ProcRow>>,
    /// Processes in the table (owner headers not counted).
    total: usize,
    now: u64,
    store: Entity<AppStore>,
    this: WeakEntity<ProcessesWidget>,
    meter: Entity<BudgetMeter>,
    scroll: UniformListScrollHandle,
    /// The widget's entity (the scrollbar keeps drags of two panes apart by it).
    owner: EntityId,
    focus: FocusHandle,
    banner: Option<AnyElement>,
    attention: Option<ScrollArea>,
    menu: Option<Div>,
    /// The theme `render` used (the same frame builds the page).
    theme: Theme,
}

impl Page {
    /// The tree for a box of `size`. Everything that depends on the size is decided here, in the
    /// frame that has the size, so no frame is ever drawn for one size with the layout of another:
    ///
    /// * the table's columns ([`Columns::fit`]) follow the width;
    /// * a short pane drops the budget meter, so the table keeps its rows;
    /// * "Needs you" may take at most half the height and is the first to give way (it scrolls)
    ///   when the table would have less than its minimum rows.
    ///
    /// Every section clips its own content, so none can paint over another.
    fn build(self, size: Size<Pixels>, cx: &mut App) -> Stateful<Div> {
        let t = self.theme;
        let c = &t.colors;
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let compact = height < COMPACT_BELOW;
        let cols = Columns::fit(width, f32::from(t.metrics.text_xs));

        let meter = AnyView::from(self.meter).cached(StyleRefinement::default().w_full().h(px(METER_HEIGHT)));
        // What stays above the scrollers, if there is something.
        let top = (!compact || self.banner.is_some()).then(|| {
            div()
                .debug_selector(|| "sz-top".into())
                .flex()
                .flex_none()
                .flex_col()
                .gap(px(GAP))
                .px(px(INSET))
                .pt(px(8.))
                .pb(px(GAP))
                .when(!compact, |d| d.child(div().debug_selector(|| "sz-meter".into()).flex_none().child(meter)))
                .children(self.banner)
        });

        // A flex_none section here would starve the table below it (tests/layout.rs).
        let attention = self.attention.map(|section| section.flex_shrink(1.).min_h(px(ATTENTION_MIN)).max_h(relative(0.5)));

        let body = if self.total == 0 {
            ProcessesWidget::render_empty(cx)
        } else {
            let rows_kept = if height >= TWO_ROWS_FROM { 2. } else { 1. };
            let table_min = colhead_height(&t) + row_height(&t) * rows_kept;
            let (rows, store, this, now) = (self.rows, self.store, self.this, self.now);
            let list = uniform_list("sz-procs", rows.len(), move |range, _window, cx| render_rows(&rows, range, cols, &store, &this, now, cx))
                .guard_scroll(&self.scroll)
                .with_decoration(ListScrollbar::new(self.owner, &self.scroll))
                .debug_selector(|| "sz-list".into())
                .size_full();
            div()
                .debug_selector(|| "sz-body".into())
                .flex()
                .flex_col()
                .flex_1()
                .flex_shrink_0()
                .min_h(table_min)
                .overflow_hidden()
                .child(ProcessesWidget::render_column_header(cols, &t))
                .child(div().debug_selector(|| "sz-list-box".into()).flex_1().min_h_0().child(list))
                .into_any_element()
        };

        div()
            .id("sz-processes")
            .debug_selector(|| "sz-processes".into())
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .text_color(c.text)
            .font_family(t.fonts.ui.clone())
            .text_size(t.metrics.text_base)
            .children(top)
            .children(attention)
            .child(body)
            .children(self.menu)
    }
}

impl Render for ProcessesWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let now = now_ms();
        let total: usize = self.rows.iter().map(|r| if let ProcRow::Owner { procs, .. } = r { *procs } else { 0 }).sum();
        let page = Page {
            rows: self.rows.clone(),
            total,
            now,
            store: self.store.clone(),
            this: cx.entity().downgrade(),
            meter: self.meter.clone(),
            scroll: self.scroll.clone(),
            owner: cx.entity_id(),
            focus: self.focus.clone(),
            banner: self.render_banner(&t),
            attention: self.render_attention(&t, now, cx),
            menu: self.row_menu(cx),
            theme: t,
        };
        // The box this widget is given is known only after layout. Measuring it there and
        // re-rendering on the next frame (`on_children_prepainted` + `defer` + `notify`) draws one
        // frame with the layout of the old size on every resize. A container query hands the size
        // to the builder in the same frame instead.
        container_query(move |size, _window, cx| page.build(size, cx))
    }
}

impl Widget for ProcessesWidget {
    fn kind(&self) -> SharedString { "processes".into() }
    fn title(&self, _cx: &App) -> SharedString {
        match self.attention.len() {
            0 => "Processes".into(),
            n => format!("Processes ({n} need you)").into(),
        }
    }
    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::PROCESSES.into()) }
    fn save_state(&self, _cx: &App) -> Value { json!({ "collapsed": self.collapsed.iter().collect::<Vec<_>>() }) }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }

    fn controls(this: &Entity<Self>, cx: &App) -> WidgetControls {
        let me = this.read(cx);
        let (mut total, mut groups) = (0, 0);
        for row in me.rows.iter() {
            if let ProcRow::Owner { procs, .. } = row {
                (total, groups) = (total + procs, groups + 1);
            }
        }
        let collapsed = me.rows.iter().filter(|r| matches!(r, ProcRow::Owner { collapsed: true, .. })).count();
        let context = match total {
            0 => "Nothing is running".to_owned(),
            n => format!("{n} running"),
        };
        let all = |id: &'static str, icon: &'static str, label: &'static str, collapse: bool| {
            MenuChoice::act(id, icon, label, WidgetControls::on(this, move |this, _, cx| this.collapse_all(collapse, cx)))
        };
        let refresh = WidgetControls::on(this, |this, _, cx| this.store.update(cx, |s, cx| s.refresh_subzero(cx)).detach());
        let acts = vec![
            all("sz-expand-all", icons::EXPAND_ALL, "Open all groups", false).disabled(collapsed == 0),
            all("sz-collapse-all", icons::COLLAPSE_ALL, "Close all groups", true).disabled(collapsed == groups),
            MenuChoice::act("sz-refresh", icons::REFRESH, "Refresh", refresh),
        ];
        WidgetControls { context: Some(context.into()), actions: Vec::new(), menu: vec![MenuGroup::new("", acts)] }
    }
}

/// Agents that own at least one supervised process (for menus / tests).
pub fn agents_with_processes(state: &StoreState) -> Vec<AgentId> {
    let mut v: Vec<AgentId> = state
        .subzero
        .procs
        .values()
        .filter_map(|p| match p.owner {
            ProcOwner::Agent(a) => Some(a),
            _ => None,
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::{Columns, MIN_COMMAND, TINY_COMMAND};

    #[test]
    fn columns_drop_lifetime_first_and_cpu_last() {
        assert_eq!(Columns::fit(900., 12.), Columns::ALL);
        assert_eq!(Columns::fit(624., 12.), Columns::ALL);
        let c = Columns::fit(623., 12.);
        assert!(!c.lifetime && c.state && c.mem && c.cpu);
        let c = Columns::fit(543., 12.);
        assert!(!c.lifetime && !c.state && c.mem && c.cpu);
        let c = Columns::fit(459., 12.);
        assert!(!c.lifetime && !c.state && !c.mem && c.cpu);
        let c = Columns::fit(387., 12.);
        assert!(!c.lifetime && !c.state && !c.mem && !c.cpu && c.time);
        // Whatever is shown fits beside the minimum command width.
        for w in [300., 400., 500., 600., 700.] {
            let c = Columns::fit(w, 12.);
            assert!(c.needed() <= w || !c.cpu, "{w}: {c:?}");
        }
    }

    #[test]
    fn the_time_goes_only_when_the_command_would_be_a_few_characters() {
        // The dock never makes this widget narrower than 320: the time stays there.
        assert!(Columns::fit(320., 12.).time);
        let narrowest = Columns { lifetime: false, state: false, mem: false, cpu: false, ..Columns::ALL };
        let edge = narrowest.needed_with(TINY_COMMAND);
        assert!(Columns::fit(edge, 12.).time);
        assert!(!Columns::fit(edge - 1., 12.).time);
        assert!(edge < narrowest.needed_with(MIN_COMMAND));
        // No width at all (a collapsed pane) shows no optional column.
        let none = Columns::fit(0., 12.);
        assert!(!none.lifetime && !none.state && !none.mem && !none.cpu && !none.time);
    }

    #[test]
    fn the_time_stays_at_the_docks_minimum_width_at_every_text_size() {
        // The dock never makes this pane narrower than `processes_traits().min_size`, 6 px wider per
        // px of text above 15 (`Minimum::of`); the time column must fit there at every zoom step
        // (text_xs = 12 + zoom, text_base = 14 + zoom).
        let base = crate::processes_traits().min_size.unwrap().0;
        for zoom in 0..=4 {
            let (text_xs, text_base) = (12. + zoom as f32, 14. + zoom as f32);
            let dock_min = base + 6. * (text_base - 15.).max(0.);
            let c = Columns::fit(dock_min, text_xs);
            assert!(c.time, "zoom {zoom}: the time column is gone at the dock's minimum width {dock_min}: {c:?}");
        }
    }

    #[test]
    fn columns_follow_the_width_monotonically() {
        // Growing the pane only ever adds columns, shrinking it only ever removes them: no
        // width flips a column back and forth, at any text size.
        for text in [12., 13., 15., 16.] {
            let mut last = Columns::fit(0., text);
            for w in 1..1600 {
                let c = Columns::fit(w as f32, text);
                for (before, now, what) in [
                    (last.lifetime, c.lifetime, "lifetime"),
                    (last.state, c.state, "state"),
                    (last.mem, c.mem, "memory"),
                    (last.cpu, c.cpu, "cpu"),
                    (last.time, c.time, "time"),
                ] {
                    assert!(now || !before, "text {text}: {what} disappears at {w}");
                }
                last = c;
            }
        }
    }

    #[test]
    fn shown_columns_always_fit_beside_a_readable_command() {
        for text in [12., 14., 16.] {
            for w in 0..1600 {
                let c = Columns::fit(w as f32, text);
                let anything = c.lifetime || c.state || c.mem || c.cpu;
                if anything {
                    assert!(c.needed() <= w as f32, "text {text}, width {w}: {c:?} needs {}", c.needed());
                }
            }
        }
    }

    #[test]
    fn columns_scale_with_text_size() {
        assert_eq!(Columns::fit(700., 12.), Columns::ALL);
        let c = Columns::fit(700., 15.);
        assert!(!c.lifetime && c.cpu);
        assert_eq!(c.scale, 1.25);
        assert!(Columns::fit(760., 15.).lifetime);
        // Smaller text never shrinks the columns below their base widths.
        assert_eq!(Columns::fit(619., 10.).scale, 1.);
        assert!(!Columns::fit(619., 10.).lifetime);
    }
}
