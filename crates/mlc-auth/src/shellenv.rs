//! Keys that live in the user's shell files (docs/specs/providers.md §6.4). **Owner: package A2 (`shell-env`).**
//!
//! `mlcd` is started by a LaunchAgent, which does not see what `~/.zshrc` exports. This module reads the files
//! themselves: only literal assignments (`export NAME="value"`, `NAME=value`, `export NAME='value'`), only for the
//! variable names it is asked about (the catalog's `key_env` names), never executing anything (no command
//! substitution, no `source`, no expansion). Values are secrets: they are returned to the caller and never logged,
//! printed or put in an error message.

use std::io::Read;
use std::path::{Path, PathBuf};

/// A shell file larger than this is not a shell file we want to read.
const MAX_FILE_BYTES: u64 = 1 << 20;
/// Real API keys are far shorter; a longer "value" is something else.
const MAX_VALUE_BYTES: usize = 4096;

/// A literal assignment found in a shell file.
#[derive(Clone, PartialEq, Eq)]
pub struct Found {
    pub var: String,
    /// The file it was found in, as `~/.zshrc`.
    pub file: String,
    pub line: usize,
    value: String,
}

impl Found {
    /// The secret. Handle with care.
    pub fn value(&self) -> &str { &self.value }
}

impl std::fmt::Debug for Found {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Found").field("var", &self.var).field("file", &self.file).field("line", &self.line).field("value", &"<redacted>").finish()
    }
}

/// The files searched, in the order a shell reads them, later ones winning.
pub fn rc_files(home: &Path) -> Vec<PathBuf> {
    [".zshenv", ".zprofile", ".zshrc", ".bash_profile", ".bashrc", ".profile"].iter().map(|f| home.join(f)).collect()
}

/// The literal assignments of `wanted` variables in `text`, as `(name, value, 1-based line)`. Pure, so it can be tested
/// without files. A name assigned several times appears once, with its last assignment. A line is read whole or not at
/// all: anything that is not a plain literal (substitution, expansion, an unterminated quote, a command after the
/// assignment) drops the entire line, so a key is never read in part. Nothing is executed.
pub fn parse_exports(text: &str, wanted: &[String]) -> Vec<(String, String, usize)> {
    let mut out: Vec<(String, String, usize)> = Vec::new();
    if wanted.is_empty() {
        return out;
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (i, line) in text.lines().enumerate() {
        let Some(found) = parse_line(line, wanted) else { continue };
        for (name, value) in found {
            out.retain(|(n, _, _)| *n != name);
            out.push((name, value, i.saturating_add(1)));
        }
    }
    out
}

fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// Split at the first blank: the word and what follows (blank included).
fn split_word(s: &str) -> (&str, &str) {
    let end = s.find(is_blank).unwrap_or(s.len());
    s.split_at(end)
}

/// The wanted assignments of one line, or `None` when the line is not something to read at all.
fn parse_line(line: &str, wanted: &[String]) -> Option<Vec<(String, String)>> {
    let mut rest = line.trim_start_matches(is_blank);
    if rest.is_empty() || rest.starts_with('#') {
        return None;
    }
    let (first, after) = split_word(rest);
    let mut keyword = false;
    match first {
        "export" | "readonly" => {
            keyword = true;
            rest = after;
        }
        // Only the forms that export count: `typeset NAME=x` makes a shell-local variable.
        "typeset" | "declare" => {
            keyword = true;
            rest = after;
            let mut exported = false;
            loop {
                let (tok, after) = split_word(rest.trim_start_matches(is_blank));
                let Some(flags) = tok.strip_prefix('-') else { break };
                if flags.is_empty() || !flags.chars().all(|c| c.is_ascii_alphabetic()) {
                    return None;
                }
                exported |= flags.contains('x');
                rest = after;
            }
            if !exported {
                return None;
            }
        }
        _ => {}
    }

    let mut found = Vec::new();
    loop {
        rest = rest.trim_start_matches(is_blank);
        if rest.is_empty() || rest.starts_with('#') {
            return Some(found);
        }
        let name_len = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
        let (name, tail) = rest.split_at(name_len);
        if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        match tail.strip_prefix('=') {
            Some(value_text) => {
                let (value, after) = parse_word(value_text)?;
                if let Some(value) = wanted.iter().any(|w| w == name).then(|| clean(value)).flatten() {
                    found.push((name.to_string(), value));
                }
                rest = after;
                if let Some(after_semi) = rest.strip_prefix(';') {
                    // `export K=v;` is fine; a second command after it is not ours to interpret.
                    let after_semi = after_semi.trim_start_matches(is_blank);
                    return (after_semi.is_empty() || after_semi.starts_with('#')).then_some(found);
                }
            }
            None => {
                // `export NAME` (no value) is harmless on an export line; `NAME+=x`, a bare command word or
                // `export NAME;` are not literal assignments, so the line is dropped.
                if !keyword || !(tail.is_empty() || tail.starts_with(is_blank)) {
                    return None;
                }
                rest = tail;
            }
        }
    }
}

/// One shell word made of unquoted, 'single' and "double" quoted pieces, ending at a blank, `;` or the end of the
/// line. Returns the literal text and the rest, or `None` if any piece is not literal.
fn parse_word(s: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    while let Some((idx, c)) = chars.next() {
        match c {
            ' ' | '\t' | ';' => return Some((out, s.split_at(idx).1)),
            '\'' => loop {
                match chars.next()?.1 {
                    '\'' => break,
                    ch => out.push(ch),
                }
            },
            '"' => loop {
                match chars.next()?.1 {
                    '"' => break,
                    '\\' => match chars.next()?.1 {
                        e @ ('"' | '\\' | '$' | '`') => out.push(e),
                        // Any other backslash stays literal inside double quotes.
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    },
                    '$' | '`' => return None,
                    ch => out.push(ch),
                }
            },
            // Expansion, substitution, escapes, redirections, pipes and subshells are not literals. A leading `~`
            // expands to a path.
            '$' | '`' | '\\' | '&' | '|' | '<' | '>' | '(' | ')' => return None,
            '~' if idx == 0 => return None,
            c => out.push(c),
        }
    }
    Some((out, ""))
}

/// Trim, and drop what cannot be a key.
fn clean(value: String) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_VALUE_BYTES || value.chars().any(char::is_control) {
        return None;
    }
    Some(value.to_string())
}

/// Scan the user's shell files for `wanted` variables. A variable set in several files yields the last
/// assignment of the last file. Files that are missing, unreadable, not UTF-8, symlinks to outside `home` or over
/// 1 MiB are skipped. Results follow the order of `wanted`.
pub fn scan(home: &Path, wanted: &[String]) -> Vec<Found> {
    if wanted.is_empty() {
        return Vec::new();
    }
    let Ok(home_real) = std::fs::canonicalize(home) else { return Vec::new() };
    let mut latest: Vec<Found> = Vec::new();
    for path in rc_files(home) {
        let Some(text) = read_rc(&path, &home_real) else { continue };
        let file = display_name(home, &path);
        for (var, value, line) in parse_exports(&text, wanted) {
            latest.retain(|f| f.var != var);
            latest.push(Found { var, file: file.clone(), line, value });
        }
    }
    latest.sort_by_key(|f| wanted.iter().position(|w| *w == f.var).unwrap_or(usize::MAX));
    latest
}

fn display_name(home: &Path, path: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => path.file_name().map(|n| format!("~/{}", n.to_string_lossy())).unwrap_or_default(),
    }
}

/// The file's text, or `None` when it must not be read.
fn read_rc(path: &Path, home_real: &Path) -> Option<String> {
    let link = std::fs::symlink_metadata(path).ok()?;
    if link.file_type().is_symlink() {
        // A dotfile manager's link into the home directory is normal; one that leads elsewhere is not ours to follow.
        let target = std::fs::canonicalize(path).ok()?;
        if !target.starts_with(home_real) {
            return None;
        }
    }
    // Follows the link: a FIFO or a directory must not be opened (a FIFO would block).
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut buf = Vec::new();
    // The size can change after the check: bound the read itself.
    std::fs::File::open(path).ok()?.take(MAX_FILE_BYTES.saturating_add(1)).read_to_end(&mut buf).ok()?;
    if u64::try_from(buf.len()).map_or(true, |n| n > MAX_FILE_BYTES) {
        return None;
    }
    String::from_utf8(buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn one(text: &str) -> Option<String> {
        parse_exports(text, &w(&["KEY"])).into_iter().next().map(|(_, v, _)| v)
    }

    #[test]
    fn quoting_forms() {
        assert_eq!(one(r#"export KEY="abc""#).as_deref(), Some("abc"));
        assert_eq!(one("export KEY='abc'").as_deref(), Some("abc"));
        assert_eq!(one("export KEY=abc").as_deref(), Some("abc"));
        assert_eq!(one("KEY=abc").as_deref(), Some("abc"));
        assert_eq!(one(r#"  KEY="abc""#).as_deref(), Some("abc"));
        assert_eq!(one("\t\texport KEY=abc").as_deref(), Some("abc"));
        assert_eq!(one("typeset -x KEY=abc").as_deref(), Some("abc"));
        assert_eq!(one("typeset -gx KEY='abc'").as_deref(), Some("abc"));
        assert_eq!(one("declare -x KEY=abc").as_deref(), Some("abc"));
        assert_eq!(one("readonly KEY=abc").as_deref(), Some("abc"));
        // Adjacent pieces concatenate, as in a shell.
        assert_eq!(one(r#"export KEY="ab"'cd'ef"#).as_deref(), Some("abcdef"));
        assert_eq!(one("export KEY=abc\r\n").as_deref(), Some("abc"));
        assert_eq!(one("\u{feff}export KEY=abc").as_deref(), Some("abc"));
        // Trimmed, but only the outside.
        assert_eq!(one(r#"export KEY="  a b  ""#).as_deref(), Some("a b"));
        // `typeset` without -x is not an export; `-x` flags must be plain letters.
        assert_eq!(one("typeset KEY=abc"), None);
        assert_eq!(one("declare -r KEY=abc"), None);
        assert_eq!(one("declare +x KEY=abc"), None);
    }

    #[test]
    fn several_assignments_on_one_line() {
        let got = parse_exports("export A=1 KEY=2 B=3", &w(&["KEY", "A"]));
        assert_eq!(got, vec![("A".into(), "1".into(), 1), ("KEY".into(), "2".into(), 1)]);
        // A command prefix (`KEY=x cmd`) is not an export of the variable.
        assert_eq!(one("KEY=abc some_command"), None);
        assert_eq!(one("KEY=abc && some_command"), None);
        // The whole line is dropped, not read in part.
        assert_eq!(one(r#"export OTHER="$(x)" KEY=abc"#), None);
    }

    #[test]
    fn escapes_in_double_quotes() {
        assert_eq!(one(r#"export KEY="a\"b""#).as_deref(), Some("a\"b"));
        assert_eq!(one(r#"export KEY="a\\b""#).as_deref(), Some("a\\b"));
        assert_eq!(one(r#"export KEY="a\$b""#).as_deref(), Some("a$b"));
        assert_eq!(one(r#"export KEY="a\nb""#).as_deref(), Some("a\\nb"));
        // No escapes in single quotes: the backslash is the value.
        assert_eq!(one(r"export KEY='a\b'").as_deref(), Some("a\\b"));
        assert_eq!(one(r#"export KEY='a"b'"#).as_deref(), Some("a\"b"));
        assert_eq!(one(r#"export KEY="a'b""#).as_deref(), Some("a'b"));
    }

    #[test]
    fn trailing_comments() {
        assert_eq!(one(r#"export KEY="abc" # work key"#).as_deref(), Some("abc"));
        assert_eq!(one("export KEY='abc' # work key").as_deref(), Some("abc"));
        assert_eq!(one("export KEY=abc # work key").as_deref(), Some("abc"));
        assert_eq!(one("export KEY=abc;# work key").as_deref(), Some("abc"));
        // A `#` inside the word is part of the value; one inside quotes always is.
        assert_eq!(one("export KEY=ab#c").as_deref(), Some("ab#c"));
        assert_eq!(one(r#"export KEY="ab # c""#).as_deref(), Some("ab # c"));
        assert_eq!(one("export KEY=abc;").as_deref(), Some("abc"));
    }

    #[test]
    fn refusals() {
        for bad in [
            r#"export KEY="$(pass show k)""#,
            "export KEY=$(pass show k)",
            "export KEY=`pass show k`",
            r#"export KEY="`pass show k`""#,
            r#"export KEY="$OTHER""#,
            "export KEY=$OTHER",
            r#"export KEY="${OTHER}""#,
            r#"export KEY="$((1+2))""#,
            r#"export KEY="abc$""#,
            "export KEY=$'abc'",
            r#"export KEY="abc"#,
            "export KEY='abc",
            r#"export KEY="abc\"#,
            "export KEY=~/key",
            "export KEY=a|b",
            "export KEY=a>b",
            "export KEY=a&b",
            r"export KEY=a\ b",
            "export KEY=abc; echo hi",
            "export KEY=",
            r#"export KEY="""#,
            "export KEY=''",
            r#"export KEY="   ""#,
            "KEY+=abc",
            "export KEY+=abc",
            "export KEY",
            "export KEY;",
            "export -n KEY=abc",
            "export KEY = abc",
            "KEY =abc",
            "export KEYX=abc",
            "export key=abc",
            "export 1KEY=abc",
        ] {
            assert_eq!(one(bad), None, "{bad}");
        }
    }

    #[test]
    fn rejected_line_leaves_earlier_value_alone() {
        // The earlier literal stays; the dynamic line is skipped, never partially read.
        let got = parse_exports("export KEY=first\nexport KEY=\"pre$(x)post\"\n", &w(&["KEY"]));
        assert_eq!(got, vec![("KEY".into(), "first".into(), 1)]);
    }

    #[test]
    fn length_limit() {
        let ok = "a".repeat(MAX_VALUE_BYTES);
        let long = "a".repeat(MAX_VALUE_BYTES + 1);
        assert_eq!(one(&format!("export KEY={ok}")).as_deref(), Some(ok.as_str()));
        assert_eq!(one(&format!("export KEY={long}")), None);
        assert_eq!(one(&format!("export KEY=\"{long}\"")), None);
    }

    #[test]
    fn control_characters_are_refused() {
        assert_eq!(one("export KEY='a\u{1b}[31mb'"), None);
        assert_eq!(one("export KEY='a\tb'"), None);
    }

    #[test]
    fn commented_out_lines() {
        assert_eq!(one("# export KEY=abc"), None);
        assert_eq!(one("   #export KEY=abc"), None);
        assert_eq!(one("#KEY=abc\n\n  # more\n"), None);
        // Only the commented line is ignored.
        let got = parse_exports("# export KEY=old\nexport KEY=new\n# export KEY=newer\n", &w(&["KEY"]));
        assert_eq!(got, vec![("KEY".into(), "new".into(), 2)]);
    }

    #[test]
    fn last_assignment_wins_and_line_numbers() {
        let text = "export A=1\n\nexport KEY=one\nexport A=2\n  KEY='two'\n";
        let got = parse_exports(text, &w(&["KEY", "A"]));
        assert_eq!(got, vec![("A".into(), "2".into(), 4), ("KEY".into(), "two".into(), 5)]);
    }

    #[test]
    fn only_wanted_names() {
        assert!(parse_exports("export OTHER=abc\nexport PATH=\"$PATH:/x\"\n", &w(&["KEY"])).is_empty());
        assert!(parse_exports("export KEY=abc", &[]).is_empty());
    }

    #[test]
    fn indentation_and_control_flow_are_not_parsed() {
        // A line inside an `if` is a candidate like any other; nothing tries to follow the flow.
        assert_eq!(one("if true; then\n  export KEY=abc\nfi\n").as_deref(), Some("abc"));
        // But a one-line `if ...; then export` does not start with an assignment.
        assert_eq!(one("if true; then export KEY=abc; fi"), None);
    }

    fn home_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(home.path().join(name), text).unwrap();
        }
        home
    }

    #[test]
    fn scan_later_file_wins_and_names_the_file() {
        let home = home_with(&[
            (".zshenv", "export KEY=from-zshenv\nexport OTHER=o\n"),
            (".zshrc", "export KEY=\"from-zshrc\"\nexport KEY=\"$(dynamic)\"\n"),
            (".profile", "export OTHER=late\n"),
        ]);
        let got = scan(home.path(), &w(&["KEY", "OTHER", "MISSING"]));
        assert_eq!(got.len(), 2);
        assert_eq!((got[0].var.as_str(), got[0].value(), got[0].file.as_str(), got[0].line), ("KEY", "from-zshrc", "~/.zshrc", 1));
        assert_eq!((got[1].var.as_str(), got[1].value(), got[1].file.as_str(), got[1].line), ("OTHER", "late", "~/.profile", 1));
    }

    #[test]
    fn scan_skips_unreadable_files() {
        let home = tempfile::tempdir().unwrap();
        // Not UTF-8 is skipped whole, never decoded lossily.
        std::fs::write(home.path().join(".zshenv"), b"export KEY=bad\n\xff\xfe\n").unwrap();
        // Over 1 MiB is skipped.
        let mut big = "# pad\n".repeat(200_000);
        big.push_str("export KEY=big\n");
        std::fs::write(home.path().join(".zprofile"), big).unwrap();
        // A directory with an rc name is not a file.
        std::fs::create_dir(home.path().join(".bashrc")).unwrap();
        std::fs::write(home.path().join(".profile"), "export KEY=ok\n").unwrap();
        let got = scan(home.path(), &w(&["KEY"]));
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].value(), got[0].file.as_str()), ("ok", "~/.profile"));
        assert!(scan(&home.path().join("nonexistent"), &w(&["KEY"])).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn scan_symlinks() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("rc"), "export KEY=outside\n").unwrap();
        let home = tempfile::tempdir().unwrap();
        symlink(outside.path().join("rc"), home.path().join(".zshrc")).unwrap();
        assert!(scan(home.path(), &w(&["KEY"])).is_empty(), "a link out of home is not followed");

        // A link into home (a dotfile checkout) is fine, and the file is still shown as the rc name.
        std::fs::create_dir(home.path().join("dotfiles")).unwrap();
        std::fs::write(home.path().join("dotfiles/zshrc"), "export KEY=inside\n").unwrap();
        std::fs::remove_file(home.path().join(".zshrc")).unwrap();
        symlink(home.path().join("dotfiles/zshrc"), home.path().join(".zshrc")).unwrap();
        let got = scan(home.path(), &w(&["KEY"]));
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].value(), got[0].file.as_str()), ("inside", "~/.zshrc"));

        // An in-home link that leads on to the outside is refused too (the final target counts), and a dangling one is skipped.
        symlink(home.path().join(".zshrc"), home.path().join(".bashrc")).unwrap();
        symlink(outside.path().join("rc"), home.path().join("hop")).unwrap();
        std::fs::remove_file(home.path().join(".bashrc")).unwrap();
        symlink(home.path().join("hop"), home.path().join(".bashrc")).unwrap();
        symlink(home.path().join("gone"), home.path().join(".profile")).unwrap();
        let got = scan(home.path(), &w(&["KEY"]));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].value(), "inside");
    }

    #[test]
    fn debug_does_not_show_the_value() {
        let home = home_with(&[(".zshrc", "export KEY=sk-very-secret-123\n")]);
        let got = scan(home.path(), &w(&["KEY"]));
        assert_eq!(got[0].value(), "sk-very-secret-123");
        for text in [format!("{:?}", got[0]), format!("{:#?}", got), format!("{:?}", got.clone())] {
            assert!(!text.contains("sk-very-secret"), "{text}");
            assert!(text.contains("<redacted>"));
        }
    }
}
