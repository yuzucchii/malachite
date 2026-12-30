//! The inspector's **Autonomy** block (docs/specs/autonomy.md §3.7, §5.6): the agent's goal and timed nudge in English,
//! its other watches, and "Plans from this agent: Ask me / Approve the next one / Always approve"
//! (setting `agent.<id>.plans`). Talks to the daemon only through the store.

use gpui::{App, Context, FontWeight, SharedString, Window, div, prelude::*, px};
use mlc_protocol::AgentId;
use mlc_protocol::tuning::settings;
use mlc_protocol::watch::{Watch, WatchDo, WatchKind};
use mlc_ui_kit::{Button, ButtonSize};
use mlc_ui_state::AppStore;
use mlc_ui_theme::ActiveTheme;

use super::{column, row};

/// The three answers of `agent.<id>.plans`, with their button words.
pub const PLAN_CHOICES: &[(&str, &str)] = &[("ask", "Ask me"), ("next", "Approve the next one"), ("always", "Always approve")];

/// One watch that is not the goal or the nudge, in English: "When it goes idle: tell you: \"…\"".
pub fn watch_line(w: &Watch) -> String {
    let what = match &w.action {
        WatchDo::Nudge { text: Some(t) } if !t.trim().is_empty() => format!("nudge it: \"{}\"", t.trim()),
        WatchDo::Nudge { .. } => "nudge it".to_string(),
        WatchDo::TellCoordinator { .. } => "tell @chordinator".to_string(),
        WatchDo::NotifyOwner { text } if !text.trim().is_empty() => format!("tell you: \"{}\"", text.trim()),
        WatchDo::NotifyOwner { .. } => "tell you".to_string(),
    };
    let state = if w.state.is_active() { String::new() } else { format!(" ({})", w.state.word()) };
    format!("When it {}: {what}{state}", w.on.describe())
}

/// The setting value read back as one of [`PLAN_CHOICES`] (anything else, or unset, is "ask").
pub fn plan_choice(value: Option<&serde_json::Value>) -> &'static str {
    match value.and_then(|v| v.as_str()).map(|s| s.trim().to_ascii_lowercase()) {
        Some(s) if s == "next" => "next",
        Some(s) if s == "always" => "always",
        _ => "ask",
    }
}

/// The agent's goal and nudge, then its other watches, one line each.
fn lines_of(agent: AgentId, cx: &App) -> Vec<String> {
    let store = AppStore::global(cx).read(cx);
    let chips = store.autonomy_chips(agent, mlc_protocol::now_ms()).into_iter().map(|c| c.text);
    let others = store.watches_of(agent).into_iter().filter(|w| w.kind == WatchKind::Custom && w.state.is_live()).map(watch_line);
    chips.chain(others).collect()
}

pub struct AutonomyPanel {
    agent: AgentId,
    /// `agent.<id>.plans` as last read or written.
    plans: &'static str,
    error: Option<String>,
}

impl AutonomyPanel {
    pub fn new(agent: AgentId, cx: &mut Context<Self>) -> Self {
        // The store wakes with every word of every room: only a change of the lines shown is a reason to draw.
        let mut shown = lines_of(agent, cx);
        cx.observe(&AppStore::global(cx), move |_, _, cx| {
            let lines = lines_of(agent, cx);
            if lines != shown {
                shown = lines;
                cx.notify();
            }
        })
        .detach();
        let task = AppStore::global(cx).update(cx, |s, cx| s.get_setting(settings::agent_plans(&agent), cx));
        cx.spawn(async move |this, cx| {
            if let Ok(v) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.plans = plan_choice(v.as_ref());
                    cx.notify();
                });
            }
        })
        .detach();
        Self { agent, plans: "ask", error: None }
    }

    /// The choice shown: "ask", "next" or "always".
    pub fn plans(&self) -> &'static str { self.plans }

    /// Write `agent.<id>.plans`.
    pub fn set_plans(&mut self, choice: &'static str, cx: &mut Context<Self>) {
        if self.plans == choice {
            return;
        }
        let before = self.plans;
        self.plans = choice;
        self.error = None;
        cx.notify();
        let task = AppStore::global(cx).update(cx, |s, cx| s.set_setting(settings::agent_plans(&self.agent), serde_json::json!(choice), cx));
        cx.spawn(async move |this, cx| {
            if let Err(e) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.plans = before;
                    this.error = Some(e);
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl Render for AutonomyPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = lines_of(self.agent, cx);
        let t = cx.theme();
        let c = &t.colors;
        let id = self.agent;
        let muted = |text: String| div().text_color(c.text_muted).child(text);
        let mut lines = column().gap(px(4.)).debug_selector(|| "autonomy-lines".into());
        if shown.is_empty() {
            lines = lines.child(muted("No goal or timed nudge. Set one with /goal or /nudge.".into()));
        }
        for text in shown {
            lines = lines.child(div().text_color(c.text).child(text));
        }
        let mut buttons = row().gap(px(6.)).flex_wrap();
        for (value, label) in PLAN_CHOICES {
            let chosen = self.plans == *value;
            let name = SharedString::from(format!("plans-{value}-{id}"));
            let button = if chosen { Button::primary(name, *label) } else { Button::subtle(name, *label) };
            let value: &'static str = value;
            buttons = buttons.child(button.size(ButtonSize::Sm).on_click(cx.listener(move |this, _, _, cx| this.set_plans(value, cx))));
        }
        column()
            .gap(px(8.))
            .text_size(t.metrics.text_xs)
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(c.text).child("Autonomy"))
            .child(lines)
            .child(muted("Plans from this agent".into()))
            .child(buttons)
            .when_some(self.error.clone(), |d, e| d.child(div().text_color(c.warning).child(e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::watch::{WatchOn, WatchState};

    #[test]
    fn plan_choice_reads_the_setting() {
        assert_eq!(plan_choice(None), "ask");
        assert_eq!(plan_choice(Some(&serde_json::json!("Next"))), "next");
        assert_eq!(plan_choice(Some(&serde_json::json!("always"))), "always");
        assert_eq!(plan_choice(Some(&serde_json::json!(3))), "ask");
    }

    #[test]
    fn a_custom_watch_reads_in_english() {
        let w = Watch {
            id: mlc_protocol::watch::WatchId(3),
            kind: WatchKind::Custom,
            agent: AgentId::new(),
            category: mlc_protocol::CategoryId::new(),
            on: WatchOn::AgentSilent { minutes: 30 },
            action: WatchDo::NotifyOwner { text: "check the rig".into() },
            goal: None,
            until_ms: None,
            made_by: mlc_protocol::Author::System,
            created_ms: 0,
            fires: 0,
            last_fired_ms: None,
            next_ms: None,
            stalls: 0,
            state: WatchState::Active,
            by_coordinator: false,
            tied_to: None,
            waited_on: vec![],
        };
        assert_eq!(watch_line(&w), "When it is quiet for 30 minutes: tell you: \"check the rig\"");
    }
}
