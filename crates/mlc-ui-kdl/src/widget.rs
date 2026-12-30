//! `KdlWidget`: one widget kind `kdl:<stem>`, interpreted from the library's
//! last good AST against the AppStore snapshot.
//!
//! Memoization: the widget keeps the file version and snapshot hash it last
//! resolved against; the resolved tree (and so the element tree) is rebuilt
//! and the view notified only when one of them changes.

use std::rc::Rc;
use std::cell::Cell;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, FontWeight, Global, Hsla, Pixels, SharedString, Subscription, Task,
    WeakEntity, Window, div, px, rgba,
};
use mlc_protocol::subzero::ProcState;
use mlc_ui_kit::panel::INSET;
use mlc_ui_kit::{Badge, Button, ButtonSize, ButtonVariant, Divider, DotStatus, ScrollExt, StatusDot, Tooltip};
use mlc_ui_state::AppStore;
use mlc_ui_theme::{ActiveTheme, Theme};
use mlc_ui_workspace::{Widget, WidgetRegistry};

use crate::action::Action;
use crate::ast::{Align, Justify, Len, TextSize, Variant, Weight, WidgetDoc, parse_hex};
use crate::library::{KdlLibrary, icon_of, kind_of};
use crate::resolve::{RNode, RStyle, Resolved, resolve};

/// Dispatched (on the focused element) by `open_widget <kind>` when no
/// handler was installed with [`set_open_widget_handler`]. The app's root view
/// can handle it with `.on_action(|a: &OpenWidget, window, cx| …)`.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = kdl, no_json)]
pub struct OpenWidget {
    pub kind: String,
}

type OpenHandler = Rc<dyn Fn(&str, &mut Window, &mut App)>;

struct OpenWidgetHandler(OpenHandler);
impl Global for OpenWidgetHandler {}

/// Install how `open_widget <kind>` opens a widget (typically: open or
/// activate `kind` in the main window's dock). Replaces any previous handler.
pub fn set_open_widget_handler(cx: &mut App, f: impl Fn(&str, &mut Window, &mut App) + 'static) {
    cx.set_global(OpenWidgetHandler(Rc::new(f)));
}

pub struct KdlWidget {
    stem: String,
    kind: SharedString,
    library: Entity<KdlLibrary>,
    store: Entity<AppStore>,
    file_version: u64,
    snap_hash: Option<u64>,
    doc: Option<Rc<WidgetDoc>>,
    error: Option<String>,
    removed: bool,
    missing: bool,
    resolved: Option<Rc<Resolved>>,
    action_error: Option<String>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl KdlWidget {
    /// Widget for `widgets/<stem>.kdl`. Needs the library ([`crate::register`])
    /// and the global `AppStore`.
    pub fn new(stem: String, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let library = match KdlLibrary::try_global(cx) {
            Some(l) => l,
            None => {
                let dir = mlc_protocol::paths::ui_widgets_dir();
                cx.new(|cx| KdlLibrary::new(dir, false, cx))
            }
        };
        let store = AppStore::global(cx);
        let subs = vec![
            cx.observe(&library, |this, _, cx| this.refresh(cx)),
            cx.observe(&store, |this, _, cx| this.refresh(cx)),
        ];
        let mut this = Self {
            kind: kind_of(&stem).into(),
            stem,
            library,
            store,
            file_version: 0,
            snap_hash: None,
            doc: None,
            error: None,
            removed: false,
            missing: false,
            resolved: None,
            action_error: None,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        this.refresh(cx);
        this
    }

    pub fn stem(&self) -> &str { &self.stem }

    /// The current parse/read error of the file, if any.
    pub fn error(&self) -> Option<&str> { self.error.as_deref() }

    /// The file was deleted.
    pub fn is_removed(&self) -> bool { self.removed || self.missing }

    /// The resolved tree being rendered (None before the first good parse).
    pub fn resolved(&self) -> Option<&Resolved> { self.resolved.as_deref() }

    /// Error of the last action run from this widget.
    pub fn action_error(&self) -> Option<&str> { self.action_error.as_deref() }

    /// Pick up file and snapshot changes; re-resolves and notifies only on change.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        let mut doc_changed = false;
        match self.library.read(cx).file(&self.stem) {
            Some(f) => {
                if f.version != self.file_version || self.missing {
                    self.file_version = f.version;
                    self.missing = false;
                    if self.removed != f.removed || self.error != f.error {
                        changed = true;
                    }
                    self.removed = f.removed;
                    self.error = f.error.clone();
                    let same_doc = match (&self.doc, &f.doc) {
                        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                        (None, None) => true,
                        _ => false,
                    };
                    if !same_doc {
                        self.doc = f.doc.clone();
                        doc_changed = true;
                    }
                }
            }
            None => {
                if !self.missing {
                    self.missing = true;
                    changed = true;
                }
            }
        }
        let Some(doc) = self.doc.clone() else {
            if changed {
                cx.notify();
            }
            return;
        };
        let (snapshot, hash) = self.library.read(cx).snapshot(&self.store, cx);
        if doc_changed || self.snap_hash != Some(hash) || self.resolved.is_none() {
            self.snap_hash = Some(hash);
            let next = resolve(&doc, &snapshot);
            if self.resolved.as_deref() != Some(&next) {
                self.resolved = Some(Rc::new(next));
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn set_action_result(&mut self, r: Result<(), String>, cx: &mut Context<Self>) {
        let next = r.err();
        if next != self.action_error {
            self.action_error = next;
            cx.notify();
        }
    }

    fn track<T: 'static>(&mut self, label: &'static str, task: Task<Result<T, String>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let r = task.await.map(|_| ()).map_err(|e| format!("{label} failed: {e}"));
            this.update(cx, |w, cx| w.set_action_result(r, cx)).ok();
        })
        .detach();
    }

    fn live_key(&self, pid: u32, cx: &App) -> Option<mlc_protocol::subzero::ProcKey> {
        self.store
            .read(cx)
            .subzero
            .procs
            .values()
            .filter(|p| p.key.pid == pid && !matches!(p.state, ProcState::Exited { .. }))
            .max_by_key(|p| p.key.start_us)
            .map(|p| p.key)
    }

    /// Run a bound action against the AppStore (the button click path).
    pub fn run_action(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        match action {
            Action::SelectRoom(room) => {
                store.update(cx, |s, cx| s.select_room(Some(room), cx));
                self.set_action_result(Ok(()), cx);
            }
            Action::SendMessage(text) => {
                let Some(room) = store.read(cx).selected_room else {
                    return self.set_action_result(Err("send_message: no room is selected".into()), cx);
                };
                let t = store.update(cx, |s, cx| s.send_message(room, text, cx));
                self.track("send_message", t, cx);
            }
            Action::StopAgent(id) => {
                let t = store.update(cx, |s, cx| s.stop_agent(id, cx));
                self.track("stop_agent", t, cx);
            }
            Action::OpenWidget(kind) => {
                let known = cx.try_global::<WidgetRegistry>().is_some_and(|r| r.contains(&kind));
                if !known {
                    return self.set_action_result(Err(format!("open_widget: unknown widget kind `{kind}`")), cx);
                }
                if let Some(h) = cx.try_global::<OpenWidgetHandler>().map(|h| h.0.clone()) {
                    h(&kind, window, cx);
                    self.set_action_result(Ok(()), cx);
                } else {
                    let a = OpenWidget { kind };
                    if window.is_action_available(&a, cx) {
                        window.dispatch_action(Box::new(a), cx);
                        self.set_action_result(Ok(()), cx);
                    } else {
                        self.set_action_result(Err("open_widget: this app cannot open widgets from KDL".into()), cx);
                    }
                }
            }
            Action::SzKill(pid) | Action::SzAck(pid) | Action::SzExtend(pid, _) => {
                let Some(key) = self.live_key(pid, cx) else {
                    return self.set_action_result(Err(format!("no supervised process with pid {pid}")), cx);
                };
                match action {
                    Action::SzKill(_) => {
                        let t = store.update(cx, |s, cx| s.sz_kill(key, cx));
                        self.track("sz_kill", t, cx);
                    }
                    Action::SzAck(_) => {
                        let t = store.update(cx, |s, cx| s.sz_ack(key, cx));
                        self.track("sz_ack", t, cx);
                    }
                    Action::SzExtend(_, by) => {
                        let t = store.update(cx, |s, cx| s.sz_extend(key, by, cx));
                        self.track("sz_extend", t, cx);
                    }
                    _ => {}
                }
            }
        }
    }
}

impl Widget for KdlWidget {
    fn kind(&self) -> SharedString { self.kind.clone() }

    fn title(&self, _cx: &App) -> SharedString {
        match self.resolved.as_ref().and_then(|r| r.title.clone()) {
            Some(t) => t.into(),
            None => self.stem.clone().into(),
        }
    }

    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icon_of(self.doc.as_deref()).into()) }

    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }
}

// ───────────────────────────── rendering ─────────────────────────────

/// Theme color for a token, state name or `#hex`.
pub fn theme_color(name: &str, t: &Theme) -> Option<Hsla> {
    let c = &t.colors;
    let state = match name {
        "thinking" | "running_tool" | "running" => Some(c.status_busy),
        "awaiting_permission" | "deprioritized" | "candidate" | "connecting" => Some(c.status_waiting),
        "failed" | "overdue" | "bad" | "disconnected" => Some(c.status_error),
        "stopped" | "finished" | "exited" | "offline" | "terminating" => Some(c.text_faint),
        "online" | "connected" | "good" => Some(c.success),
        _ => None,
    };
    if state.is_some() {
        return state;
    }
    let token = name.replace('_', "-");
    Some(match token.as_str() {
        "text" => c.text,
        "muted" => c.text_muted,
        "faint" => c.text_faint,
        "accent" => c.accent,
        "accent-hover" => c.accent_hover,
        "accent-text" => c.accent_text,
        "accent-subtle" => c.accent_subtle,
        "success" => c.success,
        "warning" => c.warning,
        "danger" => c.danger,
        "info" => c.info,
        "background" => c.background,
        "surface" => c.surface,
        "elevated" => c.elevated,
        "sidebar" => c.sidebar,
        "border" => c.border,
        "border-strong" => c.border_strong,
        "selected" => c.selected,
        "hover" => c.hover,
        "code" => c.code_bg,
        "code-text" => c.code_text,
        "added" => c.diff_added_text,
        "removed" => c.diff_removed_text,
        "scrollbar" => c.scrollbar,
        "idle" => c.status_idle,
        "busy" => c.status_busy,
        "waiting" => c.status_waiting,
        "error" => c.status_error,
        _ => return parse_hex(name).map(|h| rgba(h).into()),
    })
}

fn len(l: Len, t: &Theme) -> Pixels {
    match l {
        Len::Px(p) => px(p),
        Len::Xs => t.metrics.gap_xs,
        Len::Sm => t.metrics.gap_sm,
        Len::Md => t.metrics.gap,
        Len::Lg => t.metrics.gap_lg,
    }
}

fn text_size(s: TextSize, t: &Theme) -> Pixels {
    match s {
        TextSize::Xs => t.metrics.text_xs,
        TextSize::Sm => t.metrics.text_sm,
        TextSize::Base => t.metrics.text_base,
        TextSize::Lg => t.metrics.text_lg,
        TextSize::Xl => t.metrics.text_xl,
        TextSize::Px(p) => px(p),
    }
}

/// Styles every node kind shares (colors, size, padding, grow, fixed size, text).
fn base<E: Styled>(mut el: E, s: &RStyle, t: &Theme) -> E {
    if let Some(c) = s.color.as_deref().and_then(|c| theme_color(c, t)) {
        el = el.text_color(c);
    }
    if let Some(c) = s.bg.as_deref().and_then(|c| theme_color(c, t)) {
        el = el.bg(c);
    }
    if let Some(c) = s.border.as_deref().and_then(|c| theme_color(c, t)) {
        el = el.border_1().border_color(c);
    }
    if s.rounded {
        el = el.rounded(t.metrics.radius);
    }
    if let Some(p) = s.padding {
        el = el.p(len(p, t));
    }
    if s.grow {
        el = el.flex_1().min_w_0().min_h_0();
    }
    if let Some(w) = s.width {
        el = el.w(px(w)).flex_none();
    }
    if let Some(h) = s.height {
        el = el.h(px(h));
        if s.scroll {
            // What scrolls may shrink to nothing: in a widget with more below it than fits, the box would.
            el = el.min_h(px(h));
        }
    }
    if let Some(sz) = s.size {
        el = el.text_size(text_size(sz, t));
    }
    if let Some(w) = s.weight {
        el = el.font_weight(match w {
            Weight::Normal => FontWeight::NORMAL,
            Weight::Medium => FontWeight::MEDIUM,
            Weight::Semibold => FontWeight::SEMIBOLD,
            Weight::Bold => FontWeight::BOLD,
        });
    }
    if s.mono {
        el = el.font_family(t.fonts.mono.clone());
    }
    if s.truncate {
        el = el.truncate().min_w_0();
    }
    el
}

struct RenderCx<'a> {
    t: &'a Theme,
    widget: WeakEntity<KdlWidget>,
    /// Unique per widget instance, for element ids.
    uid: u64,
    /// The next column rendered is the root one and gets the standard panel insets
    /// (the `widget` node set no `padding`). Taken by the first column.
    root_inset: Cell<bool>,
}

impl RenderCx<'_> {
    /// The element id of a node that scrolls or has a tooltip, the same for as long as the file is (see [`RStyle::key`]).
    fn id(&self, what: &str, style: &RStyle) -> SharedString {
        SharedString::from(format!("kdl-{what}-{}-{}", self.uid, style.key.as_deref().unwrap_or_default()))
    }
}

fn render_node(n: &RNode, r: &RenderCx<'_>) -> AnyElement {
    let t = r.t;
    match n {
        RNode::Col { style, children } | RNode::Row { style, children } => {
            let is_row = matches!(n, RNode::Row { .. });
            let mut el = div().flex();
            el = if is_row { el.flex_row().items_center().gap(t.metrics.gap) } else { el.flex_col().gap(t.metrics.gap_sm) };
            if let Some(g) = style.gap {
                el = el.gap(len(g, t));
            }
            if let Some(a) = style.align {
                el = match a {
                    Align::Start => el.items_start(),
                    Align::Center => el.items_center(),
                    Align::End => el.items_end(),
                    Align::Stretch => el.items_stretch(),
                };
            }
            if let Some(j) = style.justify {
                el = match j {
                    Justify::Start => el.justify_start(),
                    Justify::Center => el.justify_center(),
                    Justify::End => el.justify_end(),
                    Justify::Between => el.justify_between(),
                };
            }
            if style.wrap {
                el = el.flex_wrap();
            }
            el = base(el, style, t);
            if r.root_inset.take() {
                // Inside the scrolled box, so content scrolls to the pane's edge.
                el = el.px(px(INSET)).pt(px(4.)).pb(px(INSET));
            }
            el = el.children(children.iter().map(|c| render_node(c, r)));
            match (&style.tooltip, style.scroll) {
                (None, false) => el.into_any_element(),
                (tip, scroll) => {
                    let mut el = el.scroll_axes(r.id("box", style), false, scroll);
                    if let Some(tip) = tip {
                        el = el.tooltip(Tooltip::text(tip.clone()));
                    }
                    el.into_any_element()
                }
            }
        }
        RNode::Text { style, text } => {
            let el = base(div().min_w_0(), style, t).child(text.clone());
            match &style.tooltip {
                Some(tip) => el
                    .id(r.id("text", style))
                    .tooltip(Tooltip::text(tip.clone()))
                    .into_any_element(),
                None => el.into_any_element(),
            }
        }
        RNode::Badge { style, text } => {
            let mut b = Badge::new(text.clone());
            if let Some(c) = style.color.as_deref().and_then(|c| theme_color(c, t)) {
                b = b.color(c);
            }
            b.into_any_element()
        }
        RNode::Dot { style, color } => {
            let c = color.as_deref().and_then(|c| theme_color(c, t)).unwrap_or(t.colors.status_idle);
            let busy = matches!(color.as_deref(), Some("thinking" | "running_tool"));
            let mut d = StatusDot::new(DotStatus::Custom(c)).pulse(busy);
            if let Some(w) = style.width {
                d = d.size(px(w.clamp(2.0, 64.0)));
            }
            match &style.tooltip {
                Some(tip) => div()
                    .id(r.id("dot", style))
                    .flex_none()
                    .tooltip(Tooltip::text(tip.clone()))
                    .child(d)
                    .into_any_element(),
                None => d.into_any_element(),
            }
        }
        RNode::Button { id, style, label, variant, action } => {
            let variant = match variant {
                Variant::Primary => ButtonVariant::Primary,
                Variant::Subtle => ButtonVariant::Subtle,
                Variant::Ghost => ButtonVariant::Ghost,
                Variant::Danger => ButtonVariant::Danger,
                Variant::Outline => ButtonVariant::Outline,
            };
            let mut b = Button::new((SharedString::from(format!("kdl-btn-{}", r.uid)), *id), label.clone())
                .variant(variant)
                .size(ButtonSize::Sm);
            match action {
                Ok(a) => {
                    if let Some(tip) = &style.tooltip {
                        b = b.tooltip(tip.clone());
                    }
                    let a = a.clone();
                    let weak = r.widget.clone();
                    b = b.on_click(move |_, window, cx| {
                        let a = a.clone();
                        weak.update(cx, |w, cx| w.run_action(a, window, cx)).ok();
                    });
                }
                Err(e) => b = b.disabled(true).tooltip(e.clone()),
            }
            let n = *id;
            let mut wrap = div().flex_none().debug_selector(move || format!("kdl-btn-{n}"));
            if style.grow {
                wrap = wrap.flex_1();
                b = b.full_width();
            }
            if let Some(w) = style.width {
                wrap = wrap.w(px(w));
                b = b.full_width();
            }
            wrap.child(b).into_any_element()
        }
        RNode::Divider { style } => {
            let mut d = Divider::horizontal();
            if let Some(c) = style.color.as_deref().and_then(|c| theme_color(c, t)) {
                d = d.color(c);
            }
            d.into_any_element()
        }
        RNode::Spacer { style } => match style.width {
            Some(w) => div().flex_none().size(px(w)).into_any_element(),
            None => div().flex_1().into_any_element(),
        },
    }
}

fn notice(text: String, color: Hsla, bg: Hsla, t: &Theme, selector: &'static str) -> AnyElement {
    div()
        .debug_selector(move || selector.into())
        .flex_none()
        .px(t.metrics.gap)
        .py(t.metrics.gap_sm)
        .rounded(t.metrics.radius_sm)
        .bg(bg)
        .text_color(color)
        .text_size(t.metrics.text_sm)
        .child(text)
        .into_any_element()
}

impl Render for KdlWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let uid = cx.entity_id().as_u64();
        let mut notices = Vec::new();
        if self.missing || self.removed {
            notices.push(notice(
                format!("widgets/{}.kdl was deleted. Close this view, or put the file back and it shows again.", self.stem),
                c.text_muted,
                c.surface,
                &t,
                "kdl-removed",
            ));
        }
        if let Some(e) = &self.error {
            let text = if self.doc.is_some() {
                format!("widgets/{}.kdl: {e}. This is the last version that worked; the view follows when the file is saved again.", self.stem)
            } else {
                format!("widgets/{}.kdl: {e}. The view shows when the file is corrected and saved.", self.stem)
            };
            notices.push(notice(text, c.danger, c.danger.opacity(0.12), &t, "kdl-error"));
        }
        if let Some(e) = &self.action_error {
            notices.push(notice(e.clone(), c.warning, c.warning.opacity(0.12), &t, "kdl-action-error"));
        }
        // Notices sit on the pane's insets, above the body.
        let strip = |children: Vec<AnyElement>| {
            div().flex().flex_none().flex_col().gap(t.metrics.gap_sm).px(px(INSET)).children(children)
        };
        let mut root = div()
            .id(SharedString::from(format!("kdl-widget-{uid}")))
            .key_context("KdlWidget")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .gap(t.metrics.gap_sm)
            .font(t.ui_font())
            .text_color(c.text)
            .text_size(t.metrics.text_base);
        if !notices.is_empty() {
            root = root.pt(px(4.)).child(strip(notices));
        }
        if let Some(res) = self.resolved.clone()
            && !(self.removed || self.missing)
        {
            let inset = self.doc.as_ref().is_none_or(|d| d.style.padding.is_none());
            let rcx = RenderCx {
                t: &t,
                widget: cx.entity().downgrade(),
                uid,
                root_inset: Cell::new(inset),
            };
            root = root.child(render_node(&res.root, &rcx));
            if res.truncated {
                root = root.pb(t.metrics.gap).child(strip(vec![notice(
                    format!("Only the first {} parts of this widget are shown. Show fewer rows in its file.", crate::resolve::MAX_NODES),
                    c.text_muted,
                    c.surface,
                    &t,
                    "kdl-truncated",
                )]));
            }
        }
        root
    }
}
