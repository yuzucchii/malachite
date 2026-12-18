use super::*;

impl SymbolSearchWidget {
    /// Inspector keys (captured, so they work while the search field has focus):
    /// ⌘F (Ctrl+F elsewhere) focuses the search; with it focused, Up/Down and
    /// PageUp/PageDown move through the hits, Escape closes what is open (the
    /// pending "open first hit", details, filters), then clears the query, then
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
                "escape" if self.filters_open => self.filters_open = false,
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

    pub(super) fn toolbar(&self, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let t = cx.theme();
        let c = &t.colors;
        let project = self.category.and_then(|id| self.store.read(cx).category(id)).map(|p| p.name.clone()).unwrap_or_else(|| "Symbols".into());
        let filtered = self.filter.read(cx).selected() != Some(0) || self.order.read(cx).selected() != Some(0);
        let controls = search(&self.input, window, cx).when(!self.input.read(cx).is_empty(), |d| {
            d.child(
                IconButton::new("sym-clear", icons::CLOSE).tooltip(format!("Clear search · {}", keys::label("escape"))).on_click(cx.listener(
                    |this, _, w, cx| {
                        this.set_query("", cx);
                        w.focus(&this.input.focus_handle(cx), cx);
                    },
                )),
            )
        });
        column()
            .flex_none()
            .px(px(mlc_ui_kit::panel::INSET))
            .pt(px(4.))
            .pb(px(if self.compact { 6. } else { 10. }))
            .gap(px(if self.compact { 6. } else { mlc_ui_kit::panel::GAP }))
            .when(!self.compact, |d| {
                d.child(
                    mlc_ui_kit::panel::context(project, cx)
                        .when(self.loading, |d| d.child(Spinner::new("sym-refreshing")))
                        .when(!self.loading, |d| d.children(self.count_caption().map(|count| caption(count, cx)))),
                )
            })
            .child(
                row()
                    .gap(px(8.))
                    .child(controls)
                    .child(
                        IconButton::new("sym-options", icons::PROJECT_OPTIONS)
                            .selected(self.filters_open || filtered)
                            .tooltip("Filter, sort and refresh")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.filters_open = !this.filters_open;
                                this.details_open = false;
                                cx.notify();
                            })),
                    )
                    .when(self.compact && self.file.is_some(), |d| {
                        d.child(
                            IconButton::new("sym-unlock-file", icons::UNPIN)
                                .tooltip("Show all files")
                                .on_click(cx.listener(|this, _, _, cx| this.set_file(None, cx))),
                        )
                    }),
            )
            .when(self.filters_open, |d| {
                d.child(
                    row()
                        .gap(px(8.))
                        .child(div().flex_1().min_w_0().child(self.filter.clone()))
                        .child(div().flex_1().min_w_0().child(self.order.clone()))
                        .child(
                            IconButton::new("sym-refresh", icons::REFRESH)
                                .tooltip("Refresh symbols")
                                .disabled(self.loading)
                                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                        ),
                )
            })
            .when_some(self.file.as_ref().filter(|_| !self.compact), |d, path| {
                d.child(
                    row()
                        .h(px(32.))
                        .rounded(px(9.))
                        .bg(c.accent_subtle)
                        .pl(px(10.))
                        .gap(px(7.))
                        .child(glyph(icons::PIN, c.accent))
                        .child(file_location("sym-current-file".into(), path, None, cx))
                        .child(
                            IconButton::new("sym-unpin-file", icons::CLOSE)
                                .tooltip("Show all files")
                                .on_click(cx.listener(|this, _, _, cx| this.set_file(None, cx))),
                        ),
                )
            })
    }
}
