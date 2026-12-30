//! The policy engine: mode semantics, rule overrides, scoped approvals and the
//! decision cache.

use crate::classify::{classify, copied, positionals, renames_blocked, write_targets, Class};
use crate::parse::{parse_in, Parsed, RedirectKind, SimpleCommand};
use crate::pathutil::{
    home, is_harmless_device, is_protected_path, is_temp_path, lexical, may_be_open_secret, mentions_open_secret, normalize,
    real_path, secret_dirs, small, within_any, workspace_roots,
};
use crate::rules::{RuleDecision, RuleSet, RulesError};
use crate::signature::{exact, signature, whole, without_noise};
use dashmap::DashMap;
use mlc_protocol::{AgentId, CategoryId, PermissionMode, PermissionScope, PolicyDecision};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Separator between the signatures of a compound `Ask`
/// (`docker ps && curl -s`). [`Policy::approve`] splits on it.
pub const SIGNATURE_SEPARATOR: &str = " && ";

/// Upper bound on cached decisions before the cache is flushed.
const CACHE_LIMIT: usize = 50_000;

/// Who is asking, where, and in which mode.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CommandCtx {
    pub agent: AgentId,
    pub category: CategoryId,
    /// The agent's workspace; commands run here unless told otherwise.
    pub workdir: PathBuf,
    pub mode: PermissionMode,
    /// Variables that are set when a command starts, with the values it gets (a later one of the same name counts).
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// Folders beside the workdir that are there for its commands to write in: build output, caches, temporary files.
    #[serde(default)]
    pub own_dirs: Vec<PathBuf>,
}

impl CommandCtx {
    pub fn new(agent: AgentId, category: CategoryId, workdir: impl Into<PathBuf>, mode: PermissionMode) -> Self {
        CommandCtx { agent, category, workdir: workdir.into(), mode, env: Vec::new(), own_dirs: Vec::new() }
    }

    /// What the commands of this agent are started with.
    pub fn started_with(self, env: Vec<(String, String)>, own_dirs: Vec<PathBuf>) -> Self {
        CommandCtx { env, own_dirs, ..self }
    }
}

/// One thing a human must approve.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Need {
    /// What an approval is keyed on (`cargo test`, `write /Users/me/other`, or
    /// the raw command text for commands that cannot be analyzed).
    pub signature: String,
    pub reason: String,
    /// Strict needs are asked even in `FullAuto` (dynamic command names,
    /// syntax errors, protected paths, explicit `ask` rules).
    pub strict: bool,
}

/// Mode-aware analysis of a command before approvals are applied (this is what
/// the cache stores).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Analysis {
    Deny { reason: String },
    /// Allowed once every need is satisfied (an empty list means Allow).
    Needs { needs: Vec<Need> },
}

/// A stored "Allow always".
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Approval {
    pub scope: PermissionScope,
    /// Set for `Agent` scope.
    pub agent: Option<AgentId>,
    /// Set for `Category` scope.
    pub category: Option<CategoryId>,
    pub signature: String,
}

impl Approval {
    /// Builds an approval, keeping only the id relevant to `scope`.
    pub fn new(scope: PermissionScope, agent: AgentId, category: CategoryId, signature: impl Into<String>) -> Self {
        Approval {
            scope,
            agent: (scope == PermissionScope::Agent).then_some(agent),
            category: (scope == PermissionScope::Category).then_some(category),
            signature: signature.into(),
        }
    }
}

/// Approved signatures of one scope. Approvals are matched **exactly** (a `*`
/// in an approved signature is a literal character: glob semantics are only
/// for `policy.toml` rules, otherwise approving `gh '*'` would approve every
/// `gh` command). The one structured form is `write <dir>`, which covers
/// writes to `<dir>` and below (component-wise).
#[derive(Default, Debug)]
struct ApprovalSet {
    exact: HashSet<String>,
    /// What older approvals mean now that some flags do not count (`signature::without_noise`).
    renamed: HashSet<String>,
    /// `write <dir>` approvals (directory prefixes).
    write_dirs: Vec<PathBuf>,
}

impl ApprovalSet {
    fn insert(&mut self, sig: &str) {
        self.renamed.extend(without_noise(sig));
        if self.exact.insert(sig.to_string())
            && let Some(dir) = sig.strip_prefix("write ")
            && Path::new(dir).is_absolute()
        {
            self.write_dirs.push(PathBuf::from(dir));
        }
    }
    fn remove(&mut self, sig: &str) -> bool {
        if let Some(dir) = sig.strip_prefix("write ") {
            self.write_dirs.retain(|d| d != Path::new(dir));
        }
        let had = self.exact.remove(sig);
        self.renamed = self.exact.iter().filter_map(|s| without_noise(s)).collect();
        had
    }
    fn matches(&self, sig: &str) -> bool {
        if self.exact.contains(sig) || self.renamed.contains(sig) {
            return true;
        }
        match sig.strip_prefix("write ") {
            Some(path) => {
                let path = Path::new(path);
                self.write_dirs.iter().any(|d| path.starts_with(d))
            }
            None => false,
        }
    }
}

#[derive(Default, Debug)]
struct Approvals {
    global: ApprovalSet,
    category: HashMap<CategoryId, ApprovalSet>,
    agent: HashMap<AgentId, ApprovalSet>,
    /// Agents that work for another one ([`Policy::act_for`]).
    acts_for: HashMap<AgentId, AgentId>,
}

impl Approvals {
    /// What this agent is always allowed: its own, and that of the one it works for.
    fn of_agent(&self, agent: AgentId) -> impl Iterator<Item = &ApprovalSet> {
        [Some(agent), self.acts_for.get(&agent).copied()].into_iter().flatten().filter_map(|a| self.agent.get(&a))
    }
    fn matches(&self, agent: AgentId, category: CategoryId, sig: &str) -> bool {
        self.global.matches(sig)
            || self.category.get(&category).is_some_and(|s| s.matches(sig))
            || self.of_agent(agent).any(|s| s.matches(sig))
    }
    /// Strict needs are only satisfied by an approval of that exact signature
    /// (no `write <dir>` prefixes).
    fn matches_exact(&self, agent: AgentId, category: CategoryId, sig: &str) -> bool {
        self.global.exact.contains(sig)
            || self.category.get(&category).is_some_and(|s| s.exact.contains(sig))
            || self.of_agent(agent).any(|s| s.exact.contains(sig))
    }
    fn set_mut(&mut self, a: &Approval) -> Option<&mut ApprovalSet> {
        match a.scope {
            PermissionScope::Once => None,
            PermissionScope::Global => Some(&mut self.global),
            PermissionScope::Category => a.category.map(|c| self.category.entry(c).or_default()),
            PermissionScope::Agent => a.agent.map(|g| self.agent.entry(g).or_default()),
        }
    }
}

struct CacheEntry {
    generation: u64,
    command: Box<str>,
    workdir: PathBuf,
    /// Those that the command names.
    env: Vec<(String, String)>,
    own_dirs: Vec<PathBuf>,
    cwd: PathBuf,
    analysis: Arc<Analysis>,
    /// Paths whose symlink resolution the analysis depended on (lexical →
    /// resolved). A hit is only valid while they still resolve the same way.
    fs_deps: Vec<(PathBuf, PathBuf)>,
}

struct Inner {
    rules: RwLock<Arc<RuleSet>>,
    approvals: RwLock<Approvals>,
    cache: DashMap<u64, CacheEntry>,
    generation: AtomicU64,
    enclosed: AtomicBool,
}

/// The command permission engine. Cheap to clone (`Arc` inside), `Send + Sync`.
#[derive(Clone)]
pub struct Policy {
    inner: Arc<Inner>,
}

impl Default for Policy {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Policy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Policy")
            .field("rules", &self.inner.rules.read().rules.len())
            .field("cached", &self.inner.cache.len())
            .finish()
    }
}

impl Policy {
    /// Built-in rules only.
    pub fn new() -> Self {
        Self::with_rules(RuleSet::default())
    }

    pub fn with_rules(rules: RuleSet) -> Self {
        Policy {
            inner: Arc::new(Inner {
                rules: RwLock::new(Arc::new(rules)),
                approvals: RwLock::new(Approvals::default()),
                cache: DashMap::new(),
                generation: AtomicU64::new(0),
                enclosed: AtomicBool::new(true),
            }),
        }
    }

    /// Built-in rules plus `paths::global_policy_path()` (`$MLC_HOME/policy.toml`) if it exists.
    pub fn load_default() -> Result<Self, RulesError> {
        Ok(Self::with_rules(RuleSet::load(&mlc_protocol::paths::global_policy_path())?))
    }

    /// Do the commands run in the sandbox ([`crate::sandbox`], as [`crate::ExecRequest`] does unless told otherwise)?
    /// It bounds writes by the real path, so there an uncertain *place* is no question: a `cd` or a path that cannot be
    /// resolved, a link to another working copy of the project, a tool run in one. Without it they are asked about.
    pub fn set_enclosed(&self, enclosed: bool) {
        self.inner.enclosed.store(enclosed, Ordering::SeqCst);
        self.clear_cache();
    }

    /// Replace the override rules; clears the decision cache.
    pub fn set_rules(&self, rules: RuleSet) {
        *self.inner.rules.write() = Arc::new(rules);
        self.clear_cache();
    }

    /// Reload override rules from a TOML file (missing file = no rules).
    pub fn reload_rules(&self, path: &Path) -> Result<(), RulesError> {
        let rules = RuleSet::load(path)?;
        self.set_rules(rules);
        Ok(())
    }

    pub fn rules(&self) -> RuleSet {
        (**self.inner.rules.read()).clone()
    }

    /// Is the program `argv0` blocked (the defaults, minus `[defaults] unblocked`, plus the owner's `[[block]]`s), and
    /// what is the agent told instead? Blocked commands are a hard deny: never approvable, FullAuto doesn't change it.
    pub fn is_blocked(&self, argv0: &str) -> Option<crate::rules::Blocked> {
        self.inner.rules.read().blocked(argv0)
    }

    pub fn clear_cache(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        self.inner.cache.clear();
    }

    pub fn cache_len(&self) -> usize {
        self.inner.cache.len()
    }

    // ── checks ──────────────────────────────────────────────────────────────

    /// Decide whether `command` may run in `ctx.workdir`.
    pub fn check_command(&self, ctx: &CommandCtx, command: &str) -> PolicyDecision {
        let analysis = self.analyze_in(ctx, &ctx.workdir, command);
        self.decide(ctx, &analysis)
    }

    /// Like [`check_command`](Self::check_command) for a command run from `cwd`.
    pub fn check_command_in(&self, ctx: &CommandCtx, cwd: &Path, command: &str) -> PolicyDecision {
        let analysis = self.analyze_in(ctx, cwd, command);
        self.decide(ctx, &analysis)
    }

    /// Cached mode-aware analysis (approvals not applied). Run from `ctx.workdir`.
    pub fn analyze(&self, ctx: &CommandCtx, command: &str) -> Arc<Analysis> {
        self.analyze_in(ctx, &ctx.workdir, command)
    }

    /// Cached mode-aware analysis (approvals not applied) for a command run from `cwd`.
    pub fn analyze_in(&self, ctx: &CommandCtx, cwd: &Path, command: &str) -> Arc<Analysis> {
        let generation = self.inner.generation.load(Ordering::SeqCst);
        let env: Vec<&(String, String)> = ctx.env.iter().filter(|(n, _)| command.contains(n.as_str())).collect();
        let key = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            ctx.mode.hash(&mut h);
            ctx.category.hash(&mut h);
            ctx.workdir.hash(&mut h);
            env.hash(&mut h);
            ctx.own_dirs.hash(&mut h);
            cwd.hash(&mut h);
            command.hash(&mut h);
            h.finish()
        };
        if let Some(e) = self.inner.cache.get(&key)
            && e.generation == generation
            && *e.command == *command
            && e.workdir == ctx.workdir
            && e.env.iter().eq(env.iter().copied())
            && e.own_dirs == ctx.own_dirs
            && e.cwd == cwd
            && e.fs_deps.iter().all(|(l, r)| real_path(l) == *r)
        {
            return e.analysis.clone();
        }
        let (analysis, fs_deps) = self.evaluate(ctx, cwd, command);
        let analysis = Arc::new(analysis);
        if self.inner.cache.len() >= CACHE_LIMIT {
            self.inner.cache.clear();
        }
        self.inner.cache.insert(
            key,
            CacheEntry {
                generation,
                command: command.into(),
                workdir: ctx.workdir.clone(),
                env: env.into_iter().cloned().collect(),
                own_dirs: ctx.own_dirs.clone(),
                cwd: cwd.to_path_buf(),
                analysis: analysis.clone(),
                fs_deps,
            },
        );
        analysis
    }

    /// Apply mode and approvals to an analysis.
    pub fn decide(&self, ctx: &CommandCtx, analysis: &Analysis) -> PolicyDecision {
        match analysis {
            Analysis::Deny { reason } => PolicyDecision::Deny { reason: reason.clone() },
            Analysis::Needs { needs } if needs.is_empty() => PolicyDecision::Allow,
            Analysis::Needs { needs } => {
                let full_auto = ctx.mode == PermissionMode::FullAuto;
                let approvals = self.inner.approvals.read();
                let open: Vec<&Need> = needs
                    .iter()
                    .filter(|n| n.strict || !full_auto)
                    .filter(|n| {
                        if n.strict {
                            !approvals.matches_exact(ctx.agent, ctx.category, &n.signature)
                        } else {
                            !approvals.matches(ctx.agent, ctx.category, &n.signature)
                        }
                    })
                    .collect();
                if open.is_empty() {
                    return PolicyDecision::Allow;
                }
                let mut reasons: Vec<&str> = Vec::new();
                let mut sigs: Vec<&str> = Vec::new();
                for n in open {
                    if !reasons.contains(&n.reason.as_str()) {
                        reasons.push(&n.reason);
                    }
                    if !sigs.contains(&n.signature.as_str()) {
                        sigs.push(&n.signature);
                    }
                }
                PolicyDecision::Ask { reason: reasons.join("; "), signature: sigs.join(SIGNATURE_SEPARATOR) }
            }
        }
    }

    /// May the agent write `path` (absolute, or relative to the workdir)?
    /// Symlinks are resolved: the zone of the path the write would land on
    /// counts (the stricter of the lexical and the resolved path).
    pub fn check_write(&self, ctx: &CommandCtx, path: &Path) -> PolicyDecision {
        let zones = Zones::new(&ctx.workdir);
        let p = normalize(&ctx.workdir, &path.to_string_lossy());
        let mut needs = Vec::new();
        if let Err(reason) = zones.check_write_path(&p, false, ctx.mode, "write", &mut needs) {
            return PolicyDecision::Deny { reason };
        }
        // Agent tools must not rewrite Malachite's / Claude Code's own config
        // or git hooks inside the workspace without a human.
        if let Some(what) = zones.sensitive(&ctx.workdir, &p) {
            needs.push(Need {
                signature: format!("write {}", p.display()),
                reason: format!("write {} changes {what}", p.display()),
                strict: true,
            });
        }
        for n in &mut needs {
            n.signature = whole(std::mem::take(&mut n.signature));
        }
        self.decide(ctx, &Analysis::Needs { needs })
    }

    /// May the agent read `path`? Only credential locations are refused
    /// (checked lexically and after resolving symlinks).
    pub fn check_read(&self, ctx: &CommandCtx, path: &Path) -> PolicyDecision {
        let p = normalize(&ctx.workdir, &path.to_string_lossy());
        if crate::pathutil::is_secret_path(&p) {
            let real = real_path(&p);
            let shown = if real != p { format!("{} (→ {})", p.display(), real.display()) } else { p.display().to_string() };
            let what = if crate::pathutil::is_never_read(&p) { "in a folder that is closed to agents" } else { "a credential location" };
            PolicyDecision::Deny { reason: format!("{shown} is {what}") }
        } else {
            PolicyDecision::Allow
        }
    }

    // ── approvals ───────────────────────────────────────────────────────────

    /// Record "Allow always" for `signature` (compound signatures joined by
    /// [`SIGNATURE_SEPARATOR`] are split). Returns the approvals to persist
    /// (the daemon stores `Category`/`Global` ones). `Once` records nothing.
    pub fn approve(&self, scope: PermissionScope, agent: AgentId, category: CategoryId, signature: &str) -> Vec<Approval> {
        if scope == PermissionScope::Once {
            return Vec::new();
        }
        let out: Vec<Approval> = signature
            .split(SIGNATURE_SEPARATOR)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Approval::new(scope, agent, category, s))
            .collect();
        let mut ap = self.inner.approvals.write();
        for a in &out {
            if let Some(set) = ap.set_mut(a) {
                set.insert(&a.signature);
            }
        }
        out
    }

    /// Add one stored approval.
    pub fn add_approval(&self, approval: Approval) {
        let mut ap = self.inner.approvals.write();
        if let Some(set) = ap.set_mut(&approval) {
            set.insert(&approval.signature);
        }
    }

    /// Bulk-load persisted approvals (on daemon start).
    pub fn load_approvals(&self, approvals: impl IntoIterator<Item = Approval>) {
        let mut ap = self.inner.approvals.write();
        for a in approvals {
            if let Some(set) = ap.set_mut(&a) {
                set.insert(&a.signature);
            }
        }
    }

    /// Remove an approval. Returns whether it existed.
    pub fn revoke(&self, approval: &Approval) -> bool {
        let mut ap = self.inner.approvals.write();
        match ap.set_mut(approval) {
            Some(set) => set.remove(&approval.signature),
            None => false,
        }
    }

    /// Drop all `Agent`-scope approvals of an agent (when it is removed).
    pub fn forget_agent(&self, agent: AgentId) {
        let mut ap = self.inner.approvals.write();
        ap.agent.remove(&agent);
        ap.acts_for.remove(&agent);
    }

    /// `agent` works for `other` (an agent of a workflow for its orchestrator): what `other` is always allowed, it may too,
    /// as long as `other` is allowed it.
    pub fn act_for(&self, agent: AgentId, other: AgentId) {
        self.inner.approvals.write().acts_for.insert(agent, other);
    }

    /// The approvals of [`Policy::approvals`] with `Agent` scope that count for `agent`.
    pub fn is_for(&self, approval: &Approval, agent: AgentId) -> bool {
        approval.agent.is_some_and(|a| a == agent || self.inner.approvals.read().acts_for.get(&agent) == Some(&a))
    }

    pub fn is_approved(&self, agent: AgentId, category: CategoryId, signature: &str) -> bool {
        self.inner.approvals.read().matches(agent, category, signature)
    }

    /// Every approval currently held.
    pub fn approvals(&self) -> Vec<Approval> {
        let ap = self.inner.approvals.read();
        let mut out = Vec::new();
        for s in &ap.global.exact {
            out.push(Approval { scope: PermissionScope::Global, agent: None, category: None, signature: s.clone() });
        }
        for (c, set) in &ap.category {
            for s in &set.exact {
                out.push(Approval { scope: PermissionScope::Category, agent: None, category: Some(*c), signature: s.clone() });
            }
        }
        for (a, set) in &ap.agent {
            for s in &set.exact {
                out.push(Approval { scope: PermissionScope::Agent, agent: Some(*a), category: None, signature: s.clone() });
            }
        }
        out.sort_by(|a, b| a.signature.cmp(&b.signature));
        out
    }

    // ── evaluation ──────────────────────────────────────────────────────────

    fn evaluate(&self, ctx: &CommandCtx, cwd: &Path, command: &str) -> (Analysis, Vec<(PathBuf, PathBuf)>) {
        let parsed = parse_in(command, &ctx.env);
        let rules = self.inner.rules.read().clone();
        let zones = Zones { own: ctx.own_dirs.iter().flat_map(|d| workspace_roots(d)).collect(), ..Zones::new(&ctx.workdir) };
        let enclosed = self.inner.enclosed.load(Ordering::SeqCst) && ctx.mode != PermissionMode::ReadOnly;
        let analysis = evaluate_parsed(&zones, ctx, cwd, command, &parsed, &rules, enclosed);
        (analysis, zones.deps.into_inner())
    }
}

/// Filesystem zones for one evaluation.
pub(crate) struct Zones {
    roots: Vec<PathBuf>,
    /// [`CommandCtx::own_dirs`].
    own: Vec<PathBuf>,
    /// Where the working copies of the project are (`…/categories/<id>/work`).
    copies: Vec<PathBuf>,
    /// In small letters.
    secrets: Vec<PathBuf>,
    data: Vec<PathBuf>,
    /// Symlink resolutions performed (lexical → resolved), for cache validation.
    pub(crate) deps: RefCell<Vec<(PathBuf, PathBuf)>>,
}

/// How bad a zone is for a write (higher = stricter).
fn zone_rank(z: Zone) -> u8 {
    match z {
        Zone::Device | Zone::Workspace | Zone::Temp => 0,
        Zone::Outside => 1,
        Zone::Protected | Zone::Copy => 2,
        Zone::Secret => 3,
    }
}

impl Zones {
    pub(crate) fn new(workdir: &Path) -> Self {
        let data = workspace_roots(&mlc_protocol::paths::data_dir());
        let copies = workdir.parent().filter(|p| p.file_name().is_some_and(|n| n == "work") && within_any(p, &data));
        Zones {
            roots: workspace_roots(workdir),
            own: Vec::new(),
            copies: copies.map(workspace_roots).unwrap_or_default(),
            secrets: secret_dirs().iter().map(|d| small(d)).collect(),
            data,
            deps: RefCell::new(Vec::new()),
        }
    }

    /// Symlink-resolved form of `p` (recorded as a cache dependency).
    fn real(&self, p: &Path) -> PathBuf {
        if let Some((_, r)) = self.deps.borrow().iter().find(|(l, _)| l == p) {
            return r.clone();
        }
        let r = real_path(p);
        self.deps.borrow_mut().push((p.to_path_buf(), r.clone()));
        r
    }

    fn secret_lexical(&self, p: &Path) -> bool {
        crate::pathutil::is_within_secrets(p, &self.secrets)
    }

    /// Credential location, lexically or once symlinks are resolved?
    fn is_secret(&self, p: &Path) -> bool {
        if self.secret_lexical(p) {
            return true;
        }
        let r = self.real(p);
        r != p && self.secret_lexical(&r)
    }

    fn zone_lexical(&self, p: &Path) -> Zone {
        let s = p.to_string_lossy();
        if is_harmless_device(&s) {
            Zone::Device
        } else if self.secret_lexical(p) {
            Zone::Secret
        } else if within_any(p, &self.roots) {
            Zone::Workspace
        } else if within_any(p, &self.copies) {
            Zone::Copy
        } else if within_any(p, &self.own) {
            Zone::Temp
        } else if within_any(p, &self.data) {
            Zone::Protected // other agents' workspaces, VCS store, database
        } else if is_temp_path(p) {
            Zone::Temp
        } else if s.starts_with("/dev/") || is_protected_path(p) {
            Zone::Protected
        } else {
            Zone::Outside
        }
    }

    /// Zone of `p`: the stricter of its lexical and its symlink-resolved
    /// form, with the path that produced it.
    fn zone(&self, p: &Path) -> (Zone, PathBuf) {
        let lex = self.zone_lexical(p);
        if lex == Zone::Device || lex == Zone::Secret {
            return (lex, p.to_path_buf());
        }
        let r = self.real(p);
        if r == p {
            return (lex, r);
        }
        let real = self.zone_lexical(&r);
        if zone_rank(real) > zone_rank(lex) { (real, r) } else { (lex, p.to_path_buf()) }
    }

    /// A file of the workspace that decides what other programs run, under this name or where its links lead?
    fn sensitive(&self, workdir: &Path, p: &Path) -> Option<&'static str> {
        let named = (self.zone(p).0 == Zone::Workspace).then(|| sensitive_workspace_file(workdir, p)).flatten();
        named.or_else(|| sensitive_workspace_file(workdir, &self.real(p)))
    }

    /// Writable without asking (in a writing mode)?
    fn inside(&self, p: &Path) -> bool {
        matches!(self.zone(p).0, Zone::Workspace | Zone::Temp | Zone::Device)
    }

    /// Check one resolved write path. `Err` = deny.
    fn check_write_path(&self, p: &Path, is_dir: bool, mode: PermissionMode, what: &str, needs: &mut Vec<Need>) -> Result<(), String> {
        let (zone, at) = self.zone(p);
        let via = if at != p { format!(" (through the symlink {})", p.display()) } else { String::new() };
        let p = at.as_path();
        // Approvals are keyed on the parent directory, except where that would be
        // too broad (`/`, `$HOME`) or the location is protected (exact path).
        let dir_sig = || {
            let parent = p.parent().unwrap_or(p);
            let broad = parent == Path::new("/") || home().is_some_and(|h| parent == h);
            let target = if is_dir { p } else if !broad && zone == Zone::Outside { parent } else { p };
            format!("write {}", target.display())
        };
        match zone {
            Zone::Device => {}
            Zone::Secret => return Err(format!("{what} {}{via} touches a credential location", p.display())),
            Zone::Workspace | Zone::Temp => {
                if mode == PermissionMode::ReadOnly {
                    needs.push(Need {
                        signature: dir_sig(),
                        reason: format!("read-only mode: {what} {}", p.display()),
                        strict: false,
                    });
                }
            }
            Zone::Protected | Zone::Copy => needs.push(Need {
                signature: dir_sig(),
                reason: format!(
                    "{what} {}{via} is {}",
                    p.display(),
                    if zone == Zone::Copy { "another agent's working copy" } else { "a protected location" }
                ),
                strict: true,
            }),
            Zone::Outside => needs.push(Need {
                signature: dir_sig(),
                reason: format!("{what} {}{via} is outside the workspace", p.display()),
                strict: false,
            }),
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Zone {
    Device,
    Secret,
    Workspace,
    Temp,
    /// Another agent's working copy of the same project.
    Copy,
    Protected,
    Outside,
}

/// Files inside the workspace that configure tools running outside the
/// policy (Claude Code settings/hooks, MCP servers, git hooks).
fn sensitive_workspace_file(workdir: &Path, p: &Path) -> Option<&'static str> {
    let roots = workspace_roots(workdir);
    let rel = roots.iter().find_map(|r| p.strip_prefix(r).ok())?;
    let rel = rel.to_string_lossy().to_ascii_lowercase(); // as the disk reads it
    let mut parts = rel.split('/');
    sensitive_name(parts.next()?, parts.next())
}

/// `name` in the root of a workspace, and what follows it.
fn sensitive_name(name: &str, next: Option<&str>) -> Option<&'static str> {
    match name {
        ".claude" => Some("Claude Code settings"),
        ".mcp.json" => Some("the MCP server configuration"),
        ".git" if matches!(next, Some("hooks") | Some("config")) => Some("git hooks/config"),
        ".vscode" | ".idea" => Some("editor configuration"),
        _ => None,
    }
}

/// The hooks that git runs (githooks(5)): a file in `.git/hooks` with another name does nothing.
const GIT_HOOKS: &[&str] = &[
    "applypatch-msg", "pre-applypatch", "post-applypatch", "pre-commit", "pre-merge-commit", "prepare-commit-msg", "commit-msg",
    "post-commit", "pre-rebase", "post-checkout", "post-merge", "pre-push", "pre-receive", "update", "proc-receive", "post-receive",
    "post-update", "reference-transaction", "push-to-checkout", "pre-auto-gc", "post-rewrite", "sendemail-validate",
    "fsmonitor-watchman", "post-index-change",
];

/// Such a file anywhere in `path`, of which the beginning may be unknown.
fn names_sensitive(path: &str) -> Option<&'static str> {
    let path = path.to_ascii_lowercase();
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    parts.iter().enumerate().find_map(|(i, p)| sensitive_name(p, parts.get(i + 1).copied()))
}

/// What a write to `path` may change when the folder it starts from is unknown: that may be the workspace, or `.git`,
/// `.git/hooks` or `.claude` itself. Only files that make other programs run something.
fn may_be_sensitive(path: &str) -> Option<&'static str> {
    let small = path.to_ascii_lowercase();
    let parts: Vec<&str> = small.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    names_sensitive(path).or(match parts.as_slice() {
        ["settings.json" | "settings.local.json"] => Some("Claude Code settings"),
        ["config"] => Some("git hooks/config"),
        [hook] | ["hooks", hook] if GIT_HOOKS.contains(hook) => Some("git hooks/config"),
        _ => None,
    })
}

/// Would writes through a link to `path` change one of those files?
fn holds_sensitive(path: &str) -> Option<&'static str> {
    let git = path.trim_end_matches('/').rsplit('/').next().is_some_and(|n| n.eq_ignore_ascii_case(".git"));
    if git { Some("git hooks/config") } else { names_sensitive(path) }
}

/// The end of a path that is certain, when what the shell puts in stands before it (`"$(…)/a/b"` → `/a/b`).
fn certain_tail(path: &str) -> &str {
    let tail = path.rfind([')', '}', '`']).map_or(path, |i| &path[i + 1..]);
    if tail.contains(char::is_whitespace) { "" } else { tail }
}

fn via_note(cmd: &SimpleCommand) -> String {
    if cmd.via.is_empty() { String::new() } else { format!(" (inside `{}`)", cmd.via.join(" → ")) }
}

/// Static prefix of a dynamic path (`/etc/$X` → `/etc/`), if it is absolute.
fn static_prefix(path: &str) -> Option<&str> {
    let end = path.find(['$', '`', '*', '?', '[', '{']).unwrap_or(path.len());
    let pre = &path[..end];
    let dir_end = pre.rfind('/')?;
    let pre = &pre[..=dir_end];
    (pre.starts_with('/')).then_some(pre)
}

fn looks_like_path(a: &str) -> bool {
    a.contains('/') || a.starts_with('.') || a.starts_with('~')
}

/// Environment variables that make a command run other programs or load code.
fn dangerous_env(name: &str) -> bool {
    matches!(
        name,
        "PATH" | "LD_PRELOAD" | "LD_LIBRARY_PATH" | "DYLD_INSERT_LIBRARIES" | "DYLD_LIBRARY_PATH"
            | "DYLD_FRAMEWORK_PATH" | "BASH_ENV" | "ENV" | "PROMPT_COMMAND" | "PAGER" | "MANPAGER" | "GIT_PAGER"
            | "LESSOPEN" | "LESSCLOSE" | "EDITOR" | "VISUAL" | "GIT_EDITOR" | "GIT_SEQUENCE_EDITOR"
            | "GIT_EXTERNAL_DIFF" | "GIT_SSH" | "GIT_SSH_COMMAND" | "GIT_ASKPASS" | "SSH_ASKPASS" | "GIT_PROXY_COMMAND"
            | "GIT_EXEC_PATH" | "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_PARAMETERS" | "PERL5OPT"
            | "PERL5LIB" | "RUBYOPT" | "NODE_OPTIONS" | "PYTHONSTARTUP" | "PYTHONPATH" | "PYTHONHOME"
            | "SHELLOPTS" | "BASHOPTS" | "IFS" | "HOME" | "ZDOTDIR" | "CDPATH"
    ) || name.starts_with("GIT_CONFIG_KEY_")
        || name.starts_with("GIT_CONFIG_VALUE_")
        || name.starts_with("BASH_FUNC_")
}

/// `PATH=$PATH:…` only appends: it cannot shadow existing commands.
fn appends_to_path(name: &str, value: &str) -> bool {
    name == "PATH" && (value.starts_with("$PATH:") || value.starts_with("${PATH}:") || value == "$PATH" || value == "${PATH}")
}

/// Sources of `ln` / `cp -l|-s` links, and the directory a relative
/// symbolic-link source is resolved against.
struct LinkSpec {
    /// Their places in `argv`.
    sources: Vec<usize>,
    symbolic: bool,
    /// Where the link is created (relative symbolic sources resolve here).
    link_dir: Option<String>,
    /// The link name, when a single link is created at a known path.
    link_name: Option<String>,
}

fn link_spec(cmd: &SimpleCommand) -> Option<LinkSpec> {
    let name = cmd.name();
    let args = cmd.args();
    let short = |c: char| args.iter().take_while(|a| *a != "--").any(|a| a.starts_with('-') && !a.starts_with("--") && a[1..].contains(c));
    let long = |l: &str| args.iter().any(|a| a == l);
    let symbolic = match name {
        "ln" | "gln" => short('s') || long("--symbolic"),
        "cp" | "gcp" if short('l') || long("--link") => false,
        "cp" | "gcp" if short('s') || long("--symbolic-link") => true,
        _ => return None,
    };
    let with_value = ["-S", "--suffix", "-t", "--target-directory"];
    let pos: Vec<(usize, &str)> = positionals(cmd, &with_value);
    let tdir = args.iter().position(|a| a == "-t" || a == "--target-directory").and_then(|i| args.get(i + 1).cloned())
        .or_else(|| args.iter().find_map(|a| a.strip_prefix("--target-directory=").map(str::to_string)));
    let all: Vec<usize> = pos.iter().map(|(i, _)| *i).collect();
    let (sources, link_dir, link_name) = if let Some(t) = tdir {
        (all, Some(t), None)
    } else if pos.len() == 1 && matches!(name, "ln" | "gln") {
        (all, None, None)
    } else if pos.len() >= 2 {
        let (last_i, last) = *pos.last().unwrap();
        (all[..all.len() - 1].to_vec(), None, (!cmd.arg_is_dynamic(last_i)).then(|| last.to_string()))
    } else {
        return None;
    };
    Some(LinkSpec { sources, symbolic, link_dir, link_name })
}

/// So many places are followed; behind that, the folder counts as unknown.
const MAX_PLACES: usize = 24;

/// Current directory as tracked through `cd`/`pushd`/`popd`.
struct Cwd {
    cur: PathBuf,
    /// Where the command may be instead: a `cd` moves nobody when it fails, or in a subshell, a pipe or the background.
    others: Vec<PathBuf>,
    /// Every `cd` has worked when the next command runs: there is nothing but `&&`.
    sure: bool,
    /// False after a `cd` whose target cannot be resolved statically.
    known: bool,
    old: Option<(PathBuf, bool)>,
    stack: Vec<(PathBuf, bool)>,
}

impl Cwd {
    /// `to`: what the `cd` was given, when that is known.
    fn moved(&mut self, from: PathBuf, to: Option<&str>) {
        if self.sure {
            return;
        }
        let there: Vec<PathBuf> = to.map(|t| self.others.iter().chain([&from]).map(|o| normalize(o, t)).collect()).unwrap_or_default();
        for p in std::iter::once(from).chain(there) {
            if !self.others.contains(&p) {
                self.others.push(p);
            }
        }
        if self.others.len() > MAX_PLACES {
            self.known = false;
        }
    }
    /// The places that `path` may name besides the one it seems to.
    fn elsewhere<'a>(&'a self, path: &'a str) -> impl Iterator<Item = PathBuf> + 'a {
        let relative = !path.starts_with(['/', '~']);
        self.others.iter().filter(move |o| relative && **o != self.cur).take(MAX_PLACES).map(move |o| normalize(o, path))
    }
    fn set(&mut self, p: PathBuf, known: bool) {
        self.old = Some((std::mem::replace(&mut self.cur, p), self.known));
        self.known = known;
    }
}

/// `enclosed`: the sandbox bounds what the command writes, and the mode may write ([`Policy::set_enclosed`]).
fn evaluate_parsed(zones: &Zones, ctx: &CommandCtx, cwd: &Path, command: &str, parsed: &Parsed, rules: &RuleSet, enclosed: bool) -> Analysis {
    let mode = ctx.mode;
    let mut needs: Vec<Need> = Vec::new();
    let start = lexical(&if cwd.is_absolute() { cwd.to_path_buf() } else { ctx.workdir.join(cwd) });
    let sure = !command.replace("&&", "").contains([';', '|', '&', '\n', '(', '{', '`']);
    let mut wd = Cwd { cur: start, others: Vec::new(), sure, known: true, old: None, stack: Vec::new() };
    let raw_sig = exact(command);
    let unknown_cwd_need = |what: &str| Need {
        signature: raw_sig.clone(),
        reason: format!("{what} after a `cd` whose target cannot be resolved, so the policy cannot tell where it lands"),
        strict: true,
    };

    if parsed.syntax_error {
        needs.push(Need {
            signature: raw_sig.clone(),
            reason: "the command has a syntax error, so it cannot be fully analyzed".into(),
            strict: true,
        });
    }
    if zones.is_secret(&wd.cur) {
        return Analysis::Deny { reason: format!("running in {} (a credential location)", wd.cur.display()) };
    }

    for cmd in &parsed.fetched {
        let line = if cmd.opaque.is_some() { cmd.source.clone() } else { cmd.line() };
        let unlocked = || rules.find(&line, mode).is_some_and(|r| r.unlock && r.decision != RuleDecision::Deny);
        let reason = match (rules.blocked_line(&line), classify(cmd, &parsed.functions, rules)) {
            (Some(b), _) => b.deny_line(),
            (None, Class::Locked(reason)) => reason,
            (None, Class::Deny(reason)) if rules.blocked(cmd.name()).is_some() && !unlocked() => reason,
            _ => continue,
        };
        return Analysis::Deny { reason: format!("{reason}{}", via_note(cmd)) };
    }

    // A link was made in this command to a place that is not known: a path through it leads there.
    let mut unknown_link = false;
    // Any link was made in this command: a path that is not there yet may lead elsewhere.
    let mut linked = false;

    for cmd in &parsed.commands {
        let name = cmd.name();
        let sig = signature(cmd);

        // Going by its name, it is a tool that only reads. This mode asks unless it is certainly that one.
        if mode == PermissionMode::ReadOnly && cmd.unsure_program && cmd.opaque.is_none() {
            needs.push(Need {
                signature: raw_sig.clone(),
                reason: format!("read-only mode: it is not certain which program `{}` is", cmd.program),
                strict: true,
            });
        }

        // `cd` changes where relative paths point.
        if cmd.opaque.is_none() && cmd.unsure_program && matches!(name, "cd" | "pushd" | "popd") {
            wd.known = false; // the shell's own `cd`, or a program that is only called like it
            continue;
        }
        if cmd.opaque.is_none() && matches!(name, "cd" | "pushd" | "popd") {
            let target = cmd.argv.iter().enumerate().skip(1).find(|(_, a)| !a.starts_with('-') || a.as_str() == "-");
            let from = wd.cur.clone();
            match (name, target) {
                ("popd", _) => match wd.stack.pop() {
                    Some((p, k)) => wd.set(p, k),
                    None => wd.known = false,
                },
                (_, None) if name == "pushd" => {
                    // `pushd` alone swaps the top two entries.
                    match wd.stack.pop() {
                        Some((p, k)) => {
                            let prev = (wd.cur.clone(), wd.known);
                            wd.set(p, k);
                            wd.stack.push(prev);
                        }
                        None => wd.known = false,
                    }
                }
                (_, None) => match home() {
                    Some(h) => wd.set(h, true),
                    None => wd.known = false,
                },
                (_, Some((i, a))) => {
                    if name == "pushd" {
                        wd.stack.push((wd.cur.clone(), wd.known));
                    }
                    if a == "-" {
                        match wd.old.clone() {
                            Some((p, k)) => wd.set(p, k),
                            None => wd.known = false,
                        }
                    } else if cmd.arg_is_dynamic(i) {
                        let p = wd.cur.clone();
                        wd.set(p, false);
                    } else if a.starts_with('/') {
                        wd.set(normalize(&wd.cur, a), true);
                    } else {
                        let k = wd.known;
                        wd.set(normalize(&wd.cur, a), k);
                    }
                }
            }
            wd.moved(from, target.filter(|(i, a)| a.as_str() != "-" && !cmd.arg_is_dynamic(*i)).map(|(_, a)| a.as_str()));
            if wd.known && zones.is_secret(&wd.cur) {
                return Analysis::Deny { reason: format!("`cd` into {} (a credential location)", wd.cur.display()) };
            }
            continue;
        }
        let cur = wd.cur.clone();

        // Dangerous environment assignments (`PATH=./bin cat`, `export PAGER=…`).
        let mut env_names: Vec<&str> =
            cmd.env.iter().filter(|(k, v)| !appends_to_path(k, v)).map(|(k, _)| k.as_str()).collect();
        if cmd.opaque.is_none() && matches!(name, "export" | "declare" | "typeset" | "readonly" | "local" | "set" | "alias" | "enable" | "hash") {
            for a in cmd.args() {
                if let Some((k, v)) = a.split_once('=')
                    && !appends_to_path(k, v)
                {
                    env_names.push(k);
                }
            }
            if matches!(name, "alias" | "enable") && cmd.args().iter().any(|a| a.contains('=') || a == "-f") {
                needs.push(Need { signature: sig.clone(), reason: format!("`{name}` changes what later commands run"), strict: true });
            }
            if name == "hash" && cmd.args().iter().any(|a| a == "-p") {
                needs.push(Need { signature: sig.clone(), reason: "`hash -p` changes what later commands run".into(), strict: true });
            }
        }
        if let Some(k) = env_names.iter().find(|k| dangerous_env(k)) {
            needs.push(Need {
                signature: format!("env {k}"),
                reason: format!("sets `{k}`, which changes which programs or code run"),
                strict: false,
            });
        }

        // …or to one of those that not every sandbox closes, as far as the certain end of the path tells.
        let unknown_place = !wd.known || linked;
        let may_be_secret = |path: &str, dynamic: bool| match dynamic {
            true => may_be_open_secret(certain_tail(path)),
            false => (linked || unknown_place && !path.starts_with(['/', '~'])) && may_be_open_secret(path),
        };
        let secret_need = |path: &str| Need {
            signature: raw_sig.clone(),
            reason: format!("`{name}` accesses {path}, which may be a credential location: the policy cannot tell its folder"),
            strict: true,
        };

        // Arguments and redirect sources pointing into credential locations.
        for (i, a) in cmd.argv.iter().enumerate().skip(1) {
            if cmd.opaque.is_some() {
                continue;
            }
            let val = match a.split_once('=') {
                Some((k, v)) if k.starts_with('-') => v,
                _ => a.as_str(),
            };
            if may_be_secret(val, cmd.arg_is_dynamic(i)) {
                needs.push(secret_need(val));
            }
            if cmd.arg_is_dynamic(i) {
                continue;
            }
            if looks_like_path(val) && (zones.is_secret(&normalize(&cur, val)) || wd.elsewhere(val).any(|p| zones.is_secret(&p))) {
                return Analysis::Deny {
                    reason: format!(
                        "`{name}` accesses {val}, a credential location. Instead: if you need a key, ask the owner to add it in Settings → Providers."
                    ),
                };
            }
        }
        for r in cmd.redirects.iter().filter(|r| matches!(r.kind, RedirectKind::Read | RedirectKind::ReadWrite)) {
            if !r.dynamic && (zones.is_secret(&normalize(&cur, &r.target)) || wd.elsewhere(&r.target).any(|p| zones.is_secret(&p))) {
                return Analysis::Deny { reason: format!("reads {}, a credential location", r.target) };
            }
            if may_be_secret(&r.target, r.dynamic) {
                needs.push(secret_need(&r.target));
            }
        }

        // A program given by path that is (a link to) a blocked binary.
        if cmd.opaque.is_none() && cmd.program.contains('/') && !cmd.arg_is_dynamic(0) {
            let real = zones.real(&normalize(&cur, &cmd.program));
            if let Some(base) = real.file_name().and_then(|n| n.to_str())
                && let Some(b) = rules.blocked(base)
                && (b.hard() || !rules.find(&cmd.line(), mode).is_some_and(|r| r.unlock && r.decision != RuleDecision::Deny))
            {
                let reason = if crate::parse::basename(&cmd.program) == base {
                    b.deny_line()
                } else {
                    format!("`{}` is `{}`. {}", cmd.program, real.display(), b.deny_line())
                };
                return Analysis::Deny { reason };
            }
        }

        // The owner's blocks with spaces (`git push --force*`): a hard deny in every mode.
        let line = if cmd.opaque.is_some() { cmd.source.clone() } else { cmd.line() };
        if let Some(b) = rules.blocked_line(&line) {
            return Analysis::Deny { reason: format!("{}{}", b.deny_line(), via_note(cmd)) };
        }

        // `cd /bin && cp rm x`: the same as `cp /bin/rm x`.
        for (i, file) in copied(cmd).into_iter().filter(|(i, a)| !a.contains('/') && !cmd.arg_is_dynamic(*i)) {
            let Some(b) = rules.blocked(file).filter(|_| i + 1 < cmd.argv.len()) else { continue };
            if !wd.known {
                needs.push(unknown_cwd_need(&format!("`{name}` copies or links `{file}`, a blocked program,")));
            } else if !zones.inside(&normalize(&cur, file)) {
                return Analysis::Deny { reason: renames_blocked(cmd, file, &b) };
            }
        }

        // Built-in classification, then user rules (which never relax a critical or the owner's own block).
        let mut class = classify(cmd, &parsed.functions, rules);
        if let Class::Locked(reason) = class {
            return Analysis::Deny { reason: format!("{reason}{}", via_note(cmd)) };
        }
        if let Some(rule) = rules.find(&line, mode) {
            let hard = matches!(class, Class::Deny(_));
            class = match rule.decision {
                RuleDecision::Deny => Class::Deny(
                    rule.reason.clone().unwrap_or_else(|| format!("denied by policy rule `{}`", rule.pattern)),
                ),
                _ if hard && !rule.unlock => class,
                _ if cmd.opaque.is_some() => class, // only deny rules apply to unanalyzable commands
                RuleDecision::Allow => Class::ReadOnly,
                RuleDecision::Ask => Class::Strict(
                    rule.reason.clone().unwrap_or_else(|| format!("policy rule `{}` requires approval", rule.pattern)),
                ),
            };
        }
        let (is_dev, only_reads) = (class == Class::Dev, class == Class::ReadOnly);
        match class {
            Class::Deny(reason) | Class::Locked(reason) => return Analysis::Deny { reason: format!("{reason}{}", via_note(cmd)) },
            Class::ReadOnly => {}
            Class::Dev => {
                if mode == PermissionMode::ReadOnly {
                    needs.push(Need {
                        signature: sig.clone(),
                        reason: format!("read-only mode: `{name}` may modify files"),
                        strict: false,
                    });
                }
            }
            Class::Ask(reason) => needs.push(Need { signature: sig.clone(), reason: format!("{reason}{}", via_note(cmd)), strict: false }),
            Class::Strict(reason) => needs.push(Need { signature: sig.clone(), reason: format!("{reason}{}", via_note(cmd)), strict: true }),
        }

        // Write targets.
        // The sandbox does not guard these files: they are in the workspace.
        let sensitive_need = |path: &str, what: &str| Need {
            signature: raw_sig.clone(),
            reason: format!("`{name}` writes {path}, which may change {what}: the policy cannot tell its folder"),
            strict: true,
        };
        for t in write_targets(cmd) {
            let relative = !(t.path.starts_with('/') || t.path.starts_with('~'));
            let path = if t.dynamic {
                match static_prefix(&t.path) {
                    Some(pre) => normalize(&cur, pre),
                    None if enclosed && let Some(what) = names_sensitive(certain_tail(&t.path)) => {
                        needs.push(sensitive_need(&t.path, what));
                        continue;
                    }
                    // Relative or variable-rooted: the sandbox enforces the workspace boundary.
                    None if !wd.known && !enclosed => {
                        needs.push(unknown_cwd_need(&format!("`{name}` writes {}", t.path)));
                        continue;
                    }
                    None => continue,
                }
            } else {
                if relative && !wd.known && !is_harmless_device(&t.path) {
                    if !enclosed {
                        needs.push(unknown_cwd_need(&format!("`{name}` writes {}", t.path)));
                    } else if let Some(what) = may_be_sensitive(&t.path) {
                        needs.push(sensitive_need(&t.path, what));
                    }
                    continue;
                }
                // Through a link of this command: `l/settings.json` is `settings.json` in a folder nobody knows.
                if unknown_link && relative
                    && let Some(what) = t.path.split_once('/').and_then(|(_, p)| may_be_sensitive(p))
                {
                    needs.push(sensitive_need(&t.path, what));
                }
                normalize(&cur, &t.path)
            };
            if let Err(reason) = zones.check_write_path(&path, t.dynamic, mode, &format!("`{name}` writes"), &mut needs) {
                return Analysis::Deny { reason };
            }
            if !t.dynamic && let Some(what) = zones.sensitive(&ctx.workdir, &path) {
                needs.push(Need {
                    signature: format!("write {}", path.display()),
                    reason: format!("`{name}` writes {}, which changes {what}", path.display()),
                    strict: true,
                });
            } else if !t.dynamic && linked && let Some(what) = names_sensitive(&t.path) {
                needs.push(sensitive_need(&t.path, what));
            } else if !t.dynamic && let Some(what) = wd.elsewhere(&t.path).find_map(|p| zones.sensitive(&ctx.workdir, &p)) {
                needs.push(sensitive_need(&t.path, what));
            }
        }

        // Links: writes through a link land on its source, so a link to a
        // location outside the workspace counts as a write there.
        if cmd.opaque.is_none()
            && let Some(spec) = link_spec(cmd)
        {
            let link_dir: Option<PathBuf> = match (&spec.link_dir, &spec.link_name) {
                (Some(d), _) => Some(normalize(&cur, d)),
                (None, Some(n)) => {
                    let p = normalize(&cur, n);
                    let r = zones.real(&p);
                    Some(if r.is_dir() { p } else { p.parent().map(Path::to_path_buf).unwrap_or(p) })
                }
                (None, None) => Some(cur.clone()),
            };
            linked = true;
            for i in spec.sources {
                let (src, dynamic) = (&cmd.argv[i], cmd.arg_is_dynamic(i));
                // Where it points to is the sandbox's business; that it is no blocked program under another name is ours.
                let only_the_place = enclosed && cmd.file_name(i).is_some_and(|n| rules.blocked(n).is_none());
                let base = if spec.symbolic { link_dir.clone().unwrap_or_else(|| cur.clone()) } else { cur.clone() };
                let relative = !(src.starts_with('/') || src.starts_with('~'));
                let sensitive_link = |what: &str| Need {
                    signature: raw_sig.clone(),
                    reason: format!("`{name}` links to {src}: writes through the link change {what}"),
                    strict: true,
                };
                let path = if dynamic {
                    if let Some(what) = holds_sensitive(certain_tail(src)) {
                        needs.push(sensitive_link(what));
                    }
                    unknown_link = true;
                    match static_prefix(src) {
                        Some(pre) => normalize(&base, pre),
                        None if only_the_place => continue,
                        None => {
                            needs.push(Need {
                                signature: raw_sig.clone(),
                                reason: format!("`{name}` links to `{src}`, which cannot be resolved statically"),
                                strict: true,
                            });
                            continue;
                        }
                    }
                } else if relative && !wd.known {
                    if !only_the_place {
                        needs.push(unknown_cwd_need(&format!("`{name}` links to {src}")));
                    } else if let Some(what) = holds_sensitive(src) {
                        needs.push(sensitive_link(what));
                    }
                    unknown_link = true;
                    continue;
                } else {
                    normalize(&base, src)
                };
                let (zone, at) = zones.zone(&path);
                match zone {
                    Zone::Workspace if !dynamic => {
                        let git = zones.roots.iter().any(|r| small(&path) == small(&r.join(".git")));
                        if let Some(what) = zones.sensitive(&ctx.workdir, &path).or(git.then_some("git hooks/config")) {
                            needs.push(sensitive_link(what));
                        }
                    }
                    Zone::Device | Zone::Workspace | Zone::Temp => {}
                    Zone::Secret => {
                        return Analysis::Deny { reason: format!("`{name}` links to {}, a credential location", at.display()) };
                    }
                    Zone::Copy if only_the_place => {}
                    Zone::Outside | Zone::Protected | Zone::Copy => needs.push(Need {
                        signature: format!("link {}", at.display()),
                        reason: format!(
                            "`{name}` links to {}, outside the workspace: writes through the link would land there",
                            at.display()
                        ),
                        strict: zone != Zone::Outside || dynamic,
                    }),
                }
            }
        }

        // Code that a command runs can read what stands in a folder nobody knows.
        if unknown_place && !only_reads {
            let mut texts = cmd.args().iter().chain(cmd.redirects.iter().filter(|r| r.is_stdin_text()).map(|r| &r.target));
            if let Some(t) = texts.find(|t| mentions_open_secret(t)) {
                needs.push(secret_need(&crate::skill_scan::sanitize_excerpt(t)));
            }
        }

        // Dev tools write into their working directory.
        if is_dev {
            if !wd.known {
                if !enclosed {
                    needs.push(unknown_cwd_need(&format!("`{name}` runs")));
                }
            } else if !(zones.inside(&cur) || enclosed && zones.zone(&cur).0 == Zone::Copy)
                && let Err(reason) = zones.check_write_path(&cur, true, mode, &format!("`{name}` runs in"), &mut needs)
            {
                return Analysis::Deny { reason };
            }
        }
    }

    // Deduplicate by signature; a strict need wins over a lax one.
    let mut merged: Vec<Need> = Vec::with_capacity(needs.len());
    for mut n in needs {
        n.signature = whole(n.signature);
        match merged.iter_mut().find(|m| m.signature == n.signature) {
            Some(m) => m.strict |= n.strict,
            None => merged.push(n),
        }
    }
    Analysis::Needs { needs: merged }
}
