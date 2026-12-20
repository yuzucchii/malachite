//! The Usage page (docs/specs/usage.md §5).
//!
//! **mlcd keeps usage** (`usage.v1`, the mock too): [`UsagePage`], its own
//! entity, made once per window and kept by the status monitor
//! (`Monitor::usage_page`) so an open editor outlives a page switch. Two halves:
//! * **Limits:** the agents that wait (why, until when; Resume now / Cancel,
//!   or Change cap for a cap), every provider account's meter as mlcd last
//!   heard it (each window with a bar when it has a number, how full, its
//!   status and its local reset time with a countdown; tokens, dollars and
//!   credits; the turn estimate) and pause-on-warning with its threshold.
//! * **Cost & caps:** dollars per provider and per agent, saying which are the
//!   provider's figure and which are estimates, and the caps: the default,
//!   one per agent and one per swarm, typed in dollars (`parse_usd`; empty
//!   removes a cap). A refusal shows next to the control.
//!
//! It re-renders on usage and agent changes and, while shown, when the clock
//! changes what it says (`StoreState::next_usage_change`, at least once a
//! minute). The tabs keep the `settings:metric:limits` / `settings:metric:cost`
//! selectors of the page before it.
//!
//! **An older mlcd** (or a mock without `usage.v1`): the page before it. Quota
//! periods (demo) and input / output breakdowns share the same account lanes.
//! On the mock source: Cost (demo rates), Tokens and Limits per demo
//! subscription. On the daemon: tokens per provider as the agents report them
//! (`AgentInfo::input_tokens` / `output_tokens`); Claude Code is marked as
//! running on the user's subscription and no costs are shown. The protocol has
//! no historical or per-provider totals there, so daemon figures cover the
//! agents that exist now and say so ("current agents"): a removed agent's
//! tokens are no longer counted.
use std::collections::HashMap;

use super::*;
use crate::app::accounts::{WindowUsage, local_minutes};
use mlc_protocol::usage::{
    CapScope, CostSource, LimitStatus, MeterSource, SUBSCRIPTION, UsageMeter, UsageReport, format_usd, parse_usd,
};
use mlc_protocol::{AgentId, Millis, now_ms};
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, Switch};
use mlc_ui_state::{StoreState, clock_text, countdown_text};
use mlc_ui_theme::Theme;

// ───────────────────────────── on mlcd's usage ─────────────────────────────

/// The longest a shown page waits before it reads the clock again.
const TICK_MAX: Duration = Duration::from_secs(60);
const CAP_HINT: &str = "Dollars, like 5 or 12.50. Leave it empty to remove the cap.";
const CAP_UNREADABLE: &str = "Type an amount in dollars, like 5 or 12.50, or leave it empty to remove the cap.";
/// A cap of nothing (`0`, `$0.00`) would stop the agent before its first step.
const CAP_ZERO: &str = "A $0.00 cap would stop the agent before its first step: give an amount, or leave it empty to remove the cap.";
const PCT_UNREADABLE: &str = "Type a percentage from 1 to 100, or leave it empty to pause when the provider warns.";

/// Which half of the page shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Half {
    Limits,
    Cost,
}

/// The open cap editor.
struct CapEdit {
    scope: CapScope,
    error: Option<String>,
    /// The request is on its way.
    busy: bool,
}

/// Settings → Usage on a daemon that keeps usage (see the module docs).
struct UsagePage {
    store: Entity<AppStore>,
    root: WeakEntity<MalachiteRoot>,
    half: Half,
    edit: Option<CapEdit>,
    /// The one cap input: it moves to the row being edited.
    amount: Entity<TextInput>,
    /// Pause-on-warning's threshold in percent (empty: when the provider warns).
    threshold: Entity<TextInput>,
    /// The threshold last put in its input from mlcd's status (`None`: not yet).
    synced: Option<Option<u8>>,
    pause_error: Option<String>,
    pause_busy: bool,
    /// A cap that could not be removed, and why.
    note: Option<String>,
    /// Drawn since the last tick: the clock is read again only while the page shows.
    drawn: bool,
    ticker: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl MalachiteRoot {
    /// The window's Usage page for a daemon that keeps usage (`Monitor::new` keeps it).
    pub(in crate::app) fn new_usage_page(window: &mut Window, cx: &mut Context<Self>) -> AnyView {
        let store = AppStore::global(cx);
        let root = cx.entity().downgrade();
        cx.new(|cx| UsagePage::new(store, root, window, cx)).into()
    }

    /// The rows of Usage › Limits as they are read aloud ("Claude Code · Subscription · 5-hour: 42% used · resets
    /// 2:00 pm · in 1 h 12 m"); none without `usage.v1`. For tests.
    pub fn usage_limits(&self, cx: &App) -> Vec<String> {
        let s = self.store.read(cx).state();
        let now = now_ms();
        reports(s).into_iter().flat_map(|r| limit_rows(s, r, now).into_iter().map(move |row| row.spoken(r))).collect()
    }
}

impl UsagePage {
    fn new(store: Entity<AppStore>, root: WeakEntity<MalachiteRoot>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let amount = cx.new(|cx| TextInput::single_line(cx).field("Cap in dollars").placeholder("5.00"));
        let threshold = cx.new(|cx| TextInput::single_line(cx).field("Pause at, in percent").placeholder("warning"));
        let s = store.read(cx);
        let mut seen = (s.meta_revision, s.usage.revision, s.can_usage());
        let subs = vec![
            // Agents (their spend and holds) and usage: nothing per streamed token.
            cx.observe(&store, move |page, store, cx| {
                let s = store.read(cx);
                let now = (s.meta_revision, s.usage.revision, s.can_usage());
                if now == seen {
                    return;
                }
                // The agent whose cap was being edited is gone.
                if let Some(CapEdit { scope: CapScope::Agent(id), .. }) = &page.edit
                    && !s.agents.contains_key(id)
                {
                    page.edit = None;
                }
                // The dialog shows the page before this one to an mlcd without usage, and this one again after.
                if now.2 != seen.2 {
                    let _ = page.root.update(cx, |_, cx| cx.notify());
                }
                seen = now;
                page.sync_threshold(cx);
                cx.notify();
            }),
            cx.subscribe_in(&amount, window, |page, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::Submit(_)) {
                    page.save_cap(window, cx);
                }
            }),
            cx.subscribe_in(&threshold, window, |page, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Submit(_)) {
                    page.save_threshold(cx);
                }
            }),
        ];
        let mut page = UsagePage {
            store,
            root,
            half: Half::Limits,
            edit: None,
            amount,
            threshold,
            synced: None,
            pause_error: None,
            pause_busy: false,
            note: None,
            drawn: false,
            ticker: None,
            _subs: subs,
        };
        page.sync_threshold(cx);
        page
    }

    /// Show mlcd's threshold in its input, unless the owner typed another one.
    fn sync_threshold(&mut self, cx: &mut Context<Self>) {
        let at = self.store.read(cx).usage.status.pause_at_pct;
        if self.synced == Some(at) {
            return;
        }
        let words = |at: Option<u8>| at.map(|p| p.to_string()).unwrap_or_default();
        let typed = self.threshold.read(cx).text().to_string();
        if self.synced.is_none_or(|last| typed == words(last)) {
            self.threshold.update(cx, |input, cx| input.set_text(words(at), cx));
        }
        self.synced = Some(at);
    }

    /// Wake when the clock alone changes what the page says (a countdown's minute, a reset passing, midnight), at
    /// least once a minute. The tick draws only a page that was drawn since the last one: a closed page stops.
    fn schedule_tick(&mut self, cx: &mut Context<Self>) {
        let now = now_ms();
        // Nothing counts down: once a minute still ("Updated" times turn into days).
        let next = self.store.read(cx).next_usage_change(now).unwrap_or(now + 60_000);
        let wait = Duration::from_millis(next.saturating_sub(now) + 20).min(TICK_MAX);
        self.ticker = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |page, cx| {
                page.ticker = None;
                if std::mem::take(&mut page.drawn) {
                    cx.notify();
                }
            });
        }));
    }

    fn set_pause(&mut self, on: bool, at: Option<u8>, cx: &mut Context<Self>) {
        if self.pause_busy {
            return;
        }
        self.pause_busy = true;
        self.pause_error = None;
        let task = self.store.update(cx, |s, cx| s.set_pause_on_warning(on, at, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| {
                page.pause_busy = false;
                page.pause_error = result.err();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn save_threshold(&mut self, cx: &mut Context<Self>) {
        let typed = self.threshold.read(cx).text().trim().trim_end_matches('%').trim().to_string();
        let at = if typed.is_empty() {
            None
        } else {
            match typed.parse::<u8>() {
                Ok(p) if (1..=100).contains(&p) => Some(p),
                _ => {
                    self.pause_error = Some(PCT_UNREADABLE.into());
                    cx.notify();
                    return;
                }
            }
        };
        let on = self.store.read(cx).usage.status.pause_on_warning;
        self.set_pause(on, at, cx);
    }

    /// Open the cap editor on `scope` with its cap, all selected.
    fn edit_cap(&mut self, scope: CapScope, window: &mut Window, cx: &mut Context<Self>) {
        let caps = &self.store.read(cx).usage.status.caps;
        let text = caps.get(&scope).map(format_usd).unwrap_or_default();
        // An agent without a cap of its own has the default's.
        let placeholder = match (scope, caps.default_micro_usd) {
            (CapScope::Agent(_), Some(default)) => format!("default {}", format_usd(default)),
            _ => "5.00".to_string(),
        };
        self.amount.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.set_text(text, cx);
            input.select_all_text(cx);
        });
        self.edit = Some(CapEdit { scope, error: None, busy: false });
        self.half = Half::Cost;
        self.note = None;
        let focus = self.amount.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn save_cap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.amount.read(cx).text().trim().to_string();
        let Some(edit) = self.edit.as_mut().filter(|e| !e.busy) else { return };
        let amount = if typed.is_empty() || typed.eq_ignore_ascii_case("none") {
            None
        } else {
            match parse_usd(&typed) {
                Some(0) => {
                    edit.error = Some(CAP_ZERO.into());
                    cx.notify();
                    return;
                }
                Some(micro) => Some(micro),
                None => {
                    edit.error = Some(CAP_UNREADABLE.into());
                    cx.notify();
                    return;
                }
            }
        };
        edit.busy = true;
        edit.error = None;
        let scope = edit.scope;
        let task = self.store.update(cx, |s, cx| s.set_spend_cap(scope, amount, cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |page, window, cx| {
                let Some(edit) = page.edit.as_mut().filter(|e| e.scope == scope) else { return };
                match result {
                    Ok(()) => {
                        page.edit = None;
                        page.focus_dialog(window, cx);
                    }
                    Err(error) => {
                        edit.busy = false;
                        edit.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.take().is_some() {
            self.focus_dialog(window, cx);
            cx.notify();
        }
    }

    /// Remove `scope`'s cap (an agent then has the default's).
    fn clear_cap(&mut self, scope: CapScope, cx: &mut Context<Self>) {
        self.note = None;
        let task = self.store.update(cx, |s, cx| s.set_spend_cap(scope, None, cx));
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |page, cx| {
                    page.note = Some(format!("The cap was not removed: {error}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Give the keyboard back to the dialog (the editor that had it is gone).
    fn focus_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.root.upgrade().and_then(|root| root.read(cx).settings.as_ref().map(|d| d.focus.clone()));
        if let Some(focus) = focus {
            window.focus(&focus, cx);
        }
    }
}

impl Render for UsagePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn = true;
        if self.ticker.is_none() {
            self.schedule_tick(cx);
        }
        let cx: &Context<Self> = cx;
        let t = cx.theme();
        let c = &t.colors;
        // As the dialog lays its pages out (`settings_view`).
        let width = (window.viewport_size().width - px(64.)).min(px(DIALOG_MAX_WIDTH));
        let zoom = (f32::from(t.metrics.text_base) - 14.).max(0.);
        let compact = width < px(1020. + zoom * 40.);
        let inset = if compact { 18. } else { PAGE_INSET };
        let s = self.store.read(cx).state();
        let now = now_ms();

        let (title, description, footer) = match self.half {
            Half::Limits => (
                "Usage limits",
                "How full each provider account is and when it resets, as mlcd last heard.",
                "Windows come from the providers' own replies; an estimate says so. Times are local. Refresh asks again.",
            ),
            Half::Cost => (
                "Cost and caps",
                "What agents spent, from the provider or estimated, and the dollar caps that stop them.",
                "Subscriptions cost nothing per token. A cap stops an agent before its next turn; raising it does not resume it: Resume now does.",
            ),
        };
        let mut tabs = line().flex_none().gap(px(2.)).p(px(3.)).rounded(px(9.)).bg(c.surface);
        for (half, id, label, key) in [(Half::Limits, "usage-limits", "Limits", "limits"), (Half::Cost, "usage-cost", "Cost & caps", "cost")] {
            tabs = tabs.child(
                segment(id, label, self.half == half, t)
                    .debug_selector(move || format!("settings:metric:{key}"))
                    .w(px(if compact { 96. } else { 112. }))
                    .justify_center()
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.half = half;
                        cx.notify();
                    })),
            );
        }
        let heading = line()
            .flex_none()
            .min_h(px(52.))
            .gap(px(12.))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().text_size(t.metrics.text_xl).font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(description)),
            )
            .child(tabs);
        let sections = if !s.can_usage() {
            vec![table(c).child(note_row(ic::USAGE, "This mlcd keeps no usage. Update it to see limits, costs and caps.", t)).into_any_element()]
        } else {
            match self.half {
                Half::Limits => self.limits(s, now, cx),
                Half::Cost => self.cost(s, cx),
            }
        };
        stack()
            .id("usage-page")
            .debug_selector(|| "settings-page:usage".into())
            .flex_1()
            .min_h_0()
            .child(stack().flex_none().px(px(inset)).pt(px(8.)).pb(px(16.)).child(heading))
            .child(
                stack()
                    .id("usage-content")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(inset))
                    .pb(px(PAGE_VERTICAL))
                    .gap(px(SECTION_GAP))
                    .children(sections),
            )
            .child(
                line()
                    .flex_none()
                    .min_h(px(42.))
                    .gap(px(8.))
                    .border_t_1()
                    .border_color(c.border)
                    .px(px(inset))
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child(glyph(ic::INFO))
                    .child(footer),
            )
    }
}

impl UsagePage {
    /// Who waits, every provider account's meter, pause-on-warning.
    fn limits(&self, s: &StoreState, now: Millis, cx: &Context<Self>) -> Vec<AnyElement> {
        let t = cx.theme();
        let c = &t.colors;
        let mut out = Vec::new();
        let held = s.held_agents();
        if !held.is_empty() {
            let mut list = table(c);
            for (j, a) in held.iter().enumerate() {
                let id = a.id;
                let text = s.hold_text(id, now).unwrap_or_else(|| "Waiting".into());
                let cap = a.meta.hold.as_ref().is_some_and(|h| h.reason == mlc_protocol::usage::HoldReason::SpendCap);
                let row = line()
                    .id(ElementId::Name(format!("usage-hold-{id}").into()))
                    .debug_selector(move || format!("settings:hold:{id}"))
                    .aria_label(format!("{} · {text}", a.spec.name))
                    .gap(px(12.))
                    .px(px(ROW_INSET))
                    .min_h(px(56.))
                    .py(px(8.))
                    .when(j > 0, |r| r.border_t_1().border_color(c.border))
                    .child(glyph(if cap { ic::USAGE } else { ic::CLOCK }).text_color(c.warning))
                    .child(
                        stack()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(a.spec.name.clone()))
                            .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(text)),
                    )
                    .when(cap, |r| {
                        r.child(action(
                            format!("settings:hold-cap:{id}"),
                            small_button(("usage-hold-cap", j), "Change cap")
                                .on_click(cx.listener(move |page, _, window, cx| page.edit_cap(CapScope::Agent(id), window, cx))),
                        ))
                    })
                    .child(action(
                        format!("settings:resume:{id}"),
                        small_button(("usage-resume", j), "Resume now").variant(ButtonVariant::Primary).on_click(cx.listener(move |page, _, _, cx| {
                            page.store.update(cx, |s, cx| s.resume_hold(Some(id), None, cx).detach());
                        })),
                    ))
                    .child(action(
                        format!("settings:cancel-hold:{id}"),
                        small_button(("usage-cancel", j), "Cancel").on_click(cx.listener(move |page, _, _, cx| {
                            page.store.update(cx, |s, cx| s.cancel_hold(Some(id), None, cx).detach());
                        })),
                    ));
                list = list.child(row);
            }
            out.push(stack().flex_none().gap(px(SECTION_INNER)).child(section_title("Waiting", t)).child(list).into_any_element());
        }
        let accounts = reports(s);
        if accounts.is_empty() {
            let message = if s.usage.loaded {
                "No limits reported yet. A subscription reports its windows with its agents' first turn."
            } else {
                "Reading usage from mlcd…"
            };
            out.push(table(c).child(note_row(ic::USAGE, message, t)).into_any_element());
        }
        for r in accounts {
            let name = provider_label(&r.provider);
            let from = match r.source {
                MeterSource::Stream | MeterSource::Headers => "from the provider's replies",
                MeterSource::Endpoint => "asked of the provider",
                MeterSource::Estimate => "counted by Malachite",
            };
            let heading = line()
                .flex_none()
                .min_h(px(32.))
                .gap(px(9.))
                .child(mlc_ui_kit::provider_mark::provider_mark(&r.provider.mark_key(), &name, px(20.), cx))
                .child(div().font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child(name))
                .child(chip(account_label(&r.account), t))
                .child(spacer())
                .child(
                    div()
                        .flex_none()
                        .text_size(t.metrics.text_xs)
                        .text_color(c.text_muted)
                        .child(format!("Updated {} · {from}", clock_text(r.observed_ms, now, s.usage.zone))),
                );
            let mut list = table(c);
            for (j, row) in limit_rows(s, r, now).iter().enumerate() {
                list = list.child(row.render(r, j, t));
            }
            out.push(stack().flex_none().gap(px(SECTION_INNER)).child(heading).child(list).into_any_element());
        }
        out.push(self.pause_section(s, cx));
        out
    }

    fn pause_section(&self, s: &StoreState, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let status = &s.usage.status;
        let on = status.pause_on_warning;
        let detail = match (on, status.pause_at_pct) {
            (true, Some(p)) => format!("On: subscription agents pause at {p}% of a window and wait for its reset. Resume now lets one go on."),
            (true, None) => "On: subscription agents pause when the provider warns that a window is nearly full, and wait for its reset. Resume now lets one go on.".into(),
            (false, _) => "Off: agents keep working until a limit stops them, then wait for its reset.".into(),
        };
        let switch = line()
            .gap(px(12.))
            .px(px(ROW_INSET))
            .min_h(px(64.))
            .py(px(8.))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Pause subscription agents near a limit"))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(detail)),
            )
            .child(
                div().flex_none().debug_selector(|| "settings:pause-on-warning".into()).child(
                    Switch::new("usage-pause-on-warning", on)
                        .aria_label("Pause subscription agents near a limit")
                        .disabled(self.pause_busy || !s.usage.loaded)
                        .on_change(cx.listener(|page, on: &bool, _, cx| {
                            let at = page.store.read(cx).usage.status.pause_at_pct;
                            page.set_pause(*on, at, cx);
                        })),
                ),
            );
        let threshold = line()
            .gap(px(10.))
            .px(px(ROW_INSET))
            .min_h(px(56.))
            .py(px(8.))
            .border_t_1()
            .border_color(c.border)
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().font_weight(FontWeight::MEDIUM).child("Pause at"))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child("A share of the window from 1 to 100%. Empty: when the provider warns.")),
            )
            .child(div().flex_none().w(px(96.)).debug_selector(|| "settings:pause-at".into()).child(self.threshold.clone()))
            .child(div().flex_none().text_color(c.text_muted).child("%"))
            .child(action(
                "settings:pause-save".into(),
                small_button("usage-pause-save", "Save")
                    .disabled(self.pause_busy || !s.usage.loaded)
                    .on_click(cx.listener(|page, _, _, cx| page.save_threshold(cx))),
            ));
        let error = self.pause_error.clone().map(|e| error_line("settings:pause-error", e, t));
        stack()
            .flex_none()
            .gap(px(SECTION_INNER))
            .child(section_title("When a window fills up", t))
            .child(table(c).child(switch).child(threshold).children(error))
            .into_any_element()
    }

    /// Dollars per provider and per agent, and the default and swarm caps.
    fn cost(&self, s: &StoreState, cx: &Context<Self>) -> Vec<AnyElement> {
        let t = cx.theme();
        let c = &t.colors;
        let mut out = Vec::new();
        if let Some(note) = &self.note {
            out.push(table(c).child(error_line("settings:cap-note", note.clone(), t)).into_any_element());
        }

        // ── per provider ──
        let providers = paying_providers(s);
        let mut list = table(c);
        if providers.is_empty() {
            list = list.child(note_row(ic::USAGE, "Nothing spent yet. Agents on an API key show their dollars here after their first turn.", t));
        }
        for (j, p) in providers.iter().enumerate() {
            let name = provider_label(p);
            let spend = s.provider_spend(p);
            let turns = match spend.turns {
                1 => "1 turn".to_string(),
                n => format!("{n} turns"),
            };
            let value = format!("{} by its agents in {turns}", spend.label());
            let reported = s.report_for(p).and_then(|r| match &r.meter {
                UsageMeter::Metered { spent_micro_usd, cost_source, credits_left_micro_usd, credit_limit_micro_usd, .. } => {
                    let spent = spent_micro_usd.map(|m| match cost_source {
                        CostSource::Provider => format!("{} on the account, the provider's figure", format_usd(m)),
                        CostSource::Estimate | CostSource::None => format!("{} on the account, estimated from list prices", format_usd(m)),
                    });
                    let credits = credits_left_micro_usd.map(|left| match credit_limit_micro_usd {
                        Some(limit) => format!("{} of {} credits left", format_usd(left), format_usd(*limit)),
                        None => format!("{} credits left", format_usd(left)),
                    });
                    let words: Vec<String> = [spent, credits].into_iter().flatten().collect();
                    (!words.is_empty()).then(|| words.join(" · "))
                }
                _ => None,
            });
            let key = format!("settings:provider-spend:{p}");
            let spoken = format!("{name} · {value}{}", reported.as_ref().map(|r| format!(" · {r}")).unwrap_or_default());
            list = list.child(
                line()
                    .id(ElementId::Name(key.clone().into()))
                    .debug_selector(move || key)
                    .aria_label(spoken)
                    .gap(px(12.))
                    .px(px(ROW_INSET))
                    .min_h(px(56.))
                    .py(px(8.))
                    .when(j > 0, |r| r.border_t_1().border_color(c.border))
                    .child(mlc_ui_kit::provider_mark::provider_mark(&p.mark_key(), &name, px(20.), cx))
                    .child(
                        stack()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(line().gap(px(8.)).child(div().font_weight(FontWeight::SEMIBOLD).child(name)).child(chip(
                                if spend.estimated { "estimate" } else { "provider's figure" }.to_string(),
                                t,
                            )))
                            .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(value))
                            .when_some(reported, |d, r| d.child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(r))),
                    ),
            );
        }
        out.push(stack().flex_none().gap(px(SECTION_INNER)).child(section_title("By provider", t)).child(list).into_any_element());

        // ── per agent ──
        let caps = &s.usage.status.caps;
        let agents = spenders(s);
        let mut list = table(c);
        if agents.is_empty() {
            list = list.child(note_row(ic::AGENT, "No agent pays per token yet.", t));
        }
        for (j, a) in agents.iter().enumerate() {
            let id = a.id;
            let spend = s.spend_of(id);
            let cap = s.cap_of(id);
            let own = caps.agents.get(&id).copied();
            let mut subtitle = vec![provider_label(&a.spec.provider)];
            subtitle.push(match spend.turns {
                1 => "1 turn".into(),
                n => format!("{n} turns"),
            });
            subtitle.push(match (own, cap) {
                (Some(_), _) => "its own cap".into(),
                (None, Some(_)) => "the default cap".into(),
                (None, None) => "no cap".into(),
            });
            let root = s.swarm_root(id);
            if let Some(swarm) = caps.swarms.get(&root) {
                subtitle.push(format!("swarm cap {}", format_usd(*swarm)));
            }
            if let Some(waits) = s.hold_label(id, now_ms()) {
                subtitle.push(waits);
            }
            let line = CapLine {
                scope: CapScope::Agent(id),
                title: a.spec.name.clone(),
                subtitle: subtitle.join(" · "),
                value: s.spend_text(id).unwrap_or_else(|| spend.label()),
                used: cap.map(|cap| spend.micro_usd as f32 / cap.max(1) as f32),
                set: own.is_some(),
                edit_label: if own.is_some() { "Change cap" } else { "Set cap" },
            };
            list = list.child(self.cap_row(line, j, cx));
        }
        out.push(stack().flex_none().gap(px(SECTION_INNER)).child(section_title("By agent", t)).child(list).into_any_element());

        // ── the default and the swarms ──
        let mut list = table(c);
        let default = caps.default_micro_usd;
        list = list.child(self.cap_row(
            CapLine {
                scope: CapScope::Default,
                title: "Default cap".into(),
                subtitle: "Every agent on an API key without a cap of its own".into(),
                value: default.map_or_else(|| "No cap".to_string(), format_usd),
                used: None,
                set: default.is_some(),
                edit_label: if default.is_some() { "Change" } else { "Set cap" },
            },
            0,
            cx,
        ));
        for (j, (root, members)) in swarms(s).into_iter().enumerate() {
            let cap = caps.swarms.get(&root).copied();
            let spent = s.swarm_spend(root);
            let title = match s.agents.get(&root) {
                Some(a) => format!("{}'s swarm", a.spec.name),
                None => "A removed agent's swarm".into(),
            };
            let agents = match members {
                1 => "1 agent".to_string(),
                n => format!("{n} agents"),
            };
            list = list.child(self.cap_row(
                CapLine {
                    scope: CapScope::Swarm(root),
                    title,
                    subtitle: format!("{agents} · {} spent together", spent.label()),
                    value: cap.map_or_else(|| "No cap".to_string(), format_usd),
                    used: cap.map(|cap| spent.micro_usd as f32 / cap.max(1) as f32),
                    set: cap.is_some(),
                    edit_label: if cap.is_some() { "Change" } else { "Set cap" },
                },
                j + 1,
                cx,
            ));
        }
        out.push(stack().flex_none().gap(px(SECTION_INNER)).child(section_title("Caps", t)).child(list).into_any_element());
        out
    }

    /// One capped row: what it is, what it spent or its cap, a bar against the cap, and Set / Remove, or the
    /// editor when it is being edited.
    fn cap_row(&self, l: CapLine, j: usize, cx: &Context<Self>) -> Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let key = scope_key(&l.scope);
        let scope = l.scope;
        let editing = self.edit.as_ref().filter(|e| e.scope == scope);
        let fill = match l.used {
            Some(u) if u >= 1. => c.danger,
            Some(u) if u >= 0.8 => c.warning,
            _ => c.accent,
        };
        let mut top = line()
            .gap(px(12.))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(l.title.clone()))
                    .child(div().min_w_0().truncate().text_size(t.metrics.text_sm).text_color(c.text_muted).child(l.subtitle.clone())),
            )
            .child(div().flex_none().font_weight(FontWeight::MEDIUM).child(l.value.clone()));
        match editing {
            Some(edit) => {
                top = top
                    .child(div().flex_none().w(px(120.)).debug_selector(|| "settings:cap-input".into()).child(self.amount.clone()))
                    .child(action(
                        "settings:cap-save".into(),
                        small_button("usage-cap-save", "Save")
                            .variant(ButtonVariant::Primary)
                            .disabled(edit.busy)
                            .on_click(cx.listener(|page, _, window, cx| page.save_cap(window, cx))),
                    ))
                    .child(action(
                        "settings:cap-cancel".into(),
                        small_button("usage-cap-cancel", "Cancel").on_click(cx.listener(|page, _, window, cx| page.cancel_edit(window, cx))),
                    ));
            }
            None => {
                top = top
                    .child(action(
                        format!("settings:cap-edit:{key}"),
                        small_button(("usage-cap-edit", j), l.edit_label)
                            .on_click(cx.listener(move |page, _, window, cx| page.edit_cap(scope, window, cx))),
                    ))
                    .when(l.set, |d| {
                        d.child(action(
                            format!("settings:cap-clear:{key}"),
                            small_button(("usage-cap-clear", j), "Remove").on_click(cx.listener(move |page, _, _, cx| page.clear_cap(scope, cx))),
                        ))
                    });
            }
        }
        let below = editing.map(|edit| match &edit.error {
            Some(error) => error_line("settings:cap-error", error.clone(), t),
            None => div().text_size(t.metrics.text_xs).text_color(c.text_muted).child(CAP_HINT),
        });
        let spoken = format!("{} · {} · {}", l.title, l.subtitle, l.value);
        stack()
            .id(ElementId::Name(format!("usage-cap-{key}").into()))
            .debug_selector(move || format!("settings:cap:{key}"))
            .aria_label(spoken)
            .gap(px(6.))
            .px(px(ROW_INSET))
            .py(px(10.))
            .min_h(px(56.))
            .justify_center()
            .when(j > 0, |r| r.border_t_1().border_color(c.border))
            .when(editing.is_some(), |r| {
                // Escape leaves the editor, not the dialog.
                r.on_key_down(cx.listener(|page, ev: &KeyDownEvent, window, cx| {
                    if ev.keystroke.key == "escape" && !ev.keystroke.modifiers.modified() {
                        page.cancel_edit(window, cx);
                        cx.stop_propagation();
                    }
                }))
            })
            .child(top)
            .when_some(l.used.filter(|_| editing.is_none()), |d, used| d.child(bar(used, fill, c.border)))
            .children(below)
    }
}

/// A row of the caps editor.
struct CapLine {
    scope: CapScope,
    title: String,
    subtitle: String,
    /// "$4.62 of $5.00 (est.)", "$25.00", "No cap".
    value: String,
    /// Spent share of the cap, for a bar.
    used: Option<f32>,
    /// The scope has a cap of its own (Remove shows).
    set: bool,
    edit_label: &'static str,
}

/// "default", "agent:<id>", "swarm:<id>" (selectors and ids).
fn scope_key(scope: &CapScope) -> String {
    match scope {
        CapScope::Default => "default".into(),
        CapScope::Agent(id) => format!("agent:{id}"),
        CapScope::Swarm(id) => format!("swarm:{id}"),
    }
}

/// One row of Limits: a window or a figure of a provider account, in words.
struct LimitRow {
    /// `settings:limit:<provider>:<account>:<window or figure>`.
    key: String,
    label: String,
    /// "42% used", "near the limit", "$4.62", "3 turns in the last 5 h".
    value: String,
    /// "resets 2:00 pm · in 1 h 12 m", "estimated from list prices".
    detail: Option<String>,
    /// Share used (0..=1), for a bar; `None` without a number.
    used: Option<f32>,
    status: LimitStatus,
}

impl LimitRow {
    fn spoken(&self, r: &UsageReport) -> String {
        let detail = self.detail.as_ref().map(|d| format!(" · {d}")).unwrap_or_default();
        format!("{} · {} · {}: {}{detail}", provider_label(&r.provider), account_label(&r.account), self.label, self.value)
    }

    fn render(&self, r: &UsageReport, j: usize, t: &Theme) -> Stateful<Div> {
        let c = &t.colors;
        let (ink, fill) = match self.status {
            LimitStatus::Rejected => (c.danger, c.danger),
            LimitStatus::Warning => (c.warning, c.warning),
            LimitStatus::Allowed | LimitStatus::Unknown => (c.text, provider_tint(&r.provider, c)),
        };
        let key = self.key.clone();
        line()
            .id(ElementId::Name(self.key.clone().into()))
            .debug_selector(move || key)
            .aria_label(self.spoken(r))
            .gap(px(12.))
            .px(px(ROW_INSET))
            .min_h(px(52.))
            .py(px(8.))
            .when(j > 0, |d| d.border_t_1().border_color(c.border))
            .child(div().flex_none().w(px(112.)).truncate().font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_sm).child(self.label.clone()))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(6.))
                    .child(
                        line()
                            .gap(px(10.))
                            .text_size(t.metrics.text_sm)
                            .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).text_color(ink).child(self.value.clone()))
                            .child(spacer())
                            .when_some(self.detail.clone(), |d, detail| d.child(div().flex_none().text_color(c.text_muted).child(detail))),
                    )
                    .when_some(self.used, |d, used| d.child(bar(used, fill, c.border))),
            )
    }
}

/// The provider accounts mlcd reported, by provider name, a subscription before its keys.
fn reports(s: &StoreState) -> Vec<&UsageReport> {
    let mut list: Vec<&UsageReport> = s.usage.status.providers.iter().collect();
    list.sort_by_cached_key(|r| (provider_label(&r.provider).to_lowercase(), r.account != SUBSCRIPTION, r.account.clone()));
    list
}

/// "Subscription", "API key: default".
fn account_label(account: &str) -> String {
    if account == SUBSCRIPTION { "Subscription".into() } else { format!("API key: {account}") }
}

/// "42%"; never "100%" for a window that is not at its limit (as the status bar says it).
fn pct(used: f32, status: LimitStatus) -> u32 {
    let shown = used.clamp(0.0, 100.0).round() as u32;
    if shown >= 100 && !status.is_rejected() { 99 } else { shown }
}

/// A report's rows: each window, or its tokens, dollars and credits, or the turn estimate.
fn limit_rows(s: &StoreState, r: &UsageReport, now: Millis) -> Vec<LimitRow> {
    let zone = s.usage.zone;
    let key = |id: &str| format!("settings:limit:{}:{}:{id}", r.provider, r.account);
    let row = |id: &str, label: &str, value: String| LimitRow {
        key: key(id),
        label: label.into(),
        value,
        detail: None,
        used: None,
        status: LimitStatus::Unknown,
    };
    match &r.meter {
        UsageMeter::Windows { windows } => windows
            .iter()
            .map(|w| {
                // Its reset passed: nothing is known about it until the next turn.
                let stale = w.resets_at_ms.is_some_and(|at| at <= now);
                let value = match (w.used_pct, w.status) {
                    _ if stale => "nothing known since its reset".to_string(),
                    (_, LimitStatus::Rejected) => "limit reached".into(),
                    (Some(p), LimitStatus::Warning) => format!("{}% used, near the limit", pct(p, w.status)),
                    (Some(p), status) => format!("{}% used", pct(p, status)),
                    (None, LimitStatus::Unknown) => "no number given".into(),
                    (None, status) => status.label().into(),
                };
                let detail = w.resets_at_ms.map(|at| {
                    if stale {
                        format!("reset at {}", clock_text(at, now, zone))
                    } else {
                        format!("resets {} · {}", clock_text(at, now, zone), countdown_text(at, now))
                    }
                });
                LimitRow {
                    key: key(&w.id),
                    label: w.label.clone(),
                    value,
                    detail,
                    used: w.used_pct.filter(|_| !stale).map(|p| p.clamp(0.0, 100.0) / 100.),
                    status: if stale { LimitStatus::Unknown } else { w.status },
                }
            })
            .collect(),
        UsageMeter::Metered {
            input_tokens, output_tokens, cached_tokens, spent_micro_usd, cost_source, credits_left_micro_usd, credit_limit_micro_usd,
        } => {
            let mut tokens = format!("{} in · {} out", grouped(u128::from(*input_tokens)), grouped(u128::from(*output_tokens)));
            if *cached_tokens > 0 {
                tokens.push_str(&format!(" · {} cached", grouped(u128::from(*cached_tokens))));
            }
            let mut rows = vec![row("tokens", "Tokens", tokens)];
            if let Some(spent) = spent_micro_usd {
                let mut spent = row("spent", "Spent", format_usd(*spent));
                spent.detail = match cost_source {
                    CostSource::Provider => Some("the provider's figure".into()),
                    CostSource::Estimate => Some("estimated from list prices".into()),
                    CostSource::None => None,
                };
                rows.push(spent);
            }
            if let Some(left) = credits_left_micro_usd {
                let mut credits = row("credits", "Credits", format!("{} left", format_usd(*left)));
                if let Some(limit) = credit_limit_micro_usd.filter(|limit| *limit > 0) {
                    credits.detail = Some(format!("of {}", format_usd(limit)));
                    credits.used = Some(1. - (*left as f32 / limit as f32).clamp(0., 1.));
                }
                rows.push(credits);
            }
            rows
        }
        UsageMeter::Unknown { turns_5h, note } => {
            let turns = match turns_5h {
                1 => "1 turn in the last 5 h".to_string(),
                n => format!("{n} turns in the last 5 h"),
            };
            let mut estimate = row("turns", "Estimate", turns);
            estimate.detail = Some(note.as_deref().map(str::trim).filter(|n| !n.is_empty()).unwrap_or("counted by Malachite").to_string());
            vec![estimate]
        }
    }
}

/// Providers with dollars to show: their agents pay per token or spent something, or their account is metered.
fn paying_providers(s: &StoreState) -> Vec<ProviderId> {
    let mut list: Vec<ProviderId> = Vec::new();
    let agents = s.agents.values().filter(|a| s.pays_per_token(a.id)).map(|a| a.spec.provider.clone());
    let metered = s.usage.status.providers.iter().filter(|r| matches!(r.meter, UsageMeter::Metered { .. })).map(|r| r.provider.clone());
    for p in agents.chain(metered) {
        if !list.contains(&p) {
            list.push(p);
        }
    }
    list.sort_by_cached_key(|p| provider_label(p).to_lowercase());
    list
}

/// Agents with dollars or a cap of their own, the biggest spender first.
fn spenders(s: &StoreState) -> Vec<&mlc_protocol::AgentInfo> {
    let caps = &s.usage.status.caps;
    let mut list: Vec<_> = s.agents.values().filter(|a| s.pays_per_token(a.id) || caps.agents.contains_key(&a.id)).collect();
    list.sort_by(|a, b| b.meta.spend.micro_usd.cmp(&a.meta.spend.micro_usd).then_with(|| a.spec.name.cmp(&b.spec.name)).then_with(|| a.id.cmp(&b.id)));
    list
}

/// Swarms (an agent and those it spawned, two or more) and swarm caps, by root: (root, agents in it).
fn swarms(s: &StoreState) -> Vec<(AgentId, usize)> {
    let mut members: HashMap<AgentId, usize> = HashMap::new();
    for a in s.agents.values() {
        *members.entry(s.swarm_root(a.id)).or_default() += 1;
    }
    let mut list: Vec<(AgentId, usize)> = members.iter().filter(|(_, n)| **n > 1).map(|(root, n)| (*root, *n)).collect();
    for root in s.usage.status.caps.swarms.keys() {
        if !list.iter().any(|(r, _)| r == root) {
            list.push((*root, members.get(root).copied().unwrap_or(0)));
        }
    }
    let name = |id: &AgentId| s.agents.get(id).map(|a| a.spec.name.to_lowercase()).unwrap_or_default();
    list.sort_by(|a, b| name(&a.0).cmp(&name(&b.0)).then_with(|| a.0.cmp(&b.0)));
    list
}

// ── pieces ──

/// A segmented-control button (the page's halves), like the dialog's own controls.
fn segment(id: &'static str, label: &'static str, selected: bool, t: &Theme) -> Stateful<Div> {
    let c = &t.colors;
    let hover = if selected { c.selected } else { c.hover };
    let (ink, accent, focus_bg) = (c.text, c.accent, c.selected);
    line()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .aria_selected(selected)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .flex_none()
        .h(t.metrics.row_height.max(px(32.)))
        .px(px(10.))
        .rounded(px(6.))
        .border_1()
        .border_color(transparent_black())
        .whitespace_nowrap()
        .text_color(if selected { c.text } else { c.text_muted })
        .font_weight(FontWeight::MEDIUM)
        .when(selected, |d| d.bg(c.accent_subtle).border_color(c.border_strong).text_color(c.accent).font_weight(FontWeight::SEMIBOLD))
        .hover(move |s| s.bg(hover).text_color(ink))
        .focus_visible(move |s| s.bg(focus_bg).border_color(accent).text_color(ink))
        .child(label)
}

fn small_button(id: impl Into<ElementId>, label: &'static str) -> Button {
    Button::new(id, label).size(ButtonSize::Sm).variant(ButtonVariant::Subtle)
}

/// A button with a selector (kit buttons take none).
fn action(selector: String, button: Button) -> Div {
    div().flex_none().debug_selector(move || selector).child(button)
}

fn section_title(title: &'static str, t: &Theme) -> Div {
    div().flex_none().font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child(title)
}

fn chip(text: String, t: &Theme) -> Div {
    div()
        .flex_none()
        .px(px(8.))
        .py(px(2.))
        .rounded(px(5.))
        .bg(t.colors.hover)
        .text_size(t.metrics.text_xs)
        .text_color(t.colors.text_muted)
        .child(text)
}

/// A table row with an icon and a muted message.
fn note_row(icon: &'static str, message: &'static str, t: &Theme) -> Div {
    line()
        .min_h(px(ROW_HEIGHT))
        .px(px(ROW_INSET))
        .gap(px(8.))
        .text_size(t.metrics.text_sm)
        .text_color(t.colors.text_muted)
        .child(glyph(icon))
        .child(message)
}

fn error_line(selector: &'static str, text: String, t: &Theme) -> Div {
    line()
        .debug_selector(move || selector.to_string())
        .gap(px(6.))
        .px(px(ROW_INSET))
        .py(px(6.))
        .text_size(t.metrics.text_sm)
        .text_color(t.colors.danger)
        .child(glyph(ic::WARNING).text_size(px(14.)))
        .child(div().min_w_0().child(text))
}

/// A bar `used` (0..=1) full.
fn bar(used: f32, fill: Hsla, track: Hsla) -> Div {
    div().w_full().h(px(8.)).rounded_full().bg(track).child(div().h_full().w(relative(used.clamp(0., 1.))).rounded_full().bg(fill))
}

// ───────────────────────── the page before usage.v1 ─────────────────────────

// Keep the ledger in microdollars. Round only the visible labels and
// retain exact amounts in the account tooltip and accessible description.
pub(super) fn display_amount(metric: Metric, n: u128) -> String {
    if metric != Metric::Cost {
        return grouped(n);
    }
    if (1..10_000).contains(&n) {
        return "<$0.01".into();
    }
    let cents = (n + 5_000) / 10_000;
    format!("${}.{:02}", grouped(cents / 100), cents % 100)
}

/// One account's figures, for either source.
struct Account {
    /// Demo subscription (pinnable to the status bar); `None` on the daemon.
    id: Option<usize>,
    provider: ProviderId,
    name: String,
    env: Option<&'static str>,
    tokens: (u128, u128),
    quota: Option<[WindowUsage; 2]>,
}

/// The demo subscriptions, per demo provider.
fn demo_accounts(s: &StoreState, book: &Accounts) -> Vec<(ProviderId, Vec<Account>)> {
    demo_providers()
        .into_iter()
        .map(|p| {
            let group = book
                .group(&p, None)
                .into_iter()
                .map(|plan| Account {
                    id: Some(plan.id),
                    provider: p.clone(),
                    name: plan.name.clone(),
                    env: Some(ENVIRONMENTS[plan.env]),
                    tokens: plan.tokens(s),
                    quota: plan.quota(),
                })
                .collect();
            (p, group)
        })
        .collect()
}

/// Daemon: one row per provider with an account or with agents; tokens of
/// the provider's current agents (removed agents are not counted).
fn daemon_accounts(s: &StoreState, book: &Accounts) -> Vec<(ProviderId, Vec<Account>)> {
    let mut providers: Vec<ProviderId> = Vec::new();
    for plan in &book.plans {
        if !providers.contains(&plan.provider) {
            providers.push(plan.provider.clone());
        }
    }
    let mut others: Vec<ProviderId> =
        s.agents.values().map(|a| a.spec.provider.clone()).filter(|p| !providers.contains(p)).collect();
    others.sort_by_key(|p| p.to_string());
    others.dedup();
    providers.extend(others);
    providers
        .into_iter()
        .map(|p| {
            let tokens = s
                .agents
                .values()
                .filter(|a| a.spec.provider == p)
                .fold((0u128, 0u128), |(i, o), a| (i + u128::from(a.input_tokens), o + u128::from(a.output_tokens)));
            let name = book.group(&p, None).first().map_or_else(|| "Not signed in".to_string(), |plan| plan.name.clone());
            (p.clone(), vec![Account { id: None, provider: p, name, env: None, tokens, quota: None }])
        })
        .collect()
}

struct Lane {
    value: String,
    fraction: f32,
    detail: String,
    reset: Option<String>,
}

impl Lane {
    fn quota(q: WindowUsage, clock: Option<u16>) -> Self {
        let left = q.remaining();
        let reset = q.reset_at(clock);
        Self {
            value: format!("{left}%"),
            fraction: f32::from(left) / 100.,
            detail: format!("{left}% left · {}% used · Resets {reset}", q.percent),
            reset: Some(q.countdown()),
        }
    }

    fn amount(metric: Metric, exact: String, part: u128, total: u128) -> Self {
        let fraction = part as f32 / total.max(1) as f32;
        Self {
            detail: format!("{exact} · {:.1}% of this account’s total", fraction * 100.),
            value: display_amount(metric, part),
            fraction,
            reset: None,
        }
    }

    fn render(self, a: &Account, id: ElementId, pinned: bool, multiple: bool, tint: Hsla, cx: &Context<MalachiteRoot>) -> Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let mut label = format!("{} · {}", provider_label(&a.provider), a.name);
        if let Some(env) = a.env {
            label = format!("{label} · {env}");
        }
        let label = format!("{label} · {}", self.detail);
        let (accent, border) = (c.accent, c.border_strong);
        let fill = tint.opacity(0.30);
        let track = line()
            .absolute()
            .inset_0()
            .child(div().h_full().w(relative(self.fraction)).rounded(px(6.)).bg(fill))
            .child(div().flex_1().h_full().rounded_r(px(6.)).bg(pattern_slash(tint.opacity(0.15), 1., 6.)));
        let lane = line()
            .id(id)
            .relative()
            .flex_1()
            .min_w_0()
            .h(t.metrics.row_height.max(px(36.)))
            .rounded(px(7.))
            .overflow_hidden()
            .border_1()
            .border_color(if pinned { accent } else { transparent_black() })
            .bg(c.surface);
        let lane = match a.id {
            // Demo subscriptions pin to the status bar.
            Some(plan) => {
                let action = if pinned { "Unpin from status bar" } else { "Pin to status bar" };
                lane.role(Role::Button)
                    .aria_selected(pinned)
                    .aria_label(format!("{label} · {action}"))
                    .focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .tooltip(Tooltip::with_meta(label, action))
                    .hover(move |s| s.border_color(if pinned { accent } else { border }))
                    .focus_visible(move |s| s.border_color(accent))
                    .on_click(cx.listener(move |root, _, w, cx| root.settings_action(Act::Pin((!pinned).then_some(plan)), w, cx)))
            }
            None => lane.aria_label(label.clone()).tooltip(Tooltip::text(label)),
        };
        lane.child(track).child(
            line()
                .relative()
                .w_full()
                .px(px(9.))
                .gap(px(7.))
                .whitespace_nowrap()
                .text_size(t.metrics.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .when(pinned, |v| v.child(glyph(ic::PIN).text_color(c.accent)))
                .child(div().min_w_0().truncate().child(a.name.clone()))
                .when(multiple, |v| v.child(div().flex_none().child(self.value)))
                .child(spacer())
                .when(self.reset.is_none(), |v| {
                    v.child(div().flex_none().text_size(t.metrics.text_xs).child(format!("{:.1}%", self.fraction * 100.)))
                })
                .when_some(self.reset, |v, time| {
                    v.child(
                        line()
                            .flex_none()
                            .gap(px(4.))
                            .rounded(px(5.))
                            .px(px(6.))
                            .py(px(2.))
                            .text_size(t.metrics.text_xs)
                            .bg(c.background.opacity(0.9))
                            .child(glyph(ic::REFRESH).text_size(px(12.)))
                            .child(time),
                    )
                }),
        )
    }
}

impl MalachiteRoot {
    pub(super) fn usage_view(&self, d: &Settings, book: &Accounts, compact: bool, inset: f32, cx: &Context<Self>) -> AnyElement {
        // mlcd keeps usage: its page (its own entity, re-rendered by usage and the clock).
        if self.store.read(cx).can_usage() {
            return self.monitor.usage_page.clone().into_any_element();
        }
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let demo = book.is_demo();
        let metric = if demo { d.metric } else { Metric::Tokens };
        let limits = metric == Metric::Limits;
        let clock = if limits { local_minutes() } else { None };
        let sections = if demo { demo_accounts(s, book) } else { daemon_accounts(s, book) };
        let mut body = stack()
            .id("usage-content")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(inset))
            .pb(px(PAGE_VERTICAL))
            .gap(px(SECTION_GAP));
        if sections.is_empty() {
            body = body.child(table(c).child(notice(ic::USAGE, "No usage yet. Token counts appear here once your agents run.", cx)));
        }
        let mut all = Vec::new();
        for (i, (p, group)) in sections.iter().enumerate() {
            let tint = provider_tint(p, c);
            let figures: Vec<_> = if limits { Vec::new() } else { group.iter().map(|a| amounts(metric, a.tokens)).collect() };
            let decimals = (metric == Metric::Cost).then(|| precision(&figures));
            let summary = totals(&figures);
            all.push(summary);
            let heading = provider_heading(p, cx)
                .when(!demo && *p == ProviderId::ClaudeCode, |v| {
                    v.child(
                        div()
                            .id(("subscription-note", i))
                            .debug_selector(|| "settings:subscription-cost".into())
                            .px(px(8.))
                            .py(px(2.))
                            .mr(px(8.))
                            .rounded(px(5.))
                            .bg(c.hover)
                            .text_size(t.metrics.text_xs)
                            .text_color(c.text_muted)
                            .child("Subscription")
                            .tooltip(Tooltip::text("Claude Code runs on your own claude subscription: no per-token cost")),
                    )
                })
                .when(!limits && !group.is_empty(), |v| {
                    v.child(
                        line()
                            .gap(px(7.))
                            .text_size(t.metrics.text_sm)
                            .child(div().text_color(c.text_muted).child(if demo { "Total" } else { "Current agents" }))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(display_amount(metric, summary[2])))
                            .mr(px(8.)),
                    )
                })
                .child(
                    button(("configure", i), "Manage", ic::GEAR, false, Act::Manage(p.clone()), cx)
                        .aria_label(format!("Manage {}", provider_label(p))),
                );
            let mut section = stack().flex_none().gap(px(SECTION_INNER)).child(heading);
            if group.is_empty() {
                body = body.child(section.child(table(c).child(notice(ic::PLUG, "No subscriptions yet. Add one to track usage.", cx))));
                continue;
            }
            let quotas: Vec<_> = group.iter().map(|a| a.quota).collect();
            let labels = if limits { ["Weekly", "5 hours"] } else { ["Input", "Output"] };
            for (row, label) in labels.into_iter().enumerate() {
                let value = if limits {
                    let sum: usize = quotas.iter().flatten().map(|q| usize::from(q[1 - row].remaining())).sum();
                    format!("{}%", (sum + group.len() / 2) / group.len())
                } else {
                    display_amount(metric, summary[row])
                };
                let measure = stack()
                    .flex_none()
                    .w(px(if compact { 174. } else { 190. }))
                    .gap(px(2.))
                    .child(div().text_size(t.metrics.text_sm).font_weight(FontWeight::SEMIBOLD).child(label))
                    .child(
                        line()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(if value.len() > 10 { t.metrics.text_lg } else { t.metrics.text_xl + px(6.) })
                                    .line_height(t.metrics.text_xl + px(10.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(value),
                            )
                            .when(limits, |v| {
                                v.child(
                                    div()
                                        .text_color(c.text_muted)
                                        .text_size(t.metrics.text_sm)
                                        .child(if group.len() > 1 { "avg. left" } else { "left" }),
                                )
                            }),
                    );
                let mut lanes = stack().flex_1().min_w_0().gap(px(6.));
                let columns = if compact { 1 } else { 2 };
                for (chunk, accounts) in group.chunks(columns).enumerate() {
                    let mut slots = line().gap(px(8.));
                    for (k, a) in accounts.iter().enumerate() {
                        let idx = columns * chunk + k;
                        let lane = match quotas[idx].filter(|_| limits) {
                            Some(q) => Lane::quota(q[1 - row], clock),
                            None => {
                                let parts = figures.get(idx).copied().unwrap_or_default();
                                Lane::amount(metric, values(parts, decimals)[row].clone(), parts[row], parts[2])
                            }
                        };
                        let id = ElementId::NamedInteger(if row == 0 { "account-first" } else { "account-second" }.into(), (i * 64 + idx) as u64);
                        let pinned = a.id.is_some() && a.id == book.pinned;
                        slots = slots.child(lane.render(a, id, pinned, group.len() > 1, tint, cx));
                    }
                    lanes = lanes.child(slots);
                }
                section = section.child(
                    line()
                        .flex_none()
                        .gap(px(12.))
                        .px(px(ROW_INSET))
                        .py(px(12.))
                        .rounded(px(12.))
                        .border_1()
                        .border_color(c.border)
                        .child(measure)
                        .child(lanes),
                );
            }
            body = body.child(section);
        }
        let total = display_amount(metric, totals(&all)[2]);
        let (title, description, note) = match metric {
            Metric::Limits => (
                "Usage limits".to_string(),
                "Remaining quota and time until reset.",
                "Select an account to pin it to the status bar. Hover for the local reset time.".to_string(),
            ),
            Metric::Tokens if demo => (
                format!("{total} tokens"),
                "Input and output across all accounts.",
                "Bars show each account’s input and output as shares of its total tokens.".to_string(),
            ),
            Metric::Tokens => (
                format!("{total} tokens"),
                "Input and output of your current agents.",
                "Counts from the agents you have now, as they report them. A removed agent's tokens are not included. Claude Code runs on your own subscription, so no cost is shown.".to_string(),
            ),
            Metric::Cost => (
                format!("{total} estimated"),
                "Rounded to cents. Hover for exact amounts.",
                format!("Demo rates per million tokens · ${INPUT_RATE} input · ${OUTPUT_RATE} output. No charges apply."),
            ),
        };
        let mut heading = page_heading(title, description, cx);
        if demo {
            let mut modes = line().flex_none().gap(px(2.)).p(px(3.)).rounded(px(9.)).bg(c.surface);
            for (i, (m, label, key)) in [(Metric::Cost, "Cost", "cost"), (Metric::Tokens, "Tokens", "tokens"), (Metric::Limits, "Limits", "limits")]
                .into_iter()
                .enumerate()
            {
                modes = modes.child(
                    button(("metric", i), label, "", metric == m, Act::Metric(m), cx)
                        .debug_selector(move || format!("settings:metric:{key}"))
                        .w(px(if compact { 76. } else { 84. }))
                        .justify_center(),
                );
            }
            heading = heading.child(modes);
        }
        let header = stack().flex_none().px(px(inset)).pt(px(8.)).pb(px(16.)).child(heading);
        stack()
            .flex_1()
            .min_h_0()
            .debug_selector(|| "settings-page:usage".into())
            .child(header)
            .child(body)
            .child(
                line()
                    .flex_none()
                    .min_h(px(42.))
                    .gap(px(8.))
                    .border_t_1()
                    .border_color(c.border)
                    .px(px(inset))
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child(glyph(ic::INFO))
                    .child(note),
            )
            .into_any_element()
    }
}
