use super::*;

impl SymbolSearchWidget {
    pub(super) fn results_body(&self, cx: &Context<Self>) -> AnyElement {
        let show = |icon: &'static str, title: &'static str, detail: &str| notice(icon, title, detail.to_owned(), cx);
        let stats = self.synced.as_ref().and_then(|(_, stats)| stats.as_ref());
        let body = if self.category.is_none() {
            show(icons::FOLDER, "No project selected", "Choose a project to browse its symbols.").into_any_element()
        } else if self.loading && self.visible.is_empty() {
            Spinner::new("sym-searching").label("Searching symbols…").into_any_element()
        } else if let Some(e) = &self.error {
            show(icons::ERROR, "The search did not work", e)
                .child(Button::subtle("sym-retry", "Try again").size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| this.refresh(cx))))
                .into_any_element()
        } else if self.shown_query.is_empty() && self.scoped.is_none() {
            // No request is sent for an empty query (mlcd's index answers nothing for it).
            match stats {
                Some(stats) if stats.symbols == 0 => show(icons::SYMBOL, "Nothing to search yet", "The code of this project is being read, or it has none. Search again in a moment."),
                _ => show(icons::SEARCH, "Find a symbol", EMPTY_QUERY_HINT),
            }
            .into_any_element()
        } else if self.hits().is_empty() {
            show(icons::SEARCH, "No matching symbols", "Try a shorter name, file path or signature.")
                .child(Button::subtle("sym-clear-query", "Clear search").size(ButtonSize::Sm).on_click(cx.listener(|this, _, w, cx| {
                    this.set_query("", cx);
                    w.focus(&this.input.focus_handle(cx), cx);
                })))
                .into_any_element()
        } else if self.visible.is_empty() && self.file.is_some() {
            show(icons::FILE, "No symbols in this file", "Search all files or change your query.")
                .child(
                    Button::subtle("sym-reset-file", "Search all files")
                        .size(ButtonSize::Sm)
                        .on_click(cx.listener(|this, _, _, cx| this.set_file(None, cx))),
                )
                .into_any_element()
        } else if self.visible.is_empty() {
            show(icons::SYMBOL, "No matches of this kind", "There are symbols with this name, of other kinds.")
                .child(Button::subtle("sym-reset-filter", "Show all kinds").size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| {
                    this.filter = FILTERS[0].0;
                    this.rebuild(cx);
                })))
                .into_any_element()
        } else {
            uniform_list(
                "symbol-results",
                self.visible.len(),
                cx.processor(|this, range: std::ops::Range<usize>, _, cx| range.map(|ix| this.render_hit(ix, cx)).collect::<Vec<_>>()),
            )
            .guard_scroll(&self.list)
            .with_decoration(mlc_ui_kit::ListScrollbar::new(cx.entity_id(), &self.list))
            .flex_1()
            .min_h_0()
            .w_full()
            .into_any_element()
        };

        column().debug_selector(|| "sym-body".into()).flex_1().scroll_axes("sym-body", false, self.visible.is_empty()).child(body).into_any_element()
    }
}
