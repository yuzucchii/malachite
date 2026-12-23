//! Virtualized transcript. Each entry carries its own message context: person
//! messages as prompt bubbles, agent turns under a header with the model name,
//! tool calls grouped into frames, attachments (C5) and "Copy message" (99c).
use super::*;
use mlc_protocol::timeline::Slice;
use mlc_ui_kit::IconButton;

impl ChatWidget {
    /// The buttons of a header; `n`: which segment of the message it heads.
    fn message_actions(&self, room: Room, id: MessageId, n: u32, cx: &Context<Self>) -> AnyElement {
        let has_steps = self.trajectory.iter().any(|e| e.msg_id == id);
        let muted = cx.theme().colors.text_faint;
        div()
            .flex()
            .items_center()
            .flex_none()
            .gap(px(2.))
            .when(has_steps, |d| {
                d.child(
                    IconButton::new(part_id("inspect-message", id, n as usize), icons::PULSE)
                        .color(muted)
                        .tooltip("Inspect this turn in Trajectory")
                        .on_click(cx.listener(move |this, _, _, cx| this.inspect_message(id, cx))),
                )
            })
            .child(
                IconButton::new(part_id("message-options", id, n as usize), icons::MORE)
                    .color(muted)
                    .tooltip("Message actions")
                    .on_click(move |ev, w, cx| {
                        mlc_ui_state::show_menu(mlc_ui_state::Surface::Message(room, id), ev.position(), w, cx)
                    }),
            )
            .into_any_element()
    }

    pub(super) fn render_row(&mut self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        crate::perf::ROW_RENDERS.bump();
        let (Some(row), Some(room)) = (self.rows.get(ix).cloned(), self.room) else {
            return div().into_any_element();
        };
        let entity = cx.entity().downgrade();
        let key = select::unit_key(&row, self.store.read(cx).messages(room));
        let hit = match &row.kind {
            RowKind::Part { msg_ix, .. } | RowKind::Header { msg_ix, .. } | RowKind::Status { msg_ix, .. } => {
                self.store.read(cx).messages(room).get(*msg_ix).map(|m| m.id)
            }
            _ => None,
        };
        let element = match row.kind {
            RowKind::Top { has_more, loading } => {
                let title = self.store.read(cx).room_title(room);
                let weak = entity.clone();
                parts::top(
                    has_more,
                    loading,
                    &title,
                    Rc::new(move |_, _, cx| {
                        let _ = weak.update(cx, |this, cx| this.load_older(cx));
                    }),
                    cx,
                )
            }
            RowKind::Empty => {
                let s = self.store.read(cx);
                let h = s.history(room);
                let loading = h.is_none_or(|h| h.load != LoadState::Loaded);
                let error = h.and_then(|h| h.error.clone());
                let topic = super::toolbar::room_info(self, cx).0;
                parts::empty(loading && error.is_none(), error.as_deref(), topic.as_deref(), cx)
            }
            RowKind::Header { msg_ix, author, created_ms } => {
                if matches!(author, Author::Human) {
                    return div().h(px(20.)).into_any_element();
                }
                // A nudge is one compact row that names its author itself (autonomy.md §3.7).
                {
                    let s = self.store.read(cx);
                    if s.messages(room).get(msg_ix).is_some_and(|m| s.is_nudge_message(m)) {
                        return div().h(px(4.)).into_any_element();
                    }
                }
                let n = if let model::RowKey::Header(_, n) = row.key { n } else { 0 };
                let store = self.store.read(cx);
                let name = store.author_name(author);
                // A header that says "continued" names no model: the one above has.
                let model = if let Author::Agent(id) = author
                    && n == 0
                {
                    // The echo provider of the demo and of imported chats is no model.
                    store.agents.get(&id).filter(|a| a.spec.model != "mock").map(|a| {
                        store
                            .models
                            .iter()
                            .find(|m| m.id == a.spec.model && m.provider == a.spec.provider)
                            .map_or_else(|| a.spec.model.clone(), |m| m.display_name.clone())
                    })
                } else {
                    None
                };
                let actions = hit.map(|id| self.message_actions(room, id, n, cx));
                parts::header(&name, author, created_ms, model, n > 0, actions, cx)
            }
            RowKind::Status { msg_ix, status } => {
                let s = self.store.read(cx);
                let Some(m) = s.messages(room).get(msg_ix) else {
                    return div().into_any_element();
                };
                let agent = match m.author {
                    Author::Agent(a) => s.agents.get(&a),
                    _ => None,
                };
                let busy = parts::Busy::of(m, agent.map(|a| &a.state), agent.and_then(|a| a.spec.reasoning_effort.as_deref()));
                parts::status(part_id("status", m.id, 0), &status, &busy, cx)
            }
            RowKind::Part {
                msg_ix,
                part_ix,
                row: part_row,
            } => self.render_part(room, ix, msg_ix, row.slice.unwrap_or(Slice::whole(part_ix)), part_row, entity, cx),
        };
        let element = div()
            .debug_selector(move || format!("{ROW_SELECTOR}-{ix}"))
            .w_full()
            .min_w_0()
            .on_mouse_down(gpui::MouseButton::Right, move |ev, w, cx| {
                let target = hit.map_or(mlc_ui_state::Surface::Room(room), |id| {
                    mlc_ui_state::Surface::Message(room, id)
                });
                mlc_ui_state::show_menu(target, ev.position, w, cx)
            })
            .child(element);
        mlc_ui_kit::select::unit(key, ix, element).into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_part(
        &mut self,
        room: Room,
        index: usize,
        msg_ix: usize,
        slice: Slice,
        row: PartRow,
        entity: gpui::WeakEntity<Self>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = self.store.clone();
        let s = store.read(cx);
        let msgs = s.messages(room);
        let Some(m) = msgs.get(msg_ix) else {
            return div().into_any_element();
        };
        let part_ix = slice.part;
        let Some(part) = m.parts.get(part_ix) else {
            return div().into_any_element();
        };
        let msg_id = m.id;
        let key = (msg_id, part_ix);
        let open = self.open_parts.contains(&key);
        let toggle = {
            let weak = entity.clone();
            Rc::new(move |v: &bool, _: &mut Window, cx: &mut App| {
                let v = *v;
                let _ = weak.update(cx, |this, cx| this.toggle_part(key, v, cx));
            })
        };
        match (part, row) {
            (Part::Text { text }, _) if s.is_nudge_message(m) => {
                let author = match m.author {
                    Author::Agent(_) => format!("@{}", mlc_protocol::mention::handle(&s.author_name(m.author))),
                    _ => "Malachite".to_string(),
                };
                parts::nudge_row(part_id("nudge", msg_id, part_ix), &author, text, cx)
            }
            (Part::Text { text }, _) => {
                let human = matches!(m.author, Author::Human);
                // The pieces of a text that others' messages divide are rows of their own.
                let text_ix = model::slice_ix(&slice);
                let doc = self.markdown(msg_id, text_ix, slice.text(text));
                // Every text part copies the whole message's raw text (99c).
                let copy = Some((part_id("copy-msg", msg_id, text_ix), SharedString::from(crate::attachment::message_raw_text(m))));
                if human {
                    let reuse = IconButton::new(part_id("reuse", msg_id, part_ix), icons::PENCIL)
                        .color(cx.theme().colors.text_faint)
                        .tooltip("Add to draft")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            let Some(message) = this.store.read(cx).message(room, msg_id).map(Message::text) else {
                                return;
                            };
                            this.composer.update(cx, |input, cx| {
                                let end = input.text().len();
                                let prefix = if end == 0 || input.text().ends_with('\n') {
                                    ""
                                } else {
                                    "\n\n"
                                };
                                input.replace_range(end..end, &format!("{prefix}{message}"), cx);
                            });
                            w.focus(&this.composer.focus_handle(cx), cx);
                        }));
                    return parts::prompt(part_id("prompt", msg_id, part_ix), doc, reuse, copy, cx);
                }
                parts::text(part_id("md", msg_id, text_ix), doc, copy, cx)
            }
            (Part::Reasoning { text }, PartRow::Reasoning { streaming }) => {
                parts::reasoning(part_id("reason", msg_id, part_ix), text, streaming, open, toggle, cx)
            }
            (Part::ToolCall { name, input, .. }, PartRow::ToolCall { result, running }) => {
                let result = result.and_then(|(rm, rp)| match msgs.get(rm).and_then(|m| m.parts.get(rp)) {
                    Some(Part::ToolResult { output, is_error, .. }) => Some((output.as_str(), *is_error)),
                    _ => None,
                });
                let adjacent = |idx| {
                    self.rows.get(idx).is_some_and(|entry: &Row| {
                        matches!(entry.kind, RowKind::Part {
                            msg_ix: other, row: PartRow::ToolCall { .. }, ..
                        } if other == msg_ix)
                    })
                };
                parts::tool_call(
                    parts::ToolView {
                        id: part_id("tool", msg_id, part_ix),
                        first: index == 0 || !adjacent(index - 1),
                        last: !adjacent(index + 1),
                        name,
                        input,
                        result,
                        running,
                        settling: !running && m.status == MessageStatus::Streaming,
                        open,
                    },
                    toggle,
                    cx,
                )
            }
            (Part::ToolResult { output, is_error, .. }, _) => {
                parts::orphan_result(part_id("result", msg_id, part_ix), output, *is_error, open, toggle, cx)
            }
            (Part::ContextInjected { summary, tokens }, _) => {
                parts::context(part_id("injected", msg_id, part_ix), summary, *tokens, cx)
            }
            (
                Part::Commit {
                    changeset,
                    summary,
                    files_changed,
                },
                _,
            ) => parts::commit(
                part_id("commit", msg_id, part_ix),
                *changeset,
                summary,
                *files_changed,
                self.compact_header,
                cx,
            ),
            (Part::Permission { request }, _) => {
                // A pending part whose request the store no longer lists (and whose
                // turn is over) cannot be answered any more.
                let request = request.clone();
                let actionable = request.resolution != PermissionResolution::Pending
                    || s.permissions.contains_key(&request.id)
                    || self.resolving.contains(&request.id)
                    || m.status == MessageStatus::Streaming;
                let resolving = self.resolving.contains(&request.id);
                let id = request.id;
                let weak = entity.clone();
                // The same thing asked again while the first card is open: one card, this row is a pointer to it.
                let twin = actionable && is_pending_twin(&request, s.permissions.values());
                let note = self.permission_note(&request, 0, cx);
                if twin {
                    return parts::permission_twin(&request, cx);
                }
                let on_wait = self.wait_handler(mlc_protocol::decision::PromptRef::Permission(id), cx);
                parts::permission_card(
                    &request,
                    &note,
                    resolving,
                    actionable,
                    Rc::new(move |allow, scope, _, cx| {
                        let _ = weak.update(cx, |this, cx| this.resolve_permission(id, allow, scope, cx));
                    }),
                    on_wait,
                    cx,
                )
            }
            (
                Part::Usage {
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                },
                _,
            ) => parts::usage(*input_tokens, *output_tokens, *cached_tokens, cx),
            (Part::Attachment { .. }, PartRow::ImageGrid { parts }) => {
                let items: Vec<(usize, Attachment)> = parts
                    .iter()
                    .filter_map(|&p| match m.parts.get(p) {
                        Some(Part::Attachment { attachment }) => Some((p, attachment.clone())),
                        _ => None,
                    })
                    .collect();
                let first = m.parts.iter().position(|p| matches!(p, Part::Attachment { .. })) == Some(part_ix);
                let copy = first
                    .then(|| crate::attachment::attachment_only_copy_text(m))
                    .filter(|t| !t.is_empty())
                    .map(|t| (part_id("copy-msg", msg_id, part_ix), SharedString::from(t)));
                self.render_image_grid(items, msg_id, copy, cx)
            }
            (Part::Attachment { attachment }, _) => {
                let attachment = attachment.clone();
                // A message of attachments only: its first one carries "Copy message".
                let first = m.parts.iter().position(|p| matches!(p, Part::Attachment { .. })) == Some(part_ix);
                let copy = first
                    .then(|| crate::attachment::attachment_only_copy_text(m))
                    .filter(|t| !t.is_empty())
                    .map(|t| (part_id("copy-msg", msg_id, part_ix), SharedString::from(t)));
                self.render_attachment(attachment, key, copy, cx)
            }
            (Part::FilesSent { sent }, _) => sent_files::line(part_id("sent-files", msg_id, part_ix), sent, cx),
            (Part::Decision { decision, title, .. }, _) => {
                let (decision, title) = (*decision, SharedString::from(title.clone()));
                self.render_decision_part(decision, title, cx)
            }
            _ => div().into_any_element(),
        }
    }
}
