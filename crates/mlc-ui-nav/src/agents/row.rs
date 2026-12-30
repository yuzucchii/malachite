//! A row says who, where and in what state. Only requests and the details somebody asked for
//! use extra height. GPUI's variable-height list creates the visible rows.
use super::model::{SwarmRow, spawned_by, toggle_collapsed};
use super::*;
use mlc_protocol::pragma::is_pragma;
use mlc_ui_kit::layout::{column as stack, row as line};

/// Between the edge of a card and what is in it, and again between the edge of its big button and the picture.
const CARD_INSET: f32 = 6.;
const PICTURE: f32 = 36.;
const PICTURE_GAP: f32 = 10.;
/// The column of the button that shows the details.
const DISCLOSURE: f32 = 32.;
/// The picture of an agent that another one started: smaller, so that the two are not taken for equals.
const CHILD_PICTURE: f32 = 28.;
/// From the top of a card to the middle of its picture and of the button beside it, whatever stands under the name.
const PICTURE_MIDDLE: f32 = 35.;
/// The height of the one row of a workflow's agents.
const SWARM_ROW: f32 = 38.;
/// Between a line of the tree and what it leads to.
const BRANCH_GAP: f32 = 4.;
/// The space under each row.
const ROW_GAP: f32 = 4.;

/// The buttons at the end of a row, two at most: what one does with an agent in this state, and the menu of the row, which
/// has everything else. Their place is kept while they are not seen, so nothing moves.
fn row_buttons(a: &AgentInfo, live: bool, group: SharedString, shown: bool, cx: &App) -> gpui::Stateful<gpui::Div> {
    let id = a.id;
    let first = if a.meta.fired.is_some() {
        IconButton::new(SharedString::from(format!("agent-rehire-{id}")), icons::UNDO)
            .size(ButtonSize::Sm)
            .tooltip("Hire back")
            .on_click(move |_, _, cx| super::review::rehire(id, cx))
    } else if live {
        // It asks first.
        IconButton::new(SharedString::from(format!("agent-stop-{id}")), icons::STOP)
            .size(ButtonSize::Sm)
            .tooltip("Stop agent…")
            .on_click(move |_, _, cx| open_dialog(DialogRequest::StopAgent(id), cx))
    } else {
        IconButton::new(SharedString::from(format!("agent-edit-{id}")), icons::SLIDERS)
            .size(ButtonSize::Sm)
            .tooltip("Model and tuning…")
            .on_click(move |_, _, cx| open_dialog(DialogRequest::EditAgent(id), cx))
    };
    let named = move |name: &'static str, button: IconButton| div().debug_selector(move || format!("agent-{name}-{id}")).child(button);
    mlc_ui_kit::panel::row_actions(group, shown).pr(px(CARD_INSET)).child(named("action", first)).when(cx.has_global::<mlc_ui_state::ContextMenu>(), |d| {
        let menu = IconButton::new(SharedString::from(format!("agent-options-{id}")), icons::MORE)
            .size(ButtonSize::Sm)
            .tooltip("More")
            .on_click(move |ev, w, cx| mlc_ui_state::show_menu(mlc_ui_state::Surface::Agent(id), ev.position(), w, cx));
        d.child(named("options", menu))
    })
}

/// Deepest indentation: further generations stay readable in a narrow panel.
const MAX_INDENT: usize = 3;

fn picture_size(depth: usize) -> f32 { if depth == 0 { PICTURE } else { CHILD_PICTURE } }

/// From the edge of a card, its border counted, to the middle of the picture.
fn picture_middle(depth: usize) -> f32 { 1. + CARD_INSET + DISCLOSURE + CARD_INSET + picture_size(depth) / 2. }

/// How far a card is moved to the right: the button of a child stands on the line that comes down from its parent's picture.
fn indent(depth: usize) -> f32 {
    (0..depth.min(MAX_INDENT)).map(|parent| picture_middle(parent) - (1. + CARD_INSET + DISCLOSURE / 2.)).sum()
}

/// Which lines of the tree go through or into the row `ix`: for each generation down to its own, whether another member of
/// it follows under the same parent; and whether the row has children under it.
pub(super) fn branches(rows: &[PanelRow], ix: usize) -> (Vec<bool>, bool) {
    let depth = |row: &PanelRow| row.depth.min(MAX_INDENT);
    let own = depth(&rows[ix]);
    let mut follows = vec![false; own];
    let mut open = own;
    for row in &rows[ix + 1..] {
        if open == 0 || row.depth == 0 {
            break;
        }
        let next = depth(row);
        if next <= open {
            follows[next - 1] = true;
            open = next - 1;
        }
    }
    (follows, rows.get(ix + 1).is_some_and(|next| depth(next) > own))
}

/// A line of the tree, `left` from the edge of what it stands in.
fn branch(left: f32, cx: &App) -> gpui::Div { div().absolute().left(px(left - 0.5)).w(px(1.)).bg(cx.theme().colors.border_strong) }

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

/// The color of an activity; the heading above a family has that of its most urgent member, not of the parent alone.
fn tone(activity: AgentActivity, cx: &App) -> gpui::Hsla {
    let c = &cx.theme().colors;
    match activity {
        AgentActivity::Waiting => c.warning,
        AgentActivity::Error => c.danger,
        AgentActivity::Busy => c.accent,
        _ => c.text_muted,
    }
}

impl AgentsWidget {
    /// One agent as a tile of the grid or card view (no section headings, no indentation).
    pub(super) fn render_tile(&self, ix: usize, focused: bool, cx: &Context<Self>) -> AnyElement {
        if let Some(swarm) = self.rows.get(ix).and_then(|row| row.swarm.as_ref()) {
            return self.swarm_card(ix, swarm, focused, cx).border_color(cx.theme().colors.border).into_any_element();
        }
        match self.build_card(ix, focused, Some(self.view), cx) {
            Some(card) => card.into_any_element(),
            None => div().into_any_element(),
        }
    }

    /// Item `ix` of the list: a heading, an agent, or the agents of a workflow.
    pub(super) fn render_item(&self, ix: usize, focused: bool, cx: &Context<Self>) -> AnyElement {
        let Some((item, ix)) = self.items.get(ix).map(|(item, row)| (item, *row)) else { return div().into_any_element() };
        let Some(row) = self.rows.get(ix) else { return div().into_any_element() };
        if matches!(item, Item::Heading(_)) {
            let Some((title, count)) = row.section else { return div().into_any_element() };
            return heading(title, count, ix == 0, cx).when(row.swarm.is_none(), |d| d.text_color(tone(row.group, cx))).into_any_element();
        }
        let card = match &row.swarm {
            Some(swarm) => self.swarm_card(ix, swarm, focused, cx),
            None => match self.build_card(ix, focused, None, cx) {
                Some(card) => card,
                None => return div().into_any_element(),
            },
        };
        // Children hang from the picture of their parent.
        let (follows, _) = branches(&self.rows, ix);
        let own = follows.len();
        // The middle of its button, and how far the lines stay away from it.
        let (middle, button) = if row.swarm.is_some() { (px(SWARM_ROW / 2.), px(7. + BRANCH_GAP)) } else { (px(PICTURE_MIDDLE), ButtonSize::Sm.height() / 2. + px(BRANCH_GAP)) };
        let mut lines = Vec::new();
        for (generation, follows) in follows.into_iter().enumerate() {
            let left = indent(generation) + picture_middle(generation);
            if generation + 1 == own {
                lines.push(branch(left, cx).top_0().h(middle - button));
                lines.extend(follows.then(|| branch(left, cx).top(middle + button).bottom_0()));
            } else if follows {
                lines.push(branch(left, cx).top_0().bottom_0());
            }
        }
        stack().relative().w_full().pb(px(ROW_GAP)).child(stack().w_full().pl(px(indent(row.depth))).child(card)).children(lines).into_any_element()
    }

    /// The one row of a workflow's agents: "csv-reports: 23 agents, 18 at work"; a click lists them.
    fn swarm_card(&self, ix: usize, swarm: &SwarmRow, focused: bool, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let t = cx.theme();
        let c = &t.colors;
        let (hover, accent) = (c.hover, c.focus);
        let id = swarm.id.clone();
        // Tiles have no tree.
        let tree = self.view == ItemView::List;
        let depth = self.rows.get(ix).filter(|_| tree).map_or(0, |row| row.depth);
        let parent = tree && branches(&self.rows, ix).1;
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
            .pl(px(CARD_INSET))
            .pr(px(8.))
            .h(px(SWARM_ROW))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(if focused && ix == self.cursor { accent } else { gpui::transparent_black() })
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .text_color(if swarm.working { c.text } else { c.text_muted })
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_swarm(ix, cx)))
            .child(line().flex_none().w(px(DISCLOSURE)).justify_center().child(glyph(if swarm.open { icons::CARET_DOWN } else { icons::CARET_RIGHT }, 14.)))
            .child(line().flex_none().mx(px(CARD_INSET)).w(px(picture_size(depth))).justify_center().child(glyph(icons::PROCESS_TREE, 16.)))
            .when(parent, |d| d.relative().child(branch(picture_middle(depth) - 1., cx).top(px(SWARM_ROW / 2. + 8. + BRANCH_GAP - 1.)).bottom(px(-(ROW_GAP + 1.)))))
            .child(div().flex_1().min_w_0().truncate().child(swarm.label.clone()))
    }

    /// The agent's card: who, where and in what state. `tile`: `Some(Grid)` is the compact tile, `Some(Cards)` a card in
    /// a frame; `None` is a row of the list. A click opens the room. The button on the left shows the details, those on
    /// the right are there while the pointer or the keys are on the row, and the rest is in its right-click menu.
    fn build_card(
        &self,
        ix: usize,
        focused: bool,
        tile: Option<ItemView>,
        cx: &Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let row = self.rows.get(ix)?;
        let state = self.store.read(cx);
        let a = state.agents.get(&row.id)?;
        let compact = tile == Some(ItemView::Grid);
        let c = &cx.theme().colors;
        let selected = state.selected_room == Some(a.room);
        let expanded = self.expanded == Some(a.id) && !compact;
        // An agent on hold waits (for a limit's reset, the owner or a raised cap): never Idle, Error or Offline.
        let activity = row.activity.held(a);
        let held = row.requests.is_empty() && crate::status::shown_hold(a).is_some();
        let id = a.id;
        let room = a.room;
        let pending = row
            .requests
            .iter()
            .filter_map(|id| state.permissions.get(id))
            .map(|p| self.approval(p, cx));
        let state_text = if !row.requests.is_empty() {
            "Needs approval".into()
        } else if held {
            // "Waiting for Claude's 5-hour limit · resumes at 2:00 pm"; without usage.v1, what the meta says.
            state.hold_status(id, mlc_protocol::now_ms()).map_or_else(|| crate::status::agent_label_long(a), |s| sentence_case(&s))
        } else {
            agent_state_long(&a.state)
        };
        let cursor = focused && ix == self.cursor;
        let group = SharedString::from(format!("agent-card-{id}"));
        let hover = c.hover;
        let (list, item) = (self.list.clone(), self.item_of(ix));
        // Under the name, not under the button and the picture.
        let depth = if tile.is_none() { row.depth } else { 0 };
        let under_name = px(CARD_INSET + picture_size(depth) + PICTURE_GAP + if compact { 0. } else { DISCLOSURE });
        let parent = tile.is_none() && branches(&self.rows, ix).1;
        let card = stack()
            .id(group.clone())
            .debug_selector(|| format!("agent-card-{id}"))
            .group(group.clone())
            .w_full()
            .flex_none()
            .rounded(cx.theme().metrics.radius)
            .p(px(CARD_INSET))
            .gap(px(CARD_INSET))
            .border_1()
            .border_color(if cursor {
                c.border_strong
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
                    let position = menu_anchor(list.bounds_for_item(item), list.viewport_bounds());
                    mlc_ui_state::show_menu(mlc_ui_state::Surface::Agent(id), position, w, cx);
                }
            })
            // Before the rest, so that a request or the details cover it. The border is not part of what it is placed in.
            .when(parent, |d| {
                let top = PICTURE_MIDDLE + picture_size(depth) / 2. + BRANCH_GAP;
                d.relative().child(branch(picture_middle(depth) - 1., cx).top(px(top - 1.)).bottom(px(-(ROW_GAP + 1.))))
            })
            .child(
                line()
                    .when(!compact, |d| d.child(self.disclosure(id, expanded, cx)))
                    .child(self.identity(a, activity, held, state_text, picture_size(depth), cx))
                    .when(!compact, |d| d.child(row_buttons(a, row.activity.is_live(), group, cursor, cx))),
            )
            .children(self.fold(row, cx).filter(|_| !compact).map(|fold| line().pl(under_name).child(fold)))
            .children(self.badges(a, expanded, cx).filter(|_| !compact).map(|badges| badges.pl(under_name)))
            .children(pending)
            .when(expanded, |d| d.child(self.inspector(a, cx)));
        Some(card)
    }

    /// Shows and hides the details of an agent, on the left of its row.
    fn disclosure(&self, id: AgentId, expanded: bool, cx: &Context<Self>) -> gpui::Div {
        let top = px(PICTURE_MIDDLE - 1. - CARD_INSET) - ButtonSize::Sm.height() / 2.;
        div().flex_none().self_start().mt(top).w(px(DISCLOSURE)).flex().justify_center().debug_selector(move || format!("agent-details-{id}")).child(
            IconButton::new(SharedString::from(format!("agent-details-{id}")), if expanded { icons::CARET_DOWN } else { icons::CARET_RIGHT })
                .size(ButtonSize::Sm)
                .tooltip(format!("{} · {}", if expanded { "Hide details" } else { "Details" }, keys::label("alt-d")))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_details(id, cx))),
        )
    }

    /// Hides and lists the agents that this one started. A folded one says how many need attention: hiding them must
    /// never hide a request or a failure.
    fn fold(&self, row: &PanelRow, cx: &Context<Self>) -> Option<AnyElement> {
        let d = row.descendants;
        if d.total == 0 {
            return None;
        }
        let t = cx.theme();
        let c = &t.colors;
        let (id, folded, hover, focus) = (row.id, row.collapsed, c.hover, c.focus);
        let mut text = format!("{} spawned", d.total);
        if d.working > 0 {
            text.push_str(&format!(" · {} working", d.working));
        }
        if d.attention > 0 {
            text.push_str(&format!(" · {} need attention", d.attention));
        }
        let tip = if folded { "Show the agents it started" } else { "Hide the agents it started" };
        let fold = line()
            .id(SharedString::from(format!("agent-fold-{id}")))
            .debug_selector(move || format!("agent-fold-{id}"))
            .role(gpui::Role::Button)
            .aria_label(format!("{tip} ({text})"))
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.border_color(focus))
            .border_1()
            .border_color(gpui::transparent_black())
            // The text begins under the name; its hover background reaches past it.
            .ml(px(-(CARD_INSET + 1.)))
            .gap(px(4.))
            .px(px(CARD_INSET))
            .py(px(1.))
            .rounded(t.metrics.radius_sm)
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
            .child(div().min_w_0().truncate().child(text));
        Some(fold.into_any_element())
    }

    /// What the agent was told to be, with its details: who started it, its guardrail preset, fast mode and skills.
    /// Without the details only skills that wait for the person. `None` when there is nothing to say.
    fn badges(&self, a: &AgentInfo, expanded: bool, cx: &Context<Self>) -> Option<gpui::Div> {
        let t = cx.theme();
        let c = &t.colors;
        let state = self.store.read(cx);
        let id = a.id;
        let hover = c.hover;
        let chip = |key: &str, icon: &'static str, text: String, tip: String, color: gpui::Hsla| {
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
                .child(glyph(icon, 12.))
                .child(div().min_w_0().truncate().child(text))
        };
        let mut chips = Vec::new();
        if expanded {
            let tuning = &a.spec.tuning;
            chips.extend(spawned_by(state, a).map(|s| chip("spawned", icons::ROBOT, s.clone(), s, c.text_muted)));
            chips.extend(tuning.guardrails.map(|p| {
                chip("preset", preset_icon(p), p.label().to_owned(), format!("{} guardrails: {}", p.label(), p.blurb()), c.text_muted)
            }));
            if tuning.speed == Some(Speed::Fast) {
                chips.push(chip("fast", icons::FAST, "Fast".into(), "Fast mode: the provider's quicker tier".into(), c.accent));
            }
        }
        // "N skills" (with how many wait for the owner): opens the Skills panel pinned to this agent.
        let waiting = state.pending_decisions_of(id).len();
        if let Some(text) = state.shelf_summary(id).chip().filter(|_| expanded || waiting > 0) {
            let store = self.store.clone();
            let color = if waiting > 0 { c.warning } else { c.text_muted };
            let tip = if waiting > 0 { format!("{text}: {waiting} waiting for you. Open the skills shelf") } else { format!("{text}. Open the skills shelf") };
            let text = if waiting > 0 { format!("{text} · {waiting} waiting") } else { text };
            chips.push(chip("skills", "\u{e0e6}", text, tip, color).cursor_pointer().hover(move |s| s.bg(hover)).on_click(move |_, _, cx| {
                cx.stop_propagation();
                store.update(cx, |s, cx| s.show_skills(id, cx));
            }));
        }
        (!chips.is_empty()).then(|| line().flex_wrap().gap(px(6.)).children(chips))
    }

    /// Keeps the keyboard cursor on the row that was folded.
    fn reset_cursor_to(&mut self, id: AgentId) {
        if let Some(i) = self.rows.iter().position(|r| r.id == id && r.swarm.is_none()) {
            self.cursor = i;
        }
    }

    /// The button that is most of the row: the picture, the name, the room and the state. It opens the room.
    fn identity(&self, a: &AgentInfo, activity: AgentActivity, held: bool, status: String, picture: f32, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let state = self.store.read(cx);
        let (id, room) = (a.id, a.room);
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
        let accent = c.focus;
        // A fired agent is dimmed and says why instead of where it sits.
        let fired = super::review::fired_note(a);
        let subtitle = fired.clone().unwrap_or_else(|| context.clone());
        // What works, waits or failed says it in a line of its own; "Idle" and "Stopped" fit beside the room.
        let sign = match activity {
            AgentActivity::Error => Some(icons::WARNING),
            AgentActivity::Waiting if held => Some(icons::CLOCK),
            AgentActivity::Waiting => Some(icons::SHIELD),
            AgentActivity::Busy => Some(icons::PULSE),
            AgentActivity::Idle | AgentActivity::Stopped => None,
        };
        let quiet = match &a.state {
            _ if sign.is_some() || fired.is_some() => None,
            AgentState::Finished { .. } => Some("Finished".to_owned()),
            _ => Some(status.clone()),
        };
        line()
            .id(SharedString::from(format!("agent-room-{id}")))
            .debug_selector(move || format!("agent-room-{id}"))
            .when(fired.is_some(), |d| d.opacity(0.55))
            .flex_1()
            .min_w_0()
            .items_start()
            .gap(px(PICTURE_GAP))
            .p(px(CARD_INSET - 1.))
            .border_1()
            .border_color(gpui::transparent_black())
            .role(gpui::Role::Button)
            .aria_label(format!("Open {context} · {} · {status} · {model}", a.spec.name))
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.border_color(accent))
            .cursor_pointer()
            .rounded(t.metrics.radius_sm)
            .on_click(move |_, _, cx| open_room(&store, room, cx))
            .tooltip(Tooltip::with_meta(
                format!("{} · {context}", a.spec.name),
                format!("{status} · {model}"),
            ))
            .child(div().flex_none().mt(px(PICTURE_MIDDLE - 1. - CARD_INSET * 2. - picture / 2.)).child(Avatar::new(a.spec.name.clone()).size(px(picture)).status(Some(activity.dot()))))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(t.metrics.text_base)
                            .text_color(c.text)
                            .child(a.spec.name.clone()),
                    )
                    .child(
                        line()
                            .text_size(t.metrics.text_sm)
                            .text_color(c.text_muted)
                            .gap(px(6.))
                            .when(room.thread.is_some(), |d| d.child(glyph(icons::POST, 14.)))
                            .child(div().min_w_0().truncate().child(subtitle))
                            .children(quiet.map(|text| {
                                div().flex_none().debug_selector(move || format!("agent-status-{id}")).child(format!("· {text}"))
                            })),
                    )
                    .children(sign.map(|icon| {
                        line()
                            .items_start()
                            .gap(px(6.))
                            .text_size(t.metrics.text_xs)
                            .text_color(tone(activity, cx))
                            .child(glyph(icon, 14.))
                            .child(div().debug_selector(move || format!("agent-status-{id}")).min_w_0().child(status))
                    })),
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
                        if is_pragma(Some(&effort)) { d.child(div().text_color(c.warning).child("Pragma")) } else { d.children(effort_text(Some(&effort))) }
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
