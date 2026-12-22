//! The merge card (docs/VCS_FINGERPRINT_PLAN.md §6): a merge waiting for
//! decisions, shown in the room of the agent whose branch it concerns.
//!
//! One row per file: the chosen version (whose change, who chose it and
//! why), the alternatives, "Choose another" and "Show code". Versions are
//! shown as changes; contents are fetched only when "Show code" is clicked
//! (`AppStore::show_version`) and live only in the widget.
//!
//! [`card`] is the pure model (tested without a window); [`render`] draws it.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{AnyElement, App, SharedString, Window, div, prelude::*, px};
use mlc_protocol::*;
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, CodeBlock, Label, LabelColor, Spinner, icons};
use mlc_ui_theme::ActiveTheme;

use crate::parts::ROW_PX;

/// A file of a merge, addressed for the widget's per-file UI state.
pub type FileKey = (String, String);

/// What the "Show code" of one file displays.
#[derive(Clone, Debug, PartialEq)]
pub enum ShownCode {
    Loading(CandidateRef),
    Ready(CandidateRef, VersionContents),
    Failed(CandidateRef, String),
}

impl ShownCode {
    pub fn which(&self) -> &CandidateRef {
        match self {
            ShownCode::Loading(r) | ShownCode::Ready(r, _) | ShownCode::Failed(r, _) => r,
        }
    }
}

/// Per-widget state of the merge cards.
#[derive(Default, Debug)]
pub struct MergeUi {
    /// Files whose "Choose another" list is open.
    pub choosing: HashSet<FileKey>,
    /// Files whose code is shown.
    pub shown: HashMap<FileKey, ShownCode>,
    /// Requests in flight: files being decided, merges finishing/abandoning.
    pub busy_files: HashSet<FileKey>,
    pub busy_merges: HashSet<String>,
}

impl MergeUi {
    /// Forget state of merges that are no longer waiting.
    pub fn retain(&mut self, live: &HashSet<String>) {
        self.choosing.retain(|(m, _)| live.contains(m));
        self.shown.retain(|(m, _), _| live.contains(m));
        self.busy_files.retain(|(m, _)| live.contains(m));
        self.busy_merges.retain(|m| live.contains(m));
    }
}

// ───────────────────────────── model ─────────────────────────────

/// One version of a file, described by the change that made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionRow {
    pub side: CandidateSide,
    /// "target", "incoming" or "common ancestor".
    pub side_label: &'static str,
    /// Who made the change (`None` when unknown).
    pub author: Option<String>,
    /// First line of its message.
    pub message: Option<String>,
    /// Short change id.
    pub change: Option<String>,
    /// "deleted" / "a folder" when the version is no file.
    pub note: Option<&'static str>,
}

/// The decision on a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChosenRow {
    /// The version kept (`None` for a combined version).
    pub version: Option<VersionRow>,
    pub combined: bool,
    pub by: String,
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    pub path: String,
    pub chosen: Option<ChosenRow>,
    /// The versions not chosen (all of them while undecided).
    pub alternatives: Vec<VersionRow>,
    /// `(who, question)` asked about this file.
    pub question: Option<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeCard {
    pub id: String,
    /// "agent/quill-1a2b into main" (or "concurrent changes into …").
    pub title: String,
    pub files: Vec<FileRow>,
    pub decided: usize,
    pub ready: bool,
}

fn version_row(c: &ConflictCandidate, names: &dyn Fn(Author) -> String) -> VersionRow {
    VersionRow {
        side: c.side,
        side_label: c.side.label(),
        author: c.change.as_ref().map(|cs| names(cs.author)),
        message: c.change.as_ref().map(|cs| cs.message.lines().next().unwrap_or("").to_string()),
        change: c.change.as_ref().map(|cs| cs.id.short()),
        note: match c.kind {
            CandidateKind::File => None,
            CandidateKind::Missing => Some("deleted"),
            CandidateKind::Folder => Some("a folder"),
        },
    }
}

/// The card of one waiting merge. `names` maps an author to a display name.
pub fn card(m: &PendingMerge, names: &dyn Fn(Author) -> String) -> MergeCard {
    let title = match &m.from {
        Some(b) => format!("{b} into {}", m.into),
        None => format!("concurrent changes into {}", m.into),
    };
    let files: Vec<FileRow> = m
        .files
        .iter()
        .map(|f| {
            let chosen_side = match f.decision.as_ref().map(|d| &d.pick) {
                Some(ConflictPick::Side { side }) => Some(*side),
                _ => None,
            };
            let chosen = f.decision.as_ref().map(|d| ChosenRow {
                version: chosen_side.and_then(|s| f.candidate(s)).map(|c| version_row(c, names)),
                combined: d.pick == ConflictPick::Combined,
                by: names(d.by),
                why: d.why.clone(),
            });
            // The ancestor is an alternative only when it is a real choice (it has a change).
            let alternatives = f
                .candidates
                .iter()
                .filter(|c| Some(c.side) != chosen_side)
                .filter(|c| c.side != CandidateSide::Ancestor || c.change.is_some())
                .map(|c| version_row(c, names))
                .collect();
            FileRow { path: f.path.clone(), chosen, alternatives, question: f.question.as_ref().map(|q| (names(q.by), q.text.clone())) }
        })
        .collect();
    let decided = files.iter().filter(|f| f.chosen.is_some()).count();
    MergeCard { id: m.id.clone(), title, ready: decided == files.len(), decided, files }
}

/// Language hint for a code block from the file name.
fn lang_of(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "rs" => "rust",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" => "javascript",
        "py" => "python",
        "go" => "go",
        "toml" => "toml",
        "json" => "json",
        "md" => "markdown",
        "sh" => "bash",
        _ => "",
    }
}

// ───────────────────────────── rendering ─────────────────────────────

/// A button handler taking `T`.
pub type Handler<T> = Rc<dyn Fn(T, &mut Window, &mut App)>;

/// What the card's buttons do (the widget implements them through the store).
pub struct MergeActions {
    pub toggle_choosing: Handler<FileKey>,
    pub choose: Handler<(FileKey, CandidateSide)>,
    pub show_code: Handler<(FileKey, CandidateRef)>,
    pub finish: Handler<String>,
    pub abandon: Handler<String>,
}

fn eid(prefix: &str, key: &str, extra: &str) -> SharedString { SharedString::from(format!("merge-{prefix}-{key}-{extra}")) }

fn version_label(v: &VersionRow) -> String {
    let mut s = v.side_label.to_string();
    if let Some(a) = &v.author {
        s.push_str(&format!(" · {a}"));
    }
    if let Some(m) = &v.message {
        s.push_str(&format!(" · \u{201c}{m}\u{201d}"));
    }
    if let Some(n) = v.note {
        s.push_str(&format!(" ({n})"));
    }
    s
}

fn render_file(card: &MergeCard, f: &FileRow, ui: &MergeUi, actions: &MergeActions, cx: &App) -> AnyElement {
    let t = cx.theme();
    let key: FileKey = (card.id.clone(), f.path.clone());
    let kid = format!("{}-{}", card.id, f.path);
    let busy = ui.busy_files.contains(&key);
    let choosing = ui.choosing.contains(&key);
    let shown = ui.shown.get(&key);

    let chosen: AnyElement = match &f.chosen {
        Some(c) => {
            let what = match (&c.version, c.combined) {
                (_, true) => "a combined version".to_string(),
                (Some(v), _) => version_label(v),
                (None, _) => "a version".to_string(),
            };
            let who = if c.why.is_empty() { format!("chosen by {}", c.by) } else { format!("chosen by {}: {}", c.by, c.why) };
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(Label::new(format!("{} {what}", icons::CHECK)).color(LabelColor::Success).small())
                .child(Label::muted(who).small())
                .into_any_element()
        }
        None => Label::new(format!("{} waiting for a decision", icons::WARNING)).color(LabelColor::Warning).small().into_any_element(),
    };

    let mut row = div()
        .debug_selector(|| "merge-file".into())
        .flex()
        .flex_col()
        .gap(px(4.))
        .py(px(6.))
        .border_t_1()
        .border_color(t.colors.border)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(Label::new(f.path.clone()).mono().small().bold().truncate())
                .child(div().flex_1())
                .when(busy, |d| d.child(Spinner::new(eid("spin", &kid, "")).label("Saving…")))
                .when(!busy && f.chosen.is_some(), |d| {
                    let a = actions.toggle_choosing.clone();
                    let k = key.clone();
                    d.child(
                        Button::new(eid("another", &kid, ""), if choosing { "Keep this one" } else { "Choose another" })
                            .variant(ButtonVariant::Outline)
                            .size(ButtonSize::Sm)
                            .on_click(move |_, w, cx| a(k.clone(), w, cx)),
                    )
                })
                .when(f.chosen.is_some(), |d| {
                    let a = actions.show_code.clone();
                    let k = key.clone();
                    let open = shown.is_some_and(|s| *s.which() == CandidateRef::Decided);
                    d.child(
                        Button::ghost(eid("code", &kid, "chosen"), if open { "Hide code" } else { "Show code" })
                            .size(ButtonSize::Sm)
                            .on_click(move |_, w, cx| a((k.clone(), CandidateRef::Decided), w, cx)),
                    )
                }),
        )
        .child(chosen);

    if let Some((who, q)) = &f.question {
        row = row.child(Label::new(format!("{} {who} asks: {q}", icons::INFO)).color(LabelColor::Accent).small());
    }

    // Alternatives: always listed (faint); actionable while undecided or choosing another.
    let actionable = f.chosen.is_none() || choosing;
    for v in &f.alternatives {
        let side = v.side;
        let open = shown.is_some_and(|s| *s.which() == CandidateRef::Side { side });
        let (choose, code) = (actions.choose.clone(), actions.show_code.clone());
        let (k1, k2) = (key.clone(), key.clone());
        row = row.child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .pl(px(12.))
                .child(div().flex_1().min_w_0().child(Label::muted(version_label(v)).small().truncate()))
                .when_some(v.change.clone(), |d, c| d.child(Label::faint(c).mono().small()))
                .when(actionable && !busy, |d| {
                    d.child(
                        Button::new(eid("pick", &kid, v.side_label), "Choose")
                            .variant(ButtonVariant::Outline)
                            .size(ButtonSize::Sm)
                            .on_click(move |_, w, cx| choose((k1.clone(), side), w, cx)),
                    )
                })
                .child(
                    Button::ghost(eid("code", &kid, v.side_label), if open { "Hide code" } else { "Show code" })
                        .size(ButtonSize::Sm)
                        .on_click(move |_, w, cx| code((k2.clone(), CandidateRef::Side { side }), w, cx)),
                ),
        );
    }

    if let Some(s) = shown {
        let el: AnyElement = match s {
            ShownCode::Loading(_) => Spinner::new(eid("code-spin", &kid, "")).label("Loading…").into_any_element(),
            ShownCode::Failed(_, e) => Label::new(e.clone()).color(LabelColor::Danger).small().selectable(eid("code-error", &kid, "")).into_any_element(),
            ShownCode::Ready(_, v) => match (&v.kind, &v.text) {
                (CandidateKind::Missing, _) => Label::faint("The file does not exist in this version.").small().into_any_element(),
                (CandidateKind::Folder, _) => Label::faint("This version is a folder.").small().into_any_element(),
                (CandidateKind::File, None) => Label::faint(format!("Not text ({} bytes).", v.size)).small().into_any_element(),
                (CandidateKind::File, Some(text)) => div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(CodeBlock::new(eid("code-block", &kid, ""), text.clone()).lang(lang_of(&f.path)).max_height(px(320.)))
                    .when(v.truncated, |d| d.child(Label::faint("Only the beginning of the file is shown.").small()))
                    .into_any_element(),
            },
        };
        row = row.child(div().pl(px(12.)).child(el));
    }
    row.into_any_element()
}

/// Draw one merge card.
pub fn render(card: &MergeCard, ui: &MergeUi, actions: &MergeActions, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let busy = ui.busy_merges.contains(&card.id);
    let (finish, abandon) = (actions.finish.clone(), actions.abandon.clone());
    let (id1, id2) = (card.id.clone(), card.id.clone());
    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .p(px(12.))
        .rounded(t.metrics.radius)
        .border_1()
        .border_color(if card.ready { c.success.opacity(0.5) } else { c.warning })
        .bg(if card.ready { c.surface } else { c.warning.opacity(0.06) })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(Label::new(icons::BRANCH).color(if card.ready { LabelColor::Success } else { LabelColor::Warning }))
                .child(Label::new(if card.ready { "Merge ready to finish" } else { "Merge waiting for decisions" }).bold())
                .child(Label::muted(card.title.clone()).small().truncate())
                .child(div().flex_1())
                .child(Label::faint(format!("{}/{} decided", card.decided, card.files.len())).small()),
        );
    for f in &card.files {
        col = col.child(render_file(card, f, ui, actions, cx));
    }
    col = col.child(
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .pt(px(6.))
            .child(if busy {
                Spinner::new(eid("busy", &card.id, "")).label("Working…").into_any_element()
            } else {
                Button::primary(eid("finish", &card.id, ""), "Finish merge")
                    .size(ButtonSize::Sm)
                    .icon(icons::CHECK)
                    .disabled(!card.ready)
                    .tooltip(if card.ready { "Land the merge with these versions" } else { "Every file needs a decision first" })
                    .on_click(move |_, w, cx| finish(id1.clone(), w, cx))
                    .into_any_element()
            })
            .when(!busy, |d| {
                d.child(
                    Button::danger(eid("abandon", &card.id, ""), "Abandon")
                        .size(ButtonSize::Sm)
                        .tooltip("Drop this merge; the target stays as it is")
                        .on_click(move |_, w, cx| abandon(id2.clone(), w, cx)),
                )
            }),
    );
    div().w_full().px(px(ROW_PX)).pt(px(6.)).child(col).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cs(byte: u8, author: Author, message: &str) -> ChangesetInfo {
        ChangesetInfo {
            id: ChangesetId([byte; 32]),
            parents: vec![],
            author,
            branch: "b".into(),
            message: message.into(),
            created_ms: 0,
            files_changed: 1,
        }
    }

    #[test]
    fn card_lists_chosen_version_and_alternatives_as_changes() {
        let quill = AgentId::new();
        let names = move |a: Author| match a {
            Author::Agent(id) if id == quill => "Quill".to_string(),
            Author::Human => "You".into(),
            _ => "?".into(),
        };
        let cand = |side, change| ConflictCandidate { side, kind: CandidateKind::File, change };
        let m = PendingMerge {
            id: "m1".into(),
            into: "main".into(),
            from: Some("agent/quill".into()),
            ours: ChangesetId([1; 32]),
            theirs: ChangesetId([2; 32]),
            author: Author::Human,
            message: "merge".into(),
            created_ms: 0,
            files: vec![
                ConflictFile {
                    path: "a.rs".into(),
                    candidates: vec![
                        cand(CandidateSide::Ours, Some(cs(1, Author::Human, "yours\nmore"))),
                        cand(CandidateSide::Theirs, Some(cs(2, Author::Agent(quill), "Quill's"))),
                        cand(CandidateSide::Ancestor, None),
                    ],
                    decision: Some(ConflictDecision {
                        pick: ConflictPick::Side { side: CandidateSide::Theirs },
                        result: CandidateKind::File,
                        by: Author::Agent(quill),
                        why: "newer intent".into(),
                        decided_ms: 0,
                    }),
                    question: None,
                },
                ConflictFile {
                    path: "b.rs".into(),
                    candidates: vec![
                        ConflictCandidate { side: CandidateSide::Ours, kind: CandidateKind::Missing, change: Some(cs(1, Author::Human, "yours")) },
                        cand(CandidateSide::Theirs, Some(cs(2, Author::Agent(quill), "Quill's"))),
                    ],
                    decision: None,
                    question: Some(ConflictQuestion { by: Author::Agent(quill), text: "keep it?".into(), asked_ms: 0 }),
                },
            ],
            combined: vec![],
        };
        let c = card(&m, &names);
        assert_eq!((c.title.as_str(), c.decided, c.ready), ("agent/quill into main", 1, false));
        let a = &c.files[0];
        let chosen = a.chosen.as_ref().unwrap();
        assert_eq!((chosen.by.as_str(), chosen.why.as_str(), chosen.combined), ("Quill", "newer intent", false));
        assert_eq!(version_label(chosen.version.as_ref().unwrap()), "incoming · Quill · \u{201c}Quill's\u{201d}");
        // The other side is the alternative; an ancestor without a change is not offered.
        assert_eq!(a.alternatives.len(), 1);
        assert_eq!(version_label(&a.alternatives[0]), "target · You · \u{201c}yours\u{201d}");
        assert_eq!(a.alternatives[0].change.as_deref(), Some(ChangesetId([1; 32]).short().as_str()));
        let b = &c.files[1];
        assert!(b.chosen.is_none());
        assert_eq!(b.alternatives.len(), 2);
        assert_eq!(b.alternatives[0].note, Some("deleted"));
        assert_eq!(b.question, Some(("Quill".into(), "keep it?".into())));
        assert_eq!(lang_of("src/a.rs"), "rust");
    }
}
