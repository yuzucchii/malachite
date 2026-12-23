//! Settings → *Agents & context* (cmd-6): when agents summarize their earlier turns.
//!
//! One card, "Auto-compaction": a switch (`agents.compaction.enabled`) and a slider for the share of the model's
//! window at which the older turns are summarized (`agents.compaction.threshold`, 10..=95 percent). While the
//! setting is unset each agent uses its preset's default (50% for guarded models, 70% for the others), which the
//! page calls *Automatic*; moving the slider makes it *Custom*, and "Use automatic" clears it (`null`) and puts
//! the thumb back at the default. The conversation itself is never deleted: only what the model sees shrinks.
//!
//! * The page asks the daemon for both values when it opens ([`MalachiteRoot::agents_opened`]) and shows what it
//!   answered; the controls wait for the answer. The readout follows the thumb at once; the daemon is written to
//!   once when a pointer press ends and 300 ms after the last keyboard step. A write that fails puts the control
//!   back to the saved value and says so in one line (an mlcd that cannot do it is not a crash).
//! * The writes belong to the store, not to the dialog: closing the dialog within the 300 ms still saves.
//! * The "Pragma" section below the card is its own entity (`pragma_settings.rs`).
//! * Nothing here is mock-specific: `GetSetting` / `SetSetting` are generic in the mock source too.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{AnyElement, Context, Div, ElementId, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, Styled as _, div, px};
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, ScrollExt as _, Slider, Switch, icons as ic};
use mlc_protocol::tuning::settings::{COMPACT_ENABLED, COMPACT_THRESHOLD};
use mlc_ui_state::{COMPACT_THRESHOLD_RANGE, CompactionSettings, is_unsupported};
use mlc_ui_theme::ActiveTheme as _;

use super::MalachiteRoot;
use super::settings::{PAGE_VERTICAL, ROW_INSET, SECTION_GAP, Settings, glyph, line, page_heading, stack, table};

/// How long after the last keyboard step the value is saved.
const SAVE_AFTER: Duration = Duration::from_millis(300);
/// Guarded models' and the other models' default thresholds (`CompactionPolicy::for_preset`), the slider's markers.
const GUARDED_DEFAULT: u8 = 50;
const OTHER_DEFAULT: u8 = 70;
/// Where the thumb rests while the setting is automatic.
const AUTOMATIC_SHOWN: u8 = OTHER_DEFAULT;
/// A typical window, and the two others the page names.
const WINDOW: u64 = 128_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    /// Not asked yet (the page was never opened) or the answer is on its way.
    Loading,
    Ready,
    /// The daemon did not answer: the defaults are shown, with a message.
    Failed,
}

/// What the page needs besides the store (it lives in the open Settings dialog and goes with it).
pub(super) struct PageState {
    load: Load,
    /// What the controls show.
    enabled: bool,
    threshold: Option<u8>,
    /// What the daemon holds (what the controls go back to when a write fails).
    saved: CompactionSettings,
    /// The user changed something before the answer came: the answer does not overwrite it.
    touched: bool,
    /// One line under the card: why a value is shown unchanged.
    note: Option<SharedString>,
    /// Counts the page's moves of the slider; a pending save runs only if it is still the latest.
    moves: Rc<Cell<u64>>,
    /// Counts loads, so an old answer is ignored.
    loads: u64,
}

impl Default for PageState {
    fn default() -> Self {
        Self {
            load: Load::Loading,
            enabled: true,
            threshold: None,
            saved: CompactionSettings::default(),
            touched: false,
            note: None,
            moves: Rc::new(Cell::new(0)),
            loads: 0,
        }
    }
}

/// An error text for people: no `Code: ` prefix, and a daemon that predates the request is said so.
fn plain(error: &str) -> String {
    if is_unsupported(error) {
        return "this version of mlcd does not support it, update mlcd".into();
    }
    const CODES: [&str; 6] = ["BadRequest: ", "NotFound: ", "Conflict: ", "Unauthorized: ", "Unavailable: ", "Internal: "];
    CODES.iter().find_map(|c| error.strip_prefix(c)).unwrap_or(error).to_string()
}

impl MalachiteRoot {
    /// The page was opened (or switched to): ask the daemon for the current values.
    pub(super) fn agents_opened(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_mut() else { return };
        let ui = &mut d.agents;
        ui.loads += 1;
        let load = ui.loads;
        ui.load = Load::Loading;
        ui.touched = false;
        ui.note = None;
        let task = self.store.update(cx, |s, cx| s.compaction_settings(cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |root, cx| {
                let Some(ui) = root.settings.as_mut().map(|d| &mut d.agents).filter(|ui| ui.loads == load) else { return };
                match result {
                    Ok(settings) => {
                        ui.saved = settings;
                        if !ui.touched {
                            ui.enabled = settings.enabled;
                            ui.threshold = settings.threshold;
                        }
                        ui.load = Load::Ready;
                    }
                    Err(e) => {
                        ui.load = Load::Failed;
                        ui.note = Some(format!("Could not read the current setting: {}. The defaults are shown.", plain(&e)).into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Somebody wrote a setting, here or elsewhere. What was moved here and is not stored yet stays as it is shown.
    pub(super) fn agents_setting_changed(&mut self, key: &str, cx: &mut Context<Self>) {
        if ![COMPACT_ENABLED, COMPACT_THRESHOLD].contains(&key) || !self.settings.as_ref().is_some_and(|d| d.agents.load == Load::Ready) {
            return;
        }
        let task = self.store.update(cx, |s, cx| s.compaction_settings(cx));
        cx.spawn(async move |this, cx| {
            let Ok(now) = task.await else { return };
            let _ = this.update(cx, |root, cx| {
                let Some(ui) = root.settings.as_mut().map(|d| &mut d.agents).filter(|ui| ui.load == Load::Ready) else { return };
                if ui.enabled == ui.saved.enabled {
                    ui.enabled = now.enabled;
                }
                if ui.threshold == ui.saved.threshold {
                    ui.threshold = now.threshold;
                }
                ui.saved = now;
                cx.notify();
            });
        })
        .detach();
    }

    /// The slider moved (a drag, a click or a key): show it now, save later.
    fn agents_moved(&mut self, value: f32, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_mut() else { return };
        let ui = &mut d.agents;
        let (lo, hi) = COMPACT_THRESHOLD_RANGE;
        ui.threshold = Some((value.round() as u8).clamp(lo, hi));
        ui.touched = true;
        ui.note = None;
        self.agents_save_later(Some(SAVE_AFTER), cx);
        cx.notify();
    }

    /// A pointer press on the slider ended: save what it shows now. Pressing the thumb without moving it changes
    /// nothing (an automatic setting stays automatic).
    fn agents_released(&mut self, cx: &mut Context<Self>) {
        self.agents_save_later(None, cx);
    }

    /// "Use automatic": clear the setting and put the thumb back at the default.
    fn agents_use_automatic(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_mut() else { return };
        d.agents.threshold = None;
        d.agents.touched = true;
        d.agents.note = None;
        self.agents_save_later(None, cx);
        cx.notify();
    }

    /// The switch.
    fn agents_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_mut() else { return };
        let ui = &mut d.agents;
        ui.enabled = on;
        ui.touched = true;
        ui.note = None;
        let task = self.store.update(cx, |s, cx| s.set_compaction_enabled(on, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |root, cx| {
                let Some(ui) = root.settings.as_mut().map(|d| &mut d.agents) else { return };
                match result {
                    Ok(()) => ui.saved.enabled = on,
                    Err(e) => {
                        if ui.enabled == on {
                            ui.enabled = ui.saved.enabled;
                            ui.note = Some(format!("Could not save the setting: {}. It is shown as it was.", plain(&e)).into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Write the threshold the page shows, after `delay` unless the slider moved again meanwhile. The write goes
    /// to the store even when the dialog has been closed in the meantime.
    fn agents_save_later(&mut self, delay: Option<Duration>, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_ref() else { return };
        let moves = d.agents.moves.clone();
        moves.set(moves.get() + 1);
        let (mine, target) = (moves.get(), d.agents.threshold);
        cx.spawn(async move |this, cx| {
            if let Some(delay) = delay {
                cx.background_executor().timer(delay).await;
            }
            let _ = this.update(cx, |root, cx| {
                if moves.get() == mine {
                    root.agents_save(target, mine, cx)
                }
            });
        })
        .detach();
    }

    fn agents_save(&mut self, target: Option<u8>, mine: u64, cx: &mut Context<Self>) {
        if self.settings.as_ref().is_some_and(|d| d.agents.saved.threshold == target) {
            return;
        }
        let task = self.store.update(cx, |s, cx| s.set_compaction_threshold(target, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |root, cx| {
                let Some(ui) = root.settings.as_mut().map(|d| &mut d.agents) else { return };
                match result {
                    Ok(()) => ui.saved.threshold = target,
                    // Only the latest move puts the control back: an older failure is followed by a newer write.
                    Err(e) if ui.moves.get() == mine => {
                        ui.threshold = ui.saved.threshold;
                        ui.note = Some(format!("Could not save the setting: {}. It is shown as it was.", plain(&e)).into());
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn agents_view(&self, d: &Settings, inset: f32, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let ui = &d.agents;
        let waiting = ui.load == Load::Loading;
        let paused = !ui.enabled;
        let percent = ui.threshold.unwrap_or(AUTOMATIC_SHOWN);

        // ── the switch ──
        let switch = line()
            .min_h(px(64.))
            .gap(px(16.))
            .py(px(12.))
            .px(px(ROW_INSET))
            .child(glyph(ic::COMPACT).text_size(px(20.)).text_color(c.text_muted))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().font_weight(FontWeight::MEDIUM).child("Summarize earlier turns automatically"))
                    .child(
                        div()
                            .text_size(t.metrics.text_sm)
                            .text_color(c.text_muted)
                            .child("When a conversation gets long, the older part is replaced by a summary in what the model reads."),
                    ),
            )
            .child(
                div().debug_selector(|| "agents:switch".into()).child(
                    Switch::new("agents-compaction-enabled", ui.enabled)
                        .aria_label("Summarize earlier turns automatically")
                        .disabled(waiting)
                        .on_change(cx.listener(|root, on: &bool, _, cx| root.agents_enabled(*on, cx))),
                ),
            );

        // ── the slider ──
        let readout = div()
            .id("agents-readout")
            .debug_selector(|| "agents:readout".into())
            .role(Role::Status)
            .aria_label(format!("Summarize at {percent} percent of the window"))
            .flex_none()
            .text_size(px(30.))
            .line_height(px(34.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(if paused { c.text_faint } else { c.text })
            .child(format!("{percent}%"));
        let slider_head = line()
            .gap(px(12.))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().font_weight(FontWeight::MEDIUM).child("Summarize when the prompt reaches"))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child("a share of the model's context window")),
            )
            .child(readout);
        let (lo, hi) = COMPACT_THRESHOLD_RANGE;
        let slider = div().debug_selector(|| "agents:slider".into()).pt(px(4.)).child(
            Slider::new("agents-compaction-threshold")
                .value(f32::from(percent))
                .range(f32::from(lo), f32::from(hi))
                .step(1.)
                .markers(vec![(f32::from(GUARDED_DEFAULT), "guarded models"), (f32::from(OTHER_DEFAULT), "other models")])
                .disabled(paused || waiting)
                .aria_label("Auto-compaction threshold, percent of the context window")
                .on_change(cx.listener(|root, v: &f32, _, cx| root.agents_moved(*v, cx)))
                .on_release(cx.listener(|root, _: &f32, _, cx| root.agents_released(cx))),
        );
        let concrete = div()
            .id("agents-concrete")
            .debug_selector(|| "agents:concrete".into())
            .text_size(t.metrics.text_sm)
            .text_color(c.text_muted)
            .child(if paused { "Paused while automatic summarizing is off. Turn the switch on to choose when agents summarize.".to_string() } else { window_line(percent) });
        let slider_row = stack()
            .gap(px(8.))
            .py(px(14.))
            .px(px(ROW_INSET))
            .border_t_1()
            .border_color(c.border)
            .child(slider_head)
            .child(slider)
            .child(div().h(px(2.)))
            .child(concrete);

        // ── automatic or custom ──
        let custom = ui.threshold.is_some();
        let pill = div()
            .id("agents-mode")
            .debug_selector(|| "agents:mode".into())
            .role(Role::Status)
            .aria_label(if custom { format!("Custom: {percent}%") } else { "Automatic".to_string() })
            .flex_none()
            .px(px(9.))
            .py(px(2.))
            .rounded_full()
            .text_size(t.metrics.text_sm)
            .font_weight(FontWeight::SEMIBOLD)
            .bg(if custom { c.warning.opacity(0.16) } else { c.accent_subtle })
            .text_color(if custom { c.warning } else { c.accent })
            .child(if custom { format!("Custom: {percent}%") } else { "Automatic".into() });
        let mode_text = if custom {
            "Every agent that has no setting of its own summarizes at this share.".to_string()
        } else {
            format!("Nothing is stored: each agent uses the default of its preset, {GUARDED_DEFAULT}% for guarded models and {OTHER_DEFAULT}% otherwise.")
        };
        let mode_row = line()
            .gap(px(12.))
            .py(px(12.))
            .px(px(ROW_INSET))
            .border_t_1()
            .border_color(c.border)
            .child(pill)
            .child(div().flex_1().min_w_0().text_size(t.metrics.text_sm).text_color(c.text_muted).child(mode_text))
            .when(custom, |row| {
                row.child(div().flex_none().debug_selector(|| "agents:use-automatic".into()).child(
                    Button::new(ElementId::Name("agents-use-automatic".into()), "Use automatic")
                        .variant(ButtonVariant::Outline)
                        .size(ButtonSize::Sm)
                        .icon(ic::REFRESH)
                        .disabled(waiting)
                        .tooltip("Stop overriding: each agent goes back to its preset's default")
                        .on_click(cx.listener(|root, _, _, cx| root.agents_use_automatic(cx))),
                ))
            });

        let reassurance = div()
            .px(px(ROW_INSET))
            .py(px(12.))
            .border_t_1()
            .border_color(c.border)
            .text_size(t.metrics.text_sm)
            .text_color(c.text_muted)
            .child("Older turns become a summary; your conversation is never deleted. An agent can have its own setting in its dialog.");

        let card = table(c).child(switch).child(slider_row).child(mode_row).child(reassurance);
        let note = ui.note.clone().map(|text| {
            line()
                .id("agents-note")
                .debug_selector(|| "agents:note".into())
                .role(Role::Alert)
                .aria_label(text.clone())
                .gap(px(8.))
                .text_size(t.metrics.text_sm)
                .text_color(c.warning)
                .child(glyph(ic::WARNING))
                .child(div().flex_1().min_w_0().child(text))
        });

        stack()
            .debug_selector(|| "settings-page:agents".into())
            .flex_1()
            .min_h_0()
            .scroll_y("agents-body")
            .px(px(inset))
            .py(px(PAGE_VERTICAL))
            .gap(px(SECTION_GAP))
            .child(page_heading("Agents & context", "How agents keep long conversations within what the model can read.", cx))
            .child(section("Auto-compaction", card, cx))
            .children(note)
            .children(self.pragma_section(d, cx))
            .into_any_element()
    }
}

fn section(title: &'static str, content: Div, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    stack()
        .flex_none()
        .gap(px(8.))
        .child(line().h(px(32.)).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child(title))
        .child(content)
}

/// `1234567` as `1,234,567`.
fn grouped(n: u64) -> String {
    let mut digits = n.to_string();
    let mut at = digits.len();
    while at > 3 {
        at -= 3;
        digits.insert(at, ',');
    }
    digits
}

/// What a threshold means in tokens: the typical 128,000-token window, and the larger ones models have.
fn window_line(percent: u8) -> String {
    let of = |window: u64| grouped(window * u64::from(percent) / 100);
    format!(
        "Summarize when the prompt reaches {percent}% of the window: about {} of {} tokens (a 200k model: {}; a 1M model: {})",
        of(WINDOW),
        grouped(WINDOW),
        of(200_000),
        of(1_000_000)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_threshold_is_spelled_out_in_tokens() {
        assert_eq!(
            window_line(70),
            "Summarize when the prompt reaches 70% of the window: about 89,600 of 128,000 tokens (a 200k model: 140,000; a 1M model: 700,000)"
        );
        assert!(window_line(95).contains("121,600"));
    }
}
