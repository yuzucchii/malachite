//! Skills: per-agent shelves of `SKILL.md` directories (docs/specs/skills.md; capability `skills.v1`).
//!
//! This module holds only data and pure helpers shared by the daemon, the skills library (`mlc-skills`), the
//! agent tools, the CLI and the UI: the types of a shelf entry, a scan result and a grant, the state machine's
//! legal moves, the "HELD / denied" result texts that stop retry loops, source validation (git URL rules) and the
//! `/skill:command` line syntax. Nothing here touches the disk or the network.
//!
//! The lifecycle is `Installed -> Scanned -> Proposed -> Held -> Loaded | Denied | Blocked`; `Loaded` is final: only
//! a new agent is without the skill (see the spec, section 4).

use crate::ids::{AgentId, CategoryId, DecisionId};
use crate::Millis;
use serde::{Deserialize, Serialize};

/// The file that makes a directory a skill.
pub const SKILL_FILE: &str = "SKILL.md";
/// Longest skill name (`[a-z0-9]+(-[a-z0-9]+)*`).
pub const NAME_MAX: usize = 64;
/// Longest `description` in the frontmatter, in characters.
pub const DESCRIPTION_MAX: usize = 1024;
/// Scan limits: a tree over any of these is refused (`limits.*` findings).
pub const MAX_FILES: usize = 500;
pub const MAX_TOTAL_BYTES: u64 = 5 * 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_SKILL_MD_BYTES: u64 = 64 * 1024;
pub const MAX_DEPTH: usize = 6;
/// Most skills one `skill_install` may add (a repository can hold many `SKILL.md`).
pub const MAX_SKILLS_PER_SOURCE: usize = 20;
/// Most skills on one agent's shelf.
pub const MAX_SKILLS_PER_AGENT: usize = 50;
/// Most commands a skill may declare or derive.
pub const MAX_COMMANDS: usize = 24;
/// What one loaded skill adds to the system prompt at most, and all of them together (bytes).
pub const MAX_PROMPT_BYTES_PER_SKILL: usize = 8 * 1024;
pub const MAX_PROMPT_BYTES_TOTAL: usize = 24 * 1024;
/// Findings kept on a card and in a record (the scan keeps counting).
pub const MAX_FINDINGS_SHOWN: usize = 20;
/// Version of the scanner's rule set. A record scanned by an older version is re-scanned before it can be loaded.
pub const SCANNER_VERSION: u32 = 1;

/// Setting key holding an agent's shelf (JSON: `Vec<SkillRecord>`). Deleted with the agent (`forget_agent`).
pub fn shelf_setting_key(agent: AgentId) -> String { format!("agent.{agent}.skills") }
/// Setting key holding an agent's decisions (JSON: `Vec<crate::decision::Decision>`, resolved ones capped).
pub fn decisions_setting_key(agent: AgentId) -> String { format!("agent.{agent}.decisions") }
/// Setting key holding system inputs for an agent that was offline when a card was answered (JSON: `Vec<String>`),
/// delivered in order by `agent_on` / at start and then cleared.
pub fn notices_setting_key(agent: AgentId) -> String { format!("agent.{agent}.notices") }
/// Directory of the shelves under the data dir: `<data>/skills/<agent-id>/<name>/…`, with `.staging/` beside the names.
pub const SHELF_DIR: &str = "skills";

/// `[a-z0-9]+(-[a-z0-9]+)*`, at most [`NAME_MAX`]: safe as a directory name and in `/skill:command`.
pub fn valid_skill_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= NAME_MAX
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--")
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Same rule for a command name (`extract`, `fetch-docs`).
pub fn valid_command_name(s: &str) -> bool { valid_skill_name(s) }

// ───────────────────────────────── risk and scan ─────────────────────────────

/// How dangerous a skill looks after a static scan. Ordered: `Harmless < Caution < Harmful`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SkillRisk {
    #[default]
    Harmless,
    Caution,
    Harmful,
}

impl SkillRisk {
    pub fn label(self) -> &'static str {
        match self {
            SkillRisk::Harmless => "harmless",
            SkillRisk::Caution => "caution",
            SkillRisk::Harmful => "harmful",
        }
    }
}

/// One thing the scanner found. `rule` is a stable id (`prompt.injection`, `shell.hard-locked`, see the spec's table).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFinding {
    pub rule: String,
    pub risk: SkillRisk,
    /// Path inside the skill, `/`-separated.
    pub file: String,
    #[serde(default)]
    pub line: Option<u32>,
    /// The offending text, sanitized (control and bidi characters shown as `\u{..}`) and cut at 160 characters.
    #[serde(default)]
    pub excerpt: String,
    /// One plain sentence for the owner.
    pub why: String,
}

/// The result of scanning one skill tree. The scanner never executes anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SkillScan {
    /// The highest risk among the findings (`Harmless` when there are none).
    pub risk: SkillRisk,
    /// Most severe first, then by file and line, at most [`MAX_FINDINGS_SHOWN`] kept.
    pub findings: Vec<SkillFinding>,
    /// How many findings there were before the cut.
    #[serde(default)]
    pub total_findings: u32,
    pub files: u32,
    pub bytes: u64,
    /// Content hash of the tree (lowercase hex BLAKE3, 64 chars): the pin.
    pub hash: String,
    pub scanned_ms: Millis,
    #[serde(default)]
    pub scanner: u32,
}

impl SkillScan {
    /// Build a scan from findings: sorts them, derives the risk, cuts to [`MAX_FINDINGS_SHOWN`].
    pub fn from_findings(mut findings: Vec<SkillFinding>, files: u32, bytes: u64, hash: String, scanned_ms: Millis) -> SkillScan {
        findings.sort_by(|a, b| b.risk.cmp(&a.risk).then_with(|| a.file.cmp(&b.file)).then_with(|| a.line.cmp(&b.line)).then_with(|| a.rule.cmp(&b.rule)));
        let risk = findings.iter().map(|f| f.risk).max().unwrap_or_default();
        let total_findings = findings.len() as u32;
        findings.truncate(MAX_FINDINGS_SHOWN);
        SkillScan { risk, findings, total_findings, files, bytes, hash, scanned_ms, scanner: SCANNER_VERSION }
    }
}

// ─────────────────────────────── state machine ───────────────────────────────

/// Where a skill is in its lifecycle on one agent's shelf.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillState {
    /// Copied into the shelf, not scanned yet (transient: the scan follows in the same call).
    Installed,
    /// Scanned and not blocked. Nothing runs and nothing enters the prompt yet.
    Scanned,
    /// A load was requested. The agent must `submit_plan` (with `skill`) before anything runs.
    Proposed,
    /// Plan submitted, waiting for the owner's decision card. Inert: its commands refuse with `HELD:`.
    Held,
    /// Approved and pinned. Final: no way back. Its text is in the system prompt from now on.
    Loaded,
    /// The owner rejected the load of this content hash. The agent must not retry; the owner may restart it.
    Denied,
    /// The scan found something harmful. Only a typed override in the UI moves it on (logged).
    Blocked,
}

impl SkillState {
    /// Whether `self -> to` is a legal move (any caller: the daemon refuses everything else with `Conflict`).
    pub fn can_move_to(self, to: SkillState) -> bool {
        use SkillState::*;
        matches!(
            (self, to),
            (Installed, Scanned)
                | (Installed, Blocked)
                | (Scanned, Proposed)
                | (Proposed, Loaded)
                | (Proposed, Held)
                | (Proposed, Scanned)
                | (Held, Loaded)
                | (Held, Denied)
                | (Held, Scanned)
                | (Denied, Proposed)
                | (Blocked, Scanned)
        )
    }
    pub fn is_final(self) -> bool { self == SkillState::Loaded }
    /// Can the owner remove it from the shelf? Everything but `Loaded`.
    pub fn removable(self) -> bool { self != SkillState::Loaded }
    pub fn label(self) -> &'static str {
        match self {
            SkillState::Installed => "installed",
            SkillState::Scanned => "scanned",
            SkillState::Proposed => "plan needed",
            SkillState::Held => "waiting for you",
            SkillState::Loaded => "loaded",
            SkillState::Denied => "denied",
            SkillState::Blocked => "blocked",
        }
    }
}

/// One logged move of a skill (kept, at most 50 per record, for the detail view and the audit trail).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillTransition {
    pub at_ms: Millis,
    pub from: SkillState,
    pub to: SkillState,
    /// `agent`, `owner`, `system`.
    pub by: String,
    #[serde(default)]
    pub note: String,
}

// ───────────────────────────────── source ────────────────────────────────────

/// Where a skill came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SkillOrigin {
    /// `https://host/owner/repo.git` when installed from git.
    #[serde(default)]
    pub url: Option<String>,
    /// Branch, tag or commit asked for.
    #[serde(default)]
    pub rev: Option<String>,
    /// The commit that was checked out (40 hex), when known.
    #[serde(default)]
    pub commit: Option<String>,
    /// Directory of the skill inside the source (`/`-separated, empty = the root).
    #[serde(default)]
    pub subdir: String,
    /// Working-copy-relative path when installed from the agent's own files.
    #[serde(default)]
    pub path: Option<String>,
}

/// A parsed `source` argument of `skill_install` / `SkillInstall`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillSource {
    Git { url: String, rev: Option<String> },
    /// A directory inside the agent's working copy (relative, `/`-separated, no `..`).
    Path { path: String },
    /// An absolute directory (`/Users/me/project/.agents/skills/x`, or `~/…` which is expanded by the daemon). The
    /// daemon decides who may use it: the owner reads any folder (but never a secret one), an agent only a folder of
    /// the project it works in (which the daemon turns into a working-copy path).
    Local { path: String },
}

impl SkillSource {
    /// `https://host/o/r[.git][#rev]`, `gh:owner/repo[#rev]`, `owner/repo[#rev]` (only when `local_exists(s)` is
    /// false: a relative directory of the working copy wins), or a working-copy path (`./x`, `x/y` that exists).
    pub fn parse(input: &str, local_exists: &dyn Fn(&str) -> bool) -> Result<SkillSource, String> {
        let s = input.trim();
        if s.is_empty() {
            return Err("give a git URL (https://host/owner/repo), owner/repo, or a folder of your working copy".into());
        }
        if s.chars().any(|c| c.is_control()) {
            return Err("the source has control characters".into());
        }
        let (body, rev) = match s.split_once('#') {
            Some((b, r)) => (b, Some(valid_rev(r)?)),
            None => (s, None),
        };
        if body.contains("://") {
            return Ok(SkillSource::Git { url: validate_git_url(body)?, rev });
        }
        if let Some(rest) = body.strip_prefix("gh:").or_else(|| body.strip_prefix("github:")) {
            return Ok(SkillSource::Git { url: shorthand_url(rest)?, rev });
        }
        if body.starts_with('/') || body == "~" || body.starts_with("~/") {
            if rev.is_some() {
                return Err("a folder takes no #rev".into());
            }
            return Ok(SkillSource::Local { path: clean_abs_path(body)? });
        }
        let looks_path = body.starts_with("./") || body.starts_with("../") || body == ".";
        if rev.is_none() && (looks_path || local_exists(body)) {
            return Ok(SkillSource::Path { path: clean_rel_path(body)? });
        }
        if looks_path {
            return Err("a folder of the working copy takes no #rev".into());
        }
        Ok(SkillSource::Git { url: shorthand_url(body)?, rev })
    }
}

fn valid_rev(r: &str) -> Result<String, String> {
    let ok = !r.is_empty()
        && r.len() <= 100
        && !r.starts_with('-')
        && !r.contains("..")
        && r.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'));
    if ok { Ok(r.to_string()) } else { Err(format!("`{r}` is not a branch, tag or commit name")) }
}

fn shorthand_url(s: &str) -> Result<String, String> {
    let (owner, repo) = s.split_once('/').ok_or_else(|| format!("`{s}` is not owner/repo"))?;
    let part_ok = |p: &str| !p.is_empty() && p.len() <= 100 && !p.starts_with('.') && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !part_ok(owner) || !part_ok(repo.trim_end_matches(".git")) || repo.contains('/') {
        return Err(format!("`{s}` is not owner/repo"));
    }
    Ok(format!("https://github.com/{owner}/{}", repo.trim_end_matches(".git")))
}

/// An absolute (or `~/`) folder: no `..`, no control or backslash characters, trailing slashes dropped.
pub fn clean_abs_path(p: &str) -> Result<String, String> {
    if p.split('/').any(|seg| seg == "..") {
        return Err("`..` is not allowed in a skill path".into());
    }
    if p.contains('\0') || p.contains('\\') {
        return Err("bad character in path".into());
    }
    let t = p.trim_end_matches('/');
    Ok(if t.is_empty() { "/".to_string() } else { t.to_string() })
}

/// Normalize a working-copy-relative path: `./a//b` -> `a/b`. Refuses absolute paths and `..` (the daemon still
/// resolves symlinks and checks the result lies inside the working copy).
pub fn clean_rel_path(p: &str) -> Result<String, String> {
    if p.starts_with('/') {
        return Err("use a path inside your working copy (relative), not an absolute one".into());
    }
    let mut out = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err("`..` is not allowed in a skill path".into()),
            s if s.contains('\0') || s.contains('\\') => return Err("bad character in path".into()),
            s => out.push(s),
        }
    }
    Ok(out.join("/"))
}

/// Check a git URL by its text only (the clone still runs sandboxed with hardened flags): `https` only, no user
/// info, no port but 443, a public-looking DNS name (no IP literal, `localhost`, `.local`, `.internal`, …) and a
/// plain path. Returns the URL as it should be cloned (trimmed).
pub fn validate_git_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    let rest = url.strip_prefix("https://").ok_or("only https:// git URLs are accepted (no http, ssh, git, file or ext)")?;
    if url.len() > 300 || url.bytes().any(|b| b <= b' ' || b == 0x7f || b == b'\\' || b == b'\'' || b == b'"' || b == b'`' || b == b'$' || b == b';' || b == b'|' || b == b'&' || b == b'<' || b == b'>' || b == b'*' || b == b'?' || b == b'%') {
        return Err("the URL has characters that are not allowed".into());
    }
    let (authority, path) = rest.split_once('/').ok_or("the URL has no repository path")?;
    if authority.contains('@') {
        return Err("a URL with a user name or password is not accepted".into());
    }
    let host = match authority.rsplit_once(':') {
        Some((h, "443")) => h,
        Some(_) => return Err("only the default https port is accepted".into()),
        None => authority,
    };
    if !public_looking_host(host) {
        return Err(format!("`{host}` is not a public host name"));
    }
    let path = path.trim_matches('/');
    if path.is_empty() || path.split('/').any(|s| s.is_empty() || s == "." || s == ".." || s.starts_with('-')) {
        return Err("the URL's repository path is not valid".into());
    }
    Ok(url.to_string())
}

/// A DNS name with a dot in it, not an IP address, not a local-only suffix.
pub fn public_looking_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h.is_empty() || h.len() > 253 || !h.contains('.') || h.starts_with('.') || h.ends_with('.') {
        return false;
    }
    if h.starts_with('[') || h.parse::<std::net::IpAddr>().is_ok() || h.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return false;
    }
    if ["localhost", "local", "internal", "lan", "home", "corp", "intranet", "arpa"].iter().any(|s| h == *s || h.ends_with(&format!(".{s}"))) {
        return false;
    }
    h.split('.').all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

// ───────────────────────────────── commands ──────────────────────────────────

/// What a derived command does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum SkillCommandKind {
    /// A script inside the skill (`path` relative to the skill dir, no `..`), run by `skill_run` in the sandbox.
    Script { path: String },
    /// Instructions only: `skill_run` answers with `text` (wrapped as untrusted content) and the agent follows them.
    Prompt { text: String },
    /// A reference document (`path` relative to the skill dir): `skill_run` answers with its text.
    Reference { path: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCommand {
    /// `valid_command_name`; references are named `ref-<file stem>`.
    pub name: String,
    pub description: String,
    /// Hint shown in the composer after the command (`<file> [--fast]`).
    #[serde(default)]
    pub args_hint: Option<String>,
    pub kind: SkillCommandKind,
}

/// A command as the composer and `mlc skill commands` list it (loaded skills only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCommandInfo {
    pub skill: String,
    pub command: String,
    pub description: String,
    #[serde(default)]
    pub args_hint: Option<String>,
    /// `script`, `prompt` or `reference`.
    pub kind: String,
}

impl SkillCommandInfo {
    /// `/skill:command`, what the composer inserts.
    pub fn slash(&self) -> String { format!("/{}:{}", self.skill, self.command) }
}

// ───────────────────────────────── grants ────────────────────────────────────

/// What a skill asks for and what the owner approved: one bundle, one card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SkillGrants {
    /// Its scripts (`skill_run`) may use the network.
    #[serde(default)]
    pub network: bool,
    /// Agent tool names that stop asking while the skill is loaded (`write_file`, `web_fetch`, …). `bash` is never
    /// grantable: shell commands keep their per-command policy. Patterns like `Bash(git:*)` are shown, not granted.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Absolute directories its scripts may write to besides the working copy (recorded as `write <dir>` approvals).
    #[serde(default)]
    pub paths: Vec<String>,
}

impl SkillGrants {
    pub fn is_empty(&self) -> bool { !self.network && self.tools.is_empty() && self.paths.is_empty() }
    /// Is everything in `self` also in `outer`? (An approval can only narrow a request, never widen it.)
    pub fn within(&self, outer: &SkillGrants) -> bool {
        (!self.network || outer.network) && self.tools.iter().all(|t| outer.tools.contains(t)) && self.paths.iter().all(|p| outer.paths.contains(p))
    }
}

/// The auto-approve rule: a skill needs the owner's card when it is not harmless or asks for anything.
pub fn needs_owner_approval(risk: SkillRisk, requested: &SkillGrants) -> bool { risk >= SkillRisk::Caution || !requested.is_empty() }

// ───────────────────────────── entries and records ───────────────────────────

/// A shelf entry as clients see it (small: the lists, the panel, the composer).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub state: SkillState,
    pub risk: SkillRisk,
    /// Findings of the last scan, whole count.
    #[serde(default)]
    pub findings: u32,
    /// First 12 hex chars of the content hash (the full hash is in [`SkillScan`]).
    pub hash: String,
    pub origin: SkillOrigin,
    #[serde(default)]
    pub commands: Vec<SkillCommand>,
    #[serde(default)]
    pub requested: SkillGrants,
    /// What the owner approved (loaded skills only).
    #[serde(default)]
    pub granted: SkillGrants,
    pub installed_ms: Millis,
    #[serde(default)]
    pub loaded_ms: Option<Millis>,
    /// The decision card while `Held`.
    #[serde(default)]
    pub decision: Option<DecisionId>,
    /// A `Loaded` skill whose files no longer match the pin: it is not injected and its commands refuse.
    #[serde(default)]
    pub tampered: bool,
    /// Why it is `Blocked` or `Denied`, in a sentence.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Everything about one skill for the detail view (`SkillShow`). Text from the skill is untrusted: show it as code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDetail {
    pub entry: SkillEntry,
    pub scan: SkillScan,
    /// SKILL.md body (after the frontmatter), sanitized and cut at [`MAX_PROMPT_BYTES_PER_SKILL`] * 2.
    pub body: String,
    pub files: Vec<SkillFile>,
    /// The plan the agent submitted, once it did.
    #[serde(default)]
    pub plan: Option<crate::decision::PlanInput>,
    pub history: Vec<SkillTransition>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFile {
    pub path: String,
    pub size: u64,
    pub executable: bool,
}

/// What the daemon stores per skill (settings key [`shelf_setting_key`]). Not on the wire except through
/// [`SkillEntry`] and [`SkillDetail`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRecord {
    pub entry: SkillEntry,
    pub scan: SkillScan,
    #[serde(default)]
    pub plan: Option<crate::decision::PlanInput>,
    /// Typed overrides of a block, with time (the audit trail the spec asks for).
    #[serde(default)]
    pub overrides: Vec<Millis>,
    #[serde(default)]
    pub history: Vec<SkillTransition>,
}

/// Arguments of `skill_run` / the `/skill:command args` line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInvocation {
    pub skill: String,
    pub command: String,
    /// Everything after the command, as typed (split with shell-style quoting by [`split_args`]).
    pub args: String,
}

impl SkillInvocation {
    /// The text the agent receives for a `/skill:command args` line: an instruction to call `skill_run`.
    pub fn expand(&self) -> String {
        let mut s = format!("[skill command] The owner asks you to run `{}` of skill `{}` with skill_run", self.command, self.skill);
        if self.args.trim().is_empty() {
            s.push('.');
        } else {
            s.push_str(&format!(" with args: {}", self.args.trim()));
        }
        s
    }
}

/// Parse `/skill:command [args]` (the first token only: `skill` and `command` are valid names). `None` for any other
/// line, including the built-in `/agent` and `/schedule` commands, so those keep working.
pub fn parse_invocation(line: &str) -> Option<SkillInvocation> {
    let line = line.trim_start();
    let rest = line.strip_prefix('/')?;
    let (head, args) = match rest.split_once(char::is_whitespace) {
        Some((h, a)) => (h, a.trim()),
        None => (rest, ""),
    };
    let (skill, command) = head.split_once(':')?;
    (valid_skill_name(skill) && valid_command_name(command)).then(|| SkillInvocation { skill: skill.into(), command: command.into(), args: args.into() })
}

/// Split an argument string like a shell would for quotes only (`"a b"`, `'a b'`, `\"`), never expanding anything.
/// Used by `skill_run`, which then passes the words as separate argv entries (no shell is involved).
pub fn split_args(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                has = true;
                loop {
                    match chars.next() {
                        None => return Err("missing closing \"".into()),
                        Some('"') => break,
                        Some('\\') if matches!(chars.peek(), Some('"' | '\\')) => cur.push(chars.next().unwrap_or('\\')),
                        Some(ch) => cur.push(ch),
                    }
                }
            }
            '\'' => {
                has = true;
                loop {
                    match chars.next() {
                        None => return Err("missing closing '".into()),
                        Some('\'') => break,
                        Some(ch) => cur.push(ch),
                    }
                }
            }
            c if c.is_whitespace() => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => cur.push(c),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    if out.len() > 64 || out.iter().any(|a| a.len() > 4096 || a.contains('\0')) {
        return Err("too many or too long arguments".into());
    }
    Ok(out)
}

// ─────────────────────────────── hold and anti-loop ──────────────────────────

/// Texts and limits of the permission hold (docs/specs/skills.md section 7). The same words are used by the chat
/// loop's tools, by the Claude Code `authorize` route and by the guard that stops a turn that keeps retrying.
pub mod hold {
    /// A tool result that starts with this means: inert until the owner decides; do not retry, do other work.
    pub const HELD_PREFIX: &str = "HELD:";
    /// A tool result that starts with this means: the owner said no to this exact request earlier.
    pub const DENIED_PREFIX: &str = "DENIED:";
    /// After this many repeats of a held or denied request in one turn the harness ends the turn and shows
    /// "waiting for you". (The first request is not a repeat.)
    pub const STOP_AFTER_REPEATS: u32 = 3;
    /// How long a denial is remembered (milliseconds) when nothing clears it earlier: 30 minutes.
    pub const DENY_MEMO_TTL_MS: u64 = 30 * 60 * 1000;
    /// The system message that ends a turn stopped for retrying.
    pub const WAITING_NOTICE: &str = "Waiting for you: the agent kept asking for something that needs your decision. Answer the card above, or tell it what to do instead.";

    /// `HELD: <what> is waiting for the owner (card posted). Do other work that does not need it, or end your turn;
    /// you will be told when it is decided. Do not retry.`
    pub fn held_message(what: &str) -> String {
        format!("{HELD_PREFIX} {what} is waiting for the owner (a card was posted). Do other work that does not need it, or end your turn; you will be told when it is decided. Do not retry.")
    }
    /// `DENIED: the owner denied <what>. Do not retry it; pick another approach or use ask_user.`
    pub fn denied_message(what: &str, reason: Option<&str>) -> String {
        match reason.map(str::trim).filter(|r| !r.is_empty()) {
            Some(r) => format!("{DENIED_PREFIX} the owner denied {what} ({r}). Do not retry it; pick another approach or use ask_user."),
            None => format!("{DENIED_PREFIX} the owner denied {what}. Do not retry it; pick another approach or use ask_user."),
        }
    }
    /// Does this tool result count toward the retry stop?
    pub fn is_blocked_result(output: &str) -> bool {
        let t = output.trim_start();
        t.starts_with(HELD_PREFIX) || t.starts_with(DENIED_PREFIX) || t.starts_with("The user denied this action")
    }
    /// The reason of an expiry or cancellation is not an owner denial: it must not be remembered.
    pub fn is_owner_denial(reason: Option<&str>) -> bool {
        let r = reason.unwrap_or("").trim_start();
        !(r.starts_with("cancelled:") || r.starts_with("expired:"))
    }
}

// ───────────────────────────────── wire requests ─────────────────────────────

/// `Event::SkillsChanged` payload helper: the entries of one agent's shelf.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Shelf {
    pub agent: Option<AgentId>,
    pub category: Option<CategoryId>,
    pub skills: Vec<SkillEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never(_: &str) -> bool { false }

    #[test]
    fn names() {
        assert!(valid_skill_name("pdf-tools"));
        assert!(valid_skill_name("a1"));
        for bad in ["", "-a", "a-", "a--b", "A", "a b", "a/b", "a:b", "../x"] {
            assert!(!valid_skill_name(bad), "{bad}");
        }
        assert!(!valid_skill_name(&"a".repeat(NAME_MAX + 1)));
    }

    #[test]
    fn risk_order_and_scan() {
        assert!(SkillRisk::Harmless < SkillRisk::Caution && SkillRisk::Caution < SkillRisk::Harmful);
        let f = |rule: &str, risk, file: &str| SkillFinding { rule: rule.into(), risk, file: file.into(), line: None, excerpt: String::new(), why: String::new() };
        let scan = SkillScan::from_findings(vec![f("a", SkillRisk::Caution, "z"), f("b", SkillRisk::Harmful, "y"), f("c", SkillRisk::Caution, "a")], 3, 10, "h".into(), 1);
        assert_eq!(scan.risk, SkillRisk::Harmful);
        assert_eq!(scan.findings[0].rule, "b");
        assert_eq!(scan.findings[1].file, "a");
        assert_eq!(SkillScan::from_findings(vec![], 1, 1, "h".into(), 1).risk, SkillRisk::Harmless);
        let many = (0..30).map(|i| f(&format!("r{i}"), SkillRisk::Caution, "f")).collect();
        let s = SkillScan::from_findings(many, 1, 1, "h".into(), 1);
        assert_eq!((s.findings.len(), s.total_findings), (MAX_FINDINGS_SHOWN, 30));
    }

    #[test]
    fn state_machine_has_no_way_out_of_loaded() {
        use SkillState::*;
        let all = [Installed, Scanned, Proposed, Held, Loaded, Denied, Blocked];
        for to in all {
            assert!(!Loaded.can_move_to(to), "loaded -> {to:?}");
        }
        assert!(Installed.can_move_to(Scanned) && Scanned.can_move_to(Proposed) && Held.can_move_to(Loaded));
        assert!(!Scanned.can_move_to(Loaded), "a plan is always required");
        assert!(!Blocked.can_move_to(Proposed), "a block is overridden first");
        assert!(!Denied.can_move_to(Loaded));
        assert!(Loaded.is_final() && !Loaded.removable() && Held.removable());
    }

    #[test]
    fn auto_approve_rule() {
        assert!(!needs_owner_approval(SkillRisk::Harmless, &SkillGrants::default()));
        assert!(needs_owner_approval(SkillRisk::Caution, &SkillGrants::default()));
        assert!(needs_owner_approval(SkillRisk::Harmless, &SkillGrants { network: true, ..Default::default() }));
    }

    #[test]
    fn grants_only_narrow() {
        let req = SkillGrants { network: true, tools: vec!["write_file".into()], paths: vec!["/tmp/x".into()] };
        assert!(SkillGrants::default().within(&req));
        assert!(req.within(&req));
        assert!(!SkillGrants { tools: vec!["web_fetch".into()], ..Default::default() }.within(&req));
        assert!(!SkillGrants { network: true, ..Default::default() }.within(&SkillGrants::default()));
    }

    #[test]
    fn git_urls() {
        assert!(validate_git_url("https://github.com/o/r").is_ok());
        assert!(validate_git_url("https://github.com/o/r.git").is_ok());
        assert!(validate_git_url("https://gitlab.com:443/g/s/r").is_ok());
        for bad in [
            "http://github.com/o/r",
            "ssh://git@github.com/o/r",
            "git@github.com:o/r.git",
            "file:///etc",
            "ext::sh -c id",
            "https://user:pw@github.com/o/r",
            "https://localhost/o/r",
            "https://127.0.0.1/o/r",
            "https://[::1]/o/r",
            "https://10.0.0.1/o/r",
            "https://printer.local/o/r",
            "https://github.com:8080/o/r",
            "https://github.com/",
            "https://github.com/o/../r",
            "https://github.com/o/r;id",
            "https://github.com/o/r --upload-pack=x",
            "https://github.com/-x/r",
            "https://github.com/o/r%20x",
        ] {
            assert!(validate_git_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sources() {
        let exists = |p: &str| p == "vendor/skill";
        assert_eq!(SkillSource::parse("owner/repo", &never).unwrap(), SkillSource::Git { url: "https://github.com/owner/repo".into(), rev: None });
        assert_eq!(SkillSource::parse("gh:owner/repo#v1.2", &never).unwrap(), SkillSource::Git { url: "https://github.com/owner/repo".into(), rev: Some("v1.2".into()) });
        assert_eq!(SkillSource::parse("vendor/skill", &exists).unwrap(), SkillSource::Path { path: "vendor/skill".into() });
        assert_eq!(SkillSource::parse("./a//b", &never).unwrap(), SkillSource::Path { path: "a/b".into() });
        assert!(SkillSource::parse("../x", &never).is_err());
        assert_eq!(SkillSource::parse("/Users/me/p/.agents/skills/x/", &never).unwrap(), SkillSource::Local { path: "/Users/me/p/.agents/skills/x".into() });
        assert_eq!(SkillSource::parse("~/skills/x", &never).unwrap(), SkillSource::Local { path: "~/skills/x".into() });
        assert!(SkillSource::parse("/a/../etc", &never).is_err());
        assert!(SkillSource::parse("/a/b#main", &never).is_err());
        assert!(SkillSource::parse("owner/repo#--upload-pack=x", &never).is_err());
        assert!(SkillSource::parse("", &never).is_err());
        assert!(SkillSource::parse("a", &never).is_err());
        assert!(SkillSource::parse("https://github.com/o/r#main", &never).is_ok());
    }

    #[test]
    fn invocation_parsing() {
        let i = parse_invocation("/pdf-tools:extract report.pdf --pages 1-3").unwrap();
        assert_eq!((i.skill.as_str(), i.command.as_str(), i.args.as_str()), ("pdf-tools", "extract", "report.pdf --pages 1-3"));
        assert_eq!(parse_invocation("  /a:b").unwrap().args, "");
        for no in ["/agent on @x", "/schedule list", "hello /a:b", "/a:", "/:b", "/A:b", "/usr/bin/x:y z", "/a:b:c"] {
            assert!(parse_invocation(no).is_none(), "{no}");
        }
        assert!(parse_invocation("/a:b x").unwrap().expand().contains("skill_run"));
    }

    #[test]
    fn arg_splitting() {
        assert_eq!(split_args(r#"a "b \"c\"" 'd e' f\g"#).unwrap(), vec!["a", "b \"c\"", "d e", "f\\g"]);
        assert_eq!(split_args(r#"x "" y"#).unwrap(), vec!["x", "", "y"]);
        assert_eq!(split_args("  ").unwrap(), Vec::<String>::new());
        assert!(split_args("\"open").is_err());
        assert_eq!(split_args("$(id) `x` ;rm").unwrap(), vec!["$(id)", "`x`", ";rm"], "nothing is expanded");
    }

    #[test]
    fn hold_texts() {
        let h = hold::held_message("skill pdf-tools");
        assert!(h.starts_with(hold::HELD_PREFIX) && hold::is_blocked_result(&h));
        let d = hold::denied_message("write_file", Some("no"));
        assert!(d.starts_with(hold::DENIED_PREFIX) && d.contains("(no)") && hold::is_blocked_result(&d));
        assert!(hold::is_blocked_result("The user denied this action: x. Do not retry it"));
        assert!(!hold::is_blocked_result("ok"));
        assert!(hold::is_owner_denial(Some("too risky")) && hold::is_owner_denial(None));
        assert!(!hold::is_owner_denial(Some("cancelled: the agent's turn ended before an answer")));
        assert!(!hold::is_owner_denial(Some("expired: the daemon restarted")));
    }

    #[test]
    fn keys() {
        let a = AgentId::new();
        assert!(shelf_setting_key(a).starts_with("agent.ag_") || shelf_setting_key(a).starts_with("agent."));
        assert_ne!(shelf_setting_key(a), decisions_setting_key(a));
    }
}
