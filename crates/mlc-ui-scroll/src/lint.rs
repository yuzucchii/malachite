//! A source scan that keeps raw scroll containers out of a crate (feature `test-support`). Every crate that draws has
//! one test that runs it on itself:
//!
//! ```text
//! /// Every scroll container of this crate takes part in scroll arbitration (docs/specs/scroll.md).
//! #[test]
//! fn no_raw_scroll_containers() {
//!     mlc_ui_kit::scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
//! }
//! ```
//!
//! It reads the crate's `src/` and `examples/` and reports
//!
//! * `overflow_x_scroll`, `overflow_y_scroll` and `overflow_scroll`, and `Overflow::Scroll`, the style they set: use
//!   [`ScrollExt`](crate::ScrollExt);
//! * a `uniform_list(..)` or `list(..)` without a `.guard_scroll(..)` in its own method chain. One inside its brackets
//!   does not count: that guards a list in a row, not this one.
//!
//! What is in comments and in string literals is not code and is not looked at. A site that has to stay raw says why at the
//! end of its line, `// scroll-lint: allow(<reason>)`, and is skipped.

use std::path::{Path, PathBuf};

const BANNED: [&str; 4] = ["overflow_x_scroll", "overflow_y_scroll", "overflow_scroll", "Overflow::Scroll"];
const LISTS: [&str; 2] = ["uniform_list", "list"];
const ALLOW: &str = "scroll-lint: allow(";

/// Fails with the list of raw scroll containers in the crate at `manifest_dir`, if there is one.
#[track_caller]
pub fn assert_no_raw_scrollers(manifest_dir: &str) {
    let found = raw_scrollers(manifest_dir);
    assert!(found.is_empty(), "{} raw scroll container(s) (docs/specs/scroll.md):\n{}", found.len(), found.join("\n"));
}

/// The raw scroll containers in the sources of the crate at `manifest_dir`, each as `file:line: what`.
pub fn raw_scrollers(manifest_dir: &str) -> Vec<String> {
    let root = Path::new(manifest_dir);
    let mut files = Vec::new();
    for dir in ["src", "examples"] {
        sources(&root.join(dir), &mut files);
    }
    assert!(!files.is_empty(), "{manifest_dir} has no sources: is it a crate's CARGO_MANIFEST_DIR?");
    files.sort();
    let mut found = Vec::new();
    for file in files {
        let name = file.strip_prefix(root).unwrap_or(&file).display().to_string();
        let source = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{name}: {e}"));
        found.extend(violations(&source).into_iter().map(|(line, what)| format!("{name}:{line}: {what}")));
    }
    found
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every violation in one source, as (line, what), in the order of the lines.
fn violations(source: &str) -> Vec<(usize, String)> {
    let code = code_only(source);
    let line = |at: usize| code[..at].matches('\n').count() + 1;
    let mut found = Vec::new();
    for banned in BANNED {
        for at in words(&code, banned) {
            found.push((line(at), format!("{banned} makes a raw scroll container: use ScrollExt::scroll_y / scroll_x / scroll_xy / scroll_axes")));
        }
    }
    for list in LISTS {
        for at in words(&code, list) {
            // A call: not an import, not a definition, not a method of something else.
            let before = code[..at].trim_end();
            let defined = before.split_whitespace().next_back() == Some("fn");
            let called = code[at + list.len()..].starts_with('(') && !before.ends_with('.') && !defined;
            if called && !chain(&code[at..]).contains(".guard_scroll(") {
                found.push((line(at), format!("a bare {list}(..) is a raw scroll container: add .guard_scroll(..) to its chain")));
            }
        }
    }
    found.sort();
    found
}

/// Where `word` stands in `code` as a whole word.
fn words<'a>(code: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    let part_of_word = |c: char| c.is_alphanumeric() || c == '_';
    code.match_indices(word).map(|(at, _)| at).filter(move |&at| {
        !code[..at].chars().next_back().is_some_and(part_of_word) && !code[at + word.len()..].chars().next().is_some_and(part_of_word)
    })
}

/// The call that `code` starts with and the method chain after it, without what is inside their brackets. It ends with
/// the expression: at a `;` or a `,`, or at the bracket that closes what the call stands in.
fn chain(code: &str) -> String {
    let (mut out, mut depth) = (String::new(), 0);
    for c in code.chars() {
        match c {
            ')' | ']' | '}' if depth == 0 => break,
            ';' | ',' if depth == 0 => break,
            ')' | ']' | '}' => depth -= 1,
            _ => {
                if depth == 0 {
                    out.push(c);
                }
                if matches!(c, '(' | '[' | '{') {
                    depth += 1;
                }
            }
        }
    }
    out
}

/// `source` with comments and the insides of string and character literals blanked out. Lines stay where they are, and
/// a line with an allow marker is blanked whole: that site has said why it is raw.
fn code_only(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let at = |i: usize| chars.get(i).copied().unwrap_or('\0');
    let mut code = String::with_capacity(source.len());
    let mut i = 0;
    while i < chars.len() {
        // One token that is not code ends at `end`; anything else is copied as it is.
        let end = match at(i) {
            '/' if at(i + 1) == '/' => (i..chars.len()).find(|&j| at(j) == '\n').unwrap_or(chars.len()),
            '/' if at(i + 1) == '*' => block_comment_end(&chars, i),
            '"' => string_end(&chars, i),
            'r' if !code.ends_with(|c: char| c.is_alphanumeric() || c == '_') || code.ends_with('b') => raw_string_end(&chars, i).unwrap_or(i),
            '\'' if at(i + 1) == '\\' => (i + 3..chars.len()).find(|&j| at(j) == '\'').map_or(chars.len(), |j| j + 1),
            '\'' if at(i + 2) == '\'' => i + 3,
            _ => i,
        };
        if end == i {
            code.push(at(i));
            i += 1;
        } else {
            code.extend(chars[i..end].iter().map(|&c| if c == '\n' { '\n' } else { ' ' }));
            i = end;
        }
    }
    let allowed = source.lines().map(|line| line.contains(ALLOW));
    code.lines().zip(allowed).map(|(line, allowed)| if allowed { "" } else { line }).collect::<Vec<_>>().join("\n")
}

fn block_comment_end(chars: &[char], start: usize) -> usize {
    let (mut i, mut depth) = (start, 0);
    while i + 1 < chars.len() {
        match (chars[i], chars[i + 1]) {
            ('/', '*') => depth += 1,
            ('*', '/') => depth -= 1,
            _ => {
                i += 1;
                continue;
            }
        }
        i += 2;
        if depth == 0 {
            return i;
        }
    }
    chars.len()
}

fn string_end(chars: &[char], start: usize) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '"' => return i + 1,
            _ => i += 1,
        }
    }
    chars.len()
}

/// The end of the raw string (`r".."`, `r#".."#`) that starts at the `r` at `start`, if one does.
fn raw_string_end(chars: &[char], start: usize) -> Option<usize> {
    let hashes = chars[start + 1..].iter().take_while(|&&c| c == '#').count();
    let open = start + 1 + hashes;
    if chars.get(open) != Some(&'"') {
        return None;
    }
    let closes = |i: usize| chars[i] == '"' && chars[i + 1..].iter().take(hashes).filter(|&&c| c == '#').count() == hashes;
    Some((open + 1..chars.len()).find(|&i| closes(i)).map_or(chars.len(), |i| i + 1 + hashes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines of `source` that are reported.
    fn lines(source: &str) -> Vec<usize> {
        violations(source).into_iter().map(|(line, _)| line).collect()
    }

    #[test]
    fn raw_scroll_containers_are_reported() {
        assert_eq!(lines("div().id(\"a\").overflow_y_scroll();\n\ndiv().when(c, Stateful::overflow_x_scroll);\ndiv().overflow_scroll()"), [1, 3, 4]);
        assert_eq!(lines("style.overflow.y = Some(gpui::Overflow::Scroll);\nstyle.overflow.y = Some(Overflow::Hidden);"), [1]);
        assert_eq!(lines("let l = gpui::uniform_list(\"x\", 3, f)\n    .track_scroll(&h)\n    .size_full();\nlist(state, f).flex_1();"), [1, 4]);
    }

    #[test]
    fn arbitrated_containers_are_not() {
        for fine in [
            "div().scroll_y(\"a\").child(div().scroll_axes(\"b\", x, false));",
            "let l = gpui::uniform_list(\"x\", 3, f).guard_scroll(&h).size_full();",
            "div().child(\n    list(state, f)\n        .guard_scroll(&state, \"k\")\n        .size_full(),\n)",
            // Not the list elements: an import, a definition, a method, other names.
            "use gpui::{list, uniform_list};\nfn list(x: u8) {}\npub(crate) fn uniform_list() {}\nx.list(2);\nx\n    .list(2);\nrender_list(1);\nlist_nav(2);",
        ] {
            assert!(lines(fine).is_empty(), "{fine}: {:?}", violations(fine));
        }
    }

    /// The case the rule is about: a list with a scroller in its rows. The guard of the inner one is not the outer one's.
    #[test]
    fn a_guarded_list_in_a_row_does_not_speak_for_the_list_around_it() {
        assert_eq!(lines("list(outer, |ix| {\n    uniform_list(\"in\", 3, f).guard_scroll(&h)\n}).flex_1()"), [1]);
        assert_eq!(lines("list(outer, |ix| {\n    uniform_list(\"in\", 3, f)\n}).guard_scroll(&outer, \"k\")"), [2]);
        assert_eq!(lines("row![list(a, f), list(b, f).guard_scroll(&b, \"k\")]"), [1], "nor does the next one in a row");
    }

    #[test]
    fn comments_and_literals_are_not_code() {
        for fine in [
            "// div().overflow_y_scroll()\n/* list(a, f) /* nested */ uniform_list(b) */\n/// `overflow_scroll()`",
            "let s = \"overflow_y_scroll() \\\" list(\";\nlet r = r#\"a \"list(x)\" b\"#;\nlet b = br\"list(x)\";",
            // Brackets in literals do not confuse where a chain ends, and neither do lifetimes.
            "list(state, f).when(c == ')', |d| d).child(\"(((\").child('\\'').guard_scroll(&state, \"k\");",
            "fn f<'a>(x: &'a str) -> &'a str { list(state, f).guard_scroll(&state, \"k\") }",
        ] {
            assert!(lines(fine).is_empty(), "{fine}: {:?}", violations(fine));
        }
        // Code after a string with slashes in it is still code.
        assert_eq!(lines("link(\"https://x.y\").overflow_y_scroll()\nlet c = '\"'; div().overflow_y_scroll()"), [1, 2]);
    }

    #[test]
    fn a_site_can_say_why_it_is_raw() {
        let source = "div().overflow_x_scroll(); // scroll-lint: allow(a label that never gets a wheel)\ndiv().overflow_x_scroll();";
        assert_eq!(lines(source), [2]);
    }

    #[test]
    fn the_scan_reads_the_crate_it_is_given() {
        // This crate makes the raw containers, in one place.
        let found = raw_scrollers(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|f| f.starts_with("src/area.rs:")), "{found:?}");
    }
}
