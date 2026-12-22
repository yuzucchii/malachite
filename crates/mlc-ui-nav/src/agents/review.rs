use super::*;
use gpui::{Global, WeakEntity};
use mlc_ui_kit::{Field, Modal, ScrollExt};
use std::cell::RefCell;

impl AgentsWidget {
    pub(super) fn approval(&self, p: &PermissionRequest, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let id = p.id;
        let body = match &p.subject {
            PermissionSubject::Command { command, .. } => command.clone(),
            other => permission_summary(other),
        };
        let title = match &p.subject {
            PermissionSubject::Command { .. } => "Run command?",
            PermissionSubject::WriteOutside { .. } => "Write outside workspace?",
            PermissionSubject::Network { .. } => "Allow network access?",
            PermissionSubject::Tool { .. } => "Allow tool?",
        };
        let copy = body.clone();
        let action = |label: &'static str, allow, scope| {
            let store = self.store.clone();
            let key = SharedString::from(format!("review-{id}-{label}"));
            let button = if allow && scope == PermissionScope::Once {
                Button::primary(key, label)
            } else if allow {
                Button::subtle(key, label)
            } else {
                Button::ghost(key, label)
            };
            button.size(ButtonSize::Sm).on_click(move |_, _, cx| {
                store
                    .update(cx, |s, cx| s.resolve_permission(id, allow, scope, None, cx))
                    .detach()
            })
        };
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .min_w_0()
            .rounded(t.metrics.radius)
            .bg(c.warning.opacity(0.075))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_color(c.warning)
                    .text_size(t.metrics.text_sm)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(glyph(icons::SHIELD, 16.))
                    .child(div().flex_1().min_w_0().child(title))
                    .child(
                        IconButton::new(SharedString::from(format!("copy-request-{id}")), icons::COPY)
                            .tooltip("Copy request")
                            .on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy.clone()))),
                    ),
            )
            .when(!p.reason.trim().is_empty(), |d| {
                d.child(
                    div()
                        .text_size(t.metrics.text_xs)
                        .text_color(c.text_muted)
                        .child(p.reason.clone()),
                )
            })
            .child(
                div()
                    .debug_selector(|| format!("request-{id}"))
                    .min_w_0()
                    .bg(c.background.opacity(0.64))
                    .p(px(9.))
                    .rounded(px(8.))
                    .max_h(px(112.))
                    .scroll_y(SharedString::from(format!("request-{id}")))
                    .font_family(t.fonts.mono.clone())
                    .line_height(t.metrics.text_xs * 1.55)
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text)
                    .child(div().debug_selector(|| format!("request-text-{id}")).child(body)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.))
                    .pt(px(4.))
                    .child(action("Allow once", true, PermissionScope::Once))
                    .child(
                        action("Always allow", true, PermissionScope::Category)
                            .tooltip(format!("Always allow {} for all agents in this project", p.signature)),
                    )
                    .child(div().flex_1())
                    .child(action("Deny", false, PermissionScope::Once)),
            )
            .into_any_element()
    }
}

// ───────────────────────────── letting an agent go ─────────────────────────────

/// Ask to let an agent go: opens the confirmation. Nothing is sent until the person presses "Fire".
/// Rows, menus and the inspector all raise it through [`FireAgentRequested::dispatch`] or [`fire_button`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FireAgentRequested(pub AgentId);

impl FireAgentRequested {
    /// Open the dialog. False when there is nothing to fire: the agent is unknown or was already let go.
    pub fn dispatch(self, cx: &mut App) -> bool {
        let store = AppStore::global(cx);
        if store.read(cx).agents.get(&self.0).is_none_or(|a| a.meta.fired.is_some()) {
            return false;
        }
        let dialog = cx.new(|cx| FireDialog::new(self.0, cx));
        let slot = FireSlot { dialog: Some(dialog), host: RefCell::new(None) };
        cx.set_global(slot);
        // Whichever agents panel draws next hosts the dialog; every one of them has to draw once.
        cx.refresh_windows();
        true
    }
}

/// The dialog currently open and the panel drawing it. The app's root overlay could draw it as well, but the agents
/// panel must be able to do it alone, and two panels must not both draw it.
struct FireSlot {
    dialog: Option<Entity<FireDialog>>,
    host: RefCell<Option<WeakEntity<AgentsWidget>>>,
}
impl Global for FireSlot {}

fn close_fire_dialog(cx: &mut App) {
    crate::overlay::close_fire_dialog(cx);
    if cx.has_global::<FireSlot>() {
        cx.set_global(FireSlot { dialog: None, host: RefCell::new(None) });
        cx.refresh_windows();
    }
}

/// "Let @name go?": what the agent has done, why, and two buttons.
pub struct FireDialog {
    agent: AgentId,
    reason: Entity<TextInput>,
    focus_reason: bool,
    busy: bool,
    error: Option<String>,
}

/// What the dialog shows about the agent, read from the store.
struct Facts {
    name: String,
    stats: AgentStats,
    tokens: u64,
}

impl FireDialog {
    pub fn new(agent: AgentId, cx: &mut Context<Self>) -> Self {
        let reason = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Reason")
                .placeholder("Why? It is posted in its room and kept with the agent")
        });
        // Enter is deliberately not "Fire": an empty field plus a stray Enter must not let anyone go.
        cx.subscribe(&reason, |this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Changed) {
                this.error = None;
                cx.notify();
            }
        })
        .detach();
        Self { agent, reason, focus_reason: true, busy: false, error: None }
    }

    /// Where the keyboard goes when the overlay opens the dialog.
    pub fn initial_focus(&self, cx: &App) -> gpui::FocusHandle {
        self.reason.focus_handle(cx)
    }

    #[cfg(test)]
    fn reason_input(&self) -> &Entity<TextInput> {
        &self.reason
    }
    #[cfg(test)]
    fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn facts(&self, cx: &App) -> Option<Facts> {
        let store = AppStore::global(cx);
        let a = store.read(cx).agents.get(&self.agent)?;
        Some(Facts {
            name: a.spec.name.clone(),
            stats: a.meta.stats.clone(),
            tokens: a.input_tokens.saturating_add(a.output_tokens),
        })
    }

    /// "Keep": nothing is sent.
    pub fn keep(&mut self, cx: &mut Context<Self>) {
        close_fire_dialog(cx);
    }

    /// "Fire": send the typed reason; the dialog closes once the daemon has accepted it.
    pub fn fire(&mut self, cx: &mut Context<Self>) {
        if self.busy {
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
                    Ok(()) => close_fire_dialog(cx),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

fn stat_cell(label: &'static str, value: String, warn: bool, cx: &App) -> gpui::Div {
    let t = cx.theme();
    let c = &t.colors;
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).child(label))
        .child(
            div()
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if warn { c.warning } else { c.text })
                .child(value),
        )
}

impl Render for FireDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(facts) = self.facts(cx) else {
            // The agent was removed while the dialog was open.
            window.defer(cx, |_, cx| close_fire_dialog(cx));
            return div().into_any_element();
        };
        if std::mem::take(&mut self.focus_reason) {
            let focus = self.reason.focus_handle(cx);
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }
        let t = cx.theme();
        let c = &t.colors;
        let stats = &facts.stats;
        let failing = stats.underperforming();
        let compact = window.viewport_size().width < px(440.);
        let size = if compact { ButtonSize::Md } else { ButtonSize::Lg };
        Modal::new("fire-agent")
            .title(format!("Let @{} go?", facts.name))
            .icon(icons::FIRE_AGENT)
            .destructive()
            .description("It stops now and a running turn is cancelled. Its room, history and branch stay, and you can hire it back from the Fired filter.")
            .on_close(|_, _, cx| close_fire_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.fire(cx)))
            .child(
                div()
                    .flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(12.))
                    .p(px(14.))
                    .bg(c.background)
                    .rounded(px(12.))
                    .child(stat_cell("Turns", stats.turns.to_string(), false, cx))
                    .child(stat_cell("Failed turns", stats.failed_turns.to_string(), failing, cx))
                    .child(stat_cell("Tool errors", stats.tool_errors.to_string(), failing, cx))
                    .child(stat_cell("Tokens", format_count(facts.tokens), false, cx)),
            )
            .when(failing, |m| {
                m.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(t.metrics.text_sm)
                        .text_color(c.warning)
                        .child(glyph(icons::WARNING, 16.))
                        .child("Failing most of its turns: consider letting it go."),
                )
            })
            .child(Field::new("Reason").optional().child(self.reason.clone()))
            .error(self.error.as_deref())
            .footer(
                div()
                    .flex()
                    .w_full()
                    .items_center()
                    .gap(px(8.))
                    .min_w_0()
                    .child(div().flex_1())
                    .child(
                        Button::ghost("fire-keep", "Keep")
                            .size(size)
                            .on_click(cx.listener(|this, _, _, cx| this.keep(cx))),
                    )
                    .child(
                        Button::danger("fire-confirm", if self.busy { "Working…" } else { "Fire" })
                            .size(size)
                            .icon(icons::FIRE_AGENT)
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.fire(cx))),
                    ),
            )
            .into_any_element()
    }
}

/// The agent's row action: Fire, or Rehire for an agent that was let go. Row and menu code place it; it opens the
/// confirmation itself (rehiring needs none: nothing is lost and it is one click to undo).
pub fn fire_button(agent: &AgentInfo, _cx: &App) -> AnyElement {
    fire_action("agent", agent)
}

/// `scope` keeps the element ids of the same agent's button apart when two of them are on screen (row and toolbar).
pub(super) fn fire_action(scope: &str, agent: &AgentInfo) -> AnyElement {
    let id = agent.id;
    let name = agent.spec.name.clone();
    if agent.meta.fired.is_some() {
        return IconButton::new(SharedString::from(format!("{scope}-rehire-{id}")), icons::UNDO)
            .tooltip(format!("Rehire @{name}"))
            .on_click(move |_, _, cx| rehire(id, cx))
            .into_any_element();
    }
    IconButton::new(SharedString::from(format!("{scope}-fire-{id}")), icons::FIRE_AGENT)
        .tooltip(format!("Fire @{name}"))
        .on_click(move |_, _, cx| {
            FireAgentRequested(id).dispatch(cx);
        })
        .into_any_element()
}

/// Hire an agent back. The store reports an error only when the daemon refuses; the agent then simply stays in Fired.
pub fn rehire(agent: AgentId, cx: &mut App) {
    let store = AppStore::global(cx);
    store.update(cx, |s, cx| s.rehire_agent(agent, cx)).detach();
}

/// "Let go: <reason>" for the line under a fired agent's name.
pub fn fired_note(agent: &AgentInfo) -> Option<String> {
    let f = agent.meta.fired.as_ref()?;
    let reason = f.reason.trim();
    Some(if reason.is_empty() { "Let go".into() } else { format!("Let go: {reason}") })
}

impl AgentsWidget {
    /// The open fire dialog, if this panel is the one that draws it.
    pub(super) fn fire_overlay(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let slot = cx.try_global::<FireSlot>()?;
        let dialog = slot.dialog.clone()?;
        let me = cx.entity().downgrade();
        let mut host = slot.host.borrow_mut();
        match host.as_ref() {
            Some(other) if other.entity_id() != me.entity_id() && other.upgrade().is_some() => return None,
            _ => *host = Some(me),
        }
        Some(dialog.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use mlc_ui_state::{MockOptions, MockSource};
    use serde_json::Value;
    use std::sync::Arc;
    use std::time::Duration;

    fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
        for _ in 0..400 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| done(s)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition not reached");
    }

    /// A store on the in-memory mock (nothing on disk) and the id of its first agent.
    fn connected(cx: &mut TestAppContext) -> (Entity<AppStore>, AgentId) {
        let store = cx.update(|cx| {
            mlc_ui_theme::init(cx);
            mlc_ui_kit::init(cx);
            let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
            AppStore::init(Arc::new(src), cx)
        });
        pump(cx, &store, |s| s.providers.loaded && s.agents.len() >= 2);
        let agent = store.read_with(cx, |s, _| s.agents.values().min_by_key(|a| (a.created_ms, a.id)).map(|a| a.id).unwrap());
        (store, agent)
    }

    fn open(cx: &mut TestAppContext, agent: AgentId) -> Entity<FireDialog> {
        assert!(cx.update(|cx| FireAgentRequested(agent).dispatch(cx)));
        cx.update(|cx| cx.global::<FireSlot>().dialog.clone()).expect("the dialog is open")
    }

    fn is_open(cx: &mut TestAppContext) -> bool {
        cx.update(|cx| cx.try_global::<FireSlot>().is_some_and(|s| s.dialog.is_some()))
    }

    fn names_under(store: &Entity<AppStore>, filter: AgentFilter, cx: &mut TestAppContext) -> Vec<AgentId> {
        store.read_with(cx, |s, _| {
            let pending = requests(s);
            panel_agents(s, AgentScope::All, "", filter, AgentSort::Name, &pending).into_iter().map(|a| a.id).collect()
        })
    }

    #[gpui::test]
    fn fire_sends_the_typed_reason_and_the_agent_moves_to_fired(cx: &mut TestAppContext) {
        let (store, agent) = connected(cx);
        let dialog = open(cx, agent);
        dialog.update(cx, |d, cx| d.reason_input().update(cx, |i, cx| i.set_text("  keeps looping on the same edit ", cx)));
        dialog.update(cx, |d, cx| d.fire(cx));
        pump(cx, &store, |s| s.agents[&agent].meta.fired.is_some());
        cx.run_until_parked();

        store.read_with(cx, |s, _| {
            let fired = s.agents[&agent].meta.fired.as_ref().unwrap();
            assert_eq!(fired.reason, "keeps looping on the same edit");
        });
        assert!(!is_open(cx), "the dialog closes once the daemon accepted");
        assert!(!names_under(&store, AgentFilter::All, cx).contains(&agent), "fired agents are not under All");
        assert!(!names_under(&store, AgentFilter::Live, cx).contains(&agent));
        assert_eq!(names_under(&store, AgentFilter::Fired, cx), vec![agent]);

        // A fired agent offers Rehire, not another confirmation.
        assert!(!cx.update(|cx| FireAgentRequested(agent).dispatch(cx)));
        cx.update(|cx| rehire(agent, cx));
        pump(cx, &store, |s| s.agents[&agent].meta.fired.is_none());
        assert!(names_under(&store, AgentFilter::Fired, cx).is_empty());
        assert!(names_under(&store, AgentFilter::All, cx).contains(&agent));
    }

    #[gpui::test]
    fn keep_sends_nothing(cx: &mut TestAppContext) {
        let (store, agent) = connected(cx);
        let before = store.read_with(cx, |s, _| s.agents[&agent].clone());
        let dialog = open(cx, agent);
        dialog.update(cx, |d, cx| d.reason_input().update(cx, |i, cx| i.set_text("not really", cx)));
        dialog.update(cx, |d, cx| d.keep(cx));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(30));
        cx.run_until_parked();
        assert!(!is_open(cx));
        assert_eq!(store.read_with(cx, |s, _| s.agents[&agent].clone()), before, "state (and its room) is untouched");
    }

    #[gpui::test]
    fn a_refusal_keeps_the_dialog_open_with_the_reason_why(cx: &mut TestAppContext) {
        let (store, agent) = connected(cx);
        let dialog = open(cx, agent);
        // Someone else (the CLI, a parent agent) lets it go while the dialog is open.
        let t = store.update(cx, |s, cx| s.fire_agent(agent, Some("by the parent".into()), cx));
        cx.run_until_parked();
        cx.foreground_executor().block_test(t).unwrap();
        pump(cx, &store, |s| s.agents[&agent].meta.fired.is_some());

        dialog.update(cx, |d, cx| d.fire(cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if dialog.read_with(cx, |d, _| d.error().is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(is_open(cx), "the person sees why instead of the dialog vanishing");
        let error = dialog.read_with(cx, |d, _| d.error().map(str::to_owned)).unwrap();
        assert!(error.contains("already let go"), "{error}");
        // The first reason stays.
        store.read_with(cx, |s, _| assert_eq!(s.agents[&agent].meta.fired.as_ref().unwrap().reason, "by the parent"));
    }

    #[gpui::test]
    fn only_one_agents_panel_draws_the_dialog(cx: &mut TestAppContext) {
        let (_store, agent) = connected(cx);
        struct Panels(Entity<AgentsWidget>, Entity<AgentsWidget>);
        impl Render for Panels {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().flex().child(self.0.clone()).child(self.1.clone())
            }
        }
        let (root, vcx) = cx.add_window_view(|window, cx| {
            Panels(cx.new(|cx| AgentsWidget::new(Value::Null, window, cx)), cx.new(|cx| AgentsWidget::new(Value::Null, window, cx)))
        });
        let (first, second) = root.read_with(&*vcx, |p, _| (p.0.clone(), p.1.clone()));
        assert!(vcx.update(|_, cx| FireAgentRequested(agent).dispatch(cx)));
        // A real frame: the dialog (a modal with a field and two buttons) draws inside the host's toolbar.
        vcx.run_until_parked();
        assert!(first.update(vcx, |w, cx| w.fire_overlay(cx)).is_some());
        assert!(second.update(vcx, |w, cx| w.fire_overlay(cx)).is_none(), "a second panel must not draw it twice");
        assert!(first.update(vcx, |w, cx| w.fire_overlay(cx)).is_some(), "the host keeps drawing it");
    }

    #[test]
    fn the_note_under_a_fired_agent_is_its_reason() {
        let mut a = crate::tree::tests::fixture().state.agents.values().next().cloned().unwrap();
        assert_eq!(fired_note(&a), None);
        a.meta.fired = Some(Fired { reason: " loops ".into(), by: None, ms: 1 });
        assert_eq!(fired_note(&a).as_deref(), Some("Let go: loops"));
        a.meta.fired = Some(Fired { reason: "  ".into(), by: None, ms: 1 });
        assert_eq!(fired_note(&a).as_deref(), Some("Let go"));
    }
}
