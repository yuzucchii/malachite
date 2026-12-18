//! The window titlebar: brand, breadcrumb (project › current room or view),
//! search, quick create and settings. Its own entity: it recomputes its
//! breadcrumb when the store's metadata, the dock or the overlay change and
//! re-renders only when that breadcrumb (or tooltip availability) changed.
//!
//! macOS: native traffic lights over a transparent titlebar (no drawn window
//! buttons); the app owns the titlebar drag, so the bar starts window moves
//! and handles the double click itself. Interactive children stop the mouse
//! down so a click on them never starts a drag.
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, ClickEvent, Context, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    ParentElement as _, Pixels, Point, Render, SharedString, StatefulInteractiveElement as _, Styled as _, WeakEntity, Window,
    WindowControlArea, div, point, px, svg,
};
use mlc_protocol::CategoryId;
use mlc_ui_kit::{Kbd, Tooltip, icons as ic};
use mlc_ui_nav::{NavOverlay, open_palette};
use mlc_ui_state::{AppStore, Surface};
use mlc_ui_theme::{ActiveTheme as _, keys};
use mlc_ui_workspace::Dock;

use super::{MalachiteRoot, settings::Page};

/// Width kept free for the traffic lights (macOS, not fullscreen).
const TRAFFIC_LIGHTS_INSET: f32 = 84.;

/// Where macOS draws the close button (top-left of the traffic lights) for a
/// titlebar `caption` px tall: vertically centered.
pub(crate) fn traffic_light_position(caption: Pixels) -> Point<Pixels> {
    point(px(16.), ((caption - px(16.)) / 2.).max(px(4.)))
}

/// What the titlebar shows.
#[derive(Clone, Debug, Default, PartialEq)]
struct ChromeSnapshot {
    project: Option<(CategoryId, String)>,
    /// What is open: its surface, name, icon glyph and the name of the icon's color (a text channel
    /// may have been given both; the theme turns the name into a color when drawing).
    item: Option<(Surface, String, Option<&'static str>, Option<String>)>,
    /// Tooltips only while nothing modal is open (they would cover it).
    tips: bool,
}

pub(super) struct TitleBar {
    root: WeakEntity<MalachiteRoot>,
    store: Entity<AppStore>,
    dock: Entity<Dock>,
    overlay: Entity<NavOverlay>,
    snapshot: ChromeSnapshot,
    /// The store data the breadcrumb depends on, last seen.
    store_key: (u64, Option<mlc_protocol::Room>, Option<CategoryId>),
    _subs: Vec<gpui::Subscription>,
}

impl TitleBar {
    pub(super) fn new(
        root: WeakEntity<MalachiteRoot>,
        store: Entity<AppStore>,
        dock: Entity<Dock>,
        overlay: Entity<NavOverlay>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subs = vec![
            // Names live in the metadata and the selection; streamed messages
            // don't change the breadcrumb.
            cx.observe(&store, |this: &mut Self, store, cx| {
                let key = Self::store_key(store.read(cx));
                if key != this.store_key {
                    this.store_key = key;
                    this.refresh(cx);
                }
            }),
            cx.observe(&dock, |this: &mut Self, _, cx| this.refresh(cx)),
            cx.observe(&overlay, |this: &mut Self, _, cx| this.refresh(cx)),
        ];
        let store_key = Self::store_key(store.read(cx));
        let mut this = TitleBar { root, store, dock, overlay, snapshot: ChromeSnapshot::default(), store_key, _subs: subs };
        // The root is still being built: it has nothing modal open yet.
        this.snapshot = this.compute(true, cx);
        this
    }

    fn store_key(s: &AppStore) -> (u64, Option<mlc_protocol::Room>, Option<CategoryId>) {
        (s.meta_revision, s.selected_room, s.selected_category)
    }

    /// Recompute what is shown; notify only when it changed.
    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        let root_idle = self.root.upgrade().is_some_and(|r| {
            let r = r.read(cx);
            r.popup.is_none() && r.settings.is_none() && r.clone_dialog.is_none()
        });
        let next = self.compute(root_idle, cx);
        if next != self.snapshot {
            self.snapshot = next;
            cx.notify();
        }
    }

    fn compute(&self, root_idle: bool, cx: &App) -> ChromeSnapshot {
        let store = self.store.read(cx);
        let dock = self.dock.read(cx);
        let tips = root_idle && !self.overlay.read(cx).is_open() && !dock.launcher_is_open();
        let active = dock.active_widget();
        let kind = active.as_ref().map(|w| w.kind(cx)).unwrap_or_default();
        let mut project_id = store.selected_category;
        let mut item = None;
        match active.as_ref() {
            Some(w) if kind.as_ref() == "forum" => {
                let forum = w.downcast::<mlc_ui_nav::ForumWidget>().and_then(|f| f.read(cx).forum(cx)).and_then(|id| store.channel(id));
                item = Some(match forum {
                    Some(ch) => {
                        project_id = Some(ch.category);
                        (Surface::Forum(ch.id), ch.name.clone(), Some(ic::FORUM), None)
                    }
                    None => (Surface::Workspace, "Forum".to_string(), Some(ic::FORUM), None),
                });
            }
            Some(w) if matches!(kind.as_ref(), "agents" | "diff" | "symbols" | "files" | "orchestration") => {
                let state = w.save_state(cx);
                let all = state.get("scope").and_then(|v| v.as_str()) == Some("all");
                project_id = if all {
                    None
                } else {
                    state.get("category").and_then(|v| v.as_str()?.parse().ok()).or(project_id)
                };
                let title = w.title(cx);
                let base = title.split(" · ").next().unwrap_or_default();
                let name = if all { format!("{base} · All projects") } else { base.to_string() };
                item = Some((Surface::Workspace, name, None, None));
            }
            Some(w) if !matches!(kind.as_ref(), "chat" | "sidebar") => {
                project_id = None;
                item = Some((Surface::Workspace, w.title(cx).to_string(), None, None));
            }
            _ => {
                let room = active
                    .as_ref()
                    .and_then(|w| w.downcast::<mlc_ui_chat::ChatWidget>())
                    .and_then(|chat| chat.read(cx).room())
                    .or(store.selected_room);
                if let Some(room) = room {
                    project_id = store.category_of_room(room).or(project_id);
                    let title = store.room_title(room);
                    item = Some(if room.thread.is_none() {
                        let channel = store.channel(room.channel);
                        let icon = ic::channel_icon(channel.and_then(|c| c.icon.as_deref()));
                        let name = title.strip_prefix('#').unwrap_or(&title).to_owned();
                        (Surface::Room(room), name, Some(icon), channel.and_then(|c| c.icon_color.clone()))
                    } else {
                        (Surface::Room(room), title, Some(ic::CHAT), None)
                    });
                }
            }
        }
        let project = project_id.and_then(|id| store.category(id)).map(|p| (p.id, p.name.clone()));
        ChromeSnapshot { project, item, tips }
    }

    fn with_root(&self, cx: &mut App, f: impl FnOnce(&mut MalachiteRoot, &mut Context<MalachiteRoot>)) {
        if let Some(root) = self.root.upgrade() {
            root.update(cx, f);
        }
    }
}

/// A mouse down that must not start a window drag.
fn keep_down(_: &MouseDownEvent, _: &mut Window, cx: &mut App) {
    cx.stop_propagation();
}

impl Render for TitleBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = t.colors.clone();
        let zoom = self.root.upgrade().map(|r| r.read(cx).appearance.zoom.max(0) as f32).unwrap_or(0.);
        let width = window.viewport_size().width;
        let wide = width >= px(1220. + zoom * 45.);
        let compact = width < px(1090. + zoom * 45.);
        let inset = if cfg!(target_os = "macos") && !window.is_fullscreen() { TRAFFIC_LIGHTS_INSET } else { 12. };
        let tips = self.snapshot.tips;
        let control = t.metrics.control_height();

        let breadcrumb = |id: &'static str,
                          title: String,
                          surface: Surface,
                          symbol: Option<&'static str>,
                          tint: Option<Hsla>,
                          cx: &mut Context<Self>| {
            let is_project = matches!(surface, Surface::Project(_));
            let right = surface.clone();
            let hint = format!("{} · {}", title, if is_project { "Project actions" } else { "Search workspace" });
            div()
                .id(id)
                .role(gpui::Role::Button)
                .aria_label(SharedString::from(hint.clone()))
                .when(tips, |d| d.tooltip(Tooltip::text(hint)))
                .focusable()
                .tab_stop(true)
                .h(control)
                .flex()
                .items_center()
                .min_w_0()
                .gap(px(6.))
                .px(px(7.))
                .rounded(px(7.))
                .cursor_pointer()
                .text_color(if is_project { c.text_muted } else { c.text })
                .font_weight(if is_project { FontWeight::NORMAL } else { FontWeight::MEDIUM })
                .hover(|d| d.bg(c.hover).text_color(c.text))
                .focus_visible(|d| d.bg(c.selected).text_color(c.text))
                .when_some(symbol, |d, glyph| {
                    d.child(div().flex_none().text_size(px(15.)).text_color(tint.unwrap_or(c.text_faint)).child(glyph))
                })
                .child(div().min_w_0().truncate().child(title))
                .on_mouse_down(MouseButton::Left, keep_down)
                .on_click(cx.listener(move |this, e: &ClickEvent, w, cx| {
                    if is_project {
                        let anchor = point(e.position().x, cx.theme().metrics.caption_height() + px(3.));
                        let surface = surface.clone();
                        this.with_root(cx, |r, cx| r.popup(surface, anchor, w, cx));
                    } else {
                        open_palette(cx)
                    }
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, e: &MouseDownEvent, w, cx| {
                        cx.stop_propagation();
                        let (target, position) = (right.clone(), e.position);
                        this.with_root(cx, |r, cx| r.popup(target, position, w, cx));
                    }),
                )
        };

        let project = self.snapshot.project.clone();
        let item = self.snapshot.item.clone();
        let mut location = div().flex().items_center().min_w_0().gap(px(1.));
        if project.is_some() || item.is_some() {
            location = location.child(div().flex_none().w(px(1.)).h(px(16.)).mx(px(6.)).bg(c.border_strong));
        }
        if let Some((id, name)) = project {
            location = location.child(
                breadcrumb("path-project", name, Surface::Project(id), Some(ic::FOLDER), None, cx)
                    .max_w(px(if wide { 196. } else { 138. })),
            );
            if item.is_some() {
                location = location.child(div().flex_none().text_size(px(11.)).text_color(c.text_faint).child(ic::CHEVRON_RIGHT));
            }
        }
        if let Some((surface, name, glyph, color)) = item {
            let tint = t.channel_color(color.as_deref());
            location = location.child(breadcrumb("path-item", name, surface, glyph, tint, cx).max_w(px(if wide { 300. } else { 205. })));
        }

        let search_key = keys::label("secondary-k");
        div()
            .id("titlebar")
            .role(gpui::Role::TitleBar)
            .aria_label("Malachite")
            .size_full()
            .flex()
            .items_center()
            .pl(px(inset))
            .pr(px(12.))
            .gap(px(if compact { 4. } else { 8. }))
            .text_size(t.metrics.text_sm)
            .text_color(c.text_muted)
            // The app owns the titlebar drag on macOS (elsewhere the spacer is a
            // drag area and the bar draws its own window buttons).
            .when(cfg!(target_os = "macos"), |bar| {
                bar.on_mouse_down(MouseButton::Left, |ev: &MouseDownEvent, window, _| {
                    if ev.click_count >= 2 {
                        window.titlebar_double_click();
                    } else {
                        window.start_window_move();
                    }
                })
            })
            .child(
                div()
                    .id("brand-home")
                    .role(gpui::Role::Button)
                    .aria_label("Malachite · Open projects")
                    .focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .px(px(5.))
                    .h(control)
                    .rounded(px(8.))
                    .hover(|s| s.bg(c.hover))
                    .focus_visible(|s| s.bg(c.selected))
                    .when(tips, |d| d.tooltip(Tooltip::text("Projects")))
                    .child(svg().path("mark.svg").size(px(23.)).text_color(c.accent))
                    .when(!compact, |d| {
                        d.child(
                            div().text_color(c.text).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_base + px(1.)).child("malachite"),
                        )
                    })
                    .on_mouse_down(MouseButton::Left, keep_down)
                    .on_click(cx.listener(|this, _, w, cx| this.with_root(cx, |r, cx| r.reveal_kind("sidebar", w, cx)))),
            )
            .child(location)
            .child(
                div()
                    .id("titlebar-drag")
                    .h_full()
                    .flex_1()
                    .min_w(px(62.))
                    .when(!cfg!(target_os = "macos"), |d| d.window_control_area(WindowControlArea::Drag)),
            )
            .child(
                div()
                    .id("workspace-search")
                    .role(gpui::Role::Button)
                    .aria_label("Search workspace")
                    .focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .h(control)
                    .bg(c.hover)
                    .px(px(10.))
                    .rounded(px(11.))
                    .hover(|s| s.bg(c.selected))
                    .focus_visible(|s| s.border_1().border_color(c.accent))
                    .child(div().text_size(px(16.)).child(ic::SEARCH))
                    .when(!compact, |d| d.child("Search").child(Kbd::new(search_key.clone())))
                    .when(tips, |d| d.tooltip(Tooltip::with_meta("Search workspace", search_key.clone())))
                    .on_mouse_down(MouseButton::Left, keep_down)
                    .on_click(|_, _, cx| open_palette(cx)),
            )
            .child(
                div()
                    .id("create-quick")
                    .focusable()
                    .tab_stop(true)
                    .role(gpui::Role::Button)
                    .aria_label("Quick create")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .h(control)
                    .rounded(px(10.))
                    .bg(c.hover)
                    .text_color(c.text)
                    .cursor_pointer()
                    .hover(|d| d.bg(c.selected))
                    .focus_visible(|d| d.bg(c.selected))
                    .child(div().text_size(px(16.)).child(ic::PLUS))
                    .when(!compact, |d| d.child("Create"))
                    .when(tips, |d| d.tooltip(Tooltip::with_meta("Create", keys::label("secondary-shift-p"))))
                    .on_mouse_down(MouseButton::Left, keep_down)
                    .on_click(cx.listener(|this, ev: &ClickEvent, w, cx| {
                        let position = ev.position();
                        this.with_root(cx, |r, cx| r.popup(Surface::Create, position, w, cx))
                    })),
            )
            .child(
                div()
                    .id("settings-quick")
                    .focusable()
                    .tab_stop(true)
                    .role(gpui::Role::Button)
                    .aria_label("Settings")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(control)
                    .rounded_full()
                    .text_size(px(17.))
                    .cursor_pointer()
                    .hover(|d| d.bg(c.hover))
                    .focus_visible(|d| d.bg(c.selected))
                    .child(ic::GEAR)
                    .when(tips, |d| d.tooltip(Tooltip::with_meta("Settings", keys::label("secondary-,"))))
                    .on_mouse_down(MouseButton::Left, keep_down)
                    .on_click(cx.listener(|this, _, w, cx| this.with_root(cx, |r, cx| r.open_settings(Page::Layout, w, cx)))),
            )
            .when(!cfg!(target_os = "macos"), |bar| bar.child(window_buttons(window, &c)))
    }
}

/// Minimize / maximize / close for platforms without native titlebar buttons.
fn window_buttons(window: &Window, c: &mlc_ui_theme::Colors) -> impl IntoElement {
    let maximized = window.is_maximized();
    let mut controls = div().flex().h_full().ml(px(4.)).mr(px(-12.));
    for (idx, (area, icon, name)) in [
        (WindowControlArea::Min, ic::MINUS, "Minimize"),
        (WindowControlArea::Max, if maximized { ic::COPY } else { ic::BOX }, if maximized { "Restore" } else { "Maximize" }),
        (WindowControlArea::Close, ic::CLOSE, "Close"),
    ]
    .into_iter()
    .enumerate()
    {
        let hover = if idx == 2 { c.danger } else { c.hover };
        controls = controls.child(
            div()
                .id(("caption", idx))
                .occlude()
                .role(gpui::Role::Button)
                .aria_label(name)
                .window_control_area(area)
                .w(px(45.))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(15.))
                .text_color(c.text)
                .hover(move |d| d.bg(hover))
                .child(icon),
        );
    }
    controls
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn traffic_lights_center_in_the_caption() {
        assert_eq!(traffic_light_position(px(52.)), point(px(16.), px(18.)));
        assert_eq!(traffic_light_position(px(10.)).y, px(4.));
    }
}
