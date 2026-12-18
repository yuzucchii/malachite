//! Manual demo of the nav widgets on mock data:
//! `cargo run -p mlc-ui-nav --example nav_demo`
//!
//! Sidebar | Forum | Agents side by side. Try the project search, filters,
//! pins and drag reorder, ⌘K (palette, with `#`, `@`, `>` and `!` scopes),
//! ⌘N (new agent) and the project + menus. The app draws the real right-click
//! menus; here a right-click on a project, channel, forum, post or agent
//! opens its rename dialog (the store-routed rename path).

use gpui::prelude::*;
use gpui::{App, Bounds, Context, Entity, Window, WindowBounds, WindowOptions, div, px, size};
use mlc_ui_nav::{AgentsWidget, DialogRequest, ForumWidget, NavOverlay, SidebarWidget};
use mlc_ui_state::{AppStore, ContextMenu, MockSource, Surface};
use mlc_ui_theme::ActiveTheme;
use serde_json::Value;
use std::rc::Rc;
use std::sync::Arc;

struct Demo {
    sidebar: Entity<SidebarWidget>,
    forum: Entity<ForumWidget>,
    agents: Entity<AgentsWidget>,
    overlay: Entity<NavOverlay>,
}

impl Demo {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            sidebar: cx.new(|cx| SidebarWidget::new(Value::Null, window, cx)),
            forum: cx.new(|cx| ForumWidget::new(Value::Null, window, cx)),
            agents: cx.new(|cx| AgentsWidget::new(Value::Null, window, cx)),
            overlay: mlc_ui_nav::overlay(cx),
        }
    }
}

impl Render for Demo {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        div()
            .size_full()
            .flex()
            .font(t.ui_font())
            .text_color(t.colors.text)
            .bg(t.colors.background)
            .child(div().w(px(280.)).h_full().border_r_1().border_color(t.colors.border).child(self.sidebar.clone()))
            .child(div().flex_1().h_full().child(self.forum.clone()))
            .child(div().w(px(380.)).h_full().border_l_1().border_color(t.colors.border).child(self.agents.clone()))
            .child(self.overlay.clone())
    }
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        AppStore::init(Arc::new(MockSource::new()), cx);
        mlc_ui_nav::register(cx);
        cx.set_global(ContextMenu(Rc::new(|target: Surface, _, _, cx: &mut App| {
            let renamable = matches!(target, Surface::Agent(_)) || AppStore::global(cx).read(cx).can_rename(&target);
            if renamable {
                mlc_ui_nav::open_dialog(DialogRequest::Rename(target), cx);
            }
        })));
        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        cx.open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, |window, cx| {
            cx.new(|cx| Demo::new(window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
