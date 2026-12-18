//! Simulated shell for the mock source (ARCHIVE `terminal/shell.rs`): a tiny
//! interpreter over the project's files as the store lists them (`main`).
//! Paths never reach the host OS. `cat` and `grep` need the file contents, so
//! they answer a request ([`Outcome::Read`], [`Outcome::Grep`]) that the
//! terminal sends through the store and finishes with [`read_output`] /
//! [`grep_output`].
use std::collections::BTreeSet;

use mlc_protocol::GrepHit;
use mlc_protocol::files::FileContents;

use super::session::{Kind, Session};

/// Most bytes `cat` shows.
pub(super) const CAT_LIMIT: u64 = 256 * 1024;
/// Most lines `grep` asks the store for.
pub(super) const GREP_LIMIT: u32 = 200;

const HELP: &str = "ls [path]   List files and folders
cd [path]   Change folder, .. goes up
pwd         Show current folder
cat <file>  Read a file
find <text> Search file names
grep <text> Search file contents
echo <text> Print text
history     Show recent commands
clear       Clear output (Ctrl+L)
↑ / ↓       Recall commands";

/// What a submitted line needs next.
#[derive(Debug, PartialEq)]
pub(super) enum Outcome {
    /// Finished (output, if any, is in the transcript).
    Done,
    /// Read this project-relative file, then [`read_output`].
    Read(String),
    /// Search the project's contents, then [`grep_output`] (`folder` = the cwd).
    Grep { query: String, folder: String },
}

/// The prompt row of a command typed in `cwd`.
pub(super) fn prompt(cwd: &str, line: &str) -> String { format!("/{cwd} $ {line}") }

/// Run `raw` in `session` over `files` (project-relative paths; `None` while
/// the listing loads).
pub(super) fn submit(session: &mut Session, raw: &str, files: Option<&[String]>) -> Outcome {
    let line = raw.trim();
    if line.is_empty() {
        return Outcome::Done;
    }
    session.remember(line);
    if line == "clear" {
        session.clear();
        return Outcome::Done;
    }
    session.push(Kind::Prompt, &prompt(&session.cwd, line));
    let (cmd, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let arg = rest.trim();
    let files: &[String] = match files {
        Some(files) => files,
        None if matches!(cmd, "ls" | "cd" | "cat" | "find") => {
            session.push(Kind::Note, "The project's files are still loading. Try again in a moment.");
            return Outcome::Done;
        }
        None => &[],
    };
    match evaluate(session, cmd, arg, files) {
        Ok(Reply::Text(text)) => {
            if !text.is_empty() {
                session.push(Kind::Out, &text);
            }
            Outcome::Done
        }
        Ok(Reply::Ask(outcome)) => outcome,
        Err(message) => {
            session.push(Kind::Err, &message);
            Outcome::Done
        }
    }
}

enum Reply {
    Text(String),
    Ask(Outcome),
}

fn evaluate(session: &mut Session, cmd: &str, arg: &str, files: &[String]) -> Result<Reply, String> {
    let path = resolve(&session.cwd, arg);
    Ok(Reply::Text(match cmd {
        "help" => HELP.to_owned(),
        "pwd" if arg.is_empty() => format!("/{}", session.cwd),
        "echo" => arg.to_owned(),
        "history" if arg.is_empty() => session.history_text(),
        "cat" if !arg.is_empty() => {
            if !files.contains(&path) {
                return Err(format!("No file at /{path}"));
            }
            return Ok(Reply::Ask(Outcome::Read(path)));
        }
        "ls" | "cd" => {
            let dir = if cmd == "cd" && arg.is_empty() { String::new() } else { path };
            let names = descendants(files, &dir)
                .map(|name| name.split_once('/').map(|(folder, _)| format!("{folder}/")).unwrap_or_else(|| name.to_owned()))
                .collect::<BTreeSet<_>>();
            if !dir.is_empty() && names.is_empty() {
                return Err(format!("No folder at /{dir}"));
            }
            if cmd == "cd" {
                session.cwd = dir;
                String::new()
            } else {
                names.into_iter().collect::<Vec<_>>().join("\n")
            }
        }
        "find" if !arg.is_empty() => {
            let query = arg.to_lowercase();
            let hits: Vec<&str> = descendants(files, &session.cwd).filter(|p| p.to_lowercase().contains(&query)).collect();
            if hits.is_empty() { "No matches in this folder.".into() } else { hits.join("\n") }
        }
        "grep" if !arg.is_empty() => return Ok(Reply::Ask(Outcome::Grep { query: arg.to_owned(), folder: session.cwd.clone() })),
        "cat" | "find" | "grep" => return Err(format!("{cmd} needs a file or search term.")),
        _ => return Err("Unsupported command. Type help to explore the simulated shell.".into()),
    }))
}

/// Finish `cat`: the file's text (or why there is none).
pub(super) fn read_output(session: &mut Session, path: &str, result: Result<FileContents, String>) {
    match result {
        Ok(FileContents { text: Some(text), truncated, .. }) => {
            session.push(Kind::Out, text.strip_suffix('\n').unwrap_or(&text));
            if truncated {
                session.push(Kind::Note, &format!("Showing the first {} KiB.", CAT_LIMIT / 1024));
            }
        }
        Ok(FileContents { size, .. }) => session.push(Kind::Note, &format!("/{path} is a binary file ({size} bytes).")),
        Err(e) => session.push(Kind::Err, &format!("Could not read /{path}: {e}")),
    }
}

/// Finish `grep`: matching lines under `folder`, relative to it.
pub(super) fn grep_output(session: &mut Session, folder: &str, result: Result<Vec<GrepHit>, String>) {
    match result {
        Ok(hits) => {
            let prefix = if folder.is_empty() { String::new() } else { format!("{folder}/") };
            let lines: Vec<String> = hits
                .iter()
                .filter_map(|h| h.path.strip_prefix(&prefix).map(|rel| format!("{rel}:{}  {}", h.line, h.text.trim())))
                .collect();
            if lines.is_empty() {
                session.push(Kind::Out, "No matches in this folder.");
            } else {
                session.push(Kind::Out, &lines.join("\n"));
                if hits.len() >= GREP_LIMIT as usize {
                    session.push(Kind::Note, &format!("Showing the first {GREP_LIMIT} matches in the project."));
                }
            }
        }
        Err(e) => session.push(Kind::Err, &format!("Search failed: {e}")),
    }
}

/// Keep `cwd` if it is a folder of `files`, else go to the project root.
pub(super) fn restore_folder(session: &mut Session, cwd: &str, files: &[String]) {
    let folder = resolve("", cwd);
    session.cwd = if folder.is_empty() || descendants(files, &folder).next().is_some() { folder } else { String::new() };
}

fn descendants<'a>(files: &'a [String], cwd: &str) -> impl Iterator<Item = &'a str> {
    let prefix = if cwd.is_empty() { String::new() } else { format!("{cwd}/") };
    files.iter().filter_map(move |file| file.strip_prefix(&prefix))
}

fn resolve(cwd: &str, arg: &str) -> String {
    let normalized = arg.replace('\\', "/");
    let mut components: Vec<&str> = if normalized.starts_with('/') || normalized == "~" || normalized.starts_with("~/") || cwd.is_empty() {
        Vec::new()
    } else {
        cwd.split('/').collect()
    };
    for part in normalized.split('/') {
        match part {
            "" | "." | "~" => (),
            ".." => {
                components.pop();
            }
            _ => components.push(part),
        }
    }
    components.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> Vec<String> { ["src/lib.rs", "src/api/test.rs", "src2/a.rs", "read me"].map(String::from).to_vec() }

    fn last(s: &Session) -> (String, Kind) {
        let line = s.row(s.rows() - 1).unwrap();
        (line.text.to_string(), line.kind)
    }

    fn body(s: &Session, from: usize) -> String { (from..s.rows()).map(|ix| s.row(ix).unwrap().text.to_string()).collect::<Vec<_>>().join("\n") }

    #[test]
    fn directory_boundaries_and_literal_paths() {
        let files = fixtures();
        let mut s = Session::default();
        assert_eq!(submit(&mut s, "cd src", Some(&files)), Outcome::Done);
        assert_eq!(s.cwd, "src");
        let start = s.rows();
        submit(&mut s, "ls", Some(&files));
        assert_eq!(s.row(start).unwrap().text.as_ref(), "/src $ ls");
        assert_eq!(body(&s, start + 1), "api/\nlib.rs");
        assert_eq!(submit(&mut s, "grep init", Some(&files)), Outcome::Grep { query: "init".into(), folder: "src".into() });
        submit(&mut s, "cd ../bad", Some(&files));
        assert_eq!(s.cwd, "src");
        assert_eq!(last(&s), ("No folder at /bad".into(), Kind::Err));
        assert_eq!(submit(&mut s, "cat ../../read me", Some(&files)), Outcome::Read("read me".into()));
        assert_eq!(submit(&mut s, "cat lib.rs && echo hacked", Some(&files)), Outcome::Done);
        assert_eq!(last(&s).1, Kind::Err);
        assert_eq!(resolve("src/api", r"\src\lib.rs"), "src/lib.rs");
        submit(&mut s, "find TEST", Some(&files));
        assert_eq!(last(&s), ("api/test.rs".into(), Kind::Out));
        submit(&mut s, "rm -rf /", Some(&files));
        assert_eq!(last(&s), ("Unsupported command. Type help to explore the simulated shell.".into(), Kind::Err));
    }

    #[test]
    fn requests_finish_into_the_transcript() {
        let mut s = Session::default();
        s.cwd = "src".into();
        let hits = vec![
            GrepHit { path: "src/lib.rs".into(), line: 1, text: "pub fn init() {}".into() },
            GrepHit { path: "src/api/test.rs".into(), line: 1, text: "  Init test".into() },
            GrepHit { path: "src2/a.rs".into(), line: 1, text: "init".into() },
        ];
        grep_output(&mut s, "src", Ok(hits));
        assert_eq!(body(&s, 0), "lib.rs:1  pub fn init() {}\napi/test.rs:1  Init test");
        s.clear();
        grep_output(&mut s, "docs", Ok(vec![]));
        assert_eq!(last(&s).0, "No matches in this folder.");
        let text = FileContents { path: "a".into(), branch: None, text: Some("x\ny\n".into()), size: 4, truncated: true };
        s.clear();
        read_output(&mut s, "a", Ok(text));
        assert_eq!(body(&s, 0), "x\ny\nShowing the first 256 KiB.");
        let binary = FileContents { path: "i.png".into(), branch: None, text: None, size: 9, truncated: false };
        read_output(&mut s, "i.png", Ok(binary));
        assert_eq!(last(&s).0, "/i.png is a binary file (9 bytes).");
    }

    #[test]
    fn listing_not_loaded_yet_and_clear() {
        let mut s = Session::default();
        submit(&mut s, "echo hey", None);
        assert_eq!(s.transcript(), "/ $ echo hey\nhey");
        submit(&mut s, "ls", None);
        assert_eq!(last(&s).1, Kind::Note);
        submit(&mut s, "clear", None);
        assert!(s.is_empty());
        assert_eq!(s.recall(true, "partial").as_deref(), Some("clear"));
    }

    #[test]
    fn opening_folder_validates_it_without_logging_a_command() {
        let mut session = Session::default();
        let files = fixtures();
        restore_folder(&mut session, "src/api", &files);
        assert_eq!(session.cwd, "src/api");
        assert!(session.is_empty() && session.history_len() == 0);
        restore_folder(&mut session, "src/missing", &files);
        assert!(session.cwd.is_empty());
    }

    #[test]
    fn transcript_clear_does_not_break_history_or_leak_between_projects() {
        let (mut a, mut b) = (Session::default(), Session::default());
        submit(&mut a, "pwd", None);
        submit(&mut a, "echo alpha", None);
        submit(&mut b, "echo beta", None);
        assert_eq!(a.recall(true, "draft").as_deref(), Some("echo alpha"));
        a.clear();
        assert_eq!(b.recall(true, "other").as_deref(), Some("echo beta"));
        assert_eq!(a.recall(true, "echo alpha").as_deref(), Some("pwd"));
        assert_eq!(a.recall(false, "pwd").as_deref(), Some("echo alpha"));
        assert_eq!(a.recall(false, "echo alpha").as_deref(), Some("draft"));
        assert!(a.transcript().is_empty());
        assert_eq!(b.transcript(), "/ $ echo beta\nbeta");
    }
}
