//! Shell variables whose value is certain.
//!
//! Agents write `PY="/…/.venv/bin/python"` and then `"$PY" tool.py …`. Read word by word that is a program nobody
//! knows, so every such line needed an answer of its own. [`Vars`] lets the parser read the variable instead, but only
//! when no other value is possible: the name is assigned **once** in the whole text and mentioned nowhere else except
//! as `$NAME`, the assignment is sure to have run before the use (not in a branch, a subshell, the background or
//! another function), and nothing in the text changes variables behind the parser's back (`eval`, `source`, `read` into
//! a computed name, …: [`hides_assignments`]; then the text is read again without values). What stays unknown is
//! treated as before. An assignment that may not have run leaves its value or nothing, so `"$X"` as a program is that
//! program or none. Of a value like `"$M/bin/python"` with an unknown `$M` the file name is certain, and is kept.
//!
//! The variables that mlcd sets for the command ([`crate::CommandCtx::env`]) are certain too, as long as the text only
//! uses them (`$CARGO_TARGET_DIR/debug/x`).

use crate::heredoc::Heredoc;
use crate::parse::{SimpleCommand, Word};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

/// Variables that the sandbox sets for every command, to its headless browser ([`crate::browsers::env`]). The prompts
/// tell agents to use them.
const OURS: &[&str] = &["CHROME_PATH", "PUPPETEER_EXECUTABLE_PATH"];

/// Longest value that is carried along.
const MAX_VALUE: usize = 4096;

#[derive(Default)]
pub(crate) struct Vars {
    /// Names that are assigned once and mentioned nowhere else.
    single: HashSet<String>,
    known: HashMap<String, Word>,
    /// Assigned, but perhaps not run (`cd d && X=v; …`): this file name, or nothing at all.
    perhaps: HashMap<String, String>,
    /// Names in the order they became known (see [`Vars::mark`]).
    log: Vec<String>,
    /// Every name that was ever known, and whether `export` made it so.
    ever: HashMap<String, bool>,
    /// The text sets `IFS`: unquoted uses may split anywhere.
    ifs: bool,
    /// Paths of mlcd with a blank in them (`…/Application Support/…`), see [`Vars::get`].
    spaced: Vec<String>,
}

impl Vars {
    /// `given`: what is set when `src` starts, if that is all of the command and not a part of it.
    pub(crate) fn new(root: Node, src: &str, docs: &[Heredoc], given: Option<&[(String, String)]>) -> Self {
        let mut names = HashSet::new();
        scan(root, src, &mut names);
        let launcher = |n: &&str| Word::program(&format!("${n}"), crate::browsers::LAUNCHER, false);
        let mut ours: HashMap<&str, Word> = OURS.iter().filter(|n| given.is_some() && src.contains(**n)).map(|n| (*n, launcher(n))).collect();
        // `PATH` keeps its name: whether a new one only adds to it is read off the text.
        for (n, v) in given.unwrap_or_default().iter().filter(|(n, _)| n != "PATH" && src.contains(n.as_str())) {
            match plain(v) {
                true => ours.insert(n, Word::literal(v)),
                false => ours.remove(n.as_str()),
            };
        }
        if names.is_empty() && ours.is_empty() {
            return Self::default();
        }
        // The body of a here-doc with a quoted delimiter is data.
        let mut text = src.as_bytes().to_vec();
        for d in docs.iter().filter(|d| d.quoted) {
            text[d.body.clone()].fill(b' ');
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
        let mut vars = Self { single, ifs: text.contains("IFS"), ..Self::default() };
        for (n, v) in ours.into_iter().filter(|(n, _)| !a.contains_key(n) && !b.contains_key(n)) {
            if v.is_static() && v.text.starts_with('/') && v.text.contains(' ') {
                vars.spaced.push(v.text.clone());
            }
            vars.known.insert(n.to_string(), v);
            vars.ever.insert(n.to_string(), false);
        }
        vars
    }

    /// `name=value` has run.
    pub(crate) fn assign(&mut self, name: &str, value: &Word, export: bool) {
        if !self.single.contains(name) || !plain(&value.text) {
            return;
        }
        self.known.insert(name.to_string(), value.clone());
        self.log.push(name.to_string());
        self.ever.insert(name.to_string(), export);
    }

    /// The value of `$name`. Unquoted, a value that the shell would split or expand is not one word: unknown. Of a path
    /// below one of mlcd's with a blank in it the file name stays certain: zsh does not split it, and bash starts what
    /// stands before the blank, which is no program and nothing that the text could choose.
    pub(crate) fn get(&self, name: &str, quoted: bool) -> Option<Word> {
        let Some(v) = self.known.get(name) else {
            // Quoted, "nothing" is a command that does not exist; unquoted, the next word would be the command.
            let found = self.perhaps.get(name).filter(|_| quoted && std::env::var_os(name).is_none())?;
            return Some(Word::program(&format!("${name}"), found, false));
        };
        let literal = !self.ifs && v.is_static() && !v.text.contains(['*', '?', '[', ']', '(', ')', '|', '<', '>', '#', '^']);
        if quoted || literal && !v.text.contains(char::is_whitespace) {
            return Some(v.clone());
        }
        let name_only = || Word::program(&format!("${name}"), crate::parse::basename(&v.text), false);
        (literal && self.in_spaced(&v.text)).then(name_only)
    }

    fn in_spaced(&self, value: &str) -> bool {
        self.spaced.iter().any(|s| value.starts_with(s.as_str()))
    }

    /// The words of an unquoted `$name` whose value has several, where splitting at blanks is all that the shell does.
    pub(crate) fn words(&self, name: &str) -> Option<impl Iterator<Item = &str>> {
        let v = self.known.get(name).filter(|v| v.is_static() && !self.ifs && !self.in_spaced(&v.text))?.text.as_str();
        let blanks = v.trim() == v && v.contains(' ') && !v.contains(|c: char| c.is_control() || "*?[]()|<>#^{}~\\$`'\"".contains(c));
        blanks.then(|| v.split(' ').filter(|w| !w.is_empty()))
    }

    pub(crate) fn mark(&self) -> usize {
        self.log.len()
    }

    /// What became known since `mark` may not have run from here on.
    pub(crate) fn forget_since(&mut self, mark: usize) {
        for n in self.log.drain(mark.min(self.log.len())..) {
            if let Some(name) = self.known.remove(&n).as_ref().and_then(|v| v.file_name()) {
                self.perhaps.insert(n, name.to_string());
            }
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

/// Can this value be carried along? `~` is only a home directory when it was not quoted, which the text does not tell
/// any more.
fn plain(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_VALUE && !value.contains('~')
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

/// Assigned names.
fn scan(node: Node, src: &str, names: &mut HashSet<String>) {
    if node.kind() == "variable_assignment"
        && let Some(n) = node.child_by_field_name("name").map(|n| &src[n.byte_range()]).filter(|n| is_name(n))
    {
        names.insert(n.to_string());
    }
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        scan(ch, src, names);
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
