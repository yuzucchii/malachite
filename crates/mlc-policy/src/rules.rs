//! User rule overrides (`policy.toml`).
//!
//! ```toml
//! [[rule]]
//! match = "docker *"          # glob over the normalized command: argv joined by spaces
//! decision = "ask"            # allow | ask | deny
//! reason = "containers"       # optional
//! modes = ["workspace_write"] # optional: only in these modes
//! unlock = false              # optional: needed for allow/ask to relax a hard lock
//! ```
//!
//! Rules are evaluated per simple command (after wrapper unwrapping, so
//! `env docker ps` matches `docker *`). The first matching rule wins.
//! `*` matches any run of characters, `?` a single one; a trailing ` *` also
//! matches the bare command (`docker *` matches `docker`).

use mlc_protocol::PermissionMode;
use serde::{Deserialize, Serialize};
use std::path::Path;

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
}

#[derive(Debug, thiserror::Error)]
pub enum RulesError {
    #[error("reading {path}: {source}")]
    Io { path: String, source: std::io::Error },
    #[error("invalid policy TOML: {0}")]
    Toml(#[from] toml::de::Error),
}

impl RuleSet {
    pub fn new(rules: Vec<Rule>) -> Self {
        RuleSet { rules }
    }

    pub fn from_toml_str(s: &str) -> Result<Self, RulesError> {
        Ok(toml::from_str(s)?)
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
        self.rules.is_empty()
    }

    /// First rule matching `line` in `mode`.
    pub fn find(&self, line: &str, mode: PermissionMode) -> Option<&Rule> {
        self.rules.iter().find(|r| r.matches(line, mode))
    }

    /// Append the rules of `other` (they take lower precedence).
    pub fn extend(&mut self, other: RuleSet) {
        self.rules.extend(other.rules);
    }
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
        let back = RuleSet::from_toml_str(&rs.to_toml_string()).unwrap();
        assert_eq!(back, rs);
    }
}
