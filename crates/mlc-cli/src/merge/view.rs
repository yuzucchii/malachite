//! The merge screen as lines of text. [`draw`] gives a whole screen for a size: every line fits, and what does not fit
//! in height is counted and can be scrolled to. Colour is only added: without it every side has its name and letter.

use super::session::{File, Mode, Session, Side, Whole};
use crate::format::printable;
use mlc_protocol::plural;
use mlc_protocol::{CandidateKind, CandidateSide, ConflictPart, FileChange, FileChangeKind, PartPick};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Settled lines shown before and after a conflict.
const AROUND: usize = 3;

const BOLD: &str = "1";
const DIM: &str = "2";
const CURRENT: &str = "32";
const INCOMING: &str = "94";
const OWN: &str = "33";
const REMOVED: &str = "31";
const WARN: &str = "33";

/// A line of the screen in pieces: SGR code ("" is plain) and text.
#[derive(Clone, Debug, Default)]
struct Row(Vec<(String, String)>);

impl Row {
    fn new() -> Row { Row::default() }

    fn and(mut self, code: &str, text: impl Into<String>) -> Row {
        self.0.push((code.into(), text.into()));
        self
    }

    fn width(&self) -> usize { self.0.iter().map(|(_, t)| t.width()).sum() }

    /// Cut to `width` columns, with "…" where something is missing.
    fn fit(mut self, width: usize) -> Row {
        let mut left = width;
        for i in 0..self.0.len() {
            let w = self.0[i].1.width();
            let more = self.0[i + 1..].iter().any(|(_, t)| !t.is_empty());
            if w > left || (w == left && more) {
                self.0[i].1 = cut(&self.0[i].1, left, more);
                self.0.truncate(i + 1);
                break;
            }
            left -= w;
        }
        self
    }

    fn paint(&self, color: bool) -> String {
        let one = |(code, text): &(String, String)| if color && !code.is_empty() && !text.is_empty() { format!("\x1b[{code}m{text}\x1b[0m") } else { text.clone() };
        let s: String = self.0.iter().map(one).collect();
        if color { s } else { s.trim_end().to_string() }
    }
}

/// `text` in at most `width` columns; `more`: something follows it that does not fit either.
fn cut(text: &str, width: usize, more: bool) -> String {
    if text.width() <= width && !more {
        return text.to_string();
    }
    let (mut out, mut used) = (String::new(), 0);
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        used += w;
        out.push(c);
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// `text` in pieces of at most `width` columns: a long line goes on below, nothing of it is cut off.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(2);
    let (mut out, mut used) = (vec![String::new()], 0);
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            out.push(String::new());
            used = 0;
        }
        used += w;
        out.last_mut().expect("never empty").push(c);
    }
    out
}

/// Words broken between words.
fn paragraph(text: &str, width: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    for word in text.split(' ') {
        let line = out.last_mut().expect("never empty");
        if !line.is_empty() && line.width() + 1 + word.width() > width {
            out.push(word.into());
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    out.iter().flat_map(|l| wrap(l, width)).collect()
}

/// How a side is called, the key that takes it, and its colour.
struct Look {
    name: &'static str,
    key: &'static str,
    color: &'static str,
}

const THE_CURRENT: Look = Look { name: "Current change", key: "c", color: CURRENT };
const THE_INCOMING: Look = Look { name: "Incoming change", key: "i", color: INCOMING };

struct Body {
    rows: Vec<Row>,
    width: usize,
}

impl Body {
    fn blank(&mut self) { self.rows.push(Row::new()); }

    fn words(&mut self, code: &str, text: &str) {
        for l in paragraph(text, self.width - 2) {
            self.rows.push(Row::new().and("", " ").and(code, l));
        }
    }

    /// Lines of a file. `letter`: whose they are; `from`: the number of the first one.
    fn lines(&mut self, code: &str, letter: &str, from: Option<u32>, text: &str) {
        for (i, line) in text.split_inclusive('\n').enumerate() {
            let mut number = from.map_or(String::new(), |f| (f as usize + i).to_string());
            for piece in wrap(&printable(line), self.width - 11) {
                self.rows.push(Row::new().and(code, format!(" {letter:1} {number:>5} │ {piece}")));
                number.clear();
            }
        }
    }

    /// Whose side it is. Gives the colour for what follows: once there is a choice, what was not taken steps back.
    fn heading(&mut self, look: &Look, side: &Side, taken: Option<bool>) -> &'static str {
        let code = if taken == Some(false) { DIM } else { look.color };
        let mark = if taken == Some(true) { "✓ " } else { "" };
        let change = if side.change.is_empty() { String::new() } else { format!(", {}", side.change) };
        self.rows.push(Row::new().and(&format!("{BOLD};{code}"), format!(" {mark}{}", look.name)).and(code, printable(&format!("  {}{change}", side.branch))).fit(self.width));
        code
    }

    /// One side of a conflict: `from` is the number of its first line, `ends` says what no eye can see.
    fn side(&mut self, look: &Look, code: &str, from: u32, text: &str, ends: &str) {
        if text.is_empty() {
            self.rows.push(Row::new().and(code, format!(" {}       │ ", look.key)).and(DIM, "(these lines are gone here)"));
        }
        self.lines(code, look.key, Some(from), text);
        if !ends.is_empty() {
            self.rows.push(Row::new().and(DIM, format!("         ({ends})")));
        }
    }
}

/// What no eye can see in the lines of one side, when the other has it differently.
fn endings(text: &str, other: &str) -> String {
    let crlf = |t: &str| t.contains("\r\n");
    let mut out = Vec::new();
    if !text.is_empty() && !other.is_empty() && crlf(text) != crlf(other) {
        out.push(if crlf(text) { "Windows line endings" } else { "Unix line endings" });
    }
    if !text.is_empty() && !text.ends_with('\n') && (other.is_empty() || other.ends_with('\n')) {
        out.push("no newline at the end of the file");
    }
    out.join(", ")
}

fn both_sides(b: &mut Body, f: &File, k: usize) {
    let Some((i, ConflictPart::Conflict { ours, theirs, ours_line, theirs_line, .. })) = f.conflict(k) else { return };
    let settled = |i: Option<usize>| match i.and_then(|i| f.parts.parts.get(i)) {
        Some(ConflictPart::Same { text }) => text.as_str(),
        _ => "",
    };
    let before: Vec<&str> = settled(i.checked_sub(1)).split_inclusive('\n').collect();
    b.lines(DIM, "", None, &before[before.len().saturating_sub(AROUND)..].concat());
    let pick = f.parts.picks.get(k).and_then(Option::as_ref);
    let taken = |mine: PartPick| pick.map(|p| *p == mine || *p == PartPick::Both);
    let code = b.heading(&THE_CURRENT, &f.current, taken(PartPick::Ours));
    b.side(&THE_CURRENT, code, *ours_line, ours, &endings(ours, theirs));
    let code = b.heading(&THE_INCOMING, &f.incoming, taken(PartPick::Theirs));
    b.side(&THE_INCOMING, code, *theirs_line, theirs, &endings(theirs, ours));
    if let Some(PartPick::Text { text }) = pick {
        b.rows.push(Row::new().and(&format!("{BOLD};{OWN}"), " ✓ Your own lines"));
        if text.is_empty() {
            b.rows.push(Row::new().and(OWN, " e       │ ").and(DIM, "(no lines)"));
        }
        b.lines(OWN, "e", None, text);
    }
    let after: String = settled(Some(i + 1)).split_inclusive('\n').take(AROUND).collect();
    b.lines(DIM, "", None, &after);
}

/// What `c` and `i` do to a file that goes as a whole.
fn answers(f: &File) -> [String; 2] {
    let one = |mine: &Side, other: &Side| match (mine.kind, other.kind) {
        (CandidateKind::Missing, _) => format!("leave it deleted, as on {}", mine.branch),
        (CandidateKind::Folder, _) => format!("keep the folder of {}", mine.branch),
        (CandidateKind::File, CandidateKind::File) => format!("take the file as it is on {}", mine.branch),
        (CandidateKind::File, _) => format!("keep the file as it is on {}", mine.branch),
    };
    [one(&f.current, &f.incoming), one(&f.incoming, &f.current)]
}

/// Why nobody could combine it, in words.
fn question(f: &File) -> String {
    let (c, i) = (&f.current.branch, &f.incoming.branch);
    match (f.current.kind, f.incoming.kind) {
        (CandidateKind::Missing, CandidateKind::File) => format!("{i} changed this file. {c} deleted it, or moved it somewhere else."),
        (CandidateKind::File, CandidateKind::Missing) => format!("{c} changed this file. {i} deleted it, or moved it somewhere else."),
        (CandidateKind::Folder, _) => format!("On {c} this is a folder, on {i} it is a file."),
        (_, CandidateKind::Folder) => format!("On {i} this is a folder, on {c} it is a file."),
        _ => format!("Both sides changed this file, and {}: one of the two stays.", f.parts.whole.as_deref().unwrap_or("its lines do not show the difference")),
    }
}

fn whole_file(b: &mut Body, f: &File) {
    if !f.by_lines() {
        b.words("", &question(f));
        b.blank();
    }
    let answers = answers(f);
    for (look, side, which, answer) in [
        (THE_CURRENT, &f.current, CandidateSide::Ours, &answers[0]),
        (THE_INCOMING, &f.incoming, CandidateSide::Theirs, &answers[1]),
    ] {
        let code = b.heading(&look, side, f.whole.as_ref().map(|w| *w == Whole::Side(which)));
        let size = if side.kind == CandidateKind::File && !f.by_lines() { format!(" ({})", crate::format::bytes(side.size)) } else { String::new() };
        b.words(code, &format!("{}  {answer}{size}", look.key));
    }
    match &f.whole {
        Some(Whole::Own(text)) => {
            b.blank();
            b.words(&format!("{BOLD};{OWN}"), "✓ The file as you wrote it");
            b.lines(OWN, "e", Some(1), text);
        }
        Some(Whole::Earlier) => {
            b.blank();
            b.words(OWN, "✓ Decided earlier, with contents of its own. A choice here replaces them.");
        }
        _ if !f.by_lines() => {
            // Only one of the two has text to look at when the other deleted it.
            for side in [&f.current, &f.incoming] {
                let Some(text) = side.text.as_deref().filter(|_| f.current.kind != f.incoming.kind) else { continue };
                b.blank();
                b.words(DIM, &format!("The file on {}:", side.branch));
                b.lines("", "", Some(1), text);
                if side.cut {
                    b.words(WARN, "Only the beginning of this very large file is shown.");
                }
            }
        }
        _ => {}
    }
}

fn pick_word(p: &PartPick) -> &'static str {
    match p {
        PartPick::Ours => "current",
        PartPick::Theirs => "incoming",
        PartPick::Both => "both",
        PartPick::Text { .. } => "your own lines",
    }
}

fn choice_words(f: &File) -> String {
    match &f.whole {
        Some(Whole::Side(s)) => {
            let side = if *s == CandidateSide::Ours { &f.current } else { &f.incoming };
            if side.kind == CandidateKind::Missing { format!("deleted, as on {}", side.branch) } else { format!("as it is on {}", side.branch) }
        }
        Some(Whole::Own(_)) => "as you wrote it".into(),
        Some(Whole::Earlier) => "decided earlier".into(),
        None => {
            let words: Vec<&str> = f.parts.picks.iter().flatten().map(pick_word).collect();
            match words.as_slice() {
                [] => "decided earlier".into(),
                [one] => (*one).into(),
                [first, rest @ ..] if rest.iter().all(|w| w == first) => format!("{first} in all {} conflicts", words.len()),
                many => many.iter().enumerate().map(|(i, w)| format!("{} {w}", i + 1)).collect::<Vec<_>>().join(", "),
            }
        }
    }
}

fn result(b: &mut Body, s: &Session, changes: &[FileChange]) {
    b.words(BOLD, &format!("This is what {} gets in the files both sides changed.", s.into));
    let head = |b: &mut Body, path: &str, words: &str| {
        b.blank();
        b.rows.push(Row::new().and(BOLD, format!(" {}", printable(path))).and(DIM, format!("  {words}")).fit(b.width));
    };
    for f in &s.files {
        if f.parts.to_agent {
            head(b, f.path(), &format!("left to {}", s.agent.as_deref().unwrap_or("the agent")));
            continue;
        }
        head(b, f.path(), &choice_words(f));
        match changes.iter().find(|c| c.path == f.path()) {
            Some(c) => diff(b, c),
            None => b.rows.push(Row::new().and(DIM, format!("  nothing changes: it stays as it is on {}", s.into))),
        }
    }
    for c in changes.iter().filter(|c| !s.files.iter().any(|f| f.path() == c.path)) {
        head(b, &c.path, "both sides combined, no choice was needed");
        diff(b, c);
    }
    if s.others > 0 {
        b.blank();
        b.words("", &format!("{} without a conflict.", if s.others == 1 { "1 other file comes in".into() } else { format!("{} other files come in", s.others) }));
    }
}

fn diff(b: &mut Body, c: &FileChange) {
    let text = c.diff.as_deref().unwrap_or("");
    let whole = match c.kind {
        FileChangeKind::Removed => Some((REMOVED, "the file is deleted")),
        // No lines to compare: a binary file, or a very large one.
        _ if !text.lines().any(|l| l.starts_with("@@")) => Some((CURRENT, if c.kind == FileChangeKind::Added { "the file is added" } else { "the whole file is replaced" })),
        _ => None,
    };
    if let Some((code, words)) = whole {
        b.rows.push(Row::new().and(code, format!("  {words}")));
        return;
    }
    for line in text.lines().skip_while(|l| l.starts_with("--- ") || l.starts_with("+++ ") || l.starts_with("diff ")) {
        let code = match line.as_bytes().first() {
            Some(b'+') => CURRENT,
            Some(b'-') => REMOVED,
            Some(b'@') => DIM,
            _ => "",
        };
        for piece in wrap(&printable(line), b.width - 3) {
            b.rows.push(Row::new().and(code, format!("  {piece}")));
        }
    }
}

const HELP: &[(&str, &str)] = &[
    ("c", "take the current change: the lines of the branch you merge into"),
    ("i", "take the incoming change: the lines of the branch you bring in"),
    ("b", "take both: the current lines, then the incoming ones"),
    ("e", "write the lines yourself: opens the file in $EDITOR with git's conflict markers"),
    ("n p", "next and previous conflict, also with the right and left arrow keys"),
    ("u", "undo the choice shown, or else the last one you made"),
    ("f", "take the whole file from one side, with nothing of the other"),
    ("a", "leave this file to the agent"),
    ("q", "save and quit: your choices are kept, and nothing is merged yet"),
    ("up down space", "scroll, when a conflict is longer than the screen"),
];

fn help(b: &mut Body, s: &Session) {
    b.words(BOLD, "Keys");
    let left = HELP.iter().map(|(k, _)| k.len()).max().unwrap_or(0) + 2;
    for (keys, what) in HELP {
        for (i, l) in paragraph(what, b.width - left - 4).into_iter().enumerate() {
            b.rows.push(Row::new().and(BOLD, format!("   {:left$}", if i == 0 { *keys } else { "" })).and("", l));
        }
    }
    b.blank();
    b.words("", &format!("Everything between the conflicts is combined already. {} does not change before you have seen the result and said yes.", s.into));
}

/// Key hints, as many to a line as fit.
fn hints(keys: &[(&str, String)], width: usize) -> Vec<Row> {
    let mut rows = vec![Row::new()];
    for (key, what) in keys {
        let row = rows.last_mut().expect("never empty");
        if row.width() > 0 && row.width() + key.len() + what.width() + 4 > width {
            rows.push(Row::new());
        }
        let row = rows.last_mut().expect("never empty");
        let gap = if row.0.is_empty() { " " } else { "   " };
        *row = std::mem::take(row).and("", gap).and(BOLD, *key).and("", format!(" {what}"));
    }
    rows
}

fn bar(left: Row, right: Row, width: usize) -> Row {
    let room = width.saturating_sub(right.width() + 2);
    let mut row = left.fit(room);
    let gap = width.saturating_sub(row.width() + right.width() + 1);
    row = row.and("", " ".repeat(gap));
    row.0.extend(right.0);
    row.fit(width)
}

fn foot(s: &Session, width: usize) -> Vec<Row> {
    let k = |list: &[(&'static str, &str)]| -> Vec<(&'static str, String)> { list.iter().map(|(a, b)| (*a, b.to_string())).collect() };
    let agent = s.agent.as_deref().unwrap_or("the agent");
    let ask = |text: String| -> Vec<Row> { paragraph(&text, width - 2).into_iter().map(|l| Row::new().and("", " ").and(BOLD, l)).collect() };
    let mut rows = Vec::new();
    let keys = match &s.mode {
        Mode::Help => k(&[("any key", "back")]),
        Mode::WholeFile => {
            rows.extend(ask(format!("Take the whole file from which side? It replaces everything, also what the other side changed elsewhere in {}.", s.file().path())));
            k(&[("c", "current"), ("i", "incoming"), ("any other key", "back")])
        }
        Mode::BadEdit { why, then, .. } => {
            rows.extend(ask(why.clone()));
            let mut keys = k(&[("e", "edit again")]);
            if then.is_some() {
                keys.extend(k(&[("k", "keep it as it is")]));
            }
            keys.extend(k(&[("d", "drop the edit"), ("q", "quit, your text stays in a file")]));
            keys
        }
        Mode::Result(_) => {
            let left = s.to_agent().count();
            rows.extend(ask(if left == 0 {
                format!("Merge {} into {}?", s.from, s.into)
            } else {
                format!("Hand the merge to {agent}? {agent} decides {} and then puts the result on {}. Your choices stay.", plural(left, "file"), s.into)
            }));
            k(&[("Enter", "yes"), ("p", "back"), ("u", "undo the last choice"), ("q", "not now")])
        }
        Mode::Conflict => {
            let mut keys = k(&[("c", "current"), ("i", "incoming")]);
            if s.file().by_lines() {
                keys.extend(k(&[("b", "both")]));
            }
            if s.file().is_editable() {
                keys.extend(k(&[("e", "edit")]));
            }
            keys.extend(k(&[("n/p", "next, previous"), ("u", "undo")]));
            if s.file().by_lines() {
                keys.extend(k(&[("f", "whole file")]));
            }
            if s.agent.is_some() {
                keys.push(("a", format!("leave to {agent}")));
            }
            keys.extend(k(&[("q", "save and quit"), ("?", "help")]));
            keys
        }
    };
    rows.extend(hints(&keys, width));
    rows
}

/// The screen, line by line: exactly `height` lines, none wider than `width`.
pub fn draw(s: &mut Session, width: usize, height: usize, color: bool) -> Vec<String> {
    let width = width.max(20);
    let f = s.file();
    let mut head = vec![bar(
        Row::new().and("", " Merging ").and(BOLD, s.from.clone()).and("", " into ").and(BOLD, s.into.clone()),
        Row::new().and("", format!("{} of {} settled", s.total() - s.open(), s.total())),
        width,
    )];
    if !matches!(s.mode, Mode::Result(_) | Mode::Help) {
        let file = if s.files.len() > 1 { format!("file {} of {}", s.at.file + 1, s.files.len()) } else { String::new() };
        let place = match f.conflict(s.at.conflict) {
            Some((_, ConflictPart::Conflict { ours_line, .. })) if f.by_lines() => format!("conflict {} of {}, line {ours_line}", s.at.conflict + 1, f.stops()),
            _ => String::new(),
        };
        let place = [file, place].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(", ");
        head.push(bar(Row::new().and(BOLD, format!(" {}", printable(f.path()))), Row::new().and("", place), width));
    }
    let rule = || Row::new().and(DIM, "─".repeat(width));
    head.push(rule());

    let mut b = Body { rows: vec![], width };
    match &s.mode {
        Mode::Help => help(&mut b, s),
        Mode::Result(changes) => result(&mut b, s, changes),
        _ => {
            if f.parts.to_agent {
                b.words(WARN, &format!("{} decides this file. Press u to take it back, or choose.", s.agent.as_deref().unwrap_or("The agent")));
                b.blank();
            }
            if f.by_lines() && f.whole.is_none() { both_sides(&mut b, f, s.at.conflict) } else { whole_file(&mut b, f) }
        }
    }

    let mut foot_rows = vec![rule()];
    if let Some(n) = &s.note {
        foot_rows.extend(paragraph(n, width - 2).into_iter().map(|l| Row::new().and("", " ").and(WARN, l)));
    }
    foot_rows.extend(foot(s, width));

    let room = height.saturating_sub(head.len() + foot_rows.len()).max(1);
    let body = window(b.rows, &mut s.scroll, room);
    let mut out: Vec<String> = head.into_iter().chain(body).chain(foot_rows).map(|r| r.fit(width).paint(color)).collect();
    // Of a terminal too small for all of it, the keys are what is left.
    if out.len() > height {
        out.drain(..out.len() - height);
    }
    out
}

/// `room` lines of `rows` from `scroll` on, saying what is above and below.
fn window(rows: Vec<Row>, scroll: &mut usize, room: usize) -> Vec<Row> {
    let all = rows.len();
    *scroll = (*scroll).min(all.saturating_sub(room));
    if all <= room {
        return rows.into_iter().chain(std::iter::repeat_with(Row::new)).take(room).collect();
    }
    let top = usize::from(*scroll > 0);
    let mut shown: Vec<Row> = rows.into_iter().skip(*scroll + top).take(room - top).collect();
    let below = all - (*scroll + top + shown.len());
    if below > 0 {
        shown.pop();
        shown.push(Row::new().and(WARN, format!(" ↓ {} below: space or the arrow keys", plural(below + 1, "more line"))));
    }
    if top == 1 {
        shown.insert(0, Row::new().and(WARN, format!(" ↑ {} above", plural(*scroll + 1, "line"))));
    }
    shown.resize_with(room, Row::new);
    shown
}

#[cfg(test)]
mod tests {
    use super::super::session::{Key, tests::*};
    use super::*;
    use std::path::PathBuf;

    /// Compare with `tests/snapshots/merge/<name>.txt`; `MLC_BLESS=1` writes it.
    fn snapshot(name: &str, lines: &[String]) {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/merge").join(format!("{name}.txt"));
        let got = lines.join("\n").replace('\x1b', "\\e") + "\n";
        if std::env::var_os("MLC_BLESS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &got).unwrap();
        }
        let want = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(got == want, "{name} changed (MLC_BLESS=1 accepts it).\n--- want\n{want}\n--- got\n{got}");
    }

    fn session() -> Session {
        let code = "fn parse(input: &str) -> Ast {\n    let mut p = Parser::new(input);\n    p.trace = false;\n";
        let mut a = file(
            "src/parser/entry.rs",
            vec![
                same(&format!("// parser\n{code}")),
                conflict("    p.depth = 64;\n", "    p.depth = 512;\n    p.stack = Stack::with_capacity(p.depth * 2); // deep nesting needs room, see the note above on recursion\n", 5, 5),
                same("\tp.run()\n}\n\nfn other() {}\nfn more() {}\n"),
                conflict("fn a() {}\n", "", 11, 12),
            ],
        );
        a.incoming.branch = "agent/ann-1a2b".into();
        a.incoming.change = "Ann, 5m ago: Allow deep nesting in every expression the parser takes".into();
        let mut img = whole("assets/logo.png", "it is a binary file", CandidateKind::File, CandidateKind::File);
        (img.current.size, img.incoming.size) = (2048, 4096);
        img.incoming.branch = "agent/ann-1a2b".into();
        let mut gone = whole("old.txt", "the target has no such file", CandidateKind::Missing, CandidateKind::File);
        gone.incoming.text = Some("one\ntwo\n".into());
        gone.incoming.size = 8;
        gone.incoming.branch = "agent/ann-1a2b".into();
        Session::new("main".into(), "agent/ann-1a2b".into(), vec![a, img, gone], Some("Ann".into()), 5)
    }

    fn screens(name: &str, s: &mut Session) {
        for (w, h) in [(80, 24), (140, 40)] {
            for color in [false, true] {
                let lines = draw(s, w, h, color);
                assert_eq!(lines.len(), h, "{name}");
                for l in &lines {
                    assert!(crate::style::visible_width(l) <= w, "{name}: {l:?}");
                }
                snapshot(&format!("{name}-{w}{}", if color { "-color" } else { "" }), &lines);
            }
        }
    }

    #[test]
    fn a_conflict_and_a_choice() {
        let mut s = session();
        screens("conflict", &mut s);
        s.key(Key::Char('i'));
        screens("chosen", &mut s);
        s.key(Key::Char('n'));
        screens("deleted-lines", &mut s);
        s.key(Key::Char('f'));
        screens("whole-file-question", &mut s);
    }

    #[test]
    fn files_that_go_as_a_whole() {
        let mut s = session();
        for _ in 0..2 {
            s.key(Key::Char('n'));
        }
        screens("binary", &mut s);
        s.key(Key::Char('n'));
        screens("deleted-file", &mut s);
    }

    #[test]
    fn the_result_and_the_one_question() {
        let mut s = session();
        for _ in 0..2 {
            s.key(Key::Char('b'));
            s.go_on();
        }
        s.key(Key::Char('i'));
        s.go_on();
        s.key(Key::Char('c'));
        let change = |path: &str, kind, diff: &str| FileChange { path: path.into(), kind, diff: Some(diff.into()) };
        let changes = vec![
            change("assets/logo.png", FileChangeKind::Modified, "Binary files a/assets/logo.png and b/assets/logo.png differ\n"),
            change("src/lib.rs", FileChangeKind::Modified, "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n mod a;\n-mod b;\n+mod c;\n"),
            change("src/parser/entry.rs", FileChangeKind::Modified, "--- a/src/parser/entry.rs\n+++ b/src/parser/entry.rs\n@@ -4,2 +4,3 @@\n     p.depth = 64;\n+    p.depth = 512;\n"),
        ];
        s.show_result(changes.clone());
        screens("result", &mut s);
        s.key(Key::Char('p'));
        s.key(Key::Char('a'));
        s.show_result(changes);
        screens("result-agent", &mut s);
    }

    #[test]
    fn help_and_an_edit_that_is_unclear() {
        let mut s = session();
        s.key(Key::Char('?'));
        screens("help", &mut s);
        s.key(Key::Esc);
        let super::super::session::Act::Edit { text, .. } = s.key(Key::Char('e')) else { panic!() };
        s.edited(&text, text.replace("// parser", "// The parser"));
        screens("unclear-edit", &mut s);
    }

    /// Nothing of a long conflict is out of reach, and the screen says that there is more.
    #[test]
    fn a_long_conflict_can_be_scrolled_to_its_end() {
        let long: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        let mut s = Session::new("main".into(), "agent/ann".into(), vec![file("a.txt", vec![conflict(&long, "short\n", 1, 1)])], None, 0);
        let mut seen = String::new();
        for _ in 0..200 {
            let lines = draw(&mut s, 80, 24, false);
            assert_eq!(lines.len(), 24);
            seen.push_str(&lines.join("\n"));
            seen.push('\n');
            s.key(Key::Down);
        }
        for i in 1..=100 {
            assert!(seen.contains(&format!(" {i} │ line {i}\n")), "line {i}");
        }
        assert!(seen.contains("more lines below: space or the arrow keys") && seen.contains("lines above") && seen.contains(" i     1 │ short\n"));
        // It stops at the end, and one key up moves at once.
        let last = draw(&mut s, 80, 24, false);
        s.key(Key::Up);
        assert_ne!(draw(&mut s, 80, 24, false), last);
    }

    /// An agent writes the messages of its changes: they cannot steer the terminal either, or make a line too wide.
    #[test]
    fn what_a_message_holds_cannot_steer_the_terminal() {
        for w in 20..100 {
            let mut s = session();
            for f in &mut s.files {
                f.incoming.change = "Ann, 5m ago: x\x1b]0;OWNED\x07\u{9b}2J\u{202e}y and more of it\r".into();
            }
            for key in "nnnf".chars() {
                for l in draw(&mut s, w, 24, false) {
                    assert!(!l.contains(['\x1b', '\x07', '\r', '\u{9b}', '\u{202e}']) && l.width() <= w, "{w}: {l:?}");
                }
                s.key(Key::Char(key));
            }
        }
    }

    #[test]
    fn what_a_file_holds_cannot_steer_the_terminal() {
        assert_eq!(printable("a\tb\x1b[31m\r\n"), "a   b␛[31m");
        assert_eq!(printable("a\u{202e}b\u{200b}"), "a<U+202E>b<U+200B>");
        let evil = file("e\x1b[2Jvil.txt", vec![conflict("\x1b]0;title\x07x\n", "漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字\n", 1, 1)]);
        let mut s = Session::new("main".into(), "agent/ann".into(), vec![evil], None, 0);
        for l in draw(&mut s, 60, 24, false) {
            assert!(!l.contains(['\x1b', '\x07']) && l.width() <= 60, "{l:?}");
        }
    }

    #[test]
    fn lines_that_look_the_same_say_how_they_differ() {
        let f = file("a", vec![conflict("a\r\n", "a\n", 1, 1), same("x\n"), conflict("z", "z\n", 3, 3)]);
        let mut s = Session::new("main".into(), "agent/ann".into(), vec![f], None, 0);
        let t = draw(&mut s, 80, 24, false).join("\n");
        assert!(t.contains("(Windows line endings)") && t.contains("(Unix line endings)"), "{t}");
        s.key(Key::Char('n'));
        assert!(draw(&mut s, 80, 24, false).join("\n").contains("(no newline at the end of the file)"));
    }

    #[test]
    fn any_size_of_terminal_is_drawn() {
        for w in (0..100).step_by(7) {
            for h in 0..30 {
                let mut s = session();
                for key in "n?xffnnni".chars() {
                    assert!(draw(&mut s, w, h, true).len() <= h.max(1));
                    s.key(Key::Char(key));
                }
            }
        }
    }
}
