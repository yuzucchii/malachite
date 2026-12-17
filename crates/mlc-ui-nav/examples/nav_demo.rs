//! Manual demo of the nav widgets on mock data:
//! `cargo run -p mlc-ui-nav --example nav_demo`
//!
//! Sidebar | Forum | Agents side by side. Try ⌘K (palette), ⌘N (new agent),
//! the project + menus, right-clicking channels and the account chips.

use gpui::prelude::*;
use gpui::{App, Bounds, Context, Entity, Window, WindowBounds, WindowOptions, div, px, size};
use mlc_ui_nav::{AgentsWidget, ForumWidget, NavOverlay, SidebarWidget};
use mlc_ui_state::{AppStore, MockSource};
use mlc_ui_theme::ActiveTheme;
use serde_json::Value;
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
        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        cx.open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, |window, cx| {
            cx.new(|cx| Demo::new(window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
