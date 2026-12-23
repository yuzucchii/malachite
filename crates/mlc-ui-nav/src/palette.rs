//! Search rooms, agents and workspace commands from a single ⌘K overlay
//! (Ctrl+K off macOS), or from the docked `"palette"` widget.

#[path = "list_nav.rs"]
pub(crate) mod list_nav;

use self::list_nav::{filter_button, glyph, open_room, search};
use crate::overlay::{close_palette, open_dialog};
use crate::palette_model::*;
use crate::{SelectNext, SelectPrev};
use crate::keys;
use crate::time::format_relative;
use gpui::prelude::*;
use gpui::{
    Action, AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, Global, ScrollStrategy, SharedString,
    Subscription, UniformListScrollHandle, Window, div, px, uniform_list,
};
use mlc_ui_kit::{Badge, HighlightedLabel, InputEvent, Kbd, ListRow, Modal, TextInput, Tooltip, UniformListScrollExt, icons, panel};
use mlc_ui_state::AppStore;
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::{Widget, WidgetRegistry};
use std::cell::OnceCell;

pub const PALETTE_CONTEXT: &str = "MlcPalette";

/// Panel kinds the app opens without a `WidgetRegistry` factory (e.g.
/// `"terminal"`). The palette offers a panel command only when its kind is
/// registered or listed here; the app handles the resulting
/// [`crate::OpenPanel`].
#[derive(Clone, Debug, Default)]
pub struct ExternalPanels(pub Vec<SharedString>);

impl Global for ExternalPanels {}

/// Actions the app binds to open panel kinds, e.g.
/// `PanelShortcuts(vec![("terminal".into(), Box::new(ToggleTerminal))])`.
/// A panel command shows its action's live key binding as a shortcut chip
/// (in the platform notation of [`mlc_ui_theme::keys::label`]); kinds
/// without a bound action show none, so the palette never advertises a dead
/// shortcut.
#[derive(Default)]
pub struct PanelShortcuts(pub Vec<(SharedString, Box<dyn Action>)>);

impl Global for PanelShortcuts {}

impl PanelShortcuts {
    /// The label of the binding that opens `kind` (the last one added wins,
    /// as in gpui's own display), if its action is bound.
    pub fn label(&self, kind: &str, cx: &App) -> Option<String> {
        let (_, action) = self.0.iter().find(|(k, _)| k.as_ref() == kind)?;
        let os = cx.platform_info().os;
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let binding = keymap.bindings_for_action(action.as_ref()).last()?;
        let spec = binding.keystrokes().iter().map(|k| k.unparse(os)).collect::<Vec<_>>().join(" ");
        (!spec.is_empty()).then(|| keys::label(&spec))
    }
}

/// The catalog with the app's panel shortcuts filled in (see [`PanelShortcuts`]).
fn catalog(state: &mlc_ui_state::StoreState, cx: &App) -> Vec<PaletteItem> {
    let mut items = palette_items(state);
    if let Some(shortcuts) = cx.try_global::<PanelShortcuts>() {
        for item in &mut items {
            if let PaletteAction::Panel(kind) = item.action
                && let Some(label) = shortcuts.label(kind, cx)
            {
                item.detail = label;
            }
        }
    }
    items
}

/// Whether the palette should offer `item` (panel commands need a handler).
fn available(item: &PaletteItem, cx: &App) -> bool {
    match item.action {
        PaletteAction::Panel(kind) => {
            cx.try_global::<WidgetRegistry>().is_some_and(|r| r.contains(kind))
                || cx.try_global::<ExternalPanels>().is_some_and(|e| e.0.iter().any(|k| k.as_ref() == kind))
        }
        _ => true,
    }
}

const RESULT_GAP: f32 = 2.;

const SCOPES: [(&str, &str); 6] = [
    ("", "All"),
    ("#", "Rooms"),
    ("/", "Threads"),
    ("@", "Agents"),
    (">", "Commands"),
    ("!", "Needs you"),
];

fn split_scope(query: &str) -> (&str, &str) {
    let q = query.trim();
    for (prefix, _) in &SCOPES[1..] {
        if let Some(rest) = q.strip_prefix(*prefix) {
            return (prefix, rest.trim_start());
        }
    }
    ("", q)
}

fn in_scope(prefix: &str, item: &PaletteItem) -> bool {
    match prefix {
        "#" => item.group == PaletteGroup::Room,
        "/" => item.group == PaletteGroup::Thread,
        "@" => item.group == PaletteGroup::Agent,
        ">" => item.group == PaletteGroup::Command,
        "!" => item.attention,
        _ => true,
    }
}

pub struct CommandPalette {
    store: Entity<AppStore>,
    input: Entity<TextInput>,
    selected: usize,
    /// Docked widget (stays open after a jump) vs overlay (closes).
    embedded: bool,
    scroll: UniformListScrollHandle,
    // Keep the catalog through query edits, and both caches through cursor movement.
    catalog: OnceCell<Vec<PaletteItem>>,
    ranking: OnceCell<(Vec<Ranked>, Vec<PaletteLine>)>,
    _subs: Vec<Subscription>,
}

impl Focusable for CommandPalette {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl CommandPalette {
    /// `embedded`: docked widget (stays open after a jump) vs overlay (closes).
    pub fn new(embedded: bool, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let input = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Search workspace")
                .placeholder("Search projects, threads, agents and commands…")
                .bordered(false)
        });
        let subs = vec![
            cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev {
                InputEvent::Changed => {
                    this.invalidate_query();
                    cx.notify();
                }
                InputEvent::Submit(_) => this.confirm_selected(cx),
            }),
            // The catalog reads navigation metadata only: skip message deltas.
            crate::observe_meta_with(&store, cx, |this, cx| {
                this.catalog.take();
                this.ranking.take();
                cx.notify();
            }),
        ];
        Self {
            store,
            input,
            selected: 0,
            embedded,
            scroll: UniformListScrollHandle::new(),
            catalog: OnceCell::new(),
            ranking: OnceCell::new(),
            _subs: subs,
        }
    }

    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }
    pub fn query(&self, cx: &App) -> String {
        self.input.read(cx).text().to_string()
    }
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn set_query(&mut self, query: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |i, cx| i.set_text(query, cx));
        self.invalidate_query();
        cx.notify();
    }

    fn invalidate_query(&mut self) {
        self.ranking.take();
        self.selected = 0;
        self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
    }

    fn matches(&self, cx: &App) -> (&[PaletteItem], &[Ranked]) {
        let (items, ranked, _) = self.found(cx);
        (items, ranked)
    }

    /// The catalog, the results in the order they are listed, and the lines of that list.
    fn found(&self, cx: &App) -> (&[PaletteItem], &[Ranked], &[PaletteLine]) {
        let s = self.store.read(cx);
        let items = self.catalog.get_or_init(|| catalog(s, cx));
        let ranked = self.ranking.get_or_init(|| {
            let (scope, query) = split_scope(self.input.read(cx).text());
            let ranked = rank_matching(query, items, s.selected_room, |item| in_scope(scope, item) && available(item, cx));
            sections(scope, query, items, ranked)
        });
        (items, &ranked.0, &ranked.1)
    }

    /// Snapshot for callers that need owned data. Navigation borrows the cache.
    pub fn results(&self, cx: &App) -> (Vec<PaletteItem>, Vec<Ranked>) {
        let (items, ranked) = self.matches(cx);
        (items.to_vec(), ranked.to_vec())
    }

    pub fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.matches(cx).1.len();
        if len > 0 {
            let selected = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
            self.select(selected, cx);
        }
    }

    fn select(&mut self, selected: usize, cx: &mut Context<Self>) {
        self.selected = selected;
        // The first result brings the header above it.
        let line = if selected == 0 { 0 } else { self.found(cx).2.iter().position(|l| *l == PaletteLine::Result(selected)).unwrap_or(selected) };
        self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Every line is as tall as the next, headers too: page navigation uses the stride of the virtual list.
    fn result_height(&self, cx: &App) -> gpui::Pixels {
        cx.theme().metrics.text_base + px(28.)
    }

    fn keyboard(&mut self, ev: &gpui::KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        let m = ev.keystroke.modifiers;
        if m.shift || m.alt {
            return;
        }
        let command = keys::secondary(&m);
        if command && key == "f" {
            self.input.focus_handle(cx).focus(w, cx);
            self.input.update(cx, |i, cx| i.select_all_text(cx));
        } else if self.input.read(cx).is_focused(w) {
            let last = self.matches(cx).1.len().saturating_sub(1);
            let height = self.result_height(cx);
            let step = (self.scroll.0.borrow().base_handle.bounds().size.height / height).max(1.) as usize;
            match (command, key) {
                (false, "up") => self.move_selection(-1, cx),
                (false, "down") => self.move_selection(1, cx),
                (false, "pageup") => self.select(self.selected.saturating_sub(step), cx),
                (false, "pagedown") => self.select((self.selected + step).min(last), cx),
                (true, "home") => self.select(0, cx),
                (true, "end") => self.select(last, cx),
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn choose_scope(&mut self, prefix: &str, w: &mut Window, cx: &mut Context<Self>) {
        let (_, rest) = split_scope(self.input.read(cx).text());
        let query = format!("{prefix}{rest}");
        self.set_query(&query, cx);
        self.input.focus_handle(cx).focus(w, cx);
    }

    pub fn confirm_selected(&mut self, cx: &mut Context<Self>) {
        let (items, ranked) = self.matches(cx);
        if let Some(r) = ranked.get(self.selected) {
            self.run(items[r.index].action.clone(), cx);
        }
    }

    fn run(&mut self, action: PaletteAction, cx: &mut Context<Self>) {
        match action {
            PaletteAction::OpenRoom(room) => {
                open_room(&self.store, room, cx);
                if self.embedded {
                    self.input.update(cx, |i, cx| i.clear(cx));
                    self.invalidate_query();
                    cx.notify();
                } else {
                    close_palette(cx);
                }
            }
            PaletteAction::Dialog(req) => open_dialog(req, cx),
            PaletteAction::Panel(kind) => crate::overlay::open_panel(kind, cx),
        }
    }

    fn render_results(&self, len: usize, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        if len == 0 {
            return div()
                .flex_1()
                .justify_center()
                .p(px(16.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.))
                .child("No matches")
                .child(
                    div()
                        .text_color(t.colors.text_muted)
                        .text_size(t.metrics.text_sm)
                        .child("Try a shorter search or switch to All."),
                )
                .into_any_element();
        }
        let lines = self.found(cx).2.len();
        uniform_list(
            "palette-results",
            lines,
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                range.map(|line| this.line(line, cx)).collect::<Vec<_>>()
            }),
        )
        .guard_scroll(&self.scroll)
        .with_decoration(crate::ProjectScrollbar::new(cx.entity_id(), &self.scroll))
        .flex_1()
        .min_h_0()
        .w_full()
        .py(px(6.))
        .into_any_element()
    }

    fn line(&self, line: usize, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        match self.found(cx).2.get(line) {
            Some(PaletteLine::Result(ix)) => self.result_row(*ix, cx),
            Some(PaletteLine::Header(name, count)) => div()
                .flex_none()
                .w_full()
                .h(self.result_height(cx))
                .px(px(panel::INSET))
                .pb(px(6.))
                .flex()
                .items_end()
                .gap(px(8.))
                .text_size(t.metrics.text_xs)
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.colors.text_faint)
                .child(div().min_w_0().truncate().child(name.clone()))
                .child(div().flex_none().font_weight(FontWeight::NORMAL).opacity(0.75).child(count.to_string()))
                .into_any_element(),
            None => div().into_any_element(),
        }
    }

    fn result_row(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let (items, ranked) = self.matches(cx);
        let Some(r) = ranked.get(ix) else {
            return div().into_any_element();
        };
        let item = &items[r.index];
        let action = item.action.clone();
        let selected = ix == self.selected;
        let (name, highlights) = result_label(item, r);
        let command = item.group == PaletteGroup::Command;
        let shortcut = command && keys::is_shortcut(&item.detail);
        let place = matches!(item.group, PaletteGroup::Room | PaletteGroup::Thread);
        // Under its project's header a thread only has to say its forum.
        let detail = if split_scope(self.input.read(cx).text()).0 == "/" {
            item.detail.rsplit(" › ").next().unwrap_or_default().to_owned()
        } else {
            item.detail.clone()
        };
        let label = div()
            .id(("palette-name", ix))
            .tooltip(Tooltip::with_meta(name.to_owned(), item.detail.clone()))
            .min_w_0()
            .flex_1()
            .truncate()
            .font_weight(FontWeight::MEDIUM)
            .child(HighlightedLabel::new(name.to_owned(), highlights).color(t.colors.text));
        let end = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .when(shortcut, |d| d.child(Kbd::new(item.detail.clone())))
            .when(!shortcut && !detail.is_empty(), |d| {
                d.child(
                    div()
                        .max_w(px(220.))
                        .truncate()
                        .text_size(t.metrics.text_sm)
                        .font_weight(FontWeight::NORMAL)
                        .text_color(t.colors.text_faint)
                        .child(detail),
                )
            })
            .when(item.attention, |d| {
                d.child(div().text_color(t.colors.warning).child(glyph(icons::WARNING, 16.)))
            })
            .when(item.unread > 0, |d| d.child(Badge::count(item.unread as usize)))
            .when(place, |d| {
                d.child(
                    div()
                        .w(px(34.))
                        .flex_none()
                        .text_right()
                        .text_size(t.metrics.text_xs)
                        .font_weight(FontWeight::NORMAL)
                        .text_color(t.colors.text_faint)
                        .child(format_relative(mlc_protocol::now_ms(), item.recency)),
                )
            });
        div()
            .debug_selector(|| format!("palette-row-{ix}"))
            .flex_none()
            .w_full()
            .px(px(panel::INSET - 8.))
            .py(px(RESULT_GAP / 2.))
            .child(
                ListRow::custom(("palette-row", ix), label)
                    .height(self.result_height(cx) - px(RESULT_GAP))
                    .start(glyph(item.icon, 17.).text_color(
                        // A color the person gave a channel's icon wins over the selection tint.
                        t.channel_color(item.icon_color.as_deref())
                            .unwrap_or(if selected { t.colors.text } else { t.colors.text_faint }),
                    ))
                    .selected(selected)
                    .end(end)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = ix;
                        this.run(action.clone(), cx);
                    })),
            )
            .into_any_element()
    }
}

// Keep the leading # searchable but draw it only once, in the icon column (whatever icon the
// channel was given: its name is `#name` in the list, and the icon stands for the `#`).
fn result_label<'a>(item: &'a PaletteItem, rank: &Ranked) -> (&'a str, Vec<usize>) {
    let channel = item.group == PaletteGroup::Room;
    if channel
        && let Some(label) = item.label.strip_prefix('#')
    {
        (label, rank.positions.iter().filter_map(|p| p.checked_sub(1)).collect())
    } else {
        (&item.label, rank.positions.clone())
    }
}

impl Render for CommandPalette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let len = self.matches(cx).1.len();
        self.selected = self.selected.min(len.saturating_sub(1));
        let (scope, _) = split_scope(self.input.read(cx).text());
        let filters = SCOPES.into_iter().map(|(prefix, name)| {
            let tip = if prefix.is_empty() { "Search everything".to_owned() } else { format!("{name} only · type {prefix}") };
            filter_button(name, name, scope == prefix, tip, cx).on_click(cx.listener(
                move |this, _, w, cx| {
                    this.choose_scope(prefix, w, cx);
                },
            ))
        });
        let body = panel::body(cx)
            .px(px(0.))
            .pt(px(if self.embedded { 4. } else { 14. }))
            .pb(px(0.))
            .gap(px(0.))
            .key_context(PALETTE_CONTEXT)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .capture_key_down(cx.listener(Self::keyboard))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(panel::INSET))
                    .child(div().flex_1().min_w_0().child(search(&self.input, window, cx)))
                    .when(!self.embedded, |d| d.child(Kbd::new(keys::label("escape")))),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .gap(px(4.))
                    .px(px(panel::INSET))
                    .py(px(10.))
                    .border_b_1()
                    .border_color(t.colors.border)
                    .children(filters),
            )
            .child(self.render_results(len, cx))
            .when(len > 0, |d| {
                d.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .h(px(38.))
                        .px(px(panel::INSET))
                        .border_t_1()
                        .border_color(t.colors.border)
                        .text_size(t.metrics.text_xs)
                        .text_color(t.colors.text_faint)
                        .child(div().flex_none().child(if len == 1 { "1 result".to_owned() } else { format!("{len} results") }))
                        .child(div().flex_1())
                        .child(glyph(icons::UP, 14.))
                        .child(glyph(icons::DOWN, 14.))
                        .child("Move")
                        .child(div().w(px(8.)))
                        .when(self.input.read(cx).is_focused(window), |d| {
                            d.child(Kbd::new(keys::label("enter"))).child("Open")
                        })
                        .when(!self.input.read(cx).is_focused(window), |d| {
                            d.child(Kbd::new(keys::label("secondary-f"))).child("Search")
                        }),
                )
            });
        if self.embedded {
            return body.size_full().into_any_element();
        }
        Modal::new("nav-palette")
            .show_close_button(false)
            .on_close(|_, _, cx| close_palette(cx))
            .child(body)
            .into_any_element()
    }
}

impl Widget for CommandPalette {
    fn kind(&self) -> SharedString {
        "palette".into()
    }
    fn title(&self, _cx: &App) -> SharedString {
        "Jump to".into()
    }
    fn icon(&self, _cx: &App) -> Option<SharedString> {
        Some(icons::SEARCH.into())
    }
    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        Some(self.input.focus_handle(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_rows_draw_one_hash_and_preserve_match_offsets() {
        let f = crate::tree::tests::fixture();
        let items = palette_items(&f.state);
        let item = items.iter().find(|i| i.label == "#general").unwrap();
        let rank = Ranked {
            index: 0,
            score: 1,
            positions: vec![0, 1, 3],
        };
        assert_eq!(result_label(item, &rank), ("general", vec![0, 2]));
    }

    /// A chosen icon replaces the `#` in the icon column, and the name still isn't drawn with one;
    /// forum posts and agents are never stripped.
    #[test]
    fn a_chosen_channel_icon_reaches_the_palette_row() {
        let mut f = crate::tree::tests::fixture();
        let mut general = f.state.channel(f.general).unwrap().clone();
        general.icon = Some("bug".into());
        general.icon_color = Some("red".into());
        f.state.upsert_channel(general);
        let items = palette_items(&f.state);
        let find = |label: &str| items.iter().find(|i| i.label == label).unwrap();
        let (chosen, plain) = (find("#general"), find("#random"));
        assert_eq!((chosen.icon, chosen.icon_color.as_deref()), (icons::channel_icon(Some("bug")), Some("red")));
        assert_ne!(chosen.icon, icons::HASH);
        assert_eq!((plain.icon, plain.icon_color.as_deref()), (icons::HASH, None));
        let rank = Ranked { index: 0, score: 1, positions: vec![0, 1, 3] };
        assert_eq!(result_label(chosen, &rank), ("general", vec![0, 2]), "the `#` is still not drawn twice");
        let agent = find("Atlas");
        assert_eq!(result_label(agent, &rank).0, "Atlas");
        let post = find("task 7");
        assert_eq!(result_label(post, &rank).0, "task 7");
    }

    #[test]
    fn prefixes_restrict_the_catalog_without_losing_project_search() {
        let f = crate::tree::tests::fixture();
        let items = palette_items(&f.state);
        let (scope, query) = split_scope("  @ alpha Atlas ");
        assert_eq!(query, "alpha Atlas");
        let agents: Vec<_> = items.iter().filter(|i| in_scope(scope, i)).collect();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].label, "Atlas");
        assert!(match_item(query, agents[0]).is_some());
        assert_eq!(split_scope("#general"), ("#", "general"));
        assert_eq!(split_scope(">"), (">", ""));
        assert_eq!(split_scope("task 5"), ("", "task 5"));
        assert!(items.iter().all(|i| !in_scope("!", i)));
        for (scope, _) in SCOPES {
            for query in ["", "a", "new", "terminal"] {
                let mut expected = rank_items(query, &items, None);
                expected.retain(|r| in_scope(scope, &items[r.index]));
                assert_eq!(rank_matching(query, &items, None, |item| in_scope(scope, item)), expected);
            }
        }
    }
}
