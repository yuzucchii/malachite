//! What the Agents view puts in its pane header (`Widget::controls`), its search field and its keys.
use super::*;
use mlc_ui_workspace::{MenuChoice, MenuGroup, WidgetAction};

/// The first four share ⌥1..⌥4 with `filter_key`, which takes exactly four.
const FILTERS: [(&str, AgentFilter); 4] = [
    ("All", AgentFilter::All),
    ("Live", AgentFilter::Live),
    ("Review", AgentFilter::Review),
    ("Stopped", AgentFilter::Stopped),
];
/// Agents that were let go are listed here and nowhere else (⌥5).
const FIRED: (&str, AgentFilter) = ("Fired", AgentFilter::Fired);
const SHOWN: [(&str, AgentFilter); 5] = [FILTERS[0], FILTERS[1], FILTERS[2], FILTERS[3], FIRED];

impl AgentSort {
    fn control(self) -> (&'static str, Self) {
        match self {
            Self::Activity => ("Activity", Self::Newest),
            Self::Newest => ("Newest", Self::Name),
            Self::Name => ("Name", Self::Activity),
        }
    }
}

/// What the header of the pane says and offers.
pub(super) fn of(this: &Entity<AgentsWidget>, cx: &App) -> WidgetControls {
    let me = this.read(cx);
    let state = me.store.read(cx);
    let category = project(state, me.scope).or_else(|| project(state, AgentScope::Project));
    let shown = project(state, me.scope).and_then(|id| state.category(id)).map_or("All projects", |p| p.name.as_str());
    let context = match SHOWN.iter().find(|(_, filter)| *filter == me.filter) {
        Some((filter, _)) if me.filter != AgentFilter::All => format!("{shown} · {filter}"),
        _ => shown.to_owned(),
    };
    let (label, key) = if me.searching { ("Close search", "escape") } else { ("Search agents", "secondary-f") };
    let actions = vec![
        WidgetAction::new("agents-search", icons::SEARCH, label, WidgetControls::on(this, |t, w, cx| t.toggle_search(w, cx)))
            .keys(keys::label(key))
            .selected(me.searching),
        WidgetAction::new("agents-new", icons::PLUS, "New agent", move |_, cx| open_dialog(DialogRequest::SpawnAgent { category, forum: None }, cx))
            .keys(keys::label("secondary-n"))
            .disabled(state.categories.is_empty()),
    ];
    let views = ItemView::ALL.map(|view| {
        let run = WidgetControls::on(this, move |t, _, cx| t.set_view(view, cx));
        MenuChoice::choose(format!("agents-view-{}", view.key()), view.label(), me.view == view, run)
    });
    let filters = SHOWN.iter().enumerate().map(|(ix, &(title, filter))| {
        let run = WidgetControls::on(this, move |t, _, cx| t.show(filter, cx));
        MenuChoice::choose(format!("agents-show-{}", filter.key()), title, me.filter == filter, run).keys(keys::label(&format!("alt-{}", ix + 1)))
    });
    let sorts = [AgentSort::Activity, AgentSort::Newest, AgentSort::Name].map(|sort| {
        let run = WidgetControls::on(this, move |t, _, cx| t.sort_by(sort, cx));
        MenuChoice::choose(format!("agents-sort-{}", sort.key()), sort.control().0, me.sort == sort, run)
    });
    let scope = |id: &str, title: String, scope: AgentScope| {
        MenuChoice::choose(format!("agents-scope-{id}"), title, me.scope == scope, WidgetControls::on(this, move |t, _, cx| t.set_scope(scope, cx)))
    };
    let mut scopes = vec![scope("current", "The open project".into(), AgentScope::Project), scope("all", "All projects".into(), AgentScope::All)];
    // A view that was opened for one project stays on it until another choice is made here.
    if let AgentScope::Pinned(id) = me.scope {
        scopes.push(scope("pinned", format!("Only {}", state.category(id).map_or("this project", |p| p.name.as_str())), me.scope));
    }
    let mut menu = vec![
        MenuGroup::new("View", views.into()),
        MenuGroup::new("Show", filters.collect()),
        MenuGroup::new("Sort by", sorts.into()),
        MenuGroup::new("Projects", scopes),
    ];
    // The agent whose room is open can be let go (or hired back) without finding its row.
    let open = state.selected_room.and_then(|room| {
        state.agents.values().filter(|a| a.room == room).min_by_key(|a| (a.meta.fired.is_some(), a.created_ms, a.id))
    });
    if let Some(agent) = open {
        menu.push(MenuGroup::new("", vec![super::review::fire_choice(agent)]));
    }
    WidgetControls { context: Some(context.into()), actions, menu }
}

impl AgentsWidget {
    fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.filter = AgentFilter::All;
        self.input.update(cx, |i, cx| i.clear(cx));
        self.searching = false;
        self.reset = true;
        cx.notify();
    }
    fn close_search(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.searching = false;
        self.input.update(cx, |input, cx| input.clear(cx));
        self.focus.focus(w, cx);
        cx.notify();
    }

    pub(super) fn keyboard(&mut self, ev: &gpui::KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        let mods = ev.keystroke.modifiers;
        let command = keys::secondary(&mods);
        let editing = self.input.read(cx).is_focused(w);
        if command && !mods.shift && !mods.alt && key == "f" {
            self.searching = true;
            self.input.focus_handle(cx).focus(w, cx);
            self.input.update(cx, |i, cx| i.select_all_text(cx));
        } else if !editing && !self.focus.is_focused(w) {
            return;
        } else if context_key(ev) {
            let Some(row) = self.rows.get(self.cursor) else { return };
            // The row of a workflow has no menu: its chat is the orchestrator's.
            if row.swarm.is_some() {
                return;
            }
            let position = menu_anchor(self.list.bounds_for_item(self.item_of(self.cursor)), self.list.viewport_bounds());
            mlc_ui_state::show_menu(mlc_ui_state::Surface::Agent(row.id), position, w, cx);
        } else if mods.alt && !mods.shift && !command && key == "d" && !(editing && option_types_ascii(ev)) {
            // Consumed even without a row, so ⌥D never types "∂" into the search
            // (on a layout where ⌥D types an ASCII symbol, the search gets it).
            match self.rows.get(self.cursor).map(|row| (row.id, row.swarm.is_some())) {
                Some((_, true)) => self.toggle_swarm(self.cursor, cx),
                Some((id, false)) => self.toggle_details(id, cx),
                None => {}
            }
        } else if mods.alt && !mods.shift && !command && !mods.control && key == "5" && !(editing && option_types_ascii(ev)) {
            self.filter = FIRED.1;
            self.reset = true;
        } else {
            let next = self.sort.control().1;
            if filter_key(ev, editing, &FILTERS, &mut self.filter, &mut self.sort, next) {
                self.reset = true;
            } else if key == "escape"
                && let Some(id) = self.expanded
            {
                self.toggle_details(id, cx);
            } else if key == "escape" && self.searching {
                self.close_search(w, cx);
            } else if key == "escape" && self.filter != AgentFilter::All {
                self.clear_search(cx);
                self.focus.focus(w, cx);
            } else if key == "enter" && self.focus.is_focused(w) && mods == Default::default() {
                let Some(row) = self.rows.get(self.cursor) else { return };
                if row.swarm.is_some() {
                    self.toggle_swarm(self.cursor, cx);
                } else if let Some(room) = self.store.read(cx).agents.get(&row.id).map(|agent| agent.room) {
                    open_room(&self.store, room, cx);
                }
            } else if !mods.alt
                && !mods.shift
                && let Some(ix) = if self.view.is_wrapped() {
                    mlc_ui_kit::items::step(self.view, key, command, editing, self.cursor, self.rows.len(), self.tile_columns())
                } else {
                    model::next_index(key, command, editing, self.cursor, self.rows.len())
                }
            {
                self.cursor = ix;
                self.reveal(ix);
                self.tiles_scroll.scroll_to_item(ix);
            } else {
                return;
            }
        }
        cx.stop_propagation();
        cx.notify()
    }

    pub(super) fn toggle_search(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.searching {
            return self.close_search(w, cx);
        }
        self.searching = true;
        self.input.focus_handle(cx).focus(w, cx);
        cx.notify();
    }

    fn show(&mut self, filter: AgentFilter, cx: &mut Context<Self>) {
        self.filter = filter;
        self.reset = true;
        cx.notify();
    }

    fn sort_by(&mut self, sort: AgentSort, cx: &mut Context<Self>) {
        self.sort = sort;
        self.reset = true;
        cx.notify();
    }

    /// The field over the list while somebody searches, and the dialog that lets an agent go.
    pub(super) fn head(&self, window: &Window, cx: &Context<Self>) -> Vec<AnyElement> {
        let field = self.searching.then(|| search(&self.input, window, cx));
        field.into_iter().chain(self.fire_overlay(cx)).collect()
    }

    pub(super) fn empty(&self, cx: &Context<Self>) -> AnyElement {
        let filtered = self.filter != AgentFilter::All || !self.input.read(cx).is_empty();
        let none_fired = self.filter == AgentFilter::Fired && self.input.read(cx).is_empty();
        let c = &cx.theme().colors;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(10.))
            .items_center()
            .justify_center()
            .p(px(16.))
            .child(glyph(if filtered { icons::SEARCH } else { icons::ROBOT }, 26.).text_color(c.text_muted))
            .child(Label::muted(if none_fired {
                "Nobody has been let go"
            } else if filtered {
                "No matching agents"
            } else {
                "No agents yet"
            }))
            .when(filtered, |d| {
                d.child(
                    Button::subtle("reset-agents", "Clear filters")
                        .size(ButtonSize::Sm)
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.clear_search(cx);
                            this.focus.focus(w, cx);
                        })),
                )
            })
            .into_any_element()
    }
}
