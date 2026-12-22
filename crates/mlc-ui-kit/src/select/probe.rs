//! For tests (feature `test-support`): where a text is on screen, to point at it, and what of it is marked as selected.

use gpui::{Bounds, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, VisualTestContext, point, px};

use super::{shape, store};

/// The first place on screen where `words` are drawn (in one text, on one line).
pub fn place(cx: &mut VisualTestContext, words: &str) -> Bounds<Pixels> {
    try_place(cx, words).unwrap_or_else(|| panic!("`{words}` is not on screen"))
}

/// See [`place`].
pub fn try_place(cx: &mut VisualTestContext, words: &str) -> Option<Bounds<Pixels>> {
    each(cx, |laid, _| {
        let at = laid.piece.text.find(words)?;
        let rect = shape::rects(&laid.layout, laid.align, at..at + words.len(), false).into_iter().next()?;
        laid.hitbox.content_mask.bounds.contains(&rect.center()).then_some(rect)
    })
    .into_iter()
    .next()
}

/// The parts of the texts on screen that are drawn as selected.
pub fn marked(cx: &mut VisualTestContext) -> Vec<String> {
    each(cx, |laid, range| range.map(|range| laid.piece.text[range].to_owned()))
}

/// Just before the first character of `words`, on their middle line.
pub fn before(cx: &mut VisualTestContext, words: &str) -> Point<Pixels> {
    let at = place(cx, words);
    point(at.left() + px(1.), at.center().y)
}

/// Just behind the last character of `words`.
pub fn behind(cx: &mut VisualTestContext, words: &str) -> Point<Pixels> {
    let at = place(cx, words);
    point(at.right() - px(1.), at.center().y)
}

/// Drags the pointer with the left button held, as a hand does: in steps.
pub fn drag(cx: &mut VisualTestContext, from: Point<Pixels>, to: Point<Pixels>) {
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    drag_on(cx, from, to);
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
}

/// The moves of [`drag`] alone.
pub fn drag_on(cx: &mut VisualTestContext, from: Point<Pixels>, to: Point<Pixels>) {
    for step in 1..=4 {
        cx.simulate_mouse_move(from + (to - from) * (step as f32 / 4.), MouseButton::Left, Modifiers::none());
    }
}

/// `count` quick clicks at one place.
pub fn clicks(cx: &mut VisualTestContext, at: Point<Pixels>, count: usize) {
    for click_count in 1..=count {
        cx.simulate_event(MouseDownEvent { button: MouseButton::Left, position: at, click_count, ..Default::default() });
        cx.simulate_event(MouseUpEvent { button: MouseButton::Left, position: at, click_count, ..Default::default() });
    }
}

/// Presses cmd and `key` (ctrl where that is the modifier) in the window, which has to be the active one for it.
pub fn press(cx: &mut VisualTestContext, key: &str) {
    cx.update(|window, _| window.activate_window());
    let modifier = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };
    cx.simulate_keystrokes(&format!("{modifier}-{key}"));
    cx.run_until_parked();
}

/// What cmd-C copies now; empty when nothing.
pub fn copied(cx: &mut VisualTestContext) -> String {
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new()));
    press(cx, "c");
    cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default()
}

fn each<R>(cx: &mut VisualTestContext, mut f: impl FnMut(&super::area::Laid, Option<std::ops::Range<usize>>) -> Option<R>) -> Vec<R> {
    cx.run_until_parked();
    cx.update(|_, cx| {
        let store = store(cx);
        let areas: Vec<_> = store.areas.borrow().iter().filter_map(|area| area.upgrade()).collect();
        areas.iter().flat_map(|area| area.each(&mut f)).collect()
    })
}
