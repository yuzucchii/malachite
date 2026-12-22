//! [`SymbolSearchWidget`]: search the project's code index by name, scope,
//! signature or path, then narrow the hits by kind, order them, or keep one
//! file. A kept file lists that file's whole outline (`Outline`) when the
//! source has one, else the search hits in that file. An empty query sends
//! nothing and shows a hint (mlcd's index answers nothing for it).

use std::{cell::OnceCell, time::Duration};

use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, ElementId, Entity, FocusHandle, Focusable, FontWeight, Hsla,
    IntoElement, MouseButton, Render, ScrollStrategy, SharedString, StyledText, Subscription, Task, UniformListScrollHandle, Window,
    div, prelude::*, px, uniform_list,
};
use mlc_protocol::*;
use mlc_ui_kit::{
    Button, ButtonSize, HighlightedLabel, IconButton, InputEvent, ScrollExt, Select, SelectEvent, SelectOption, Spinner, TextInput, Tooltip,
    UniformListScrollExt, fuzzy_match, icons,
};
use mlc_ui_state::{AppStore, Surface, show_menu};
use mlc_ui_theme::{ActiveTheme, keys};
use mlc_ui_workspace::{KindTraits, Widget};
use serde_json::{Value, json};

use crate::inspector::*;
use crate::model;
mod detail;
mod results;
#[cfg(test)]
mod layout_tests;
#[cfg(test)]
mod scroll_tests;
mod toolbar;

/// Bound the response, independently of the number of visible rows.
pub const SEARCH_LIMIT: u32 = 1024;
/// Debounce between keystrokes and the request.
pub const DEBOUNCE: Duration = Duration::from_millis(150);
/// Shown while the query is empty (no request is sent).
pub const EMPTY_QUERY_HINT: &str = "Type to search functions, types and constants.";

const HIT_HEIGHT: f32 = 62.;
/// Debug selector prefix of the hit rows: `"{HIT_SELECTOR}-{row}"` (tests only).
pub const HIT_SELECTOR: &str = "symbol-hit";

/// Dock facts of the `"symbols"` kind (see `mlc_ui_workspace::KindTraits`).
pub(crate) fn kind_traits() -> KindTraits {
    KindTraits { min_size: Some((280., 212.)), tool: true, keywords: "code search definitions".into(), ..Default::default() }
}

fn file_parts(path: &str) -> (&str, &str) {
    match path.rsplit_once(['/', '\\']) {
        Some((dir, file)) if !file.is_empty() => (file, dir),
        _ => (path, ""),
    }
}

/// Keep the filename and line visible first. Only the folder uses leftover space.
pub(crate) fn file_location(id: ElementId, path: &str, line: Option<u32>, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let (file, dir) = file_parts(path);
    div()
        .id(id)
        .tooltip(Tooltip::text(path.to_owned()))
        .flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(6.))
        .text_size(t.metrics.text_xs)
        .text_color(c.text_muted)
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(t.fonts.mono.clone())
                .font_weight(FontWeight::MEDIUM)
                .when(line.is_none(), |d| d.text_color(c.text).text_size(t.metrics.text_sm))
                .child(file.to_owned()),
        )
        .when_some(line, |d, n| d.child(div().flex_none().font_family(t.fonts.mono.clone()).text_color(c.info).child(format!("L{n}"))))
        .when(!dir.is_empty(), |d| d.child(div().flex_1().min_w_0().truncate().child(dir.to_owned())))
        .into_any_element()
}

const FILTERS: &[(&str, &str)] = &[
    ("all", "All kinds"),
    ("fn", "Functions"),
    ("method", "Methods"),
    ("struct", "Structs"),
    ("enum", "Enums"),
    ("trait", "Traits"),
    ("type", "Types"),
    ("const", "Constants"),
    ("mod", "Modules"),
    ("other", "Other"),
];
const ORDERS: &[(&str, &str)] = &[("rank", "Relevance"), ("name", "Name A–Z"), ("path", "File & line"), ("kind", "Kind")];

fn options(choices: &[(&'static str, &'static str)], value: Option<&str>, cx: &mut Context<Select>) -> Select {
    let selected = choices.iter().position(|&(id, _)| Some(id) == value).unwrap_or(0);
    Select::new(choices.iter().map(|&(id, label)| SelectOption::new(id, label)).collect(), cx).selected_index(Some(selected))
}

/// Reorder indices, keeping the original server ranking available without another request.
fn visible_hits(hits: &[SymbolHit], filter: &str, order: &str) -> Vec<usize> {
    let mut visible: Vec<_> = (0..hits.len())
        .filter(|&ix| {
            let kind = model::symbol_kind_label(hits[ix].kind);
            match filter {
                "all" => true,
                "other" => !FILTERS.iter().any(|&(id, _)| id == kind),
                _ => kind == filter,
            }
        })
        .collect();
    match order {
        "name" => visible.sort_by_cached_key(|&ix| hits[ix].name.to_lowercase()),
        "path" => visible.sort_by_key(|&ix| (&hits[ix].path, hits[ix].line)),
        "kind" => visible.sort_by_key(|&ix| (model::symbol_kind_label(hits[ix].kind), &hits[ix].name)),
        _ => {}
    }
    visible
}

/// The outline symbols of one file that match `query`: every word must occur
/// in the name, scope or signature, or the whole query must fuzzy-match the
/// name. An empty query keeps them all. File order (by line) is kept.
fn outline_matches(symbols: &[SymbolHit], query: &str) -> Vec<SymbolHit> {
    let query = query.trim();
    let lower = query.to_lowercase();
    let terms: Vec<&str> = lower.split_whitespace().collect();
    let mut kept: Vec<SymbolHit> = symbols
        .iter()
        .filter(|s| {
            if terms.is_empty() {
                return true;
            }
            let text = format!("{}\n{}\n{}", s.name, s.scope.as_deref().unwrap_or(""), s.signature).to_lowercase();
            terms.iter().all(|t| text.contains(t)) || (query.len().saturating_mul(s.name.len()) <= 65536 && fuzzy_match(query, &s.name).is_some())
        })
        .cloned()
        .collect();
    kept.sort_by_key(|s| s.line);
    kept
}

/// The symbols of the kept file, as answered by `Outline`.
struct FileOutline {
    path: String,
    symbols: Vec<SymbolHit>,
}

pub struct SymbolSearchWidget {
    store: Entity<AppStore>,
    pinned: Option<CategoryId>,
    category: Option<CategoryId>,
    input: Entity<TextInput>,
    filter: Entity<Select>,
    order: Entity<Select>,
    /// Query of the results currently shown.
    shown_query: String,
    results: Vec<SymbolHit>,
    /// Outline of the kept file (`file`), once loaded.
    outline: Option<FileOutline>,
    /// The kept file's outline symbols matching the query, when the outline
    /// has any: these are listed instead of `results`.
    scoped: Option<Vec<SymbolHit>>,
    // Cache by index into `hits()` so sorting and filtering can reuse the highlights.
    matches: Vec<OnceCell<Vec<usize>>>,
    visible: Vec<usize>,
    list: UniformListScrollHandle,
    /// Position within the filtered list.
    selected: Option<usize>,
    /// The pane of the frame being drawn is low (see [`frame`]).
    compact: bool,
    filters_open: bool,
    details_open: bool,
    /// Keep only this file's symbols.
    file: Option<String>,
    loading: bool,
    open_on_result: bool,
    error: Option<String>,
    search_task: Option<Task<()>>,
    outline_task: Option<Task<()>>,
    /// Query of the last scheduled search (dedupes Changed events).
    scheduled_query: Option<String>,
    /// Store data rendered besides the results (category name, index
    /// stats): re-render only when it changes.
    synced: Option<(u64, Option<IndexStats>)>,
    /// The inspector's bounds (keyboard menus open inside it without a row).
    panel: BoundsCell,
    _subscriptions: Vec<Subscription>,
}

impl SymbolSearchWidget {
    /// State: `{"category": "<id>", "query": "...", "filter": "fn", "order": "name"}` (all optional).
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let query = state.get("query").and_then(Value::as_str).unwrap_or_default().to_owned();
        let input = cx.new(|cx| {
            TextInput::single_line(cx).field("Search symbols").bordered(false).clear_on_submit(false).placeholder("Find symbols").with_text(query)
        });
        let filter = cx.new(|cx| options(FILTERS, state.get("filter").and_then(Value::as_str), cx));
        let order = cx.new(|cx| options(ORDERS, state.get("order").and_then(Value::as_str), cx));
        let subs = vec![
            cx.observe(&store, |this, _, cx| this.sync(cx)),
            cx.subscribe(&filter, |this, _, _: &SelectEvent, cx| this.rebuild(cx)),
            cx.subscribe(&order, |this, _, _: &SelectEvent, cx| this.rebuild(cx)),
            cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev {
                InputEvent::Changed => {
                    this.details_open = false;
                    this.schedule_search(DEBOUNCE, cx);
                }
                InputEvent::Submit(_) if this.selected.is_some() && !this.loading => {
                    this.details_open = !this.details_open;
                    this.filters_open = false;
                    cx.notify();
                }
                InputEvent::Submit(_) => {
                    this.schedule_search(Duration::ZERO, cx);
                    // Open the first hit once it arrives (nothing is sent for an empty query).
                    this.open_on_result = this.loading;
                }
            }),
        ];
        let mut this = Self {
            store,
            pinned: crate::parse_category(&state),
            category: None,
            input,
            filter,
            order,
            shown_query: String::new(),
            results: Vec::new(),
            outline: None,
            scoped: None,
            matches: Vec::new(),
            visible: Vec::new(),
            list: UniformListScrollHandle::new(),
            selected: None,
            compact: false,
            filters_open: false,
            details_open: false,
            file: None,
            loading: false,
            open_on_result: false,
            error: None,
            search_task: None,
            outline_task: None,
            scheduled_query: None,
            synced: None,
            panel: Default::default(),
            _subscriptions: subs,
        };
        this.sync(cx);
        this
    }

    pub fn query(&self, cx: &App) -> String { self.input.read(cx).text().to_string() }

    /// Hits of the last search (server ranking, before filters).
    pub fn results(&self) -> &[SymbolHit] { &self.results }

    /// The rows listed now, after the kind filter, the order and the kept file.
    pub fn visible(&self) -> Vec<&SymbolHit> { self.visible.iter().filter_map(|&ix| self.hits().get(ix)).collect() }

    /// The file whose symbols are kept (`None` = all files).
    pub fn file(&self) -> Option<&str> { self.file.as_deref() }

    /// The highlighted row (moved by Up/Down).
    pub fn selected_hit(&self) -> Option<&SymbolHit> { self.selected.and_then(|i| self.visible.get(i)).and_then(|&i| self.hits().get(i)) }

    /// Whether the highlighted symbol's details are shown (Enter toggles them).
    pub fn details_open(&self) -> bool { self.selected.is_some() && self.details_open }

    /// Replace the query and search immediately.
    pub fn set_query(&mut self, query: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |i, cx| i.set_text(query.to_owned(), cx));
        self.schedule_search(Duration::ZERO, cx);
    }

    /// Keep only `file`'s symbols (its outline when the source has one), or
    /// show every file again (`None`).
    pub fn set_file(&mut self, file: Option<String>, cx: &mut Context<Self>) {
        if file == self.file {
            return;
        }
        self.file = file;
        self.details_open = false;
        if self.outline.as_ref().map(|o| &o.path) != self.file.as_ref() {
            self.outline = None;
        }
        self.load_outline(cx);
        self.rebuild(cx);
    }

    /// The list `visible` indexes: the kept file's outline, or the search hits.
    fn hits(&self) -> &[SymbolHit] { self.scoped.as_deref().unwrap_or(&self.results) }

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
            self.search_task = None;
            self.outline_task = None;
            self.scheduled_query = None;
            self.error = None;
            self.loading = false;
            self.open_on_result = false;
            self.file = None;
            self.outline = None;
            self.results.clear();
            self.matches.clear();
            self.rebuild(cx);
            self.schedule_search(Duration::ZERO, cx);
        } else if changed {
            cx.notify();
        }
    }

    /// Load the outline of the kept file (once per file; errors, such as an
    /// mlcd without `Outline`, fall back to the hits in that file).
    fn load_outline(&mut self, cx: &mut Context<Self>) {
        let (Some(cat), Some(path)) = (self.category, self.file.clone()) else {
            self.outline_task = None;
            return;
        };
        if self.outline.as_ref().is_some_and(|o| o.path == path) {
            return;
        }
        let task = self.store.update(cx, |s, cx| s.outline(cat, path.clone(), cx));
        self.outline_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.category != Some(cat) || this.file.as_deref() != Some(path.as_str()) {
                    return;
                }
                this.outline = Some(FileOutline { path, symbols: res.unwrap_or_default() });
                this.rebuild(cx);
            });
        }));
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter.read(cx).selected_value().unwrap_or_default();
        let order = self.order.read(cx).selected_value().unwrap_or_default();
        let previous = self.selected.and_then(|ix| self.visible.get(ix)).and_then(|&ix| self.hits().get(ix)).map(|h| (h.path.clone(), h.line, h.name.clone()));
        let was_scoped = self.scoped.is_some();
        self.scoped = match (&self.file, &self.outline) {
            (Some(file), Some(outline)) if outline.path == *file && !outline.symbols.is_empty() => Some(outline_matches(&outline.symbols, &self.shown_query)),
            _ => None,
        };
        if self.scoped.is_some() || was_scoped || self.matches.len() != self.hits().len() {
            self.matches = vec![OnceCell::new(); self.hits().len()];
        }
        let hits = self.hits();
        let mut visible = visible_hits(hits, &filter, &order);
        if let Some(file) = &self.file {
            visible.retain(|&ix| hits[ix].path == *file);
        }
        let previous = previous.and_then(|(path, line, name)| hits.iter().position(|h| h.path == path && h.line == line && h.name == name));
        self.selected = preserve_selection(previous, &visible);
        self.visible = visible;
        if self.selected.is_none() {
            self.details_open = false;
        }
        if let Some(ix) = self.selected {
            self.list.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn navigate(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(current) = self.selected else { return };
        let next = current.saturating_add_signed(delta).min(self.visible.len() - 1);
        self.selected = Some(next);
        self.list.scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Re-run the search (and reload the kept file's outline).
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.outline = None;
        self.load_outline(cx);
        self.schedule_search(Duration::ZERO, cx);
    }

    fn schedule_search(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let query = self.input.read(cx).text().trim().to_string();
        let Some(cat) = self.category else { return };
        if !delay.is_zero() && self.scheduled_query.as_deref() == Some(query.as_str()) {
            return;
        }
        self.scheduled_query = Some(query.clone());
        self.open_on_result = false;
        if query.is_empty() {
            // Nothing to ask the index for: show the hint (or the kept file's outline).
            self.search_task = None;
            self.results.clear();
            self.matches.clear();
            self.shown_query.clear();
            self.selected = None;
            self.loading = false;
            self.error = None;
            self.rebuild(cx);
            return;
        }
        self.loading = true;
        self.error = None;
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
                if this.category != Some(cat) || this.scheduled_query.as_deref() != Some(query.as_str()) {
                    return;
                }
                this.loading = false;
                match res {
                    Ok(hits) => this.results = hits,
                    Err(e) => {
                        this.results.clear();
                        this.error = Some(e);
                    }
                }
                this.matches.clear();
                this.selected = None;
                this.shown_query = query;
                this.rebuild(cx);
                if std::mem::take(&mut this.open_on_result) && this.selected.is_some() {
                    this.details_open = true;
                    this.filters_open = false;
                }
            });
        }));
    }
}

fn preserve_selection(previous: Option<usize>, visible: &[usize]) -> Option<usize> {
    previous.and_then(|id| visible.iter().position(|i| *i == id)).or_else(|| (!visible.is_empty()).then_some(0))
}

impl SymbolSearchWidget {
    /// The search in the density of this frame (`self.compact`): in a low pane the definition takes the place of the list.
    fn page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let details = self.selected.is_some() && self.details_open;
        let has_list = !self.compact || !details;
        column()
            .size_full()
            .id("symbols-inspector")
            .capture_key_down(cx.listener(Self::keys))
            .child(self.toolbar(window, cx).debug_selector(|| "sym-toolbar".into()))
            .when(has_list, |d| d.child(self.results_body(cx)))
            .when(details, |d| d.children(self.render_selection(cx)))
    }
}

impl Render for SymbolSearchWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        frame(&self.panel, cx, |this, compact, window, cx| {
            // A definition that is open in a pane that gets low would hide the list.
            if std::mem::replace(&mut this.compact, compact) != compact {
                this.details_open = false;
            }
            this.page(window, cx)
        })
    }
}

impl Focusable for SymbolSearchWidget {
    fn focus_handle(&self, cx: &App) -> FocusHandle { self.input.focus_handle(cx) }
}

impl Widget for SymbolSearchWidget {
    fn kind(&self) -> SharedString { crate::SYMBOLS_KIND.into() }

    fn title(&self, cx: &App) -> SharedString {
        self.pinned
            .and_then(|id| self.store.read(cx).category(id))
            .map(|cat| format!("Symbols · {}", cat.name).into())
            .unwrap_or_else(|| "Symbols".into())
    }

    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::SYMBOL.into()) }

    /// `{"query": q}` plus the pinned category and non-default filter/order.
    fn save_state(&self, cx: &App) -> Value {
        let mut v = json!({ "query": self.input.read(cx).text() });
        for (key, select) in [("filter", &self.filter), ("order", &self.order)] {
            if select.read(cx).selected() != Some(0) {
                v[key] = json!(select.read(cx).selected_value().unwrap_or_default().to_string());
            }
        }
        if let Some(c) = self.pinned {
            v["category"] = json!(c.to_string());
        }
        v
    }

    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> { Some(self.input.focus_handle(cx)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(name: &str, kind: SymbolKind, path: &str, line: u32) -> SymbolHit {
        SymbolHit { name: name.into(), kind, path: path.into(), line, signature: String::new(), scope: None, score: 0 }
    }

    #[test]
    fn reordered_hits_keep_the_same_symbol_and_filtered_hits_fall_back() {
        assert_eq!(preserve_selection(Some(3), &[3, 1, 5]), Some(0));
        assert_eq!(preserve_selection(Some(3), &[1, 5, 3]), Some(2));
        assert_eq!(preserve_selection(Some(3), &[1, 5]), Some(0));
        assert_eq!(preserve_selection(Some(3), &[]), None);
    }

    #[test]
    fn paths_prioritize_the_filename_on_both_platforms() {
        assert_eq!(file_parts("lib.rs"), ("lib.rs", ""));
        assert_eq!(file_parts("crates/ñ/src/lib.rs"), ("lib.rs", "crates/ñ/src"));
        assert_eq!(file_parts(r"src\ui\view.rs"), ("view.rs", r"src\ui"));
    }

    #[test]
    fn filtering_and_sorting_keep_original_hit_indices() {
        let hits = [
            hit("status", SymbolKind::Method, "lib.rs", 71),
            hit("Agent", SymbolKind::Struct, "model.rs", 8),
            hit("connect", SymbolKind::Method, "lib.rs", 23),
            hit("active", SymbolKind::Field, "model.rs", 9),
        ];
        assert_eq!(visible_hits(&hits, "method", "rank"), vec![0, 2]);
        assert_eq!(visible_hits(&hits, "method", "name"), vec![2, 0]);
        assert_eq!(visible_hits(&hits, "other", "rank"), vec![3]);
        assert_eq!(visible_hits(&hits, "all", "path"), vec![2, 0, 1, 3]);
        assert_eq!(visible_hits(&hits, "all", "kind"), vec![3, 2, 0, 1]);
        assert!(visible_hits(&hits, "trait", "name").is_empty());
    }

    #[test]
    fn outlines_match_words_anywhere_or_the_name_fuzzily_in_file_order() {
        let mut parse = hit("parse_args", SymbolKind::Function, "src/cli.rs", 40);
        parse.signature = "fn parse_args(raw: &[String]) -> Args".into();
        let mut run = hit("run", SymbolKind::Method, "src/cli.rs", 12);
        run.scope = Some("Cli".into());
        let outline = [parse, run, hit("Args", SymbolKind::Struct, "src/cli.rs", 3)];
        let names = |q: &str| outline_matches(&outline, q).into_iter().map(|s| s.name).collect::<Vec<_>>();
        // An empty query lists the whole file by line.
        assert_eq!(names(""), ["Args", "run", "parse_args"]);
        // Words may come from the signature or the scope, in any order.
        assert_eq!(names("string ARGS"), ["parse_args"]);
        assert_eq!(names("cli run"), ["run"]);
        // Fuzzy on the name.
        assert_eq!(names("prsa"), ["parse_args"]);
        assert!(names("absent").is_empty());
    }
}
