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
//! `$NAME` is read as its value where only one value is possible (`crate::vars`).
//! Anything else that cannot be resolved statically (a dynamic command name such as
//! `$X` or `$(echo rm)`, a dynamic `-c` script, recursion too deep) is emitted
//! as a command with [`SimpleCommand::opaque`] set, so the policy can refuse to
//! auto-allow it.

use crate::vars::Vars;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use tree_sitter::{Node, Parser};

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

/// One command that would be executed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleCommand {
    /// Unquoted words. `argv[0]` is the basename of the program (`/bin/rm` → `rm`).
    pub argv: Vec<String>,
    /// Parallel to `argv`: the word contains an unresolvable expansion, glob,
    /// brace expansion or a runtime placeholder (`{}` of `find -exec`/`xargs -I`).
    pub dynamic: Vec<bool>,
    /// `argv[0]` exactly as resolved, before basename normalization.
    pub program: String,
    pub redirects: Vec<Redirect>,
    /// `FOO=bar cmd` and `env FOO=bar cmd` assignments.
    pub env: Vec<(String, String)>,
    /// Wrappers this command was found inside, outermost first
    /// (e.g. `["xargs"]`, `["sh -c"]`, `["env", "nohup"]`).
    pub via: Vec<String>,
    /// Standard input comes from a pipe (`… | cmd`).
    pub stdin_piped: bool,
    /// More arguments are appended at runtime (`xargs cmd`, `find -exec cmd {} +`).
    pub appended_args: bool,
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
}

/// Extract the simple commands of a shell command line.
pub fn parse(command: &str) -> Vec<SimpleCommand> {
    parse_full(command).commands
}

/// Like [`parse`], but also reports syntax errors and defined functions.
pub fn parse_full(command: &str) -> Parsed {
    let mut out = Parsed::default();
    if parse_into(command, 0, &Frame { values: true, ..Frame::default() }, &mut out) {
        // Something in it may change variables unseen: no value is certain.
        out = Parsed::default();
        parse_into(command, 0, &Frame::default(), &mut out);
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
struct Frame {
    stdin_piped: bool,
    via: Vec<String>,
    /// Read variables whose value is certain.
    values: bool,
}

/// Returns whether a variable that was read as certain may have changed after all.
fn parse_into(src: &str, depth: usize, frame: &Frame, out: &mut Parsed) -> bool {
    if depth > MAX_DEPTH {
        out.commands.push(opaque_cmd(src, frame, "shell nesting too deep"));
        return false;
    }
    // Parsing is re-entrant only across separate calls: collect the tree first.
    let tree = with_parser(|p| {
        p.reset();
        p.parse(src, None)
    });
    let Some(tree) = tree else {
        out.syntax_error = true;
        out.commands.push(opaque_cmd(src, frame, "could not parse"));
        return false;
    };
    let root = tree.root_node();
    if root.has_error() {
        out.syntax_error = true;
    }
    let vars = if frame.values && !root.has_error() { Vars::new(root, src) } else { Vars::default() };
    let start = out.commands.len();
    let mut w = Walker { src, depth, out, vars, in_redirect: 0, whole: Cell::new(false), unsure: false };
    w.visit(root, frame);
    w.unsure || w.vars.unsure(&w.out.commands[start..])
}

fn opaque_cmd(src: &str, frame: &Frame, reason: &str) -> SimpleCommand {
    let text = src.trim().to_string();
    SimpleCommand {
        argv: vec![text.clone()],
        dynamic: vec![true],
        program: text.clone(),
        redirects: vec![],
        env: vec![],
        via: frame.via.clone(),
        stdin_piped: frame.stdin_piped,
        appended_args: false,
        opaque: Some(reason.to_string()),
        source: text,
    }
}

/// A resolved shell word.
#[derive(Clone, Debug, Default)]
struct Word {
    text: String,
    /// Contains an unresolvable expansion.
    dynamic: bool,
    /// Contains an unquoted glob or brace expansion.
    glob: bool,
    /// Is (or contains) a process substitution `<(…)`.
    procsub: bool,
}

impl Word {
    fn literal(s: &str) -> Self {
        Word { text: s.to_string(), ..Default::default() }
    }
    fn is_static(&self) -> bool {
        !self.dynamic && !self.glob && !self.procsub
    }
}

struct Walker<'s, 'o> {
    src: &'s str,
    depth: usize,
    out: &'o mut Parsed,
    vars: Vars,
    /// Inside a redirect (which holds the rest of the line after a here-doc): assignments there are not followed.
    in_redirect: usize,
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
        if let (Some(n), Some(v), Some(export), 0) = (name, value, follow, self.in_redirect)
            && word.is_static()
            && &self.src[n.end_byte()..v.start_byte()] == "="
        {
            let n = self.text(n).to_string();
            self.vars.assign(&n, &word.text, export);
        }
        (name.map(|n| self.text(n).to_string()).unwrap_or_default(), word)
    }

    fn visit_node(&mut self, node: Node, frame: &Frame) {
        if node.is_error() || node.is_missing() {
            self.out.syntax_error = true;
        }
        match node.kind() {
            "comment" => {}
            "command" => self.visit_command(node, frame, Vec::new()),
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
                // Runs in a fresh context: stdin is not the pipeline's.
                let f = Frame { stdin_piped: false, ..frame.clone() };
                self.visit_children(node, &f);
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
                    self.out.commands.push(cmd);
                }
            }
            "variable_assignment" => {
                // A bare `NAME=value` statement: a no-op carrying the assignment.
                self.visit_children(node, frame);
                let (name, value) = self.assigned(node, Some(false));
                let mut cmd = self.make_cmd(vec![Word::literal(":")], node, frame);
                cmd.env = vec![(name, value.text)];
                self.out.commands.push(cmd);
            }
            "file_redirect" | "herestring_redirect" | "heredoc_redirect" => {
                // A redirect without a command (`> file`): emit a no-op carrying it.
                let mut redirs = Vec::new();
                self.collect_redirect(node, frame, &mut redirs);
                if !redirs.is_empty() {
                    let mut cmd = self.make_cmd(vec![Word::literal(":")], node, frame);
                    cmd.redirects = redirs;
                    self.out.commands.push(cmd);
                }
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
        let mut redirs = Vec::new();
        let mut c = node.walk();
        let children: Vec<Node> = node.named_children(&mut c).collect();
        for ch in &children {
            if Some(*ch) == body {
                continue;
            }
            if ch.kind().ends_with("redirect") {
                self.collect_redirect(*ch, frame, &mut redirs);
            } else {
                self.visit(*ch, frame);
            }
        }
        match body {
            Some(b) if b.kind() == "command" => self.visit_command(b, frame, redirs),
            Some(b) => {
                let start = self.out.commands.len();
                self.visit(b, frame);
                if self.out.commands.len() == start && !redirs.is_empty() {
                    let mut cmd = self.make_cmd(vec![Word::literal(":")], node, frame);
                    cmd.redirects = redirs;
                    self.out.commands.push(cmd);
                } else {
                    for cmd in &mut self.out.commands[start..] {
                        cmd.redirects.extend(redirs.iter().cloned());
                    }
                }
            }
            None => {
                if !redirs.is_empty() {
                    let mut cmd = self.make_cmd(vec![Word::literal(":")], node, frame);
                    cmd.redirects = redirs;
                    self.out.commands.push(cmd);
                }
            }
        }
    }

    /// Parse one redirect node into `out`, visiting any commands nested in it.
    fn collect_redirect(&mut self, node: Node, frame: &Frame, out: &mut Vec<Redirect>) {
        self.in_redirect += 1;
        self.collect_redirect_node(node, frame, out);
        self.in_redirect -= 1;
    }

    fn collect_redirect_node(&mut self, node: Node, frame: &Frame, out: &mut Vec<Redirect>) {
        match node.kind() {
            "file_redirect" => {
                let mut fd = None;
                let mut op = String::new();
                let mut dest: Option<Word> = None;
                let mut c = node.walk();
                for (i, ch) in node.children(&mut c).enumerate() {
                    let field = node.field_name_for_child(i as u32);
                    if field == Some("descriptor") {
                        fd = self.text(ch).parse().ok();
                    } else if field == Some("destination") {
                        self.visit(ch, frame); // substitutions in the target
                        let w = self.word(ch);
                        dest = Some(match dest {
                            Some(mut d) => {
                                d.text.push_str(&w.text);
                                d.dynamic |= w.dynamic;
                                d.glob |= w.glob;
                                d
                            }
                            None => w,
                        });
                    } else if !ch.is_named() {
                        op.push_str(ch.kind());
                    }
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
                        let w = self.word(ch);
                        word.text.push_str(&w.text);
                        word.dynamic |= w.dynamic;
                    }
                }
                out.push(Redirect { fd, kind: RedirectKind::Herestring, target: word.text, dynamic: word.dynamic });
            }
            "heredoc_redirect" => {
                let mut fd = None;
                let mut body = String::new();
                let mut dynamic = false;
                let mut quoted = false;
                let mut c = node.walk();
                let children: Vec<(Option<&'static str>, Node)> = node
                    .children(&mut c)
                    .enumerate()
                    .map(|(i, ch)| (node.field_name_for_child(i as u32), ch))
                    .collect();
                for (field, ch) in children {
                    match (field, ch.kind()) {
                        (Some("descriptor"), _) => fd = self.text(ch).parse().ok(),
                        (_, "heredoc_start") => {
                            let t = self.text(ch);
                            quoted = t.contains('\'') || t.contains('"') || t.contains('\\');
                        }
                        (_, "heredoc_body") => {
                            body.push_str(self.text(ch));
                            let mut cc = ch.walk();
                            for sub in ch.named_children(&mut cc) {
                                if sub.kind() != "heredoc_content" {
                                    dynamic = true;
                                    if !quoted {
                                        self.visit(sub, frame);
                                    }
                                }
                            }
                        }
                        (_, "pipeline") => self.visit_pipeline(ch, frame, true),
                        (_, k) if k.ends_with("redirect") => self.collect_redirect(ch, frame, out),
                        (_, "heredoc_end") => {}
                        _ if ch.is_named() => self.visit(ch, frame),
                        _ => {}
                    }
                }
                out.push(Redirect {
                    fd,
                    kind: RedirectKind::Heredoc,
                    target: body,
                    dynamic: dynamic && !quoted,
                });
            }
            _ => self.visit(node, frame),
        }
    }

    fn visit_command(&mut self, node: Node, frame: &Frame, mut redirs: Vec<Redirect>) {
        let mut words: Vec<Word> = Vec::new();
        let mut env: Vec<(String, String)> = Vec::new();
        let mut c = node.walk();
        let children: Vec<(Option<&'static str>, Node)> = node
            .children(&mut c)
            .enumerate()
            .map(|(i, ch)| (node.field_name_for_child(i as u32), ch))
            .collect();
        for (field, ch) in children {
            match (field, ch.kind()) {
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
                (Some("redirect"), _) => self.collect_redirect(ch, frame, &mut redirs),
                (_, "variable_assignment") => {
                    self.visit_children(ch, frame);
                    let (name, value) = self.assigned(ch, None); // for this command only
                    env.push((name, value.text));
                }
                (_, k) if k.ends_with("redirect") => self.collect_redirect(ch, frame, &mut redirs),
                _ if ch.is_named() => self.visit(ch, frame),
                _ => {}
            }
        }
        if words.is_empty() {
            if !redirs.is_empty() {
                let mut cmd = self.make_cmd(vec![Word::literal(":")], node, frame);
                cmd.redirects = redirs;
                cmd.env = env;
                self.out.commands.push(cmd);
            }
            return;
        }
        let source = self.text(node).to_string();
        self.emit(words, redirs, env, frame.clone(), source, false);
    }

    fn make_cmd(&self, words: Vec<Word>, node: Node, frame: &Frame) -> SimpleCommand {
        build_cmd(words, Vec::new(), Vec::new(), frame, self.text(node).to_string(), false)
    }

    /// Unwrap wrappers / recurse into nested scripts, then push the command.
    fn emit(
        &mut self,
        mut words: Vec<Word>,
        redirs: Vec<Redirect>,
        mut env: Vec<(String, String)>,
        mut frame: Frame,
        source: String,
        mut appended: bool,
    ) {
        loop {
            if words.is_empty() {
                return;
            }
            let w0 = &words[0];
            if !w0.is_static() {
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
            }
            let name = basename(&w0.text).to_string();
            let rest = &words[1..];
            // Index (into `words`) where the wrapped command starts, if any.
            let inner: Option<usize> = match name.as_str() {
                "nohup" | "builtin" | "nocorrect" | "noglob" | "chronic" | "unbuffer" | "busybox"
                | "toybox" | "rlwrap" => skip_opts(rest, &[], &[]).map(|i| i + 1),
                "setsid" => skip_opts(rest, &[], &[]).map(|i| i + 1),
                "nice" => skip_opts(rest, &["-n"], &["--adjustment"]).map(|i| i + 1),
                "time" => skip_opts(rest, &["-o", "-f"], &["--output", "--format"]).map(|i| i + 1),
                "stdbuf" => skip_opts(rest, &["-i", "-o", "-e"], &["--input", "--output", "--error"]).map(|i| i + 1),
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
                "env" => {
                    match self.unwrap_env(&words, &mut env, &frame, &redirs, &source) {
                        EnvUnwrap::Inner(i) => Some(i),
                        EnvUnwrap::Handled => return,
                        EnvUnwrap::None => None,
                    }
                }
                "xargs" => {
                    let (idx, replace) = xargs_inner(rest);
                    match idx {
                        Some(i) => {
                            let i = i + 1;
                            if let Some(r) = replace {
                                for w in &mut words[i..] {
                                    if w.text.contains(&r) {
                                        w.dynamic = true;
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
                "find" => {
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
                    self.out.commands.push(cmd);
                    return;
                }
            }
        }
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
        self.unsure |= parse_into(script, self.depth + 1, &f, self.out);
    }

    fn unwrap_env(
        &mut self,
        words: &[Word],
        env: &mut Vec<(String, String)>,
        frame: &Frame,
        _redirs: &[Redirect],
        _source: &str,
    ) -> EnvUnwrap {
        let mut i = 1;
        while i < words.len() {
            let t = words[i].text.as_str();
            if t == "--" {
                i += 1;
                break;
            }
            if t == "-S" || t == "--split-string" || t.starts_with("--split-string=") || (t.starts_with("-S") && t.len() > 2) {
                // `env -S 'cmd args'` splits the string into words: treat as a script.
                let (s, next) = if t == "-S" || t == "--split-string" {
                    match words.get(i + 1) {
                        Some(w) => (w.clone(), i + 2),
                        None => return EnvUnwrap::None,
                    }
                } else if let Some(v) = t.strip_prefix("--split-string=") {
                    (Word { text: v.to_string(), ..words[i].clone() }, i + 1)
                } else {
                    (Word { text: t[2..].to_string(), ..words[i].clone() }, i + 1)
                };
                let rest = &words[next.min(words.len())..];
                let mut script = s.text.clone();
                for w in rest {
                    script.push(' ');
                    script.push_str(&shell_quote(&w.text));
                }
                if s.is_static() && rest.iter().all(Word::is_static) {
                    self.recurse(&script, frame, "env");
                } else {
                    let cmd = build_cmd(words.to_vec(), Vec::new(), env.clone(), frame, _source.to_string(), false);
                    self.opaque_scan(cmd, "env -S with a dynamic string", &script, frame, "env");
                }
                return EnvUnwrap::Handled;
            }
            if matches!(t, "-u" | "-C" | "-P" | "--unset" | "--chdir") {
                i += 2;
                continue;
            }
            if t.starts_with('-') {
                i += 1;
                continue;
            }
            if let Some((k, v)) = t.split_once('=')
                && !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    env.push((k.to_string(), v.to_string()));
                    i += 1;
                    continue;
                }
            break;
        }
        if i < words.len() { EnvUnwrap::Inner(i) } else { EnvUnwrap::None }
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
                if t[1..].contains('c') && t.starts_with('-') {
                    has_c = true;
                }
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
                self.unsure |= parse_into(&s, self.depth + 1, &f, self.out);
                for cmd in &mut self.out.commands[start..] {
                    cmd.redirects.extend(redirs.iter().cloned());
                }
            } else {
                let cmd = build_cmd(words.to_vec(), redirs.to_vec(), env.to_vec(), frame, source.to_string(), false);
                let s = script.text.clone();
                self.opaque_scan(cmd, &format!("{name} -c with a dynamic script"), &s, frame, &via);
            }
            return true;
        }
        if i < words.len() {
            // `bash script.sh …` — leave it for the policy (it cannot see the script).
            return false;
        }
        // The script comes from stdin.
        let stdin_script = redirs
            .iter()
            .rev()
            .find(|r| matches!(r.kind, RedirectKind::Heredoc | RedirectKind::Herestring) && r.fd.is_none_or(|fd| fd == 0));
        if let Some(r) = stdin_script {
            if r.dynamic {
                let cmd = build_cmd(words.to_vec(), redirs.to_vec(), env.to_vec(), frame, source.to_string(), false);
                let body = r.target.clone();
                self.opaque_scan(cmd, &format!("{name} reads a dynamic here-doc script"), &body, frame, &format!("{name} <<"));
            } else {
                let body = r.target.clone();
                let mut f = frame.clone();
                f.stdin_piped = false;
                f.via.push(format!("{name} <<"));
                self.unsure |= parse_into(&body, self.depth + 1, &f, self.out);
            }
            return true;
        }
        false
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
                        w.dynamic = true;
                    }
                }
                kept.push(Word::literal(&flag));
                if !inner.is_empty() {
                    let mut f = frame.clone();
                    f.via.push(format!("find {flag}"));
                    f.stdin_piped = false;
                    self.emit(inner, Vec::new(), env.clone(), f, source.clone(), plus);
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
                    Word { text: self.text(node).to_string(), dynamic: true, ..Default::default() }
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
                    out.text.push_str(&w.text);
                    out.dynamic |= w.dynamic;
                    out.glob |= w.glob;
                    out.procsub |= w.procsub;
                }
                out
            }
            "simple_expansion" | "expansion" => self.expansion(node, self.whole.get()),
            "process_substitution" => Word { text: self.text(node).to_string(), dynamic: true, procsub: true, ..Default::default() },
            "brace_expression" | "extglob_pattern" => Word { text: self.text(node).to_string(), glob: true, ..Default::default() },
            "command_name" => {
                let mut c = node.walk();
                let inner: Vec<Node> = node.named_children(&mut c).collect();
                match inner.as_slice() {
                    [one] => self.word(*one),
                    _ => Word { text: self.text(node).to_string(), dynamic: true, ..Default::default() },
                }
            }
            _ => Word { text: self.text(node).to_string(), dynamic: true, ..Default::default() },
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
                _ => Word { text: self.text(ch).to_string(), dynamic: true, ..Default::default() },
            };
            out.text.push_str(&w.text);
            out.dynamic |= w.dynamic;
            pos = ch.end_byte().max(pos);
        }
        if close > pos {
            out.text.push_str(&dq_unescape(&self.src[pos..close]));
        }
        out
    }

    /// `$HOME`/`${HOME}`/`$TMPDIR` and variables whose value is certain resolve to it; everything else is dynamic.
    fn expansion(&self, node: Node, quoted: bool) -> Word {
        let t = self.text(node);
        let var = t.trim_start_matches('$').trim_start_matches('{').trim_end_matches('}');
        if matches!(var, "HOME" | "TMPDIR")
            && let Some(v) = std::env::var_os(var) {
                return Word::literal(&v.to_string_lossy());
            }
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
            return Word::literal(v);
        }
        Word { text: t.to_string(), dynamic: true, ..Default::default() }
    }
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
    let mut argv: Vec<String> = Vec::with_capacity(words.len());
    let mut dynamic = Vec::with_capacity(words.len());
    for (i, w) in words.into_iter().enumerate() {
        let d = !w.is_static();
        if i == 0 && !d {
            argv.push(basename(&w.text).to_string());
        } else {
            argv.push(w.text);
        }
        dynamic.push(d);
    }
    SimpleCommand {
        argv,
        dynamic,
        program,
        redirects,
        env,
        via: frame.via.clone(),
        stdin_piped: frame.stdin_piped,
        appended_args: appended,
        opaque: None,
        source: source.trim().to_string(),
    }
}

/// Skip leading options of a wrapper. Returns the index (into `rest`) of the
/// first non-option word, or `None` if there is none.
fn skip_opts(rest: &[Word], with_arg: &[&str], long_with_arg: &[&str]) -> Option<usize> {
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

    #[test]
    fn syntax_errors() {
        assert!(parse_full("echo \"unterminated").syntax_error);
        assert!(parse_full("ls |").syntax_error);
        assert!(!parse_full("ls | wc -l").syntax_error);
    }
}
