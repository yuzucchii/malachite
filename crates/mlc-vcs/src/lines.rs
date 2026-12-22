//! The line merge: three versions of a text file as a list of stretches,
//! each either settled or in conflict. The merge engine takes a file on its
//! own when nothing conflicts; otherwise a decider is shown exactly these
//! stretches ([`crate::Repo::merge_file_parts`]), so both always agree on
//! what the conflict is.

use crate::diff::{MAX_DIFF_INPUT, is_binary};
use imara_diff::intern::InternedInput;
use imara_diff::sources::lines_with_terminator;
use imara_diff::{Algorithm, diff};
use mlc_protocol::merge::ConflictPart;
use std::ops::Range;

/// The contents as text the line merge can read; `None` for binary or very
/// large contents.
pub(crate) fn mergeable(data: &[u8]) -> Option<&str> {
    if data.len() > MAX_DIFF_INPUT || is_binary(data) {
        return None;
    }
    std::str::from_utf8(data).ok()
}

/// The clean 3-way merge of three texts; `None` when a stretch conflicts or
/// a text cannot be merged by lines.
pub(crate) fn merge_clean(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<String> {
    let parts = merge3(mergeable(base)?, mergeable(ours)?, mergeable(theirs)?);
    let mut out = String::new();
    for p in parts {
        match p {
            ConflictPart::Same { text } => out.push_str(&text),
            ConflictPart::Conflict { .. } => return None,
        }
    }
    Some(out)
}

/// A changed stretch: lines `base` became lines `side`.
struct Hunk {
    base: Range<usize>,
    side: Range<usize>,
}

fn hunks(base: &str, side: &str) -> Vec<Hunk> {
    let input = InternedInput::new(lines_with_terminator(base), lines_with_terminator(side));
    let mut out = Vec::new();
    diff(Algorithm::Histogram, &input, |b: Range<u32>, s: Range<u32>| {
        out.push(Hunk { base: b.start as usize..b.end as usize, side: s.start as usize..s.end as usize });
    });
    out
}

fn split(text: &str) -> Vec<&str> { text.split_inclusive('\n').collect() }

/// Collects parts, joining neighbouring settled stretches.
#[derive(Default)]
struct Out(Vec<ConflictPart>);

impl Out {
    fn same(&mut self, lines: &[&str]) {
        if lines.is_empty() {
            return;
        }
        if let Some(ConflictPart::Same { text }) = self.0.last_mut() {
            text.extend(lines.iter().copied());
        } else {
            self.0.push(ConflictPart::Same { text: lines.concat() });
        }
    }

    fn conflict(&mut self, ours: &[&str], theirs: &[&str], ancestor: Option<&[&str]>, ours_line: usize, theirs_line: usize) {
        self.0.push(ConflictPart::Conflict {
            ours: ours.concat(),
            theirs: theirs.concat(),
            ancestor: ancestor.map(<[&str]>::concat),
            ours_line: ours_line as u32 + 1,
            theirs_line: theirs_line as u32 + 1,
        });
    }
}

/// Merge `ours` and `theirs` over `base`. Changes of the two sides that
/// overlap or touch are one conflict, unless both sides made the same change.
pub(crate) fn merge3(base: &str, ours: &str, theirs: &str) -> Vec<ConflictPart> {
    let (bl, ol, tl) = (split(base), split(ours), split(theirs));
    let (ho, ht) = (hunks(base, ours), hunks(base, theirs));
    let (mut io, mut it) = (0, 0);
    // Up to here everything is written: a line of the base and the line of
    // each side it corresponds to.
    let (mut b, mut o, mut t) = (0usize, 0usize, 0usize);
    let mut out = Out::default();
    while io < ho.len() || it < ht.len() {
        let next = |h: &[Hunk], i: usize| h.get(i).map_or(usize::MAX, |h| h.base.start);
        let start = next(&ho, io).min(next(&ht, it));
        // The group: every hunk of either side that reaches into it.
        let mut end = start;
        let (fo, ft) = (io, it);
        loop {
            if ho.get(io).is_some_and(|h| h.base.start <= end) {
                end = end.max(ho[io].base.end);
                io += 1;
            } else if ht.get(it).is_some_and(|h| h.base.start <= end) {
                end = end.max(ht[it].base.end);
                it += 1;
            } else {
                break;
            }
        }
        out.same(&bl[b..start]);
        let (so, st) = (o + (start - b), t + (start - b));
        let side_end = |h: &[Hunk], at: usize| match h.last() {
            Some(l) => l.side.end + (end - l.base.end),
            None => at + (end - start),
        };
        let (eo, et) = (side_end(&ho[fo..io], so), side_end(&ht[ft..it], st));
        let (lo, lt) = (&ol[so..eo], &tl[st..et]);
        if ft == it || lo == lt {
            out.same(lo);
        } else if fo == io {
            out.same(lt);
        } else {
            out.conflict(lo, lt, Some(&bl[start..end]), so, st);
        }
        (b, o, t) = (end, eo, et);
    }
    out.same(&bl[b..]);
    out.0
}

/// The same for two texts that share no usable ancestor: what they have in
/// common is settled, every difference is a conflict.
pub(crate) fn merge2(ours: &str, theirs: &str) -> Vec<ConflictPart> {
    let (ol, tl) = (split(ours), split(theirs));
    let mut o = 0;
    let mut out = Out::default();
    for h in hunks(ours, theirs) {
        out.same(&ol[o..h.base.start]);
        out.conflict(&ol[h.base.clone()], &tl[h.side.clone()], None, h.base.start, h.side.start);
        o = h.base.end;
    }
    out.same(&ol[o..]);
    out.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflicts(parts: &[ConflictPart]) -> usize {
        parts.iter().filter(|p| matches!(p, ConflictPart::Conflict { .. })).count()
    }

    #[test]
    fn separate_changes_combine_and_the_same_lines_conflict() {
        let base = "1\n2\n3\n4\n5\n6\n7\n";
        let merged = merge_clean(base.as_bytes(), b"1\nTWO\n3\n4\n5\n6\n7\n", b"1\n2\n3\n4\n5\n7\n8\n").unwrap();
        assert_eq!(merged, "1\nTWO\n3\n4\n5\n7\n8\n");
        let parts = merge3(base, "0\n1\nA\n3\n4\n5\n6\n7\n", "1\nB\n3\n4\n5\n6\nC\n");
        assert_eq!(
            parts,
            vec![
                ConflictPart::Same { text: "0\n1\n".into() },
                ConflictPart::Conflict {
                    ours: "A\n".into(),
                    theirs: "B\n".into(),
                    ancestor: Some("2\n".into()),
                    ours_line: 3,
                    theirs_line: 2,
                },
                ConflictPart::Same { text: "3\n4\n5\n6\nC\n".into() },
            ]
        );
        // The same change on both sides is no conflict.
        assert_eq!(merge_clean(b"a\nb\n", b"a\nB\n", b"a\nB\n").as_deref(), Some("a\nB\n"));
        // No newline at the end is a change of the last line.
        assert_eq!(merge_clean(b"a\nb\nc\n", b"a\nb\nc", b"A\nb\nc\n").as_deref(), Some("A\nb\nc"));
    }

    #[test]
    fn without_an_ancestor_every_difference_is_a_conflict() {
        let parts = merge2("a\nx\nb\n", "a\ny\nb\nz\n");
        assert_eq!(conflicts(&parts), 2);
        assert!(matches!(&parts[3], ConflictPart::Conflict { ours, theirs, ancestor: None, ours_line: 4, theirs_line: 4 } if ours.is_empty() && theirs == "z\n"));
    }

    #[test]
    fn binary_and_very_large_contents_are_not_merged_by_lines() {
        assert!(merge_clean(b"\0", b"\0a", b"\0b").is_none());
        let big = vec![b'a'; MAX_DIFF_INPUT + 1];
        assert!(merge_clean(b"a\n", b"a\n", &big).is_none());
    }

    /// Random edits: a clean result is the one an independent implementation
    /// gives, and the order of the sides does not matter. (Lines are distinct:
    /// with repeated ones, two correct diffs may differ.)
    #[test]
    fn agrees_with_an_independent_merge() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let (mut clean, mut dirty, mut stricter) = (0, 0, 0);
        for _ in 0..4000 {
            let base: Vec<String> = (0..rnd(14)).map(|i| format!("{i}\n")).collect();
            let mut edit = |tag: &str| {
                let mut v = base.clone();
                for k in 0..rnd(3) {
                    let at = rnd(v.len() as u64 + 1) as usize;
                    match rnd(3) {
                        0 => v.insert(at, format!("{tag}{k}\n")),
                        1 if at < v.len() => v[at] = format!("{tag}{k}\n"),
                        _ if at < v.len() => drop(v.remove(at)),
                        _ => {}
                    }
                }
                v.concat()
            };
            let (o, t) = (edit("o"), edit("t"));
            let b = base.concat();
            let parts = merge3(&b, &o, &t);
            assert_eq!(conflicts(&parts), conflicts(&merge3(&b, &t, &o)));
            let mine = merge_clean(b.as_bytes(), o.as_bytes(), t.as_bytes());
            let other = diffy::merge(&b, &o, &t).ok();
            match (&mine, &other) {
                (Some(m), Some(d)) => {
                    assert_eq!(m, d, "base {b:?} ours {o:?} theirs {t:?}");
                    clean += 1;
                }
                (None, Some(_)) => stricter += 1,
                (Some(m), None) => panic!("we merge what the other does not: {b:?} {o:?} {t:?} -> {m:?}"),
                (None, None) => dirty += 1,
            }
        }
        eprintln!("clean {clean}, conflicts {dirty}, only the other merged {stricter}");
        assert!(clean > 500 && dirty > 100);
    }
}
