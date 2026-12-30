//! User rule overrides (`policy.toml`).
//!
//! ```toml
//! [[rule]]
//! match = "docker *"          # glob over the normalized command: argv joined by spaces
//! decision = "ask"            # allow | ask | deny
//! reason = "containers"       # optional
//! modes = ["workspace_write"] # optional: only in these modes
//! unlock = false              # optional: needed for allow/ask to relax a non-critical blocked command
//!
//! [[block]]                   # a block the owner added (autonomy.md §4.1): a hard deny, in every mode
//! match = "git push --force*" # same glob as [[rule]]; a bare word matches the program name
//! instead = "Push normally."  # what the agent is told instead
//!
//! [[block]]                   # the owner's text for a default block (same name = override)
//! match = "rm"
//! instead = "Use delete_file."
//!
//! [defaults]
//! unblocked = ["defaults"]    # non-critical defaults only; critical names here are ignored
//! never_read = ["~/private"]  # folders no agent can read or write, also below a project; needs a restart
//! ```
//!
//! Rules are evaluated per simple command (after wrapper unwrapping, so
//! `env docker ps` matches `docker *`). The first matching rule wins.
//! `*` matches any run of characters, `?` a single one; a trailing ` *` also
//! matches the bare command (`docker *` matches `docker`).

use mlc_protocol::locks::{self, Block, Lock, DEFAULT_LOCKS};
use mlc_protocol::PermissionMode;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleDecision {
    Allow,
    Ask,
    Deny,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    #[serde(rename = "match")]
    pub pattern: String,
    pub decision: RuleDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<Vec<PermissionMode>>,
    #[serde(default)]
    pub unlock: bool,
}

impl Rule {
    pub fn new(pattern: impl Into<String>, decision: RuleDecision) -> Self {
        Rule { pattern: pattern.into(), decision, reason: None, modes: None, unlock: false }
    }

    pub fn matches(&self, line: &str, mode: PermissionMode) -> bool {
        if let Some(modes) = &self.modes
            && !modes.contains(&mode) {
                return false;
            }
        glob_match(&self.pattern, line)
            || self.pattern.strip_suffix(" *").is_some_and(|p| glob_match(p, line))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleSet {
    #[serde(default, rename = "rule")]
    pub rules: Vec<Rule>,
    /// The owner's `[[block]]` tables: their own blocks, and their texts for default blocks.
    #[serde(default, rename = "block", skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
    /// `[defaults]`.
    #[serde(default, skip_serializing_if = "DefaultsTable::is_empty")]
    pub defaults: DefaultsTable,
}

/// The `[defaults]` table of `policy.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultsTable {
    /// Default blocked commands the owner unblocked (non-critical only). A group's first name unblocks the whole
    /// row (`mount` also unblocks `umount`); any other name unblocks just itself.
    #[serde(default)]
    pub unblocked: Vec<String>,
    /// Folders that agents can never read or write, whatever they were granted: full paths, or `~/…`. The daemon closes
    /// them at its start ([`crate::never_read`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub never_read: Vec<String>,
}

impl DefaultsTable {
    pub fn is_empty(&self) -> bool {
        self.unblocked.is_empty() && self.never_read.is_empty()
    }

    /// [`Self::never_read`] as paths. The error is one sentence for the owner: a folder that is meant to be closed must
    /// not stay open because of a slip.
    pub fn closed_folders(&self) -> Result<Vec<PathBuf>, String> {
        let one = |s: &String| {
            let s = s.trim();
            let p = match s.strip_prefix("~/") {
                Some(rest) => crate::pathutil::home().map(|h| h.join(rest)),
                None => Some(PathBuf::from(s)),
            };
            p.map(|p| crate::pathutil::lexical(&p))
                .filter(|p| p.is_absolute() && p != Path::new("/"))
                .ok_or_else(|| format!("`{s}` in [defaults] never_read of policy.toml must be the full path of a folder."))
        };
        self.never_read.iter().map(one).collect()
    }
}

/// A command that is blocked, and what the agent is told instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    /// What is blocked: a program name (`rm`), or the owner's command pattern (`git push --force`).
    pub program: String,
    /// What the agent is told instead (the owner's text when set).
    pub instead: String,
    /// A critical default: never unblockable, no rule relaxes it.
    pub critical: bool,
    /// One of the owner's own blocks (a hard deny no rule relaxes).
    pub custom: bool,
}

impl Blocked {
    /// The one line an agent sees (`mlc_protocol::locks::deny_line`).
    pub fn deny_line(&self) -> String {
        if self.program.contains(char::is_whitespace) || self.program.contains('/') {
            let instead = self.instead.trim();
            if instead.is_empty() {
                format!("`{}` is blocked here.", self.program)
            } else {
                format!("`{}` is blocked here. Instead: {instead}", self.program)
            }
        } else {
            locks::deny_line(&self.program, &self.instead)
        }
    }

    /// No `[[rule]]` can relax it (critical defaults and the owner's own blocks).
    pub fn hard(&self) -> bool {
        self.critical || self.custom
    }
}

/// A pattern without spaces names a program (`osascript`, `docker*`); one with spaces matches a command line.
fn is_bare(pattern: &str) -> bool {
    !pattern.trim().contains(char::is_whitespace)
}

/// Is `name` one of the names in the default table (exactly, as written there or matched by a `*` prefix)?
fn is_default_name(name: &str) -> bool {
    DEFAULT_LOCKS.iter().any(|l| l.names.contains(&name)) || locks::is_default_locked(name)
}

/// Longest `match` and `instead` the editor accepts.
const MAX_PATTERN: usize = 200;
const MAX_INSTEAD: usize = 1000;

#[derive(Debug, thiserror::Error)]
pub enum RulesError {
    #[error("reading {path}: {source}")]
    Io { path: String, source: std::io::Error },
    #[error("invalid policy TOML: {0}")]
    Toml(#[from] toml::de::Error),
}

impl RuleSet {
    pub fn new(rules: Vec<Rule>) -> Self {
        RuleSet { rules, ..Self::default() }
    }

    /// Parse `policy.toml`. Settings that can't take effect (`unlock = true` on a critical command, a critical name in
    /// `[defaults] unblocked`) are ignored and logged as warnings.
    pub fn from_toml_str(s: &str) -> Result<Self, RulesError> {
        let set: RuleSet = toml::from_str(s)?;
        for w in set.warnings() {
            tracing::warn!("policy.toml: {w}");
        }
        Ok(set)
    }

    /// What in this rule set is ignored, in words (`unlock` on critical commands, critical names in `unblocked`).
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for r in &self.rules {
            if r.unlock
                && r.decision != RuleDecision::Deny
                && let Some(name) = rule_program(&r.pattern)
                && locks::is_critical(name)
            {
                out.push(format!("`unlock = true` on `{}` is ignored: `{name}` can never be unblocked", r.pattern));
            }
        }
        for u in &self.defaults.unblocked {
            if locks::is_critical(u.trim()) {
                out.push(format!("`{}` in [defaults] unblocked is ignored: {}", u.trim(), locks::cant_unblock(u.trim())));
            }
        }
        out
    }

    /// The owner's text for a default group, if set: a `[[block]]` whose `match` is `name` itself, else the row's first
    /// name.
    fn override_text(&self, lock: &Lock, name: &str) -> Option<&str> {
        let by = |n: &str| self.blocks.iter().find(|b| b.pattern.trim() == n).map(|b| b.instead.as_str());
        by(name).or_else(|| by(lock.name()))
    }

    /// Did the owner unblock `name` of this (non-critical) group?
    fn is_unblocked(&self, lock: &Lock, name: &str) -> bool {
        !lock.critical && self.defaults.unblocked.iter().any(|u| u.trim() == name || u.trim() == lock.name())
    }

    /// Is the program `program` (a bare name, or a path whose file name counts; in any case, as the disk) blocked? The effective set: the
    /// defaults, minus `unblocked` (non-critical only), plus the owner's bare-word `[[block]]`s.
    pub fn blocked(&self, program: &str) -> Option<Blocked> {
        let name = locks::program_name(program).to_ascii_lowercase();
        let name = name.as_str();
        if name.is_empty() {
            return None;
        }
        if let Some(lock) = locks::default_lock(name)
            && !self.is_unblocked(lock, name)
        {
            let instead = self.override_text(lock, name).unwrap_or(lock.instead);
            return Some(Blocked { program: name.to_string(), instead: instead.to_string(), critical: lock.critical, custom: false });
        }
        self.blocks
            .iter()
            .filter(|b| is_bare(&b.pattern) && !is_default_name(b.pattern.trim()))
            .find(|b| glob_match(&b.pattern.trim().to_ascii_lowercase(), name))
            .map(|b| Blocked { program: name.to_string(), instead: b.instead.clone(), critical: false, custom: true })
    }

    /// Is this command line (argv joined by spaces) blocked by one of the owner's `[[block]]`s with spaces
    /// (`git push --force*`)? Matched like a `[[rule]]`: a trailing ` *` also matches the bare command.
    pub fn blocked_line(&self, line: &str) -> Option<Blocked> {
        let line = program_in_small_letters(line);
        self.blocks.iter().filter(|b| !is_bare(&b.pattern)).find(|b| {
            let p = program_in_small_letters(b.pattern.trim());
            glob_match(&p, &line) || p.strip_suffix(" *").is_some_and(|p| glob_match(p, &line))
        })
        .map(|b| {
            let shown = b.pattern.trim().trim_end_matches('*').trim_end();
            Blocked { program: shown.to_string(), instead: b.instead.clone(), critical: false, custom: true }
        })
    }

    /// The text agents get for `find -delete` (the `rm` row's, the owner's when set).
    pub fn find_delete_instead(&self) -> String {
        match locks::default_lock("rm") {
            Some(lock) => self.override_text(lock, "find").unwrap_or(locks::FIND_DELETE_INSTEAD).to_string(),
            None => locks::FIND_DELETE_INSTEAD.to_string(),
        }
    }

    /// Check the owner's blocked-command edits (`SetBlocks`): patterns present and short, no duplicates, texts short,
    /// and only non-critical defaults in `unblocked`. The error is one sentence for a person.
    pub fn validate_blocks(blocks: &[Block], unblocked: &[String]) -> Result<(), String> {
        let mut seen: Vec<&str> = Vec::new();
        for b in blocks {
            let p = b.pattern.trim();
            if p.is_empty() {
                return Err("A blocked command needs a command to match.".into());
            }
            if p.len() > MAX_PATTERN {
                return Err(format!("`{}…` is too long to match (at most {MAX_PATTERN} characters).", p.chars().take(40).collect::<String>()));
            }
            if p.contains('\n') {
                return Err(format!("`{p}` must be on one line."));
            }
            if p == "*" || p.chars().all(|c| c == '*' || c == '?' || c.is_whitespace()) {
                return Err(format!("`{p}` would block every command."));
            }
            if b.instead.chars().count() > MAX_INSTEAD {
                return Err(format!("What agents are told instead of `{p}` is too long (at most {MAX_INSTEAD} characters)."));
            }
            if seen.contains(&p) {
                return Err(format!("`{p}` is listed twice."));
            }
            seen.push(p);
        }
        for u in unblocked {
            let n = u.trim();
            if n.is_empty() {
                return Err("An unblocked command needs a name.".into());
            }
            match locks::default_lock(n) {
                None => return Err(format!("`{n}` isn't blocked by default, so there is nothing to unblock.")),
                Some(l) if l.critical => return Err(locks::cant_unblock(n)),
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// The table shown in Settings → Permissions and `mlc policy blocks`: defaults first (in table order, with the
    /// effective text), then the owner's own blocks.
    pub fn lock_rows(&self) -> Vec<locks::LockRow> {
        let mut rows: Vec<locks::LockRow> = DEFAULT_LOCKS
            .iter()
            .map(|l| locks::LockRow {
                title: l.title.to_string(),
                names: l.names.iter().map(|n| n.to_string()).collect(),
                critical: l.critical,
                instead: self.override_text(l, l.name()).unwrap_or(l.instead).to_string(),
                default_instead: l.instead.to_string(),
                unblocked: self.is_unblocked(l, l.name()),
                custom: false,
            })
            .collect();
        rows.extend(self.blocks.iter().filter(|b| !is_default_name(b.pattern.trim())).map(|b| locks::LockRow {
            title: String::new(),
            names: vec![b.pattern.trim().to_string()],
            critical: false,
            instead: b.instead.clone(),
            default_instead: String::new(),
            unblocked: false,
            custom: true,
        }));
        rows
    }

    /// Load a rule file. A missing file is an empty rule set.
    pub fn load(path: &Path) -> Result<Self, RulesError> {
        match std::fs::read_to_string(path) {
            Ok(s) => Self::from_toml_str(&s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(RulesError::Io { path: path.display().to_string(), source: e }),
        }
    }

    pub fn to_toml_string(&self) -> String {
        toml::to_string(self).unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.blocks.is_empty() && self.defaults.is_empty()
    }

    /// First rule matching `line` in `mode`.
    pub fn find(&self, line: &str, mode: PermissionMode) -> Option<&Rule> {
        self.rules.iter().find(|r| r.matches(line, mode))
    }

    /// Append the rules and blocks of `other` (they take lower precedence).
    pub fn extend(&mut self, other: RuleSet) {
        self.rules.extend(other.rules);
        self.blocks.extend(other.blocks);
        self.defaults.unblocked.extend(other.defaults.unblocked);
        self.defaults.never_read.extend(other.defaults.never_read);
    }
}

fn program_in_small_letters(line: &str) -> String {
    let end = line.find(char::is_whitespace).unwrap_or(line.len());
    line[..end].to_ascii_lowercase() + &line[end..]
}

/// The program a rule pattern names (`rm -rf *` → `rm`), if its first word has no glob characters.
fn rule_program(pattern: &str) -> Option<&str> {
    let first = pattern.split_whitespace().next()?;
    (!first.contains(['*', '?'])).then(|| locks::program_name(first))
}

/// Glob match with `*` (any run, including spaces and slashes) and `?`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("docker *", "docker ps -a"));
        assert!(!glob_match("docker *", "dockerd"));
        assert!(glob_match("git push*", "git push --force"));
        assert!(glob_match("*", ""));
        assert!(glob_match("c?t x", "cat x"));
        assert!(!glob_match("cat", "cat x"));
        let r = Rule::new("docker *", RuleDecision::Ask);
        assert!(r.matches("docker", PermissionMode::WorkspaceWrite));
    }

    #[test]
    fn parse_toml() {
        let rs = RuleSet::from_toml_str(
            r#"
            [[rule]]
            match = "docker *"
            decision = "ask"

            [[rule]]
            match = "make deploy*"
            decision = "deny"
            reason = "no deploys"
            modes = ["full_auto"]
            "#,
        )
        .unwrap();
        assert_eq!(rs.rules.len(), 2);
        assert_eq!(rs.rules[1].decision, RuleDecision::Deny);
        assert!(rs.find("make deploy prod", PermissionMode::FullAuto).is_some());
        assert!(rs.find("make deploy prod", PermissionMode::WorkspaceWrite).is_none());
        assert!(RuleSet::from_toml_str("[[rule]]\nmatch = 1").is_err());
        let closed = |s: &str| RuleSet::from_toml_str(&format!("[defaults]\nnever_read = [\"{s}\"]")).unwrap().defaults.closed_folders();
        assert_eq!(closed("/projects/general/").unwrap(), [Path::new("/projects/general")]);
        assert!(closed("general").is_err() && closed("/").is_err() && closed("").is_err());
        let back = RuleSet::from_toml_str(&rs.to_toml_string()).unwrap();
        assert_eq!(back, rs);
    }
}
