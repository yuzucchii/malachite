//! A masked TextInput (the API-key fields) never hands its plaintext to macOS input methods or text
//! services through the input handler; an unmasked one still does.

use gpui::{Context, Entity, EntityInputHandler, IntoElement, Render, TestAppContext, Window, div, prelude::*};
use mlc_ui_kit::*;

struct Harness {
    input: Entity<TextInput>,
}

impl Render for Harness {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.input.clone())
    }
}

const SECRET: &str = "sk-live-0123456789abcdef";

fn setup(cx: &mut TestAppContext, masked: bool) -> (Entity<TextInput>, &mut gpui::VisualTestContext) {
    cx.update(mlc_ui_kit::init);
    let (view, cx) = cx.add_window_view(|window, cx| {
        let input = cx.new(|cx| TextInput::single_line(cx).with_text(SECRET).masked(masked));
        input.update(cx, |i, cx| i.focus(window, cx));
        Harness { input }
    });
    cx.run_until_parked();
    let input = view.read_with(cx, |h, _| h.input.clone());
    (input, cx)
}

#[gpui::test]
fn masked_input_exposes_no_text_to_input_methods(cx: &mut TestAppContext) {
    let (input, cx) = setup(cx, true);
    cx.update(|window, cx| {
        input.update(cx, |i, cx| {
            i.select_all_text(cx);
            let mut actual = None;
            assert_eq!(i.text_for_range(0..SECRET.len(), &mut actual, window, cx), None);
            assert_eq!(actual, None);
            // The selection is reported as a caret, never as a span of the key.
            let sel = i.selected_text_range(false, window, cx).unwrap();
            assert!(sel.range.is_empty());
            assert_eq!(i.marked_text_range(window, cx), None);
        });
    });
    // Copy and cut stay disabled: the clipboard never receives the key.
    cx.simulate_keystrokes("secondary-c");
    assert!(cx.read_from_clipboard().and_then(|c| c.text()).is_none_or(|t| !t.contains("sk-live")));
    cx.simulate_keystrokes("secondary-x");
    assert_eq!(input.read_with(cx, |i, _| i.text().to_string()), SECRET);
    assert!(cx.read_from_clipboard().and_then(|c| c.text()).is_none_or(|t| !t.contains("sk-live")));
}

#[gpui::test]
fn plain_input_still_answers_input_methods(cx: &mut TestAppContext) {
    let (input, cx) = setup(cx, false);
    cx.update(|window, cx| {
        input.update(cx, |i, cx| {
            let mut actual = None;
            assert_eq!(i.text_for_range(0..3, &mut actual, window, cx).as_deref(), Some("sk-"));
            assert_eq!(actual, Some(0..3));
        });
    });
}
