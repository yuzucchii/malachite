//! `CommandPalette`: cmd-k fuzzy jump to any room / agent, plus create
//! commands. Shown as an overlay by [`crate::toggle_palette`] or docked as the
//! `palette` widget.

use crate::overlay::{close_palette, open_dialog};
use crate::palette_model::*;
use crate::{SelectNext, SelectPrev};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, ScrollHandle, SharedString, Subscription, Window, div, px,
};
use mlc_ui_kit::{Badge, HighlightedLabel, InputEvent, Kbd, ListRow, Modal, TextInput, icons};
use mlc_ui_state::AppStore;
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::Widget;

/// Key context of the palette (up/down/ctrl-n/ctrl-p move the selection).
pub const PALETTE_CONTEXT: &str = "MlcPalette";

pub struct CommandPalette {
    store: Entity<AppStore>,
    input: Entity<TextInput>,
    /// Index into the current ranked results.
    selected: usize,
    embedded: bool,
    scroll: ScrollHandle,
    /// Child index (in the scrolled list) of each result row, headers included.
    child_index: Vec<usize>,
    _subs: Vec<Subscription>,
}

impl Focusable for CommandPalette {
    fn focus_handle(&self, cx: &App) -> FocusHandle { self.input.focus_handle(cx) }
}

impl CommandPalette {
    /// `embedded`: docked widget (stays open after a jump) vs overlay (closes).
    pub fn new(embedded: bool, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let input = cx.new(|cx| TextInput::single_line(cx).placeholder("Jump to a channel, post or agent…").bordered(embedded));
        let subs = vec![
            cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev {
                InputEvent::Changed => {
                    this.selected = 0;
                    this.scroll.scroll_to_item(0);
                    cx.notify();
                }
                InputEvent::Submit(_) => this.confirm_selected(cx),
            }),
            cx.observe(&store, |_, _, cx| cx.notify()),
        ];
        Self { store, input, selected: 0, embedded, scroll: ScrollHandle::new(), child_index: Vec::new(), _subs: subs }
    }

    pub fn input(&self) -> &Entity<TextInput> { &self.input }
    pub fn query(&self, cx: &App) -> String { self.input.read(cx).text().to_string() }
    pub fn selected_index(&self) -> usize { self.selected }

    pub fn set_query(&mut self, query: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |i, cx| i.set_text(query, cx));
        self.selected = 0;
        cx.notify();
    }

    /// Current items and their ranking for the query.
    pub fn results(&self, cx: &App) -> (Vec<PaletteItem>, Vec<Ranked>) {
        let s = self.store.read(cx);
        let items = palette_items(s);
        let ranked = rank_items(self.input.read(cx).text(), &items, s.selected_room);
        (items, ranked)
    }

    pub fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.results(cx).1.len();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(n as isize) as usize;
        self.scroll.scroll_to_item(self.child_index.get(self.selected).copied().unwrap_or(self.selected));
        cx.notify();
    }

    /// Run the selected result (Enter).
    pub fn confirm_selected(&mut self, cx: &mut Context<Self>) {
        let (items, ranked) = self.results(cx);
        if let Some(r) = ranked.get(self.selected.min(ranked.len().saturating_sub(1))) {
            let action = items[r.index].action.clone();
            self.run(action, cx);
        }
    }

    fn run(&mut self, action: PaletteAction, cx: &mut Context<Self>) {
        match action {
            PaletteAction::OpenRoom(room) => {
                self.store.update(cx, |s, cx| s.select_room(Some(room), cx));
                if self.embedded {
                    self.input.update(cx, |i, cx| i.clear(cx));
                } else {
                    close_palette(cx);
                }
            }
            PaletteAction::Dialog(req) => open_dialog(req, cx),
        }
    }

    fn render_results(&mut self, max_h: Option<gpui::Pixels>, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme().clone();
        let (items, ranked) = self.results(cx);
        if ranked.is_empty() {
            return div()
                .p(px(16.))
                .text_color(t.colors.text_faint)
                .text_size(t.metrics.text_sm)
                .child("No matches")
                .into_any_element();
        }
        let selected = self.selected.min(ranked.len() - 1);
        let mut last_group = None;
        let mut children: Vec<AnyElement> = Vec::new();
        self.child_index.clear();
        for (ix, r) in ranked.into_iter().enumerate() {
            let item = &items[r.index];
            if last_group != Some(item.group) {
                last_group = Some(item.group);
                let title = match item.group {
                    PaletteGroup::Room => "Rooms",
                    PaletteGroup::Agent => "Agents",
                    PaletteGroup::Command => "Commands",
                };
                // Headers are only useful for the grouped (empty-query) order.
                if self.input.read(cx).is_empty() {
                    children.push(
                        div()
                            .px(px(10.))
                            .pt(px(8.))
                            .pb(px(2.))
                            .text_size(t.metrics.text_xs)
                            .text_color(t.colors.text_faint)
                            .child(SharedString::from(title.to_uppercase()))
                            .into_any_element(),
                    );
                }
            }
            let action = item.action.clone();
            let mut row = ListRow::custom(("palette-row", ix), HighlightedLabel::new(item.label.clone(), r.positions))
                .icon(item.icon)
                .selected(ix == selected)
                .attention(item.attention)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected = ix;
                    this.run(action.clone(), cx);
                }));
            if !item.detail.is_empty() {
                row = row.detail(item.detail.clone());
            }
            if item.unread > 0 {
                row = row.end(Badge::count(item.unread as usize));
            } else if item.attention {
                row = row.end(div().text_color(t.colors.warning).child(icons::WARNING));
            }
            self.child_index.push(children.len());
            children.push(row.into_any_element());
        }
        div()
            .id("palette-results")
            .track_scroll(&self.scroll)
            .flex()
            .flex_col()
            .gap(px(1.))
            .p(px(4.))
            .when_some(max_h, |d, h| d.max_h(h))
            .when(max_h.is_none(), |d| d.size_full())
            .overflow_y_scroll()
            .children(children)
            .into_any_element()
    }
}

impl Render for CommandPalette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let results = self.render_results(if self.embedded { None } else { Some(px(380.)) }, cx);
        let body = div()
            .key_context(PALETTE_CONTEXT)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .flex()
            .flex_col()
            .min_h_0();
        if self.embedded {
            body.size_full()
                .bg(t.colors.background)
                .text_color(t.colors.text)
                .child(div().p(px(8.)).child(self.input.clone()))
                .child(div().flex_1().min_h_0().child(results))
                .into_any_element()
        } else {
            Modal::new("nav-palette")
                .width(px(560.))
                .show_close_button(false)
                .on_close(|_, _, cx| close_palette(cx))
                .child(
                    body.gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .pb(px(6.))
                                .border_b_1()
                                .border_color(t.colors.border)
                                .child(div().text_color(t.colors.text_muted).child(icons::SEARCH))
                                .child(div().flex_1().min_w_0().child(self.input.clone()))
                                .child(Kbd::new("esc")),
                        )
                        .child(results)
                        .child(
                            div()
                                .flex()
                                .gap(px(10.))
                                .pt(px(4.))
                                .text_size(t.metrics.text_xs)
                                .text_color(t.colors.text_faint)
                                .child(div().flex().gap(px(4.)).items_center().child(Kbd::new("↑↓")).child("navigate"))
                                .child(div().flex().gap(px(4.)).items_center().child(Kbd::new("↩")).child("open")),
                        ),
                )
                .into_any_element()
        }
    }
}

impl Widget for CommandPalette {
    fn kind(&self) -> SharedString { "palette".into() }
    fn title(&self, _cx: &App) -> SharedString { "Jump to".into() }
    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::SEARCH.into()) }
    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> { Some(self.input.focus_handle(cx)) }
}
