//! `ProcessesWidget` (`"processes"`): every process sub-zero supervises.
//!
//! * Header: count + a [`BudgetMeter`] (CPU cores, RAM, GPU memory budget),
//!   rendered as a cached sub-view so per-second ticks never re-render it.
//! * "Needs you": unbounded / overdue / flagged processes with Extend 10m,
//!   Acknowledge, Kill and Make daemon… (inline name editor).
//! * Then every process grouped by owner (agent names come from the store)
//!   in a virtualized `uniform_list`: argv, lifetime, time left / elapsed,
//!   memory, CPU, state, and a kill button. Owner groups collapse.
//!
//! Rows are rebuilt only when the sub-zero slice (or an agent name) changed,
//! and the widget re-renders on a clock tick only when a visible time value
//! changes (seconds are shown only for values under 10 minutes).

use crate::format::{
    TimeTone, estimate_label, format_argv, format_bytes, format_cores, fraction, lifetime_label, state_label,
    suggest_daemon_name, time_column, validate_daemon_name,
};
use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Entity, FocusHandle, FontWeight, Hsla, SharedString, StyleRefinement,
    Subscription, Task, UniformListScrollHandle, WeakEntity, Window, div, px, relative, uniform_list,
};
use mlc_protocol::subzero::{BudgetUsage, LifetimeKind, ProcInfo, ProcKey, ProcOwner, ProcState};
use mlc_protocol::{AgentId, now_ms};
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, IconButton, InputEvent, Label, TextInput, icons};
use mlc_ui_state::{AppStore, AttentionReason, StoreState, SubzeroLink};
use mlc_ui_theme::{ActiveTheme, Theme};
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::time::Duration;

/// Height of one row of the virtualized process list (headers too).
pub const ROW_HEIGHT: f32 = 28.;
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

fn meter(label: &'static str, value: String, frac: Option<f32>, t: &Theme) -> impl IntoElement {
    let c = &t.colors;
    let color = match frac {
        Some(f) if f >= 0.95 => c.danger,
        Some(f) if f >= 0.8 => c.warning,
        _ => c.accent,
    };
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(4.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(t.metrics.text_xs)
                .child(div().text_color(c.text_faint).font_weight(FontWeight::SEMIBOLD).child(label))
                .child(div().flex_1())
                .child(div().text_color(c.text_muted).truncate().child(value)),
        )
        .child(
            div()
                .h(px(6.))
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
        let row = div().id("sz-budget").size_full().flex().items_center().gap(px(16.)).px(px(12.)).border_b_1().border_color(t.colors.border);
        match budget {
            Some(b) => row
                .child(meter(
                    "CPU",
                    format!("{} / {} cores", format_cores(*cpu), format_cores(b.budget.cpu_cores)),
                    Some(fraction(*cpu as f64, b.budget.cpu_cores as f64)),
                    &t,
                ))
                .child(meter(
                    "RAM",
                    format!("{} / {}", format_bytes(*mem), format_bytes(b.budget.mem_bytes)),
                    Some(fraction(*mem as f64, b.budget.mem_bytes as f64)),
                    &t,
                ))
                .child(meter("GPU MEM", format!("budget {} (counted in RAM)", format_bytes(b.budget.gpu_mem_bytes)), None, &t)),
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
    scroll: UniformListScrollHandle,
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
            scroll: UniformListScrollHandle::new(),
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
                .flex()
                .items_center()
                .gap(px(8.))
                .m(px(10.))
                .p(px(8.))
                .rounded(t.metrics.radius)
                .border_1()
                .border_color(color.opacity(0.6))
                .bg(color.opacity(0.08))
                .child(div().text_color(color).child(icons::WARNING))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(div().font_weight(FontWeight::SEMIBOLD).text_color(color).child(title))
                        .when_some(detail, |d, r| {
                            d.child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).truncate().child(r))
                        }),
                )
                .child(
                    Button::subtle("sz-retry", "Retry")
                        .icon(icons::REFRESH)
                        .size(ButtonSize::Sm)
                        .on_click(move |_, _, cx| store.update(cx, |s, cx| s.refresh_subzero(cx)).detach()),
                )
                .into_any_element(),
        )
    }

    fn render_attention(&self, t: &Theme, now: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attention.is_empty() {
            return None;
        }
        let c = &t.colors;
        let cards: Vec<AnyElement> = self.attention.iter().map(|item| self.render_attention_card(item, t, now, cx)).collect();
        Some(
            div()
                .id("sz-needs-you")
                .flex()
                .flex_none()
                .flex_col()
                .gap(px(6.))
                .mx(px(10.))
                .mt(px(10.))
                .max_h(px(320.))
                .overflow_y_scroll()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(t.metrics.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c.warning)
                        .child(icons::WARNING)
                        .child(format!("Needs you ({})", self.attention.len())),
                )
                .children(cards)
                .into_any_element(),
        )
    }

    fn render_attention_card(&self, item: &AttentionItem, t: &Theme, now: u64, cx: &mut Context<Self>) -> AnyElement {
        let c = &t.colors;
        let p = &item.proc;
        let key = p.key;
        let (time, tone, _) = time_column(p, now);
        let why = match item.reason {
            AttentionReason::Overdue => format!("Overdue ({}) · {}", time, estimate_label(&p.estimate)),
            AttentionReason::Unbounded => format!("No predictable end · running {time} · never auto-closed"),
            AttentionReason::Flagged => format!("Flagged by sub-zero · {time}"),
        };
        let border = if item.reason == AttentionReason::Overdue { c.danger } else { c.warning };
        let store = self.store.clone();
        let (s1, s2, s3) = (store.clone(), store.clone(), store);
        let editor = self.promote.as_ref().filter(|e| e.key == key);
        div()
            .id(key_id("sz-att", key))
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(8.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(border.opacity(0.7))
            .bg(c.surface)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().size(px(8.)).rounded_full().bg(border))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(t.fonts.mono.clone())
                            .text_size(t.metrics.text_sm)
                            .truncate()
                            .child(format_argv(&p.argv, ARGV_CHARS)),
                    )
                    .child(Label::faint(item.owner_label.clone()).small()),
            )
            .child(div().text_size(t.metrics.text_xs).text_color(tone_color(&tone, t)).child(why))
            .child(match editor {
                Some(e) => self.render_promote_editor(e, t, cx),
                None => div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        Button::subtle(key_id("sz-extend", key), "Extend 10m")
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
                        div().debug_selector(move || format!("sz-kill-att-{}", key.pid)).child(
                            Button::danger(key_id("sz-kill-att", key), "Kill")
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
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).child("daemons/"))
                    .child(div().flex_1().min_w_0().child(e.input.clone()))
                    .child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).child(".bash"))
                    .child(
                        Button::primary("sz-promote-create", if e.busy { "Creating…" } else { "Create" })
                            .size(ButtonSize::Sm)
                            .disabled(e.busy)
                            .on_click(cx.listener(|w, _, _, cx| w.submit_promote(cx))),
                    )
                    .child(
                        Button::ghost("sz-promote-cancel", "Cancel")
                            .size(ButtonSize::Sm)
                            .on_click(cx.listener(|w, _, _, cx| w.cancel_promote(cx))),
                    ),
            )
            .child(match &e.error {
                Some(err) => div().text_size(t.metrics.text_xs).text_color(c.danger).child(err.clone()),
                None => div()
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_faint)
                    .child("The daemon is written but not enabled; enable it in Daemons."),
            })
            .into_any_element()
    }

    fn render_column_header(t: &Theme) -> impl IntoElement {
        let c = &t.colors;
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .h(px(24.))
            .px(px(12.))
            .text_size(t.metrics.text_xs)
            .text_color(c.text_faint)
            .border_b_1()
            .border_color(c.border)
            .child(div().w(px(10.)))
            .child(div().flex_1().child("COMMAND"))
            .child(div().w(px(72.)).child("LIFETIME"))
            .child(div().w(px(96.)).child("TIME"))
            .child(div().w(px(64.)).text_right().child("MEM"))
            .child(div().w(px(44.)).text_right().child("CPU"))
            .child(div().w(px(76.)).child("STATE"))
            .child(div().w(px(24.)))
    }
}

/// Render rows `range` of the list (called by `uniform_list`).
fn render_rows(
    rows: &[ProcRow],
    range: std::ops::Range<usize>,
    store: &Entity<AppStore>,
    this: &WeakEntity<ProcessesWidget>,
    now: u64,
    cx: &mut App,
) -> Vec<AnyElement> {
    let t = cx.theme().clone();
    let c = &t.colors;
    let start = range.start.min(rows.len());
    let end = range.end.min(rows.len());
    rows[start..end]
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let ix = start + i;
            match row {
                ProcRow::Owner { owner, label, procs, cpu_cores, mem_bytes, collapsed } => {
                    let this = this.clone();
                    let owner2 = owner.clone();
                    let glyph = match owner {
                        ProcOwner::Agent(_) => icons::AGENT,
                        ProcOwner::Daemon(_) => icons::GEAR,
                        _ => icons::TOOL,
                    };
                    div()
                        .id(("sz-group", ix))
                        .debug_selector(move || format!("sz-group-{ix}"))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .h(px(ROW_HEIGHT))
                        .px(px(12.))
                        .bg(c.sidebar)
                        .border_b_1()
                        .border_color(c.border)
                        .cursor_pointer()
                        .hover(|s| s.bg(c.hover))
                        .on_click(move |_, _, cx| {
                            let _ = this.update(cx, |w, cx| w.toggle_group(&owner2, cx));
                        })
                        .child(
                            div()
                                .w(px(10.))
                                .text_color(c.text_faint)
                                .child(if *collapsed { icons::CHEVRON_RIGHT } else { icons::CHEVRON_DOWN }),
                        )
                        .child(div().text_color(c.text_muted).child(glyph))
                        .child(div().font_weight(FontWeight::SEMIBOLD).truncate().child(label.clone()))
                        .child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(format!("{procs}")))
                        .child(div().flex_1())
                        .child(div().w(px(64.)).text_right().text_size(t.metrics.text_xs).text_color(c.text_muted).child(format_bytes(*mem_bytes)))
                        .child(div().w(px(44.)).text_right().text_size(t.metrics.text_xs).text_color(c.text_muted).child(format_cores(*cpu_cores)))
                        .child(div().w(px(76.)))
                        .child(div().w(px(24.)))
                        .into_any_element()
                }
                ProcRow::Proc(p) => {
                    let (time, tone, _) = time_column(p, now);
                    let key = p.key;
                    let store = store.clone();
                    let argv = format_argv(&p.argv, ARGV_CHARS);
                    let unbounded = p.lifetime == LifetimeKind::Unbounded;
                    div()
                        .id(key_id("sz-row", key))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .h(px(ROW_HEIGHT))
                        .px(px(12.))
                        .text_size(t.metrics.text_sm)
                        .hover(|s| s.bg(c.hover))
                        .child(div().w(px(10.)).flex().justify_center().child(div().size(px(7.)).rounded_full().bg(state_color(&p.state, &t))))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(t.fonts.mono.clone())
                                .text_size(t.metrics.text_xs)
                                .child(argv),
                        )
                        .child(
                            div()
                                .w(px(72.))
                                .text_size(t.metrics.text_xs)
                                .text_color(if unbounded { c.warning } else { c.text_faint })
                                .child(lifetime_label(p.lifetime)),
                        )
                        .child(div().w(px(96.)).text_size(t.metrics.text_xs).text_color(tone_color(&tone, &t)).truncate().child(time))
                        .child(div().w(px(64.)).text_right().text_size(t.metrics.text_xs).text_color(c.text_muted).child(format_bytes(p.mem_bytes)))
                        .child(div().w(px(44.)).text_right().text_size(t.metrics.text_xs).text_color(c.text_muted).child(format_cores(p.cpu_cores)))
                        .child(div().w(px(76.)).text_size(t.metrics.text_xs).text_color(state_color(&p.state, &t)).child(state_label(&p.state)))
                        .child(
                            div().w(px(24.)).child(
                                IconButton::new(key_id("sz-kill", key), icons::STOP)
                                    .variant(ButtonVariant::Ghost)
                                    .size(ButtonSize::Xs)
                                    .tooltip("Kill (TERM, then KILL)")
                                    .on_click(move |_, _, cx| store.update(cx, |s, cx| s.sz_kill(key, cx)).detach()),
                            ),
                        )
                        .into_any_element()
                }
            }
        })
        .collect()
}

impl Render for ProcessesWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let now = now_ms();
        let total: usize = self.rows.iter().map(|r| if let ProcRow::Owner { procs, .. } = r { *procs } else { 0 }).sum();
        let banner = self.render_banner(&t);
        let attention = self.render_attention(&t, now, cx);
        let rows = self.rows.clone();
        let store = self.store.clone();
        let this = cx.entity().downgrade();
        let meter = AnyView::from(self.meter.clone()).cached(StyleRefinement::default().w_full().h(px(METER_HEIGHT)));
        let list = uniform_list("sz-procs", rows.len(), move |range, _window, cx| render_rows(&rows, range, &store, &this, now, cx))
            .track_scroll(&self.scroll)
            .size_full();
        div()
            .id("sz-processes")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(c.background)
            .text_color(c.text)
            .font_family(t.fonts.ui.clone())
            .text_size(t.metrics.text_base)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(8.))
                    .border_b_1()
                    .border_color(c.border)
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Processes"))
                    .child(Label::faint(format!("{total} supervised")).small())
                    .child(div().flex_1())
                    .child(
                        IconButton::new("sz-refresh", icons::REFRESH)
                            .variant(ButtonVariant::Ghost)
                            .tooltip("Refresh from sub-zero")
                            .on_click(cx.listener(|w, _, _, cx| {
                                w.store.update(cx, |s, cx| s.refresh_subzero(cx)).detach();
                            })),
                    ),
            )
            .child(div().flex_none().child(meter))
            .children(banner)
            .children(attention)
            .child(div().h(px(8.)).flex_none())
            .child(Self::render_column_header(&t))
            .child(
                div().flex_1().min_h_0().child(if total == 0 {
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.))
                        .p(px(24.))
                        .child(Label::muted("No supervised processes."))
                        .child(Label::faint("Everything Malachite starts shows up here until it ends.").small())
                        .into_any_element()
                } else {
                    list.into_any_element()
                }),
            )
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
    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::TOOL.into()) }
    fn save_state(&self, _cx: &App) -> Value { json!({ "collapsed": self.collapsed.iter().collect::<Vec<_>>() }) }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }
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
