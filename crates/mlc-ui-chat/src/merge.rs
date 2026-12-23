//! Merging in the app: there is none. Agents settle merges themselves and people use `mlc merge` in the terminal, so all
//! that is left here is one quiet line with that command, where a person would look for it: in the chat of an agent whose
//! merge waits while the agent is at rest, and in the changes view of a branch that is not `main`.

use gpui::{App, Div, prelude::*, px, relative};
use mlc_protocol::PendingMerge;
use mlc_ui_kit::layout::row;
use mlc_ui_kit::{CopyButton, Label, icons};
use mlc_ui_theme::ActiveTheme;

/// The branch that work lands on.
pub(crate) const MAIN: &str = "main";
/// The line's height.
pub(crate) const LINE: f32 = 28.;
pub(crate) const COPY_SELECTOR: &str = "merge-command-copy";

/// `mlc merge <branch>`, naming the target only when it is not `main`.
pub(crate) fn command(branch: &str, into: &str) -> String {
    if into == MAIN { format!("mlc merge {branch}") } else { format!("mlc merge {branch} --into {into}") }
}

/// What a chat says about the merges that wait: the words and the command. Several, or one that has no branch (a commit
/// that raced another one), are listed by `mlc merge` itself.
pub(crate) fn waiting(merges: &[&PendingMerge]) -> Option<(String, String)> {
    let all = "mlc merge".to_string();
    Some(match merges {
        [] => return None,
        [m] => match &m.from {
            Some(from) => (format!("{from} is not in {} yet", m.into), command(from, &m.into)),
            None => (format!("A change to {} is not merged yet", m.into), all),
        },
        many => (format!("{} merges are open", many.len()), all),
    })
}

/// The line: words that give way, the command, a button that copies it.
pub(crate) fn command_line(selector: &'static str, words: String, command: String, cx: &App) -> Div {
    let t = cx.theme();
    let small = t.metrics.text_xs;
    row()
        .debug_selector(move || selector.into())
        .flex_none()
        .w_full()
        .h(px(LINE))
        .px(px(10.))
        .gap(px(8.))
        .child(gpui::div().flex_none().font_family(icons::FONT).text_size(px(14.)).text_color(t.colors.text_muted).child(icons::BRANCH))
        .child(gpui::div().flex_1().min_w_0().child(Label::muted(words).size(small).truncate()))
        .child(gpui::div().flex_none().max_w(relative(0.6)).min_w_0().child(Label::muted(command.clone()).mono().size(small).truncate()))
        .child(CopyButton::new(selector, command).tooltip("Copy the command for the terminal").debug_name(COPY_SELECTOR))
}

#[cfg(test)]
mod tests {
    use mlc_protocol::*;

    use super::*;

    fn merge(from: Option<&str>, into: &str) -> PendingMerge {
        PendingMerge {
            id: "m".into(),
            into: into.into(),
            from: from.map(str::to_string),
            ours: ChangesetId([1; 32]),
            theirs: ChangesetId([2; 32]),
            author: Author::Human,
            message: String::new(),
            created_ms: 0,
            files: vec![],
            combined: vec![],
        }
    }

    #[test]
    fn a_waiting_merge_is_named_by_its_command() {
        let (main, own, raced) = (merge(Some("agent/quill"), "main"), merge(Some("agent/quill"), "agent/atlas"), merge(None, "agent/atlas"));
        let command = |m: &[&PendingMerge]| waiting(m).unwrap().1;
        assert_eq!(waiting(&[]), None);
        assert_eq!(command(&[&main]), "mlc merge agent/quill");
        assert_eq!(command(&[&own]), "mlc merge agent/quill --into agent/atlas");
        assert_eq!(command(&[&raced]), "mlc merge");
        assert_eq!(waiting(&[&main, &own]), Some(("2 merges are open".into(), "mlc merge".into())));
    }
}
