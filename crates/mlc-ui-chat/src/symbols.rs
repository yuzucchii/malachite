//! [`SymbolSearchWidget`]: query → symbol hits from the category's code index.

use std::time::Duration;

use gpui::{
    App, AppContext as _, ClipboardItem, Context, ElementId, Entity, FocusHandle, Focusable, Hsla, IntoElement, Render,
    SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use mlc_protocol::*;
use mlc_ui_kit::{Badge, HighlightedLabel, IconButton, InputEvent, Label, LabelColor, Spinner, TextInput, fuzzy_match, icons};
use mlc_ui_state::AppStore;
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};

use crate::model;

/// Max results requested per query.
pub const SEARCH_LIMIT: u32 = 100;
/// Debounce between keystrokes and the request.
pub const DEBOUNCE: Duration = Duration::from_millis(150);

pub struct SymbolSearchWidget {
    store: Entity<AppStore>,
    pinned: Option<CategoryId>,
    category: Option<CategoryId>,
    input: Entity<TextInput>,
    /// Query of the results currently shown.
    shown_query: String,
    results: Vec<SymbolHit>,
    selected: Option<usize>,
    loading: bool,
    error: Option<String>,
    search_task: Option<Task<()>>,
    /// Query of the last scheduled search (dedupes Changed events).
    scheduled_query: Option<String>,
    /// Store data rendered besides the results (category name, index
    /// stats): re-render only when it changes.
    synced: Option<(u64, Option<IndexStats>)>,
    _subscriptions: Vec<Subscription>,
}

impl SymbolSearchWidget {
    /// State: `{"category": "<id>", "query": "..."}` (both optional).
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let query = state.get("query").and_then(|q| q.as_str()).unwrap_or("").to_string();
        let input = cx.new(|cx| TextInput::single_line(cx).placeholder("Search symbols…").with_text(query.clone()));
        let subs = vec![
            cx.observe(&store, |this, _, cx| this.sync(cx)),
            cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev {
                InputEvent::Changed => this.schedule_search(DEBOUNCE, cx),
                InputEvent::Submit(_) => this.schedule_search(Duration::ZERO, cx),
            }),
        ];
        let mut this = Self {
            store,
            pinned: crate::parse_category(&state),
            category: None,
            input,
            shown_query: String::new(),
            results: Vec::new(),
            selected: None,
            loading: false,
            error: None,
            search_task: None,
            scheduled_query: None,
            synced: None,
            _subscriptions: subs,
        };
        this.sync(cx);
        this
    }

    pub fn query(&self, cx: &App) -> String { self.input.read(cx).text().to_string() }

    pub fn results(&self) -> &[SymbolHit] { &self.results }

    /// Replace the query and search immediately.
    pub fn set_query(&mut self, query: &str, cx: &mut Context<Self>) {
        let q = query.to_string();
        self.input.update(cx, |i, cx| i.set_text(q, cx));
        self.schedule_search(Duration::ZERO, cx);
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let (cat, shown) = {
            let s = self.store.read(cx);
            let cat = crate::effective_category(s, self.pinned);
            (cat, (s.meta_revision, cat.and_then(|c| s.index_stats.get(&c).cloned())))
        };
        let changed = self.synced.as_ref() != Some(&shown);
        self.synced = Some(shown);
        if cat != self.category {
            self.category = cat;
            self.results.clear();
            self.selected = None;
            self.schedule_search(Duration::ZERO, cx);
            cx.notify();
        } else if changed {
            cx.notify();
        }
    }

    fn schedule_search(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let query = self.input.read(cx).text().trim().to_string();
        let Some(cat) = self.category else { return };
        if !delay.is_zero() && self.scheduled_query.as_deref() == Some(query.as_str()) {
            return;
        }
        self.scheduled_query = Some(query.clone());
        if query.is_empty() {
            self.search_task = None;
            self.results.clear();
            self.shown_query.clear();
            self.selected = None;
            self.loading = false;
            self.error = None;
            cx.notify();
            return;
        }
        self.loading = true;
        cx.notify();
        self.search_task = Some(cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let Ok(task) = this.update(cx, |this, cx| this.store.update(cx, |s, cx| s.search_symbols(cat, query.clone(), SEARCH_LIMIT, cx)))
            else {
                return;
            };
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.category != Some(cat) {
                    return;
                }
                this.loading = false;
                match res {
                    Ok(hits) => {
                        this.results = hits;
                        this.error = None;
                    }
                    Err(e) => {
                        this.results.clear();
                        this.error = Some(e);
                    }
                }
                this.shown_query = query;
                this.selected = if this.results.is_empty() { None } else { Some(0) };
                cx.notify();
            });
        }));
    }

    fn kind_color(kind: SymbolKind, cx: &App) -> Hsla {
        let c = &cx.theme().colors;
        match kind {
            SymbolKind::Function | SymbolKind::Method => c.info,
            SymbolKind::Struct | SymbolKind::Class | SymbolKind::Enum | SymbolKind::Type | SymbolKind::Interface | SymbolKind::Trait => {
                c.success
            }
            SymbolKind::Constant | SymbolKind::Variable | SymbolKind::Field => c.warning,
            SymbolKind::Macro => c.danger,
            SymbolKind::Module | SymbolKind::Other => c.text_muted,
        }
    }
}

impl Render for SymbolSearchWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let cat_name = self.category.and_then(|id| self.store.read(cx).category(id).map(|c| c.name.clone()));
        let indexed = self.category.and_then(|id| self.store.read(cx).index_stats.get(&id).cloned());
        let query = self.shown_query.clone();
        let rows = self.results.iter().enumerate().map(|(ix, hit)| {
            let positions = fuzzy_match(&query, &hit.name).map(|m| m.positions).unwrap_or_default();
            let location = format!("{}:{}", hit.path, hit.line);
            let copy_loc = location.clone();
            let selected = self.selected == Some(ix);
            let hover = c.hover;
            div()
                .id(ElementId::named_usize("sym", ix))
                .flex()
                .flex_col()
                .gap(px(2.))
                .w_full()
                .min_w_0()
                .px(px(8.))
                .py(px(5.))
                .rounded(t.metrics.radius_sm)
                .cursor_pointer()
                .when(selected, |d| d.bg(c.selected))
                .when(!selected, |d| d.hover(move |s| s.bg(hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected = Some(ix);
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .child(Badge::new(model::symbol_kind_label(hit.kind)).color(Self::kind_color(hit.kind, cx)))
                        .child(div().flex_none().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_sm).child(HighlightedLabel::new(hit.name.clone(), positions)))
                        .when_some(hit.scope.clone(), |d, scope| d.child(div().flex_none().max_w(px(160.)).truncate().text_size(t.metrics.text_xs).text_color(c.text_faint).child(scope)))
                        .child(div().flex_1())
                        .child(
                            div()
                                .flex_shrink_0()
                                .max_w(px(220.))
                                .truncate()
                                .font_family(t.fonts.mono.clone())
                                .text_size(t.metrics.text_xs)
                                .text_color(c.text_muted)
                                .child(location),
                        )
                        .child(
                            IconButton::new(ElementId::named_usize("sym-copy", ix), icons::COPY)
                                .tooltip("Copy path:line")
                                .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_loc.clone()))),
                        ),
                )
                .when(!hit.signature.is_empty(), |d| {
                    d.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .pl(px(4.))
                            .font_family(t.fonts.mono.clone())
                            .text_size(t.metrics.text_xs)
                            .text_color(c.text_faint)
                            .child(hit.signature.clone()),
                    )
                })
        });
        let status: Option<gpui::AnyElement> = if self.category.is_none() {
            Some(Label::faint("No project selected.").small().into_any_element())
        } else if let Some(e) = &self.error {
            Some(Label::new(e.clone()).color(LabelColor::Danger).small().into_any_element())
        } else if self.loading && self.results.is_empty() {
            Some(Spinner::new("sym-spin").label("Searching…").into_any_element())
        } else if self.shown_query.is_empty() {
            Some(Label::faint("Type to search functions, types and constants.").small().into_any_element())
        } else if self.results.is_empty() {
            Some(Label::faint(format!("No symbols match “{}”.", self.shown_query)).small().into_any_element())
        } else {
            None
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(c.background)
            .text_color(c.text)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .p(px(10.))
                    .border_b_1()
                    .border_color(c.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(Label::new(icons::SYMBOL).color(LabelColor::Muted))
                            .child(Label::new(cat_name.unwrap_or_else(|| "Symbols".into())).bold().truncate())
                            .child(div().flex_1())
                            .when(self.loading, |d| d.child(Spinner::new("sym-busy")))
                            .when_some(indexed, |d, st| {
                                d.child(Label::faint(format!("{} files · {} symbols", model::compact_count(st.files), model::compact_count(st.symbols))).small())
                            })
                            .when(!self.results.is_empty(), |d| d.child(Badge::new(self.results.len().to_string()))),
                    )
                    .child(self.input.clone()),
            )
            .child(
                div()
                    .id("sym-results")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(6.))
                    .children(status.map(|s| div().p(px(6.)).child(s)))
                    .children(rows),
            )
    }
}

impl Focusable for SymbolSearchWidget {
    fn focus_handle(&self, cx: &App) -> FocusHandle { self.input.focus_handle(cx) }
}

impl Widget for SymbolSearchWidget {
    fn kind(&self) -> SharedString { crate::SYMBOLS_KIND.into() }

    fn title(&self, _cx: &App) -> SharedString { "Symbols".into() }

    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::SYMBOL.into()) }

    fn save_state(&self, cx: &App) -> Value {
        let mut v = json!({ "query": self.input.read(cx).text() });
        if let Some(c) = self.pinned {
            v["category"] = json!(c.to_string());
        }
        v
    }

    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> { Some(self.input.focus_handle(cx)) }
}
