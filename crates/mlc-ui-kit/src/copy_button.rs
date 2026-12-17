//! [`CopyButton`]: an icon button that puts a fixed text on the clipboard,
//! exactly as given, and shows a check mark for a moment afterwards.

use std::time::Duration;

use gpui::{App, ClipboardItem, ElementId, SharedString, Window, div, prelude::*};

use crate::button::IconButton;
use crate::icons;

/// How long the check mark stays after copying.
pub const COPIED_FOR: Duration = Duration::from_millis(1500);

/// `CopyButton::new("msg-copy-1", text).tooltip("Copy message")`.
#[derive(IntoElement)]
pub struct CopyButton {
    id: ElementId,
    text: SharedString,
    tooltip: SharedString,
    selector: Option<&'static str>,
}

impl CopyButton {
    pub fn new(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Self {
        Self { id: id.into(), text: text.into(), tooltip: "Copy".into(), selector: None }
    }
    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = tooltip.into();
        self
    }
    /// Name the button for `VisualTestContext::debug_bounds` (no-op in release builds).
    pub fn debug_name(mut self, selector: &'static str) -> Self {
        self.selector = Some(selector);
        self
    }
}

impl RenderOnce for CopyButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let copied = window.use_keyed_state(ElementId::NamedChild(std::sync::Arc::new(self.id.clone()), "copied".into()), cx, |_, _| false);
        let done = *copied.read(cx);
        let text = self.text;
        let button = IconButton::new(self.id, if done { icons::CHECK } else { icons::COPY })
            .tooltip(if done { SharedString::from("Copied") } else { self.tooltip })
            .on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
                copied.update(cx, |c, cx| {
                    *c = true;
                    cx.notify();
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(COPIED_FOR).await;
                        let _ = this.update(cx, |c, cx| {
                            *c = false;
                            cx.notify();
                        });
                    })
                    .detach();
                });
            });
        let selector = self.selector;
        div().flex_none().when_some(selector, |d, s| d.debug_selector(|| s.to_string())).child(button)
    }
}
