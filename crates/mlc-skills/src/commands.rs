//! Commands of a skill, derived on install (docs/specs/skills.md section 9.1): the frontmatter's `commands`, else every
//! script under `scripts/`, plus every reference document under `references/`.

use crate::meta::{DeclaredKind, SkillMeta, MAX_COMMAND_DESC};
use crate::text::clean_line;
use crate::walk::{walk, Kind};
use mlc_protocol::skills::{clean_rel_path, valid_command_name, MAX_COMMANDS, MAX_FILE_BYTES};
use mlc_protocol::{SkillCommand, SkillCommandKind};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

pub const SCRIPT_EXTENSIONS: &[&str] = &["sh", "bash", "zsh", "py", "js", "mjs", "rb", "pl"];

#[derive(Clone, Debug, Default)]
pub struct Derived {
    pub commands: Vec<SkillCommand>,
    /// Commands beyond `MAX_COMMANDS` that were left out.
    pub dropped: usize,
    /// Declared commands whose path does not resolve to a regular file inside the skill (not usable), with why.
    pub rejected: Vec<String>,
}

fn head(path: &Path, max: usize) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; max];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Lowercase stem with every run of non `[a-z0-9]` replaced by `-`, trimmed; `fallback` when nothing is left.
pub fn command_name_from_file(file_name: &str, fallback: &str) -> String {
    let stem = file_name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(file_name);
    let mut out = String::new();
    for c in stem.chars().flat_map(|c| c.to_lowercase()) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut name = out.trim_matches('-').to_string();
    if name.len() > 60 {
        name.truncate(60);
        name = name.trim_matches('-').to_string();
    }
    if name.is_empty() || !valid_command_name(&name) { fallback.to_string() } else { name }
}

fn unique(name: String, used: &mut HashSet<String>) -> String {
    if used.insert(name.clone()) {
        return name;
    }
    let mut n = 2;
    loop {
        let c = format!("{name}-{n}");
        if used.insert(c.clone()) {
            return c;
        }
        n += 1;
    }
}

fn strip_doc_quotes(s: &str) -> &str { s.trim().trim_end_matches("\"\"\"").trim_end_matches("'''").trim() }

/// The first comment line of a script (after the shebang / coding lines): `# …`, `// …`, `-- …`, or the first line of
/// a leading docstring. `usage:` / `args:` lines are not descriptions.
pub fn first_comment(text: &str) -> Option<String> {
    let mut lines = text.lines().take(14);
    while let Some(raw) = lines.next() {
        let l = raw.trim();
        let skip = l.is_empty()
            || l.starts_with("#!")
            || l.starts_with("# -*-")
            || l.starts_with("# vim:")
            || l.starts_with("# shellcheck")
            || l.starts_with("# frozen_string")
            || l.starts_with("set ")
            || l.starts_with("'use strict'")
            || l.starts_with("\"use strict\"");
        if skip {
            continue;
        }
        for q in ["\"\"\"", "'''", "r\"\"\""] {
            if let Some(rest) = l.strip_prefix(q) {
                let first = strip_doc_quotes(rest);
                if !first.is_empty() {
                    return Some(clean_line(first, MAX_COMMAND_DESC));
                }
                let next = strip_doc_quotes(lines.next()?);
                return (!next.is_empty()).then(|| clean_line(next, MAX_COMMAND_DESC));
            }
        }
        let body = l.strip_prefix("//").or_else(|| l.strip_prefix("--")).or_else(|| l.strip_prefix('#'));
        match body {
            Some(b) => {
                let b = b.trim().trim_start_matches(['#', '/', '-']).trim();
                let lower = b.to_ascii_lowercase();
                if b.is_empty() || lower.starts_with("usage:") || lower.starts_with("args:") || lower.starts_with("arguments:") {
                    continue;
                }
                return Some(clean_line(b, MAX_COMMAND_DESC));
            }
            None => return None, // code before any comment
        }
    }
    None
}

/// The text of a `# usage:` or `# args:` line.
pub fn usage_hint(text: &str) -> Option<String> {
    for l in text.lines().take(30) {
        let t = l.trim().trim_start_matches(['#', '/', '-']).trim();
        let lower = t.to_ascii_lowercase();
        for key in ["usage:", "args:"] {
            if lower.starts_with(key) {
                let v = clean_line(t[key.len()..].trim(), 80);
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn reference_description(text: &str) -> Option<String> {
    let mut lines = text.lines().peekable();
    if lines.peek().map(|l| l.trim_end()) == Some("---") {
        lines.next();
        for l in lines.by_ref() {
            if l.trim_end() == "---" {
                break;
            }
        }
    }
    let first = lines.map(str::trim).find(|l| !l.is_empty())?;
    let t = first.trim_start_matches('#').trim();
    (!t.is_empty()).then(|| clean_line(t, MAX_COMMAND_DESC))
}

/// Resolve `rel` inside `dir` without following a symlink: every component must be a real directory and the last a
/// regular file. Returns the path of the file.
pub fn resolve_regular_file(dir: &Path, rel: &str) -> Result<std::path::PathBuf, String> {
    let clean = clean_rel_path(rel)?;
    if clean.is_empty() {
        return Err("empty path".into());
    }
    let mut cur = dir.to_path_buf();
    let parts: Vec<&str> = clean.split('/').collect();
    for (i, p) in parts.iter().enumerate() {
        cur.push(p);
        let md = std::fs::symlink_metadata(&cur).map_err(|_| format!("`{clean}` does not exist"))?;
        let ft = md.file_type();
        if ft.is_symlink() {
            return Err(format!("`{clean}` goes through a symlink"));
        }
        if i + 1 == parts.len() {
            if !ft.is_file() {
                return Err(format!("`{clean}` is not a regular file"));
            }
        } else if !ft.is_dir() {
            return Err(format!("`{clean}` is not inside a directory"));
        }
    }
    Ok(cur)
}

/// Derive the commands of the skill tree at `dir` (a copy: nothing here executes it).
pub fn derive_commands(dir: &Path, meta: &SkillMeta) -> std::io::Result<Derived> {
    let mut out = Derived::default();
    let mut used: HashSet<String> = HashSet::new();
    let mut all: Vec<SkillCommand> = Vec::new();

    let w = walk(dir, 5000, &[".git"])?;
    for d in &meta.commands {
        let kind = match &d.kind {
            DeclaredKind::Prompt(t) => SkillCommandKind::Prompt { text: t.clone() },
            DeclaredKind::Run(p) | DeclaredKind::Reference(p) => match resolve_regular_file(dir, p) {
                Ok(_) => {
                    let clean = clean_rel_path(p).unwrap_or_default();
                    if matches!(d.kind, DeclaredKind::Run(_)) { SkillCommandKind::Script { path: clean } } else { SkillCommandKind::Reference { path: clean } }
                }
                Err(e) => {
                    out.rejected.push(format!("command `{}`: {e}", d.name));
                    continue;
                }
            },
        };
        used.insert(d.name.clone());
        let description = if d.description.is_empty() {
            match &kind {
                SkillCommandKind::Script { path } => format!("Run {path}"),
                SkillCommandKind::Reference { path } => format!("Read {path}"),
                SkillCommandKind::Prompt { .. } => format!("Instructions: {}", d.name),
            }
        } else {
            d.description.clone()
        };
        all.push(SkillCommand { name: d.name.clone(), description, args_hint: d.args_hint.clone(), kind });
    }

    if meta.commands.is_empty() {
        for e in w.entries.iter().filter(|e| e.kind == Kind::File && e.rel.starts_with("scripts/") && e.depth <= 3) {
            if e.size > MAX_FILE_BYTES {
                continue;
            }
            let text = head(&dir.join(&e.rel), 4096).unwrap_or_default();
            let ext = e.rel.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
            if !(SCRIPT_EXTENSIONS.contains(&ext.as_str()) || text.starts_with("#!")) {
                continue;
            }
            let name = unique(command_name_from_file(e.file_name(), "script"), &mut used);
            all.push(SkillCommand {
                name,
                description: first_comment(&text).unwrap_or_else(|| format!("Run {}", e.rel)),
                args_hint: usage_hint(&text),
                kind: SkillCommandKind::Script { path: e.rel.clone() },
            });
        }
    }
    for e in w.entries.iter().filter(|e| e.kind == Kind::File && e.rel.starts_with("references/") && e.depth <= 3) {
        let ext = e.rel.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
        if !(ext == "md" || ext == "txt") || e.size > MAX_FILE_BYTES {
            continue;
        }
        let text = head(&dir.join(&e.rel), 4096).unwrap_or_default();
        let stem = command_name_from_file(e.file_name(), "doc");
        let name = unique(format!("ref-{stem}"), &mut used);
        if !valid_command_name(&name) {
            continue;
        }
        all.push(SkillCommand {
            name,
            description: reference_description(&text).unwrap_or_else(|| format!("Read {}", e.rel)),
            args_hint: None,
            kind: SkillCommandKind::Reference { path: e.rel.clone() },
        });
    }
    if all.len() > MAX_COMMANDS {
        out.dropped = all.len() - MAX_COMMANDS;
        all.truncate(MAX_COMMANDS);
    }
    out.commands = all;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::parse_skill_md;

    fn put(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    fn meta(extra: &str) -> SkillMeta { parse_skill_md(&format!("---\nname: s\ndescription: d\n{extra}---\n")).unwrap().meta }

    #[test]
    fn scripts_become_commands_with_comment_and_usage() {
        let t = tempfile::tempdir().unwrap();
        put(t.path(), "scripts/Fetch_Docs.sh", "#!/bin/bash\n# Download the docs\n# usage: <url> [--deep]\ncurl -o x \"$1\"\n");
        put(t.path(), "scripts/analyze.py", "#!/usr/bin/env python3\n\"\"\"Analyze a file.\n\nmore\"\"\"\nprint(1)\n");
        put(t.path(), "scripts/notes.txt", "not runnable");
        put(t.path(), "scripts/no-comment.js", "console.log(1)\n");
        put(t.path(), "scripts/tool", "#!/bin/sh\n-- weird\n");
        put(t.path(), "scripts/sub/deep.rb", "# ruby thing\n");
        put(t.path(), "scripts/a/b/too-deep.sh", "# no\n");
        let d = derive_commands(t.path(), &meta("")).unwrap();
        let by: std::collections::HashMap<_, _> = d.commands.iter().map(|c| (c.name.as_str(), c)).collect();
        assert_eq!(by["fetch-docs"].description, "Download the docs");
        assert_eq!(by["fetch-docs"].args_hint.as_deref(), Some("<url> [--deep]"));
        assert_eq!(by["analyze"].description, "Analyze a file.");
        assert_eq!(by["no-comment"].description, "Run scripts/no-comment.js");
        assert!(by.contains_key("tool") && by.contains_key("deep"));
        assert!(!by.contains_key("notes") && !by.contains_key("too-deep"));
        assert!(matches!(&by["deep"].kind, SkillCommandKind::Script { path } if path == "scripts/sub/deep.rb"));
    }

    #[test]
    fn collisions_get_numeric_suffixes() {
        let t = tempfile::tempdir().unwrap();
        put(t.path(), "scripts/run.sh", "# a\n");
        put(t.path(), "scripts/run.py", "# b\n");
        put(t.path(), "scripts/Run.rb", "# c\n");
        let d = derive_commands(t.path(), &meta("")).unwrap();
        let mut names: Vec<_> = d.commands.iter().map(|c| c.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["run", "run-2", "run-3"]);
    }

    #[test]
    fn references_are_commands_too() {
        let t = tempfile::tempdir().unwrap();
        put(t.path(), "references/API Guide.md", "---\ntitle: x\n---\n\n# The API\ntext\n");
        put(t.path(), "references/notes.txt", "plain first line\n");
        put(t.path(), "references/img.png", "x");
        let d = derive_commands(t.path(), &meta("")).unwrap();
        let by: std::collections::HashMap<_, _> = d.commands.iter().map(|c| (c.name.as_str(), c)).collect();
        assert_eq!(by["ref-api-guide"].description, "The API");
        assert_eq!(by["ref-notes"].description, "plain first line");
        assert!(matches!(&by["ref-notes"].kind, SkillCommandKind::Reference { .. }));
        assert_eq!(d.commands.len(), 2);
    }

    #[test]
    fn declared_commands_win_and_bad_paths_are_rejected() {
        let t = tempfile::tempdir().unwrap();
        put(t.path(), "scripts/auto.sh", "# auto\n");
        put(t.path(), "scripts/real.sh", "# real\n");
        std::fs::create_dir(t.path().join("references")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", t.path().join("references/link.md")).unwrap();
        let m = meta("commands:\n  - name: go\n    run: scripts/real.sh\n  - name: ghost\n    run: scripts/missing.sh\n  - name: up\n    run: ../x.sh\n  - name: abs\n    run: /bin/sh\n  - name: sym\n    reference: references/link.md\n  - name: tip\n    prompt: hi\n");
        let d = derive_commands(t.path(), &m).unwrap();
        let names: Vec<_> = d.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["go", "tip"], "auto.sh is not derived when commands are declared");
        assert_eq!(d.rejected.len(), 4, "{:?}", d.rejected);
        assert_eq!(d.commands[0].description, "Run scripts/real.sh");
    }

    #[test]
    fn cap_at_24() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..30 {
            put(t.path(), &format!("scripts/s{i:02}.sh"), "# x\n");
        }
        let d = derive_commands(t.path(), &meta("")).unwrap();
        assert_eq!((d.commands.len(), d.dropped), (MAX_COMMANDS, 6));
    }

    #[test]
    fn names() {
        assert_eq!(command_name_from_file("My  Tool!!.v2.sh", "x"), "my-tool-v2");
        assert_eq!(command_name_from_file("___.sh", "script"), "script");
        assert_eq!(command_name_from_file("Ünï.py", "script"), "n");
    }
}
