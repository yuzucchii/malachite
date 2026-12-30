//! The pencil on a person's own message.
//!
//! While nothing came after the message it is edited: its text takes the place of the draft, with "Editing your message"
//! above the box, and what is sent then takes the place of the message. Once somebody answered, the message stays, and the
//! pencil puts its text into the draft to be used again, one time however often it is pressed.

use super::*;

/// The strip above the box while a message is edited, and its way out.
pub const EDITING_SELECTOR: &str = "chat-editing";
pub const EDITING_CANCEL_SELECTOR: &str = "chat-editing-cancel";

/// The message being edited.
pub(in crate::chat) struct Editing {
    room: Room,
    message: MessageId,
    /// The draft that was in the box; it comes back.
    aside: String,
    /// The files of the message, as chips.
    chips: Vec<u64>,
}

/// Whether nothing came after `message`, so that another text can take its place.
pub(in crate::chat) fn is_last(s: &StoreState, room: Room, message: MessageId) -> bool {
    s.messages(room).last().is_some_and(|m| m.id == message)
}

impl ChatWidget {
    /// The message whose text is in the box to be changed.
    pub fn editing(&self) -> Option<MessageId> { self.compose.editing.as_ref().map(|e| e.message) }

    /// The pencil on a person's message.
    pub fn reuse_message(&mut self, room: Room, message: MessageId, cx: &mut Context<Self>) {
        if self.editing() == Some(message) {
            return;
        }
        let s = self.store.read(cx);
        let Some(m) = s.message(room, message) else { return };
        let text = m.text();
        if !is_last(s, room, message) {
            self.composer.update(cx, |input, cx| {
                let draft = input.text();
                if draft.contains(text.trim()) {
                    return;
                }
                let end = draft.len();
                let gap = if end == 0 || draft.ends_with('\n') { "" } else { "\n\n" };
                input.replace_range(end..end, &format!("{gap}{text}"), cx);
            });
            return;
        }
        let files: Vec<Attachment> = m
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Attachment { attachment } => Some(attachment.clone()),
                _ => None,
            })
            .collect();
        self.cancel_edit(cx);
        let category = self.category(cx);
        let chips = files.into_iter().map(|a| self.push_attachment(a.name.clone(), Some(a.size), AttachmentState::Ready(a), None)).collect();
        self.assist.category = category;
        let aside = self.fill_composer(&text, cx);
        self.compose.editing = Some(Editing { room, message, aside, chips });
        cx.notify();
    }

    /// Leave the message as it is; the draft from before comes back. Returns whether a message was being edited.
    pub fn cancel_edit(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(editing) = self.compose.editing.take() else { return false };
        for key in editing.chips {
            self.remove_attachment(key, cx);
        }
        self.fill_composer(&editing.aside, cx);
        cx.notify();
        true
    }

    /// The edited text is on its way: the box gets the draft from before.
    pub(super) fn take_edit(&mut self, cx: &mut Context<Self>) -> Option<Editing> {
        let editing = self.compose.editing.take()?;
        if !editing.aside.is_empty() {
            self.fill_composer(&editing.aside, cx);
        }
        Some(editing)
    }

    /// It could not be sent: back to editing.
    pub(super) fn resume_edit(&mut self, editing: Editing, text: &str, cx: &mut Context<Self>) {
        self.fill_composer(text, cx);
        self.compose.editing = Some(editing);
    }

    /// The new text was sent as `sent`: the old message goes, unless somebody answered it meanwhile.
    pub(super) fn replace_message(&mut self, editing: Editing, sent: Option<MessageId>, cx: &mut Context<Self>) {
        let Editing { room, message, .. } = editing;
        let answered = self.store.read(cx).messages(room).iter().rev().take_while(|m| m.id != message).any(|m| Some(m.id) != sent);
        if !answered {
            let gone = self.store.update(cx, |s, cx| s.delete_message(room, message, cx));
            self.report(gone, "The earlier message could not be replaced", cx);
        }
    }

    /// Put `text` into the box; returns what was in it.
    fn fill_composer(&mut self, text: &str, cx: &mut Context<Self>) -> String {
        self.composer.update(cx, |c, cx| {
            let before = c.text().to_string();
            c.set_text(text, cx);
            c.move_cursor_to_end(cx);
            before
        })
    }

    pub(super) fn render_editing(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let editing = self.compose.editing.as_ref()?;
        let t = cx.theme();
        let c = &t.colors;
        let words = if is_last(self.store.read(cx), editing.room, editing.message) {
            "Editing your message"
        } else {
            "Somebody answered meanwhile: this goes out as a new message"
        };
        Some(
            row()
                .debug_selector(|| EDITING_SELECTOR.into())
                .flex_none()
                .gap(px(8.))
                .mb(px(6.))
                .pl(px(10.))
                .pr(px(4.))
                .py(px(4.))
                .rounded(t.metrics.radius)
                .bg(c.accent.opacity(0.08))
                .child(icon(ic::PENCIL).text_size(px(15.)).text_color(c.accent))
                .child(div().flex_1().min_w_0().child(Label::new(words).small().truncate()))
                .child(div().flex_none().debug_selector(|| EDITING_CANCEL_SELECTOR.into()).child(
                    Button::ghost("chat-editing-cancel", "Cancel").size(ButtonSize::Sm).tooltip("Leave the message as it is (Esc)").on_click(cx.listener(|this, _, w, cx| {
                        this.cancel_edit(cx);
                        w.focus(&this.composer.focus_handle(cx), cx);
                    })),
                ))
                .into_any_element(),
        )
    }
}
