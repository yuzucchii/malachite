//! The kit's layout sweep (`mlc_ui_kit::sweep`: [`Rig`], [`Findings`], [`mount_pane`], ...) and a real dock to mount a
//! widget in, which the kit cannot have because it does not know the dock: [`mount_dock`] puts the widget in the left
//! pane of a split `Dock`, and [`drag_divider`] resizes that pane by its neighbour.

pub use mlc_ui_kit::sweep::{Findings, Rig, TOL, mount_pane, sizes};

use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, Modifiers, MouseButton, ParentElement as _, Render, SharedString, Styled as _,
    TestAppContext, Window, div, point, px,
};
use mlc_ui_workspace::{AnyWidget, Axis, Dock, KindTraits, LayoutSnapshot, Node, TreeSnapshot, Widget, WidgetRegistry, WidgetSnapshot};
use serde_json::Value;

/// A filler widget for the second pane of [`mount_dock`].
struct Filler;

impl Widget for Filler {
    fn kind(&self) -> SharedString { "sweep-filler".into() }
    fn title(&self, _cx: &App) -> SharedString { "Filler".into() }
}

impl Render for Filler {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement { div().size_full() }
}

struct DockHost(Entity<Dock>);

impl Render for DockHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement { div().size_full().child(self.0.clone()) }
}

/// Mount `kind` (registered in the `WidgetRegistry`) in the left pane of a real dock: two
/// panes side by side, split 60 / 40, the window resizes both and the divider moves them.
pub fn mount_dock<'a>(cx: &'a mut TestAppContext, kind: &str, state: Value) -> (Rig<'a>, Entity<Dock>) {
    cx.update(|cx| {
        cx.default_global::<WidgetRegistry>().register_with(
            "sweep-filler",
            "Filler",
            KindTraits { min_size: Some((120., 120.)), ..Default::default() },
            |_, _, cx| AnyWidget::new(cx.new(|_| Filler)),
        );
    });
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![
            (0.6, TreeSnapshot::tabs(vec![WidgetSnapshot::new(kind, state)])),
            (0.4, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("sweep-filler")])),
        ],
    ));
    let (host, vcx) = cx.add_window_view(|window, cx| DockHost(cx.new(|cx| Dock::from_snapshot(snapshot, window, cx))));
    let dock = host.read_with(vcx, |h, _| h.0.clone());
    vcx.run_until_parked();
    (Rig::new(vcx), dock)
}

/// Drag the dock's first divider horizontally to window x `to_x` (mouse down, moves, up).
pub fn drag_divider(rig: &mut Rig<'_>, dock: &Entity<Dock>, to_x: f32) {
    let split = rig.cx.update(|_, cx| match dock.read(cx).layout().root() {
        Node::Split(s) => s.id.0,
        Node::Tabs(_) => panic!("the dock has no split"),
    });
    let handle = rig.region(&format!("dock-divider:{split}:0")).expect("divider on screen");
    let from = handle.bounds.center();
    let none = Modifiers::none();
    rig.cx.simulate_mouse_down(from, MouseButton::Left, none);
    let steps = 4;
    for i in 1..=steps {
        let x = f32::from(from.x) + (to_x - f32::from(from.x)) * i as f32 / steps as f32;
        rig.cx.simulate_mouse_move(point(px(x), from.y), MouseButton::Left, none);
    }
    rig.cx.simulate_mouse_up(point(px(to_x), from.y), MouseButton::Left, none);
    rig.cx.run_until_parked();
}
