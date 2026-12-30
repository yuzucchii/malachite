//! The view launcher (Cmd+T, "Open view") and the pane's "Switch view" popup: resolve the
//! user's intent before constructing a second view.
//!
//! Rows hold only kinds, saved states and [`TabId`]s, never widget handles: choosing a hidden
//! tab rebuilds it through the dock's tab-aware activation.
use super::*;
use gpui::{KeyDownEvent, Role, ScrollStrategy, UniformListScrollHandle, uniform_list};

/// One pinnable scope of a kind, supplied by the app ([`WidgetTargets`]). `state` holds just
/// the fields identifying a particular view (e.g. `{"category": id}`); other saved fields
/// (e.g. a symbol search) belong to the existing tab. A `null` state is the unpinned view
/// ("Follow selection").
pub struct WidgetTarget {
    pub label: String,
    pub detail: String,
    pub state: Value,
}

/// Global: the app's per-kind targets, listed when the launcher drills into a kind.
pub struct WidgetTargets(pub fn(&str, &App) -> Vec<WidgetTarget>);
impl gpui::Global for WidgetTargets {}

/// A non-widget launcher row (e.g. "Terminal", "Commands"): choosing it closes the launcher
/// and dispatches `action` from the focus the launcher restores.
pub struct LauncherCommand {
    pub label: SharedString,
    pub icon: SharedString,
    /// Extra search words.
    pub keywords: SharedString,
    pub action: Box<dyn gpui::Action>,
}

/// Global: the app's launcher commands, listed after the view kinds.
pub struct LauncherCommands(pub Vec<LauncherCommand>);
impl gpui::Global for LauncherCommands {}

/// Whether a saved widget state belongs to `target`: every field of the target object is
/// equal in `state`. A `null` or empty target matches nothing.
pub fn matches_target(state: &Value, target: &Value) -> bool {
    target.as_object().is_some_and(|fields| !fields.is_empty() && fields.iter().all(|(key, value)| state.get(key) == Some(value)))
}

pub(super) struct Launcher {
    pub(super) pane: PaneId,
    switcher: bool,
    focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    _blur: gpui::Subscription,
    // Keep the root filter, cursor and scroll position when choosing a scope.
    parent: Option<Box<Launcher>>,
    title: Option<SharedString>,
    rows: Vec<Row>,
    cursor: usize,
    query: String,
    matches: Vec<usize>,
    scroll: UniformListScrollHandle,
}

struct Row {
    icon: SharedString,
    label: SharedString,
    detail: String,
    /// Extra search words (the kind's or command's keywords).
    hint: SharedString,
    action: LaunchAction,
}

#[derive(Clone, Debug, PartialEq)]
enum LaunchAction {
    /// A kind with that many open tabs.
    Choose(SharedString, usize),
    Focus(TabId),
    Catalog,
    Open(SharedString, Value),
    /// Index into [`LauncherCommands`].
    Command(usize),
}

impl Row {
    // One description drives the trailing icon, screen reader and Enter hint.
    fn affordance(&self) -> (&'static str, Option<&'static str>) {
        match &self.action {
            LaunchAction::Choose(_, 0) => ("Open", Some(ic::PLUS)),
            LaunchAction::Choose(_, 1) => ("Focus", None),
            LaunchAction::Choose(..) => ("Choose", Some(ic::CHEVRON_RIGHT)),
            LaunchAction::Focus(_) => ("Focus", None),
            LaunchAction::Catalog => ("Open", None),
            LaunchAction::Open(..) => ("Open", None),
            LaunchAction::Command(_) => ("Open", None),
        }
    }
}

/// Glyph of a kind: declared with `WidgetRegistry::set_icon` (or learned from a live widget),
/// else a generic layout glyph.
fn kind_icon(kind: &str, cx: &App) -> SharedString {
    cx.try_global::<WidgetRegistry>().and_then(|r| r.icon(kind)).unwrap_or_else(|| ic::LAYOUT.into())
}

const PAGE: usize = 8;

fn row_height(target: bool, t: &Theme) -> Pixels {
    if target { (t.metrics.text_base + t.metrics.text_xs) * 1.35 + px(18.) } else { (t.metrics.row_height + px(5.)).min(px(43.)) }
}

/// Search across the visible name and scope, in either order. Keep the
/// result indices separate so filtering never clones widget snapshots.
fn search(rows: &[Row], query: &str) -> Vec<usize> {
    let query = query.to_lowercase();
    let words: Vec<_> = query.split_whitespace().collect();
    if words.is_empty() {
        return (0..rows.len()).collect();
    }
    rows.iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let text = format!("{} {} {}", row.label, row.detail, row.hint).to_lowercase();
            words.iter().all(|word| text.contains(*word)).then_some(i)
        })
        .collect()
}

impl Launcher {
    fn filter(&mut self) {
        self.matches = search(&self.rows, &self.query);
        self.cursor = 0;
        self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
    }

    fn row(&self, i: usize) -> Option<&Row> {
        self.rows.get(*self.matches.get(i)?)
    }
}

impl Dock {
    /// The root rows: registered kinds offered by the launcher (registration order), then
    /// the app's [`LauncherCommands`].
    fn widget_choices(&self, window: &Window, cx: &App) -> Vec<Row> {
        let mut rows = Vec::new();
        if let Some(registry) = cx.try_global::<WidgetRegistry>() {
            let tabs = self.tabs();
            for info in registry.kinds() {
                let traits = registry.traits_ref(&info.kind);
                if traits.is_some_and(|k| k.hidden_from_launcher) {
                    continue;
                }
                // Every tab counts, hidden ones included.
                let count = tabs.iter().filter(|t| t.kind_str() == info.kind.as_ref()).count();
                rows.push(Row {
                    icon: kind_icon(&info.kind, cx),
                    label: info.label,
                    detail: if count > 1 { format!("{count} open") } else { String::new() },
                    hint: traits.map(|k| k.keywords.clone()).unwrap_or_default(),
                    action: LaunchAction::Choose(info.kind, count),
                });
            }
        }
        if let Some(commands) = cx.try_global::<LauncherCommands>() {
            let os = cx.platform_info().os;
            for (i, command) in commands.0.iter().enumerate() {
                let shortcut = window
                    .highest_precedence_binding_for_action(command.action.as_ref())
                    .map(|b| b.keystrokes().iter().map(|k| k.display(os).to_string()).collect::<Vec<_>>().join(" "))
                    .unwrap_or_default();
                rows.push(Row {
                    icon: command.icon.clone(),
                    label: command.label.clone(),
                    detail: shortcut,
                    hint: command.keywords.clone(),
                    action: LaunchAction::Command(i),
                });
            }
        }
        rows
    }

    /// The scope rows of `kind`: its open tabs (labelled by the target they match, "Follow
    /// selection" for unpinned ones), then the app's targets not open yet.
    fn instance_choices(&self, kind: SharedString, cx: &App) -> Vec<Row> {
        let targets = cx.try_global::<WidgetTargets>().map(|provider| (provider.0)(&kind, cx)).unwrap_or_default();
        let mut taken = vec![false; targets.len()];
        let mut rows = Vec::new();
        for (index, pane) in self.layout.pane_ids().into_iter().enumerate() {
            let Some(tabs) = self.layout.pane(pane) else { continue };
            for tab in tabs.items.iter().filter(|t| t.kind_str() == kind.as_ref()) {
                let state = tab.save_state(cx);
                let target = targets
                    .iter()
                    .position(|t| matches_target(&state, &t.state))
                    .or_else(|| targets.iter().position(|t| t.state.is_null()));
                let mut label = tab.title(cx);
                let mut detail = format!("Pane {}", index + 1);
                if let Some(i) = target {
                    taken[i] = true;
                    label = targets[i].label.clone().into();
                    if !targets[i].detail.is_empty() {
                        detail = format!("{} · {detail}", targets[i].detail);
                    }
                }
                rows.push(Row { icon: ic::EXTERNAL.into(), label, detail, hint: SharedString::default(), action: LaunchAction::Focus(tab.id()) });
            }
        }
        if rows.is_empty() {
            return vec![Row {
                icon: kind_icon(&kind, cx),
                label: kind.clone(),
                detail: String::new(),
                hint: SharedString::default(),
                action: LaunchAction::Open(kind, Value::Null),
            }];
        }
        for (target, used) in targets.into_iter().zip(taken) {
            if !used {
                rows.push(Row {
                    icon: if target.state.is_null() { ic::PLUS.into() } else { ic::PIN.into() },
                    label: target.label.into(),
                    detail: target.detail,
                    hint: SharedString::default(),
                    action: LaunchAction::Open(kind.clone(), target.state),
                });
            }
        }
        rows
    }

    /// Opens the launcher for `pane`: the root list, or the scope list of `kind` (performed
    /// right away when there is a single choice).
    pub(super) fn launcher(&mut self, pane: PaneId, kind: Option<SharedString>, w: &mut Window, cx: &mut Context<Self>) {
        let (rows, title, parent) = if let Some(kind) = kind {
            let rows = self.instance_choices(kind.clone(), cx);
            if rows.len() == 1 {
                let action = rows[0].action.clone();
                self.perform(pane, action, w, cx);
                return;
            }
            let title = cx.try_global::<WidgetRegistry>().and_then(|r| r.label(&kind)).unwrap_or(kind);
            (rows, Some(title), self.add_menu.take().map(Box::new))
        } else {
            (self.widget_choices(w, cx), None, None)
        };
        self.show_choices(pane, rows, title, parent, false, w, cx);
    }

    /// The heading's "Switch view" popup: the pane's tabs plus "Open view". A single-tab pane
    /// opens the launcher instead.
    pub(super) fn switch_inspector(&mut self, pane: PaneId, w: &mut Window, cx: &mut Context<Self>) {
        let Some(tabs) = self.layout.pane(pane) else { return };
        if tabs.items.len() == 1 {
            self.launcher(pane, None, w, cx);
            return;
        }
        let mut rows = tabs
            .items
            .iter()
            .map(|tab| Row {
                icon: tab.icon(cx).unwrap_or_else(|| kind_icon(tab.kind_str(), cx)),
                label: tab.title(cx),
                detail: String::new(),
                hint: SharedString::default(),
                action: LaunchAction::Focus(tab.id()),
            })
            .collect::<Vec<_>>();
        let current = tabs.active;
        rows.push(Row {
            icon: ic::PLUS.into(),
            label: "Open view".into(),
            detail: self.labels.open.to_string(),
            hint: SharedString::default(),
            action: LaunchAction::Catalog,
        });
        self.show_choices(pane, rows, Some("Switch view".into()), None, true, w, cx);
        if let Some(m) = &mut self.add_menu {
            m.cursor = current;
            m.scroll.scroll_to_item(current, ScrollStrategy::Nearest);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_choices(
        &mut self,
        pane: PaneId,
        rows: Vec<Row>,
        title: Option<SharedString>,
        parent: Option<Box<Launcher>>,
        switcher: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let return_focus = match &parent {
            Some(root) => root.return_focus.clone(),
            None => w.focused(cx),
        };
        let focus = cx.focus_handle();
        // A workspace shortcut can transfer focus without a pointer event.
        // Don't leave a menu intercepting Tab after focus has moved elsewhere.
        let blur = cx.on_blur(&focus, w, |this, w, cx| {
            if this.add_menu.as_ref().is_some_and(|menu| !menu.focus.is_focused(w)) {
                this.add_menu = None;
                cx.notify();
            }
        });
        w.focus(&focus, cx);
        self.pane_menu = None;
        self.add_menu = Some(Launcher {
            switcher,
            matches: (0..rows.len()).collect(),
            query: String::new(),
            pane,
            focus,
            return_focus,
            _blur: blur,
            parent,
            title,
            rows,
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
        });
        cx.notify();
    }

    /// Closes the launcher (if open) and gives focus back to where it was.
    pub fn dismiss_launcher(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(handle) = self.add_menu.take().and_then(|menu| menu.return_focus) {
            w.focus(&handle, cx);
        } else {
            self.focus_active(w, cx);
        }
        cx.notify();
    }

    /// Drops the launcher without restoring the previous focus (the caller focuses a view).
    /// Focus inside the launcher moves to the dock first, so `focus_active` can move it on:
    /// it never steals focus from something already inside the dock.
    pub(super) fn drop_launcher(&mut self, w: &mut Window, cx: &mut App) {
        if let Some(menu) = self.add_menu.take()
            && menu.focus.contains_focused(w, cx)
        {
            w.focus(&self.focus_handle, cx);
        }
    }

    fn launcher_back(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(root) = self.add_menu.as_mut().and_then(|m| m.parent.take()) {
            w.focus(&root.focus, cx);
            self.add_menu = Some(*root);
            cx.notify();
        } else {
            self.dismiss_launcher(w, cx);
        }
    }

    fn perform(&mut self, pane: PaneId, action: LaunchAction, w: &mut Window, cx: &mut Context<Self>) {
        match action {
            LaunchAction::Catalog => {
                self.dismiss_launcher(w, cx);
                self.launcher(pane, None, w, cx);
            }
            LaunchAction::Command(i) => {
                // Dispatch from the restored focus, i.e. inside the app root.
                self.dismiss_launcher(w, cx);
                let action = cx.try_global::<LauncherCommands>().and_then(|c| c.0.get(i)).map(|c| c.action.boxed_clone());
                if let Some(action) = action {
                    w.dispatch_action(action, cx);
                }
            }
            LaunchAction::Choose(kind, 1) => {
                self.drop_launcher(w, cx);
                self.activate_or_open_kind(&kind, Value::Null, w, cx);
            }
            LaunchAction::Choose(kind, _) => self.launcher(pane, Some(kind), w, cx),
            LaunchAction::Focus(id) => {
                // Tab-aware: a hidden tab is rebuilt, the one it replaces discarded.
                self.drop_launcher(w, cx);
                self.activate_tab(id, w, cx);
            }
            LaunchAction::Open(kind, state) => {
                self.drop_launcher(w, cx);
                self.open_kind(&kind, state, Some(pane), w, cx);
            }
        }
        cx.notify();
    }

    /// Opens the view launcher for the active pane.
    pub fn open_launcher(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.launcher(self.active_pane(), None, w, cx)
    }

    /// Whether the launcher or the view switcher is open.
    pub fn launcher_is_open(&self) -> bool {
        self.add_menu.is_some()
    }

    fn launcher_key(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.add_menu else { return };
        let n = menu.matches.len();
        let pane = menu.pane;
        let key = ev.keystroke.key.as_str();
        let mods = ev.keystroke.modifiers;
        let mac = cfg!(target_os = "macos");
        match key {
            "right" if menu.title.is_none() && !mods.modified() => {
                if let Some(row) = menu.row(menu.cursor) {
                    let action = row.action.clone();
                    if let LaunchAction::Choose(kind, 1) = action {
                        self.launcher(pane, Some(kind), w, cx);
                    } else {
                        self.perform(pane, action, w, cx);
                    }
                }
            }
            "escape" if !menu.query.is_empty() => {
                menu.query.clear();
                menu.filter();
            }
            "escape" => self.launcher_back(w, cx),
            "backspace" if !menu.query.is_empty() => {
                let clear = if mac { mods.platform || mods.alt } else { mods.control };
                if clear {
                    menu.query.clear();
                } else {
                    menu.query.pop();
                }
                menu.filter();
            }
            "backspace" | "left" if menu.title.is_some() => self.launcher_back(w, cx),
            "enter" | "right" if !mods.modified() => {
                if let Some(row) = menu.row(menu.cursor) {
                    let action = row.action.clone();
                    self.perform(pane, action, w, cx);
                }
            }
            "tab" if n == 0 => {}
            "tab" | "down" | "up" | "home" | "end" | "pageup" | "pagedown" if n > 0 => {
                menu.cursor = match key {
                    "tab" if !mods.shift => (menu.cursor + 1) % n,
                    "up" | "tab" => (menu.cursor + n - 1) % n,
                    "home" => 0,
                    "end" => n - 1,
                    "pageup" => menu.cursor.saturating_sub(PAGE),
                    "pagedown" => (menu.cursor + PAGE).min(n - 1),
                    _ => (menu.cursor + 1) % n,
                };
                menu.scroll.scroll_to_item(menu.cursor, ScrollStrategy::Nearest);
            }
            _ if menu.switcher => return,
            _ => {
                let paste = if mac { mods.platform } else { mods.control };
                let input = if paste && key == "v" {
                    cx.read_from_clipboard().and_then(|item| item.text())
                } else if mods.control || mods.platform || mods.alt {
                    // Shortcuts (e.g. Cmd+T to close, Cmd+W) go on to the key bindings.
                    None
                } else if key == "space" {
                    Some(" ".to_owned())
                } else {
                    ev.keystroke.key_char.clone().or_else(|| (key.chars().count() == 1).then(|| key.to_owned()))
                };
                let Some(text) = input else { return };
                let budget = 100usize.saturating_sub(menu.query.chars().count());
                menu.query.extend(text.chars().filter(|c| !c.is_control()).take(budget));
                menu.filter();
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn launcher_row(&self, i: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let m = self.add_menu.as_ref()?;
        let row = m.row(i)?;
        let pane = m.pane;
        let selected = m.cursor == i;
        let target = m.title.is_some();
        let action = row.action.clone();
        let t = cx.theme();
        let c = &t.colors;
        let (verb, end) = row.affordance();
        let detail = if target && !m.switcher { row.detail.clone() } else { String::new() };
        let label = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(div().truncate().font_weight(FontWeight::MEDIUM).child(row.label.clone()))
            .when(!detail.is_empty(), |v| v.child(div().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(detail)));
        Some(
            div()
                .id(("widget-choice", m.matches[i]))
                .debug_selector(|| format!("dock-launcher-row:{}", row.label))
                .role(Role::MenuItem)
                .aria_label(format!("{verb} {} {}", row.label, row.detail))
                .flex()
                .items_center()
                .aria_selected(selected)
                .h(if m.switcher { t.metrics.text_base + px(22.) } else { row_height(target, t) })
                .w_full()
                .gap(px(9.))
                .px(px(9.))
                .rounded(t.metrics.radius_sm)
                .cursor_pointer()
                .when(selected, |d| d.aria_active_descendant().bg(c.accent_subtle))
                .on_mouse_move(cx.listener(move |this, _: &gpui::MouseMoveEvent, _, cx| {
                    if let Some(m) = &mut this.add_menu
                        && i < m.matches.len()
                        && i != m.cursor
                    {
                        m.cursor = i;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _, w, cx| {
                    cx.stop_propagation();
                    this.perform(pane, action.clone(), w, cx)
                }))
                .child(glyph(row.icon.clone(), 17.).text_color(if selected { c.text } else { c.text_muted }))
                .child(label)
                .when(m.switcher, |d| {
                    let current = self.layout.pane(pane).and_then(|p| p.active_item()).map(|tab| tab.id());
                    if matches!(row.action, LaunchAction::Focus(id) if Some(id) == current) {
                        d.child(glyph(ic::CHECK, 15.).text_color(c.accent))
                    } else {
                        d
                    }
                })
                .when((!target || m.switcher) && !row.detail.is_empty(), |d| {
                    d.child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).child(row.detail.clone()))
                })
                .when_some(
                    match &row.action {
                        LaunchAction::Choose(kind, 1) => Some(kind.clone()),
                        _ => None,
                    },
                    |d, kind| {
                        d.child(
                            div()
                                .id(("choose-scope", i))
                                .role(Role::Button)
                                .aria_label("Choose another project or conversation")
                                .aria_keyshortcuts("ArrowRight")
                                .size(px(30.))
                                .rounded(t.metrics.radius_sm)
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover({
                                    let hover = c.hover;
                                    move |d| d.bg(hover)
                                })
                                .tooltip(|_, cx| cx.new(|_| DockTip("Choose scope · →".into())).into())
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    cx.stop_propagation();
                                    this.launcher(pane, Some(kind.clone()), w, cx);
                                }))
                                .child(glyph(ic::CHEVRON_RIGHT, 14.).text_color(c.text_muted)),
                        )
                    },
                )
                .when_some(end, |d, g| d.child(glyph(g, 14.).text_color(if selected { c.text } else { c.text_muted })))
                .into_any_element(),
        )
    }

    pub(super) fn render_add_menu(&self, pane: PaneId, t: &Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(m) = self.add_menu.as_ref() else { return gpui::Empty.into_any_element() };
        let c = &t.colors;
        let count = m.matches.len();
        let hover = c.hover;
        let target = m.title.is_some();
        let viewport = window.viewport_size();
        if m.switcher {
            let height = ((t.metrics.text_base + px(22.)) * count as f32).min(viewport.height - px(116.));
            let choices = div()
                .id(("view-switcher", pane.0))
                .role(Role::Menu)
                .aria_label("Switch view")
                .occlude()
                .key_context("ContextMenu")
                .track_focus(&m.focus)
                .capture_key_down(cx.listener(Self::launcher_key))
                .on_mouse_down_out(cx.listener(|this, _, w, cx| this.dismiss_launcher(w, cx)))
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .w(px(258.))
                .p(px(6.))
                .rounded(t.metrics.radius)
                .border_1()
                .border_color(c.border_strong)
                .bg(c.surface)
                .shadow_md()
                .font(t.ui_font())
                .text_size(t.metrics.text_base)
                .text_color(c.text)
                .child(
                    uniform_list(
                        "visible-tools",
                        count,
                        cx.processor(|this, range: std::ops::Range<usize>, _, cx| range.filter_map(|i| this.launcher_row(i, cx)).collect::<Vec<_>>()),
                    )
                    .guard_scroll(&m.scroll)
                    .w_full()
                    .h(height),
                );
            return div()
                .absolute()
                .top(px(46.))
                .left(px(10.))
                .child(mlc_ui_theme::backdrop(7, None))
                .child(deferred(anchored().snap_to_window_with_margin(px(10.)).child(choices)).priority(8))
                .into_any_element();
        }
        let bounds = mlc_ui_theme::dialog_bounds(viewport);
        let menu_width = bounds.width.min(px(520.));
        let show_hints = bounds.height > px(360.);
        let header = div()
            .flex()
            .items_center()
            .gap(t.metrics.gap_sm)
            .px(t.metrics.gap)
            .h(t.metrics.row_height)
            .flex_none()
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(t.metrics.text_base);
        let header = if let Some(title) = &m.title {
            header
                .id("widgets-back")
                .role(Role::Button)
                .aria_label("Back to views")
                .aria_keyshortcuts("ArrowLeft")
                .cursor_pointer()
                .rounded(t.metrics.radius_sm)
                .hover(move |s| s.bg(hover))
                .on_click(cx.listener(move |this, _, w, cx| {
                    cx.stop_propagation();
                    this.launcher_back(w, cx);
                }))
                .child(glyph(ic::CHEVRON_LEFT, 15.).text_color(c.text_muted))
                .child(div().flex_1().min_w_0().truncate().child(title.clone()))
                .into_any_element()
        } else {
            header
                .child(glyph(ic::LAYOUT, 18.).text_color(c.accent))
                .child(div().flex_1().text_size(t.metrics.text_lg).child("Open view"))
                .child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).font_weight(FontWeight::NORMAL).child(self.labels.open.clone()))
                .into_any_element()
        };
        let placeholder = match m.title.as_deref() {
            Some("Chat") => "Search conversations…",
            Some(_) => "Search projects…",
            None => "Search views…",
        };
        let prompt = div()
            .flex()
            .items_center()
            .flex_none()
            .gap(t.metrics.gap)
            .h(t.metrics.row_height + px(4.))
            .px(t.metrics.gap)
            .my(t.metrics.gap_sm)
            .rounded(t.metrics.radius_sm)
            .bg(c.background)
            .border_1()
            .border_color(c.accent)
            .child(glyph(ic::SEARCH, 16.).text_color(c.text_muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(m.query.is_empty(), |d| d.text_color(c.text_muted).child(placeholder))
                    .when(!m.query.is_empty(), |d| d.child(m.query.clone())),
            )
            .child(div().text_color(c.text_muted).text_size(t.metrics.text_xs).child(format!("{count}")))
            .when(!m.query.is_empty(), |d| {
                d.child(
                    div()
                        .id("clear-widget-filter")
                        .size(px(24.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .role(Role::Button)
                        .aria_label("Clear search")
                        .aria_keyshortcuts("Escape")
                        .cursor_pointer()
                        .rounded(t.metrics.radius_sm)
                        .hover(move |s| s.bg(hover))
                        .child(glyph(ic::CLOSE, 14.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(m) = &mut this.add_menu {
                                m.query.clear();
                                m.filter();
                                cx.notify();
                            }
                        })),
                )
            });
        let hints_height = if show_hints { t.metrics.row_height } else { px(0.) };
        let list = if count == 0 {
            div()
                .p(px(14.))
                .text_color(c.text_muted)
                .child(if m.rows.is_empty() { "No views available" } else { "No matches. Try a different search." })
                .into_any_element()
        } else {
            uniform_list(
                "widget-results",
                count,
                cx.processor(|this, range: std::ops::Range<usize>, _, cx| range.filter_map(|i| this.launcher_row(i, cx)).collect::<Vec<_>>()),
            )
            .guard_scroll(&m.scroll)
            .w_full()
            .h_full()
            .into_any_element()
        };
        let escape = if !m.query.is_empty() {
            "Clear"
        } else if target {
            "Back"
        } else {
            "Close"
        };
        let action = m.row(m.cursor).map_or("", |row| row.affordance().0);
        let hints = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .h(hints_height)
            .px(t.metrics.gap)
            .border_t_1()
            .border_color(c.border)
            .text_size(t.metrics.text_xs)
            .text_color(c.text_muted)
            .when(count > 0, |d| {
                d.child(div().flex().items_center().child(glyph(ic::UP, 13.)).child(glyph(ic::DOWN, 13.)).child(div().ml(t.metrics.gap_sm).child("Move")))
                    .when(m.row(m.cursor).is_some_and(|row| matches!(row.action, LaunchAction::Choose(_, 1))), |d| d.child("→  Choose scope"))
                    .child(format!("Enter  {action}"))
            })
            .child(format!("Esc  {escape}"));
        let menu = div()
            .id(("add-menu", pane.0))
            .role(Role::Menu)
            .aria_label(format!("Open view · {} · {count} results", m.query))
            .occlude()
            .track_focus(&m.focus)
            .capture_key_down(cx.listener(Self::launcher_key))
            .on_mouse_down_out(cx.listener(|this, _, w, cx| this.dismiss_launcher(w, cx)))
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .w(menu_width)
            .h(bounds.height)
            .pt(px(10.))
            .px(px(16.))
            .pb(px(8.))
            .rounded(t.metrics.radius_lg + px(4.))
            .bg(c.surface)
            .border_1()
            .border_color(c.border_strong)
            .shadow_lg()
            .font(t.ui_font())
            .text_size(t.metrics.text_base)
            .text_color(c.text)
            .child(header)
            .child(prompt)
            .child(
                div()
                    .flex()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .my(px(10.))
                    .gap(px(10.))
                    .child(div().flex_1().min_w_0().h_full().overflow_hidden().child(list)),
            )
            .when(show_hints, |d| d.child(hints));
        div()
            .absolute()
            .child(mlc_ui_theme::backdrop(7, None))
            .child(
                deferred(
                    anchored()
                        .position_mode(gpui::AnchoredPositionMode::Window)
                        .position(gpui::point((viewport.width - menu_width) * 0.5, (viewport.height - bounds.height) * 0.5))
                        .child(menu),
                )
                .priority(8),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;

    fn row(icon: &'static str, label: impl Into<SharedString>, detail: &str, action: LaunchAction) -> Row {
        Row { icon: icon.into(), label: label.into(), detail: detail.into(), hint: SharedString::default(), action }
    }

    #[test]
    fn scope_search_matches_words_in_any_order_and_preserves_row_ids() {
        let rows: Vec<_> = (0..500)
            .map(|i| {
                row(
                    ic::USAGE,
                    format!("Model usage {i}"),
                    if i % 2 == 0 { "Workspace" } else { "Project" },
                    LaunchAction::Open("agents".into(), json!({"id":i})),
                )
            })
            .collect();
        assert_eq!(search(&rows, " project 499 MoDeL "), [499]);
        assert!(search(&rows, "workspace 499").is_empty());
        assert_eq!(search(&rows, " ").len(), 500);

        // Keywords are searchable but not shown.
        let mut chat = row(ic::CHAT, "Chat", "", LaunchAction::Choose("chat".into(), 0));
        chat.hint = "conversation message room".into();
        assert_eq!(search(&[chat], "ROOM"), [0]);
    }

    #[test]
    fn picker_hints_distinguish_open_focus_and_scope_selection() {
        let hint = |kind: &'static str, count| row(ic::CHAT, kind, "", LaunchAction::Choose(kind.into(), count)).affordance();
        assert_eq!(hint("chat", 0), ("Open", Some(ic::PLUS)));
        assert_eq!(hint("chat", 1), ("Focus", None));
        assert_eq!(hint("chat", 2), ("Choose", Some(ic::CHEVRON_RIGHT)));
        assert_eq!(row(ic::TERMINAL, "Terminal", "", LaunchAction::Command(0)).affordance(), ("Open", None));
    }

    #[test]
    fn scope_ignores_widget_local_search_but_not_project() {
        let saved = json!({"category":"a","query":"Table"});
        assert!(matches_target(&saved, &json!({"category":"a"})));
        assert!(!matches_target(&saved, &json!({"category":"b"})));
        assert!(!matches_target(&saved, &Value::Null));
        assert!(!matches_target(&saved, &json!({})));
    }

    gpui::actions!(launcher_test, [ShowTerminal]);

    struct Blank;
    impl crate::Widget for Blank {
        fn kind(&self) -> SharedString {
            "blank".into()
        }
        fn title(&self, _cx: &App) -> SharedString {
            "Blank".into()
        }
    }
    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui::Empty
        }
    }

    #[gpui::test]
    fn root_rows_list_launcher_kinds_then_commands(cx: &mut TestAppContext) {
        cx.update(|cx| {
            mlc_ui_theme::init(cx);
            crate::init(cx);
            let registry = cx.default_global::<WidgetRegistry>();
            for (kind, label) in [("chat", "Chat"), ("sidebar", "Projects"), ("diff", "Diff")] {
                registry.register(kind, label, |_, _, cx| AnyWidget::new(cx.new(|_| Blank)));
            }
            registry
                .set_icon("chat", ic::CHAT)
                .set_traits("chat", crate::KindTraits { keywords: "conversation".into(), ..Default::default() })
                .set_traits("sidebar", crate::KindTraits { hidden_from_launcher: true, frameless: true, ..Default::default() });
            cx.set_global(LauncherCommands(vec![LauncherCommand {
                label: "Terminal".into(),
                icon: ic::TERMINAL.into(),
                keywords: "shell console".into(),
                action: Box::new(ShowTerminal),
            }]));
        });
        let snapshot = LayoutSnapshot::new(crate::TreeSnapshot::tabs(vec![WidgetSnapshot::kind("diff"), WidgetSnapshot::kind("diff")]));
        let (dock, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| Dock::from_snapshot(snapshot, window, cx));
        vcx.run_until_parked();
        let rows = vcx.update(|window, cx| dock.read(cx).widget_choices(window, cx));
        let summary: Vec<_> = rows.iter().map(|r| (r.label.to_string(), r.icon.to_string(), r.detail.clone(), r.action.clone())).collect();
        assert_eq!(
            summary,
            vec![
                ("Chat".into(), ic::CHAT.into(), String::new(), LaunchAction::Choose("chat".into(), 0)),
                ("Diff".into(), ic::LAYOUT.into(), "2 open".into(), LaunchAction::Choose("diff".into(), 2)),
                ("Terminal".into(), ic::TERMINAL.into(), String::new(), LaunchAction::Command(0)),
            ]
        );
        assert_eq!(search(&rows, "console"), [2]);
        assert_eq!(search(&rows, "conversation"), [0]);
    }
}
