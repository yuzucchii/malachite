use super::*;

impl DiffWidget {
    fn empty(&self, cx: &Context<Self>) -> AnyElement {
        let sm = |id: &'static str, text: &'static str| Button::subtle(id, text).size(ButtonSize::Sm);
        let content = if self.category.is_none() {
            notice(icons::FOLDER, "Choose a project", "Select a project in the sidebar to review its changes.", cx)
        } else if let Some(e) = &self.error {
            notice(icons::ERROR, "Couldn’t load changes", e.clone(), cx)
                .child(sm("diff-retry", "Try again").on_click(cx.listener(|this, _, _, cx| this.refresh(cx))))
        } else if self.loading_log || self.loading_diff {
            div().p(px(16.)).child(Spinner::new("diff-spin").label(if self.loading_log { "Loading history…" } else { "Loading changes…" }))
        } else if self.unavailable && self.selected.is_some() {
            notice(icons::INFO, "Change unavailable", UNAVAILABLE_TEXT, cx)
        } else if self.selected.is_some() {
            notice(icons::DIFF, "No file changes", "This commit has no files to compare.", cx)
        } else if !self.log.is_empty() {
            notice(icons::SEARCH, "No matching commits", "Try a shorter message, author, branch or hash.", cx).child(
                sm("diff-reset", "Clear search").on_click(cx.listener(|this, _, w, cx| {
                    this.search.update(cx, |input, cx| input.clear(cx));
                    w.focus(&this.search.focus_handle(cx), cx);
                })),
            )
        } else if self.branch.is_some() {
            notice(icons::BRANCH, "No commits here", "Look for changes on another branch.", cx)
                .child(sm("diff-all", "All branches").on_click(cx.listener(|this, _, _, cx| this.set_branch(None, cx))))
        } else {
            notice(icons::COMMIT, "No commits yet", "The first commit will appear here.", cx)
        };
        column().scroll_y("diff-empty").debug_selector(|| "diff-empty".into()).flex_1().child(content).into_any_element()
    }

    fn review(&self, cx: &Context<Self>) -> AnyElement {
        if self.rows.is_empty() {
            return self.empty(cx);
        }
        let c = &cx.theme().colors;
        column()
            .flex_1()
            .child(self.review_controls(cx).debug_selector(|| "diff-controls".into()))
            .child(
                column().flex_1().bg(c.code_bg).overflow_hidden().child(self.selectable_lines(
                    list(self.diff_list.clone(), cx.processor(|this, ix, _, cx| this.render_diff_row(ix, cx))).guard_scroll(&self.diff_list, "diff-lines")
                        .flex_1()
                        .min_h_0()
                        .w_full(),
                    cx,
                )),
            )
            .into_any_element()
    }

    /// The inspector in the density of this frame (`self.compact`): a low pane leaves the selected commit's row out.
    fn page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let c = &cx.theme().colors;
        let current = (!self.history_open && !self.compact).then(|| self.current(cx)).flatten();
        if current.is_none() {
            self.current_row.set(None);
        }
        // The branch is read here and merged in the terminal. A low pane keeps to the changes.
        let branch = self.branch.as_ref().filter(|b| *b != merge::MAIN && !self.compact);
        let merge = branch.map(|b| merge::command_line(MERGE_SELECTOR, "Merge in the terminal".into(), merge::command(b, merge::MAIN), cx));
        let place = self.current_row.clone();
        column()
            .size_full()
            .id("diff-inspector")
            // Keep the shortcuts active when the search field is hidden.
            .when(!self.history_open, |d| d.track_focus(&self.search.focus_handle(cx)))
            .capture_key_down(cx.listener(Self::keys))
            .when(self.category.is_some(), |d| d.child(self.toolbar(window, cx).debug_selector(|| "diff-toolbar".into())))
            .children(merge)
            .when_some(
                self.error.as_ref().filter(|_| !self.rows.is_empty() || (self.history_open && !self.matching.is_empty())),
                |d, e| {
                    d.child(
                        div()
                            .debug_selector(|| "diff-error".into())
                            // Gives way to the list under it, down to a line.
                            .flex_shrink(1.)
                            .min_h(px(24.))
                            .max_h(px(66.))
                            .scroll_y("diff-error")
                            .px(px(16.))
                            .py(px(6.))
                            .text_color(c.danger)
                            .child(mlc_ui_kit::select::words("error", e.clone())),
                    )
                },
            )
            .when(self.history_open, |d| d.child(if self.matching.is_empty() { self.empty(cx) } else { self.history(cx) }))
            .when(!self.history_open, |d| {
                let current = current.map(|row| {
                    div()
                        .debug_selector(|| "diff-current".into())
                        .flex_none()
                        .on_children_prepainted(move |bounds, _, _| place.set(bounds.first().copied()))
                        .child(row)
                });
                d.children(current).child(self.review(cx))
            })
    }
}

impl Render for DiffWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        frame(&self.panel, cx, |this, compact, window, cx| {
            this.compact = compact;
            this.page(window, cx)
        })
    }
}
