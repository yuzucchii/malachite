//! Files one agent sent another (`Part::FilesSent`, docs/specs/agentic-ui.md): one quiet line in both chats, "rigger sent
//! 12 files to painter". It shows them in Finder and never opens one: an agent chose them.

use super::*;
use mlc_protocol::SentFiles;

const SENT_FILES_SELECTOR: &str = "chat-sent-files";

pub(super) fn line(id: gpui::ElementId, sent: &SentFiles, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let text = SharedString::from(sent.line());
    let more = (sent.files as usize).saturating_sub(sent.names.len());
    let more = if more > 0 { format!("\nand {more} more") } else { String::new() };
    let tip = format!("Show in Finder\n{}{more}", sent.names.join("\n"));
    let target = sent.target();
    parts::content_row(
        div()
            .id(id)
            .debug_selector(|| SENT_FILES_SELECTOR.into())
            .role(gpui::Role::Button)
            .aria_label(format!("{text}. Show in Finder"))
            .focusable()
            .tab_stop(true)
            .flex()
            .items_center()
            .gap(px(8.))
            .min_w_0()
            .py(px(3.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(gpui::transparent_black())
            .text_size(t.metrics.text_sm)
            .text_color(c.text_muted)
            .cursor_pointer()
            .hover({
                let text = c.text;
                move |d| d.text_color(text)
            })
            .focus_visible({
                let accent = c.accent;
                move |d| d.border_color(accent)
            })
            .tooltip(Tooltip::text(tip))
            .on_click(move |_, _, cx| cx.reveal_path(&target))
            .child(parts::glyph(icons::FOLDER_OPEN).text_color(c.text_faint))
            .child(div().min_w_0().truncate().child(text)),
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_stage::{Script, agent, start};
    use gpui::TestAppContext;
    use mlc_ui_kit::sweep::mount_pane;

    /// Both sides have the line, on one row that stays inside the narrowest pane. The files that came with it for a model
    /// without tools are not drawn beside it.
    #[gpui::test]
    fn both_chats_show_one_line_inside_the_pane(cx: &mut TestAppContext) {
        let (store, stage) = start(cx);
        let (rigger, painter) = (agent(&store, cx, "Atlas"), agent(&store, cx, "Quill"));
        let picture = Attachment { id: AttachmentId::parse(&"a".repeat(64)).unwrap(), name: "a.png".into(), size: 9, mime: "image/png".into(), kind: AttachmentKind::Image, language: None };
        let sent = |attachments| SentFiles {
            from: rigger.id,
            from_name: "Atlas the rigger of everything with a very long name".into(),
            to: painter.id,
            to_name: "Quill".into(),
            dir: "/nowhere/from-atlas-1".into(),
            files: 12,
            bytes: 4096,
            names: vec!["rig/a.png".into()],
            attachments,
        };
        for (to, extra) in [(&rigger, vec![]), (&painter, vec![picture])] {
            let mut s = Script::new(to.category, to.room);
            s.say(Author::Agent(rigger.id), vec![Part::Text { text: "The rig.".into() }, Part::FilesSent { sent: sent(extra) }]);
            stage.history(to.room, s.messages);
            let room = to.room;
            let (mut rig, chat) = mount_pane(cx, true, move |window, cx| cx.new(|cx| ChatWidget::for_room(room, window, cx)));
            let heights = [1200., 320.].map(|width| {
                rig.resize(width, 600.);
                rig.cx.run_until_parked();
                let b = rig.cx.debug_bounds(SENT_FILES_SELECTOR).expect("the line is drawn");
                assert!(f32::from(b.right()) <= width + 0.5, "{width}: {b:?}");
                b.size.height
            });
            assert_eq!(heights[0], heights[1], "its text never wraps");
            let rows = chat.read_with(rig.cx, |c, _| c.rows.iter().filter(|r| matches!(r.kind, RowKind::Part { .. })).count()).unwrap();
            assert_eq!(rows, 2, "its words and one line");
        }
    }
}
