use super::*;
impl AgentsWidget {
    pub(super) fn approval(&self, p: &PermissionRequest, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let id = p.id;
        let body = match &p.subject {
            PermissionSubject::Command { command, .. } => command.clone(),
            other => permission_summary(other),
        };
        let title = match &p.subject {
            PermissionSubject::Command { .. } => "Run command?",
            PermissionSubject::WriteOutside { .. } => "Write outside workspace?",
            PermissionSubject::Network { .. } => "Allow network access?",
            PermissionSubject::Tool { .. } => "Allow tool?",
        };
        let copy = body.clone();
        let action = |label: &'static str, allow, scope| {
            let store = self.store.clone();
            let key = SharedString::from(format!("review-{id}-{label}"));
            let button = if allow && scope == PermissionScope::Once {
                Button::primary(key, label)
            } else if allow {
                Button::subtle(key, label)
            } else {
                Button::ghost(key, label)
            };
            button.size(ButtonSize::Sm).on_click(move |_, _, cx| {
                store
                    .update(cx, |s, cx| s.resolve_permission(id, allow, scope, None, cx))
                    .detach()
            })
        };
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .min_w_0()
            .rounded(t.metrics.radius)
            .bg(c.warning.opacity(0.075))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_color(c.warning)
                    .text_size(t.metrics.text_sm)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(glyph(icons::SHIELD, 16.))
                    .child(div().flex_1().min_w_0().child(title))
                    .child(
                        IconButton::new(SharedString::from(format!("copy-request-{id}")), icons::COPY)
                            .tooltip("Copy request")
                            .on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy.clone()))),
                    ),
            )
            .when(!p.reason.trim().is_empty(), |d| {
                d.child(
                    div()
                        .text_size(t.metrics.text_xs)
                        .text_color(c.text_muted)
                        .child(p.reason.clone()),
                )
            })
            .child(
                div()
                    .id(SharedString::from(format!("request-{id}")))
                    .min_w_0()
                    .bg(c.background.opacity(0.64))
                    .p(px(9.))
                    .rounded(px(8.))
                    .max_h(px(112.))
                    .overflow_y_scroll()
                    .font_family(t.fonts.mono.clone())
                    .line_height(t.metrics.text_xs * 1.55)
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text)
                    .child(body),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.))
                    .pt(px(4.))
                    .child(action("Allow once", true, PermissionScope::Once))
                    .child(
                        action("Always allow", true, PermissionScope::Category)
                            .tooltip(format!("Always allow {} for all agents in this project", p.signature)),
                    )
                    .child(div().flex_1())
                    .child(action("Deny", false, PermissionScope::Once)),
            )
            .into_any_element()
    }
}
