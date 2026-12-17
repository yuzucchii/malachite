//! `AgentsWidget`: every agent (of the selected project or all), with
//! presence, state, model, permission mode, token usage, pending permission
//! requests and stop.

use crate::forms::DialogRequest;
use crate::overlay::open_dialog;
use crate::status::{
    AgentActivity, PERMISSION_MODES, agent_state_long, permission_mode_index, permission_mode_label, provider_label,
};
use crate::time::format_count;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, FocusHandle, FontWeight, SharedString, Subscription, Window, div, px};
use mlc_protocol::*;
use mlc_ui_kit::{
    Avatar, Button, ButtonSize, ButtonVariant, Chip, IconButton, Label, LabelColor, ListRow, TabItem, Tabs, TabsVariant,
    icons,
};
use mlc_ui_state::{AppStore, StoreState};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};

/// Which agents the panel lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AgentScope {
    /// Agents of the selected project (all when nothing is selected).
    #[default]
    Project,
    All,
}

/// Panel order: waiting for a human, failed, busy, idle, stopped.
pub fn activity_rank(a: AgentActivity) -> u8 {
    match a {
        AgentActivity::Waiting => 0,
        AgentActivity::Error => 1,
        AgentActivity::Busy => 2,
        AgentActivity::Idle => 3,
        AgentActivity::Stopped => 4,
    }
}

/// Agents shown for `scope`, in panel order (stable by creation within a rank).
pub fn agents_for_panel(state: &StoreState, scope: AgentScope) -> Vec<&AgentInfo> {
    let cat = match scope {
        AgentScope::All => None,
        AgentScope::Project => state.selected_room.and_then(|r| state.category_of_room(r)).or(state.selected_category),
    };
    let mut v = state.agents_sorted(cat);
    v.sort_by_key(|a| {
        let waiting = state.permissions.values().any(|p| p.agent == a.id);
        if waiting { 0 } else { activity_rank(AgentActivity::of(&a.state)) }
    });
    v
}

/// One-line summary of what a permission request is about.
pub fn permission_summary(subject: &PermissionSubject) -> String {
    match subject {
        PermissionSubject::Command { command, .. } => format!("$ {command}"),
        PermissionSubject::WriteOutside { path } => format!("write {}", path.display()),
        PermissionSubject::Network { host } => format!("network access to {host}"),
        PermissionSubject::Tool { name, .. } => format!("use tool {name}"),
    }
}

pub struct AgentsWidget {
    store: Entity<AppStore>,
    scope: AgentScope,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl AgentsWidget {
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let scope = match state.get("scope").and_then(Value::as_str) {
            Some("all") => AgentScope::All,
            _ => AgentScope::Project,
        };
        let subs = vec![cx.observe(&store, |_, _, cx| cx.notify())];
        Self { store, scope, focus: cx.focus_handle(), _subs: subs }
    }

    pub fn scope(&self) -> AgentScope { self.scope }
    pub fn set_scope(&mut self, scope: AgentScope, cx: &mut Context<Self>) {
        self.scope = scope;
        cx.notify();
    }

    /// Ids of the agents currently listed, in order.
    pub fn listed(&self, cx: &App) -> Vec<AgentId> {
        agents_for_panel(self.store.read(cx), self.scope).into_iter().map(|a| a.id).collect()
    }

    fn render_permissions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = cx.theme().clone();
        let s = self.store.read(cx);
        let cat = match self.scope {
            AgentScope::All => None,
            AgentScope::Project => s.selected_room.and_then(|r| s.category_of_room(r)).or(s.selected_category),
        };
        let mut perms: Vec<(PermissionId, Room, String, String)> = s
            .pending_permissions(cat)
            .into_iter()
            .filter_map(|p| {
                let a = s.agents.get(&p.agent)?;
                Some((p.id, a.room, a.spec.name.clone(), permission_summary(&p.subject)))
            })
            .collect();
        if perms.is_empty() {
            return None;
        }
        perms.sort_by_key(|a| a.0);
        let store = self.store.clone();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .m(px(10.))
                .p(px(8.))
                .rounded(t.metrics.radius)
                .border_1()
                .border_color(t.colors.warning.opacity(0.6))
                .bg(t.colors.warning.opacity(0.08))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(t.metrics.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.colors.warning)
                        .child(icons::WARNING)
                        .child(if perms.len() == 1 {
                            "1 permission request waiting".to_string()
                        } else {
                            format!("{} permission requests waiting", perms.len())
                        }),
                )
                .children(perms.into_iter().map(move |(id, room, name, summary)| {
                    let store = store.clone();
                    ListRow::new(SharedString::from(format!("agents-perm-{id}")), summary)
                        .icon(icons::LOCK)
                        .detail(name)
                        .attention(true)
                        .on_click(move |_, _, cx| store.update(cx, |s, cx| s.select_room(Some(room), cx)))
                }))
                .into_any_element(),
        )
    }

    fn render_agent(&self, a: &AgentInfo, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let s = self.store.read(cx);
        let act = AgentActivity::of(&a.state);
        let selected = s.selected_room == Some(a.room);
        let waiting = s.permissions.values().any(|p| p.agent == a.id);
        let room_title = s.room_title(a.room);
        let cat_name = s.category(a.category).map(|c| c.name.clone()).unwrap_or_default();
        let id = a.id;
        let room = a.room;
        let store = self.store.clone();
        let store2 = self.store.clone();
        let state_color = match act {
            AgentActivity::Error => c.danger,
            AgentActivity::Waiting => c.warning,
            AgentActivity::Busy => c.accent,
            _ => c.text_faint,
        };
        div()
            .id(SharedString::from(format!("agent-card-{id}")))
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(10.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(if waiting {
                c.warning
            } else if selected {
                c.accent
            } else {
                c.border
            })
            .bg(if selected { c.selected } else { c.surface })
            .when(!act.is_live(), |d| d.opacity(0.7))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(Avatar::new(a.spec.name.clone()).size(px(28.)).status(Some(act.dot())))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().font_weight(FontWeight::SEMIBOLD).truncate().child(a.spec.name.clone()))
                            .child(
                                div()
                                    .text_size(t.metrics.text_xs)
                                    .text_color(state_color)
                                    .truncate()
                                    .child(agent_state_long(&a.state)),
                            ),
                    )
                    .child(Chip::new(a.spec.model.clone()).icon(icons::SPARK).tooltip(provider_label(&a.spec.provider)))
                    .when(act.is_live(), |d| {
                        d.child(
                            IconButton::new(SharedString::from(format!("agent-stop-{id}")), icons::STOP)
                                .variant(ButtonVariant::Subtle)
                                .tooltip("Stop agent")
                                .on_click(move |_, _, cx| open_dialog(DialogRequest::StopAgent(id), cx)),
                        )
                    }),
            )
            .child(
                div()
                    .id(SharedString::from(format!("agent-room-{id}")))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .cursor_pointer()
                    .hover(|st| st.text_color(c.text))
                    .on_click(move |_, _, cx| store.update(cx, |s, cx| s.select_room(Some(room), cx)))
                    .child(if room.thread.is_some() { icons::THREAD } else { icons::HASH })
                    .child(div().truncate().child(room_title))
                    .when(self.scope == AgentScope::All, |d| d.child(div().text_color(c.text_faint).child(format!("· {cat_name}")))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_faint)
                    .child(
                        Tabs::new(SharedString::from(format!("agent-mode-{id}")))
                            .variant(TabsVariant::Segmented)
                            .items(PERMISSION_MODES.iter().map(|m| TabItem::new(permission_mode_label(*m))))
                            .selected(permission_mode_index(a.spec.permission_mode))
                            .on_select(move |ix: &usize, _, cx| {
                                let mode = PERMISSION_MODES[*ix];
                                store2.update(cx, |s, cx| s.set_permission_mode(id, mode, cx)).detach();
                            }),
                    )
                    .child(div().flex_1())
                    .child(format!("↓{} ↑{}", format_count(a.input_tokens), format_count(a.output_tokens))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_faint)
                    .child(icons::BRANCH)
                    .child(div().truncate().child(a.branch.clone())),
            )
            .into_any_element()
    }
}

impl Render for AgentsWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let agents: Vec<AgentInfo> = agents_for_panel(self.store.read(cx), self.scope).into_iter().cloned().collect();
        let category = {
            let s = self.store.read(cx);
            s.selected_room.and_then(|r| s.category_of_room(r)).or(s.selected_category)
        };
        let perms = self.render_permissions(cx);
        let cards: Vec<AnyElement> = agents.iter().map(|a| self.render_agent(a, cx)).collect();
        let live = agents.iter().filter(|a| AgentActivity::of(&a.state).is_live()).count();
        div()
            .id("nav-agents")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(t.colors.background)
            .text_color(t.colors.text)
            .font_family(t.fonts.ui.clone())
            .text_size(t.metrics.text_base)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(8.))
                    .border_b_1()
                    .border_color(t.colors.border)
                    .child(
                        Tabs::new("agents-scope")
                            .variant(TabsVariant::Pill)
                            .tab("This project")
                            .tab("All")
                            .selected((self.scope == AgentScope::All) as usize)
                            .on_select(cx.listener(|this, ix: &usize, _, cx| {
                                this.set_scope(if *ix == 1 { AgentScope::All } else { AgentScope::Project }, cx)
                            })),
                    )
                    .child(Label::faint(format!("{live} live")).small())
                    .child(div().flex_1())
                    .child(
                        Button::primary("agents-new", "New agent")
                            .icon(icons::PLUS)
                            .size(ButtonSize::Sm)
                            .on_click(move |_, _, cx| open_dialog(DialogRequest::SpawnAgent { category, forum: None }, cx)),
                    ),
            )
            .children(perms)
            .child(
                div()
                    .id("agents-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .when(cards.is_empty(), |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(6.))
                                .p(px(24.))
                                .child(Label::muted("No agents yet."))
                                .child(Label::new("Spawn one to start working on this project.").small().color(LabelColor::Faint)),
                        )
                    })
                    .children(cards),
            )
    }
}

impl Widget for AgentsWidget {
    fn kind(&self) -> SharedString { "agents".into() }
    fn title(&self, cx: &App) -> SharedString {
        let s = self.store.read(cx);
        let waiting = s.permissions.len();
        if waiting > 0 { format!("Agents ({waiting} waiting)").into() } else { "Agents".into() }
    }
    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::AGENT.into()) }
    fn save_state(&self, _cx: &App) -> Value {
        json!({ "scope": if self.scope == AgentScope::All { "all" } else { "project" } })
    }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::fixture;
    use std::path::PathBuf;

    #[test]
    fn ordering_and_scope() {
        let mut f = fixture();
        let base = f.state.agents[&f.agent].clone();
        let mk = |name: &str, state: AgentState, created: u64, category: CategoryId| {
            let mut a = base.clone();
            a.id = AgentId::new();
            a.spec.name = name.into();
            a.state = state;
            a.created_ms = created;
            a.category = category;
            a
        };
        let stopped = mk("Stopped", AgentState::Stopped, 1, f.cat_a);
        let failed = mk("Failed", AgentState::Failed { error: "x".into() }, 2, f.cat_a);
        let idle = mk("Idle", AgentState::Idle, 3, f.cat_a);
        let other = mk("Other", AgentState::Idle, 4, f.cat_b);
        for a in [&stopped, &failed, &idle, &other] {
            f.state.upsert_agent(a.clone());
        }
        let names = |v: Vec<&AgentInfo>| v.into_iter().map(|a| a.spec.name.clone()).collect::<Vec<_>>();
        // Nothing selected → project scope shows everything.
        f.state.select_category(None);
        assert_eq!(names(agents_for_panel(&f.state, AgentScope::Project)), vec!["Failed", "Atlas", "Idle", "Other", "Stopped"]);
        f.state.select_category(Some(f.cat_a));
        assert_eq!(names(agents_for_panel(&f.state, AgentScope::Project)), vec!["Failed", "Atlas", "Idle", "Stopped"]);
        assert_eq!(agents_for_panel(&f.state, AgentScope::All).len(), 5);

        // A pending permission puts its agent first.
        let perm = PermissionRequest {
            id: PermissionId::new(),
            agent: idle.id,
            category: f.cat_a,
            subject: PermissionSubject::Command { command: "cargo publish".into(), cwd: PathBuf::from("/w") },
            reason: "unknown".into(),
            signature: "cargo publish".into(),
            resolution: PermissionResolution::Pending,
            created_ms: 9,
        };
        f.state.set_permissions(None, vec![perm]);
        assert_eq!(names(agents_for_panel(&f.state, AgentScope::Project))[0], "Idle");
    }

    #[test]
    fn summaries() {
        assert_eq!(permission_summary(&PermissionSubject::Command { command: "ls".into(), cwd: PathBuf::new() }), "$ ls");
        assert_eq!(permission_summary(&PermissionSubject::Network { host: "x.ai".into() }), "network access to x.ai");
        assert_eq!(permission_summary(&PermissionSubject::Tool { name: "t".into(), input: Value::Null }), "use tool t");
        assert_eq!(permission_summary(&PermissionSubject::WriteOutside { path: PathBuf::from("/etc/x") }), "write /etc/x");
        assert!(activity_rank(AgentActivity::Waiting) < activity_rank(AgentActivity::Stopped));
    }
}
