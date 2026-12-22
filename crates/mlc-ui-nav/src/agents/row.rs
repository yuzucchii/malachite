//! Agent identities stay compact. Only attention requests and the chosen inspector
//! use extra height. GPUI's variable-height list creates the visible rows.
use super::model::{SwarmRow, spawned_by, toggle_collapsed};
use super::*;
use mlc_protocol::pragma::is_pragma;
use mlc_ui_kit::layout::{column as stack, row as line};

/// The trailing action of a row (package U6: fire). `None` leaves the row as it is. Rendered as the last child of
/// the identity line, so a wide action never pushes the identity off the card.
pub(super) fn row_actions(agent: &AgentInfo, cx: &App) -> Option<AnyElement> {
    Some(super::review::fire_button(agent, cx))
}

/// Deepest indentation: further generations stay readable in a narrow panel.
const MAX_INDENT: usize = 4;

/// Icon of a guardrail preset: free, guarded, builder.
fn preset_icon(preset: GuardrailPreset) -> &'static str {
    match preset {
        GuardrailPreset::Basic => icons::SPARK,
        GuardrailPreset::Moderate => icons::SHIELD,
        GuardrailPreset::High => icons::PROCESS_TREE,
    }
}

/// Thinking as one short phrase; `None` when the model's default applies.
fn effort_text(effort: Option<&str>) -> Option<String> {
    if is_pragma(effort) {
        return Some("Pragma".into());
    }
    Some(match effort? {
        "none" => "thinking off".into(),
        "on" => "thinking on".into(),
        level => format!("thinking {level}"),
    })
}

/// "waiting for Claude's 5-hour limit" → "Waiting for Claude's 5-hour limit".
fn sentence_case(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn heading(title: &'static str, count: usize, first: bool, cx: &App) -> gpui::Div {
    let t = cx.theme();
    let c = &t.colors;
    line()
        .pt(px(if first { 0. } else { 18. }))
        .pb(px(6.))
        .px(px(2.))
        .gap(px(8.))
        .text_size(t.metrics.text_sm)
        .text_color(c.text_muted)
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
        .child(
            div()
                .text_size(t.metrics.text_xs)
                .text_color(c.text_faint)
                .child(count.to_string()),
        )
}

impl AgentsWidget {
    /// One agent as a tile of the grid or card view (no section headings, no indentation).
    pub(super) fn render_tile(&self, ix: usize, focused: bool, cx: &Context<Self>) -> AnyElement {
        if let Some(swarm) = self.rows.get(ix).and_then(|row| row.swarm.as_ref()) {
            return self.swarm_card(ix, swarm, focused, cx).border_color(cx.theme().colors.border).into_any_element();
        }
        match self.build_card(ix, focused, Some(self.view), cx) {
            Some((card, ..)) => card.into_any_element(),
            None => div().into_any_element(),
        }
    }

    pub(super) fn render_row(&self, ix: usize, focused: bool, cx: &Context<Self>) -> AnyElement {
        if let Some((row, swarm)) = self.rows.get(ix).and_then(|row| Some((row, row.swarm.as_ref()?))) {
            return stack()
                .w_full()
                .pb(px(4.))
                .when_some(row.section.filter(|_| self.sort == AgentSort::Activity), |d, (title, count)| d.child(heading(title, count, ix == 0, cx)))
                .child(stack().w_full().pl(px(row.depth.min(MAX_INDENT) as f32 * 16.)).child(self.swarm_card(ix, swarm, focused, cx)))
                .into_any_element();
        }
        let Some((card, row, section_color)) = self.build_card(ix, focused, None, cx) else {
            return div().into_any_element();
        };
        stack()
            .w_full()
            .pb(px(4.))
            .when_some(
                row.section.filter(|_| self.sort == AgentSort::Activity),
                |d, (title, count)| d.child(heading(title, count, ix == 0, cx).text_color(section_color)),
            )
            // Children sit under their parent; headings only ever belong to top-level rows.
            .child(stack().w_full().pl(px(row.depth.min(MAX_INDENT) as f32 * 16.)).child(card))
            .into_any_element()
    }

    /// The one row of a workflow's agents: "csv-reports: 23 agents, 18 at work"; a click lists them.
    fn swarm_card(&self, ix: usize, swarm: &SwarmRow, focused: bool, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let t = cx.theme();
        let c = &t.colors;
        let (hover, accent) = (c.hover, c.accent);
        let id = swarm.id.clone();
        line()
            .id(SharedString::from(format!("agents-swarm-{id}")))
            .debug_selector(move || format!("agents-swarm-{id}"))
            .role(gpui::Role::Button)
            .aria_label(format!("{}, {}", swarm.label, if swarm.open { "expanded" } else { "collapsed" }))
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.border_color(accent))
            .w_full()
            .min_w_0()
            .flex_none()
            .gap(px(8.))
            .px(px(8.))
            .py(px(8.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(if focused && ix == self.cursor { accent } else { gpui::transparent_black() })
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .text_color(if swarm.working { c.text } else { c.text_muted })
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_swarm(ix, cx)))
            .child(glyph(if swarm.open { icons::CARET_DOWN } else { icons::CARET_RIGHT }, 14.))
            .child(glyph(icons::PROCESS_TREE, 16.))
            .child(div().flex_1().min_w_0().truncate().child(swarm.label.clone()))
    }

    /// The agent's card. `tile`: `Some(Grid)` is the compact tile (identity, state and requests only),
    /// `Some(Cards)` the whole card in a bordered frame; `None` is a row of the list.
    fn build_card(
        &self,
        ix: usize,
        focused: bool,
        tile: Option<ItemView>,
        cx: &Context<Self>,
    ) -> Option<(gpui::Stateful<gpui::Div>, &PanelRow, gpui::Hsla)> {
        let row = self.rows.get(ix)?;
        let state = self.store.read(cx);
        let a = state.agents.get(&row.id)?;
        let compact = tile == Some(ItemView::Grid);
        let c = &cx.theme().colors;
        let selected = state.selected_room == Some(a.room);
        let expanded = self.expanded == Some(a.id) && !compact;
        let tone = |activity| match activity {
            AgentActivity::Waiting => c.warning,
            AgentActivity::Error => c.danger,
            AgentActivity::Busy => c.accent,
            _ => c.text_muted,
        };
        // An agent on hold waits (for a limit's reset, the owner or a raised cap): never Idle, Error or Offline.
        let activity = row.activity.held(a);
        let held = row.requests.is_empty() && crate::status::shown_hold(a).is_some();
        let heading_color = tone(activity);
        // The heading above a family describes its most urgent member, not the parent alone.
        let section_color = tone(row.group);
        let id = a.id;
        let room = a.room;
        let pending = row
            .requests
            .iter()
            .filter_map(|id| state.permissions.get(id))
            .map(|p| self.approval(p, cx));
        let show_status = self.sort != AgentSort::Activity || held || matches!(activity, AgentActivity::Busy | AgentActivity::Error);
        let state_text = if !row.requests.is_empty() {
            "Needs approval".into()
        } else if held {
            // "Waiting for Claude's 5-hour limit · resumes at 2:00 pm"; without usage.v1, what the meta says.
            state.hold_status(id, mlc_protocol::now_ms()).map_or_else(|| crate::status::agent_label_long(a), |s| sentence_case(&s))
        } else {
            agent_state_long(&a.state)
        };
        let hover = c.hover;
        let list = self.list.clone();
        let card = stack()
            .id(SharedString::from(format!("agent-card-{id}")))
            .debug_selector(|| format!("agent-card-{id}"))
            .w_full()
            .flex_none()
            .rounded(cx.theme().metrics.radius)
            .px(px(8.))
            .py(px(10.))
            .gap(px(10.))
            .border_1()
            .border_color(if focused && ix == self.cursor {
                c.accent
            } else if tile.is_some() {
                c.border
            } else {
                gpui::transparent_black()
            })
            .when(tile == Some(ItemView::Cards), |d| d.bg(c.surface).shadow_sm())
            .when(selected || expanded, |d| d.bg(c.hover))
            .when(!selected && !expanded, |d| d.hover(move |s| s.bg(hover)))
            .on_drag(
                mlc_ui_workspace::WidgetDrag::View {
                    snapshot: mlc_ui_workspace::WidgetSnapshot::new("chat", json!({"room":room})),
                    title: state.room_title(room).into(),
                    row: None,
                },
                mlc_ui_workspace::WidgetDrag::preview,
            )
            .on_mouse_down(gpui::MouseButton::Right, move |ev, w, cx| {
                mlc_ui_state::show_menu(mlc_ui_state::Surface::Agent(id), ev.position, w, cx)
            })
            .on_key_down(move |ev, w, cx| {
                if context_key(ev) {
                    let position = menu_anchor(list.bounds_for_item(ix), list.viewport_bounds());
                    mlc_ui_state::show_menu(mlc_ui_state::Surface::Agent(id), position, w, cx);
                }
            })
            .child(
                line()
                    .gap(px(3.))
                    .child(self.identity(a, activity, &state_text, cx))
                    .when(!compact, |d| {
                        d.child(
                            div().flex_none().debug_selector(move || format!("agent-details-{id}")).child(
                                IconButton::new(
                                    SharedString::from(format!("agent-details-{id}")),
                                    if expanded { icons::CARET_UP } else { icons::CARET_DOWN },
                                )
                                .selected(expanded)
                                .tooltip(if expanded {
                                    "Hide details".to_string()
                                } else {
                                    format!("Model, capabilities, usage and permissions · {}", keys::label("alt-d"))
                                })
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_details(id, cx))),
                            ),
                        )
                    })
                    // Stop stays one click away even without the app's context menu.
                    .when(expanded && row.activity.is_live(), |d| {
                        d.child(
                            IconButton::new(SharedString::from(format!("agent-stop-{id}")), icons::STOP)
                                .tooltip("Stop agent…")
                                .on_click(move |_, _, cx| open_dialog(DialogRequest::StopAgent(id), cx)),
                        )
                    })
                    .when(expanded && a.meta.fired.is_none(), |d| {
                        d.child(
                            IconButton::new(SharedString::from(format!("agent-edit-{id}")), icons::SLIDERS)
                                .tooltip("Model and tuning…")
                                .on_click(move |_, _, cx| open_dialog(DialogRequest::EditAgent(id), cx)),
                        )
                    })
                    .when(expanded && cx.has_global::<mlc_ui_state::ContextMenu>(), |d| {
                        d.child(
                            IconButton::new(SharedString::from(format!("agent-options-{id}")), icons::MORE)
                                .tooltip("Agent actions")
                                .on_click(move |ev, w, cx| {
                                    mlc_ui_state::show_menu(mlc_ui_state::Surface::Agent(id), ev.position(), w, cx)
                                }),
                        )
                    })
                    .children(row_actions(a, cx).filter(|_| !compact)),
            )
            .when(show_status, |d| {
                d.child(
                    line()
                        .gap(px(7.))
                        .ml(px(46.))
                        .text_size(cx.theme().metrics.text_xs)
                        .text_color(heading_color)
                        .child(glyph(
                            match activity {
                                AgentActivity::Error => icons::WARNING,
                                AgentActivity::Waiting if held => icons::CLOCK,
                                AgentActivity::Waiting => icons::SHIELD,
                                _ => icons::PULSE,
                            },
                            14.,
                        ))
                        .child(
                            div()
                                .debug_selector(move || format!("agent-status-{id}"))
                                .min_w_0()
                                .child(state_text),
                        ),
                )
            })
            .when(!compact, |d| d.child(self.badges(row, a, expanded, cx)))
            .children(pending)
            .when(expanded, |d| d.child(self.inspector(a, cx)));
        Some((card, row, section_color))
    }

    /// Folding control for parents, then what the agent was told to be: who spawned it, its guardrail preset,
    /// fast mode and thinking. Renders nothing for an agent with none of these.
    fn badges(&self, row: &PanelRow, a: &AgentInfo, expanded: bool, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let state = self.store.read(cx);
        let id = a.id;
        let tuning = &a.spec.tuning;
        let spawned = spawned_by(state, a);
        // The inspector already lists the effort of an expanded agent.
        let effort = effort_text(a.spec.reasoning_effort.as_deref()).filter(|_| !expanded);
        let d = row.descendants;
        let chip = |key: &str, icon: Option<&'static str>, text: String, tip: String, color: gpui::Hsla| {
            line()
                .id(SharedString::from(format!("agent-{key}-{id}")))
                .gap(px(4.))
                .px(px(6.))
                .py(px(1.))
                .rounded(px(6.))
                .bg(c.background)
                .text_size(t.metrics.text_xs)
                .text_color(color)
                .tooltip(Tooltip::text(tip))
                .children(icon.map(|i| glyph(i, 12.)))
                .child(div().min_w_0().truncate().child(text))
        };
        let folded = row.collapsed;
        let hover = c.hover;
        let fold = (d.total > 0).then(|| {
            let mut text = format!("{} spawned", d.total);
            if d.working > 0 {
                text.push_str(&format!(" · {} working", d.working));
            }
            // Folding must never hide a request for approval or a failure.
            if d.attention > 0 {
                text.push_str(&format!(" · {} need attention", d.attention));
            }
            let tip = if folded { "Show spawned agents" } else { "Hide spawned agents" };
            line()
                .id(SharedString::from(format!("agent-fold-{id}")))
                .role(gpui::Role::Button)
                .aria_label(format!("{tip} ({text})"))
                .gap(px(3.))
                .pr(px(6.))
                .rounded(px(6.))
                .cursor_pointer()
                .text_size(t.metrics.text_xs)
                .text_color(if d.attention > 0 { c.warning } else { c.text_muted })
                .hover(move |s| s.bg(hover))
                .tooltip(Tooltip::text(tip))
                .on_click(cx.listener(move |this, _, _, cx| {
                    toggle_collapsed(id);
                    // The rows are rebuilt from the fold set on the next render.
                    this.reset_cursor_to(id);
                    cx.notify();
                }))
                .child(glyph(if folded { icons::CARET_RIGHT } else { icons::CARET_DOWN }, 14.))
                .child(div().min_w_0().truncate().child(text))
        });
        let preset = tuning.guardrails.map(|p| {
            chip(
                "preset",
                Some(preset_icon(p)),
                p.label().to_owned(),
                format!("{} guardrails: {}", p.label(), p.blurb()),
                c.text_muted,
            )
        });
        let fast = (tuning.speed == Some(Speed::Fast)).then(|| {
            chip("fast", Some(icons::FAST), "Fast".into(), "Fast mode: the provider's quicker tier".into(), c.accent)
        });
        let think = effort.map(|e| {
            if is_pragma(a.spec.reasoning_effort.as_deref()) {
                chip("think", Some(crate::dialogs::PRAGMA_ICON), e, "Pragma: plans in phases and runs a swarm of agents for each one".into(), c.warning)
            } else {
                chip("think", Some(icons::BRAIN), e.clone(), format!("Reasoning: {e}"), c.text_muted)
            }
        });
        let parent = spawned.map(|s| chip("spawned", Some(icons::ROBOT), s.clone(), s, c.text_muted));
        // "N skills" (with how many wait for the owner): opens the Skills panel pinned to this agent.
        let summary = state.shelf_summary(id);
        let waiting = state.pending_decisions_of(id).len();
        let skills = summary.chip().map(|text| {
            let store = self.store.clone();
            let color = if waiting > 0 { c.warning } else { c.text_muted };
            let tip = if waiting > 0 { format!("{text}: {waiting} waiting for you. Open the skills shelf") } else { format!("{text}. Open the skills shelf") };
            let text = if waiting > 0 { format!("{text} · {waiting} waiting") } else { text };
            chip("skills", Some("\u{e0e6}"), text, tip, color).cursor_pointer().hover(move |s| s.bg(hover)).on_click(move |_, _, cx| {
                cx.stop_propagation();
                store.update(cx, |s, cx| s.show_skills(id, cx));
            })
        });
        if fold.is_none() && preset.is_none() && fast.is_none() && think.is_none() && parent.is_none() && skills.is_none() {
            return div().into_any_element();
        }
        line()
            .flex_wrap()
            .gap(px(6.))
            .ml(px(46.))
            .children(fold)
            .children(parent)
            .children(preset)
            .children(fast)
            .children(think)
            .children(skills)
            .into_any_element()
    }

    /// Keeps the keyboard cursor on the row that was folded.
    fn reset_cursor_to(&mut self, id: AgentId) {
        if let Some(i) = self.rows.iter().position(|r| r.id == id && r.swarm.is_none()) {
            self.cursor = i;
        }
    }

    fn identity(&self, a: &AgentInfo, activity: AgentActivity, status: &str, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let state = self.store.read(cx);
        let selected = state.selected_room == Some(a.room);
        let room = a.room;
        let title = state.room_title(room);
        let context = if self.last_project.is_none() {
            format!(
                "{}  /  {}",
                state.category(a.category).map_or("Project", |p| p.name.as_str()),
                title
            )
        } else {
            title
        };
        let model = model_label(state, a).to_owned();
        let store = self.store.clone();
        let accent = c.accent;
        // A fired agent is dimmed and says why instead of where it sits.
        let fired = super::review::fired_note(a);
        let subtitle = fired.clone().unwrap_or_else(|| context.clone());
        line()
            .id(SharedString::from(format!("agent-room-{}", a.id)))
            .when(fired.is_some(), |d| d.opacity(0.55))
            .flex_1()
            .gap(px(10.))
            .role(gpui::Role::Button)
            .aria_label(format!("Open {context} · {} · {status} · {model}", a.spec.name))
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.bg(accent.opacity(0.12)))
            .cursor_pointer()
            .rounded(px(8.))
            .on_click(move |_, _, cx| open_room(&store, room, cx))
            .tooltip(Tooltip::with_meta(
                format!("{} · {context}", a.spec.name),
                format!("{status} · {model}"),
            ))
            .child(Avatar::new(a.spec.name.clone()).size(px(36.)).status(Some(activity.dot())))
            .child(
                stack()
                    .flex_1()
                    .gap(px(3.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(t.metrics.text_base)
                            .text_color(if selected { c.accent } else { c.text })
                            .child(a.spec.name.clone()),
                    )
                    .child(
                        line()
                            .text_size(t.metrics.text_sm)
                            .text_color(c.text_muted)
                            .gap(px(6.))
                            .when(room.thread.is_some(), |d| d.child(glyph(icons::POST, 14.)))
                            .child(div().min_w_0().truncate().child(subtitle)),
                    ),
            )
            .into_any_element()
    }

    fn inspector(&self, a: &AgentInfo, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let store = self.store.read(cx);
        // The account the agent runs on (UI preferences), else the provider's
        // signed-in account from the daemon's auth status.
        let label = store.account_for(a).map(|acc| acc.label.clone()).or_else(|| {
            let status = store.auth_for(&a.spec.provider)?;
            ModelAccount::from_auth(std::slice::from_ref(status)).into_iter().next().map(|acc| acc.label)
        });
        let provider = provider_label(&a.spec.provider);
        let account = label.map(|label| format!("{provider} · {label}")).unwrap_or(provider);
        let id = a.id;
        let token = |icon: &'static str, value: u64, direction: &'static str| {
            line()
                .id(SharedString::from(format!("usage-{id}-{direction}")))
                .gap(px(5.))
                .tooltip(Tooltip::text(format!("{value} {direction} tokens")))
                .child(glyph(icon, 14.))
                .child(format_count(value))
        };
        let branch = a.branch.clone();
        stack()
            .gap(px(8.))
            .p(px(11.))
            .bg(c.background)
            .rounded(px(11.))
            .text_size(t.metrics.text_xs)
            .text_color(c.text_muted)
            .child(
                line().gap(px(8.)).child(glyph(icons::USER, 16.)).child(
                    div()
                        .id(SharedString::from(format!("account-{id}")))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .tooltip(Tooltip::text(account.clone()))
                        .child(account),
                ),
            )
            .child(
                line()
                    .gap(px(8.))
                    .child(glyph(icons::ROBOT, 16.))
                    .child(div().flex_1().min_w_0().truncate().child(model_label(store, a).to_owned()))
                    .when_some(a.spec.reasoning_effort.clone(), |d, effort| {
                        if is_pragma(Some(&effort)) { d.child(div().text_color(c.warning).child("Pragma")) } else { d.child(effort) }
                    }),
            )
            // What it can do and who does each part, as one line of badges (each with its sentence).
            .child(line().gap(px(8.)).child(glyph(icons::CAPABILITY, 16.)).child(crate::capabilities::AgentCaps::new(id)))
            .when(!a.branch.is_empty(), |d| {
                d.child(
                    line()
                        .gap(px(8.))
                        .child(glyph(icons::BRANCH, 16.))
                        .child(
                            div()
                                .id(SharedString::from(format!("branch-{id}")))
                                .tooltip(Tooltip::text(branch.clone()))
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(t.fonts.mono.clone())
                                .child(branch.clone()),
                        )
                        .child(
                            IconButton::new(SharedString::from(format!("copy-branch-{id}")), icons::COPY)
                                .tooltip("Copy branch")
                                .on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(branch.clone()))),
                        ),
                )
            })
            .child(
                line()
                    .gap(px(8.))
                    .child(glyph(icons::GAUGE, 16.))
                    .child(div().flex_1().min_w_0().truncate().child("Tokens"))
                    .child(token(icons::DOWN, a.input_tokens, "input"))
                    .child(token(icons::UP, a.output_tokens, "output")),
            )
            .child(
                line()
                    .gap(px(8.))
                    .pt(px(3.))
                    .child(
                        glyph(icons::SHIELD, 16.).text_color(if a.spec.permission_mode == PermissionMode::FullAuto {
                            c.warning
                        } else {
                            c.text_muted
                        }),
                    )
                    .map(|d| match &self.mode {
                        Some((current, menu, _)) if *current == id => d.child(div().flex_1().min_w_0().child(menu.clone())),
                        _ => d.child(permission_label(a.spec.permission_mode)),
                    }),
            )
            .into_any_element()
    }
}
