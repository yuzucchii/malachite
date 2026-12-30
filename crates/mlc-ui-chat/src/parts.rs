//! Element builders for timeline rows (one function per part kind). They are
//! stateless: all state (open sets, markdown cache, in-flight permission
//! resolutions) is owned by `ChatWidget` and passed in.

use std::rc::Rc;
use std::sync::Arc;

use gpui::{AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, Pixels, Role, SharedString, Window, div, prelude::*, px};
use mlc_protocol::decision::Recommended;
use mlc_protocol::usage::HoldReason;
use mlc_protocol::*;
use mlc_ui_kit::{
    Avatar, BusyLine, Button, ButtonSize, ButtonVariant, Chip, CodeBlock, Collapsible, CopyButton, IconButton, Label, LabelColor, Markdown,
    MarkdownDoc, Spinner, Tooltip, icons, select,
};
use mlc_ui_theme::{ActiveTheme, color_for};

use crate::model::{self, StatusRow};

/// Debug selector of the hover "Copy message" button (`VisualTestContext::debug_bounds`).
pub const MESSAGE_COPY_SELECTOR: &str = "message-copy";

/// Hover group of a message row: its actions show while the row is hovered.
const TEXT_ROW_GROUP: &str = "chat-text-row";

pub(crate) fn glyph(icon: &'static str) -> gpui::Div {
    div().flex_none().font_family(icons::FONT).text_size(px(16.)).child(icon)
}

/// How wide `text` is on one line, in the font in effect where this is called (while a page is laid out).
pub(crate) fn text_width(text: &str, size: Pixels, weight: FontWeight, w: &Window) -> Pixels {
    let mut run = w.text_style().to_run(text.len());
    run.font.weight = weight;
    w.text_system().shape_line(SharedString::from(text.to_owned()), size, &[run], None).width
}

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

/// Horizontal insets come from the shared reading column, including in narrow panes.
pub fn content_row(child: impl IntoElement) -> gpui::Div {
    div().w_full().min_w_0().py(px(3.)).child(child)
}

/// Who speaks, to whom when it is for the agent of another room (`to`), and since when. `continued`: a turn that began further up and goes on here, below what others said since.
pub fn header(
    name: &str,
    author: Author,
    created_ms: Millis,
    model_name: Option<String>,
    to: Option<String>,
    continued: bool,
    actions: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let (glyph, color) = match author {
        Author::Human => (None, c.accent),
        Author::System => (Some(icons::INFO), c.text_faint),
        Author::Agent(_) => (None, color_for(name)),
    };
    let mut avatar = Avatar::new(SharedString::from(name.to_string())).size(px(24.)).color(color);
    if let Some(g) = glyph {
        avatar = avatar.glyph(g);
    }
    div()
        .flex()
        .group(HEADER_GROUP)
        .items_center()
        .gap(px(10.))
        .w_full()
        .min_w_0()
        .pt(px(32.))
        .pb(px(6.))
        .child(div().flex_none().child(avatar))
        .child(
            Label::new(name.to_string())
                .truncate()
                .size(t.metrics.prose_size())
                .bold(),
        )
        .when_some(to, |d, to| d.child(div().flex_none().debug_selector(|| HANDED_SELECTOR.into()).child(Chip::new(format!("to {to}")).icon(icons::OUTBOX))))
        .when_some(model_name, |d, name| {
            d.child(
                div()
                    .min_w_0()
                    .max_w(gpui::relative(0.42))
                    .truncate()
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_faint)
                    .child(name),
            )
        })
        .child(
            div()
                .flex_none()
                .text_color(c.text_faint)
                .text_size(t.metrics.text_xs)
                .child(if continued { format!("{} · continued", model::clock_time(created_ms)) } else { model::clock_time(created_ms) }),
        )
        .child(div().flex_1().min_w_0())
        // Out of the way until the pointer is on the line; opacity keeps them reachable with the keyboard.
        .children(actions.map(|actions| div().flex_none().opacity(0.).group_hover(HEADER_GROUP, |s| s.opacity(1.)).child(actions)))
        .into_any_element()
}

/// On the header of a message one agent wrote for another.
pub const HANDED_SELECTOR: &str = "chat-handed";

/// A person's message: a right-aligned bubble, with whom it reached under it (`reached`). While the full-width row is
/// hovered, `reuse` (the pencil) and the "Copy message" button (`copy` =
/// `(button id, raw text)`; none when the text is empty) show beside it.
pub fn prompt(
    id: ElementId,
    doc: Arc<MarkdownDoc>,
    reuse: IconButton,
    copy: Option<(ElementId, SharedString)>,
    reached: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    let t = cx.theme();
    let copy = copy.filter(|(_, raw)| !raw.is_empty());
    let actions = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(2.))
        .invisible()
        .group_hover(TEXT_ROW_GROUP, |s| s.visible())
        .child(reuse)
        .when_some(copy, |d, (copy_id, raw)| {
            d.child(CopyButton::new(copy_id, raw).tooltip("Copy message").debug_name(MESSAGE_COPY_SELECTOR))
        });
    let bubble = div()
        .id(ElementId::NamedChild(Arc::new(id.clone()), "row".into()))
        .group(TEXT_ROW_GROUP)
        .flex()
        .justify_end()
        .items_end()
        .gap(px(6.))
        .pt(px(8.))
        .pb(px(if reached.is_some() { 4. } else { 8. }))
        .w_full()
        .min_w_0()
        .child(actions)
        .child(
            div()
                .min_w_0()
                .max_w(gpui::relative(0.8))
                .px(px(18.))
                .py(px(12.))
                .bg(t.colors.surface)
                .rounded(t.metrics.radius_lg)
                .text_color(t.colors.text)
                .child(Markdown::from_doc(id, doc).text_size(t.metrics.prose_size())),
        );
    div().w_full().min_w_0().child(bubble).children(reached.map(|r| div().w_full().pb(px(4.)).child(r))).into_any_element()
}

/// Markdown text. `copy` = `(button id, raw text)`: a "Copy message" button
/// shown while the row is hovered, copying the message's raw text exactly.
pub fn text(id: ElementId, doc: Arc<MarkdownDoc>, copy: Option<(ElementId, SharedString)>, cx: &App) -> AnyElement {
    let t = cx.theme();
    let row = content_row(
        div()
            .min_w_0()
            .py(px(4.))
            .text_color(t.colors.text)
            .child(Markdown::from_doc(id.clone(), doc).text_size(t.metrics.prose_size())),
    );
    with_copy(row, id, copy, cx)
}

/// `row` with the hover "Copy message" button (`copy` = `(button id, text)`;
/// none when the text is empty). `id` names the row.
pub fn with_copy(row: gpui::Div, id: ElementId, copy: Option<(ElementId, SharedString)>, cx: &App) -> AnyElement {
    let Some((copy_id, raw)) = copy.filter(|(_, raw)| !raw.is_empty()) else {
        return row.into_any_element();
    };
    let t = cx.theme();
    let c = &t.colors;
    row.id(ElementId::NamedChild(Arc::new(id), "row".into()))
        .relative()
        .group(TEXT_ROW_GROUP)
        .child(select::solid(
            div()
                .absolute()
                .top(px(0.))
                .right(px(0.))
                .rounded(t.metrics.radius_sm)
                .border_1()
                .border_color(c.border)
                .bg(c.elevated)
                .invisible()
                .group_hover(TEXT_ROW_GROUP, |s| s.visible())
                .child(CopyButton::new(copy_id, raw).tooltip("Copy message").debug_name(MESSAGE_COPY_SELECTOR)),
        ))
        .into_any_element()
}

pub fn reasoning(id: ElementId, body: &str, streaming: bool, open: bool, on_toggle: ToggleHandler, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let words = body.split_whitespace().count();
    let title: AnyElement = if streaming {
        Spinner::new(ElementId::NamedChild(Arc::new(id.clone()), "spin".into()))
            .color(c.text_muted)
            .label("Thinking…")
            .into_any_element()
    } else {
        div()
            .flex()
            .items_center()
            .gap(px(7.))
            .min_w_0()
            .child(glyph(icons::BRAIN))
            .child(
                Label::muted(format!("Reasoning · {words} word{}", if words == 1 { "" } else { "s" }))
                    .small()
                    .truncate(),
            )
            .into_any_element()
    };
    let preview = if !open && streaming {
        Some(model::truncate_chars(body.lines().last().unwrap_or("").trim(), 120))
    } else {
        None
    };
    content_row(
        Collapsible::new(id, title)
            .accessible_name("reasoning")
            .open(open)
            .on_toggle(move |v, w, cx| on_toggle(v, w, cx))
            .child(
                div()
                    .mt(px(6.))
                    .ml(px(6.))
                    .pl(px(16.))
                    .border_l_1()
                    .border_color(c.border_strong)
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .line_height((t.metrics.text_sm * 1.6).round())
                    .child(select::words("body", body.to_string())),
            )
            .when_some(preview.filter(|p| !p.is_empty()), |col, p| {
                col.header_end(
                    div()
                        .max_w(gpui::relative(0.52))
                        .min_w_0()
                        .truncate()
                        .text_size(t.metrics.text_xs)
                        .text_color(c.text_faint)
                        .child(p),
                )
            }),
    )
    .into_any_element()
}

pub struct ToolView<'a> {
    pub first: bool,
    pub last: bool,
    pub id: ElementId,
    pub name: &'a str,
    pub input: &'a serde_json::Value,
    /// `(output, is_error)`.
    pub result: Option<(&'a str, bool)>,
    pub running: bool,
    /// Its result is on the way, but the turn has gone on below: neither a spinner nor "No result".
    pub settling: bool,
    pub open: bool,
}

/// Use one vocabulary in the transcript and in the tool history.
pub fn tool_label(name: &str) -> &str {
    match model::own_tool(name) {
        "run_code" => "Code",
        "search_symbols" | "Grep" | "grep" => "Search",
        "Glob" | "glob" => "Find files",
        "edit_file" | "Edit" => "Edit",
        "write_file" | "Write" => "Write",
        "read_file" | "Read" => "Read",
        "bash" | "Bash" | "shell" | "exec_command" => "Run",
        "run_tests" => "Run tests",
        "merge_branch" => "Merge",
        "merge_conflicts" => "Merge conflicts",
        "show_version" => "Show version",
        "resolve_conflict" => "Settle conflict",
        "finish_merge" => "Finish merge",
        "assign_task" => "Task for",
        "nudge_agent" | "ask_child" => "Message to",
        "goal_set" => "Goal for",
        "goal_clear" => "End the goal of",
        "nudge_set" => "Check-ins for",
        "nudge_off" => "Stop check-ins for",
        "watch_add" => "Watch",
        "watch_rm" => "Stop watching",
        "watch_list" => "Goals and check-ins",
        "agent_on" => "Bring online",
        "agent_status" => "Who does what",
        "list_children" => "Its agents",
        "spawn_agent" => "New agent",
        "fire_child" => "Let go",
        "finish_task" => "Finish task",
        "schedule_add" => "Schedule",
        "schedule_list" => "Schedules",
        "schedule_remove" => "Remove schedule",
        _ => name,
    }
}

pub fn tool_icon(name: &str) -> &'static str {
    match model::own_tool(name) {
        "run_code" => icons::CODE,
        "search_symbols" | "Grep" | "grep" | "Glob" | "glob" => icons::SEARCH,
        "edit_file" | "Edit" | "Write" | "write_file" => icons::PENCIL,
        "read_file" | "Read" => icons::FILE,
        "bash" | "Bash" | "shell" | "exec_command" | "run_tests" => icons::TERMINAL,
        "merge_branch" | "merge_conflicts" | "show_version" | "resolve_conflict" | "finish_merge" => icons::BRANCH,
        "assign_task" | "nudge_agent" | "ask_child" => icons::OUTBOX,
        "goal_set" | "goal_clear" | "nudge_set" | "nudge_off" | "watch_add" | "watch_rm" | "watch_list" => icons::BELL,
        "agent_on" | "agent_status" | "list_children" => icons::ROBOT,
        "spawn_agent" => icons::SPAWN,
        "fire_child" => icons::FIRE_AGENT,
        "finish_task" => icons::CHECK,
        "schedule_add" | "schedule_list" | "schedule_remove" => icons::CLOCK,
        _ => icons::TOOL,
    }
}

/// Whether a tool works on one file, which its row then names first and the folder after it.
fn is_file_tool(name: &str) -> bool {
    matches!(model::own_tool(name), "read_file" | "Read" | "edit_file" | "Edit" | "MultiEdit" | "write_file" | "Write" | "NotebookEdit")
}

/// `src/a/b.rs` → (`b.rs`, `src/a`).
fn split_path(path: &str) -> (&str, Option<&str>) {
    match path.rsplit_once(['/', '\\']) {
        Some((dir, file)) if !file.is_empty() && !dir.is_empty() => (file, Some(dir)),
        _ => (path, None),
    }
}

fn tool_heading(name: &str, summary: String, cx: &App) -> gpui::Div {
    let t = cx.theme();
    let (main, folder) = if is_file_tool(name) { split_path(&summary) } else { (summary.as_str(), None) };
    let (main, folder) = (main.to_owned(), folder.map(str::to_owned));
    let in_folder = folder.is_some();
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .min_w_0()
        .child(glyph(tool_icon(name)).text_size(px(14.)).text_color(t.colors.text_faint))
        .child(
            div()
                .flex_none()
                .max_w(gpui::relative(0.45))
                .truncate()
                .text_size(t.metrics.text_sm)
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.colors.text)
                .child(tool_label(name).to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(8.))
                .font_family(t.fonts.mono.clone())
                .text_size(t.metrics.text_xs)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .when(in_folder, |d| d.flex_none().max_w(gpui::relative(0.7)))
                        .text_color(t.colors.text_muted)
                        .child(main),
                )
                .when_some(folder, |d, folder| {
                    d.child(div().flex_1().min_w_0().truncate().text_color(t.colors.text_faint.opacity(0.65)).child(folder))
                }),
        )
}

fn tool_frame(content: Collapsible, error: bool, first: bool, last: bool, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    // Keep separate list entries for disclosure and remeasurement, with one
    // shared surface for adjacent calls in a single message.
    div()
        .w_full()
        .min_w_0()
        .when(first, |d| d.pt(t.metrics.gap))
        .when(last, |d| d.pb(t.metrics.gap))
        .child(
            div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .bg(if error { c.surface.blend(c.danger.opacity(0.07)) } else { c.surface })
                .border_color(c.border)
                .border_x_1()
                .border_t_1()
                .when(first, |d| d.rounded_t(t.metrics.radius))
                .when(last, |d| d.border_b_1().rounded_b(t.metrics.radius))
                .child(content.embedded()),
        )
        .into_any_element()
}

/// Hover group of a message's header line.
const HEADER_GROUP: &str = "chat-message-header";

/// The panels of an opened call: inset, one under the other.
fn panels(children: impl IntoIterator<Item = AnyElement>) -> gpui::Div {
    div().flex().flex_col().min_w_0().gap(px(8.)).px(px(12.)).pt(px(4.)).pb(px(12.)).children(children)
}

/// Every line of a numbered block is laid out on its own, on every frame: longer files stay one plain text.
const NUMBERED_LINES: usize = 200;
const NUMBERED_BYTES: usize = 24 * 1024;

/// What a file reader printed (`  12→code` or `  12<tab>code`), as its first line's number and the code alone. `None`
/// when a line has no number or the numbers do not follow each other.
fn numbered(output: &str) -> Option<(usize, String)> {
    if output.len() > NUMBERED_BYTES || output.lines().nth(NUMBERED_LINES).is_some() {
        return None;
    }
    let mut first = None;
    let mut code = String::with_capacity(output.len());
    for (ix, line) in output.lines().enumerate() {
        let (number, text) = line.split_once(['→', '\t'])?;
        let number: usize = number.trim_start().parse().ok()?;
        if number != *first.get_or_insert(number) + ix {
            return None;
        }
        if ix > 0 {
            code.push('\n');
        }
        code.push_str(text);
    }
    Some((first?, code))
}

/// The lines an edit takes out and puts in, as a diff; the lines both share at its start and end are its context.
fn edit_diff(old: &str, new: &str) -> String {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let shared = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let room = old.len().min(new.len()) - shared;
    let tail = old.iter().rev().zip(new.iter().rev()).take(room).take_while(|(a, b)| a == b).count();
    let context = |l: &&str| format!(" {l}");
    let mut lines: Vec<String> = old[..shared].iter().map(context).collect();
    lines.extend(old[shared..old.len() - tail].iter().map(|l| format!("-{l}")));
    lines.extend(new[shared..new.len() - tail].iter().map(|l| format!("+{l}")));
    lines.extend(old[old.len() - tail..].iter().map(context));
    lines.join("\n")
}

/// The edits of a call, as one diff. `None` when it is no edit, or a very long one.
fn changes(input: &serde_json::Value) -> Option<String> {
    let one = |v: &serde_json::Value| Some(edit_diff(v.get("old_string")?.as_str()?, v.get("new_string")?.as_str()?));
    let diff = match input.get("edits").and_then(|v| v.as_array()) {
        Some(edits) if !edits.is_empty() => {
            let all: Option<Vec<String>> = edits.iter().map(one).collect();
            all?.into_iter().enumerate().map(|(i, d)| format!("@@ {} @@\n{d}", i + 1)).collect::<Vec<_>>().join("\n")
        }
        _ => one(input)?,
    };
    (diff.lines().nth(300).is_none()).then_some(diff)
}

/// A call's short settings besides the one its row shows already. `None` when a value is too long or nested for a line.
fn facts(summary: &str, input: &serde_json::Value) -> Option<Vec<(String, String)>> {
    let mut out = Vec::new();
    for (key, value) in input.as_object()? {
        let text = match value {
            serde_json::Value::Null => continue,
            serde_json::Value::String(s) if s.len() <= 120 && !s.contains('\n') => s.clone(),
            serde_json::Value::Number(_) | serde_json::Value::Bool(_) => value.to_string(),
            _ => return None,
        };
        if text != summary {
            out.push((key.replace('_', " "), text));
        }
    }
    Some(out)
}

fn facts_line(facts: Vec<(String, String)>, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    div()
        .flex()
        .flex_wrap()
        .min_w_0()
        .gap_x(px(16.))
        .gap_y(px(2.))
        .px(px(12.))
        .py(px(2.))
        .text_size(t.metrics.text_xs)
        .children(facts.into_iter().enumerate().map(|(ix, (key, value))| {
            div()
                .flex()
                .min_w_0()
                .gap(px(6.))
                .child(div().flex_none().text_color(c.text_faint.opacity(0.75)).child(key))
                .child(
                    div()
                        .min_w_0()
                        .font_family(t.fonts.mono.clone())
                        .text_color(c.text_muted)
                        .child(select::words(("fact", ix), value)),
                )
        }))
        .into_any_element()
}

/// The panels of a call's input: the command as shell, an edit as a diff, a written file as code, short settings as one
/// line (nothing when the row shows them all already), anything else as [`tool_input`] has it.
fn input_panels(id: &ElementId, name: &str, summary: &str, input: &serde_json::Value, answered: bool, cx: &App) -> Vec<AnyElement> {
    let block = |text: String| CodeBlock::new(ElementId::NamedChild(Arc::new(id.clone()), "in".into()), text).embedded().max_height(px(220.));
    let text = |keys: &[&str]| keys.iter().find_map(|k| input.get(k)?.as_str()).map(str::to_owned);
    let path = text(&["file_path", "path", "notebook_path"]).unwrap_or_default();
    let own = model::own_tool(name);
    if matches!(own, "bash" | "Bash" | "shell" | "exec_command")
        && let Some(command) = text(&["command", "cmd"])
    {
        let rest: serde_json::Map<_, _> =
            input.as_object().into_iter().flatten().filter(|(k, _)| *k != "command" && *k != "cmd").map(|(k, v)| (k.clone(), v.clone())).collect();
        let facts = facts(summary, &serde_json::Value::Object(rest)).filter(|f| !f.is_empty());
        let command = block(command).lang("Command").syntax("bash").into_any_element();
        return facts.map(|f| facts_line(f, cx)).into_iter().chain([command]).collect();
    }
    if matches!(own, "edit_file" | "Edit" | "MultiEdit")
        && let Some(diff) = changes(input)
    {
        let all = input.get("replace_all").and_then(|v| v.as_bool()) == Some(true);
        let note = all.then(|| facts_line(vec![("replace all".into(), "true".into())], cx));
        return note.into_iter().chain([block(diff).lang("Changes").diff(true).nowrap().max_height(px(320.)).into_any_element()]).collect();
    }
    if matches!(own, "write_file" | "Write")
        && let Some(content) = text(&["content"])
    {
        let language = if content.len() <= NUMBERED_BYTES { mlc_ui_kit::fence_language(&path).to_owned() } else { String::new() };
        return vec![block(content).lang("Content").syntax(language).max_height(px(320.)).into_any_element()];
    }
    if model::program_of(name, input).is_none()
        && let Some(facts) = facts(summary, input)
        && (answered || !facts.is_empty())
    {
        return if facts.is_empty() { Vec::new() } else { vec![facts_line(facts, cx)] };
    }
    let (lang, code) = tool_input(name, input);
    let language = if lang == "Input" { "json".to_owned() } else { lang.clone() };
    let language = if code.len() <= NUMBERED_BYTES { language } else { String::new() };
    vec![block(code).lang(lang).syntax(language).into_any_element()]
}

/// `file`: the file whose text the output is, with line numbers.
fn tool_output(id: ElementId, output: &str, error: bool, file: Option<&str>, cx: &App) -> CodeBlock {
    let id = ElementId::NamedChild(Arc::new(id), "out".into());
    if let Some(file) = file.filter(|_| !error)
        && let Some((first, code)) = numbered(output)
    {
        let language = mlc_ui_kit::fence_language(file).to_owned();
        return CodeBlock::new(id, code).embedded().lang("Output").syntax(language).line_numbers(true).nowrap().first_line(first).max_height(px(320.));
    }
    let text = if output.is_empty() { "(empty output)" } else { output };
    let block = CodeBlock::new(id, text.to_string())
        .embedded()
        .lang(if error { "Error" } else { "Output" })
        .max_height(px(320.));
    if error {
        block.text_color(cx.theme().colors.diff_removed_text)
    } else {
        block
    }
}

pub fn tool_call(v: ToolView<'_>, on_toggle: ToggleHandler, cx: &App) -> AnyElement {
    let c = &cx.theme().colors;
    let summary = model::tool_summary(v.name, v.input, v.result.map(|(output, _)| output));
    let (state, status): (&str, AnyElement) = match (v.running, v.result) {
        (true, _) => (
            "running",
            Spinner::new(ElementId::NamedChild(Arc::new(v.id.clone()), "spin".into()))
                .color(c.accent)
                .into_any_element(),
        ),
        (false, Some((_, false))) => ("completed", glyph(icons::CHECK).text_size(px(13.)).text_color(c.success.opacity(0.7)).into_any_element()),
        (false, Some((_, true))) => ("failed", glyph(icons::ERROR).text_size(px(14.)).text_color(c.danger).into_any_element()),
        (false, None) if v.settling => ("done", div().into_any_element()),
        (false, None) => ("no result", Label::faint("No result").small().into_any_element()),
    };
    let description = format!("{} · {summary} · {state}", tool_label(v.name));
    let heading = tool_heading(v.name, summary.clone(), cx);
    let mut disclosure = Collapsible::new(v.id.clone(), heading)
        .accessible_name(description)
        .open(v.open)
        .on_toggle(move |o, w, cx| on_toggle(o, w, cx))
        .header_end(status);
    if v.open {
        let mut body = input_panels(&v.id, v.name, &summary, v.input, v.result.is_some(), cx);
        if let Some((output, error)) = v.result {
            let reads = matches!(model::own_tool(v.name), "read_file" | "Read");
            let file = ["file_path", "path"].iter().find_map(|k| v.input.get(k)?.as_str()).filter(|_| reads);
            body.push(tool_output(v.id, output, error, file, cx).into_any_element());
        }
        disclosure = disclosure.child(panels(body));
    }
    tool_frame(disclosure, matches!(v.result, Some((_, true))), v.first, v.last, cx)
}

/// What an opened call shows as its input: a program as code, anything else as its JSON.
fn tool_input(name: &str, input: &serde_json::Value) -> (String, String) {
    let paths = |key: &str| input.get(key).and_then(|v| v.as_array()).map(|v| v.iter().filter_map(|p| p.as_str()).map(str::to_string).collect::<Vec<_>>());
    match model::program_of(name, input) {
        Some((lang, code)) => (lang.to_string(), code.to_string()),
        // What a landing changes, a file per line (the card's reason says which branch goes where).
        None if model::own_tool(name) == "merge_branch" && paths("files").is_some() => {
            let gone = paths("removed").unwrap_or_default().into_iter().map(|p| format!("{p} (removed)"));
            ("Files".to_string(), paths("files").unwrap_or_default().into_iter().chain(gone).collect::<Vec<_>>().join("\n"))
        }
        None => ("Input".to_string(), serde_json::to_string_pretty(input).unwrap_or_default()),
    }
}

pub fn orphan_result(id: ElementId, output: &str, is_error: bool, open: bool, on_toggle: ToggleHandler, cx: &App) -> AnyElement {
    let label = if is_error { "Tool error" } else { "Tool result" };
    let head = tool_heading(label, model::truncate_chars(model::first_line(output), 160), cx);
    let disclosure = Collapsible::new(id.clone(), head)
        .accessible_name(label)
        .open(open)
        .on_toggle(move |o, w, cx| on_toggle(o, w, cx))
        .when(open, |d| d.child(panels([tool_output(id, output, is_error, None, cx).into_any_element()])));
    tool_frame(disclosure, is_error, true, true, cx)
}

/// Prefix of the notice `mlc-agent::compaction` posts when it summarized older turns.
const SUMMARY_PREFIX: &str = "Compacted ";

/// How many turns a summary notice says it replaced ("Compacted 12 earlier turns into a summary").
/// `None` when the text is not a summary notice at all (the repository map and memory notices).
pub fn summary_turns(summary: &str) -> Option<Option<u32>> {
    let rest = summary.strip_prefix(SUMMARY_PREFIX)?;
    Some(rest.split_whitespace().next().and_then(|n| n.parse().ok()))
}

/// The text of a summary notice.
pub fn summary_line(turns: Option<u32>, tokens: u32) -> String {
    let t = model::compact_count(tokens as u64);
    match turns {
        Some(n) => format!("Earlier turns summarized: {n} {} -> ~{t} tokens", if n == 1 { "turn" } else { "turns" }),
        None => format!("Earlier turns summarized -> ~{t} tokens"),
    }
}

/// What the expanded summary notice explains.
pub const SUMMARY_DETAIL: &str = "The full conversation is kept; the model sees this summary instead";

pub fn context(id: ElementId, summary: &str, tokens: u32, cx: &App) -> AnyElement {
    match summary_turns(summary) {
        Some(turns) => summary_notice(id, turns, tokens, cx),
        None => context_notice(id, summary, tokens, cx),
    }
}

/// A summary of earlier turns: its own icon and an accent so it is not mistaken for the repository map.
/// Expands (uncontrolled) to say nothing was deleted.
fn summary_notice(id: ElementId, turns: Option<u32>, tokens: u32, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let line = summary_line(turns, tokens);
    let head = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .min_w_0()
        .text_size(t.metrics.text_xs)
        .child(glyph(icons::COMPACT).text_size(px(15.)).text_color(c.text_faint))
        .child(div().flex_1().min_w_0().truncate().text_color(c.text_muted).child(line.clone()));
    content_row(
        Collapsible::new(id, head)
            .accessible_name(line)
            .default_open(false)
            .child(
                div()
                    .pl(px(21.))
                    .pb(px(2.))
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_faint)
                    .child(SUMMARY_DETAIL),
            ),
    )
    .into_any_element()
}

fn context_notice(id: ElementId, summary: &str, tokens: u32, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    content_row(
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .min_w_0()
            .text_size(t.metrics.text_xs)
            .text_color(c.text_faint)
            .id(id)
            .tooltip(Tooltip::text(format!("{tokens} context tokens · {summary}")))
            .child(glyph(icons::CONTEXT).text_size(px(15.)))
            .child(
                div()
                    .flex_none()
                    .text_color(c.text_muted)
                    .child(format!("Context · {} tokens", model::compact_count(tokens as u64))),
            )
            .when(!summary.is_empty(), |d| {
                d.child(div().flex_1().min_w_0().truncate().child(format!("· {summary}")))
            }),
    )
    .into_any_element()
}

pub fn commit(id: ElementId, changeset: ChangesetId, summary: &str, files_changed: u32, compact: bool, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    content_row(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_w_0()
            .px(px(12.))
            .py(px(8.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border)
            .bg(c.surface)
            .text_size(t.metrics.text_sm)
            .id(id)
            .role(gpui::Role::Button)
            .aria_label(format!("Copy commit ID · {summary}"))
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .focus_visible({
                let focus = c.focus;
                move |d| d.border_color(focus)
            })
            .hover({
                let bg = c.elevated;
                move |d| d.bg(bg)
            })
            .tooltip(Tooltip::text(format!("Copy commit ID · {} · {summary}", changeset.short())))
            .on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(changeset.to_hex())))
            .child(glyph(icons::COMMIT).text_color(c.success))
            .when(!compact, |d| {
                d.child(div().min_w_0().truncate().text_color(c.text_muted).child("Committed"))
            })
            .child(
                div()
                    .flex_none()
                    .font_family(t.fonts.mono.clone())
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_faint)
                    .child(if compact {
                        changeset.short().chars().take(7).collect::<String>()
                    } else {
                        changeset.short().to_string()
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(c.text)
                    .child(summary.to_string()),
            )
            .child(
                Chip::new(if compact {
                    files_changed.to_string()
                } else {
                    format!("{files_changed} file{}", if files_changed == 1 { "" } else { "s" })
                })
                .icon(icons::DIFF),
            ),
    )
    .into_any_element()
}

pub fn usage(input: u64, output: u64, cached: u64, cx: &App) -> AnyElement {
    let t = cx.theme();
    let metric = |count: u64, label: &'static str| {
        div()
            .flex()
            .flex_none()
            .gap(px(4.))
            .items_center()
            .child(model::compact_count(count))
            .child(label)
    };
    content_row(
        div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(12.))
            .text_size(t.metrics.text_xs)
            .text_color(t.colors.text_faint)
            .child(metric(input, "in"))
            .child(metric(output, "out"))
            .when(cached > 0, |d| d.child(metric(cached, "cached"))),
    )
    .into_any_element()
}

/// What the permission card says beyond the request itself (docs/specs/skills.md section 7).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermissionNote {
    /// The agent asked the same thing again while this card was open (the daemon joins repeats to one card).
    pub repeats: usize,
    /// The agent is paused on this request (its state is `AwaitingPermission` for it): what is held is the turn.
    pub holding: bool,
}

/// Debug selector of a card's deadline chip ("If you don't answer by 4:12 pm (27 min): Allow once").
pub const DEADLINE_SELECTOR: &str = "card-deadline";
/// Debug selector of a card's "Wait for me" link.
pub const WAIT_FOR_ME_SELECTOR: &str = "card-wait-for-me";
/// Debug selector of a nudge row (a message the harness sent to keep an agent going).
pub const NUDGE_ROW_SELECTOR: &str = "chat-nudge-row";

/// The chip of a card waiting for the owner (docs/specs/autonomy.md §5.5): "If you don't answer by 4:12 pm (27 min):
/// Allow once" with a clock (warning colored in the last minute) and, while there is a deadline, a small "Wait for me"
/// that removes it. Without a deadline: "Recommended: Allow once".
pub fn deadline_row(key: impl std::fmt::Display, chip: &mlc_ui_state::DeadlineChip, on_wait: Option<ClickHandler>, cx: &App) -> AnyElement {
    let c = &cx.theme().colors;
    let tip = match &chip.instead {
        Some(i) => format!("{}\nThe agent is told: {i}", chip.text),
        None if chip.left_ms.is_some() => format!("{}\nThe harness takes the highlighted option when the time runs out.", chip.text),
        None => format!("{}\nThe highlighted option is the one the harness would take.", chip.text),
    };
    let color = if chip.urgent { c.warning } else { c.text_muted };
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .min_w_0()
        .child(
            div()
                .min_w_0()
                .debug_selector(|| DEADLINE_SELECTOR.into())
                .child(Chip::new(chip.text.clone()).id(SharedString::from(format!("deadline-{key}"))).icon(icons::CLOCK).color(color).tooltip(tip)),
        )
        .when_some(on_wait.filter(|_| chip.left_ms.is_some()), |d, on_wait| {
            d.child(
                div().debug_selector(|| WAIT_FOR_ME_SELECTOR.into()).child(
                    Button::ghost(SharedString::from(format!("wait-for-me-{key}")), "Wait for me")
                        .size(ButtonSize::Sm)
                        .tooltip("Remove the deadline of this one prompt: it waits until you answer")
                        .on_click(move |ev, w, cx| on_wait(ev, w, cx)),
                ),
            )
        })
        .into_any_element()
}

/// A nudge (docs/specs/autonomy.md §3.7): one compact system row with a "nudge" badge, its author and the text on one
/// line (the whole text in the tooltip), so check-ins don't crowd the room.
pub fn nudge_row(id: ElementId, author: &str, text: &str, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let line = model::truncate_chars(text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ").replace("**", "").replace('*', "").as_str(), 240);
    content_row(
        div()
            .id(id)
            .debug_selector(|| NUDGE_ROW_SELECTOR.into())
            .flex()
            .items_center()
            .gap(px(8.))
            .min_w_0()
            .py(px(3.))
            .text_size(t.metrics.text_sm)
            .text_color(c.text_muted)
            .tooltip(Tooltip::text(text.to_string()))
            .aria_label(format!("Nudge from {author}: {text}"))
            .child(Chip::new("nudge").icon(icons::BELL))
            .child(div().flex_none().text_color(c.text_faint).child(author.to_string()))
            .child(div().flex_1().min_w_0().truncate().child(line)),
    )
    .into_any_element()
}

/// Permission card with the held state and the repeat count. `resolving` = a resolution request is in flight;
/// `actionable` = false for stale pending requests (buttons hidden). "The agent is waiting on this", "Asked 3 times, one
/// card", and for an owner denial "Remembered: the agent will not ask again until you write to it".
///
/// A pending card shows its deadline chip with "Wait for me" (`on_wait`; autonomy.md §5.5), and the recommended option
/// is the highlighted button: "Allow once" for an asked command, "Deny" for a strict one.
pub fn permission_card(
    request: &PermissionRequest,
    note: &PermissionNote,
    resolving: bool,
    actionable: bool,
    on_resolve: ResolveHandler,
    on_wait: Option<ClickHandler>,
    cx: &App,
) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let pending = request.resolution == PermissionResolution::Pending;
    let id = request.id;
    let metadata = |kind: &'static str, icon: &'static str, text: String| {
        div()
            .id(SharedString::from(format!("perm-{kind}-{id}")))
            .flex()
            .items_center()
            .min_w_0()
            .gap(px(7.))
            .text_size(t.metrics.text_xs)
            .text_color(c.text_muted)
            .tooltip(Tooltip::text(text.clone()))
            .child(glyph(icon).text_color(c.text_faint))
            .child(div().flex_1().min_w_0().truncate().child(text))
    };
    let subject: AnyElement = match &request.subject.shown() {
        PermissionSubject::Command { command, cwd } => div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                CodeBlock::new(SharedString::from(format!("perm-cmd-{id}")), command.clone())
                    .lang("bash")
                    .max_height(px(180.)),
            )
            .child(metadata("cwd", icons::FOLDER, format!("Folder · {}", cwd.display())))
            .into_any_element(),
        PermissionSubject::WriteOutside { path } => {
            CodeBlock::new(SharedString::from(format!("perm-file-{id}")), path.display().to_string())
                .lang("Write outside workspace")
                .max_height(px(120.))
                .into_any_element()
        }
        PermissionSubject::Network { host } => CodeBlock::new(SharedString::from(format!("perm-host-{id}")), host.clone())
            .lang("Connect to host")
            .max_height(px(120.))
            .into_any_element(),
        PermissionSubject::Tool { name, input } => div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(Label::new(tool_label(name).to_string()).mono().small())
            .child(
                CodeBlock::new(SharedString::from(format!("perm-tool-{id}")), tool_input(name, input).1)
                .lang(match tool_input(name, input).0 {
                    kind if kind == "Input" => "json".to_string(),
                    kind => kind,
                })
                .max_height(px(180.)),
            )
            .into_any_element(),
    };
    let footer: AnyElement = if pending && !actionable {
        Label::faint("No longer pending").small().into_any_element()
    } else if pending && resolving {
        Spinner::new(SharedString::from(format!("perm-spin-{id}")))
            .label("Sending…")
            .into_any_element()
    } else if pending {
        let (a, b, d) = (on_resolve.clone(), on_resolve.clone(), on_resolve);
        let deny_first = matches!(request.recommended, Some(Recommended::Deny { .. }));
        let deadline = mlc_ui_state::deadline_chip(request.deadline_ms, request.recommended.as_ref(), now_ms());
        let allow = if deny_first {
            Button::new(SharedString::from(format!("perm-once-{id}")), "Allow once").variant(ButtonVariant::Outline)
        } else {
            Button::primary(SharedString::from(format!("perm-once-{id}")), "Allow once")
        };
        let deny = if deny_first {
            Button::danger(SharedString::from(format!("perm-deny-{id}")), "Deny").icon(icons::CLOSE)
        } else {
            Button::ghost(SharedString::from(format!("perm-deny-{id}")), "Deny")
        };
        let buttons = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(
                allow
                    .size(ButtonSize::Sm)
                    .icon(icons::CHECK)
                    .on_click(move |_, w, cx| a(true, PermissionScope::Once, w, cx)),
            )
            .child(
                Button::new(SharedString::from(format!("perm-always-{id}")), "Always allow")
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
                    .tooltip(format!("Always allow {} in this project", request.signature))
                    .on_click(move |_, w, cx| b(true, PermissionScope::Category, w, cx)),
            )
            .child(div().flex_1())
            .child(
                deny
                    .size(ButtonSize::Sm)
                    .on_click(move |_, w, cx| d(false, PermissionScope::Once, w, cx)),
            );
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .min_w_0()
            .when_some(deadline, |d, chip| d.child(deadline_row(id, &chip, on_wait, cx)))
            .child(buttons)
            .into_any_element()
    } else {
        let (text, color) = match &request.resolution {
            PermissionResolution::Allowed { scope } => (
                match scope {
                    PermissionScope::Once => "Allowed once".to_string(),
                    PermissionScope::Agent => "Allowed for this agent".to_string(),
                    PermissionScope::Category => "Always allowed in this project".to_string(),
                    PermissionScope::Global => "Always allowed".to_string(),
                },
                LabelColor::Success,
            ),
            PermissionResolution::Denied { reason } => (
                match reason {
                    Some(r) if !r.is_empty() => format!("Denied: {r}"),
                    _ => "Denied".to_string(),
                },
                LabelColor::Danger,
            ),
            PermissionResolution::Pending => (String::new(), LabelColor::Muted),
        };
        let text = if request.decided_by_timeout { format!("{text} (decided by timeout)") } else { text };
        let remembered = crate::chat::remembered_denial(&request.resolution);
        div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(Label::new(text).color(color).small())
            .children(remembered.map(|r| Label::faint(r).small()))
            .into_any_element()
    };
    let (title, icon, accent) = match request.resolution {
        PermissionResolution::Pending if !actionable => ("Permission expired", icons::INFO, c.text_muted),
        PermissionResolution::Pending => ("Permission requested", icons::SHIELD, c.warning),
        PermissionResolution::Allowed { .. } => ("Permission granted", icons::CHECK, c.success),
        PermissionResolution::Denied { .. } => ("Permission denied", icons::ERROR, c.danger),
    };
    content_row(
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .w_full()
            .rounded(t.metrics.radius_lg)
            .border_1()
            .border_color(if pending && actionable {
                accent.opacity(0.35)
            } else {
                c.border
            })
            .bg(c.surface)
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(px(12.))
                    .p(px(18.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .min_w_0()
                            .child(glyph(icon).text_color(accent).text_size(px(18.)))
                            .child(Label::new(title).bold().size(t.metrics.prose_size())),
                    )
                    .when(!request.reason.is_empty(), |d| {
                        d.child(
                            div()
                                .text_size(t.metrics.text_sm)
                                .text_color(c.text_muted)
                                .line_height((t.metrics.text_sm * 1.5).round())
                                .child(select::words("reason", request.why())),
                        )
                    })
                    .when(pending && actionable && (note.holding || note.repeats > 0), |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.))
                                .when(note.holding, |d| {
                                    d.child(
                                        Chip::new("Held: the agent waits for your answer")
                                            .icon(icons::PAUSE)
                                            .color(c.warning)
                                            .tooltip("It does nothing else on this request until you decide"),
                                    )
                                })
                                .when(note.repeats > 0, |d| {
                                    d.child(
                                        Chip::new(format!("Asked {} more times, one card", note.repeats))
                                            .tooltip("Identical requests join this card instead of creating new ones"),
                                    )
                                }),
                        )
                    })
                    .child(subject)
                    .when(!request.signature.is_empty(), |d| {
                        d.child(metadata("scope", icons::LOCK, format!("Rule · {}", request.signature)))
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .px(px(18.))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(c.border)
                    .child(footer),
            ),
    )
    .into_any_element()
}

/// A one-line row for a pending request that repeats an older pending one: the answer is given on the first card.
pub fn permission_twin(request: &PermissionRequest, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    content_row(
        div()
            .id(SharedString::from(format!("perm-twin-{}", request.id)))
            .flex()
            .items_center()
            .gap(px(8.))
            .min_w_0()
            .px(px(10.))
            .py(px(6.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border)
            .child(glyph(icons::SHIELD).text_color(c.text_faint))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .child(Label::muted(format!("Same request again: {}. Answer the first card.", model::truncate_chars(&request.signature, 80))).small().truncate()),
            ),
    )
    .into_any_element()
}

/// What the busy line of a streaming message shows (`* Sprouting… (4m 26s · ↓ 12.6k tokens · thinking with high effort)`).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Busy {
    /// When the message began (epoch milliseconds).
    pub started_ms: u64,
    /// Tokens written so far, estimated from the text while the turn runs.
    pub tokens: u64,
    /// `thinking with high effort`, `thinking on Pragma`, `running bash`, ...
    pub note: Option<String>,
}

impl Busy {
    /// For the streaming message `m` of an agent in `state` running with `effort`.
    pub fn of(m: &Message, state: Option<&AgentState>, effort: Option<&str>) -> Self {
        let mut chars = 0usize;
        let mut reported = 0u64;
        for p in &m.parts {
            match p {
                Part::Text { text } | Part::Reasoning { text } => chars += text.len(),
                Part::ToolCall { input, .. } => chars += input.to_string().len(),
                Part::Usage { output_tokens, .. } => reported += output_tokens,
                _ => {}
            }
        }
        let note = match state {
            Some(AgentState::RunningTool { name }) => Some(format!("running {name}")),
            Some(AgentState::AwaitingPermission { .. }) => Some("waiting for permission".to_string()),
            Some(AgentState::Thinking) => Some(match effort.map(str::trim).filter(|e| !e.is_empty() && *e != "none") {
                e if mlc_protocol::pragma::is_pragma(e) => "thinking on Pragma".to_string(),
                Some(e) => format!("thinking with {e} effort"),
                None => "thinking".to_string(),
            }),
            _ => None,
        };
        Busy { started_ms: m.created_ms, tokens: reported.max(chars as u64 / 4), note }
    }
}

pub fn status(id: ElementId, status: &StatusRow, busy: &Busy, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    match status {
        StatusRow::Streaming => {
            let line = BusyLine::new(id, busy.started_ms).tokens(busy.tokens).color(c.accent);
            content_row(match &busy.note {
                Some(n) => line.note(n.clone()),
                None => line,
            })
            .into_any_element()
        }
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
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(glyph(icons::ERROR).text_color(c.danger))
                        .child(Label::new("This turn failed").color(LabelColor::Danger).bold().small()),
                )
                .when(!error.is_empty(), |d| d.child(Label::muted(error.clone()).small().selectable(id))),
        )
        .into_any_element(),
        StatusRow::Cancelled => content_row(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(glyph(icons::STOP).text_color(c.text_faint))
                .child(Label::faint("Cancelled").small()),
        )
        .into_any_element(),
    }
}

/// Debug selector of the hold bar above the composer (tests only).
pub const HOLD_BAR_SELECTOR: &str = "chat-hold-bar";
/// Debug selectors of the hold bar's buttons (tests only).
pub const HOLD_RESUME_SELECTOR: &str = "chat-hold-resume";
pub const HOLD_RAISE_SELECTOR: &str = "chat-hold-raise";
pub const HOLD_CANCEL_SELECTOR: &str = "chat-hold-cancel";

/// What the hold bar's first button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldOffer {
    /// Resume now: a limit's wait, a pause near the limit, or a cap that was raised since.
    Resume,
    /// Raise cap…: the agent stands at its dollar cap.
    RaiseCap,
}

/// A button of the hold bar that was pressed and is not answered yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldAction {
    Resume,
    Cancel,
}

/// The hold bar (docs/specs/usage.md §5): in the busy line's place above the composer, never with it. Why the room's
/// agent waits and what the owner can do: "Waiting for Claude's 5-hour limit · resumes at 2:00 pm (in 1 h 12 m) ·
/// 2 messages queued [Resume now] [Cancel]", "Stopped at its $5.00 cap ($5.03 spent) [Raise cap…] [Cancel]".
#[derive(Clone, Debug, PartialEq)]
pub struct HoldBar {
    /// `StoreState::hold_text`.
    pub text: String,
    pub reason: HoldReason,
    pub offer: HoldOffer,
    /// Messages parked until it continues.
    pub queued: usize,
    /// A Resume or Cancel is on its way: both buttons wait for the answer.
    pub pending: Option<HoldAction>,
    /// The Raise cap… editor is open (its button is shown pressed).
    pub editing: bool,
    /// A narrow pane: the buttons go under the words.
    pub compact: bool,
    /// A short pane: one line, the words cut with an ellipsis (all of them in the tooltip).
    pub short: bool,
}

impl HoldBar {
    fn glyph(&self) -> &'static str {
        match self.reason {
            HoldReason::PauseOnWarning => icons::PAUSE,
            HoldReason::SpendCap => icons::GAUGE,
            HoldReason::LimitReached | HoldReason::Other => icons::CLOCK,
        }
    }

    /// What Cancel does, in words.
    pub fn cancel_tip(&self) -> String {
        match self.queued {
            0 => "Stop waiting: it does not go on by itself".into(),
            1 => "Stop waiting: it does not go on by itself, and the queued message stays in the chat undelivered".into(),
            n => format!("Stop waiting: it does not go on by itself, and the {n} queued messages stay in the chat undelivered"),
        }
    }

    /// What Resume now does, in words.
    pub fn resume_tip(&self) -> &'static str {
        match self.reason {
            HoldReason::LimitReached => "Try now; it waits again if the limit still holds",
            HoldReason::PauseOnWarning => "Go on now, past the warning",
            HoldReason::SpendCap => "Go on with the cap as it is now",
            HoldReason::Other => "Go on now",
        }
    }
}

/// The hold bar; `editor` (the Raise cap… field) goes under its words. `on_primary` is Resume now or Raise cap….
pub fn hold_bar(bar: &HoldBar, editor: Option<AnyElement>, on_primary: ClickHandler, on_cancel: ClickHandler, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let tint = if bar.reason == HoldReason::SpendCap { c.warning } else { c.status_waiting };
    let waiting = bar.pending.is_some();
    let primary = match bar.offer {
        HoldOffer::Resume => {
            let label = if bar.pending == Some(HoldAction::Resume) { "Resuming…" } else { "Resume now" };
            // Against a limit, Resume now mostly finds it still reached: a quieter button.
            let button = if bar.reason == HoldReason::LimitReached { Button::new("chat-hold-resume", label).variant(ButtonVariant::Subtle) } else { Button::primary("chat-hold-resume", label) };
            div().flex_none().debug_selector(|| HOLD_RESUME_SELECTOR.into()).child(
                button.size(ButtonSize::Sm).icon(icons::PLAY).disabled(waiting).tooltip(bar.resume_tip()).on_click(move |e, w, cx| on_primary(e, w, cx)),
            )
        }
        HoldOffer::RaiseCap => div().flex_none().debug_selector(|| HOLD_RAISE_SELECTOR.into()).child(
            Button::primary("chat-hold-raise", "Raise cap…")
                .size(ButtonSize::Sm)
                .selected(bar.editing)
                .disabled(waiting || bar.editing)
                .tooltip("Give it a higher dollar cap and let it go on")
                .on_click(move |e, w, cx| on_primary(e, w, cx)),
        ),
    };
    let cancel = div().flex_none().debug_selector(|| HOLD_CANCEL_SELECTOR.into()).child(
        Button::ghost("chat-hold-cancel", if bar.pending == Some(HoldAction::Cancel) { "Cancelling…" } else { "Cancel" })
            .size(ButtonSize::Sm)
            .disabled(waiting)
            .tooltip(bar.cancel_tip())
            .on_click(move |e, w, cx| on_cancel(e, w, cx)),
    );
    let buttons = div().flex().flex_none().items_center().gap(px(6.)).child(primary).child(cancel);
    let text = SharedString::from(bar.text.clone());
    let words = if bar.short {
        div().id("chat-hold-words").flex_1().min_w_0().tooltip(Tooltip::text(text.clone())).child(Label::new(text.clone()).small().truncate())
    } else {
        div().id("chat-hold-words").flex_1().min_w_0().child(Label::new(text.clone()).small())
    };
    let line = div().flex().items_center().gap(px(8.)).min_w_0().child(glyph(bar.glyph()).text_color(tint)).child(words);
    div()
        .id("chat-hold-bar")
        .debug_selector(|| HOLD_BAR_SELECTOR.into())
        .role(Role::Status)
        .aria_label(text)
        .flex()
        .flex_col()
        .gap(px(6.))
        .w_full()
        .min_w_0()
        .mb(px(if bar.short { 4. } else { 6. }))
        .px(px(10.))
        .py(px(if bar.short { 3. } else { 6. }))
        .rounded(t.metrics.radius)
        .border_1()
        .border_color(tint.opacity(0.45))
        .bg(tint.opacity(0.07))
        .map(|d| if bar.compact && !bar.short { d.child(line).child(div().flex().justify_end().child(buttons)) } else { d.child(line.child(buttons)) })
        .children(editor)
        .into_any_element()
}

pub fn top(has_more: bool, loading: bool, _title: &str, on_load: ClickHandler, cx: &App) -> AnyElement {
    let _ = cx;
    let inner: AnyElement = if loading {
        Spinner::new("chat-load-older")
            .label("Loading older messages…")
            .into_any_element()
    } else if has_more {
        Button::ghost("chat-load-older-btn", "Load older messages")
            .size(ButtonSize::Sm)
            .icon(icons::REFRESH)
            .on_click(move |e, w, cx| on_load(e, w, cx))
            .into_any_element()
    } else {
        return div().h(px(4.)).into_any_element();
    };
    div()
        .w_full()
        .flex()
        .justify_center()
        .py(px(12.))
        .child(inner)
        .into_any_element()
}

/// The empty transcript: loading, the load error, or "No messages yet" with
/// the channel's `topic` as a faint caption.
pub fn empty(loading: bool, error: Option<&str>, topic: Option<&str>, cx: &App) -> AnyElement {
    let t = cx.theme();
    let inner: AnyElement = if loading {
        Spinner::new("chat-history-loading")
            .label("Loading messages…")
            .into_any_element()
    } else if let Some(e) = error {
        Label::new(format!("Could not load messages: {e}"))
            .color(LabelColor::Danger)
            .small()
            .selectable("chat-history-error")
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(4.))
            .child(Label::muted("No messages yet").size(t.metrics.text_lg))
            .child(Label::muted("Send the first message below.").small())
            .when_some(topic, |d, topic| {
                d.child(div().id("chat-empty-topic").debug_selector(|| "chat-empty-topic".into()).pt(px(6.)).max_w(px(420.)).child(Label::faint(topic.to_owned()).small().truncate()))
            })
            .into_any_element()
    };
    div()
        .w_full()
        .flex()
        .justify_center()
        .py(px(48.))
        .child(inner)
        .into_any_element()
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

#[cfg(test)]
mod summary_tests {
    use super::*;

    #[test]
    fn only_the_compaction_notice_is_a_summary() {
        assert_eq!(summary_turns("Compacted 12 earlier turns into a summary"), Some(Some(12)));
        assert_eq!(summary_turns("Compacted many earlier turns"), Some(None));
        assert_eq!(summary_turns("Repository map (214 entries)"), None);
        assert_eq!(summary_turns("Compacted 99999999999 earlier turns"), Some(None), "overflow does not panic");
    }

    /// The card of a landing shows what would change, not the JSON of a call.
    #[test]
    fn a_landing_card_lists_its_files() {
        let input = serde_json::json!({"branch": "agent/ann", "into": "main", "files": ["a.rs", "b.rs"], "removed": ["c.rs"]});
        assert_eq!(tool_input("merge_branch", &input), ("Files".to_string(), "a.rs\nb.rs\nc.rs (removed)".to_string()));
        assert_eq!(model::tool_input_summary("mcp__malachite__merge_branch", &input), "agent/ann into main");
        assert_eq!(tool_input("merge_branch", &serde_json::json!({"branch": "@ann"})).0, "Input");
    }

    #[test]
    fn a_read_file_loses_its_printed_line_numbers() {
        assert_eq!(numbered("    12→fn a() {\n    13→}\n"), Some((12, "fn a() {\n}".into())));
        assert_eq!(numbered("     1\ta\tb\n     2\t"), Some((1, "a\tb\n".into())));
        assert_eq!(numbered("     1\ta\n     3\tb"), None, "a gap");
        assert_eq!(numbered("plain text"), None);
        assert_eq!(numbered(""), None);
        let long: String = (1..=NUMBERED_LINES + 1).map(|i| format!("{i}\tx\n")).collect();
        assert_eq!(numbered(&long), None, "too long to lay out line by line");
    }

    #[test]
    fn an_edit_is_shown_as_a_diff() {
        assert_eq!(edit_diff("a\nb\nc", "a\nx\ny\nc"), " a\n-b\n+x\n+y\n c");
        assert_eq!(edit_diff("a", "a\na"), " a\n+a", "a repeated line is not shared twice");
        assert_eq!(edit_diff("", "new"), "+new");
        let many = serde_json::json!({"edits": [{"old_string": "a", "new_string": "b"}, {"old_string": "c", "new_string": ""}]});
        assert_eq!(changes(&many).as_deref(), Some("@@ 1 @@\n-a\n+b\n@@ 2 @@\n-c"));
        assert_eq!(changes(&serde_json::json!({"path": "a.rs"})), None);
    }

    #[test]
    fn short_settings_are_named_and_the_one_in_the_row_is_not_repeated() {
        let input = serde_json::json!({"pattern": "fn main", "output_mode": "content", "-n": true, "glob": null});
        let mut shown = facts("fn main", &input).unwrap();
        shown.sort();
        assert_eq!(shown, [("-n".to_string(), "true".to_string()), ("output mode".into(), "content".into())]);
        assert_eq!(facts("", &serde_json::json!({"files": ["a"]})), None);
        assert_eq!(split_path("src/a/b.rs"), ("b.rs", Some("src/a")));
        assert_eq!(split_path("b.rs"), ("b.rs", None));
    }

    #[test]
    fn the_summary_line_names_turns_and_tokens() {
        assert_eq!(summary_line(Some(12), 1834), "Earlier turns summarized: 12 turns -> ~1.8k tokens");
        assert_eq!(summary_line(Some(1), 90), "Earlier turns summarized: 1 turn -> ~90 tokens");
        assert_eq!(summary_line(None, 90), "Earlier turns summarized -> ~90 tokens");
    }
}

#[cfg(test)]
mod busy_tests {
    use super::*;

    #[test]
    fn the_busy_line_knows_the_time_tokens_and_what_the_agent_does() {
        let m = Message {
            id: MessageId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            author: Author::System,
            created_ms: 1234,
            parts: vec![Part::Text { text: "x".repeat(4000) }, Part::Reasoning { text: "y".repeat(400) }],
            status: MessageStatus::Streaming,
            place: Default::default(),
        };
        let b = Busy::of(&m, Some(&AgentState::Thinking), Some("high"));
        assert_eq!((b.started_ms, b.tokens), (1234, 1100));
        assert_eq!(b.note.as_deref(), Some("thinking with high effort"));
        assert_eq!(Busy::of(&m, Some(&AgentState::Thinking), Some("none")).note.as_deref(), Some("thinking"));
        assert_eq!(Busy::of(&m, Some(&AgentState::RunningTool { name: "bash".into() }), None).note.as_deref(), Some("running bash"));
        assert_eq!(Busy::of(&m, None, None).note, None);
    }

    #[test]
    fn a_program_is_shown_as_code_under_its_title() {
        let input = serde_json::json!({"title": "Crop the left wing", "language": "python", "code": "import sys\nprint(1)\n"});
        for name in ["run_code", "mcp__malachite__run_code"] {
            assert_eq!((tool_label(name), tool_icon(name)), ("Code", icons::CODE));
            assert_eq!(model::tool_input_summary(name, &input), "Crop the left wing");
            assert_eq!(tool_input(name, &input), ("python".to_string(), "import sys\nprint(1)\n".to_string()));
        }
        let again = serde_json::json!({"language": "python", "file": ".scratch/code/a.py"});
        assert_eq!(model::tool_input_summary("run_code", &again), ".scratch/code/a.py");
        assert_eq!(tool_input("run_code", &again).0, "Input");
        assert_eq!(tool_label("mcp__other__thing"), "mcp__other__thing");
        assert_eq!(tool_label("bash"), "Run");
    }
}
