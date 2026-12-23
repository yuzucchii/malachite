//! `AgentsWidget`: every agent (of the selected project or all), with
//! presence, state, model, permission mode, token usage, pending permission
//! requests and stop. The scope, search text, filter and sort are saved with
//! the widget (`"scope"`/`"category"`, `"query"`, `"filter"`, `"sort"`, `"view"`). `"view"` is the item view
//! (list rows, grid tiles or cards, switched in the header); an absent value is the list.

use crate::forms::DialogRequest;
use crate::keys;
use crate::overlay::open_dialog;
use crate::palette::list_nav::{
    context_key, filter_key, glyph, menu_anchor, open_room, option_types_ascii, options_menu, search,
};
use crate::status::{AgentActivity, PERMISSION_MODES, agent_state_long, permission_mode_index, provider_label};
use crate::time::format_count;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, SharedString, Subscription, Window, div, px};
use gpui::{ListAlignment, ListState, list};
use mlc_protocol::*;
use mlc_ui_kit::scroll::{AtStart, Edits};
use mlc_ui_kit::{
    Avatar, Button, ButtonSize, IconButton, InputEvent, ItemCollection, ItemView, ItemViewSwitch, Label, ListScrollExt as _, Menu, Select,
    SelectEvent, SelectOption, TextInput, Tooltip, icons,
};
use mlc_ui_state::{AppStore, ModelAccount, StoreState};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};
mod model;
mod review;
mod row;
#[cfg(test)]
mod tests;
mod toolbar;
use model::{AgentFilter, AgentSort, Item, PanelRow, Requests, model_label, panel_agents, permission_label, project, requests};
pub use model::{AgentScope, activity_rank, agents_for_panel, permission_summary};
pub use review::{FireAgentRequested, FireDialog, fire_button, fired_note, rehire};
pub struct AgentsWidget {
    store: Entity<AppStore>,
    scope: AgentScope,
    input: Entity<TextInput>,
    mode: Option<(AgentId, Entity<Select>, Subscription)>,
    expanded: Option<AgentId>,
    focus: FocusHandle,
    searching: bool,
    options: Option<gpui::Point<gpui::Pixels>>,
    filter: AgentFilter,
    sort: AgentSort,
    rows: Vec<PanelRow>,
    /// What `list` holds: the rows and the headings between them.
    items: Vec<(Item, usize)>,
    list: ListState,
    cursor: usize,
    /// How the agents are laid out (list rows, grid tiles, cards).
    view: ItemView,
    /// Width of the tiles' container, measured while painted (columns for the keyboard).
    tiles_width: std::rc::Rc<std::cell::Cell<f32>>,
    tiles_scroll: gpui::ScrollHandle,
    reset: bool,
    last_project: Option<CategoryId>,
    _subs: Vec<Subscription>,
}

impl AgentsWidget {
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let scope = if let Some(category) = state.get("category").and_then(Value::as_str).and_then(|id| id.parse().ok()) {
            AgentScope::Pinned(category)
        } else {
            match state.get("scope").and_then(Value::as_str) {
                Some("all") => AgentScope::All,
                _ => AgentScope::Project,
            }
        };
        let view = ItemView::from_state(&state);
        let query = state.get("query").and_then(Value::as_str).unwrap_or_default().to_string();
        let searching = !query.trim().is_empty();
        let filter = state.get("filter").and_then(Value::as_str).and_then(AgentFilter::from_key).unwrap_or(AgentFilter::All);
        let sort = state.get("sort").and_then(Value::as_str).and_then(AgentSort::from_key).unwrap_or(AgentSort::Activity);
        let input = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Search agents")
                .bordered(false)
                .placeholder("Search agents")
                .with_text(query)
        });
        let subs = vec![
            // Agent states, tokens and permissions are navigation metadata.
            crate::observe_swarms_with(&store, cx, |_, cx| cx.notify()),
            cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev {
                InputEvent::Changed => {
                    this.cursor = 0;
                    this.reset = true;
                    cx.notify();
                }
                InputEvent::Submit(_) => {
                    this.update_rows(cx);
                    let room = this
                        .rows
                        .get(this.cursor)
                        .filter(|row| row.swarm.is_none())
                        .and_then(|row| this.store.read(cx).agents.get(&row.id))
                        .map(|a| a.room);
                    if let Some(room) = room {
                        open_room(&this.store, room, cx);
                    }
                }
            }),
        ];
        Self {
            store,
            scope,
            input,
            mode: None,
            expanded: None,
            focus: cx.focus_handle(),
            searching,
            options: None,
            filter,
            sort,
            rows: Vec::new(),
            items: Vec::new(),
            list: ListState::new(0, ListAlignment::Top, px(200.)),
            cursor: 0,
            view,
            tiles_width: Default::default(),
            tiles_scroll: gpui::ScrollHandle::new(),
            reset: true,
            last_project: None,
            _subs: subs,
        }
    }

    pub fn view(&self) -> ItemView {
        self.view
    }

    /// Switches how the agents are laid out. The widget keeps its place and size; the cursor stays
    /// on the same agent.
    pub fn set_view(&mut self, view: ItemView, cx: &mut Context<Self>) {
        if self.view == view {
            return;
        }
        self.view = view;
        self.list.reset(self.items.len());
        cx.notify();
    }

    /// Tiles per row in the wrapped views (1 in the list).
    fn tile_columns(&self) -> usize {
        mlc_ui_kit::items::columns(self.view, self.tiles_width.get())
    }

    pub fn scope(&self) -> AgentScope {
        self.scope
    }
    pub fn set_scope(&mut self, scope: AgentScope, cx: &mut Context<Self>) {
        self.scope = scope;
        self.reset = true;
        cx.notify();
    }

    fn filtered<'a>(&self, state: &'a StoreState, pending: &Requests<'_>, cx: &App) -> Vec<&'a AgentInfo> {
        panel_agents(state, self.scope, self.input.read(cx).text(), self.filter, self.sort, pending)
    }

    /// Ids of all matches in display order, including offscreen agents.
    pub fn listed(&self, cx: &App) -> Vec<AgentId> {
        let state = self.store.read(cx);
        self.filtered(state, &requests(state), cx).into_iter().map(|a| a.id).collect()
    }
}

impl Widget for AgentsWidget {
    fn kind(&self) -> SharedString {
        "agents".into()
    }
    fn title(&self, cx: &App) -> SharedString {
        match self.scope {
            AgentScope::Pinned(id) => self
                .store
                .read(cx)
                .category(id)
                .map(|cat| format!("Agents · {}", cat.name).into())
                .unwrap_or_else(|| "Agents".into()),
            AgentScope::All => "Agents · All".into(),
            AgentScope::Project => "Agents".into(),
        }
    }
    fn icon(&self, _cx: &App) -> Option<SharedString> {
        Some(icons::AGENT.into())
    }
    fn save_state(&self, cx: &App) -> Value {
        let mut state = match self.scope {
            AgentScope::Pinned(id) => json!({"category":id.to_string()}),
            AgentScope::All => json!({"scope":"all"}),
            AgentScope::Project => json!({"scope":"project"}),
        };
        let query = self.input.read(cx).text();
        if !query.trim().is_empty() {
            state["query"] = json!(query);
        }
        if self.filter != AgentFilter::All {
            state["filter"] = json!(self.filter.key());
        }
        if self.sort != AgentSort::Activity {
            state["sort"] = json!(self.sort.key());
        }
        self.view.save_into(&mut state);
        state
    }
    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        Some(if self.searching {
            self.input.focus_handle(cx)
        } else {
            self.focus.clone()
        })
    }
}

impl AgentsWidget {
    // Keep an editor for the expanded agent only, including while it scrolls off screen.
    fn sync_mode(&mut self, cx: &mut Context<Self>) {
        let Some((id, mode)) = self
            .expanded
            .and_then(|id| self.store.read(cx).agents.get(&id))
            .filter(|a| AgentActivity::of(&a.state).is_live())
            .map(|a| (a.id, a.spec.permission_mode))
        else {
            self.mode = None;
            return;
        };
        let selected = Some(permission_mode_index(mode));
        if let Some((current, menu, _)) = &self.mode
            && *current == id
        {
            if menu.read(cx).selected() != selected {
                menu.update(cx, |s, cx| s.set_selected(selected, cx));
            }
            return;
        }
        let menu = cx.new(|cx| {
            let options = PERMISSION_MODES
                .iter()
                .map(|m| SelectOption::simple(permission_label(*m)))
                .collect();
            Select::new(options, cx).field("Permission mode").selected_index(selected)
        });
        let sub = cx.subscribe(&menu, move |this, _, event: &SelectEvent, cx| {
            let SelectEvent::Changed(index, _) = event;
            if let Some(mode) = PERMISSION_MODES.get(*index).copied() {
                this.store.update(cx, |s, cx| s.set_permission_mode(id, mode, cx)).detach();
            }
        });
        self.mode = Some((id, menu, sub));
    }

    /// List the agents of a workflow, or fold them into its row. The cursor stays on that row.
    fn toggle_swarm(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(swarm) = self.rows.get(ix).and_then(|row| row.swarm.as_ref()) else { return };
        model::toggle_swarm(&swarm.id);
        self.cursor = ix;
        cx.notify();
    }

    fn toggle_details(&mut self, id: AgentId, cx: &mut Context<Self>) {
        let previous = self.expanded;
        self.expanded = (previous != Some(id)).then_some(id);
        for (i, (item, row)) in self.items.iter().enumerate() {
            if *item == Item::Agent(id) {
                self.cursor = *row;
            }
            if *item == Item::Agent(id) || previous.is_some_and(|previous| *item == Item::Agent(previous)) {
                self.list.remeasure_items(i..i + 1)
            }
        }
        self.reveal(self.cursor);
        cx.notify();
    }

    /// The item that draws row `ix`.
    fn item_of(&self, ix: usize) -> usize {
        self.items.iter().position(|(item, row)| *row == ix && !matches!(item, Item::Heading(_))).unwrap_or(ix)
    }

    /// Scroll the list until row `ix` is in view; on the way up, with the heading right above it.
    fn reveal(&self, ix: usize) {
        let item = self.item_of(ix);
        let headed = item > 0 && matches!(self.items[item - 1].0, Item::Heading(_));
        let up = item <= self.list.logical_scroll_top().item_ix;
        self.list.scroll_to_reveal_item(if headed && up { item - 1 } else { item });
    }

    fn update_rows(&mut self, cx: &mut Context<Self>) {
        let state = self.store.read(cx);
        if let AgentScope::Pinned(id) = self.scope
            && !state.categories.is_empty()
            && state.category(id).is_none()
        {
            self.scope = AgentScope::Project;
        }
        let active = project(state, self.scope);
        let pending = requests(state);
        let matches = self.filtered(state, &pending, cx);
        let rows = PanelRow::collect(state, &matches, &pending, self.sort, !self.input.read(cx).text().trim().is_empty());
        let items = model::items(&rows, self.sort);
        if self.reset || self.last_project != active {
            self.last_project = active;
            self.cursor = 0;
            self.list.reset(items.len());
            self.reset = false;
        } else if rows != self.rows {
            // Do not jump to a different person when another worker requests a permission.
            self.cursor = self
                .rows
                .get(self.cursor)
                .and_then(|row| rows.iter().position(|r| r.is(row)))
                .unwrap_or_else(|| self.cursor.min(rows.len().saturating_sub(1)));
            let edits = Edits::between(&self.items, &items, |(item, _)| item.clone());
            edits.apply(&self.list, AtStart::ShowNew);
            for (old, new) in edits.kept() {
                if self.rows[self.items[old].1] != rows[items[new].1] {
                    self.list.remeasure_items(new..new + 1);
                }
            }
        } else {
            return;
        }
        if self.expanded.is_some_and(|id| !rows.iter().any(|r| r.id == id && r.swarm.is_none())) {
            self.expanded = None;
        }
        self.rows = rows;
        self.items = items;
    }
}

impl Render for AgentsWidget {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_rows(cx);
        self.sync_mode(cx);
        let t = cx.theme();
        let focused = self.input.read(cx).is_focused(window);
        let keyboard = focused || self.focus.is_focused(window);
        mlc_ui_kit::panel::body(cx)
            .id("nav-agents")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::keyboard))
            .overflow_hidden()
            .child(self.toolbar(window, cx))
            .children(self.options.map(|position| options_menu(position, self.options(cx))))
            .when(self.rows.is_empty(), |d| d.child(self.empty(cx)))
            .when(!self.rows.is_empty() && self.view.is_wrapped(), |d| {
                let items = (0..self.rows.len()).map(|ix| self.render_tile(ix, keyboard, cx)).collect();
                d.child(
                    ItemCollection::new("agents-tiles", self.view, items)
                        .measure(self.tiles_width.clone())
                        .track_scroll(&self.tiles_scroll),
                )
            })
            .when(!self.rows.is_empty() && !self.view.is_wrapped(), |d| {
                let rows = cx.processor(move |this, ix, _, cx| this.render_item(ix, keyboard, cx));
                d.child(list(self.list.clone(), rows).guard_scroll(&self.list, "agents-list").flex_1().min_h_0().w_full())
            })
            .when(focused && !self.rows.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .h(px(34.))
                        .gap(px(8.))
                        .text_color(t.colors.text_muted)
                        .text_size(t.metrics.text_xs)
                        .child(div().flex_none().child(format!("{} / {}", self.cursor + 1, self.rows.len())))
                        .child(div().min_w_0().truncate().child(format!(
                            "{} opens · {} details",
                            keys::label("enter"),
                            keys::label("alt-d")
                        ))),
                )
            })
    }
}
