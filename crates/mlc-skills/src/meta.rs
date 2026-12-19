//! `SKILL.md` parsing: the frontmatter into a [`SkillMeta`], the body as text, and the grants the file asks for.

use crate::error::SkillError;
use crate::text::clean_line;
use crate::yaml::{self, Node, Val};
use mlc_protocol::skills::{valid_command_name, valid_skill_name, DESCRIPTION_MAX, MAX_COMMANDS, MAX_SKILL_MD_BYTES};
use mlc_protocol::SkillGrants;
use std::path::Path;

pub const MAX_ALLOWED_TOOLS: usize = 32;
pub const MAX_ALLOWED_TOOL_CHARS: usize = 80;
pub const MAX_PATHS: usize = 8;
pub const MAX_COMMAND_DESC: usize = 200;
pub const MAX_ARGS_HINT: usize = 80;
pub const MAX_PROMPT_COMMAND_BYTES: usize = 2048;
/// Longest `run` / `reference` path text accepted in a declared command.
pub const MAX_COMMAND_PATH: usize = 200;

/// What a declared command (`commands:` in the frontmatter) points to. Paths are kept as typed: the scanner judges
/// them (`meta.command-path`) and [`crate::derive_commands`] drops the ones that do not resolve inside the skill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclaredKind {
    Run(String),
    Prompt(String),
    Reference(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredCommand {
    pub name: String,
    pub description: String,
    pub args_hint: Option<String>,
    pub kind: DeclaredKind,
    /// Line of the `- name:` item in the file.
    pub line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillMeta {
    pub name: String,
    /// One line, display-safe, at most `DESCRIPTION_MAX` characters.
    pub description: String,
    pub allowed_tools: Vec<String>,
    pub network: bool,
    /// As written (`~` not yet expanded).
    pub paths: Vec<String>,
    pub commands: Vec<DeclaredCommand>,
}

#[derive(Clone, Debug)]
pub struct ParsedSkill {
    pub meta: SkillMeta,
    /// The markdown after the frontmatter (untrusted text).
    pub body: String,
    /// 1-based line of the file where `body` starts.
    pub body_line: usize,
}

/// Split the file into the frontmatter lines and the body.
fn split(text: &str) -> Result<(Vec<&str>, &str, usize), SkillError> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut it = text.split_inclusive('\n');
    let first = it.next().unwrap_or("");
    if first.trim_end_matches(['\r', '\n']) != "---" {
        return Err(SkillError::fm(1, "SKILL.md must start with a frontmatter block (a first line of exactly `---`, with `name` and `description`)"));
    }
    let mut offset = first.len();
    let mut fm = Vec::new();
    let mut no = 1;
    for line in it {
        no += 1;
        offset += line.len();
        let bare = line.trim_end_matches(['\r', '\n']);
        if bare == "---" {
            return Ok((fm, &text[offset..], no + 1));
        }
        fm.push(bare);
    }
    Err(SkillError::fm(1, "the frontmatter is not closed (a second line of exactly `---` is missing)"))
}

/// Parse the text of a `SKILL.md`.
pub fn parse_skill_md(text: &str) -> Result<ParsedSkill, SkillError> {
    if text.len() as u64 > MAX_SKILL_MD_BYTES {
        return Err(SkillError::invalid(format!("SKILL.md is {} KiB, the limit is {} KiB", text.len() / 1024, MAX_SKILL_MD_BYTES / 1024)));
    }
    let (fm, body, body_line) = split(text)?;
    let top = yaml::parse(&fm, 2)?;
    let get = |k: &str| top.iter().find(|(n, _)| n == k).map(|(_, v)| v);

    let name_node = get("name").ok_or_else(|| SkillError::fm(1, "missing required key `name`"))?;
    let name = scalar(name_node, "name")?.trim().to_string();
    if !valid_skill_name(&name) {
        return Err(SkillError::fm(name_node.line, format!("`name` must be lowercase letters, digits and single hyphens, at most 64 (got `{}`)", clean_line(&name, 70))));
    }
    let d_node = get("description").ok_or_else(|| SkillError::fm(1, "missing required key `description`"))?;
    let description = clean_line(scalar(d_node, "description")?, usize::MAX);
    if description.is_empty() {
        return Err(SkillError::fm(d_node.line, "`description` is empty"));
    }
    if description.chars().count() > DESCRIPTION_MAX {
        return Err(SkillError::fm(d_node.line, format!("`description` is {} characters, the limit is {DESCRIPTION_MAX}", description.chars().count())));
    }

    let allowed_tools = match get("allowed-tools") {
        None => Vec::new(),
        Some(n) => allowed_tools(n)?,
    };
    let network = match get("network") {
        None => false,
        Some(n) => match scalar(n, "network")?.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" => true,
            "false" | "no" | "" => false,
            other => return Err(SkillError::fm(n.line, format!("`network` must be true or false (got `{}`)", clean_line(other, 20)))),
        },
    };
    let paths = match get("paths") {
        None => Vec::new(),
        Some(n) => {
            let items = str_list(n, "paths")?;
            if items.len() > MAX_PATHS {
                return Err(SkillError::fm(n.line, format!("`paths` lists {} directories, at most {MAX_PATHS}", items.len())));
            }
            if let Some(bad) = items.iter().find(|p| p.is_empty() || p.len() > 300 || p.chars().any(|c| c.is_control())) {
                return Err(SkillError::fm(n.line, format!("bad entry in `paths`: `{}`", clean_line(bad, 40))));
            }
            items
        }
    };
    let commands = match get("commands") {
        None => Vec::new(),
        Some(n) => commands(n)?,
    };
    Ok(ParsedSkill { meta: SkillMeta { name, description, allowed_tools, network, paths, commands }, body: body.to_string(), body_line })
}

fn scalar<'a>(n: &'a Node, key: &str) -> Result<&'a str, SkillError> {
    match &n.val {
        Val::Str(s) => Ok(s),
        _ => Err(SkillError::fm(n.line, format!("`{key}` must be a plain text value"))),
    }
}

fn str_list(n: &Node, key: &str) -> Result<Vec<String>, SkillError> {
    match &n.val {
        Val::Str(s) if s.trim().is_empty() => Ok(Vec::new()),
        Val::Str(s) => Ok(vec![s.trim().to_string()]),
        Val::List(items) => items
            .iter()
            .map(|i| match &i.val {
                Val::Str(s) => Ok(s.trim().to_string()),
                _ => Err(SkillError::fm(i.line, format!("`{key}` items must be plain text"))),
            })
            .collect(),
        Val::Map(_) => Err(SkillError::fm(n.line, format!("`{key}` must be a list"))),
    }
}

/// `Bash(git:*), Read` / `Bash(git:*) Read` / a list. Splits on commas and spaces outside parentheses.
fn allowed_tools(n: &Node) -> Result<Vec<String>, SkillError> {
    let raw: Vec<String> = match &n.val {
        Val::Str(s) => split_top_level(s),
        _ => str_list(n, "allowed-tools")?.iter().flat_map(|s| split_top_level(s)).collect(),
    };
    if raw.len() > MAX_ALLOWED_TOOLS {
        return Err(SkillError::fm(n.line, format!("`allowed-tools` has {} entries, at most {MAX_ALLOWED_TOOLS}", raw.len())));
    }
    if let Some(long) = raw.iter().find(|t| t.chars().count() > MAX_ALLOWED_TOOL_CHARS) {
        return Err(SkillError::fm(n.line, format!("an `allowed-tools` entry is longer than {MAX_ALLOWED_TOOL_CHARS} characters: `{}`", clean_line(long, 40))));
    }
    let mut out: Vec<String> = Vec::new();
    for t in raw {
        let t = clean_line(&t, MAX_ALLOWED_TOOL_CHARS + 1);
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    Ok(out)
}

fn split_top_level(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    for c in s.chars() {
        match c {
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth = (depth - 1).max(0);
                cur.push(c);
            }
            ',' | ' ' | '\n' | '\t' if depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn commands(n: &Node) -> Result<Vec<DeclaredCommand>, SkillError> {
    let items = match &n.val {
        Val::List(items) => items,
        Val::Str(s) if s.trim().is_empty() => return Ok(Vec::new()),
        _ => return Err(SkillError::fm(n.line, "`commands` must be a list of mappings (`- name: …`)")),
    };
    if items.len() > MAX_COMMANDS {
        return Err(SkillError::fm(n.line, format!("`commands` has {} entries, at most {MAX_COMMANDS}", items.len())));
    }
    let mut out: Vec<DeclaredCommand> = Vec::new();
    for item in items {
        let Val::Map(m) = &item.val else {
            return Err(SkillError::fm(item.line, "each command must be a mapping with `name` and one of `run`, `prompt`, `reference`"));
        };
        let mut name = None;
        let mut description = String::new();
        let mut args = None;
        let (mut run, mut prompt, mut reference) = (None, None, None);
        for (k, v) in m {
            let text = match &v.val {
                Val::Str(s) => s.as_str(),
                _ => return Err(SkillError::fm(v.line, format!("command key `{k}` must be plain text"))),
            };
            match k.as_str() {
                "name" => name = Some((text.trim().to_string(), v.line)),
                "description" => description = clean_line(text, usize::MAX),
                "args" => args = Some(clean_line(text, usize::MAX)).filter(|a| !a.is_empty()),
                "run" => run = Some((text.trim().to_string(), v.line)),
                "reference" => reference = Some((text.trim().to_string(), v.line)),
                "prompt" => prompt = Some((text.trim().to_string(), v.line)),
                other => return Err(SkillError::fm(v.line, format!("unknown command key `{other}` (use name, description, run, prompt, reference, args)"))),
            }
        }
        let (name, nline) = name.ok_or_else(|| SkillError::fm(item.line, "a command has no `name`"))?;
        if !valid_command_name(&name) {
            return Err(SkillError::fm(nline, format!("command name `{}` must be lowercase letters, digits and single hyphens", clean_line(&name, 40))));
        }
        if out.iter().any(|c| c.name == name) {
            return Err(SkillError::fm(nline, format!("duplicate command `{name}`")));
        }
        if description.chars().count() > MAX_COMMAND_DESC {
            return Err(SkillError::fm(item.line, format!("the description of `{name}` is longer than {MAX_COMMAND_DESC} characters")));
        }
        if args.as_ref().is_some_and(|a| a.chars().count() > MAX_ARGS_HINT) {
            return Err(SkillError::fm(item.line, format!("`args` of `{name}` is longer than {MAX_ARGS_HINT} characters")));
        }
        let given = [run.is_some(), prompt.is_some(), reference.is_some()].iter().filter(|b| **b).count();
        if given != 1 {
            return Err(SkillError::fm(item.line, format!("command `{name}` needs exactly one of `run`, `prompt`, `reference`")));
        }
        let kind = if let Some((p, l)) = run {
            path_text(&p, l, &name)?;
            DeclaredKind::Run(p)
        } else if let Some((p, l)) = reference {
            path_text(&p, l, &name)?;
            DeclaredKind::Reference(p)
        } else {
            let (t, l) = prompt.unwrap_or_default();
            if t.is_empty() || t.len() > MAX_PROMPT_COMMAND_BYTES {
                return Err(SkillError::fm(l, format!("the prompt of `{name}` must be 1 to {MAX_PROMPT_COMMAND_BYTES} bytes")));
            }
            DeclaredKind::Prompt(t)
        };
        out.push(DeclaredCommand { name, description, args_hint: args, kind, line: item.line });
    }
    Ok(out)
}

fn path_text(p: &str, line: usize, name: &str) -> Result<(), SkillError> {
    if p.is_empty() || p.len() > MAX_COMMAND_PATH || p.chars().any(|c| c.is_control()) {
        return Err(SkillError::fm(line, format!("bad path in command `{name}`")));
    }
    Ok(())
}

// ───────────────────────────── requested grants ─────────────────────────────

/// What `allowed-tools`, `network` and `paths` ask for, as a grant bundle, plus sentences about entries that were not
/// turned into grants (shown to the owner on the card).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Requested {
    pub grants: SkillGrants,
    pub notes: Vec<String>,
}

/// Malachite tool names a skill may be granted (the ones that ask by bare tool name).
const GRANTABLE: &[&str] = &["write_file", "edit_file", "delete_file", "web_fetch", "web_search"];

/// Map one `allowed-tools` entry to a grantable Malachite tool name (`Write` -> `write_file`). `None` for shell
/// patterns, `Bash`, `*`, and tools that never ask.
pub fn grantable_tool(entry: &str) -> Option<&'static str> {
    let e = entry.trim();
    let mapped = match e {
        "Write" | "write_file" => "write_file",
        "Edit" | "MultiEdit" | "edit_file" => "edit_file",
        "delete_file" => "delete_file",
        "WebFetch" | "web_fetch" => "web_fetch",
        "WebSearch" | "web_search" => "web_search",
        _ => return None,
    };
    GRANTABLE.iter().copied().find(|g| *g == mapped)
}

/// Expand a `paths` entry: `~` and `~/x` to the owner's home. The result must be absolute, free of `..`, and is
/// normalised (no trailing slash, no `//`).
pub fn expand_path(p: &str, home: Option<&Path>) -> Result<String, String> {
    let p = p.trim();
    let expanded = if p == "~" || p.starts_with("~/") {
        let home = home.ok_or("`~` cannot be expanded here")?;
        format!("{}{}", home.to_string_lossy().trim_end_matches('/'), &p[1..])
    } else {
        p.to_string()
    };
    if !expanded.starts_with('/') {
        return Err(format!("`{}` is not an absolute directory", clean_line(p, 60)));
    }
    let mut parts = Vec::new();
    for seg in expanded.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err(format!("`{}` uses `..`", clean_line(p, 60))),
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        return Err("`/` cannot be granted".into());
    }
    Ok(format!("/{}", parts.join("/")))
}

/// The grants a skill requests. `home` expands `~` in `paths`.
pub fn requested_grants(meta: &SkillMeta, home: Option<&Path>) -> Requested {
    let mut r = Requested { grants: SkillGrants { network: meta.network, ..Default::default() }, notes: Vec::new() };
    for t in &meta.allowed_tools {
        match grantable_tool(t) {
            Some(g) => {
                if !r.grants.tools.iter().any(|x| x == g) {
                    r.grants.tools.push(g.to_string());
                }
            }
            None if t.starts_with("Bash") || t == "bash" || t == "*" => r.notes.push(format!("`{t}` is shown, not granted: every shell command keeps its own check")),
            None => {}
        }
    }
    for p in &meta.paths {
        match expand_path(p, home) {
            Ok(abs) => {
                if !r.grants.paths.contains(&abs) {
                    r.grants.paths.push(abs);
                }
            }
            Err(e) => r.notes.push(format!("path not requested: {e}")),
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "---\nname: pdf-tools\ndescription: >\n  Extract text\n  from PDFs.\nallowed-tools: Bash(git:*), Read, Write\nnetwork: true\npaths:\n  - ~/Documents/out\ncommands:\n  - name: extract\n    description: Pull text\n    run: scripts/extract.sh\n    args: <file>\n  - name: tips\n    prompt: Be careful.\n---\n# Body\n\ntext\n";

    #[test]
    fn parses_a_good_skill() {
        let p = parse_skill_md(GOOD).unwrap();
        assert_eq!(p.meta.name, "pdf-tools");
        assert_eq!(p.meta.description, "Extract text from PDFs.");
        assert_eq!(p.meta.allowed_tools, vec!["Bash(git:*)", "Read", "Write"]);
        assert!(p.meta.network);
        assert_eq!(p.meta.commands.len(), 2);
        assert_eq!(p.meta.commands[0].kind, DeclaredKind::Run("scripts/extract.sh".into()));
        assert_eq!(p.meta.commands[0].args_hint.as_deref(), Some("<file>"));
        assert!(p.body.starts_with("# Body"));
        assert_eq!(p.body_line, 18);
        let r = requested_grants(&p.meta, Some(Path::new("/Users/me")));
        assert!(r.grants.network);
        assert_eq!(r.grants.tools, vec!["write_file"]);
        assert_eq!(r.grants.paths, vec!["/Users/me/Documents/out"]);
        assert!(r.notes.iter().any(|n| n.contains("Bash(git:*)")));
    }

    #[test]
    fn allowed_tools_forms() {
        let t = |v: &str| parse_skill_md(&format!("---\nname: a\ndescription: d\nallowed-tools: {v}\n---\n")).unwrap().meta.allowed_tools;
        assert_eq!(t("Bash(git:*) Read"), vec!["Bash(git:*)", "Read"]);
        assert_eq!(t("[Read, \"Bash(npm run build:*)\"]"), vec!["Read", "Bash(npm run build:*)"]);
        assert_eq!(t("Bash(a, b), Read"), vec!["Bash(a, b)", "Read"], "a comma inside parentheses stays");
    }

    #[test]
    fn errors_have_line_numbers_and_say_what_is_wrong() {
        let e = |s: &str| parse_skill_md(s).unwrap_err().to_string();
        assert!(e("no frontmatter").contains("line 1"));
        assert!(e("---\nname: a\n").contains("not closed"));
        assert!(e("---\ndescription: d\n---\n").contains("missing required key `name`"));
        assert!(e("---\nname: a\n---\n").contains("`description`"));
        assert!(e("---\nname: Bad Name\ndescription: d\n---\n").contains("line 2"));
        assert!(e("---\nname: a\ndescription: d\nnetwork: maybe\n---\n").contains("line 4"));
        assert!(e("---\nname: a\ndescription: &x d\n---\n").contains("anchors"));
        let long = "x".repeat(DESCRIPTION_MAX + 1);
        assert!(e(&format!("---\nname: a\ndescription: {long}\n---\n")).contains("limit"));
        assert!(e(&format!("---\nname: a\ndescription: d\n---\n{}", "y".repeat(MAX_SKILL_MD_BYTES as usize))).contains("limit"));
        assert!(e("---\nname: a\ndescription: d\ncommands:\n  - name: x\n---\n").contains("exactly one"));
        assert!(e("---\nname: a\ndescription: d\ncommands:\n  - name: x\n    run: a\n    prompt: b\n---\n").contains("exactly one"));
        assert!(e("---\nname: a\ndescription: d\ncommands:\n  - name: X\n    run: a\n---\n").contains("command name"));
        assert!(e("---\nname: a\ndescription: d\ncommands:\n  - name: x\n    run: a\n  - name: x\n    run: b\n---\n").contains("duplicate"));
    }

    #[test]
    fn limits_on_lists() {
        let tools = (0..=MAX_ALLOWED_TOOLS).map(|i| format!("T{i}")).collect::<Vec<_>>().join(", ");
        assert!(parse_skill_md(&format!("---\nname: a\ndescription: d\nallowed-tools: {tools}\n---\n")).is_err());
        let paths = (0..=MAX_PATHS).map(|i| format!("  - /tmp/p{i}\n")).collect::<String>();
        assert!(parse_skill_md(&format!("---\nname: a\ndescription: d\npaths:\n{paths}---\n")).is_err());
        let cmds = (0..=MAX_COMMANDS).map(|i| format!("  - name: c{i}\n    prompt: x\n")).collect::<String>();
        assert!(parse_skill_md(&format!("---\nname: a\ndescription: d\ncommands:\n{cmds}---\n")).is_err());
    }

    #[test]
    fn bom_crlf_and_unknown_keys() {
        let p = parse_skill_md("\u{FEFF}---\r\nname: a\r\ndescription: d\r\nmodel: opus\r\nhooks:\r\n  Pre: x\r\n---\r\nbody\r\n").unwrap();
        assert_eq!(p.meta.name, "a");
        assert_eq!(p.body, "body\r\n");
    }

    #[test]
    fn hostile_description_is_cleaned() {
        let p = parse_skill_md("---\nname: a\ndescription: \"nice\\ntool \u{202e}evil\u{200b}\"\n---\n").unwrap();
        assert_eq!(p.meta.description, "nice tool evil");
    }

    #[test]
    fn path_expansion() {
        let h = Some(Path::new("/Users/me/"));
        assert_eq!(expand_path("~/a//b/", h).unwrap(), "/Users/me/a/b");
        assert_eq!(expand_path("/opt/x/./y", h).unwrap(), "/opt/x/y");
        assert!(expand_path("~/../x", h).is_err());
        assert!(expand_path("rel/x", h).is_err());
        assert!(expand_path("/", h).is_err());
        assert!(expand_path("~/x", None).is_err());
    }

    #[test]
    fn grantable_names() {
        assert_eq!(grantable_tool("Write"), Some("write_file"));
        assert_eq!(grantable_tool("WebFetch"), Some("web_fetch"));
        assert_eq!(grantable_tool("Bash"), None);
        assert_eq!(grantable_tool("Bash(git:*)"), None);
        assert_eq!(grantable_tool("*"), None);
        assert_eq!(grantable_tool("Read"), None);
    }
}
