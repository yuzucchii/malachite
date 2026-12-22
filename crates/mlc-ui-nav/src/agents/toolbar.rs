//! Project scope and a quiet search bar. Extra filters are revealed on demand.
use super::*;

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
        if self.options.is_some() {
            if key != "escape" {
                return;
            }
            self.options = None;
        } else if command && !mods.shift && !mods.alt && key == "f" {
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
            let position = menu_anchor(self.list.bounds_for_item(self.cursor), self.list.viewport_bounds());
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
                self.list.scroll_to_reveal_item(ix);
                self.tiles_scroll.scroll_to_item(ix);
            } else {
                return;
            }
        }
        cx.stop_propagation();
        cx.notify()
    }

    pub(super) fn options(&self, cx: &Context<Self>) -> Menu {
        let mut menu = Menu::new("agents-options").on_dismiss(cx.listener(|this, _, _, cx| {
            this.options = None;
            cx.notify();
        }));
        if matches!(self.scope, AgentScope::Pinned(_)) {
            menu = menu
                .item_with(
                    Some(icons::UNPIN.into()),
                    "Follow current project",
                    None,
                    cx.listener(|this, _, _, cx| {
                        this.options = None;
                        this.set_scope(AgentScope::Project, cx);
                    }),
                )
                .separator();
        } else {
            menu = menu.header("Scope");
            for (scope, title) in [(AgentScope::Project, "Current project"), (AgentScope::All, "All projects")] {
                menu = menu.item_with(
                    (self.scope == scope).then(|| icons::CHECK.into()),
                    title,
                    None,
                    cx.listener(move |this, _, _, cx| {
                        this.options = None;
                        this.set_scope(scope, cx);
                    }),
                );
            }
            menu = menu.separator();
        }
        menu = menu.header("Show");
        for (ix, (title, filter)) in SHOWN.into_iter().enumerate() {
            menu = menu.item_with(
                (self.filter == filter).then(|| icons::CHECK.into()),
                title,
                Some(keys::label(&format!("alt-{}", ix + 1)).into()),
                cx.listener(move |this, _, _, cx| {
                    this.options = None;
                    this.filter = filter;
                    this.reset = true;
                    cx.notify();
                }),
            );
        }
        menu = menu.separator().header("Sort by");
        for sort in [AgentSort::Activity, AgentSort::Newest, AgentSort::Name] {
            menu = menu.item_with(
                (self.sort == sort).then(|| icons::CHECK.into()),
                sort.control().0,
                None,
                cx.listener(move |this, _, _, cx| {
                    this.options = None;
                    this.sort = sort;
                    this.reset = true;
                    cx.notify();
                }),
            );
        }
        menu
    }

    pub(super) fn toolbar(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let state = self.store.read(cx);
        let category = self.last_project.or_else(|| project(state, AgentScope::Project));
        let name = self
            .last_project
            .and_then(|id| state.category(id))
            .map_or("All projects", |project| project.name.as_str());
        let title = match SHOWN.iter().find(|(_, filter)| *filter == self.filter) {
            Some((filter, _)) if self.filter != AgentFilter::All => format!("{name} · {filter}"),
            _ => name.to_owned(),
        };
        // The agent whose room is open: one click to let it go (or to hire it back) without finding its row.
        let selected = state
            .selected_room
            .and_then(|room| state.agents.values().filter(|a| a.room == room).min_by_key(|a| (a.meta.fired.is_some(), a.created_ms, a.id)));
        let header = mlc_ui_kit::panel::context(title, cx)
            .children(selected.map(|a| super::review::fire_action("agents-toolbar", a)))
            .child({
                let this = cx.entity();
                ItemViewSwitch::new("agents-view", self.view).on_change(move |view, _, cx| this.update(cx, |t, cx| t.set_view(view, cx)))
            })
            .child(
                IconButton::new("agents-search", icons::SEARCH)
                    .selected(self.searching)
                    .tooltip(if self.searching {
                        format!("Close search · {}", keys::label("escape"))
                    } else {
                        format!("Search agents · {}", keys::label("secondary-f"))
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.searching {
                            this.close_search(w, cx);
                        } else {
                            this.searching = true;
                            this.input.focus_handle(cx).focus(w, cx);
                        }
                        cx.notify();
                    })),
            )
            .child(
                IconButton::new("agents-options-toggle", icons::PROJECT_OPTIONS)
                    .selected(
                        self.scope != AgentScope::Project || self.filter != AgentFilter::All || self.sort != AgentSort::Activity,
                    )
                    .tooltip("Project scope, filters and sorting")
                    .on_click(cx.listener(|this, ev: &gpui::ClickEvent, w, cx| {
                        this.focus.focus(w, cx);
                        this.options = Some(ev.position());
                        cx.notify();
                    })),
            )
            .child(
                IconButton::new("agents-new", icons::PLUS)
                    .tooltip(format!("New agent · {}", keys::label("secondary-n")))
                    .disabled(state.categories.is_empty())
                    .on_click(move |_, _, cx| open_dialog(DialogRequest::SpawnAgent { category, forum: None }, cx)),
            );
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(mlc_ui_kit::panel::GAP))
            .child(header)
            .when(self.searching, |d| d.child(search(&self.input, window, cx)))
            .children(self.fire_overlay(cx))
            .into_any_element()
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
