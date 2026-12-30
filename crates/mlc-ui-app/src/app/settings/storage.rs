//! Settings → Storage (`mlc_protocol::storage`): what Malachite uses on this disk, what can go, and how to make it go. Made
//! after System Settings → General → Storage.
//!
//! * The page is one entity ([`StoragePage`]). It asks when it opens; mlcd answers with what it knows, looks at what
//!   changed, and says how far it is through `StorageChanged` (the store keeps the last word).
//! * The overview: the disk as one bar, recommendations, one row per type (or per project), how much the builds of agents
//!   may take (`mlc_ui_nav::BuildSpace`, with an mlcd that has a build store) and the setting for cleaning by itself. A list ([`lists`]) takes the place of the overview: who holds a type, or what a cleaning would remove.
//!   Back and Escape return to the row it was opened from.
//! * The bar shows the whole disk to scale. Only what would be thinner than 3 px is drawn wider (`mlc_ui_kit::SegmentBar`).
//! * Sizes are mlcd's, written in this Mac's region (`mlc_ui_kit::region`).
//! * An mlcd without `storage.v1` is not asked; the page says so.

mod lists;

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Role, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px,
};
use mlc_protocol::{AdviceAction, AutoClean, CategoryId, CleanWhat, StorageAdvice, StorageKind, StorageStatus, now_ms};
use mlc_ui_kit::layout::responsive;
use mlc_ui_kit::region::{count, size};
use mlc_ui_kit::{Button, ButtonSize, IconButton, Part, ScrollExt as _, SegmentBar, Spinner, Stop, select, Switch, TabItem, Tabs, TabsVariant, Tooltip, icons as ic};
use mlc_ui_nav::{BuildSpace, format_relative_long};
use mlc_ui_state::AppStore;
use mlc_ui_theme::{ActiveTheme as _, Theme};

use super::pragma_settings::sentence;
use super::{MalachiteRoot, PAGE_INSET, PAGE_VERTICAL, ROW_INSET, SECTION_GAP, Settings, cell, glyph, line, notice, page_heading, stack, table};
use lists::{Cleaning, Shares, Whose};

/// As wide as the other pages at the dialog's largest (`DIALOG_MAX_WIDTH` without its sidebar and insets).
const MAX_WIDTH: f32 = 856.;
const BAR_HEIGHT: f32 = 40.;
/// Recommendations before "Show all".
const ADVICE: usize = 3;
/// Projects with a color of their own on the bar.
const COLORED: usize = 7;
/// Project rows before "Show all".
const PROJECTS: usize = 10;
/// What the two steppers offer; a number set in the terminal stays until it is changed here.
const DAYS: [u32; 9] = [1, 2, 3, 5, 7, 14, 30, 90, 365];
const FREE_GB: [u32; 9] = [5, 10, 20, 30, 50, 75, 100, 200, 500];

/// What a row says at its end.
#[derive(Clone, Copy)]
enum Amount {
    Bytes(u64),
    /// Somebody counts right now, for the first time.
    Counting,
    /// There is no result, and nobody counts: the first look failed.
    Unknown,
}

/// What takes the place of the overview.
enum Open {
    Shares(Shares),
    Cleaning(Cleaning),
}

pub(super) struct StoragePage {
    store: Entity<AppStore>,
    by_project: bool,
    all_advice: bool,
    all_projects: bool,
    /// Made when the page opens, gone with it: it asks mlcd by itself.
    builds: Option<Entity<BuildSpace>>,
    open: Option<Open>,
    /// Counts what was opened: an answer for a list that is closed is dropped.
    opened: u64,
    /// Why something did not happen, in one line.
    note: Option<SharedString>,
    scroll: ScrollHandle,
    list_scroll: ScrollHandle,
    /// The page itself, for when a control that had the keyboard is gone.
    home: FocusHandle,
    back: FocusHandle,
    /// The (i) buttons, and the one the open list came from.
    infos: HashMap<SharedString, FocusHandle>,
    from: Option<SharedString>,
    /// What of the store is on screen: its numbers and its connection.
    seen: (u64, u64),
    _watch: Subscription,
}

impl MalachiteRoot {
    /// The Storage page was opened, switched to, or refreshed (`refresh`: look again also when the last look was a
    /// moment ago).
    pub(super) fn storage_opened(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_mut() else { return };
        let page = d.storage.get_or_insert_with(|| {
            let store = self.store.clone();
            cx.new(|cx| StoragePage::new(store, cx))
        });
        page.update(cx, |p, cx| p.look(refresh, cx));
    }
}

pub(super) fn view(d: &Settings) -> AnyElement {
    div().debug_selector(|| "settings-page:storage".into()).flex_1().min_h_0().children(d.storage.clone()).into_any_element()
}

impl StoragePage {
    fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        let seen = |s: &AppStore| (s.storage.revision, s.meta_revision);
        let watch = cx.observe(&store, move |p: &mut Self, store, cx| {
            let now = seen(store.read(cx));
            if std::mem::replace(&mut p.seen, now) != now {
                p.keep_builds(cx);
                cx.notify();
            }
        });
        let now = seen(store.read(cx));
        Self {
            store,
            by_project: false,
            all_advice: false,
            all_projects: false,
            builds: None,
            open: None,
            opened: 0,
            note: None,
            scroll: ScrollHandle::new(),
            list_scroll: ScrollHandle::new(),
            home: cx.focus_handle(),
            back: cx.focus_handle().tab_stop(true),
            infos: HashMap::new(),
            from: None,
            seen: now,
            _watch: watch,
        }
    }

    fn look(&mut self, refresh: bool, cx: &mut Context<Self>) {
        self.note = None;
        self.builds = None;
        self.keep_builds(cx);
        let asked = self.store.update(cx, |s, cx| s.refresh_storage(refresh, cx));
        self.tell(asked, cx);
    }

    /// The row about builds is there while the mlcd that is connected has a build store.
    fn keep_builds(&mut self, cx: &mut Context<Self>) {
        let there = BuildSpace::available(self.store.read(cx));
        if there != self.builds.is_some() {
            self.builds = there.then(|| cx.new(|cx| BuildSpace::new(self.store.clone(), &self.scroll, cx)));
        }
    }

    /// Say it when `done` fails.
    fn tell(&mut self, done: Task<Result<(), String>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            if let Err(e) = done.await {
                let _ = this.update(cx, |p, cx| {
                    p.note = Some(sentence(&e).into());
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    // ── lists ──

    fn show(&mut self, open: Open, from: Option<SharedString>, w: &mut Window, cx: &mut Context<Self>) {
        self.opened += 1;
        self.open = Some(open);
        self.from = from;
        self.note = None;
        self.list_scroll = ScrollHandle::new();
        w.focus(&self.back, cx);
        cx.notify();
    }

    /// Return to the overview. Says whether a list was open.
    pub(super) fn back(&mut self, w: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.open.take().is_none() {
            return false;
        }
        self.opened += 1;
        let to = self.from.take().and_then(|key| self.infos.get(&key)).unwrap_or(&self.home);
        w.focus(to, cx);
        cx.notify();
        true
    }

    fn act(&mut self, a: &StorageAdvice, w: &mut Window, cx: &mut Context<Self>) {
        match &a.action {
            AdviceAction::Clean { what } => self.show_cleaning(*what, a, w, cx),
            AdviceAction::CleanByItself => {
                // The recommendation goes with its button.
                w.focus(&self.home, cx);
                let auto = self.auto(cx);
                self.set_auto(AutoClean { on: true, ..auto }, cx);
            }
            AdviceAction::Look { path, .. } => cx.open_with_system(&crate::app::terminal::local_path(path)),
        }
    }

    // ── cleaning by itself ──

    fn auto(&self, cx: &App) -> AutoClean { self.store.read(cx).storage.status.as_ref().map(|s| s.auto).unwrap_or_default() }

    fn set_auto(&mut self, auto: AutoClean, cx: &mut Context<Self>) {
        self.note = None;
        let done = self.store.update(cx, |s, cx| s.set_auto_clean(auto, cx));
        self.tell(done, cx);
    }

    // ── drawing ──

    fn page(&mut self, area: f32, w: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let inset = if area < 780. { 18. } else { PAGE_INSET };
        let width = (area - 2. * inset).clamp(1., MAX_WIDTH);
        if self.open.is_some() {
            return self.list_view(width, inset, cx);
        }
        let s = self.store.read(cx);
        let page = match (&s.storage.status, s.can_storage()) {
            (_, false) => {
                let text = if s.connection.is_connected() { "This mlcd does not count disk space yet. Restart it to run the current version." } else { "Not connected to mlcd." };
                vec![table(&cx.theme().colors).child(notice(ic::DISK, text, cx)).into_any_element()]
            }
            (None, true) => vec![table(&cx.theme().colors).child(line().min_h(px(64.)).px(px(ROW_INSET)).child(calculating("storage-first"))).into_any_element()],
            (Some(st), true) => {
                let st = st.clone();
                self.overview(&st, width, w, cx)
            }
        };
        let body = stack()
            .flex_none()
            .w_full()
            .max_w(px(MAX_WIDTH))
            .gap(px(SECTION_GAP))
            .child(page_heading("Storage", "What Malachite uses on this computer, and what can go.", cx))
            .children(self.note.clone().map(|n| self.note_line(n, cx)))
            .children(page);
        self.scroller("storage-body", &self.scroll, inset, cx).track_focus(&self.home).child(body).into_any_element()
    }

    fn scroller(&self, id: &'static str, handle: &ScrollHandle, inset: f32, cx: &App) -> mlc_ui_kit::ScrollArea {
        stack().size_full().items_center().scroll_y(id).scrollbar(cx.theme().colors.scrollbar).track_scroll(handle).px(px(inset)).py(px(PAGE_VERTICAL))
    }

    fn note_line(&self, text: SharedString, cx: &App) -> Div {
        let t = cx.theme();
        line()
            .debug_selector(|| "storage:note".into())
            .flex_none()
            .gap(px(8.))
            .text_size(t.metrics.text_sm)
            .text_color(t.colors.warning)
            .child(glyph(ic::WARNING))
            .child(div().min_w_0().child(select::words("storage-note", text)))
    }

    fn overview(&mut self, st: &StorageStatus, width: f32, w: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let first = st.kinds.iter().any(|k| k.counting);
        let mut out = vec![self.disk_card(st, width, w, cx)];
        out.extend(self.advice_card(st, cx));
        out.push(self.rows_card(st, first, cx));
        out.extend(self.builds.clone().map(|b| table(&cx.theme().colors).debug_selector(|| "storage:builds".into()).px(px(ROW_INSET)).py(px(14.)).child(b).into_any_element()));
        out.push(self.auto_card(st.auto, cx));
        out.push(caption(st, first, cx).into_any_element());
        out
    }

    /// The parts of the bar: Malachite by type or by project, and everything else on the disk.
    fn parts(&self, st: &StorageStatus, cx: &App) -> Vec<Part> {
        let t = cx.theme();
        let part = |label: SharedString, value: u64, color: Hsla| Part { label, value, color, text: size(value).into() };
        let mut out: Vec<Part> = if self.by_project {
            let color = colors(t);
            let mut own: Vec<Part> = st.projects.iter().take(COLORED).enumerate().map(|(i, p)| part(p.name.clone().into(), p.bytes, color[i])).collect();
            let more = &st.projects[own.len()..];
            own.push(part(plural(more.len(), "more project").into(), more.iter().map(|p| p.bytes).sum(), rest_color(t)));
            own
        } else {
            st.kinds.iter().map(|k| part(k.kind.label().into(), k.bytes, kind_color(k.kind, t))).collect()
        };
        let own: u64 = out.iter().map(|p| p.value).sum();
        out.push(part("Everything else on this computer".into(), st.disk.as_ref().map_or(0, |d| d.used().saturating_sub(own)), others_color(t)));
        out.retain(|p| p.value > 0);
        out
    }

    fn disk_card(&self, st: &StorageStatus, width: f32, w: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let parts = self.parts(st, cx);
        // A disk whose size nobody could read is shown as what is known of it.
        let used: u64 = parts.iter().map(|p| p.value).sum();
        let (name, total, free) = st.disk.as_ref().map_or(("Malachite's folder".to_string(), used, 0), |d| (d.name.clone(), d.total, d.free));
        let words = match &st.disk {
            Some(d) => format!("{} of {} used", size(d.used()), size(d.total)),
            None => size(used),
        };
        let dots: Vec<(SharedString, Hsla)> = parts.iter().map(|p| (p.label.clone(), p.color)).collect();
        let bar = SegmentBar::new("storage-bar", total, parts).label(format!("{name}: {words}")).rest(size(free)).h(px(BAR_HEIGHT));
        // The card's border and inset are around the bar.
        let fits = bar.rest_fits(px(width - 2. * ROW_INSET - 2.), w, cx);
        let legend = dots
            .into_iter()
            .chain((!fits && free > 0).then(|| (format!("{} free", size(free)).into(), c.text.opacity(0.14))))
            .map(|(label, color)| {
                line().flex_none().gap(px(6.)).child(div().flex_none().size(px(9.)).rounded_full().bg(color)).child(label)
            });
        table(c)
            .debug_selector(|| "storage:disk".into())
            .px(px(ROW_INSET))
            .py(px(14.))
            .gap(px(10.))
            .child(
                line()
                    .flex_wrap()
                    .justify_between()
                    .gap_x(px(12.))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(name))
                    .child(div().flex_none().text_size(t.metrics.text_sm).text_color(c.text_muted).child(words)),
            )
            .child(bar)
            .child(
                line()
                    .debug_selector(|| "storage:legend".into())
                    .flex_wrap()
                    .gap_x(px(16.))
                    .gap_y(px(5.))
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_muted)
                    .children(legend),
            )
            .into_any_element()
    }

    fn advice_card(&self, st: &StorageStatus, cx: &mut Context<Self>) -> Option<AnyElement> {
        if st.advice.is_empty() {
            return None;
        }
        let shown = if self.all_advice { st.advice.len() } else { ADVICE };
        let rows: Vec<AnyElement> = st.advice.iter().take(shown).enumerate().map(|(i, a)| self.advice_row(i, a, cx)).collect();
        let more = (st.advice.len() > ADVICE).then(|| {
            let label = if self.all_advice { "Show fewer".to_string() } else { format!("Show all {}", st.advice.len()) };
            let button = Button::ghost("storage-all-advice", label).size(ButtonSize::Sm).on_click(cx.listener(|p, _, _, cx| {
                p.all_advice = !p.all_advice;
                cx.notify();
            }));
            Stop::new("storage:all-advice", &self.scroll, button)
        });
        let card = table(&cx.theme().colors).children(rows);
        Some(section("Recommendations", more, card, cx).into_any_element())
    }

    fn advice_row(&self, i: usize, a: &StorageAdvice, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let (icon, tint) = advice_icon(&a.action, t);
        let button = Button::subtle(("storage-advice", i), advice_button(&a.action)).on_click(cx.listener({
            let a = a.clone();
            move |p, _, w, cx| p.act(&a, w, cx)
        }));
        line()
            .debug_selector({
                let slug = advice_slug(&a.action);
                move || format!("storage:advice:{slug}")
            })
            .flex_wrap()
            .gap_x(px(14.))
            .gap_y(px(10.))
            .px(px(ROW_INSET))
            .py(px(14.))
            .when(i > 0, |d| d.border_t_1().border_color(c.border))
            .child(tile(icon, 48., 13., 26., tint.opacity(0.16), tint))
            // The button goes under the words where both do not fit.
            .child(
                cell()
                    .min_w(px(210.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(a.title.clone()))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(advice_words(a))),
            )
            .child(div().flex_none().ml_auto().child(Stop::new(format!("storage:do:{}", advice_slug(&a.action)), &self.scroll, button)))
            .into_any_element()
    }

    fn rows_card(&mut self, st: &StorageStatus, first: bool, cx: &mut Context<Self>) -> AnyElement {
        let by = Tabs::new("storage-by")
            .label("Show sizes")
            .item(TabItem::new("By type"))
            .item(TabItem::new("By project"))
            .variant(TabsVariant::Segmented)
            .selected(usize::from(self.by_project))
            .on_select(cx.listener(|p, i: &usize, _, cx| {
                p.by_project = *i == 1;
                cx.notify();
            }));
        let none = if st.counting.is_some() { Amount::Counting } else { Amount::Unknown };
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut more = None;
        if self.by_project {
            if first {
                rows.push(self.row(0, ic::FOLDER, "Projects".into(), none, "projects".into(), None, cx));
            }
            let shown = if self.all_projects { st.projects.len() } else { PROJECTS };
            for (i, p) in st.projects.iter().take(shown).enumerate() {
                let icon = if p.category.is_some() { ic::FOLDER } else { ic::LOGO };
                let key = p.category.map_or("itself".to_string(), |c| c.to_string());
                let whose = Whose::Project { category: p.category, name: p.name.clone().into() };
                rows.push(self.row(i, icon, p.name.clone().into(), Amount::Bytes(p.bytes), key.into(), Some(whose), cx));
            }
            more = (st.projects.len() > PROJECTS).then(|| {
                let label = if self.all_projects { "Show fewer".to_string() } else { format!("Show all {} projects", st.projects.len()) };
                let button = Button::ghost("storage-all-projects", label).size(ButtonSize::Sm).on_click(cx.listener(|p, _, _, cx| {
                    p.all_projects = !p.all_projects;
                    cx.notify();
                }));
                let foot = line().border_t_1().border_color(cx.theme().colors.border).px(px(8.)).py(px(6.));
                foot.child(Stop::new("storage:all-projects", &self.scroll, button))
            });
        } else {
            for (i, k) in st.kinds.iter().enumerate() {
                let whose = (k.bytes > 0).then_some(Whose::Kind(k.kind));
                let amount = if k.counting { none } else { Amount::Bytes(k.bytes) };
                rows.push(self.row(i, kind_icon(k.kind), k.kind.label().into(), amount, kind_slug(k.kind).into(), whose, cx));
            }
        }
        let title = if first { "Malachite".to_string() } else { format!("Malachite uses {}", size(st.bytes)) };
        let by = Stop::new("storage:by", &self.scroll, by);
        section(title, Some(by), table(&cx.theme().colors).children(rows).children(more), cx).into_any_element()
    }

    /// Icon, name, size and (i). `whose: None`: there is nothing to open.
    #[allow(clippy::too_many_arguments)]
    fn row(&mut self, i: usize, icon: &'static str, name: SharedString, amount: Amount, key: SharedString, whose: Option<Whose>, cx: &mut Context<Self>) -> AnyElement {
        let info = self.info(i, name.clone(), key.clone(), whose.filter(|_| matches!(amount, Amount::Bytes(_))), cx);
        let info = Stop::new(format!("storage:info:{key}"), &self.scroll, info);
        let t = cx.theme();
        let c = &t.colors;
        line()
            .debug_selector(move || format!("storage:row:{key}"))
            .min_h(t.metrics.row_height.max(px(44.)))
            .gap(px(12.))
            .pl(px(ROW_INSET))
            .pr(px(10.))
            .when(i > 0, |d| d.border_t_1().border_color(c.border))
            .child(tile(icon, 28., 8., 17., c.hover, c.text_muted))
            .child(div().flex_1().min_w_0().truncate().child(name))
            .child(match amount {
                Amount::Bytes(b) => div().flex_none().text_color(c.text_muted).child(size(b)).into_any_element(),
                Amount::Counting => calculating(("storage-counting", i)).into_any_element(),
                Amount::Unknown => div().debug_selector(|| "storage:not-counted".into()).flex_none().text_color(c.text_muted).child("Not counted").into_any_element(),
            })
            .child(info)
            .into_any_element()
    }

    fn info(&mut self, i: usize, name: SharedString, key: SharedString, whose: Option<Whose>, cx: &mut Context<Self>) -> Stateful<Div> {
        let focus = self.infos.entry(key.clone()).or_insert_with(|| cx.focus_handle().tab_stop(true)).clone();
        let c = cx.theme().colors.clone();
        let button = line()
            .id(("storage-info", i))
            .role(Role::Button)
            .aria_label(format!("Details of {name}"))
            .aria_disabled(whose.is_none())
            .flex_none()
            .justify_center()
            .size(px(30.))
            .rounded_full()
            .border_1()
            .border_color(gpui::transparent_black())
            .text_color(c.text_muted)
            .child(glyph(ic::INFO).text_size(px(19.)));
        match whose {
            None => button.opacity(0.35),
            Some(whose) => button
                .track_focus(&focus)
                .cursor_pointer()
                .hover(move |s| s.bg(c.hover).text_color(c.text))
                .focus_visible(move |s| s.border_color(c.focus).text_color(c.text))
                .tooltip(Tooltip::text(format!("What {name} holds")))
                .on_click(cx.listener(move |p, _, w, cx| {
                    cx.stop_propagation();
                    p.show_shares(whose.clone(), Some(key.clone()), w, cx);
                })),
        }
    }

    fn auto_card(&self, auto: AutoClean, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let switch = Switch::new("storage-auto", auto.on).aria_label("Clean builds by itself").on_change(cx.listener(move |p, on: &bool, _, cx| {
            p.set_auto(AutoClean { on: *on, ..auto }, cx);
        }));
        let head = line()
            .gap(px(12.))
            .px(px(ROW_INSET))
            .py(px(12.))
            .child(
                cell()
                    .child(div().font_weight(FontWeight::MEDIUM).child("Clean builds by itself"))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child("Removes builds and dependencies of agents at rest when the disk gets full. They are made again when needed.")),
            )
            .child(Stop::new("storage:auto", &self.scroll, switch));
        let mut card = table(c).child(head);
        if auto.on {
            let days = |n: u32| if n == 1 { "1 day".to_string() } else { format!("{n} days") };
            card = card
                .child(self.stepper("days", "The agent has not worked for", auto.after_days, &DAYS, days, move |n| AutoClean { after_days: n, ..auto }, cx))
                .child(self.stepper("free", "Free on the disk is less than", auto.below_gb, &FREE_GB, |n| size(u64::from(n) * 1_000_000_000), move |n| AutoClean { below_gb: n, ..auto }, cx));
        }
        section("Cleaning", None::<Div>, card, cx).into_any_element()
    }

    /// "The agent has not worked for   −  3 days  +"
    #[allow(clippy::too_many_arguments)]
    fn stepper(
        &self,
        key: &'static str,
        words: &'static str,
        now: u32,
        steps: &[u32],
        say: impl Fn(u32) -> String,
        with: impl Fn(u32) -> AutoClean,
        cx: &mut Context<Self>,
    ) -> Div {
        let (less, more) = around(now, steps);
        let button = |id: &'static str, icon: &'static str, tip: &'static str, to: Option<u32>, cx: &mut Context<Self>| {
            let auto = to.map(&with);
            let button = IconButton::new(SharedString::from(format!("storage-{key}-{id}")), icon).tooltip(tip).disabled(auto.is_none());
            let button = button.on_click(cx.listener(move |p, _, _, cx| {
                if let Some(auto) = auto {
                    p.set_auto(auto, cx);
                }
            }));
            Stop::new(format!("storage:{key}:{id}"), &self.scroll, button)
        };
        let (less, more) = (button("less", ic::MINUS, "Less", less, cx), button("more", ic::PLUS, "More", more, cx));
        let c = &cx.theme().colors;
        line()
            .min_h(px(48.))
            .gap(px(8.))
            .px(px(ROW_INSET))
            .border_t_1()
            .border_color(c.border)
            .child(div().flex_1().min_w_0().child(words))
            .child(less)
            .child(div().flex_none().w(px(68.)).text_center().font_weight(FontWeight::MEDIUM).child(say(now)))
            .child(more)
    }
}

impl Render for StoragePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = cx.entity();
        responsive(move |area, w, cx| page.update(cx, |p, cx| p.page(f32::from(area.width), w, cx)))
    }
}

// ── parts ──

/// A heading with an optional control at its right, over a card.
fn section(title: impl Into<SharedString>, end: Option<impl IntoElement>, card: Div, cx: &App) -> Div {
    let t = cx.theme();
    stack()
        .flex_none()
        .gap(px(super::SECTION_INNER))
        .child(
            line()
                .flex_wrap()
                .justify_between()
                .gap_x(px(12.))
                .gap_y(px(4.))
                .min_h(px(32.))
                .child(div().min_w_0().font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child(title.into()))
                .children(end),
        )
        .child(card)
}

/// A rounded square with an icon in it.
fn tile(icon: &'static str, side: f32, radius: f32, glyph_size: f32, bg: Hsla, ink: Hsla) -> Div {
    line().flex_none().justify_center().size(px(side)).rounded(px(radius)).bg(bg).text_color(ink).child(glyph(icon).text_size(px(glyph_size)).line_height(px(glyph_size)))
}

fn calculating(id: impl Into<gpui::ElementId>) -> Spinner { Spinner::new(id).label("Calculating…") }

/// When it was counted, and what the numbers leave out.
fn caption(st: &StorageStatus, first: bool, cx: &App) -> Div {
    let t = cx.theme();
    let now = now_ms();
    let mut lines: Vec<String> = Vec::new();
    match (&st.counting, st.counted_ms) {
        (Some(c), _) if first => lines.push(format!("Looking at every file once: {} so far. This can take a few minutes, and agents go on working.", count(c.files))),
        (Some(_), Some(_)) => lines.push(format!("{} files. Looking at what changed…", count(st.files))),
        (_, Some(at)) => lines.push(format!("{} files, counted {}.", count(st.files), format_relative_long(now, at))),
        (_, None) => {}
    }
    if let Some(e) = &st.error {
        lines.push(format!("The last look failed: {}", sentence(e)));
    }
    if let Some(one) = &st.unread_path {
        let more = if st.unread > 1 { format!(" and {}", plural(st.unread as usize - 1, "other folder")) } else { String::new() };
        lines.push(format!("{}{more} could not be read, so the numbers are too small.", one.strip_prefix(&st.data_dir).unwrap_or(one).display()));
    }
    if st.shared_outside >= 1_000_000 {
        lines.push(format!("Another {} is shared with files outside Malachite's folder. Removing it here would free nothing.", size(st.shared_outside)));
    }
    if let Some(r) = &st.last_clean {
        let who = if r.by_itself { "Malachite cleaned builds by itself" } else { "Last cleaned" };
        lines.push(format!("{who} {}: {} freed.", format_relative_long(now, r.finished_ms), size(r.bytes)));
    }
    stack().debug_selector(|| "storage:caption".into()).flex_none().gap(px(3.)).px(px(2.)).text_size(t.metrics.text_xs).text_color(t.colors.text_muted).children(lines.into_iter().enumerate().map(|(i, l)| select::words(("storage-caption", i), l)))
}

/// The next smaller and the next larger choice.
fn around(now: u32, steps: &[u32]) -> (Option<u32>, Option<u32>) {
    (steps.iter().rev().copied().find(|s| *s < now), steps.iter().copied().find(|s| *s > now))
}

fn plural(n: usize, what: &str) -> String { if n == 1 { format!("1 {what}") } else { format!("{} {what}s", count(n as u64)) } }

fn kind_slug(k: StorageKind) -> &'static str {
    match k {
        StorageKind::Images => "images",
        StorageKind::Video => "video",
        StorageKind::Audio => "audio",
        StorageKind::Documents => "documents",
        StorageKind::Code => "code",
        StorageKind::Builds => "builds",
        StorageKind::History => "history",
        StorageKind::Chats => "chats",
        StorageKind::Caches => "caches",
        StorageKind::Other => "other",
    }
}

fn kind_icon(k: StorageKind) -> &'static str {
    match k {
        StorageKind::Images => ic::IMAGE,
        StorageKind::Video => ic::VIDEO,
        StorageKind::Audio => ic::AUDIO,
        StorageKind::Documents => ic::FILE,
        StorageKind::Code => ic::CODE,
        StorageKind::Builds => ic::WRENCH,
        StorageKind::History => ic::BRANCH,
        StorageKind::Chats => ic::CHAT,
        StorageKind::Caches => ic::DISK,
        StorageKind::Other => ic::SHAPES,
    }
}

/// One color of the chart palette for each type but "Other", in the order of the page.
fn colors(t: &Theme) -> [Hsla; 9] { t.series() }
fn kind_color(k: StorageKind, t: &Theme) -> Hsla { colors(t).get(k as usize).copied().unwrap_or(rest_color(t)) }
/// What has no color of its own: "Other", further projects.
fn rest_color(t: &Theme) -> Hsla { t.colors.text_faint }
/// The rest of the Mac.
fn others_color(t: &Theme) -> Hsla { t.colors.text.opacity(0.28) }

fn advice_icon(a: &AdviceAction, t: &Theme) -> (&'static str, Hsla) {
    match a {
        AdviceAction::Clean { what: CleanWhat::Builds } => (ic::WRENCH, kind_color(StorageKind::Builds, t)),
        AdviceAction::Clean { what: CleanWhat::Caches } => (ic::DISK, kind_color(StorageKind::Caches, t)),
        AdviceAction::Clean { what: CleanWhat::Releases } => (ic::CLOCK, kind_color(StorageKind::Chats, t)),
        AdviceAction::Clean { what: CleanWhat::WorkingCopies } => (ic::ARCHIVE, kind_color(StorageKind::History, t)),
        AdviceAction::CleanByItself => (ic::SPARK, t.colors.accent),
        AdviceAction::Look { .. } => (ic::IMAGE, kind_color(StorageKind::Images, t)),
    }
}

fn advice_slug(a: &AdviceAction) -> &'static str {
    match a {
        AdviceAction::Clean { what: CleanWhat::Builds } => "builds",
        AdviceAction::Clean { what: CleanWhat::Caches } => "caches",
        AdviceAction::Clean { what: CleanWhat::Releases } => "releases",
        AdviceAction::Clean { what: CleanWhat::WorkingCopies } => "working-copies",
        AdviceAction::CleanByItself => "auto",
        AdviceAction::Look { .. } => "look",
    }
}

fn advice_button(a: &AdviceAction) -> &'static str {
    match a {
        AdviceAction::Clean { what: CleanWhat::Builds } => "Clean…",
        AdviceAction::Clean { what: CleanWhat::Caches } => "Empty…",
        AdviceAction::Clean { what: CleanWhat::Releases } => "Remove…",
        AdviceAction::Clean { what: CleanWhat::WorkingCopies } => "Put away…",
        AdviceAction::CleanByItself => "Turn on",
        AdviceAction::Look { .. } => "Show in Finder",
    }
}

/// The daemon's sentences with the space it frees.
fn advice_words(a: &StorageAdvice) -> String {
    let n = size(a.bytes);
    match a.action {
        AdviceAction::Clean { .. } => format!("{} This frees {n}.", a.text),
        AdviceAction::Look { .. } => format!("{n} in all. {}", a.text),
        AdviceAction::CleanByItself if a.bytes > 0 => format!("{} Right now that would be {n}.", a.text),
        AdviceAction::CleanByItself => a.text.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stepper_goes_on_from_a_number_it_does_not_offer() {
        assert_eq!(around(3, &DAYS), (Some(2), Some(5)));
        assert_eq!(around(4, &DAYS), (Some(3), Some(5)));
        assert_eq!((around(1, &DAYS), around(9_000, &FREE_GB)), ((None, Some(2)), (Some(500), None)));
        // Whatever is offered here is taken by the daemon.
        for (key, steps) in [(mlc_protocol::storage::settings::AFTER_DAYS, DAYS), (mlc_protocol::storage::settings::BELOW_GB, FREE_GB)] {
            assert!(steps.iter().all(|n| mlc_protocol::storage::check_setting(key, &(*n).into()).is_ok()));
        }
    }

    #[test]
    fn every_type_has_a_color_of_its_own() {
        for t in [Theme::dark(), Theme::light()] {
            let mut all: Vec<Hsla> = StorageKind::ALL.map(|k| kind_color(k, &t)).to_vec();
            all.push(others_color(&t));
            for (i, a) in all.iter().enumerate() {
                assert!(all[i + 1..].iter().all(|b| a != b), "{i}");
            }
        }
    }

    #[test]
    fn a_recommendation_says_what_it_frees() {
        let a = |action, bytes| advice_words(&StorageAdvice { action, title: "T".into(), text: "Text.".into(), bytes });
        let two = size(2_500_000_000);
        assert_eq!(a(AdviceAction::Clean { what: CleanWhat::Caches }, 2_500_000_000), format!("Text. This frees {two}."));
        assert_eq!(a(AdviceAction::Look { path: "/x".into(), agent: None }, 2_500_000_000), format!("{two} in all. Text."));
        assert_eq!(a(AdviceAction::CleanByItself, 0), "Text.");
    }
}
