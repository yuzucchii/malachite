//! A guard on the kit's own sources (compiled for tests only): no scroll container may be made the raw GPUI way.
//!
//! GPUI scrolls every container under the pointer for one wheel event, so a scroller in a scroller moves both. The
//! kit's rule (`docs/specs/scroll.md`): scroll containers are made with `ScrollExt::scroll_y/scroll_x/scroll_xy/
//! scroll_axes`, and a `uniform_list` or `list` is guarded with `guard_scroll`. This test reads every source of the kit
//! (`src/` and `examples/`, but not the scroll module itself, which is where the raw calls are made, and not this file,
//! which holds them as data) and fails on:
//!
//! * a call of `overflow_x_scroll`, `overflow_y_scroll` or `overflow_scroll`;
//! * a `uniform_list(..)` or `list(..)` expression that does not contain `.guard_scroll(`.
//!
//! The allowlist is empty. A site that really must stay raw says why on its own line, with a comment that holds
//! `scroll-lint: allow(<reason>)`, and is skipped here.

use std::path::{Path, PathBuf};

const BANNED_CALLS: [&str; 3] = ["overflow_x_scroll(", "overflow_y_scroll(", "overflow_scroll("];
const LIST_CALLS: [&str; 2] = ["uniform_list(", "list("];
const ALLOW: &str = "scroll-lint: allow(";

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The source with comments removed (a line's `//` tail), keeping the lines. A line that carries an allow marker
/// is blanked altogether: that site has said why it is raw.
fn code_only(source: &str) -> String {
    source
        .lines()
        .map(|line| {
            if line.contains(ALLOW) {
                return "";
            }
            match line.find("//") {
                Some(at) => &line[..at],
                None => line,
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `call` occurs at `at` as a whole identifier that is being called (`list(` in `gpui::list(` or `= list(`,
/// but not in `render_list(`, `.list(` or the definition `fn list(`).
fn is_call_at(code: &str, at: usize) -> bool {
    let before = &code[..at];
    let attached = before.chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.');
    let defined = before.trim_end().ends_with("fn") && before.ends_with(' ');
    !attached && !defined
}

/// The text from `start` to the end of the expression statement it begins: the next `;` outside every bracket.
fn statement_from(code: &str, start: usize) -> &str {
    let mut depth = 0i32;
    for (i, c) in code[start..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth < 0 {
                    return &code[start..start + i];
                }
            }
            ';' if depth == 0 => return &code[start..start + i],
            _ => {}
        }
    }
    &code[start..]
}

fn line_of(code: &str, at: usize) -> usize {
    code[..at].matches('\n').count() + 1
}

/// Every violation in one source, as `file:line: what`.
fn violations(name: &str, source: &str) -> Vec<String> {
    let code = code_only(source);
    let mut found = Vec::new();
    for banned in BANNED_CALLS {
        for (at, _) in code.match_indices(banned) {
            found.push(format!("{name}:{}: {banned}..) makes a raw scroll container, use ScrollExt::scroll_y/scroll_x/scroll_xy", line_of(&code, at)));
        }
    }
    for call in LIST_CALLS {
        for (at, _) in code.match_indices(call) {
            if is_call_at(&code, at) && !statement_from(&code, at).contains(".guard_scroll(") {
                found.push(format!("{name}:{}: a bare {call}..) is an unguarded scroll container, add .guard_scroll(..)", line_of(&code, at)));
            }
        }
    }
    found
}

#[test]
fn the_kit_makes_no_raw_scroll_container() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["src", "examples"] {
        sources(&root.join(dir), &mut files);
    }
    // The scroll module makes the raw calls, and this file holds them as data.
    let scroll_module = root.join("src").join("scroll");
    let skipped = [root.join("src").join("scroll.rs"), root.join("src").join("scroll_lint.rs")];
    files.retain(|f| !f.starts_with(&scroll_module) && !skipped.contains(f));
    assert!(files.len() > 20, "the walk finds the kit's sources ({})", files.len());
    let mut all = Vec::new();
    for file in &files {
        let name = file.strip_prefix(root).unwrap().display().to_string();
        all.extend(violations(&name, &std::fs::read_to_string(file).unwrap()));
    }
    assert!(all.is_empty(), "raw scroll containers (docs/specs/scroll.md):\n{}", all.join("\n"));
}

#[test]
fn the_scan_sees_what_it_is_meant_to_see() {
    let bad = "fn f() {\n    div().id(\"a\").overflow_y_scroll();\n    let l = gpui::uniform_list(\"x\", 3, f).track_scroll(&h);\n    list(state, f).flex_1();\n}\n";
    assert_eq!(violations("bad.rs", bad).len(), 3, "{:?}", violations("bad.rs", bad));
    let good = "fn f() {\n    div().scroll_y(\"a\");\n    let l = gpui::uniform_list(\"x\", 3, f).guard_scroll(&h).size_full();\n    list(state, f).guard_scroll(&state, \"k\");\n    render_list(1); x.list(2);\n    // div().overflow_y_scroll() in a comment\n}\n";
    assert!(violations("good.rs", good).is_empty(), "{:?}", violations("good.rs", good));
    let allowed = "fn f() {\n    div().overflow_x_scroll(); // scroll-lint: allow(a clipped label that never gets a wheel)\n}\n";
    assert!(violations("allowed.rs", allowed).is_empty());
}
