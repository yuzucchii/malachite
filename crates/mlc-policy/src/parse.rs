//! Shell command extraction with tree-sitter-bash.
//!
//! [`parse`] turns a command line into the flat list of *simple commands* that
//! would actually be executed: it descends into pipelines, lists, subshells,
//! compound statements, control flow, function bodies, `$(…)`/backticks,
//! process substitutions, here-docs fed to shells, `sh|bash|zsh -c '…'`
//! (recursively), `eval`, `trap`, wrapper commands (`env`, `nohup`, `time`,
//! `nice`, `command`, `exec`, `xargs`, `timeout`, `stdbuf`, `watch`, …) and
//! `find -exec`. `argv[0]` is normalized to its basename (`/bin/rm` → `rm`).
//!
//! `$NAME` is read as its value where only one value is possible (`crate::vars`), and `"$DIR/bin/python"` is `python`
//! whatever `$DIR` holds ([`SimpleCommand::names`]). Here-docs are taken out before the text is parsed (`crate::heredoc`).
//! Anything else that cannot be resolved statically (a dynamic command name such as
//! `$X` or `$(echo rm)`, a dynamic `-c` script, recursion too deep) is emitted
//! as a command with [`SimpleCommand::opaque`] set, so the policy can refuse to
//! auto-allow it.

use crate::heredoc::{self, Heredoc};
use crate::runners::{Fetched, fetched};
use crate::starts::{Started, option_word, started};
use crate::vars::Vars;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use tree_sitter::{Node, Parser, Tree};

/// Maximum nesting of `sh -c` / `eval` / here-doc re-parsing.
const MAX_DEPTH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedirectKind {
    /// `< file`
    Read,
    /// `> file`, `>| file`, `&> file`, `>& file`
    Write,
    /// `>> file`, `&>> file`
    Append,
    /// `<> file`
    ReadWrite,
    /// `2>&1`, `>&-`: duplicates/closes a descriptor, touches no file.
    Dup,
    /// `<<EOF … EOF` — `target` holds the body.
    Heredoc,
    /// `<<< word` — `target` holds the word.
    Herestring,
}

impl RedirectKind {
    pub fn writes(self) -> bool {
        matches!(self, RedirectKind::Write | RedirectKind::Append | RedirectKind::ReadWrite)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redirect {
    pub fd: Option<u32>,
    pub kind: RedirectKind,
    /// Target path (or body for here-docs / here-strings), unquoted.
    pub target: String,
    /// The target contains an expansion that cannot be resolved statically.
    pub dynamic: bool,
}

impl Redirect {
    /// Does the command read this as its standard input?
    pub fn is_stdin(&self) -> bool {
        self.fd.is_none_or(|fd| fd == 0)
            && matches!(self.kind, RedirectKind::Read | RedirectKind::ReadWrite | RedirectKind::Heredoc | RedirectKind::Herestring)
    }
    /// The text it reads there, when it is written in the command.
    pub(crate) fn is_stdin_text(&self) -> bool {
        self.is_stdin() && matches!(self.kind, RedirectKind::Heredoc | RedirectKind::Herestring)
    }
}

/// One command that would be executed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleCommand {
    /// Unquoted words. `argv[0]` is the basename of the program (`/bin/rm` → `rm`).
    pub argv: Vec<String>,
    /// Parallel to `argv`: the word contains an unresolvable expansion, glob,
    /// brace expansion or a runtime placeholder (`{}` of `find -exec`/`xargs -I`).
    pub dynamic: Vec<bool>,
    /// Parallel to `argv`: the file name of a dynamic word of which only the folder is unknown (`"$DIR/bin/python"` and
    /// `"$(command -v python)"` are `python`, wherever that is).
    pub names: Vec<Option<String>>,
    /// `argv[0]` exactly as resolved, before basename normalization.
    pub program: String,
    pub redirects: Vec<Redirect>,
    /// `FOO=bar cmd` and `env FOO=bar cmd` assignments.
    pub env: Vec<(String, String)>,
    /// Wrappers this command was found inside, outermost first
    /// (e.g. `["xargs"]`, `["sh -c"]`, `["env", "nohup"]`).
    pub via: Vec<String>,
    /// Standard input comes from a pipe (`… | cmd`), also when the command redirects it as well: bash then reads the
    /// redirect alone, but zsh, in which Claude Code runs its commands, reads both one after the other.
    pub stdin_piped: bool,
    /// More arguments are appended at runtime (`xargs cmd`, `find -exec cmd {} +`).
    pub appended_args: bool,
    /// The program, or one that starts it (`"$D/env" cat x`), goes by its name alone: its folder is unknown, or the name
    /// is written in another case than the program's own.
    pub unsure_program: bool,
    /// Set when the command could not be analyzed statically; the reason.
    pub opaque: Option<String>,
    /// Source text of the command (for display and opaque signatures).
    pub source: String,
}

impl SimpleCommand {
    /// Normalized program name (`argv[0]`), or `""`.
    pub fn name(&self) -> &str {
        self.argv.first().map(String::as_str).unwrap_or("")
    }
    /// Arguments after `argv[0]`.
    pub fn args(&self) -> &[String] {
        if self.argv.is_empty() { &[] } else { &self.argv[1..] }
    }
    /// `argv` joined by single spaces (what TOML rules match against).
    pub fn line(&self) -> String {
        self.argv.join(" ")
    }
    pub fn arg_is_dynamic(&self, argv_index: usize) -> bool {
        self.dynamic.get(argv_index).copied().unwrap_or(false)
    }
    /// The last component of a path argument, when it is certain (its folder may not be).
    pub fn file_name(&self, argv_index: usize) -> Option<&str> {
        match self.arg_is_dynamic(argv_index) {
            true => self.names.get(argv_index)?.as_deref(),
            false => self.argv.get(argv_index).map(|a| basename(a)),
        }
    }
}

/// Full parse result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parsed {
    pub commands: Vec<SimpleCommand>,
    /// tree-sitter reported a syntax error somewhere (here or in a nested `-c` script).
    pub syntax_error: bool,
    /// Names of shell functions defined in the command line (their bodies are
    /// already part of `commands`).
    pub functions: Vec<String>,
    /// What package runners start (`npx ngrok`, `uv run rm`), besides the runners themselves: of these only the blocked
    /// ones matter (`crate::runners`).
    #[serde(default)]
    pub fetched: Vec<SimpleCommand>,
}

/// Extract the simple commands of a shell command line.
pub fn parse(command: &str) -> Vec<SimpleCommand> {
    parse_full(command).commands
}

/// Like [`parse`], but also reports syntax errors and defined functions.
pub fn parse_full(command: &str) -> Parsed {
    parse_in(command, &[])
}

/// [`parse_full`] of a command that starts with these variables set.
pub(crate) fn parse_in(command: &str, env: &[(String, String)]) -> Parsed {
    let mut out = Parsed::default();
    if parse_into(command, 0, &Frame { values: Some(env), ..Frame::default() }, None, &mut out) {
        // Something in it may change variables unseen: no value is certain.
        out = Parsed::default();
        parse_into(command, 0, &Frame::default(), None, &mut out);
    }
    out
}

thread_local! {
    static PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
}

fn with_parser<R>(f: impl FnOnce(&mut Parser) -> R) -> R {
    PARSER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let parser = slot.get_or_insert_with(|| {
            let mut p = Parser::new();
            p.set_language(&tree_sitter_bash::LANGUAGE.into())
                .expect("tree-sitter-bash grammar is compatible");
            p
        });
        f(parser)
    })
}

/// Inherited context while walking.
#[derive(Clone, Debug, Default)]
struct Frame<'e> {
    /// In a stage of a pipeline behind the first, however deep.
    stdin_piped: bool,
    /// The command itself is that stage.
    is_stage: bool,
    /// See [`SimpleCommand::unsure_program`].
    unsure_program: bool,
    via: Vec<String>,
    /// Read variables whose value is certain; these are set from the start.
    values: Option<&'e [(String, String)]>,
}

/// Returns whether a variable that was read as certain may have changed after all. `vars`: those of the text that `src`
/// is a part of (a substitution in the body of a here-doc).
fn parse_into(src: &str, depth: usize, frame: &Frame, vars: Option<&mut Vars>, out: &mut Parsed) -> bool {
    if depth > MAX_DEPTH {
        out.commands.push(opaque_cmd(src, frame, "shell nesting too deep"));
        return false;
    }
    let odd = heredoc::needs_split(src);
    let split = if odd { heredoc::split(src) } else { None };
    let (text, docs) = match split {
        Some((.., doubled)) if !doubled.is_empty() => {
            let mut spaced = src.to_string();
            for at in doubled.into_iter().rev() {
                spaced.insert(at, ' ');
            }
            return parse_into(&spaced, depth, frame, vars, out);
        }
        Some((text, docs, _)) => (Cow::Owned(text), docs),
        None => {
            out.syntax_error |= odd;
            (Cow::Borrowed(src), Vec::new())
        }
    };
    let Some(tree) = tree_of(text) else {
        out.syntax_error = true;
        out.commands.push(opaque_cmd(src, frame, "could not parse"));
        return false;
    };
    let root = tree.root_node();
    let broken = root.has_error() && has_error(root);
    out.syntax_error |= broken;
    let start = out.commands.len();
    let mut own = Vars::default();
    let vars = match vars {
        Some(v) => v,
        None => {
            if let Some(env) = frame.values.filter(|_| !broken) {
                own = Vars::new(root, src, &docs, (depth == 0).then_some(env));
            }
            &mut own
        }
    };
    let mark = vars.mark();
    let mut w = Walker { src, docs, depth, out, vars, tail: None, whole: Cell::new(false), unsure: false };
    w.visit(root, frame);
    let unsure = w.unsure || w.vars.unsure(&w.out.commands[start..]);
    vars.forget_since(mark);
    unsure
}

/// The tree of `text`. The grammar reads a line as more arguments of the line before when it begins with `\` (`\rm x`), or
/// has a redirect and comes after a pipeline of three stages (`a | b | c`, then `rm x 2>f`). The program there would not be
/// seen: such lines are parted by a `;`.
fn tree_of(text: Cow<str>) -> Option<Tree> {
    // Parsing is re-entrant only across separate calls: collect the tree first.
    let parse = |text: &[u8]| {
        with_parser(|p| {
            p.reset();
            p.parse(text, None)
        })
    };
    let mut tree = parse(text.as_bytes())?;
    if !text.contains('\n') {
        return Some(tree);
    }
    let mut text = text.into_owned().into_bytes();
    loop {
        let mut joined = Vec::new();
        joined_lines(tree.root_node(), &text, &mut joined);
        if joined.is_empty() {
            return Some(tree);
        }
        for (from, newline) in joined {
            text[from..newline].fill(b' '); // a comment
            text[newline] = b';';
        }
        tree = parse(&text)?; // it has fewer lines each time
    }
}

/// Line ends inside of one command, which the shell does not know: each with the end of the word before it.
fn joined_lines(node: Node, text: &[u8], out: &mut Vec<(usize, usize)>) {
    let one_line = matches!(node.kind(), "command" | "redirected_statement" | "file_redirect" | "herestring_redirect" | "declaration_command" | "unset_command");
    let mut before: Option<usize> = None;
    let mut c = node.walk();
    for ch in node.children(&mut c).filter(|ch| ch.kind() != "comment") {
        if let Some(from) = before.filter(|_| one_line) {
            let mut i = from;
            let mut comment = false; // where a `\` does not continue the line
            // A line that begins with `\` (`\rm x`) becomes a word that begins with the line end.
            while i < ch.start_byte() + (text[ch.start_byte()..].first() == Some(&b'\n')) as usize {
                match text[i] {
                    b'\\' if !comment => i += 1,
                    b'#' => comment = true,
                    b'\n' => {
                        out.push((from, i));
                        break;
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        before = Some(ch.end_byte());
        joined_lines(ch, text, out);
    }
}

/// tree-sitter's `has_error`, without the command name that it misses in `NAME=value 2>/dev/null`.
fn has_error(node: Node) -> bool {
    if nameless(node) {
        return false;
    }
    let mut c = node.walk();
    node.is_error() || node.is_missing() || node.children(&mut c).any(|ch| ch.has_error() && has_error(ch))
}

/// The empty name of a command that is only an assignment with a redirect.
fn nameless(node: Node) -> bool {
    node.kind() == "command_name"
        && node.byte_range().is_empty()
        && node.parent().and_then(|p| p.named_child(0)).is_some_and(|first| first.kind() == "variable_assignment")
}

fn opaque_cmd(src: &str, frame: &Frame, reason: &str) -> SimpleCommand {
    let text = src.trim().to_string();
    SimpleCommand {
        argv: vec![text.clone()],
        dynamic: vec![true],
        names: vec![None],
        program: text.clone(),
        redirects: vec![],
        env: vec![],
        via: frame.via.clone(),
        stdin_piped: frame.stdin_piped,
        appended_args: false,
        unsure_program: false,
        opaque: Some(reason.to_string()),
        source: text,
    }
}

/// A resolved shell word.
#[derive(Clone, Debug, Default)]
pub(crate) struct Word {
    pub text: String,
    /// Contains an unresolvable expansion.
    dynamic: bool,
    /// Contains an unquoted glob or brace expansion.
    glob: bool,
    /// Is (or contains) a process substitution `<(…)`.
    procsub: bool,
    /// Its unresolvable part may be several words, or none.
    splits: bool,
    /// Where the text behind the last unresolvable part begins.
    fixed: usize,
    /// All of it is the path of the program with this name.
    found: Option<String>,
}

impl Word {
    pub(crate) fn literal(s: &str) -> Self {
        Word { text: s.to_string(), ..Default::default() }
    }
    pub(crate) fn is_static(&self) -> bool {
        !self.dynamic && !self.glob && !self.procsub
    }
    /// Text that the shell replaces, `splits` when it stands unquoted.
    fn unknown(text: &str, splits: bool) -> Self {
        Word { text: text.to_string(), dynamic: true, splits, fixed: text.len(), ..Default::default() }
    }
    /// The path of the program `name`, wherever it is.
    pub(crate) fn program(text: &str, name: &str, splits: bool) -> Self {
        Word { found: Some(name.to_string()), ..Word::unknown(text, splits) }
    }
    /// The file name of an unresolvable word, when only its folder is unknown (`"$DIR/bin/python"`).
    pub(crate) fn name(&self) -> Option<&str> {
        if !self.dynamic || self.glob || self.procsub || self.splits {
            return None;
        }
        let written = || self.text.get(self.fixed..)?.rsplit_once('/').map(|(_, n)| n).filter(|n| !matches!(*n, "" | "." | ".."));
        self.found.as_deref().or_else(written)
    }
    /// The last component of its path, when that is certain.
    pub(crate) fn file_name(&self) -> Option<&str> {
        self.name().or_else(|| self.is_static().then(|| basename(&self.text))).filter(|n| !n.is_empty())
    }
    /// The program it starts as a command: its file name, in small letters if the policy has rules for that program (the
    /// disk ignores case, so `/bin/RM` and `RM` are `rm`).
    fn program_name(&self) -> Option<String> {
        let name = self.file_name()?;
        let name = name.strip_prefix('=').filter(|n| !n.is_empty()).unwrap_or(name); // zsh: `=rm` is where `rm` is
        let small = name.to_ascii_lowercase();
        Some(if crate::classify::is_known(&small) { small } else { name.to_string() })
    }
    fn append(&mut self, w: Word) {
        if w.dynamic {
            self.fixed = self.text.len() + w.fixed;
        }
        self.found = w.found.filter(|_| self.text.is_empty());
        self.text.push_str(&w.text);
        self.dynamic |= w.dynamic;
        self.glob |= w.glob;
        self.procsub |= w.procsub;
        self.splits |= w.splits;
    }
    /// Replaced at run time by something else (`{}` of `find -exec` and `xargs -I`).
    fn placeholder(&mut self) {
        self.dynamic = true;
        self.splits = true;
        self.found = None;
    }
}

struct Walker<'s, 'o> {
    src: &'s str,
    /// The here-docs of `src`; in the tree each is a `<` redirect at the same place.
    docs: Vec<Heredoc>,
    depth: usize,
    out: &'o mut Parsed,
    vars: &'o mut Vars,
    /// What stands behind a pipeline or list belongs to its last command, the node with this id.
    tail: Option<(usize, Vec<Redirect>, Vec<Word>)>,
    /// Reading the right side of an assignment, where the shell does not split words.
    whole: Cell<bool>,
    /// A nested script may have changed a variable.
    unsure: bool,
}

impl<'s> Walker<'s, '_> {
    fn text(&self, n: Node) -> &'s str {
        &self.src[n.byte_range()]
    }

    fn visit(&mut self, node: Node, frame: &Frame) {
        let mark = self.vars.mark();
        self.visit_node(node, frame);
        // Only a plain sequence is sure to have run once it is behind us.
        if !matches!(node.kind(), "program" | "list" | "variable_assignment" | "variable_assignments" | "declaration_command") {
            self.vars.forget_since(mark);
        }
    }

    /// `a && b || c`: `a` has run afterwards, the others may not have.
    fn visit_list(&mut self, node: Node, frame: &Frame) {
        let mut items: Vec<(Node, bool)> = Vec::new();
        flatten_list(node, &mut items);
        let mut after_first = self.vars.mark();
        for (i, (item, or)) in items.into_iter().enumerate() {
            if or {
                self.vars.forget_since(after_first);
            }
            self.visit(item, frame);
            if i == 0 {
                after_first = self.vars.mark();
            } else if or {
                self.vars.forget_since(after_first);
            }
        }
        self.vars.forget_since(after_first);
    }

    /// The value of an assignment. It becomes known when the assignment stands on its own.
    fn assigned(&mut self, node: Node, follow: Option<bool>) -> (String, Word) {
        let name = node.child_by_field_name("name");
        let value = node.child_by_field_name("value");
        self.whole.set(true);
        let word = value.map(|v| self.word(v)).unwrap_or_default();
        self.whole.set(false);
        if let (Some(n), Some(v), Some(export)) = (name, value, follow)
            && (word.is_static() || word.name().is_some())
            && &self.src[n.end_byte()..v.start_byte()] == "="
        {
            let n = self.text(n).to_string();
            self.vars.assign(&n, &word, export);
        }
        (name.map(|n| self.text(n).to_string()).unwrap_or_default(), word)
    }

    fn visit_node(&mut self, node: Node, frame: &Frame) {
        if node.is_error() || node.is_missing() {
            self.out.syntax_error = true;
        }
        match node.kind() {
            "comment" => {}
            "command" => self.visit_command(node, frame, self.out.commands.len(), Vec::new(), Vec::new(), self.text(node)),
            "redirected_statement" => self.visit_redirected(node, frame),
            "pipeline" => self.visit_pipeline(node, frame, false),
            "list" => self.visit_list(node, frame),
            "function_definition" => {
                if let Some(name) = node.child_by_field_name("name") {
                    let n = self.text(name).to_string();
                    if !self.out.functions.contains(&n) {
                        self.out.functions.push(n);
                    }
                }
                let mut c = node.walk();
                for ch in node.named_children(&mut c) {
                    if ch.kind() != "word" {
                        self.visit(ch, frame);
                    }
                }
            }
            "command_substitution" | "process_substitution" => {
                // It has the stdin of the command that it is a word of: `echo 'rm x' | echo "$(sh)"` runs `rm`.
                self.visit_children(node, frame);
            }
            "declaration_command" => {
                // `export NAME=value …`: a command whose arguments are the assignments.
                let mut words = Vec::new();
                let mut c = node.walk();
                // `export NAME=value` is an assignment like any other; the rest of the family has scopes and types.
                let plain = self.text(node).starts_with("export")
                    && !node.named_children(&mut c).any(|ch| ch.kind() != "variable_assignment" && !crate::vars::is_name(self.text(ch)));
                for ch in node.children(&mut c) {
                    if !ch.is_named() {
                        let t = self.text(ch);
                        if matches!(t, "export" | "declare" | "typeset" | "readonly" | "local") {
                            words.push(Word::literal(t));
                        }
                        continue;
                    }
                    if ch.kind() == "variable_assignment" {
                        self.visit_children(ch, frame);
                        let (name, value) = self.assigned(ch, plain.then_some(true));
                        words.push(Word { text: format!("{name}={}", value.text), ..value });
                    } else {
                        self.visit(ch, frame);
                        words.push(self.word(ch));
                    }
                }
                if !words.is_empty() {
                    let cmd = self.make_cmd(words, node, frame);
                    self.push(cmd, frame);
                }
            }
            "unset_command" => {
                self.visit_children(node, frame);
                let mut c = node.walk();
                let words = std::iter::once(Word::literal("unset")).chain(node.named_children(&mut c).map(|ch| self.word(ch))).collect();
                let cmd = self.make_cmd(words, node, frame);
                self.push(cmd, frame);
            }
            "variable_assignment" => {
                // A bare `NAME=value` statement: a no-op carrying the assignment.
                self.visit_children(node, frame);
                let (name, value) = self.assigned(node, Some(false));
                let mut cmd = self.make_cmd(vec![Word::literal(":")], node, frame);
                if value.is_static() && runs_as_number(&value.text) {
                    self.opaque_scan(cmd.clone(), EVALUATED, &value.text, frame, "$((…))"); // where it is used: `$((x))`
                }
                cmd.env = vec![(name, value.text)];
                self.out.commands.push(cmd);
            }
            "test_command" => {
                self.visit_children(node, frame);
                let mut texts = Vec::new();
                quoted_texts(node, self.src, &mut texts);
                for t in texts.into_iter().filter(|t| runs_as_number(t)) {
                    let cmd = self.make_cmd(vec![Word::literal("test")], node, frame);
                    self.opaque_scan(cmd, EVALUATED, t.trim_matches('\''), frame, "[ … ]");
                }
            }
            "file_redirect" | "herestring_redirect" => {
                let (mut redirs, mut words) = (Vec::new(), Vec::new());
                self.collect_redirect(node, frame, &mut redirs, &mut words);
                self.emit_redirects(node, frame, redirs, words);
            }
            _ => self.visit_children(node, frame),
        }
    }

    fn visit_children(&mut self, node: Node, frame: &Frame) {
        let start = self.vars.mark();
        let mut c = node.walk();
        let kids: Vec<Node> = node.children(&mut c).collect();
        for (i, ch) in kids.iter().enumerate().filter(|(_, ch)| ch.is_named()) {
            if matches!(ch.kind(), "elif_clause" | "else_clause" | "case_item") {
                self.vars.forget_since(start); // runs instead of what came before
            }
            let mark = self.vars.mark();
            self.visit(*ch, frame);
            if kids.get(i + 1).is_some_and(|n| n.kind() == "&") {
                self.vars.forget_since(mark); // in the background: a process of its own
            }
        }
    }

    fn visit_pipeline(&mut self, node: Node, frame: &Frame, all_piped: bool) {
        let mut c = node.walk();
        for (stage, ch) in node.named_children(&mut c).enumerate() {
            let piped = all_piped || stage > 0 || frame.stdin_piped;
            let f = Frame { stdin_piped: piped, ..frame.clone() };
            let mark = self.vars.mark();
            self.visit(ch, &f);
            self.vars.forget_since(mark); // each stage is a process of its own
        }
    }

    fn visit_redirected(&mut self, node: Node, frame: &Frame) {
        let body = node.child_by_field_name("body");
        let (mut redirs, mut words) = (Vec::new(), Vec::new());
        let start = self.out.commands.len();
        let mut c = node.walk();
        let children: Vec<Node> = node.named_children(&mut c).collect();
        for ch in &children {
            if Some(*ch) == body {
                continue;
            }
            if ch.kind().ends_with("redirect") {
                self.collect_redirect(*ch, frame, &mut redirs, &mut words);
            } else {
                self.visit(*ch, frame);
            }
        }
        match body {
            Some(b) if b.kind() == "command" => {
                let source = if words.is_empty() { b } else { node };
                self.visit_command(b, frame, start, redirs, words, self.text(source));
            }
            Some(b) if let Some(last) = last_command(b) => {
                self.tail = Some((last.id(), redirs, words));
                self.visit(b, frame);
            }
            Some(b) => {
                let start = self.out.commands.len();
                self.visit(b, frame);
                if !words.is_empty() {
                    self.out.syntax_error = true; // `( a ) > f b` is none in bash either
                }
                if self.out.commands.len() == start {
                    self.emit_redirects(node, frame, redirs, words);
                } else {
                    self.redirect_all(start, &redirs, frame);
                }
            }
            None => self.emit_redirects(node, frame, redirs, words),
        }
    }

    /// Redirects without a command before them: a no-op carries them (`> file`), or the words that follow are the command.
    fn emit_redirects(&mut self, node: Node, frame: &Frame, redirs: Vec<Redirect>, words: Vec<Word>) {
        if !words.is_empty() {
            let f = Frame { is_stage: is_stage(node), ..frame.clone() };
            self.emit(words, redirs, Vec::new(), f, self.text(node).to_string(), false);
        } else if !redirs.is_empty() {
            let mut cmd = self.make_cmd(vec![Word::literal(":")], node, frame);
            cmd.redirects = redirs;
            self.out.commands.push(cmd);
        }
    }

    /// Parse one redirect node into `out`, visiting any commands nested in it. The grammar takes every word behind the
    /// target for one more target (`2>/dev/null --include=x`): those are `words` of the command.
    fn collect_redirect(&mut self, node: Node, frame: &Frame, out: &mut Vec<Redirect>, words: &mut Vec<Word>) {
        match node.kind() {
            "file_redirect" => {
                let mut fd = None;
                let mut op = String::new();
                let mut at = None;
                let mut dest: Option<Word> = None;
                let mut c = node.walk();
                for (i, ch) in node.children(&mut c).enumerate() {
                    let field = node.field_name_for_child(i as u32);
                    if field == Some("descriptor") {
                        fd = self.text(ch).parse().ok();
                    } else if field == Some("destination") {
                        self.visit(ch, frame); // substitutions in the target
                        let w = self.word(ch);
                        match dest {
                            Some(_) => words.push(w),
                            None => dest = Some(w),
                        }
                    } else if !ch.is_named() {
                        op.push_str(ch.kind());
                        at.get_or_insert(ch.start_byte());
                    }
                }
                if let Some(i) = self.docs.iter().position(|d| Some(d.at) == at) {
                    out.push(self.heredoc(i, fd, frame));
                    return;
                }
                let dest = dest.unwrap_or_default();
                let kind = match op.as_str() {
                    "<" => RedirectKind::Read,
                    ">>" | "&>>" => RedirectKind::Append,
                    "<>" => RedirectKind::ReadWrite,
                    ">&" | "<&" | ">&-" | "<&-" => {
                        let t = dest.text.as_str();
                        if t.is_empty() || t == "-" || t.chars().all(|c| c.is_ascii_digit()) {
                            RedirectKind::Dup
                        } else if op.starts_with('<') {
                            RedirectKind::Read
                        } else {
                            RedirectKind::Write
                        }
                    }
                    _ => RedirectKind::Write, // > >| &>
                };
                out.push(Redirect {
                    fd,
                    kind,
                    target: dest.text,
                    dynamic: dest.dynamic || dest.glob || dest.procsub,
                });
            }
            "herestring_redirect" => {
                let mut fd = None;
                let mut word = Word::default();
                let mut c = node.walk();
                for (i, ch) in node.children(&mut c).enumerate() {
                    if node.field_name_for_child(i as u32) == Some("descriptor") {
                        fd = self.text(ch).parse().ok();
                    } else if ch.is_named() {
                        self.visit(ch, frame);
                        word.append(self.word(ch));
                    }
                }
                out.push(Redirect { fd, kind: RedirectKind::Herestring, target: word.text, dynamic: word.dynamic });
            }
            _ => self.visit(node, frame),
        }
    }

    /// The here-doc `i` of this text, with the commands that expanding its body runs.
    fn heredoc(&mut self, i: usize, fd: Option<u32>, frame: &Frame) -> Redirect {
        let Heredoc { quoted, ref body, .. } = self.docs[i];
        let body = &self.src[body.clone()];
        let mut dynamic = false;
        if !quoted {
            match heredoc::expansions(body) {
                Some((expands, scripts)) => {
                    dynamic = expands;
                    for s in scripts {
                        self.unsure |= parse_into(&s, self.depth + 1, frame, Some(self.vars), self.out);
                    }
                }
                None => {
                    dynamic = true;
                    self.out.syntax_error = true;
                }
            }
        }
        Redirect { fd, kind: RedirectKind::Heredoc, target: body.to_string(), dynamic }
    }

    /// `more`: arguments that stand behind a redirect. `start`: what is in the words of the command is emitted from there on.
    fn visit_command(&mut self, node: Node, frame: &Frame, start: usize, mut redirs: Vec<Redirect>, more: Vec<Word>, source: &str) {
        let mut words: Vec<Word> = Vec::new();
        let mut env: Vec<(String, String)> = Vec::new();
        let tail = self.tail.take_if(|(id, ..)| *id == node.id());
        let mut c = node.walk();
        let children: Vec<(Option<&'static str>, Node)> = node
            .children(&mut c)
            .enumerate()
            .map(|(i, ch)| (node.field_name_for_child(i as u32), ch))
            .collect();
        for (field, ch) in children {
            match (field, ch.kind()) {
                (Some("name"), _) if nameless(ch) => {}
                (Some("name"), _) if let Some(split) = self.split_words(ch) => words.extend(split),
                (Some("name"), _) => {
                    self.visit_children(ch, frame);
                    let mut cc = ch.walk();
                    let inner: Vec<Node> = ch.named_children(&mut cc).collect();
                    let w = match inner.as_slice() {
                        [one] => self.word(*one),
                        _ => self.word(ch),
                    };
                    words.push(w);
                }
                (Some("argument"), _) => {
                    self.visit(ch, frame);
                    words.push(self.word(ch));
                }
                (Some("redirect"), _) => self.collect_redirect(ch, frame, &mut redirs, &mut words),
                (_, "variable_assignment") => {
                    self.visit_children(ch, frame);
                    let (name, value) = self.assigned(ch, None); // for this command only
                    env.push((name, value.text));
                }
                (_, k) if k.ends_with("redirect") => self.collect_redirect(ch, frame, &mut redirs, &mut words),
                _ if ch.is_named() => self.visit(ch, frame),
                _ => {}
            }
        }
        words.extend(more);
        let frame = &Frame { is_stage: is_stage(node), ..frame.clone() };
        if let Some((_, r, w)) = tail {
            redirs.extend(r);
            words.extend(w);
        }
        self.shells_read(start, &redirs, frame); // in a substitution: zsh gives `X=$(sh) cat <<E` the here-doc
        if words.is_empty() {
            if !redirs.is_empty() {
                let mut cmd = self.make_cmd(vec![Word::literal(":")], node, frame);
                cmd.redirects = redirs;
                cmd.env = env;
                self.out.commands.push(cmd);
            }
            return;
        }
        self.emit(words, redirs, env, frame.clone(), source.to_string(), false);
    }

    fn make_cmd(&self, words: Vec<Word>, node: Node, frame: &Frame) -> SimpleCommand {
        build_cmd(words, Vec::new(), Vec::new(), frame, self.text(node).to_string(), false)
    }

    /// Unwrap wrappers / recurse into nested scripts, then push the command.
    fn emit(
        &mut self,
        mut words: Vec<Word>,
        mut redirs: Vec<Redirect>,
        mut env: Vec<(String, String)>,
        mut frame: Frame,
        source: String,
        mut appended: bool,
    ) {
        if frame.via.len() > MAX_WRAPPERS {
            self.out.commands.push(opaque_cmd(&source, &frame, "too many commands inside each other"));
            return;
        }
        loop {
            if words.is_empty() {
                return;
            }
            let w0 = &words[0];
            let Some(name) = w0.program_name().or_else(|| w0.is_static().then(String::new)) else {
                // `$SHELL -c 'rm x'`: still look inside a literal `-c` script.
                let script = words
                    .iter()
                    .position(|w| w.text.starts_with('-') && !w.text.starts_with("--") && w.text.ends_with('c'))
                    .and_then(|i| words.get(i + 1))
                    .filter(|w| w.is_static())
                    .map(|w| w.text.clone());
                let cmd = build_cmd(words, redirs, env, &frame, source, appended);
                match script {
                    Some(s) => self.opaque_scan(cmd, "dynamic command name", &s, &frame, "-c"),
                    None => {
                        let mut cmd = cmd;
                        cmd.opaque = Some("dynamic command name".into());
                        self.out.commands.push(cmd);
                    }
                }
                return;
            };
            frame.unsure_program |= !w0.is_static() || name != basename(&w0.text);
            self.started_by(&name, &words, &redirs, &env, &frame, &source);
            self.fetched_by(&name, &words, &frame, &source);
            let rest = &words[1..];
            // Index (into `words`) where the wrapped command starts, if any.
            let inner: Option<usize> = match name.as_str() {
                "nohup" | "gnohup" | "builtin" | "nocorrect" | "noglob" | "chronic" | "unbuffer" | "busybox"
                | "toybox" | "rlwrap" => skip_opts(rest, &[], &[]).map(|i| i + 1),
                "-" => Some(1), // zsh: starts the command as a login does
                "setsid" => skip_opts(rest, &[], &[]).map(|i| i + 1),
                "nice" | "gnice" => skip_opts(rest, &["-n"], &["--adjustment"]).map(|i| i + 1),
                "time" | "gtime" => {
                    let inner = skip_opts(rest, &["-o", "-f"], &["--output", "--format"]);
                    let to = option_word(&rest[..inner.unwrap_or(rest.len())], 'o', "--output", "f");
                    redirs.extend(to.map(|w| Redirect { fd: None, kind: RedirectKind::Write, dynamic: !w.is_static(), target: w.text }));
                    inner.map(|i| i + 1)
                }
                "stdbuf" | "gstdbuf" => skip_opts(rest, &["-i", "-o", "-e"], &["--input", "--output", "--error"]).map(|i| i + 1),
                "caffeinate" => skip_opts(rest, &["-t", "-w"], &[]).map(|i| i + 1),
                "arch" => skip_opts(rest, &["-arch", "-e"], &[]).map(|i| i + 1),
                "exec" => skip_opts(rest, &["-a"], &[]).map(|i| i + 1),
                "command" => {
                    if rest.iter().take_while(|w| w.text.starts_with('-')).any(|w| w.text.contains('v') || w.text.contains('V')) {
                        None
                    } else {
                        skip_opts(rest, &[], &[]).map(|i| i + 1)
                    }
                }
                "timeout" | "gtimeout" => skip_opts(rest, &["-s", "-k"], &["--signal", "--kill-after"])
                    .and_then(|i| if i + 1 < rest.len() { Some(i + 2) } else { None }),
                "xcrun" => {
                    let query = rest.iter().take_while(|w| w.text.starts_with('-')).any(|w| {
                        matches!(w.text.as_str(), "-f" | "--find") || w.text.starts_with("--show-")
                    });
                    if query { None } else { skip_opts(rest, &["--sdk", "--toolchain", "--log"], &[]).map(|i| i + 1) }
                }
                "env" | "genv" => {
                    match self.unwrap_env(&words, &mut env, &frame, &redirs, &source, appended) {
                        EnvUnwrap::Inner(i) => Some(i),
                        EnvUnwrap::Handled => return,
                        EnvUnwrap::None => None,
                    }
                }
                "xargs" | "gxargs" => {
                    let (idx, replace) = xargs_inner(rest);
                    match idx {
                        Some(i) => {
                            let i = i + 1;
                            if let Some(r) = replace {
                                for w in &mut words[i..] {
                                    if w.text.contains(&r) {
                                        w.placeholder();
                                    }
                                }
                            }
                            appended = true;
                            Some(i)
                        }
                        None => None,
                    }
                }
                "sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "fish" | "csh" | "tcsh" | "ash" => {
                    if self.unwrap_shell(&name, &words, &redirs, &env, &frame, &source) {
                        return;
                    }
                    None
                }
                "eval" => {
                    let args = &words[1..];
                    if args.is_empty() {
                        return;
                    }
                    if args.iter().all(Word::is_static) {
                        let script = args.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                        self.recurse(&script, &frame, "eval");
                    } else {
                        let script = args.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                        let cmd = build_cmd(words, redirs, env, &frame, source, appended);
                        self.opaque_scan(cmd, "eval of a dynamic string", &script, &frame, "eval");
                    }
                    return;
                }
                "trap" => {
                    let i = skip_opts(rest, &[], &[]);
                    if let Some(i) = i {
                        let code = &rest[i];
                        // `trap SIGNAL` alone / `trap - SIG` / `trap '' SIG` have no code.
                        if rest.len() > i + 1 && code.text != "-" && !code.text.is_empty() {
                            if code.is_static() {
                                let code = code.text.clone();
                                self.recurse(&code, &frame, "trap");
                            } else {
                                let code = code.text.clone();
                                let cmd = build_cmd(words, redirs, env, &frame, source, appended);
                                self.opaque_scan(cmd, "trap with a dynamic handler", &code, &frame, "trap");
                                return;
                            }
                        }
                    }
                    None
                }
                "watch" => {
                    match skip_opts(rest, &["-n", "-q"], &["--interval"]) {
                        Some(i) => {
                            let args = &rest[i..];
                            let script = args.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                            if args.iter().all(Word::is_static) {
                                self.recurse(&script, &frame, "watch");
                            } else {
                                let cmd = build_cmd(words, redirs, env, &frame, source, appended);
                                self.opaque_scan(cmd, "watch of a dynamic command", &script, &frame, "watch");
                            }
                            return;
                        }
                        None => None,
                    }
                }
                "find" | "gfind" => {
                    self.unwrap_find(words, redirs, env, frame, source);
                    return;
                }
                _ => None,
            };
            match inner {
                Some(i) if i < words.len() => {
                    words.drain(..i);
                    if name == "time" {
                        // A shell keyword: `time NAME=value cmd` sets NAME for the command.
                        while let Some((k, v)) = words.first().and_then(|w| w.text.split_once('=')).filter(|(k, _)| crate::vars::is_name(k)) {
                            env.push((k.to_string(), v.to_string()));
                            words.remove(0);
                        }
                    }
                    frame.via.push(name);
                }
                _ => {
                    let cmd = build_cmd(words, redirs, env, &frame, source, appended);
                    self.push(cmd, &frame);
                    return;
                }
            }
        }
    }

    /// Add a command, and what the shell runs when it reads an argument of it as a number or the name of a variable.
    fn push(&mut self, cmd: SimpleCommand, frame: &Frame) {
        let evaluates = match cmd.name() {
            "let" | "test" | "[" | "read" | "unset" | "declare" | "typeset" | "readonly" | "local" | "export" | "mapfile" | "readarray" | "getopts" => true,
            "printf" | "wait" => cmd.args().iter().any(|a| a.starts_with("-v") || a.starts_with("-p")),
            _ => false,
        };
        let text = (1..cmd.argv.len()).find(|&i| evaluates && !cmd.arg_is_dynamic(i) && runs_as_number(&cmd.argv[i])).map(|i| cmd.argv[i].clone());
        match text {
            Some(t) => self.opaque_scan(cmd, EVALUATED, &t, frame, "$((…))"),
            None => self.out.commands.push(cmd),
        }
    }

    /// What a program like `flock` starts, besides that program itself (`starts.rs`).
    fn started_by(&mut self, name: &str, words: &[Word], redirs: &[Redirect], env: &[(String, String)], frame: &Frame, source: &str) {
        let Started { words: mut inner, scripts } = started(name, &words[1..]);
        let had_error = self.out.syntax_error;
        for s in scripts {
            self.recurse(&s.text, frame, name);
        }
        self.out.syntax_error = had_error;
        if inner.is_empty() {
            return;
        }
        let per_file = matches!(name, "fd" | "fdfind");
        for w in inner.iter_mut().filter(|w| per_file && w.text.contains('{')) {
            w.placeholder();
        }
        let mut f = frame.clone();
        f.via.push(name.to_string());
        f.stdin_piped &= !per_file && name != "entr";
        self.emit(inner, redirs.to_vec(), env.to_vec(), f, source.to_string(), per_file);
    }

    /// What a package runner starts, kept apart from the commands (`runners.rs`).
    fn fetched_by(&mut self, name: &str, words: &[Word], frame: &Frame, source: &str) {
        let Fetched { commands, scripts } = fetched(name, &words[1..]);
        let (start, had_error, unsure) = (self.out.commands.len(), self.out.syntax_error, self.unsure);
        for s in scripts {
            self.recurse(&s.text, frame, name);
        }
        for c in commands {
            let mut f = frame.clone();
            f.via.push(name.to_string());
            self.emit(c, Vec::new(), Vec::new(), f, source.to_string(), false);
        }
        self.out.fetched.extend(self.out.commands.drain(start..));
        (self.out.syntax_error, self.unsure) = (had_error, unsure);
    }

    /// Push an opaque command, then parse the unresolved script text on a best-effort
    /// basis so that hard-locked commands inside it are still found.
    fn opaque_scan(&mut self, mut cmd: SimpleCommand, reason: &str, script: &str, frame: &Frame, via: &str) {
        cmd.opaque = Some(reason.to_string());
        self.out.commands.push(cmd);
        let had_error = self.out.syntax_error;
        self.recurse(script, frame, via);
        // Placeholders like `{}` or `$X` may not parse; that is not the user's syntax error.
        self.out.syntax_error = had_error;
    }

    fn recurse(&mut self, script: &str, frame: &Frame, via: &str) {
        let mut f = frame.clone();
        f.via.push(via.to_string());
        self.unsure |= parse_into(script, self.depth + 1, &f, None, self.out);
    }

    fn unwrap_env(
        &mut self,
        words: &[Word],
        env: &mut Vec<(String, String)>,
        frame: &Frame,
        redirs: &[Redirect],
        source: &str,
        appended: bool,
    ) -> EnvUnwrap {
        let mut i = 1;
        let mut dir: Option<Word> = None;
        while i < words.len() {
            let t = words[i].text.as_str();
            if t == "--" {
                i += 1;
                break;
            }
            // One option, or several in one word (`-iC DIR`, `-vS 'cmd args'`): the first that takes a value ends it.
            let (opt, value) = if let Some(long) = t.strip_prefix("--") {
                let (k, v) = long.split_once('=').map_or((long, None), |(k, v)| (k, Some(v)));
                let is = |full: &str| !k.is_empty() && full.starts_with(k); // it may be shortened
                match (is("split-string"), is("chdir"), is("unset")) {
                    (true, ..) => ('S', v),
                    (_, true, _) => ('C', v),
                    (.., true) => ('u', v),
                    _ => {
                        i += 1;
                        continue;
                    }
                }
            } else if let Some(flags) = t.strip_prefix('-') {
                let Some((at, opt)) = flags.char_indices().find(|(_, c)| matches!(c, 'S' | 'C' | 'u' | 'P')) else {
                    i += 1;
                    continue;
                };
                (opt, Some(&flags[at + 1..]).filter(|v| !v.is_empty()))
            } else if let Some((k, v)) = t.split_once('=')
                && !k.is_empty()
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                env.push((k.to_string(), v.to_string()));
                i += 1;
                continue;
            } else {
                break;
            };
            let value = match value {
                Some(v) => Word { text: v.to_string(), ..words[i].clone() },
                None => {
                    i += 1;
                    match words.get(i) {
                        Some(w) => w.clone(),
                        None => return EnvUnwrap::None,
                    }
                }
            };
            i += 1;
            match opt {
                'C' => dir = Some(value),
                'S' => {
                    // `env -S 'cmd args'` splits the string into words, and those may begin with more options.
                    let rest = &words[i.min(words.len())..];
                    let mut script = if value.text.trim_start().starts_with('-') { format!("env {}", value.text) } else { value.text.clone() };
                    for w in rest {
                        script.push(' ');
                        script.push_str(&shell_quote(&w.text));
                    }
                    let back = self.go_to(dir, frame, source);
                    if value.is_static() && rest.iter().all(Word::is_static) {
                        self.recurse(&script, frame, "env");
                    } else {
                        let cmd = build_cmd(words.to_vec(), Vec::new(), env.clone(), frame, source.to_string(), false);
                        self.opaque_scan(cmd, "env -S with a dynamic string", &script, frame, "env");
                    }
                    self.out.commands.extend(back);
                    return EnvUnwrap::Handled;
                }
                _ => {}
            }
        }
        if i >= words.len() {
            return EnvUnwrap::None;
        }
        if dir.is_some() {
            let mut f = frame.clone();
            f.via.push("env".into());
            let back = self.go_to(dir, frame, source);
            self.emit(words[i..].to_vec(), redirs.to_vec(), std::mem::take(env), f, source.to_string(), appended);
            self.out.commands.extend(back);
            return EnvUnwrap::Handled;
        }
        EnvUnwrap::Inner(i)
    }

    /// What follows runs in `dir`, as after a `cd`. Returns the way back, to stand behind it.
    fn go_to(&mut self, dir: Option<Word>, frame: &Frame, source: &str) -> Option<SimpleCommand> {
        let frame = Frame { unsure_program: false, ..frame.clone() };
        let cd = |to: Word| build_cmd(vec![Word::literal("cd"), to], Vec::new(), Vec::new(), &frame, source.to_string(), false);
        self.out.commands.push(cd(dir?));
        Some(cd(Word::literal("-")))
    }

    /// Returns true if the shell invocation was fully replaced by its script's commands.
    fn unwrap_shell(
        &mut self,
        name: &str,
        words: &[Word],
        redirs: &[Redirect],
        env: &[(String, String)],
        frame: &Frame,
        source: &str,
    ) -> bool {
        let mut has_c = false;
        let mut has_s = false; // the script is stdin, and the words are its arguments
        let mut i = 1;
        while i < words.len() {
            let t = words[i].text.as_str();
            if t == "--" || t == "-" {
                i += 1;
                break;
            }
            if t.starts_with("--") {
                if matches!(t, "--rcfile" | "--init-file") {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if (t.starts_with('-') || t.starts_with('+')) && t.len() > 1 {
                if matches!(t, "-o" | "+o" | "-O" | "+O") {
                    i += 2;
                    continue;
                }
                has_c |= t[1..].contains('c') && t.starts_with('-');
                has_s |= t[1..].contains('s') && t.starts_with('-');
                i += 1;
                continue;
            }
            break;
        }
        let via = format!("{name} -c");
        if has_c {
            let Some(script) = words.get(i) else {
                let mut cmd = build_cmd(words.to_vec(), redirs.to_vec(), env.to_vec(), frame, source.to_string(), false);
                cmd.opaque = Some(format!("{name} -c without a script"));
                self.out.commands.push(cmd);
                return true;
            };
            if script.is_static() {
                let mut f = frame.clone();
                // A `-c` script does not read its code from stdin.
                f.via.push(via);
                let s = script.text.clone();
                let start = self.out.commands.len();
                self.unsure |= parse_into(&s, self.depth + 1, &f, None, self.out);
                self.redirect_all(start, redirs, frame);
            } else {
                let cmd = build_cmd(words.to_vec(), redirs.to_vec(), env.to_vec(), frame, source.to_string(), false);
                let s = script.text.clone();
                self.opaque_scan(cmd, &format!("{name} -c with a dynamic script"), &s, frame, &via);
            }
            return true;
        }
        if i < words.len() && !has_s {
            // `bash script.sh …` — leave it for the policy (it cannot see the script).
            return false;
        }
        // The script comes from stdin.
        if !redirs.iter().any(Redirect::is_stdin_text) {
            return false;
        }
        let cmd = build_cmd(words.to_vec(), redirs.to_vec(), env.to_vec(), frame, source.to_string(), false);
        self.scripts_from_stdin(name, &cmd, redirs, frame);
        if cmd.stdin_piped || redirs.iter().any(|r| r.is_stdin() && !r.is_stdin_text()) {
            self.out.commands.push(cmd); // and from there
        }
        true
    }

    /// The here-docs in `redirs`, read by the shell `cmd`. All of them: bash takes the last, zsh one after the other.
    fn scripts_from_stdin(&mut self, name: &str, cmd: &SimpleCommand, redirs: &[Redirect], frame: &Frame) {
        let via = format!("{name} <<");
        for r in redirs.iter().filter(|r| r.is_stdin_text()) {
            if r.dynamic {
                self.opaque_scan(cmd.clone(), &format!("{name} reads a dynamic here-doc script"), &r.target, frame, &via);
            } else {
                self.recurse(&r.target, &Frame { stdin_piped: false, ..frame.clone() }, &via);
            }
        }
    }

    /// The commands since `start` run in something that these redirects belong to (`{ a; b; } <<E`, `sh -c 'a; b' <f`).
    fn redirect_all(&mut self, start: usize, redirs: &[Redirect], frame: &Frame) {
        let end = self.out.commands.len();
        self.shells_read(start, redirs, frame);
        for cmd in &mut self.out.commands[start..end] {
            cmd.redirects.extend(redirs.iter().cloned());
        }
    }

    /// The here-docs in `redirs`, read by the shells among the commands since `start` that have no stdin of their own.
    fn shells_read(&mut self, start: usize, redirs: &[Redirect], frame: &Frame) {
        if !redirs.iter().any(Redirect::is_stdin_text) {
            return;
        }
        let reads = |c: &&SimpleCommand| crate::classify::reads_script_from_stdin(c) && !c.redirects.iter().any(Redirect::is_stdin);
        let shells: Vec<SimpleCommand> = self.out.commands[start..].iter().filter(reads).cloned().collect();
        for cmd in shells {
            self.scripts_from_stdin(cmd.name(), &cmd, redirs, frame);
        }
    }

    fn unwrap_find(&mut self, words: Vec<Word>, redirs: Vec<Redirect>, env: Vec<(String, String)>, frame: Frame, source: String) {
        let mut kept: Vec<Word> = Vec::with_capacity(words.len());
        let mut i = 0;
        while i < words.len() {
            let t = words[i].text.as_str();
            if i > 0 && matches!(t, "-exec" | "-execdir" | "-ok" | "-okdir") {
                let flag = t.to_string();
                let start = i + 1;
                let mut end = start;
                let mut plus = false;
                while end < words.len() {
                    let e = words[end].text.as_str();
                    if e == ";" {
                        break;
                    }
                    if e == "+" && end > start && words[end - 1].text == "{}" {
                        plus = true;
                        break;
                    }
                    end += 1;
                }
                let mut inner: Vec<Word> = words[start..end.min(words.len())].to_vec();
                for w in &mut inner {
                    if w.text.contains("{}") {
                        w.placeholder();
                    }
                }
                kept.push(Word::literal(&flag));
                if !inner.is_empty() {
                    let mut f = frame.clone();
                    f.via.push(format!("find {flag}"));
                    f.stdin_piped = false;
                    // `-execdir` runs it in the folder of each match.
                    let place = flag.ends_with("dir").then(|| Word::unknown("{}", false));
                    let back = self.go_to(place, &frame, &source);
                    self.emit(inner, Vec::new(), env.clone(), f, source.clone(), plus);
                    self.out.commands.extend(back);
                }
                i = end + 1;
                continue;
            }
            kept.push(words[i].clone());
            i += 1;
        }
        let cmd = build_cmd(kept, redirs, env, &frame, source, false);
        self.out.commands.push(cmd);
    }

    // ── words ───────────────────────────────────────────────────────────────

    fn word(&self, node: Node) -> Word {
        match node.kind() {
            "word" => unquoted_word(self.text(node)),
            "raw_string" => {
                let t = self.text(node);
                Word::literal(t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')).unwrap_or(t))
            }
            "ansi_c_string" => {
                let t = self.text(node);
                let inner = t.strip_prefix("$'").and_then(|s| s.strip_suffix('\'')).unwrap_or(t);
                Word::literal(&ansi_c_unescape(inner))
            }
            "string" => self.dq_string(node),
            "translated_string" => {
                let mut c = node.walk();
                let inner = node.named_children(&mut c).next();
                match inner {
                    Some(s) => self.dq_string(s),
                    None => Word::default(),
                }
            }
            "number" => {
                if node.named_child_count() > 0 {
                    Word::unknown(self.text(node), true)
                } else {
                    Word::literal(self.text(node))
                }
            }
            "concatenation" => {
                let mut out = Word::default();
                let mut c = node.walk();
                let parts: Vec<Node> = node.children(&mut c).collect();
                let mut saw_open = false;
                for p in &parts {
                    let w = self.word(*p);
                    if p.kind() == "word" && w.text == "{" && !self.text(*p).starts_with('\\') {
                        saw_open = true;
                    }
                    if saw_open && p.kind() == "word" && (w.text.contains(',') || w.text.contains("..")) {
                        out.glob = true;
                    }
                    out.append(w);
                }
                out
            }
            "simple_expansion" | "expansion" => self.expansion(node, self.whole.get()),
            "command_substitution" => self.substitution(node, self.whole.get()),
            "process_substitution" => Word { text: self.text(node).to_string(), dynamic: true, procsub: true, ..Default::default() },
            "brace_expression" | "extglob_pattern" => Word { text: self.text(node).to_string(), glob: true, ..Default::default() },
            "command_name" => {
                let mut c = node.walk();
                let inner: Vec<Node> = node.named_children(&mut c).collect();
                match inner.as_slice() {
                    [one] => self.word(*one),
                    _ => Word::unknown(self.text(node), true),
                }
            }
            _ => Word::unknown(self.text(node), true),
        }
    }

    fn dq_string(&self, node: Node) -> Word {
        let mut out = Word::default();
        let start = node.start_byte();
        let end = node.end_byte();
        // Skip the opening and closing quotes.
        let mut pos = if self.src[start..end].starts_with('"') { start + 1 } else { start };
        let close = if end > pos && self.src[..end].ends_with('"') { end - 1 } else { end };
        let mut c = node.walk();
        for ch in node.named_children(&mut c) {
            if ch.kind() == "string_content" {
                continue;
            }
            if ch.start_byte() > pos {
                out.text.push_str(&dq_unescape(&self.src[pos..ch.start_byte()]));
            }
            let w = match ch.kind() {
                "simple_expansion" | "expansion" => self.expansion(ch, true),
                "command_substitution" => self.substitution(ch, true),
                _ => Word::unknown(self.text(ch), false),
            };
            out.append(w);
            pos = ch.end_byte().max(pos);
        }
        if close > pos {
            out.append(Word::literal(&dq_unescape(&self.src[pos..close])));
        }
        out
    }

    /// The words of `$P` when that is the command and its value has several (`P=".venv/bin/python -I x.py"; $P a`).
    fn split_words(&self, name: Node) -> Option<Vec<Word>> {
        let one = (name.named_child_count() == 1).then(|| name.named_child(0)).flatten().filter(|n| n.kind() == "simple_expansion")?;
        self.vars.words(self.text(one).trim_start_matches('$')).map(|w| w.map(Word::literal).collect())
    }

    /// `$(…)`: `$(command -v NAME)` is the path of `NAME` (or nothing), any other is unknown.
    fn substitution(&self, node: Node, quoted: bool) -> Word {
        let text = self.text(node);
        let words: Vec<&str> = text.trim_start_matches("$(").trim_end_matches(')').split_whitespace().collect();
        let name = match words.strip_suffix(&["2>/dev/null"]).unwrap_or(&words) {
            ["command", "-v", n] | ["which", n] | ["type", "-P", n] => *n,
            _ => "",
        };
        if !name.is_empty() && !name.starts_with('-') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)) {
            return Word::program(text, name, !quoted);
        }
        Word::unknown(text, !quoted)
    }

    /// `$HOME`/`${HOME}`/`$TMPDIR` and variables whose value is certain resolve to it; everything else is dynamic.
    fn expansion(&self, node: Node, quoted: bool) -> Word {
        let t = self.text(node);
        let var = t.trim_start_matches('$').trim_start_matches('{').trim_end_matches('}');
        // zsh reads `$X:h` as "the directory of X" and `$X[1]` as its first character, bash does not.
        let mut after = self.src[node.end_byte()..].chars();
        let suffix = match (t.starts_with("${"), after.next()) {
            (false, Some('[')) => true,
            (false, Some(':')) => after.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '&' || c == '#'),
            _ => false,
        };
        if !suffix
            && let Some(v) = self.vars.get(var, quoted)
        {
            return v;
        }
        if matches!(var, "HOME" | "TMPDIR")
            && let Some(v) = std::env::var_os(var)
        {
            return Word::literal(&v.to_string_lossy());
        }
        // `"$@"` and `"${a[@]}"` are several words even in quotes.
        Word::unknown(t, !quoted || t.contains('@'))
    }
}

/// The command that a redirect behind `node` belongs to: the grammar hangs it on all of `a | b >f`.
fn last_command(mut node: Node) -> Option<Node> {
    while matches!(node.kind(), "pipeline" | "list" | "negated_command") {
        node = node.named_child(node.named_child_count().checked_sub(1)?)?;
    }
    (node.kind() == "command").then_some(node)
}

/// Is this command a stage of a pipeline behind the first?
fn is_stage(mut node: Node) -> bool {
    while let Some(p) = node.parent() {
        match p.kind() {
            "pipeline" => return p.named_child(0) != Some(node),
            "redirected_statement" | "negated_command" => node = p,
            _ => return false,
        }
    }
    false
}

/// The parts of `a && b || c` in order, each with whether `||` stands before it.
fn flatten_list<'t>(node: Node<'t>, out: &mut Vec<(Node<'t>, bool)>) {
    let mut or = false;
    let mut c = node.walk();
    for (i, ch) in node.children(&mut c).enumerate() {
        match ch.kind() {
            "||" => or = true,
            "&&" => or = false,
            "list" if i == 0 => flatten_list(ch, out),
            _ if ch.is_named() => out.push((ch, or)),
            _ => {}
        }
    }
}

enum EnvUnwrap {
    Inner(usize),
    Handled,
    None,
}

fn build_cmd(
    words: Vec<Word>,
    redirects: Vec<Redirect>,
    env: Vec<(String, String)>,
    frame: &Frame,
    source: String,
    appended: bool,
) -> SimpleCommand {
    let program = words.first().map(|w| w.text.clone()).unwrap_or_default();
    let name = words.first().and_then(Word::program_name);
    let mut argv: Vec<String> = Vec::with_capacity(words.len());
    let mut dynamic = Vec::with_capacity(words.len());
    let mut names = Vec::with_capacity(words.len());
    for (i, w) in words.into_iter().enumerate() {
        let d = !w.is_static();
        names.push(w.name().map(str::to_string));
        argv.push(match (i, &name) {
            (0, Some(name)) => name.clone(),
            (0, None) if !d => basename(&w.text).to_string(),
            _ => w.text,
        });
        dynamic.push(d);
    }
    SimpleCommand {
        argv,
        dynamic,
        names,
        program,
        // Deeper in a stage, the pipe belongs to what is around the command, and its own redirect replaces it.
        stdin_piped: frame.stdin_piped && (frame.is_stage || !redirects.iter().any(Redirect::is_stdin)),
        redirects,
        env,
        via: frame.via.clone(),
        appended_args: appended,
        unsure_program: frame.unsure_program,
        opaque: None,
        source: source.trim().to_string(),
    }
}

/// How many programs may start each other in one command.
const MAX_WRAPPERS: usize = 40;

const EVALUATED: &str = "the shell runs a command in a text that it reads as a number or a name";

/// Does the shell run a command when it reads this text as a number or the name of a variable (`a[$(id)]`)?
fn runs_as_number(text: &str) -> bool {
    text.match_indices('[').filter(|(i, _)| text[..*i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')).any(|(i, _)| {
        let mut depth = 0;
        let end = text[i..].char_indices().find(|(_, c)| {
            depth += (*c == '[') as i32 - (*c == ']') as i32;
            depth == 0
        });
        let index = &text[i..end.map_or(text.len(), |(e, _)| i + e)];
        index.contains("$(") || index.contains('`')
    })
}

/// The texts in single quotes below `node`.
fn quoted_texts<'s>(node: Node, src: &'s str, out: &mut Vec<&'s str>) {
    if matches!(node.kind(), "raw_string" | "ansi_c_string") {
        out.push(&src[node.byte_range()]);
    }
    let mut c = node.walk();
    for ch in node.named_children(&mut c).filter(|ch| !matches!(ch.kind(), "command_substitution" | "process_substitution")) {
        quoted_texts(ch, src, out);
    }
}

/// Skip leading options of a wrapper. Returns the index (into `rest`) of the
/// first non-option word, or `None` if there is none.
pub(crate) fn skip_opts(rest: &[Word], with_arg: &[&str], long_with_arg: &[&str]) -> Option<usize> {
    let mut i = 0;
    while i < rest.len() {
        let t = rest[i].text.as_str();
        if t == "--" {
            i += 1;
            break;
        }
        if t.starts_with('-') && t.len() > 1 {
            if with_arg.contains(&t) || long_with_arg.contains(&t) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        break;
    }
    if i < rest.len() { Some(i) } else { None }
}

/// Returns (index into `rest` of the command xargs runs, replace-string).
fn xargs_inner(rest: &[Word]) -> (Option<usize>, Option<String>) {
    let mut replace = None;
    let mut i = 0;
    while i < rest.len() {
        let t = rest[i].text.as_str();
        if t == "--" {
            i += 1;
            break;
        }
        if !t.starts_with('-') || t.len() == 1 {
            break;
        }
        match t {
            "-I" | "-J" => {
                replace = rest.get(i + 1).map(|w| w.text.clone());
                i += 2;
            }
            "-L" | "-n" | "-P" | "-s" | "-d" | "-E" | "-a" | "-R" | "-S" | "--max-args" | "--max-procs"
            | "--delimiter" | "--arg-file" | "--max-lines" | "--max-chars" | "--eof" => i += 2,
            _ => {
                if let Some(r) = t.strip_prefix("-I").or_else(|| t.strip_prefix("-J")) {
                    replace = Some(r.to_string());
                } else if t == "-i" || t == "--replace" {
                    replace = Some("{}".into());
                } else if let Some(r) = t.strip_prefix("--replace=").or_else(|| t.strip_prefix("-i")) {
                    replace = Some(r.to_string());
                }
                i += 1;
            }
        }
    }
    if i < rest.len() { (Some(i), replace) } else { (None, replace) }
}

/// Basename of a program path: `/bin/rm` → `rm`, `./x/y` → `y`.
pub fn basename(s: &str) -> &str {
    let t = s.trim_end_matches('/');
    match t.rfind('/') {
        Some(i) => &t[i + 1..],
        None => t,
    }
}

fn unquoted_word(raw: &str) -> Word {
    let mut out = Word::default();
    let mut chars = raw.chars().peekable();
    let mut first = true;
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('\n') => {}
                Some(n) => out.text.push(n),
                None => {}
            },
            '*' | '?' | '[' | '{' | '}' => {
                out.glob = true;
                out.text.push(c);
            }
            '~' if first => {
                // `~` or `~/…` → $HOME; `~user` is dynamic.
                match chars.peek() {
                    None | Some('/') => match std::env::var_os("HOME") {
                        Some(h) => out.text.push_str(&h.to_string_lossy()),
                        None => {
                            out.dynamic = true;
                            out.text.push('~');
                        }
                    },
                    _ => {
                        // `~user/…` → that user's home (bash expands known users);
                        // `~+`, `~-`, unknown users → dynamic.
                        let mut name = String::new();
                        while let Some(&n) = chars.peek() {
                            if n.is_ascii_alphanumeric() || matches!(n, '_' | '-' | '.') {
                                name.push(n);
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        let at_end = matches!(chars.peek(), None | Some('/'));
                        match crate::pathutil::home_of(&name).filter(|_| at_end) {
                            Some(h) => out.text.push_str(&h.to_string_lossy()),
                            None => {
                                out.dynamic = true;
                                out.text.push('~');
                                out.text.push_str(&name);
                            }
                        }
                    }
                }
            }
            _ => out.text.push(c),
        }
        first = false;
    }
    out
}

fn dq_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some('$') | Some('`') | Some('"') | Some('\\') => out.push(chars.next().unwrap()),
                Some('\n') => {
                    chars.next();
                }
                _ => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn ansi_c_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c != '\\' || i + 1 >= b.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let n = b[i + 1];
        i += 2;
        match n {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'e' | 'E' => out.push('\x1b'),
            'f' => out.push('\x0c'),
            'v' => out.push('\x0b'),
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            '?' => out.push('?'),
            'x' => {
                let mut v = 0u32;
                let mut k = 0;
                while k < 2 && i < b.len() && b[i].is_ascii_hexdigit() {
                    v = v * 16 + b[i].to_digit(16).unwrap();
                    i += 1;
                    k += 1;
                }
                out.push(char::from_u32(v).unwrap_or('?'));
            }
            '0'..='7' => {
                let mut v = n.to_digit(8).unwrap();
                let mut k = 1;
                while k < 3 && i < b.len() && ('0'..='7').contains(&b[i]) {
                    v = v * 8 + b[i].to_digit(8).unwrap();
                    i += 1;
                    k += 1;
                }
                out.push(char::from_u32(v).unwrap_or('?'));
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    out
}

/// Quote a word for re-parsing as shell source.
fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(cmd: &str) -> Vec<String> {
        parse(cmd).into_iter().map(|c| c.argv[0].clone()).collect()
    }

    #[test]
    fn pipelines_lists_subshells() {
        assert_eq!(names("ls | grep x && (cd a; pwd) || echo no"), ["ls", "grep", "cd", "pwd", "echo"]);
        assert_eq!(names("{ a; b; } > /dev/null"), ["a", "b"]);
        assert_eq!(names("if test -f x; then cat x; else touch x; fi"), ["test", "cat", "touch"]);
        assert_eq!(names("for f in *.rs; do wc -l $f; done"), ["wc"]);
        assert_eq!(names("while true; do sleep 1; done"), ["true", "sleep"]);
        assert_eq!(names("f() { rm x; }; f"), ["rm", "f"]);
        assert_eq!(names("! grep -q x y"), ["grep"]);
    }

    #[test]
    fn substitutions() {
        assert_eq!(names("echo $(whoami) `date` <(ls)"), ["whoami", "date", "ls", "echo"]);
        // Bare assignments become `:` no-ops carrying the assignment (so the
        // policy can see `PATH=…`), declarations keep their keyword.
        assert_eq!(names("X=$(rm a) Y=2"), ["rm", ":", ":"]);
        assert_eq!(names("export A=$(pwd)"), ["pwd", "export"]);
        assert_eq!(parse("export PATH=./bin")[0].argv, ["export", "PATH=./bin"]);
        assert_eq!(parse("PATH=./bin")[0].env, [("PATH".to_string(), "./bin".to_string())]);
        assert_eq!(names("echo \"$(rm a)\""), ["rm", "echo"]);
    }

    #[test]
    fn basename_and_quotes() {
        let c = &parse("/bin/rm -rf x")[0];
        assert_eq!(c.argv, ["rm", "-rf", "x"]);
        assert_eq!(c.program, "/bin/rm");
        assert_eq!(names("\\rm x"), ["rm"]);
        assert_eq!(names("r''m x"), ["rm"]);
        assert_eq!(names("\"rm\" x"), ["rm"]);
        assert_eq!(names("$'\\x72m' x"), ["rm"]);
        let c = &parse("echo 'a b' \"c\\\"d\" e\\ f")[0];
        assert_eq!(c.argv, ["echo", "a b", "c\"d", "e f"]);
    }

    #[test]
    fn dynamic_names_are_opaque() {
        for cmd in ["$X foo", "$(echo rm) x", "\"$@\"", "${CC:-cc} a.c", "r* x", "{rm,x} y"] {
            let cs = parse(cmd);
            assert!(cs.iter().any(|c| c.opaque.is_some()), "{cmd}: {cs:?}");
        }
    }

    #[test]
    fn shell_c_recursion() {
        assert_eq!(names("bash -c 'rm x; ls'"), ["rm", "ls"]);
        assert_eq!(names("sh -lc \"echo hi | zsh -c 'kill 1'\""), ["echo", "kill"]);
        let cs = parse("bash -c \"$CMD\"");
        assert!(cs[0].opaque.is_some());
        assert_eq!(names("bash <<EOF\nrm -rf x\nEOF"), ["rm"]);
        assert_eq!(names("sh <<< 'shutdown now'"), ["shutdown"]);
        assert_eq!(names("eval 'rm x'"), ["rm"]);
        assert_eq!(names("trap 'rm x' EXIT"), ["rm", "trap"]);
        let cs = parse("bash script.sh");
        assert_eq!(cs[0].argv, ["bash", "script.sh"]);
    }

    #[test]
    fn wrappers() {
        assert_eq!(names("env FOO=1 rm x"), ["rm"]);
        assert_eq!(names("env -i -u X rm x"), ["rm"]);
        assert_eq!(names("env -S 'rm -rf x'"), ["rm"]);
        assert_eq!(names("nohup kill 1"), ["kill"]);
        assert_eq!(names("time nice -n 5 cargo build"), ["cargo"]);
        assert_eq!(names("command rm x"), ["rm"]);
        assert_eq!(names("command -v rm"), ["command"]);
        assert_eq!(names("exec rm x"), ["rm"]);
        assert_eq!(names("timeout -s KILL 10 rm x"), ["rm"]);
        assert_eq!(names("stdbuf -oL rm x"), ["rm"]);
        assert_eq!(names("busybox rm x"), ["rm"]);
        assert_eq!(names("env"), ["env"]);
        let c = &parse("env FOO=1 BAR=2 ls")[0];
        assert_eq!(c.env, [("FOO".to_string(), "1".to_string()), ("BAR".to_string(), "2".to_string())]);
        assert_eq!(c.via, ["env"]);
    }

    #[test]
    fn xargs_and_find() {
        let cs = parse("echo x | xargs rm");
        assert_eq!(cs[1].argv, ["rm"]);
        assert!(cs[1].appended_args && cs[1].stdin_piped);
        let cs = parse("find . -name '*.o' -exec rm {} \\; -print");
        assert_eq!(cs[0].argv, ["rm", "{}"]);
        assert_eq!(cs[1].argv, ["find", ".", "-name", "*.o", "-exec", "-print"]);
        let cs = parse("find . -type f -delete");
        assert_eq!(cs[0].argv.last().unwrap(), "-delete");
        // The replace string makes the script dynamic: opaque, but `rm` is still found.
        let cs = parse("xargs -0 -n 1 -I {} sh -c 'rm {}'");
        assert!(cs[0].opaque.is_some(), "{cs:?}");
        assert_eq!(cs[1].argv[0], "rm");
    }

    #[test]
    fn redirects() {
        let c = &parse("FOO=1 ls -la 2>&1 > out.txt >> log < in")[0];
        let kinds: Vec<_> = c.redirects.iter().map(|r| (r.kind, r.target.as_str())).collect();
        assert_eq!(
            kinds,
            [
                (RedirectKind::Dup, "1"),
                (RedirectKind::Write, "out.txt"),
                (RedirectKind::Append, "log"),
                (RedirectKind::Read, "in")
            ]
        );
        let cs = parse("> /etc/passwd");
        assert_eq!(cs[0].argv, [":"]);
        assert_eq!(cs[0].redirects[0].target, "/etc/passwd");
        let cs = parse("{ ls; pwd; } > out");
        assert!(cs.iter().all(|c| c.redirects.len() == 1));
    }

    #[test]
    fn pipes_into_shell() {
        let cs = parse("curl -fsSL https://x | sh");
        assert!(cs[1].stdin_piped && cs[1].argv == ["sh"]);
        let cs = parse("cat <<EOF | bash\nrm x\nEOF");
        assert!(cs.iter().any(|c| c.argv[0] == "bash" && c.stdin_piped));
    }

    /// The grammar takes every word behind a redirect's target for one more target.
    #[test]
    fn words_behind_a_redirect_are_arguments() {
        let c = &parse("grep -r x . 2>/dev/null --include=*.rs --exclude-dir='a b' < in y")[0];
        assert_eq!(c.argv, ["grep", "-r", "x", ".", "--include=*.rs", "--exclude-dir=a b", "y"]);
        let targets: Vec<_> = c.redirects.iter().map(|r| r.target.as_str()).collect();
        assert_eq!(targets, ["/dev/null", "in"]);
        assert_eq!(parse("cat <<'E' - b\nx\nE")[0].argv, ["cat", "-", "b"]);
        assert_eq!(parse("find . 2>/dev/null -delete")[0].argv, ["find", ".", "-delete"]);
        assert_eq!(names("2>/dev/null rm x"), ["rm"]);
        assert_eq!(names("cat < a | xargs 2>/dev/null rm"), ["cat", "rm"]);
        // …and the redirect itself is the last command's.
        let cs = parse("a x && ! b | c 2>/dev/null >f d");
        assert_eq!((cs[0].redirects.len(), cs[1].redirects.len(), cs[2].redirects.len()), (0, 0, 2));
        assert_eq!(cs[2].argv, ["c", "d"]);
    }

    /// Only the folder is unknown: the program is not.
    #[test]
    fn a_program_in_an_unknown_folder_has_its_name() {
        for (cmd, name) in [
            ("\"$D/bin/python\" x.py", "python"),
            ("\"$D\"/bin/python x.py", "python"),
            ("\"$(pwd)/.venv/bin/python\" x.py", "python"),
            ("\"$D/rm\" x", "rm"),
            ("\"$(command -v python3)\" x.py", "python3"),
            ("\"$(which rm 2>/dev/null)\" x", "rm"),
            // …through variables as well
            ("PY=\"$D/bin/python\"; \"$PY\" x.py", "python"),
            ("A=\"$D/bin\"; PY=\"$A/python\"; \"$PY\" x.py", "python"),
            ("CH=$(command -v chrome-headless-shell); \"$CH\" --headless", "chrome-headless-shell"),
            // an assignment that may not have run: that program or none
            ("cd d && PY=/w/python; \"$PY\" x.py", "python"),
            ("[ -x a ] || V=\"$D/python\"; \"$V\" x.py", "python"),
            ("cd d && X=rm; \"$X\" y", "rm"),
            ("CH=\"$(command -v rm)\" && \"$CH\" x", "rm"),
            // the harness's own variables
            ("\"$CHROME_PATH\" --headless", "chrome-headless-shell"),
            ("env A=1 \"${D}/rm\" x", "rm"),
        ] {
            let c = parse(cmd).pop().unwrap();
            assert!(c.name() == name && c.opaque.is_none() && c.arg_is_dynamic(0), "{cmd}: {c:?}");
        }
        // Unquoted, `$D` may bring words of its own (`D='rm x '`), as `"$@"` does; and a name may be unknown itself.
        for cmd in ["cd d && X=ls; $X rm y", "cd d && X=ls; X=rm; \"$X\" y", "P=\"a 'b c'\"; $P d", "P='a *'; $P d", "\"$(command -v python)x\" a", "\"x$(command -v python)\" a", "$(command -v python) a", "\"$(command -v $N)\" a", "$D/bin/python x.py", "\"$@/python\" x", "\"${a[@]}/ls\"", "\"$D/$N\" x", "\"$D/\"", "\"$D/..\"", "\"$D/py\"* x", "\"$D\" x", "PY=\"$D/python\"; $PY x", "PY=\"$D/python\"; read PY; \"$PY\" x", "CHROME_PATH=x; . ./f; \"$CHROME_PATH\"", ". ./f; \"$CHROME_PATH\"", "find . -exec {}/ls \\;"] {
            assert!(parse(cmd).iter().any(|c| c.opaque.is_some()), "{cmd}: {:?}", parse(cmd));
        }
        assert_eq!(names("\"$B/bash\" -c 'rm x'"), ["rm"]);
        // A value of several words is those words.
        assert_eq!(parse("P='.venv/bin/python -I x.py'; $P a").pop().unwrap().argv, ["python", "-I", "x.py", "a"]);
        assert_eq!(parse("P='rm -rf'; $P a").pop().unwrap().argv, ["rm", "-rf", "a"]);
    }

    /// Texts that bash accepts are no syntax errors, and their commands are found.
    #[test]
    fn what_bash_accepts_is_no_error() {
        for (cmd, expected) in [
            ("( a ) & b & wait", "a b wait"),
            ("cat > x <<'E'\ny\nE\n( a ) & b & wait", "cat a b wait"),
            ("((a x; b) & c >/dev/null & wait)", "a b c wait"),
            ("echo \"$((a); b)\"", "a b echo"),
            ("X=1 2>/dev/null; a", ": a"),
            ("a & b <<E &\nx\nE\nwait", "a b wait"),
            ("a <<A <<'B'\n1\nA\n2\nB\nb", "a b"),
            ("while read -r l; do a \"$l\"; done <<'E' | b\n1\nE\nc", "read a b c"),
            ("f() { a <<'E'; }\nx\nE\nf", "a f"),
            ("for ((i=0;i<3;i++)); do a; done; echo $((1<<2)) $(( (1+2)*3 ))", "a echo echo"),
            ("case $x in a|b) c;; (d) e ;; *) f;; esac", "c e f"),
            ("a |& b; c &> f; d >| g", "a b c d"),
            ("time ( a; b )", "a b time"),
            ("if ! a; then { b; } 2>&1 | c; fi", "a b c"),
        ] {
            let p = parse_full(cmd);
            let expected: Vec<&str> = expected.split(' ').filter(|e| *e != "echo").collect();
            let found: Vec<&str> = p.commands.iter().map(|c| c.name()).filter(|n| !matches!(*n, "echo") && (*n != ":" || cmd.starts_with("X="))).collect();
            assert!(!p.syntax_error, "{cmd}: {:?}", p.commands);
            assert_eq!(found, expected, "{cmd}");
        }
        assert_eq!(names("((a; rm x) & b)"), ["a", "rm", "b"]);
    }

    #[test]
    fn syntax_errors() {
        assert!(parse_full("echo \"unterminated").syntax_error);
        assert!(parse_full("ls |").syntax_error);
        assert!(!parse_full("ls | wc -l").syntax_error);
    }
}
