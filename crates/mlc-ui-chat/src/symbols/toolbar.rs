//! The keys, the search field and what the pane header has.
use super::*;

impl SymbolSearchWidget {
    /// Inspector keys (captured, so they work while the search field has focus):
    /// ⌘F (Ctrl+F elsewhere) focuses the search; with it focused, Up/Down and
    /// PageUp/PageDown move through the hits, Escape closes what is open (the
    /// pending "open first hit", details), then clears the query, then
    /// shows all files again, and Shift+F10 or the Menu key opens the symbol
    /// menu under the selected hit.
    pub(super) fn keys(&mut self, ev: &gpui::KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if m.secondary(cx) && !m.shift && !m.alt && ev.keystroke.key == "f" {
            w.focus(&self.input.focus_handle(cx), cx);
            cx.stop_propagation();
            return;
        }
        if !self.input.read(cx).is_focused(w) || self.input.read(cx).buffer().marked_range().is_some() {
            return;
        }
        let key = &ev.keystroke;
        if context_key(ev) {
            let Some(hit) = self.selected.and_then(|i| self.visible.get(i)).and_then(|&i| self.hits().get(i)) else {
                return;
            };
            let surface = Surface::Symbol(hit.name.clone(), format!("{}:{}", hit.path, hit.line));
            show_menu(surface, self.keyboard_menu_position(), w, cx);
        } else if key.modifiers == gpui::Modifiers::default() {
            match key.key.as_str() {
                "up" => self.navigate(-1, cx),
                "down" => self.navigate(1, cx),
                "pageup" => self.navigate(-6, cx),
                "pagedown" => self.navigate(6, cx),
                "escape" if self.open_on_result => self.open_on_result = false,
                "escape" if self.details_open => self.details_open = false,
                "escape" if !self.input.read(cx).is_empty() => self.set_query("", cx),
                "escape" if self.file.is_some() => self.set_file(None, cx),
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Where the symbol menu opens from the keyboard: under the selected
    /// hit's row while the list is drawn (the list's bounds are unscrolled:
    /// its offset is added), else inside the inspector.
    fn keyboard_menu_position(&self) -> gpui::Point<gpui::Pixels> {
        let list_shown = !self.compact || !(self.selected.is_some() && self.details_open);
        let list = self.list.0.borrow().base_handle.clone();
        let row = self
            .selected
            .filter(|_| list_shown)
            .and_then(|i| list.bounds_for_item(i))
            .map(|row| (gpui::Bounds::new(row.origin + list.offset(), row.size), list.bounds()));
        keyboard_menu_position(row, self.panel.get())
    }

    /// The caption beside the project name: hit counts while there is
    /// something listed, else the index size (`IndexStats`).
    fn count_caption(&self) -> Option<String> {
        if self.shown_query.is_empty() && self.scoped.is_none() {
            let stats = self.synced.as_ref().and_then(|(_, stats)| stats.as_ref())?;
            return Some(format!("{} files · {} symbols", model::compact_count(stats.files), model::compact_count(stats.symbols)));
        }
        Some(match (self.visible.len(), self.hits().len()) {
            (n, limit) if self.scoped.is_none() && limit == SEARCH_LIMIT as usize => format!("{n} of {limit} fetched"),
            (1, 1) => "1 symbol".to_owned(),
            (n, total) if n == total => format!("{n} symbols"),
            (n, total) => format!("{n} of {total}"),
        })
    }

    /// The search field (it stays: the hits are what this view is).
    pub(super) fn search_row(&self, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let field = search(&self.input, window, cx).when(!self.input.read(cx).is_empty(), |d| {
            d.child(
                IconButton::new("sym-clear", icons::CLOSE).tooltip(format!("Clear search · {}", keys::label("escape"))).on_click(cx.listener(
                    |this, _, w, cx| {
                        this.set_query("", cx);
                        w.focus(&this.input.focus_handle(cx), cx);
                    },
                )),
            )
        });
        row().flex_none().px(px(mlc_ui_kit::panel::INSET)).pt(px(8.)).pb(px(if self.compact { 6. } else { 10. })).child(field)
    }

    fn set_kind(&mut self, kind: &'static str, cx: &mut Context<Self>) {
        self.filter = kind;
        self.rebuild(cx);
    }

    fn set_order(&mut self, order: &'static str, cx: &mut Context<Self>) {
        self.order = order;
        self.rebuild(cx);
    }
}

/// The pane header: the project, what is left out and how many there are; the menu has the kinds, the file and the order.
pub(super) fn controls(this: &Entity<SymbolSearchWidget>, cx: &App) -> WidgetControls {
    let me = this.read(cx);
    let Some(project) = me.category.and_then(|id| me.store.read(cx).category(id)) else { return WidgetControls::default() };
    let label = |choices: &[(&'static str, &'static str)], id: &str| choices.iter().find(|c| c.0 == id).map(|c| c.1.to_owned());
    let name = |path: &str| file_parts(path).0.to_owned();
    let context: Vec<String> = me
        .pinned
        .is_none()
        .then(|| project.name.clone())
        .into_iter()
        .chain(me.file.as_deref().map(name))
        .chain(label(FILTERS, me.filter).filter(|_| me.filter != FILTERS[0].0))
        .chain(me.count_caption())
        .collect();
    let mut kinds: Vec<_> = FILTERS
        .iter()
        .map(|&(id, label)| MenuChoice::choose(format!("sym-kind:{id}"), label, me.filter == id, WidgetControls::on(this, move |this, _, cx| this.set_kind(id, cx))))
        .collect();
    // One file: the one that is kept, else the one of the selected symbol.
    if let Some(file) = me.file.clone().or_else(|| me.selected_hit().map(|hit| hit.path.clone())) {
        let kept = me.file.is_some();
        let set = (!kept).then(|| file.clone());
        kinds.push(MenuChoice::choose("sym-file", format!("Only in {}", name(&file)), kept, WidgetControls::on(this, move |this, _, cx| this.set_file(set.clone(), cx))));
    }
    let orders = ORDERS
        .iter()
        .map(|&(id, label)| MenuChoice::choose(format!("sym-order:{id}"), label, me.order == id, WidgetControls::on(this, move |this, _, cx| this.set_order(id, cx))))
        .collect();
    let refresh = MenuChoice::act("sym-refresh", icons::REFRESH, "Search again", WidgetControls::on(this, |this, _, cx| this.refresh(cx)));
    WidgetControls {
        context: (!context.is_empty()).then(|| context.join(" · ").into()),
        actions: Vec::new(),
        menu: vec![MenuGroup::new("Show", kinds), MenuGroup::new("Sort by", orders), MenuGroup::new("", vec![refresh.disabled(me.loading)])],
    }
}
