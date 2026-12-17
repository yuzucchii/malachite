//! Element builders for timeline rows (one function per part kind). They are
//! stateless: all state (open sets, markdown cache, in-flight permission
//! resolutions) is owned by `ChatWidget` and passed in.

use std::rc::Rc;
use std::sync::Arc;

use gpui::{AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, SharedString, Window, div, prelude::*, px};
use mlc_protocol::*;
use mlc_ui_kit::{
    Avatar, Button, ButtonSize, ButtonVariant, Chip, CodeBlock, Collapsible, CopyButton, Label, LabelColor, Markdown, MarkdownDoc, Spinner,
    icons,
};
use mlc_ui_theme::{ActiveTheme, color_for};

use crate::model::{self, StatusRow};

/// Horizontal padding of every timeline row.
pub const ROW_PX: f32 = 16.;
/// Indent of message content (avatar width + gap) so parts align under the name.
pub const CONTENT_INDENT: f32 = 38.;

pub type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;
pub type ToggleHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;
/// `(allow, scope)`.
pub type ResolveHandler = Rc<dyn Fn(bool, PermissionScope, &mut Window, &mut App)>;

/// Stable element id derived from a message id and part index.
pub fn part_id(prefix: &'static str, msg: MessageId, part: usize) -> ElementId {
    let u = msg.0.0;
    let h = (u as u64) ^ ((u >> 64) as u64).rotate_left(17) ^ (part as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ElementId::NamedInteger(prefix.into(), h)
}

/// Content wrapper: indented under the author header.
pub fn content_row(child: impl IntoElement) -> gpui::Div {
    div().w_full().min_w_0().pl(px(ROW_PX + CONTENT_INDENT)).pr(px(ROW_PX)).py(px(3.)).child(child)
}

pub fn header(name: &str, author: Author, created_ms: Millis, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let (glyph, color) = match author {
        Author::Human => (None, c.accent),
        Author::System => (Some(icons::INFO), c.text_faint),
        Author::Agent(_) => (None, color_for(name)),
    };
    let mut avatar = Avatar::new(SharedString::from(name.to_string())).size(px(28.)).color(color);
    if let Some(g) = glyph {
        avatar = avatar.glyph(g);
    }
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .w_full()
        .px(px(ROW_PX))
        .pt(px(14.))
        .pb(px(2.))
        .child(avatar)
        .child(Label::new(name.to_string()).bold().color(if author == Author::Human { LabelColor::Default } else { LabelColor::Custom(color) }))
        .when(matches!(author, Author::Agent(_)), |d| d.child(Chip::new("agent").icon(icons::AGENT)))
        .child(Label::faint(model::clock_time(created_ms)).small())
        .into_any_element()
}

/// Debug selector of the hover "Copy message" button (`VisualTestContext::debug_bounds`).
pub const MESSAGE_COPY_SELECTOR: &str = "message-copy";

/// Markdown text. `copy` = `(button id, raw text)`: a "Copy message" button
/// shown while the row is hovered, copying the message's raw text exactly.
pub fn text(id: ElementId, doc: Arc<MarkdownDoc>, copy: Option<(ElementId, SharedString)>, cx: &App) -> AnyElement {
    let t = cx.theme();
    let row = content_row(div().text_color(t.colors.text).child(Markdown::from_doc(id.clone(), doc).text_size(t.metrics.text_base)));
    with_copy(row, id, copy, cx)
}

/// `row` with the hover "Copy message" button (`copy` = `(button id, text)`;
/// none when the text is empty). `id` names the row.
pub fn with_copy(row: gpui::Div, id: ElementId, copy: Option<(ElementId, SharedString)>, cx: &App) -> AnyElement {
    let Some((copy_id, raw)) = copy.filter(|(_, raw)| !raw.is_empty()) else { return row.into_any_element() };
    let t = cx.theme();
    let c = &t.colors;
    row.id(ElementId::NamedChild(Arc::new(id), "row".into()))
        .relative()
        .group("chat-text-row")
        .child(
            div()
                .absolute()
                .top(px(0.))
                .right(px(ROW_PX))
                .rounded(t.metrics.radius_sm)
                .border_1()
                .border_color(c.border)
                .bg(c.elevated)
                .invisible()
                .group_hover("chat-text-row", |s| s.visible())
                .child(CopyButton::new(copy_id, raw).tooltip("Copy message").debug_name(MESSAGE_COPY_SELECTOR)),
        )
        .into_any_element()
}

pub fn reasoning(id: ElementId, body: &str, streaming: bool, open: bool, on_toggle: ToggleHandler, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let words = body.split_whitespace().count();
    let title: AnyElement = if streaming {
        Spinner::new(ElementId::NamedChild(Arc::new(id.clone()), "spin".into())).color(c.text_muted).label("Thinking…").into_any_element()
    } else {
        Label::muted(format!("{} Reasoning · {} words", icons::BRAIN, words)).small().into_any_element()
    };
    let preview = if !open && streaming { Some(model::truncate_chars(body.lines().last().unwrap_or("").trim(), 120)) } else { None };
    content_row(
        Collapsible::new(id, title)
            .open(open)
            .on_toggle(move |v, w, cx| on_toggle(v, w, cx))
            .child(
                div()
                    .mt(px(4.))
                    .pl(px(12.))
                    .border_l_2()
                    .border_color(c.border_strong)
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .italic()
                    .child(body.to_string()),
            )
            .when_some(preview.filter(|p| !p.is_empty()), |col, p| {
                col.header_end(div().max_w(px(360.)).min_w_0().truncate().text_size(t.metrics.text_xs).text_color(c.text_faint).child(p))
            }),
    )
    .into_any_element()
}

pub struct ToolView<'a> {
    pub id: ElementId,
    pub name: &'a str,
    pub input: &'a serde_json::Value,
    /// `(output, is_error)`.
    pub result: Option<(&'a str, bool)>,
    pub running: bool,
    pub open: bool,
}

pub fn tool_call(v: ToolView<'_>, on_toggle: ToggleHandler, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let summary = model::tool_input_summary(v.name, v.input);
    let status: AnyElement = match (v.running, v.result) {
        (true, _) => Spinner::new(ElementId::NamedChild(Arc::new(v.id.clone()), "spin".into())).color(c.accent).into_any_element(),
        (false, Some((_, false))) => Label::new(icons::CHECK).color(LabelColor::Success).small().into_any_element(),
        (false, Some((_, true))) => Label::new(format!("{} error", icons::ERROR)).color(LabelColor::Danger).small().into_any_element(),
        (false, None) => Label::faint("no result").small().into_any_element(),
    };
    let head = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .min_w_0()
        .child(div().flex_none().text_color(c.text_faint).child(icons::TOOL))
        .child(div().flex_none().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_sm).font_weight(FontWeight::MEDIUM).text_color(c.text).child(v.name.to_string()))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(t.fonts.mono.clone())
                .text_size(t.metrics.text_sm)
                .text_color(c.text_muted)
                .child(summary),
        );
    let input_json = serde_json::to_string_pretty(v.input).unwrap_or_default();
    let body = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .mt(px(4.))
        .child(CodeBlock::new(ElementId::NamedChild(Arc::new(v.id.clone()), "in".into()), input_json).lang("input").max_height(px(220.)))
        .when_some(v.result, |d, (out, is_err)| {
            let out = if out.is_empty() { "(empty output)".to_string() } else { out.to_string() };
            let mut block = CodeBlock::new(ElementId::NamedChild(Arc::new(v.id.clone()), "out".into()), out)
                .lang(if is_err { "error" } else { "output" })
                .max_height(px(320.));
            if is_err {
                block = block.text_color(c.diff_removed_text);
            }
            d.child(block)
        });
    content_row(
        div()
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(if matches!(v.result, Some((_, true))) { c.danger.opacity(0.4) } else { c.border })
            .bg(c.surface)
            .px(px(8.))
            .py(px(3.))
            .child(Collapsible::new(v.id.clone(), head).open(v.open).on_toggle(move |o, w, cx| on_toggle(o, w, cx)).header_end(status).child(body)),
    )
    .into_any_element()
}

pub fn orphan_result(id: ElementId, output: &str, is_error: bool, open: bool, on_toggle: ToggleHandler, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let head = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .min_w_0()
        .child(div().flex_none().text_color(c.text_faint).child(icons::TOOL))
        .child(div().flex_none().text_size(t.metrics.text_sm).text_color(c.text_muted).child("tool result"))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(t.fonts.mono.clone())
                .text_size(t.metrics.text_sm)
                .text_color(if is_error { c.danger } else { c.text_faint })
                .child(model::truncate_chars(model::first_line(output), 160)),
        );
    let mut block = CodeBlock::new(ElementId::NamedChild(Arc::new(id.clone()), "out".into()), output.to_string()).max_height(px(320.));
    if is_error {
        block = block.text_color(c.diff_removed_text);
    }
    content_row(
        div()
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border)
            .bg(c.surface)
            .px(px(8.))
            .py(px(3.))
            .child(Collapsible::new(id, head).open(open).on_toggle(move |o, w, cx| on_toggle(o, w, cx)).child(div().mt(px(4.)).child(block))),
    )
    .into_any_element()
}

pub fn context(summary: &str, tokens: u32, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    content_row(
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .min_w_0()
            .text_size(t.metrics.text_sm)
            .text_color(c.text_faint)
            .child(div().flex_none().child(icons::CONTEXT))
            .child(div().flex_none().text_color(c.text_muted).child(format!("Context injected · {} tokens", model::compact_count(tokens as u64))))
            .when(!summary.is_empty(), |d| d.child(div().flex_1().min_w_0().truncate().child(format!("— {summary}")))),
    )
    .into_any_element()
}

pub fn commit(changeset: ChangesetId, summary: &str, files_changed: u32, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    content_row(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_w_0()
            .px(px(10.))
            .py(px(6.))
            .rounded(t.metrics.radius)
            .bg(c.accent_subtle)
            .text_size(t.metrics.text_sm)
            .child(div().flex_none().text_color(c.accent).child(icons::COMMIT))
            .child(div().flex_none().text_color(c.text_muted).child("Committed"))
            .child(div().flex_none().font_family(t.fonts.mono.clone()).text_color(c.accent).child(changeset.short()))
            .child(div().flex_1().min_w_0().truncate().text_color(c.text).child(summary.to_string()))
            .child(Chip::new(format!("{files_changed} file{}", if files_changed == 1 { "" } else { "s" })).icon(icons::DIFF)),
    )
    .into_any_element()
}

pub fn usage(input: u64, output: u64, cached: u64, cx: &App) -> AnyElement {
    let t = cx.theme();
    let mut s = format!("↑ {} in · ↓ {} out", model::compact_count(input), model::compact_count(output));
    if cached > 0 {
        s.push_str(&format!(" · {} cached", model::compact_count(cached)));
    }
    content_row(div().text_size(t.metrics.text_xs).text_color(t.colors.text_faint).child(s)).into_any_element()
}

/// Permission card. `resolving` = a resolution request is in flight;
/// `actionable` = false for stale pending requests (buttons hidden).
pub fn permission(request: &PermissionRequest, resolving: bool, actionable: bool, on_resolve: ResolveHandler, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let pending = request.resolution == PermissionResolution::Pending;
    let border = match &request.resolution {
        PermissionResolution::Pending => c.warning,
        PermissionResolution::Allowed { .. } => c.success.opacity(0.5),
        PermissionResolution::Denied { .. } => c.danger.opacity(0.5),
    };
    let id = request.id;
    let subject: AnyElement = match &request.subject {
        PermissionSubject::Command { command, cwd } => div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(CodeBlock::new(SharedString::from(format!("perm-cmd-{id}")), command.clone()).lang("bash").max_height(px(180.)))
            .child(Label::faint(format!("in {}", cwd.display())).small().truncate())
            .into_any_element(),
        PermissionSubject::WriteOutside { path } => {
            Label::new(format!("Write outside the workspace: {}", path.display())).mono().small().into_any_element()
        }
        PermissionSubject::Network { host } => Label::new(format!("Network access to {host}")).mono().small().into_any_element(),
        PermissionSubject::Tool { name, input } => div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(Label::new(format!("Tool `{name}`")).mono().small())
            .child(
                CodeBlock::new(SharedString::from(format!("perm-tool-{id}")), serde_json::to_string_pretty(input).unwrap_or_default())
                    .lang("json")
                    .max_height(px(180.)),
            )
            .into_any_element(),
    };
    let footer: AnyElement = if pending && !actionable {
        Label::faint("No longer pending").small().into_any_element()
    } else if pending && resolving {
        Spinner::new(SharedString::from(format!("perm-spin-{id}"))).label("Sending…").into_any_element()
    } else if pending {
        let (a, b, d) = (on_resolve.clone(), on_resolve.clone(), on_resolve);
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .child(
                Button::primary(SharedString::from(format!("perm-once-{id}")), "Allow once")
                    .size(ButtonSize::Sm)
                    .icon(icons::CHECK)
                    .on_click(move |_, w, cx| a(true, PermissionScope::Once, w, cx)),
            )
            .child(
                Button::new(SharedString::from(format!("perm-always-{id}")), "Allow always")
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
                    .tooltip(format!("Never ask again for `{}` in this project", request.signature))
                    .on_click(move |_, w, cx| b(true, PermissionScope::Category, w, cx)),
            )
            .child(
                Button::danger(SharedString::from(format!("perm-deny-{id}")), "Deny")
                    .size(ButtonSize::Sm)
                    .on_click(move |_, w, cx| d(false, PermissionScope::Once, w, cx)),
            )
            .into_any_element()
    } else {
        let (text, color) = match &request.resolution {
            PermissionResolution::Allowed { scope } => (
                match scope {
                    PermissionScope::Once => format!("{} Allowed once", icons::CHECK),
                    PermissionScope::Agent => format!("{} Allowed for this agent", icons::CHECK),
                    PermissionScope::Category => format!("{} Always allowed in this project", icons::CHECK),
                    PermissionScope::Global => format!("{} Always allowed", icons::CHECK),
                },
                LabelColor::Success,
            ),
            PermissionResolution::Denied { reason } => (
                match reason {
                    Some(r) if !r.is_empty() => format!("{} Denied: {r}", icons::ERROR),
                    _ => format!("{} Denied", icons::ERROR),
                },
                LabelColor::Danger,
            ),
            PermissionResolution::Pending => (String::new(), LabelColor::Muted),
        };
        Label::new(text).color(color).small().into_any_element()
    };
    content_row(
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(border)
            .bg(if pending { c.warning.opacity(0.06) } else { c.surface })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(Label::new(icons::WARNING).color(if pending { LabelColor::Warning } else { LabelColor::Faint }))
                    .child(Label::new(if pending { "Permission needed" } else { "Permission request" }).bold())
                    .child(div().flex_1())
                    .when(!request.signature.is_empty(), |d| d.child(Chip::new(request.signature.clone()).icon(icons::LOCK).tooltip("Signature an \"always\" approval is stored under"))),
            )
            .when(!request.reason.is_empty(), |d| d.child(Label::muted(request.reason.clone()).small()))
            .child(subject)
            .child(footer),
    )
    .into_any_element()
}

pub fn status(id: ElementId, status: &StatusRow, busy_label: &str, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    match status {
        StatusRow::Streaming => content_row(Spinner::new(id).color(c.accent).label(busy_label.to_string())).into_any_element(),
        StatusRow::Failed(error) => content_row(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .px(px(10.))
                .py(px(6.))
                .rounded(t.metrics.radius)
                .border_1()
                .border_color(c.danger.opacity(0.5))
                .bg(c.danger.opacity(0.08))
                .child(Label::new(format!("{} This turn failed", icons::ERROR)).color(LabelColor::Danger).bold().small())
                .when(!error.is_empty(), |d| d.child(Label::muted(error.clone()).small())),
        )
        .into_any_element(),
        StatusRow::Cancelled => {
            content_row(Label::faint(format!("{} Cancelled", icons::STOP)).small()).into_any_element()
        }
    }
}

pub fn top(has_more: bool, loading: bool, title: &str, on_load: ClickHandler, cx: &App) -> AnyElement {
    let t = cx.theme();
    let inner: AnyElement = if loading {
        Spinner::new("chat-load-older").label("Loading older messages…").into_any_element()
    } else if has_more {
        Button::ghost("chat-load-older-btn", "Load older messages")
            .size(ButtonSize::Sm)
            .icon(icons::REFRESH)
            .on_click(move |e, w, cx| on_load(e, w, cx))
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(2.))
            .child(Label::new(title.to_string()).bold().size(t.metrics.text_lg))
            .child(Label::faint("This is the beginning of the conversation.").small())
            .into_any_element()
    };
    div().w_full().flex().justify_center().py(px(12.)).child(inner).into_any_element()
}

pub fn empty(loading: bool, error: Option<&str>, cx: &App) -> AnyElement {
    let t = cx.theme();
    let inner: AnyElement = if loading {
        Spinner::new("chat-history-loading").label("Loading messages…").into_any_element()
    } else if let Some(e) = error {
        Label::new(format!("Could not load messages: {e}")).color(LabelColor::Danger).small().into_any_element()
    } else {
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(4.))
            .child(Label::muted("No messages yet").size(t.metrics.text_lg))
            .child(Label::faint("Send a message to start the conversation.").small())
            .into_any_element()
    };
    div().w_full().flex().justify_center().py(px(48.)).child(inner).into_any_element()
}

/// Color for a permission mode chip.
pub fn mode_color(mode: PermissionMode, cx: &App) -> Option<Hsla> {
    let c = &cx.theme().colors;
    match mode {
        PermissionMode::ReadOnly => Some(c.info),
        PermissionMode::WorkspaceWrite => None,
        PermissionMode::FullAuto => Some(c.warning),
    }
}
