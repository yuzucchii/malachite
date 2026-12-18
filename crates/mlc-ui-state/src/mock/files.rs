//! Read-only project files in [`super::MockSource`] (`ListFiles`, `ReadFile`,
//! `Outline`) and the code search over them (`Grep`), with mlcd's rules:
//!
//! * An unknown project or branch is `NotFound`; a path that would leave the
//!   project is `BadRequest` ([`normalize_rel_path`]); credential locations
//!   (`.ssh`, `.aws`, `.gnupg`, `Library/Keychains`) are left out of listings
//!   and refused (`PermissionDenied`). `branch` `None`, blank or `"main"` is
//!   `main` and answers report it as `None`.
//! * Contents follow [`contents_from_bytes`] (binary → `text: None`, the
//!   `max_bytes` cap, `Some(0)` = the default cap).
//! * Every project serves the snapshot in `files/fixture.rs` (chosen by its
//!   root folder) as `main`. The explicit diffs of its commits are replayed
//!   on top, oldest first: `main`'s, plus the requested branch's own (so an
//!   agent's branch shows its changes). Fabricated sample diffs
//!   ([`seed::sample_diff`]) and hunks that don't apply are skipped.
//! * `Outline` and `Grep` read `main` minus hidden paths (a `.`-segment), like
//!   the code index: `Grep` is a case-sensitive regex (an invalid one is
//!   searched as text), one hit per line, in path order; `Outline` lists the
//!   definitions of Rust and TypeScript / JavaScript files.

use super::{Db, not_found, rpc_err, seed};
use mlc_protocol::files::{FileEntry, contents_from_bytes, looks_binary, normalize_rel_path};
use mlc_protocol::*;
use std::collections::BTreeMap;

mod fixture;

const MAIN: &str = "main";
/// Hits when `Grep`'s `limit` is 0 (as mlc-index).
const DEFAULT_GREP_LIMIT: usize = 100;
/// Longest line a grep hit carries, in characters (as mlc-index).
const MAX_LINE_CHARS: usize = 300;

/// A project's files: path → bytes, sorted by path.
type Tree = BTreeMap<String, Vec<u8>>;

pub(super) fn handle(db: &Db, request: Request) -> Result<Response, String> {
    match request {
        Request::ListFiles { category, branch } => {
            let tree = tree(db, category, branch_of(branch).as_deref())?;
            Ok(Response::Files(
                tree.into_iter().filter(|(path, _)| !is_secret(path)).map(|(path, bytes)| FileEntry { size: Some(bytes.len() as u64), path }).collect(),
            ))
        }
        Request::ReadFile { category, path, branch, max_bytes } => {
            let rel = rel_path(&path)?;
            project(db, category)?;
            if is_secret(&rel) {
                return Err(secret_refused(&rel));
            }
            let branch = branch_of(branch);
            let tree = tree(db, category, branch.as_deref())?;
            let Some(bytes) = tree.get(&rel) else {
                let on = branch.as_deref().map_or_else(|| MAIN.to_string(), |b| format!("branch {b}"));
                return Err(rpc_err(ErrorCode::NotFound, format!("`{rel}` is not a file on {on}")));
            };
            Ok(Response::FileContents(contents_from_bytes(rel, branch, bytes, max_bytes.filter(|&n| n > 0))))
        }
        Request::Outline { category, path } => {
            let rel = rel_path(&path)?;
            project(db, category)?;
            if is_secret(&rel) {
                return Err(secret_refused(&rel));
            }
            let tree = tree(db, category, None)?;
            let text = tree.get(&rel).filter(|_| indexed(&rel)).ok_or_else(|| not_found(format!("file `{rel}` in the index")))?;
            Ok(Response::Symbols(std::str::from_utf8(text).map(|t| outline(&rel, t)).unwrap_or_default()))
        }
        Request::Grep { category, pattern, limit } => Ok(Response::GrepHits(grep(db, category, &pattern, limit as usize)?)),
        other => Err(rpc_err(ErrorCode::Internal, format!("not a files request: {other:?}"))),
    }
}

/// The branch to read: `None` for `main` (also blank and `"main"`).
fn branch_of(branch: Option<String>) -> Option<String> {
    branch.map(|b| b.trim().to_string()).filter(|b| !b.is_empty() && b != MAIN)
}

fn rel_path(path: &str) -> Result<String, String> {
    normalize_rel_path(path).ok_or_else(|| rpc_err(ErrorCode::BadRequest, format!("not a project-relative path: {path:?}")))
}

fn project(db: &Db, category: CategoryId) -> Result<&Category, String> {
    db.categories.iter().find(|c| c.id == category).ok_or_else(|| not_found("category"))
}

/// Credential directories anywhere in the path (the agents' file-tool rule).
fn is_secret(rel: &str) -> bool {
    rel.split('/').any(|s| matches!(s, ".ssh" | ".aws" | ".gnupg")) || rel.contains("Library/Keychains")
}

fn secret_refused(rel: &str) -> String {
    rpc_err(ErrorCode::PermissionDenied, format!("reading {rel} is not allowed (credential location)"))
}

/// In the code index: not hidden (no segment starts with `.`).
fn indexed(rel: &str) -> bool { !rel.split('/').any(|s| s.starts_with('.')) }

/// The files of `category` on `branch` (`None` = `main`).
fn tree(db: &Db, category: CategoryId, branch: Option<&str>) -> Result<Tree, String> {
    let project = project(db, category)?;
    if let Some(b) = branch
        && !db.branches.get(&category).is_some_and(|l| l.iter().any(|x| x.name == b))
    {
        return Err(not_found(format!("branch {b}")));
    }
    let mut files: Tree = fixture::snapshot(project).into_iter().map(|f| (f.path, f.bytes)).collect();
    let sample = seed::sample_diff();
    // The log is newest first.
    let commits = db.log.get(&category).map(Vec::as_slice).unwrap_or_default();
    for c in commits.iter().rev().filter(|c| c.branch == MAIN || Some(c.branch.as_str()) == branch) {
        for change in db.diffs.get(&c.id).filter(|d| **d != sample).into_iter().flatten() {
            apply(&mut files, change);
        }
    }
    Ok(files)
}

// ───────────────────────────── replaying diffs ─────────────────────────────

struct Hunk<'a> {
    /// 1-based first line on the old side.
    old_start: usize,
    /// `(' ' | '-' | '+', line)`.
    lines: Vec<(char, &'a str)>,
}

impl Hunk<'_> {
    fn old_side(&self) -> impl Iterator<Item = &str> { self.lines.iter().filter(|(c, _)| *c != '+').map(|(_, l)| *l) }
    fn new_side(&self) -> impl Iterator<Item = &str> { self.lines.iter().filter(|(c, _)| *c != '-').map(|(_, l)| *l) }
}

fn hunks(diff: &str) -> Vec<Hunk<'_>> {
    let mut out: Vec<Hunk<'_>> = Vec::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("@@ -") {
            let old_start = rest.split([',', ' ']).next().and_then(|n| n.parse().ok()).unwrap_or(1);
            out.push(Hunk { old_start, lines: Vec::new() });
        } else if let Some(h) = out.last_mut() {
            // Lines before the first hunk are the `---` / `+++` headers.
            match line.chars().next() {
                Some(c @ (' ' | '-' | '+')) => h.lines.push((c, &line[1..])),
                None => h.lines.push((' ', "")),
                _ => {} // "\ No newline at end of file"
            }
        }
    }
    out
}

/// `old` with `hunks` applied, or `None` when one of them doesn't match.
fn patch(old: &str, hunks: &[Hunk<'_>]) -> Option<String> {
    let lines: Vec<&str> = old.lines().collect();
    let mut out: Vec<&str> = Vec::new();
    let mut cursor = 0;
    for h in hunks {
        let expected: Vec<&str> = h.old_side().collect();
        // `-a,0` (a pure insertion) adds after line `a`.
        let start = if expected.is_empty() { h.old_start } else { h.old_start.saturating_sub(1) };
        let end = start + expected.len();
        if start < cursor || end > lines.len() || lines[start..end] != expected[..] {
            return None;
        }
        out.extend_from_slice(&lines[cursor..start]);
        out.extend(h.new_side());
        cursor = end;
    }
    out.extend_from_slice(&lines[cursor..]);
    let mut text = out.join("\n");
    if !text.is_empty() && (old.ends_with('\n') || old.is_empty()) {
        text.push('\n');
    }
    Some(text)
}

fn apply(files: &mut Tree, change: &FileChange) {
    let Some(path) = normalize_rel_path(&change.path) else { return };
    let added = match change.kind {
        FileChangeKind::Removed => {
            files.remove(&path);
            return;
        }
        FileChangeKind::Added => true,
        FileChangeKind::Modified => false,
        FileChangeKind::Conflicted => return,
    };
    let Some(diff) = change.diff.as_deref() else { return };
    let hunks = hunks(diff);
    if hunks.is_empty() {
        return;
    }
    let new_side = || {
        let mut text = hunks.iter().flat_map(Hunk::new_side).collect::<Vec<_>>().join("\n");
        text.push('\n');
        text
    };
    let text = match files.get(&path).map(|b| std::str::from_utf8(b)) {
        Some(Ok(old)) if !added => patch(old, &hunks),
        Some(Err(_)) if !added => None,
        // Added (or re-added), or a change to a file the snapshot lacks: its new side.
        _ => (added || (hunks.len() == 1 && hunks[0].old_start <= 1)).then(new_side),
    };
    if let Some(text) = text {
        files.insert(path, text.into_bytes());
    }
}

// ───────────────────────────── code index ─────────────────────────────

/// `Grep` over `main`'s indexed text files.
pub(super) fn grep(db: &Db, category: CategoryId, pattern: &str, limit: usize) -> Result<Vec<GrepHit>, String> {
    let tree = tree(db, category, None)?;
    let limit = if limit == 0 { DEFAULT_GREP_LIMIT } else { limit };
    if pattern.is_empty() {
        return Ok(Vec::new());
    }
    let build = |p: &str| regex::RegexBuilder::new(p).multi_line(true).build();
    let re = match build(pattern) {
        Ok(re) => re,
        Err(_) => build(&regex::escape(pattern)).map_err(|e| rpc_err(ErrorCode::BadRequest, e.to_string()))?,
    };
    let mut hits = Vec::new();
    for (path, bytes) in &tree {
        if !indexed(path) || looks_binary(bytes) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(bytes) else { continue };
        for (i, line) in text.lines().enumerate() {
            if !re.is_match(line) {
                continue;
            }
            let mut text: String = line.chars().take(MAX_LINE_CHARS).collect();
            if line.chars().nth(MAX_LINE_CHARS).is_some() {
                text.push('…');
            }
            hits.push(GrepHit { path: path.clone(), line: i as u32 + 1, text });
            if hits.len() >= limit {
                return Ok(hits);
            }
        }
    }
    Ok(hits)
}

/// Definitions in one file, in source order (a line-based stand-in for the
/// index's tree-sitter queries). Other languages have none.
fn outline(path: &str, text: &str) -> Vec<SymbolHit> {
    let ext = path.rsplit('/').next().and_then(|f| f.rsplit_once('.')).map_or("", |(_, e)| e);
    let defs = match ext {
        "rs" => rust_defs(text),
        "ts" | "mts" | "cts" | "tsx" | "js" | "mjs" | "cjs" | "jsx" => script_defs(text),
        _ => Vec::new(),
    };
    defs.into_iter()
        .map(|d| SymbolHit { name: d.name, kind: d.kind, path: path.to_string(), line: d.line, signature: d.signature, scope: d.scope, score: 0 })
        .collect()
}

struct Def {
    name: String,
    kind: SymbolKind,
    line: u32,
    signature: String,
    scope: Option<String>,
}

fn ident(s: &str) -> &str {
    let end = s.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).unwrap_or(s.len());
    &s[..end]
}

/// Strip every leading prefix in `prefixes`, in any order.
fn strip_all<'a>(mut s: &'a str, prefixes: &[&str]) -> &'a str {
    while let Some(rest) = prefixes.iter().find_map(|p| s.strip_prefix(p)) {
        s = rest;
    }
    s
}

/// Rust qualifiers in front of an item's keyword.
const RUST_QUALIFIERS: &[&str] = &["pub(crate) ", "pub(super) ", "pub(self) ", "pub ", "default ", "unsafe ", "async ", "extern \"C\" "];
const RUST_KEYWORDS: &[&str] = &["fn ", "struct ", "enum ", "trait ", "mod ", "type ", "const ", "static mut ", "static ", "macro_rules! "];

fn rust_defs(text: &str) -> Vec<Def> {
    let mut out = Vec::new();
    // The `impl …` / `trait …` block whose functions are methods.
    let mut scope: Option<String> = None;
    for (i, line) in text.lines().enumerate() {
        let t = line.trim_start();
        if t.is_empty() || t.starts_with("//") || t.starts_with('#') {
            continue;
        }
        let nested = line.len() != t.len();
        if !nested {
            scope = None; // a new top-level item (or the closing brace)
        }
        let item = strip_all(t, RUST_QUALIFIERS);
        if let Some(rest) = item.strip_prefix("impl")
            && rest.starts_with([' ', '<'])
        {
            scope = Some(item.trim_end_matches('{').trim().to_string());
            continue;
        }
        let found = match item.strip_prefix("const fn ") {
            Some(rest) => Some(("fn", rest)),
            None => RUST_KEYWORDS.iter().find_map(|k| item.strip_prefix(k).map(|rest| (k.trim_end(), rest))),
        };
        let Some((keyword, rest)) = found else { continue };
        let name = ident(rest);
        if name.is_empty() {
            continue;
        }
        let in_scope = nested && scope.is_some();
        let kind = match keyword {
            "fn" if in_scope => SymbolKind::Method,
            "fn" => SymbolKind::Function,
            "struct" => SymbolKind::Struct,
            "enum" => SymbolKind::Enum,
            "trait" => SymbolKind::Trait,
            "mod" => SymbolKind::Module,
            "type" => SymbolKind::Type,
            "const" => SymbolKind::Constant,
            "static" | "static mut" => SymbolKind::Variable,
            _ => SymbolKind::Macro,
        };
        out.push(Def { name: name.to_string(), kind, line: i as u32 + 1, signature: t.trim().to_string(), scope: scope.clone().filter(|_| in_scope) });
        if keyword == "trait" {
            scope = Some(format!("trait {name}"));
        }
    }
    out
}

fn script_defs(text: &str) -> Vec<Def> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let t = line.trim_start();
        let top = line.len() == t.len();
        let item = strip_all(t, &["export ", "default ", "declare ", "abstract ", "async "]);
        let found = [
            ("function* ", SymbolKind::Function),
            ("function ", SymbolKind::Function),
            ("class ", SymbolKind::Class),
            ("interface ", SymbolKind::Interface),
            ("enum ", SymbolKind::Enum),
            ("type ", SymbolKind::Type),
        ]
        .iter()
        .find_map(|(k, kind)| item.strip_prefix(k).map(|r| (r, *kind)))
        .or_else(|| {
            // Top-level bindings; an arrow function or function expression is a function.
            let (rest, kind) = ["const ", "let ", "var "].iter().find_map(|k| item.strip_prefix(k).map(|r| (r, *k)))?;
            if !top {
                return None;
            }
            let value = rest.split_once('=').map_or("", |(_, v)| v);
            let kind = if value.contains("=>") || value.trim_start().starts_with("function") || value.trim_start().starts_with("async") {
                SymbolKind::Function
            } else if kind == "const " {
                SymbolKind::Constant
            } else {
                SymbolKind::Variable
            };
            Some((rest, kind))
        });
        let Some((rest, kind)) = found else { continue };
        let name = ident(rest);
        if name.is_empty() || (kind == SymbolKind::Type && !rest[name.len()..].trim_start().starts_with(['=', '<'])) {
            continue;
        }
        out.push(Def { name: name.to_string(), kind, line: i as u32 + 1, signature: t.trim().to_string(), scope: None });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::MockSource;
    use super::*;

    fn project(src: &MockSource, name: &str) -> CategoryId {
        src.inner.db.lock().categories.iter().find(|c| c.name == name).expect("seeded project").id
    }

    fn list(src: &MockSource, category: CategoryId, branch: Option<&str>) -> Vec<FileEntry> {
        match src.handle(Request::ListFiles { category, branch: branch.map(str::to_string) }).unwrap() {
            Response::Files(f) => f,
            other => panic!("{other:?}"),
        }
    }

    fn read(src: &MockSource, category: CategoryId, path: &str, branch: Option<&str>, max_bytes: Option<u64>) -> Result<mlc_protocol::files::FileContents, String> {
        src.handle(Request::ReadFile { category, path: path.into(), branch: branch.map(str::to_string), max_bytes }).map(|r| match r {
            Response::FileContents(c) => c,
            other => panic!("{other:?}"),
        })
    }

    fn symbols(src: &MockSource, category: CategoryId, path: &str) -> Result<Vec<SymbolHit>, String> {
        src.handle(Request::Outline { category, path: path.into() }).map(|r| match r {
            Response::Symbols(s) => s,
            other => panic!("{other:?}"),
        })
    }

    fn grep(src: &MockSource, category: CategoryId, pattern: &str, limit: u32) -> Vec<GrepHit> {
        match src.handle(Request::Grep { category, pattern: pattern.into(), limit }).unwrap() {
            Response::GrepHits(h) => h,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn every_project_lists_its_snapshot() {
        let src = MockSource::new();
        let mal = project(&src, "malachite");
        let files = list(&src, mal, None);
        assert!(files.windows(2).all(|w| w[0].path < w[1].path), "sorted by path");
        assert!(files.iter().all(|f| f.size.is_some_and(|s| s > 0)));
        for path in ["README.md", "Cargo.toml", "crates/mlc-cli/src/main.rs", ".gitignore", "crates/mlc-policy/src/parse.rs"] {
            assert!(files.iter().any(|f| f.path == path), "{path}");
        }
        let web = list(&src, project(&src, "website"), None);
        assert!(web.iter().any(|f| f.path == "package.json") && !web.iter().any(|f| f.path == "Cargo.toml"));
        // `main` by any name; projects created later get a snapshot too.
        assert_eq!(list(&src, mal, Some("main")), files);
        assert_eq!(list(&src, mal, Some("  ")), files);
        let Response::Category(cat) = src.handle(Request::CreateCategory { name: "tools".into(), root: "/tmp/tools-cli".into() }).unwrap() else { panic!() };
        assert!(list(&src, cat.id, None).iter().any(|f| f.path == "crates/mlc-cli/src/main.rs"));
        // Validation.
        let missing = src.handle(Request::ListFiles { category: mal, branch: Some("nope".into()) }).unwrap_err();
        assert!(missing.starts_with("NotFound:"), "{missing}");
        let unknown = src.handle(Request::ListFiles { category: CategoryId::new(), branch: None }).unwrap_err();
        assert!(unknown.starts_with("NotFound:"), "{unknown}");
    }

    #[test]
    fn files_are_read_with_the_protocol_rules() {
        let src = MockSource::new();
        let web = project(&src, "website");
        let c = read(&src, web, "./src//app\\page.tsx", None, None).unwrap();
        assert_eq!((c.path.as_str(), c.branch.as_deref(), c.truncated), ("src/app/page.tsx", None, false));
        let text = c.text.unwrap();
        assert!(text.contains("title=\"website\""), "{text}");
        assert_eq!(c.size, text.len() as u64);
        // The cap: a short read is truncated, `Some(0)` means the default cap.
        let short = read(&src, web, "README.md", None, Some(9)).unwrap();
        assert_eq!((short.text.as_deref(), short.truncated), (Some("# website"), true));
        assert!(!read(&src, web, "README.md", None, Some(0)).unwrap().truncated);
        // Binary files have no text.
        let icon = read(&src, web, "public/icon.png", None, None).unwrap();
        assert_eq!((icon.text, icon.size > 0), (None, true));
        // Errors.
        let err = |path: &str| read(&src, web, path, None, None).unwrap_err();
        assert!(err("../etc/passwd").starts_with("BadRequest:"));
        assert!(err("/abs").starts_with("BadRequest:"));
        assert!(err("").starts_with("BadRequest:"));
        let e = err("src/main.rs");
        assert!(e.starts_with("NotFound:") && e.contains("`src/main.rs` is not a file on main"), "{e}");
        assert!(err(".ssh/id_rsa").starts_with("PermissionDenied:"));
        assert!(read(&src, CategoryId::new(), "README.md", None, None).unwrap_err().starts_with("NotFound:"));
        assert!(read(&src, web, "README.md", Some("nope"), None).unwrap_err().starts_with("NotFound:"));
    }

    #[test]
    fn branches_replay_their_own_changes() {
        let src = MockSource::new();
        let (cat, branch, agent) = {
            let mut db = src.inner.db.lock();
            let agent = db.agents.iter().find(|a| a.spec.name == "Atlas").unwrap().clone();
            let change = |kind, path: &str, diff: &str| FileChange { path: path.into(), kind, diff: Some(diff.into()) };
            let main_change = vec![change(FileChangeKind::Added, "config/flags.toml", "--- /dev/null\n+++ b/config/flags.toml\n@@ -0,0 +1,2 @@\n+[preview]\n+fast = false\n")];
            let branch_changes = vec![
                change(FileChangeKind::Modified, "config/flags.toml", "--- a/config/flags.toml\n+++ b/config/flags.toml\n@@ -1,2 +1,2 @@\n [preview]\n-fast = false\n+fast = true\n"),
                change(FileChangeKind::Modified, "src/new.rs", "--- a/src/new.rs\n+++ b/src/new.rs\n@@ -1,2 +1,3 @@\n fn new() {\n+    // by Atlas\n }\n"),
                change(FileChangeKind::Modified, "README.md", "@@ -40,1 +40,1 @@\n-nothing here\n+never applied\n"),
                change(FileChangeKind::Removed, "rustfmt.toml", ""),
            ];
            let inner = src.inner.clone();
            inner.commit(&mut db, agent.category, "main", Author::Human, "flags", 1, Some(main_change));
            inner.commit(&mut db, agent.category, &agent.branch, Author::Agent(agent.id), "fast", 4, Some(branch_changes));
            (agent.category, agent.branch.clone(), agent)
        };
        let text = |branch: Option<&str>, path: &str| read(&src, cat, path, branch, None).ok().and_then(|c| c.text);
        assert_eq!(text(None, "config/flags.toml").as_deref(), Some("[preview]\nfast = false\n"));
        assert_eq!(text(Some(&branch), "config/flags.toml").as_deref(), Some("[preview]\nfast = true\n"));
        assert_eq!(text(Some(&branch), "src/new.rs").as_deref(), Some("fn new() {\n    // by Atlas\n}\n"));
        assert_eq!(text(None, "src/new.rs"), None);
        assert_eq!(text(Some(&branch), "README.md"), text(None, "README.md"), "a hunk that doesn't match is skipped");
        assert_eq!(text(Some(&branch), "rustfmt.toml"), None);
        assert!(text(None, "rustfmt.toml").is_some());
        let c = read(&src, cat, "src/new.rs", Some(&branch), None).unwrap();
        assert_eq!(c.branch.as_deref(), Some(branch.as_str()));
        // The fabricated sample diffs of the seed's commits change nothing.
        assert_eq!(text(None, "crates/mlc-cli/tests/cli.rs").as_deref().map(|t| t.contains("report.contains")), Some(true));
        assert_eq!(agent.category, cat);
    }

    #[test]
    fn outline_lists_definitions() {
        let src = MockSource::new();
        let mal = project(&src, "malachite");
        let hits = symbols(&src, mal, "crates/mlc-client/src/lib.rs").unwrap();
        let names: Vec<(&str, SymbolKind, u32, Option<&str>)> = hits.iter().map(|h| (h.name.as_str(), h.kind, h.line, h.scope.as_deref())).collect();
        assert_eq!(names, vec![("Client", SymbolKind::Struct, 1, None), ("status", SymbolKind::Method, 4, Some("impl Client"))]);
        assert_eq!(hits[1].signature, "pub async fn status(&self) -> Result<Status> {");
        assert!(hits.iter().all(|h| h.path == "crates/mlc-client/src/lib.rs"));
        let theme = symbols(&src, mal, "crates/mlc-ui-theme/src/lib.rs").unwrap();
        assert!(theme.iter().all(|h| h.kind == SymbolKind::Constant) && theme.len() == 2);
        let web = project(&src, "website");
        let page = symbols(&src, web, "src/app/page.tsx").unwrap();
        assert_eq!(page.iter().map(|h| (h.name.as_str(), h.kind)).collect::<Vec<_>>(), vec![("Home", SymbolKind::Function)]);
        assert_eq!(symbols(&src, web, "src/lib/projects.ts").unwrap()[0].name, "listProjects");
        assert!(symbols(&src, web, "README.md").unwrap().is_empty(), "no outline for prose");
        assert!(symbols(&src, web, "missing.ts").unwrap_err().starts_with("NotFound:"));
        assert!(symbols(&src, web, ".next/build-manifest.json").unwrap_err().starts_with("NotFound:"), "hidden files are not indexed");
        assert!(symbols(&src, web, "../x.ts").unwrap_err().starts_with("BadRequest:"));
    }

    #[test]
    fn grep_searches_the_indexed_files() {
        let src = MockSource::new();
        let mal = project(&src, "malachite");
        let hits = grep(&src, mal, "fn status", 0);
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].path.as_str(), hits[0].line), ("crates/mlc-cli/tests/cli.rs", 2));
        assert_eq!(hits[1].text, "    pub async fn status(&self) -> Result<Status> {");
        // Regex, case-sensitive; an invalid regex is searched as text.
        assert!(!grep(&src, mal, r"print_(status|table)\(", 10).is_empty());
        assert!(grep(&src, mal, "PRINT_TABLE", 10).is_empty());
        assert_eq!(grep(&src, mal, "print_table(", 10).len(), 2);
        assert_eq!(grep(&src, mal, "fn ", 3).len(), 3, "limit");
        // Hidden and binary files are not searched.
        assert!(grep(&src, mal, "target", 10).iter().all(|h| !h.path.starts_with('.')));
        assert!(grep(&src, mal, "PNG", 10).is_empty());
        assert!(grep(&src, mal, "", 10).is_empty());
        let web = project(&src, "website");
        assert!(grep(&src, web, "fn status", 10).is_empty(), "each project searches its own files");
        assert!(src.handle(Request::Grep { category: CategoryId::new(), pattern: "x".into(), limit: 1 }).unwrap_err().starts_with("NotFound:"));
    }

    #[test]
    fn diffs_apply_hunk_by_hunk() {
        let old = "a\nb\nc\nd\n";
        let h = hunks("@@ -2,1 +2,2 @@\n-b\n+B\n+B2\n@@ -4,1 +5,1 @@\n d\n");
        assert_eq!(patch(old, &h).as_deref(), Some("a\nB\nB2\nc\nd\n"));
        assert_eq!(patch(old, &hunks("@@ -2,0 +3,1 @@\n+x\n")).as_deref(), Some("a\nb\nx\nc\nd\n"));
        assert_eq!(patch(old, &hunks("@@ -3,1 +3,1 @@\n-z\n+y\n")), None);
    }
}
