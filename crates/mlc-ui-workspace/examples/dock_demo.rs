//! Manual demo: `cargo run -p mlc-ui-workspace --example dock_demo`.
//! Shows a three-pane dock with counters; drag dividers/tabs, cmd-t opens the view launcher,
//! cmd-\ to split, cmd-w to close. The layout is printed as JSON on every change.

use gpui::{
    App, AppContext as _, Bounds, Context, FocusHandle, IntoElement, ParentElement, Render, SharedString, Styled,
    Window, WindowBounds, WindowOptions, div, px, size,
};
use gpui::{InteractiveElement, StatefulInteractiveElement, TaskExt as _};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::{
    AnyWidget, Axis, Dock, DockEvent, LayoutSnapshot, TreeSnapshot, Widget, WidgetSnapshot, register_widget,
};
use serde_json::{Value, json};

struct Counter {
    label: String,
    count: i64,
    focus: FocusHandle,
}

impl Widget for Counter {
    fn kind(&self) -> SharedString {
        "counter".into()
    }
    fn title(&self, _cx: &App) -> SharedString {
        format!("{} ({})", self.label, self.count).into()
    }
    fn icon(&self, _cx: &App) -> Option<SharedString> {
        Some("#".into())
    }
    fn save_state(&self, _cx: &App) -> Value {
        json!({"label": self.label, "count": self.count})
    }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> {
        Some(self.focus.clone())
    }
}

impl Render for Counter {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        div()
            .id("counter")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(t.colors.text)
            .child(format!("{}: {} (click to increment)", self.label, self.count))
            .on_click(cx.listener(|this, _, _, cx| {
                this.count += 1;
                cx.notify();
            }))
    }
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        mlc_ui_theme::init(cx);
        mlc_ui_workspace::init(cx);
        register_widget(cx, "counter", "Counter", |state, _window, cx| {
            let label = state["label"].as_str().unwrap_or("Counter").to_string();
            let count = state["count"].as_i64().unwrap_or(0);
            AnyWidget::new(cx.new(|cx| Counter { label, count, focus: cx.focus_handle() }))
        });
        let c = |l: &str| WidgetSnapshot::new("counter", json!({ "label": l }));
        let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
            Axis::Horizontal,
            vec![
                (0.2, TreeSnapshot::tabs(vec![c("Left")])),
                (0.55, TreeSnapshot::tabs(vec![c("Main"), WidgetSnapshot::kind("not-registered")])),
                (0.25, TreeSnapshot::tabs(vec![c("A"), c("B"), c("C")])),
            ],
        ));
        let bounds = Bounds::centered(None, size(px(1200.), px(800.)), cx);
        cx.open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, |window, cx| {
            let dock = cx.new(|cx| Dock::from_snapshot(snapshot, window, cx));
            cx.subscribe(&dock, |dock, ev: &DockEvent, cx| {
                if *ev == DockEvent::LayoutChanged {
                    println!("{}", dock.read(cx).snapshot(cx).to_json_string());
                }
            })
            .detach();
            dock
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
