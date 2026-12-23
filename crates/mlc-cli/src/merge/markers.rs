//! A conflicted file as text with git's conflict markers, for an editor, and what the edited text means.
//!
//! The file is written whole: what is settled as it will be, what is open between markers. Reading it back gives a
//! choice per conflict again when nothing else changed, so an edit and the keys of the merge screen work on the same
//! thing. Nothing a person wrote is ever dropped without saying so ([`Edited::Unclear`]).

use mlc_protocol::{ConflictPart, ConflictParts, PartPick};

/// A file written for an editor.
#[derive(Clone, Debug, PartialEq)]
pub struct Marked {
    pub text: String,
    /// Where the conflict the person was at begins, from 1.
    pub line: usize,
    /// The conflicts that stand between markers: number (from 0) and the whole stretch.
    open: Vec<(usize, String)>,
    /// The line between the two sides.
    middle: String,
}

/// What came back from the editor.
#[derive(Clone, Debug, PartialEq)]
pub enum Edited {
    /// Nothing changed.
    Untouched,
    /// The conflicts, chosen or still open; the rest of the file is as it was.
    Picks(Vec<Option<PartPick>>),
    /// No markers are left, and lines outside the conflicts changed too: this is the file.
    Whole(String),
    /// It cannot be taken as it is, or probably was not meant so. `then`: what it is when the person says it was.
    Unclear { why: String, then: Option<Box<Edited>> },
}

fn sides(p: &ConflictPart) -> Option<(&str, &str)> {
    match p {
        ConflictPart::Conflict { ours, theirs, .. } => Some((ours, theirs)),
        ConflictPart::Same { .. } => None,
    }
}

fn texts(f: &ConflictParts) -> impl Iterator<Item = &str> {
    f.parts.iter().flat_map(|p| match p {
        ConflictPart::Same { text } => [text.as_str(), ""],
        ConflictPart::Conflict { ours, theirs, .. } => [ours.as_str(), theirs.as_str()],
    })
}

/// The line end the file uses.
fn line_end(f: &ConflictParts) -> &'static str {
    if texts(f).any(|t| t.contains("\r\n")) { "\r\n" } else { "\n" }
}

/// How many characters a marker has: git's seven, or more when a line of the file itself begins like one.
fn marker_size(f: &ConflictParts, picks: &[Option<PartPick>]) -> usize {
    let own = picks.iter().flatten().filter_map(|p| if let PartPick::Text { text } = p { Some(text.as_str()) } else { None });
    let longest = texts(f)
        .chain(own)
        .flat_map(str::lines)
        .map(|l| ['<', '=', '>'].into_iter().map(|c| l.chars().take_while(|x| *x == c).count()).max().unwrap_or(0))
        .max()
        .unwrap_or(0);
    if longest < 7 { 7 } else { longest + 1 }
}

/// `text`, ending with a line end.
fn whole_lines(text: &str, eol: &str) -> String {
    if text.is_empty() || text.ends_with('\n') { text.to_string() } else { format!("{text}{eol}") }
}

/// Write `f` with the choices made. Open conflicts stand between markers, and so does the one at `focus` unless the
/// person has already written its lines. `current` and `incoming` name the branches.
pub fn write(f: &ConflictParts, picks: &[Option<PartPick>], focus: usize, current: &str, incoming: &str) -> Marked {
    let (eol, size) = (line_end(f), marker_size(f, picks));
    let mark = |c: char| c.to_string().repeat(size);
    let middle = mark('=');
    let mut open = Vec::new();
    let given: Vec<PartPick> = f
        .parts
        .iter()
        .filter_map(sides)
        .enumerate()
        .map(|(k, (ours, theirs))| match picks.get(k).and_then(Option::as_ref) {
            Some(p) if k != focus || matches!(p, PartPick::Text { .. }) => p.clone(),
            _ => {
                let n = k + 1;
                let text = format!(
                    "{} current change ({current}), conflict {n}{eol}{}{middle}{eol}{}{} incoming change ({incoming}), conflict {n}{eol}",
                    mark('<'),
                    whole_lines(ours, eol),
                    whole_lines(theirs, eol),
                    mark('>'),
                );
                open.push((k, text.clone()));
                PartPick::Text { text }
            }
        })
        .collect();
    let text = f.assemble(&given).unwrap_or_default();
    let at = match open.iter().find(|(k, _)| *k == focus) {
        Some((_, region)) => text.find(region.as_str()).unwrap_or(0),
        // The person's own lines: everything before them, with nothing after.
        None => {
            let before: Vec<PartPick> = given.iter().take(focus).cloned().collect();
            let mut upto = ConflictParts { parts: vec![], picks: vec![], ..f.clone() };
            let mut k = 0;
            for p in &f.parts {
                if sides(p).is_some() {
                    if k == focus {
                        break;
                    }
                    k += 1;
                }
                upto.parts.push(p.clone());
            }
            upto.assemble(&before).map_or(0, |t| t.len())
        }
    };
    Marked { line: text[..at.min(text.len())].matches('\n').count() + 1, text, open, middle }
}

/// The text a pick stands for.
fn picked_text(p: &PartPick, ours: &str, theirs: &str, eol: &str) -> String {
    match p {
        PartPick::Ours => ours.to_string(),
        PartPick::Theirs => theirs.to_string(),
        PartPick::Both => format!("{}{theirs}", if theirs.is_empty() { ours.to_string() } else { whole_lines(ours, eol) }),
        PartPick::Text { text } => text.clone(),
    }
}

/// Read an edited `m` back. `picks` are the choices it was written with.
pub fn read(m: &Marked, f: &ConflictParts, picks: &[Option<PartPick>], edited: &str) -> Edited {
    // Many editors end a file with a newline whether it had one or not.
    let edited = if m.text.ends_with('\n') { edited } else { edited.strip_suffix("\r\n").or_else(|| edited.strip_suffix('\n')).unwrap_or(edited) };
    if edited == m.text {
        return Edited::Untouched;
    }
    // The conflicts still between their markers divide the text.
    let mut still = Vec::new();
    let (mut at, mut between) = (0, Vec::new());
    for (k, region) in &m.open {
        if let Some(i) = edited[at..].find(region.as_str()) {
            between.push(&edited[at..at + i]);
            still.push(*k);
            at += i + region.len();
        }
    }
    between.push(&edited[at..]);
    // A marker outside of those belongs to a conflict that was only half settled.
    let has_line = |wanted: &str| between.iter().any(|t| t.lines().any(|l| l == wanted));
    for (k, region) in m.open.iter().filter(|(k, _)| !still.contains(k)) {
        let mut lines = region.lines();
        if [lines.next(), lines.last()].into_iter().flatten().any(has_line) {
            return Edited::Unclear { why: format!("Conflict {} still has a marker, and the lines between its markers changed. Take its markers out, or put it back as it was.", k + 1), then: None };
        }
    }
    let result = settled(f, picks, &still, &between, edited);
    let count = |t: &str| t.lines().filter(|l| *l == m.middle).count();
    let before = count(&m.text) - m.open.len();
    if between.iter().map(|t| count(t)).sum::<usize>() > before {
        let then = if matches!(result, Edited::Unclear { .. }) { None } else { Some(Box::new(result)) };
        return Edited::Unclear { why: format!("A line of the conflict markers is still in the file: {}", m.middle), then };
    }
    result
}

/// `still`: the conflicts that keep their markers; `between`: the text before, between and after them.
fn settled(f: &ConflictParts, picks: &[Option<PartPick>], still: &[usize], between: &[&str], edited: &str) -> Edited {
    let eol = line_end(f);
    let mut out: Vec<Option<PartPick>> = picks.to_vec();
    let (mut k, mut stretch, mut texts) = (0, Vec::new(), between.iter());
    let mut stretches = Vec::new();
    for p in &f.parts {
        if sides(p).is_some() {
            k += 1;
            if still.contains(&(k - 1)) {
                stretches.push(std::mem::take(&mut stretch));
                continue;
            }
        }
        stretch.push((p, k.wrapping_sub(1)));
    }
    stretches.push(stretch);
    for stretch in stretches {
        let text = texts.next().copied().unwrap_or("");
        let Some(found) = fill(&stretch, text) else {
            if still.is_empty() {
                return Edited::Whole(edited.to_string());
            }
            let n = still.len();
            return Edited::Unclear {
                why: format!(
                    "You also changed lines outside the conflicts, while {} still {} markers. Settle {} in the editor too, or put those lines back.",
                    if n == 1 { "1 conflict".into() } else { format!("{n} conflicts") },
                    if n == 1 { "has its" } else { "have their" },
                    if n == 1 { "it" } else { "them" },
                ),
                then: None,
            };
        };
        for (k, text) in found {
            let Some((ours, theirs)) = f.parts.iter().filter_map(sides).nth(k) else { continue };
            // The same lines keep the name they had, else they get the plainest one.
            let named = picks[k].iter().cloned().chain([PartPick::Ours, PartPick::Theirs, PartPick::Both]).find(|p| picked_text(p, ours, theirs, eol) == text);
            out[k] = Some(named.unwrap_or_else(|| PartPick::Text { text: text.to_string() }));
        }
    }
    Edited::Picks(out)
}

/// Find the settled lines of `stretch` in `text`, in order; what stands between them is the conflicts' (number, lines).
/// `None` when a settled line changed.
fn fill<'t>(stretch: &[(&ConflictPart, usize)], text: &'t str) -> Option<Vec<(usize, &'t str)>> {
    let line_start = |i: usize| i == 0 || text.as_bytes()[i - 1] == b'\n';
    let mut out: Vec<(usize, &str)> = Vec::new();
    // Where the last settled lines ended, and whether a conflict came since.
    let (mut at, mut gap) = (0, false);
    for (i, (p, k)) in stretch.iter().enumerate() {
        let ConflictPart::Same { text: same } = p else {
            // Two conflicts side by side: the first has the lines.
            out.push((*k, &text[at..at]));
            gap = true;
            continue;
        };
        let begins = if !gap {
            text[at..].starts_with(same.as_str()).then_some(at)
        } else if i + 1 == stretch.len() {
            text.len().checked_sub(same.len()).filter(|b| *b >= at && line_start(*b) && text.is_char_boundary(*b) && text[*b..] == **same)
        } else {
            // The first place where the lines stand; a hit inside a line hides none that overlaps it.
            let mut from = at;
            loop {
                match text[from..].find(same.as_str()).map(|b| from + b) {
                    Some(b) if !line_start(b) => from = b + text[b..].chars().next().map_or(1, char::len_utf8),
                    hit => break hit,
                }
            }
        }?;
        if gap {
            give(&mut out, stretch, i, &text[at..begins]);
        }
        (at, gap) = (begins + same.len(), false);
    }
    if gap {
        give(&mut out, stretch, stretch.len(), &text[at..]);
    } else if at != text.len() {
        return None;
    }
    Some(out)
}

/// The lines before `end` belong to the first of the conflicts that stand there.
fn give<'t>(out: &mut [(usize, &'t str)], stretch: &[(&ConflictPart, usize)], end: usize, lines: &'t str) {
    let run = stretch[..end].iter().rev().take_while(|(p, _)| sides(p).is_some()).count();
    let first = out.len() - run;
    out[first].1 = lines;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(t: &str) -> ConflictPart { ConflictPart::Same { text: t.into() } }
    fn conflict(o: &str, t: &str) -> ConflictPart { ConflictPart::Conflict { ours: o.into(), theirs: t.into(), ancestor: None, ours_line: 1, theirs_line: 1 } }
    fn file(parts: Vec<ConflictPart>) -> ConflictParts { ConflictParts { path: "f.rs".into(), parts, whole: None, picks: vec![], to_agent: false } }
    fn text(t: &str) -> Option<PartPick> { Some(PartPick::Text { text: t.into() }) }

    fn three() -> ConflictParts { file(vec![same("top\n"), conflict("a1\n", "b1\n"), same("mid\n"), conflict("a2\n", ""), same("low\n"), conflict("a3\n", "b3")]) }

    #[test]
    fn a_file_reads_like_gits() {
        let m = write(&three(), &[None, Some(PartPick::Ours), None], 2, "main", "agent/ann");
        assert_eq!(
            m.text,
            "top\n<<<<<<< current change (main), conflict 1\na1\n=======\nb1\n>>>>>>> incoming change (agent/ann), conflict 1\nmid\na2\nlow\n\
             <<<<<<< current change (main), conflict 3\na3\n=======\nb3\n>>>>>>> incoming change (agent/ann), conflict 3\n"
        );
        assert_eq!(m.line, 10, "the editor opens at the conflict the person was at");
        // A choice at the conflict itself is opened again with both sides; lines written by hand are shown as they are.
        assert!(write(&three(), &[None, Some(PartPick::Ours), None], 1, "m", "a").text.contains("conflict 2"));
        let m = write(&three(), &[Some(PartPick::Both), text("mine\n"), None], 1, "m", "a");
        assert!(m.text.starts_with("top\na1\nb1\nmid\nmine\nlow\n<<<<<<<"), "{}", m.text);
        assert_eq!(m.line, 5);
    }

    #[test]
    fn an_edit_becomes_a_choice_per_conflict() {
        let (f, picks) = (three(), vec![None, Some(PartPick::Ours), None]);
        let m = write(&f, &picks, 0, "m", "a");
        let r = |t: &str| read(&m, &f, &picks, t);
        assert_eq!(r(&m.text), Edited::Untouched);
        let without = |k: usize, by: &str, t: &str| t.replace(&m.open.iter().find(|(x, _)| *x == k).unwrap().1, by);
        // One settled, the other still open.
        assert_eq!(r(&without(0, "mine\n", &m.text)), Edited::Picks(vec![text("mine\n"), Some(PartPick::Ours), None]));
        assert_eq!(r(&without(2, "", &m.text)), Edited::Picks(vec![None, Some(PartPick::Ours), text("")]));
        // Lines of one side, or of both, are known as that.
        assert_eq!(r(&without(0, "b1\n", &m.text)), Edited::Picks(vec![Some(PartPick::Theirs), Some(PartPick::Ours), None]));
        assert_eq!(r(&without(0, "a1\nb1\n", &m.text)), Edited::Picks(vec![Some(PartPick::Both), Some(PartPick::Ours), None]));
        // A conflict settled before can be changed in the same sitting.
        assert_eq!(r(&without(0, "x\n", &m.text).replace("mid\na2\n", "mid\nnew\n")), Edited::Picks(vec![text("x\n"), text("new\n"), None]));
        // All settled and another line changed: the file as a whole.
        let all = without(2, "z\n", &without(0, "x\n", &m.text)).replace("top", "TOP");
        assert_eq!(r(&all), Edited::Whole("TOP\nx\nmid\na2\nlow\nz\n".into()));
    }

    #[test]
    fn half_settled_text_is_asked_about_and_never_taken_silently() {
        let (f, picks) = (three(), vec![None, Some(PartPick::Ours), None]);
        let m = write(&f, &picks, 0, "m", "a");
        let why = |t: &str| match read(&m, &f, &picks, t) {
            Edited::Unclear { why, then } => (why, then.is_some()),
            other => panic!("{other:?}"),
        };
        let (w, then) = why(&m.text.replace("top", "TOP"));
        assert!(w.contains("outside the conflicts, while 2 conflicts still have their markers") && !then, "{w}");
        let (w, then) = why(&m.text.replace("b1\n", "b1 changed\n"));
        assert!(w.contains("Conflict 1 still has a marker") && !then, "{w}");
        let (w, then) = why(&m.text.replace("<<<<<<< current change (m), conflict 1\n", ""));
        assert!(w.contains("Conflict 1") && !then, "{w}");
        // Only the middle line was forgotten, or meant: a person can say so.
        let left = m.text.replace(&m.open[0].1, "a1\n=======\n");
        let (w, then) = why(&left);
        assert!(w.contains("=======") && then, "{w}");
        // Once it is part of the text, it is not asked about again.
        let picks = vec![text("a1\n=======\n"), None, None];
        let m = write(&f, &picks, 1, "m", "a");
        assert_eq!(m.middle, "========", "the markers differ from every line of the file");
        assert_eq!(read(&m, &f, &picks, &m.text.replace(&m.open[0].1, "")), Edited::Picks(vec![text("a1\n=======\n"), Some(PartPick::Theirs), None]));
    }

    #[test]
    fn line_ends_and_a_missing_newline_survive() {
        let f = file(vec![same("top\r\n"), conflict("a\r\n", "b\r\n"), same("end")]);
        let m = write(&f, &[None], 0, "m", "a");
        assert!(m.text.lines().count() == 7 && m.text.matches("\r\n").count() == 6 && m.text.ends_with("\r\nend"), "{:?}", m.text);
        // The editor adds a newline at the end: not the person's doing.
        assert_eq!(read(&m, &f, &[None], &format!("{}\n", m.text)), Edited::Untouched);
        assert_eq!(read(&m, &f, &[None], "top\r\na\r\nend\n"), Edited::Picks(vec![Some(PartPick::Ours)]));
    }

    /// Whatever is chosen and whatever the lines look like: what the editor gives back is what the file becomes.
    #[test]
    fn reading_back_loses_nothing() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let (mut kept, mut named) = (0, 0);
        for round in 0..4000 {
            let eol = ["\n", "\r\n"][rnd(2) as usize];
            // Few different lines: repeats, markers and headings underlined with "=".
            let mut lines = |n: u64| -> String {
                (0..n).map(|_| format!("{}{eol}", ["x", "}", "", "=======", "<<<<<<< y", ">>>>>>>", "========", "é"][rnd(8) as usize])).collect()
            };
            let mut parts = vec![];
            for i in 0..1 + round % 4 {
                if i > 0 || round % 3 > 0 {
                    parts.push(same(&lines(1 + round % 3)));
                }
                let (o, t) = (lines(round % 3), lines(1 + round % 2));
                parts.push(conflict(&o, &t));
            }
            let mut end = lines(1);
            if round % 2 == 0 {
                end = end.trim_end().to_string() + "z";
            }
            if round % 5 > 0 {
                parts.push(same(&end));
            }
            let own: Vec<String> = (0..8).map(|i| lines(i % 3)).collect();
            let f = file(parts);
            let n = f.conflicts();
            let pick = |r: u64| match r {
                0 => None,
                1 => Some(PartPick::Ours),
                2 => Some(PartPick::Theirs),
                3 => Some(PartPick::Both),
                r => text(&own[r as usize % 8]),
            };
            // Half of the conflicts are open before the editor.
            let picks: Vec<Option<PartPick>> = (0..n).map(|_| pick(rnd(24).saturating_sub(12))).collect();
            let m = write(&f, &picks, rnd(n as u64) as usize, "m", "a");
            assert_eq!(read(&m, &f, &picks, &m.text), Edited::Untouched);
            // The person settles some of what is open.
            let mut edited = m.text.clone();
            let mut expect = picks.clone();
            for (k, region) in &m.open {
                let to = pick(rnd(12));
                if let Some(p) = &to {
                    let (o, t) = f.parts.iter().filter_map(sides).nth(*k).unwrap();
                    edited = edited.replacen(region, &picked_text(p, o, t, eol), 1);
                    expect[*k] = to;
                }
            }
            let got = match read(&m, &f, &picks, &edited) {
                Edited::Unclear { then: Some(t), .. } => *t,
                other => other,
            };
            match got {
                Edited::Untouched => assert_eq!(edited, m.text),
                Edited::Picks(p) => {
                    assert_eq!(p.iter().map(Option::is_some).collect::<Vec<_>>(), expect.iter().map(Option::is_some).collect::<Vec<_>>(), "round {round}");
                    let all = |p: &[Option<PartPick>]| f.assemble(&p.iter().map(|p| p.clone().unwrap_or(PartPick::Ours)).collect::<Vec<_>>()).unwrap();
                    assert_eq!(all(&p), all(&expect), "round {round}: {edited:?}");
                    kept += 1;
                    named += usize::from(p == expect);
                }
                other => panic!("round {round}: {other:?} from {edited:?}"),
            }
        }
        assert!(kept > 2500 && named > 1000, "{kept} {named}");
    }
}
