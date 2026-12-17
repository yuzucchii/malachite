//! Divider drags that end outside the dock still count as a layout change.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AppContext as _, Context, Entity, IntoElement, Modifiers, MouseButton, ParentElement as _, Render, Styled as _, TestAppContext,
    Window, div, point, px,
};
use mlc_ui_workspace::{Dock, DockEvent, LayoutSnapshot, Node, TreeSnapshot, WidgetSnapshot};

/// An 800×500 dock above a 100 px footer (like the app's status bar).
struct Shell {
    dock: Entity<Dock>,
}

impl Render for Shell {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .w(px(800.))
            .h(px(600.))
            .child(div().w(px(800.)).h(px(500.)).child(self.dock.clone()))
            .child(div().w(px(800.)).h(px(100.)))
    }
}

fn split_sizes(dock: &Entity<Dock>, cx: &mut gpui::VisualTestContext) -> Vec<f32> {
    cx.update(|_, cx| match dock.read(cx).layout().root() {
        Node::Split(s) => s.sizes.clone(),
        Node::Tabs(_) => panic!("expected a split"),
    })
}

#[gpui::test]
fn divider_drag_released_outside_the_dock_emits_layout_changed(cx: &mut TestAppContext) {
    cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_workspace::init(cx);
    });
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        mlc_ui_workspace::Axis::Horizontal,
        vec![
            (0.5, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("left")])),
            (0.5, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("right")])),
        ],
    ));
    let (shell, vcx) = cx.add_window_view(|window, cx| {
        let dock = cx.new(|cx| Dock::from_snapshot(snapshot, window, cx));
        Shell { dock }
    });
    let dock = shell.read_with(vcx, |s, _| s.dock.clone());
    let changes = Rc::new(Cell::new(0));
    let counter = changes.clone();
    let _sub = vcx.update(|_, cx| {
        cx.subscribe(&dock, move |_, ev: &DockEvent, _| {
            if *ev == DockEvent::LayoutChanged {
                counter.set(counter.get() + 1);
            }
        })
    });
    vcx.run_until_parked();
    let before = split_sizes(&dock, vcx);

    // Grab the divider (x ≈ 400) and drag it left.
    let none = Modifiers::none();
    vcx.simulate_mouse_down(point(px(400.), px(250.)), MouseButton::Left, none);
    vcx.simulate_mouse_move(point(px(380.), px(250.)), MouseButton::Left, none);
    vcx.simulate_mouse_move(point(px(300.), px(250.)), MouseButton::Left, none);
    vcx.simulate_mouse_move(point(px(300.), px(550.)), MouseButton::Left, none);
    let after = split_sizes(&dock, vcx);
    assert!(after[0] < before[0] - 0.05, "divider moved: {before:?} -> {after:?}");
    assert_eq!(changes.get(), 0, "no change until the drag ends");

    // Release over the footer, outside the dock.
    vcx.simulate_mouse_up(point(px(300.), px(550.)), MouseButton::Left, none);
    vcx.run_until_parked();
    assert_eq!(changes.get(), 1, "resize saved as one layout change");
}
