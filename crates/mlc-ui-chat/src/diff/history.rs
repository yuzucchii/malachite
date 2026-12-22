//! Changeset selection and search. The collapsed view shows only the
//! active commit. Expanding history gives the list the entire inspector.
use super::*;

/// The history keeps the better part of a row, whatever is above it in a low pane.
const HISTORY_MIN: f32 = 48.;

impl DiffWidget {
    fn selected_index(&self) -> Option<usize> {
        let id = self.selected?;
        self.matching.iter().position(|&i| self.log[i].id == id)
    }

    fn step_commit(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(ix) = self.selected_index() else { return };
        let next = ix.saturating_add_signed(delta).min(self.matching.len() - 1);
        self.log_list.scroll_to_reveal_item(next);
        self.select(self.log[self.matching[next]].id, cx);
    }

    /// Inspector keys (captured, so they work while the search field has focus):
    /// ⌘F (Ctrl+F elsewhere) opens the history search; with the search focused,
    /// Up/Down/PageUp/PageDown step through commits, Enter opens the history,
    /// Escape clears the query then closes it, ⌥↑/⌥↓ (or ⌥PageUp/⌥PageDown)
    /// step through files, and Shift+F10 or the Menu key opens the change
    /// menu under the selected commit.
    pub(super) fn keys(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let m = key.modifiers;
        if m.secondary(cx) && !m.shift && !m.alt && key.key == "f" {
            self.open_history(window, cx);
            cx.stop_propagation();
            return;
        }
        if !self.search.read(cx).is_focused(window) || self.search.read(cx).buffer().marked_range().is_some() {
            return;
        }
        let alt_only = m.alt && !m.shift && !m.control && !m.platform;
        if context_key(event) {
            let Some(id) = self.selected else { return };
            show_menu(Surface::Change(id.to_string()), self.keyboard_menu_position(), window, cx);
        } else if alt_only && !self.history_open && matches!(key.key.as_str(), "pageup" | "pagedown" | "up" | "down") {
            self.step_file(matches!(key.key.as_str(), "pagedown" | "down"), cx);
        } else if m == gpui::Modifiers::default() {
            match key.key.as_str() {
                "enter" if !self.history_open => self.open_history(window, cx),
                "up" => self.step_commit(-1, cx),
                "down" => self.step_commit(1, cx),
                "pageup" => self.step_commit(-5, cx),
                "pagedown" => self.step_commit(5, cx),
                "escape" if self.history_open && !self.search.read(cx).is_empty() => self.search.update(cx, |i, cx| i.clear(cx)),
                "escape" if self.history_open => self.history_open = false,
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify()
    }

    /// Where the change menu opens from the keyboard: under the selected
    /// commit's row (in the history list, or above the changes), else inside
    /// the inspector.
    fn keyboard_menu_position(&self) -> gpui::Point<gpui::Pixels> {
        let row = if self.history_open {
            self.selected_index().and_then(|ix| self.log_list.bounds_for_item(ix)).map(|row| (row, self.log_list.viewport_bounds()))
        } else {
            self.current_row.get().map(|row| (row, row))
        };
        keyboard_menu_position(row, self.panel.get())
    }

    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history_open = true;
        if let Some(ix) = self.selected_index() {
            self.log_list.scroll_to_reveal_item(ix);
        }
        window.focus(&self.search.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn toolbar(&self, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let project = self.category.and_then(|id| self.store.read(cx).category(id)).map(|c| c.name.as_str()).unwrap_or("Changes");
        let title = if self.history_open && !self.compact {
            match (self.matching.len(), self.log.len()) {
                (1, 1) => format!("{project} · 1 commit"),
                (n, total) if n == total => format!("{project} · {n} commits"),
                (n, total) => format!("{project} · {n} of {total}"),
            }
        } else {
            project.to_owned()
        };
        let history = self.history_open;
        let toggle = Button::ghost("diff-history", if history { "Back to diff" } else { "History" })
            .icon(if history { icons::CHEVRON_LEFT } else { icons::CLOCK })
            .size(ButtonSize::Sm)
            .tooltip(if history {
                format!("Return to changes · {}", keys::label("escape"))
            } else {
                format!("Search commits and branches · {}", keys::label("secondary-f"))
            })
            .on_click(cx.listener(|this, _, w, cx| {
                if this.history_open {
                    this.history_open = false;
                    w.focus(&this.search.focus_handle(cx), cx);
                    cx.notify();
                } else {
                    this.open_history(w, cx);
                }
            }));
        let header = mlc_ui_kit::panel::context(title, cx).when(self.loading_log, |d| d.child(Spinner::new("log-refresh"))).child(toggle);
        column()
            .flex_none()
            .gap(px(if self.compact { 6. } else { mlc_ui_kit::panel::GAP }))
            .px(px(mlc_ui_kit::panel::INSET))
            .pt(px(4.))
            .pb(px(if self.compact { 6. } else { 10. }))
            .child(header)
            .when(history, |d| {
                let input = search(&self.search, window, cx).when(!self.search.read(cx).is_empty(), |d| {
                    d.child(
                        IconButton::new("diff-clear", icons::CLOSE)
                            .tooltip(format!("Clear search · {}", keys::label("escape")))
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.search.update(cx, |i, cx| i.clear(cx));
                                w.focus(&this.search.focus_handle(cx), cx)
                            })),
                    )
                });
                d.child(row().child(input)).child(
                    row().gap(px(8.)).child(div().min_w_0().flex_1().child(self.branch_select.clone())).child(
                        IconButton::new("diff-refresh", icons::REFRESH)
                            .tooltip("Refresh history")
                            .disabled(self.loading_log)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
                )
            })
    }

    fn commit_row(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let Some(cs) = self.matching.get(ix).and_then(|&i| self.log.get(i)) else {
            return div().into_any_element();
        };
        let id = cs.id;
        let t = cx.theme();
        let c = &t.colors;
        let hover = c.hover;
        let selected = self.selected == Some(id);
        let history = self.history_open;
        let title = model::first_line(&cs.message);
        let title = if title.is_empty() { "Untitled commit" } else { title }.to_owned();
        let author = self.store.read(cx).author_name(cs.author);
        let hash = id.short();
        let files = if cs.files_changed == 1 { "1 file".to_owned() } else { format!("{} files", cs.files_changed) };
        let detail = format!(
            "{}\n{} · {} · {} · {}\n{} · {}",
            cs.message,
            author,
            cs.branch,
            model::clock_time(cs.created_ms),
            files,
            hash,
            if history { "View changes" } else { "Browse history" }
        );
        let slot = row()
            .gap(px(7.))
            .text_size(t.metrics.text_xs)
            .text_color(c.text_muted)
            .child(div().flex_none().font_family(t.fonts.mono.clone()).text_color(c.accent).child(hash.chars().take(8).collect::<String>()))
            .child(div().min_w_0().truncate().child(author))
            .child(div().flex_1().min_w_0().truncate().child(cs.branch.clone()));
        let item = row()
            .debug_selector(move || format!("{COMMIT_SELECTOR}-{ix}"))
            .id(("diff-commit", ix))
            .role(gpui::Role::Button)
            .aria_label(detail.clone())
            .tooltip(Tooltip::text(detail))
            .h(px(LOG_ROW_HEIGHT - 4.))
            .gap(px(8.))
            .rounded(t.metrics.radius_sm)
            .pl(px(9.))
            .pr(px(5.))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .when(history && selected, |d| d.bg(c.hover))
            .on_mouse_down(MouseButton::Right, move |ev, w, cx| show_menu(Surface::Change(id.to_string()), ev.position, w, cx))
            .on_click(cx.listener(move |this, _, w, cx| {
                this.select(id, cx);
                this.history_open = !history;
                this.log_list.scroll_to_reveal_item(ix);
                w.focus(&this.search.focus_handle(cx), cx);
                cx.notify();
            }))
            .child(glyph(if history { icons::COMMIT } else { icons::CARET_DOWN }, if selected { c.accent } else { c.text_muted }))
            .child(
                column()
                    .flex_1()
                    .gap(px(4.))
                    .line_height(t.metrics.text_base + px(5.))
                    .child(
                        row()
                            .gap(px(6.))
                            .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(title))
                            .child(caption(model::relative_time(cs.created_ms, now_ms()), cx).flex_none()),
                    )
                    .child(slot),
            )
            .when(!history, |d| {
                d.child(IconButton::new("diff-copy-id", icons::COPY).tooltip("Copy changeset ID").on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    cx.write_to_clipboard(ClipboardItem::new_string(id.to_string()));
                }))
            })
            .when(history, |d| d.child(glyph(icons::CHEVRON_RIGHT, c.text_muted)));
        div().h(px(LOG_ROW_HEIGHT)).px(px(8.)).py(px(2.)).child(item).into_any_element()
    }

    pub(super) fn history(&self, cx: &Context<Self>) -> AnyElement {
        list(self.log_list.clone(), cx.processor(|this, ix, _, cx| this.commit_row(ix, cx))).guard_scroll(&self.log_list, "diff-log")
            .w_full()
            .flex_1()
            .flex_shrink_0()
            .min_h(px(HISTORY_MIN))
            .into_any_element()
    }

    pub(super) fn current(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let ix = self.selected_index()?;
        Some(self.commit_row(ix, cx))
    }
}
