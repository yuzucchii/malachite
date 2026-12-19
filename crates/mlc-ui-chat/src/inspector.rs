//! Shared presentation for the two project-scoped code inspectors (Diff and Symbols).
#![allow(dead_code)] // used by the diff/symbols views
use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    App, Bounds, Context, Div, Entity, FontWeight, Hsla, KeyDownEvent, Pixels, Point, SharedString, Window, div, point, prelude::*, px,
};
use mlc_protocol::{AgentId, AgentInfo, AgentStats, Millis};
use mlc_ui_kit::{Button, ButtonSize, InputEvent, TextInput, icons};
use mlc_ui_state::AppStore;
use mlc_ui_theme::ActiveTheme;

pub(crate) fn row() -> Div {
    div().flex().items_center().min_w_0()
}
pub(crate) fn column() -> Div {
    div().flex().flex_col().min_w_0().min_h_0()
}
pub(crate) fn glyph(icon: &'static str, color: Hsla) -> Div {
    div()
        .flex_none()
        .font_family(icons::FONT)
        .font_weight(FontWeight::NORMAL)
        .text_size(px(16.))
        .line_height(px(20.))
        .text_color(color)
        .child(icon)
}

/// Bounds captured while the widget lays out (window coordinates).
pub(crate) type BoundsCell = Rc<Cell<Option<Bounds<Pixels>>>>;

/// Shift+F10 or the Menu key, without other modifiers: open the selected
/// row's context menu (the same keys as nav's lists, the app's panels and
/// the kit's text input).
pub(crate) fn context_key(ev: &KeyDownEvent) -> bool {
    let m = ev.keystroke.modifiers;
    !m.alt
        && !m.control
        && !m.platform
        && !m.function
        && matches!((m.shift, ev.keystroke.key.as_str()), (true, "f10") | (false, "contextmenu" | "menu"))
}

/// Where a menu opened from the keyboard goes: under `row` (as nav's
/// sidebar rows do), kept inside the list's `viewport`. Without a laid-out
/// row, just inside the `panel`. Never the pointer, which may be anywhere.
pub(crate) fn keyboard_menu_position(row: Option<(Bounds<Pixels>, Bounds<Pixels>)>, panel: Option<Bounds<Pixels>>) -> Point<Pixels> {
    match (row, panel) {
        (Some((row, viewport)), _) => point(row.left() + px(28.), row.bottom().clamp(viewport.top(), viewport.bottom())),
        (None, Some(panel)) => point(panel.left() + px(12.), panel.top() + px(12.)),
        (None, None) => Point::default(),
    }
}

/// Measure the actual widget rather than the window. A docked panel can be
/// short even at fullscreen, and expanding detail should never hide its list.
/// The panel's bounds go to `panel` (keyboard menus open inside it).
pub(crate) fn frame<T: 'static>(compact: bool, set: fn(&mut T, bool), panel: &BoundsCell, cx: &Context<T>) -> Div {
    let panel_cell = panel.clone();
    let weak = cx.entity().downgrade();
    let t = cx.theme();
    let cutoff = px(460.) + (t.metrics.text_base - px(14.)).max(px(0.)) * 9.;
    div()
        .size_full()
        .overflow_hidden()
        .font_family(t.fonts.ui.clone())
        .text_color(t.colors.text)
        .text_size(t.metrics.text_base)
        .on_children_prepainted(move |bounds, w, cx| {
            panel_cell.set(bounds.first().copied());
            if let Some(panel) = bounds.first() {
                let short = panel.size.height < cutoff;
                if short != compact {
                    let weak = weak.clone();
                    w.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            set(this, short);
                            cx.notify();
                        });
                    });
                }
            }
        })
}

pub(crate) fn caption(text: impl Into<SharedString>, cx: &App) -> Div {
    let t = cx.theme();
    let text: SharedString = text.into();
    div()
        .min_w_0()
        .truncate()
        .text_size(t.metrics.text_xs)
        .text_color(t.colors.text_muted)
        .child(text)
}

pub(crate) fn search(input: &Entity<TextInput>, window: &gpui::Window, cx: &App) -> Div {
    mlc_ui_kit::panel::search(input, window, cx).flex_1()
}

pub(crate) fn notice(icon: &'static str, title: &'static str, detail: impl Into<SharedString>, cx: &App) -> Div {
    let t = cx.theme();
    let detail: SharedString = detail.into();
    let color = if icon == icons::ERROR {
        t.colors.danger
    } else {
        t.colors.accent
    };
    column()
        .w_full()
        .flex_none()
        .p(px(16.))
        .gap(px(8.))
        .child(
            row()
                .gap(px(9.))
                .child(glyph(icon, color))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title)),
        )
        .child(
            div()
                .text_size(t.metrics.text_sm)
                .line_height(t.metrics.text_sm + px(7.))
                .text_color(t.colors.text_muted)
                .child(detail),
        )
}

// ─────────────────────────── an agent's performance ───────────────────────────

/// `2026-12-18` (UTC: the chat crate has no time-zone database, and a day is all the line needs).
fn utc_date(ms: Millis) -> String {
    // Days since 1970-01-01 to a civil date (Hinnant's algorithm); every step is on bounded integers.
    let z = (ms / 86_400_000) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn turn_time(ms: u32) -> String {
    if ms == 0 {
        "-".into()
    } else if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", f64::from(ms) / 1000.0)
    }
}

/// "3 of 5" and the failure rate, for the one line people read first.
fn failures(stats: &AgentStats) -> String {
    if stats.turns == 0 {
        return "-".into();
    }
    format!("{}% ({} of {})", (stats.failure_rate() * 100.0).round() as u32, stats.failed_turns, stats.turns)
}

/// The Performance block of an agent's inspector: what it has done, a warning when it is failing, and the way to let
/// it go (Fire asks for a reason and confirms in place) or to hire it back. Talks to the daemon only through the
/// store; the nav panel's Fire dialog does the same from its side (`mlc-ui-nav` and this crate never import each other).
pub struct PerformancePanel {
    agent: AgentId,
    reason: Entity<TextInput>,
    confirming: bool,
    busy: bool,
    error: Option<String>,
}

impl PerformancePanel {
    pub fn new(agent: AgentId, cx: &mut Context<Self>) -> Self {
        let reason = cx.new(|cx| TextInput::single_line(cx).field("Reason").placeholder("Why? It is posted in its room"));
        // Enter is not "Fire": a stray Enter in an empty field must not let anyone go.
        cx.subscribe(&reason, |this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Changed) {
                this.error = None;
                cx.notify();
            }
        })
        .detach();
        Self { agent, reason, confirming: false, busy: false, error: None }
    }

    /// Show the reason field and the "Fire" / "Keep" buttons.
    pub fn ask(&mut self, cx: &mut Context<Self>) {
        self.confirming = true;
        self.error = None;
        cx.notify();
    }

    /// "Keep": nothing is sent.
    pub fn keep(&mut self, cx: &mut Context<Self>) {
        self.confirming = false;
        self.error = None;
        self.reason.update(cx, |r, cx| r.clear(cx));
        cx.notify();
    }

    /// "Fire": send the typed reason. The panel closes the confirmation once the daemon accepted.
    pub fn fire(&mut self, cx: &mut Context<Self>) {
        if self.busy || !self.confirming {
            return;
        }
        let reason = self.reason.read(cx).text().trim().to_string();
        let reason = (!reason.is_empty()).then_some(reason);
        self.busy = true;
        self.error = None;
        cx.notify();
        let agent = self.agent;
        let task = AppStore::global(cx).update(cx, |s, cx| s.fire_agent(agent, reason, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(()) => {
                        this.confirming = false;
                        this.reason.update(cx, |r, cx| r.clear(cx));
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn rehire(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let agent = self.agent;
        let task = AppStore::global(cx).update(cx, |s, cx| s.rehire_agent(agent, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                if let Err(e) = res {
                    this.error = Some(e);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn stat(label: &'static str, value: String, warn: bool, cx: &App) -> Div {
        let t = cx.theme();
        row()
            .gap(px(8.))
            .child(div().flex_1().min_w_0().truncate().text_color(t.colors.text_muted).child(label))
            .child(div().flex_none().text_color(if warn { t.colors.warning } else { t.colors.text }).child(value))
    }

    fn lines(a: &AgentInfo, cx: &App) -> Div {
        let stats = &a.meta.stats;
        let bad = stats.underperforming();
        column()
            .gap(px(4.))
            .child(Self::stat("Turns", stats.turns.to_string(), false, cx))
            .child(Self::stat("Failure rate", failures(stats), bad && stats.failure_rate() >= 0.5, cx))
            .child(Self::stat("Tool errors", format!("{} of {} calls", stats.tool_errors, stats.tool_calls), bad && stats.tool_errors > 0, cx))
            .child(Self::stat("Loops stopped", stats.loops.to_string(), false, cx))
            .child(Self::stat("Compactions", stats.compactions.to_string(), false, cx))
            .child(Self::stat("Tokens saved", crate::model::compact_count(stats.saved_tokens), false, cx))
            .child(Self::stat("Average turn", turn_time(stats.avg_turn_ms), false, cx))
    }
}

impl Render for PerformancePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = AppStore::global(cx);
        let Some(a) = store.read(cx).agents.get(&self.agent).cloned() else {
            return div().into_any_element();
        };
        let t = cx.theme();
        let c = &t.colors;
        let id = a.id;
        let warning = |text: SharedString| {
            row()
                .gap(px(8.))
                .items_start()
                .text_color(c.warning)
                .child(glyph(icons::WARNING, c.warning))
                .child(div().flex_1().min_w_0().child(text))
        };
        let tail = if let Some(f) = &a.meta.fired {
            let reason = f.reason.trim();
            let note = if reason.is_empty() {
                format!("Let go on {}", utc_date(f.ms))
            } else {
                format!("Let go on {}: {reason}", utc_date(f.ms))
            };
            column()
                .gap(px(8.))
                .child(div().text_color(c.text_muted).child(note).debug_selector(|| "performance-fired".into()))
                .child(
                    row().child(
                        Button::subtle(SharedString::from(format!("rehire-{id}")), "Rehire")
                            .size(ButtonSize::Sm)
                            .icon(icons::UNDO)
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.rehire(cx))),
                    ),
                )
        } else if self.confirming {
            column()
                .gap(px(8.))
                .child(div().font_weight(FontWeight::SEMIBOLD).text_color(c.text).child(format!("Let @{} go?", a.spec.name)))
                .child(self.reason.clone())
                .child(
                    row()
                        .gap(px(6.))
                        .child(
                            Button::danger(SharedString::from(format!("fire-{id}")), if self.busy { "Working…" } else { "Fire" })
                                .size(ButtonSize::Sm)
                                .icon(icons::FIRE_AGENT)
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _, _, cx| this.fire(cx))),
                        )
                        .child(
                            Button::ghost(SharedString::from(format!("keep-{id}")), "Keep")
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(|this, _, _, cx| this.keep(cx))),
                        ),
                )
        } else {
            let fire = Button::subtle(SharedString::from(format!("ask-fire-{id}")), "Fire…")
                .size(ButtonSize::Sm)
                .icon(icons::FIRE_AGENT)
                .tooltip(format!("Fire @{}", a.spec.name))
                .on_click(cx.listener(|this, _, _, cx| this.ask(cx)));
            column()
                .gap(px(8.))
                .when(a.meta.stats.underperforming(), |d| {
                    d.child(
                        warning("Failing most of its turns: consider letting it go".into())
                            .debug_selector(|| "performance-warning".into()),
                    )
                })
                .child(row().child(fire))
        };
        column()
            .gap(px(8.))
            .text_size(t.metrics.text_xs)
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(c.text).child("Performance"))
            .child(Self::lines(&a, cx))
            .child(tail)
            .when_some(self.error.clone(), |d, e| d.child(warning(e.into())))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use mlc_ui_state::{MockOptions, MockSource};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn dates_are_calendar_dates_including_leap_days() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(951_782_400_000), "2000-02-29");
        assert_eq!(utc_date(1_798_156_800_000), "2026-12-25");
        assert_eq!(utc_date(u64::MAX).len(), 15, "the far end does not overflow");
    }

    #[test]
    fn the_failure_line_does_not_divide_by_zero() {
        assert_eq!(failures(&AgentStats::default()), "-");
        let s = AgentStats { turns: 5, failed_turns: 3, ..Default::default() };
        assert_eq!(failures(&s), "60% (3 of 5)");
    }

    fn connected(cx: &mut TestAppContext) -> (Entity<AppStore>, AgentId) {
        let (store, _, agent) = connected_with_source(cx);
        (store, agent)
    }

    fn connected_with_source(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<MockSource>, AgentId) {
        let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
        let store = cx.update(|cx| {
            mlc_ui_theme::init(cx);
            mlc_ui_kit::init(cx);
            AppStore::init(src.clone(), cx)
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| s.agents.len() >= 2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let agent = store.read_with(cx, |s, _| s.agents.values().min_by_key(|a| (a.created_ms, a.id)).map(|a| a.id).unwrap());
        (store, src, agent)
    }

    fn wait(cx: &mut TestAppContext, mut done: impl FnMut(&TestAppContext) -> bool) {
        for _ in 0..400 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition not reached");
    }

    #[gpui::test]
    fn fire_in_the_inspector_sends_the_reason_and_rehire_undoes_it(cx: &mut TestAppContext) {
        let (store, agent) = connected(cx);
        let panel = cx.new(|cx| PerformancePanel::new(agent, cx));
        // Fire without asking first does nothing.
        panel.update(cx, |p, cx| p.fire(cx));
        cx.run_until_parked();
        assert!(store.read_with(cx, |s, _| s.agents[&agent].meta.fired.is_none()));

        panel.update(cx, |p, cx| {
            p.ask(cx);
            p.reason.update(cx, |r, cx| r.set_text(" too many failed edits ", cx));
        });
        panel.update(cx, |p, cx| p.fire(cx));
        wait(cx, |cx| store.read_with(cx, |s, _| s.agents[&agent].meta.fired.is_some()));
        store.read_with(cx, |s, _| assert_eq!(s.agents[&agent].meta.fired.as_ref().unwrap().reason, "too many failed edits"));
        wait(cx, |cx| !panel.read_with(cx, |p, _| p.confirming));

        panel.update(cx, |p, cx| p.rehire(cx));
        wait(cx, |cx| store.read_with(cx, |s, _| s.agents[&agent].meta.fired.is_none()));
    }

    #[gpui::test]
    fn keep_closes_the_confirmation_and_sends_nothing(cx: &mut TestAppContext) {
        let (store, agent) = connected(cx);
        let panel = cx.new(|cx| PerformancePanel::new(agent, cx));
        panel.update(cx, |p, cx| {
            p.ask(cx);
            p.reason.update(cx, |r, cx| r.set_text("never mind", cx));
            p.keep(cx);
        });
        panel.update(cx, |p, cx| p.fire(cx));
        std::thread::sleep(Duration::from_millis(30));
        cx.run_until_parked();
        assert!(store.read_with(cx, |s, _| s.agents[&agent].meta.fired.is_none()));
        assert!(!panel.read_with(cx, |p, _| p.confirming));
    }

    /// The block draws for a healthy, a failing and a fired agent, and says what it should.
    #[gpui::test]
    fn the_block_warns_when_failing_and_names_the_reason_when_fired(cx: &mut TestAppContext) {
        let (store, src, agent) = connected_with_source(cx);
        let (_panel, vcx) = cx.add_window_view(|_, cx| PerformancePanel::new(agent, cx));
        vcx.run_until_parked();
        let upsert = |vcx: &mut gpui::VisualTestContext, edit: &dyn Fn(&mut AgentInfo)| {
            let mut a = store.read_with(vcx, |s, _| s.agents[&agent].clone());
            edit(&mut a);
            src.emit(mlc_protocol::Event::AgentUpserted(a));
            for _ in 0..50 {
                vcx.run_until_parked();
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        assert!(vcx.debug_bounds("performance-warning").is_none(), "a new agent is not warned about");
        upsert(vcx, &|a| a.meta.stats = AgentStats { turns: 10, failed_turns: 7, tool_calls: 4, tool_errors: 1, ..Default::default() });
        assert!(store.read_with(vcx, |s, _| s.agents[&agent].meta.stats.underperforming()));
        assert!(vcx.debug_bounds("performance-warning").is_some(), "the warning line is drawn for an underperforming agent");

        upsert(vcx, &|a| a.meta.stats = AgentStats { turns: 10, failed_turns: 1, ..Default::default() });
        assert!(vcx.debug_bounds("performance-warning").is_none());

        upsert(vcx, &|a| a.meta.fired = Some(mlc_protocol::Fired { reason: "loops".into(), by: None, ms: 0 }));
        assert!(vcx.debug_bounds("performance-fired").is_some(), "a fired agent shows when and why");
        assert!(vcx.debug_bounds("performance-warning").is_none());
    }
}
