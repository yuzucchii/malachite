//! Shell variables whose value is certain.
//!
//! Agents write `PY="/…/.venv/bin/python"` and then `"$PY" tool.py …`. Read word by word that is a program nobody
//! knows, so every such line needed an answer of its own. [`Vars`] lets the parser read the variable instead, but only
//! when no other value is possible: the name is assigned **once** in the whole text and mentioned nowhere else except
//! as `$NAME`, the assignment is sure to have run before the use (not in a branch, a subshell, the background or
//! another function), and nothing in the text changes variables behind the parser's back (`eval`, `source`, `read` into
//! a computed name, …: [`hides_assignments`]; then the text is read again without values). What stays unknown is
//! treated as before.

use crate::parse::SimpleCommand;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

/// Longest value that is carried along.
const MAX_VALUE: usize = 4096;

#[derive(Default)]
pub(crate) struct Vars {
    /// Names that are assigned once and mentioned nowhere else.
    single: HashSet<String>,
    known: HashMap<String, String>,
    /// Names in the order they became known (see [`Vars::mark`]).
    log: Vec<String>,
    /// Every name that was ever known, and whether `export` made it so.
    ever: HashMap<String, bool>,
    /// The text sets `IFS`: unquoted uses may split anywhere.
    ifs: bool,
}

impl Vars {
    pub(crate) fn new(root: Node, src: &str) -> Self {
        let mut names = HashSet::new();
        let mut quoted_bodies = Vec::new();
        scan(root, src, &mut names, &mut quoted_bodies);
        if names.is_empty() {
            return Self::default();
        }
        // The body of a here-doc with a quoted delimiter is data.
        let mut text = src.as_bytes().to_vec();
        for r in quoted_bodies {
            text[r].fill(b' ');
        }
        let text = String::from_utf8_lossy(&text).into_owned();
        // Indirect names and zsh's parameter flags and assignments.
        if ["${!", "${(", "::=", "$'\\x", "$'\\u"].iter().any(|s| text.contains(s)) {
            return Self::default();
        }
        // The same text with its quotes gone: `P"Y"=…` names PY too.
        let bare = text.replace("\\\n", "").replace(['\'', '"', '\\'], "");
        let (a, b) = (mentions(&text), mentions(&bare));
        let single = names
            .into_iter()
            .filter(|n| !is_special(n) && a.get(n.as_str()) == Some(&1) && b.get(n.as_str()) == Some(&1))
            .collect();
        Self { single, ifs: text.contains("IFS"), ..Self::default() }
    }

    /// `name=value` has run.
    pub(crate) fn assign(&mut self, name: &str, value: &str, export: bool) {
        // `~` is only a home directory when it was not quoted, which the text does not tell any more.
        if !self.single.contains(name) || value.is_empty() || value.len() > MAX_VALUE || value.contains('~') {
            return;
        }
        self.known.insert(name.to_string(), value.to_string());
        self.log.push(name.to_string());
        self.ever.insert(name.to_string(), export);
    }

    /// The value of `$name`. Unquoted, a value that the shell would split or expand is not one word: unknown.
    pub(crate) fn get(&self, name: &str, quoted: bool) -> Option<&str> {
        let v = self.known.get(name)?.as_str();
        let one_word = !self.ifs && !v.contains(|c: char| c.is_whitespace() || matches!(c, '*' | '?' | '[' | ']' | '(' | ')' | '|' | '<' | '>' | '#' | '^'));
        (quoted || one_word).then_some(v)
    }

    pub(crate) fn mark(&self) -> usize {
        self.log.len()
    }

    /// What became known since `mark` may not have run from here on.
    pub(crate) fn forget_since(&mut self, mark: usize) {
        for n in self.log.drain(mark.min(self.log.len())..) {
            self.known.remove(&n);
        }
    }

    /// Could one of `commands` have changed a variable that was read as certain?
    pub(crate) fn unsure(&self, commands: &[SimpleCommand]) -> bool {
        !self.ever.is_empty() && commands.iter().any(|c| self.hides_assignments(c))
    }

    fn hides_assignments(&self, cmd: &SimpleCommand) -> bool {
        if cmd.opaque.as_deref() == Some("dynamic command name") || cmd.via.iter().any(|v| v == "eval" || v == "trap") {
            return true;
        }
        let args = cmd.args();
        let dynamic = |i: usize| cmd.arg_is_dynamic(i + 1);
        match cmd.name() {
            "eval" | "source" | "." | "alias" | "trap" | "enable" | "zmodload" | "autoload" | "emulate" | "bind" | "fc" | "vared"
            | "zparseopts" | "zstat" | "zformat" | "zregexparse" | "sysread" | "coproc" => true,
            "printf" | "print" => args.first().is_some_and(|a| a.starts_with("-v") || dynamic(0)),
            "set" => args.iter().enumerate().take_while(|(_, a)| *a != "--").any(|(i, a)| dynamic(i) || a.starts_with("-A") || a.starts_with("+A")),
            "wait" => args.iter().any(|a| a.starts_with('-')), // `wait -p NAME`; `wait $PID` sets nothing
            "read" | "mapfile" | "readarray" | "getopts" | "unset" | "let" => {
                args.iter().enumerate().any(|(i, a)| dynamic(i) || self.ever.contains_key(target(a)))
            }
            "export" | "declare" | "typeset" | "local" | "readonly" | "integer" | "float" => {
                let mut own = HashSet::new();
                args.iter().enumerate().any(|(i, a)| {
                    let name = target(a);
                    let plain = is_name(name) && (a.len() == name.len() || a[name.len()..].starts_with('='));
                    if a.starts_with('-') {
                        return a.contains('n') && cmd.name() != "export"; // a name for another variable
                    }
                    match self.ever.get(name) {
                        // The one assignment that made it known.
                        Some(export) => !(*export && cmd.name() == "export" && own.insert(name.to_string())),
                        None => dynamic(i) && !plain,
                    }
                })
            }
            _ => false,
        }
    }
}

/// `NAME` of `NAME`, `NAME=…`, `NAME+=…` and `NAME[…`.
fn target(arg: &str) -> &str {
    arg.split(['=', '[', '+']).next().unwrap_or("")
}

pub(crate) fn is_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Variables the shell gives a meaning of its own (bash and zsh): reading them back may give something else.
fn is_special(n: &str) -> bool {
    n.starts_with("BASH") || n.starts_with("ZSH") || n.starts_with("COMP") || n.starts_with("EPOCH") || n.starts_with("PS")
        || matches!(
            n,
            "PATH" | "HOME" | "PWD" | "OLDPWD" | "CDPATH" | "IFS" | "RANDOM" | "SRANDOM" | "SECONDS" | "LINENO" | "SHLVL" | "PPID"
                | "UID" | "EUID" | "GID" | "EGID" | "USERNAME" | "OPTIND" | "OPTARG" | "REPLY" | "ARGC" | "DIRSTACK" | "GROUPS"
                | "FUNCNAME" | "HISTCMD" | "HISTSIZE" | "SAVEHIST" | "COLUMNS" | "LINES" | "MATCH" | "MBEGIN" | "MEND" | "TMPDIR"
                | "TTYIDLE" | "FPATH" | "MANPATH" | "MAILPATH" | "MODULE_PATH" | "FIGNORE" | "PROMPT" | "KEYTIMEOUT" | "NULLCMD"
                | "READNULLCMD" | "WORDCHARS" | "_"
                | "path" | "cdpath" | "fpath" | "manpath" | "mailpath" | "module_path" | "fignore" | "psvar" | "status" | "pipestatus"
                | "argv" | "options" | "commands" | "aliases" | "galiases" | "saliases" | "functions" | "builtins" | "parameters"
                | "modules" | "nameddirs" | "userdirs" | "usergroups" | "jobdirs" | "jobtexts" | "jobstates" | "history" | "historywords"
                | "dirstack" | "signals" | "match" | "mbegin" | "mend" | "words" | "widgets" | "keymaps" | "watch" | "prompt" | "histchars"
                | "funcstack" | "functrace" | "funcfiletrace" | "funcsourcetrace" | "reswords" | "patchars" | "errnos" | "sysparams"
        )
}

/// Assigned names, and the byte ranges of here-doc bodies whose delimiter is quoted.
fn scan(node: Node, src: &str, names: &mut HashSet<String>, bodies: &mut Vec<std::ops::Range<usize>>) {
    match node.kind() {
        "variable_assignment" => {
            if let Some(n) = node.child_by_field_name("name").map(|n| &src[n.byte_range()]).filter(|n| is_name(n)) {
                names.insert(n.to_string());
            }
        }
        "heredoc_redirect" => {
            let mut c = node.walk();
            let kids: Vec<Node> = node.children(&mut c).collect();
            if kids.iter().any(|k| k.kind() == "heredoc_start" && src[k.byte_range()].contains(['\'', '"', '\\'])) {
                bodies.extend(kids.iter().filter(|k| k.kind() == "heredoc_body").map(|k| k.byte_range()));
            }
        }
        _ => {}
    }
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        scan(ch, src, names, bodies);
    }
}

/// How often each identifier stands in `text` other than as `$NAME` or `${NAME}`.
fn mentions(text: &str) -> HashMap<&str, usize> {
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut out = HashMap::new();
    let mut i = 0;
    while i < b.len() {
        if !word(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && word(b[i]) {
            i += 1;
        }
        let escaped = |at: usize| b[..at].iter().rev().take_while(|c| **c == b'\\').count() % 2 == 1;
        let used = (start >= 1 && b[start - 1] == b'$' && !escaped(start - 1))
            || (start >= 2 && &b[start - 2..start] == b"${" && b.get(i) == Some(&b'}') && !escaped(start - 2));
        if !used {
            *out.entry(&text[start..i]).or_insert(0) += 1;
        }
    }
    out
}
