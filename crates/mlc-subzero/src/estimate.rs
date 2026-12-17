//! Timeout estimation. estimate = max(rule, p95(history) × 2).
//!
//! * Rules: `subzero/rules.toml` (user-editable; written with [`DEFAULT_RULES`]
//!   on first start). Each rule matches a signature glob or argv shape and
//!   yields a duration or `unbounded`. Built-in argv rules: `timeout N cmd` → N,
//!   `sleep N` → N, `gtimeout`, and flags like `-f`/`--follow`/`--watch` → unbounded.
//! * History: `subzero/history.json`, last 32 durations per signature; p95 × 2
//!   once ≥ 3 samples.
//! * No estimate → `LifetimeKind::Unbounded` + `EstimateSource::Unknown`
//!   (shown in the GUI, never auto-closed).
//!
//! Order in [`Estimator::estimate`]: built-in argv rules (final), then the first
//! matching `rules.toml` rule (`unbounded` is final; a duration can be *raised*
//! by history, never lowered), then history alone, else unknown.

use mlc_protocol::subzero::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Shipped defaults, written to `rules.toml` when missing.
pub const DEFAULT_RULES: &str = include_str!("../assets/rules.toml");

/// Durations kept per signature.
pub const HISTORY_SAMPLES: usize = 32;
/// Samples needed before history is trusted.
pub const HISTORY_MIN_SAMPLES: usize = 3;
/// Signatures kept in `history.json` (least recently recorded are dropped).
pub const HISTORY_MAX_SIGNATURES: usize = 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    pub lifetime: LifetimeKind,
    pub source: EstimateSource,
    /// Expected duration from start (None for unbounded).
    pub timeout_ms: Option<u64>,
}

impl Estimate {
    fn bounded(ms: u64, source: EstimateSource) -> Self {
        Self { lifetime: LifetimeKind::Bounded, source, timeout_ms: Some(ms) }
    }
    fn unbounded(source: EstimateSource) -> Self {
        Self { lifetime: LifetimeKind::Unbounded, source, timeout_ms: None }
    }
    fn builtin_bounded(name: &str, ms: u64) -> Self {
        Self::bounded(ms, EstimateSource::Rule { pattern: format!("builtin:{name}") })
    }
    fn builtin_unbounded(name: &str) -> Self {
        Self::unbounded(EstimateSource::Rule { pattern: format!("builtin:{name}") })
    }
}

/// One parsed `[[rule]]`.
#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    /// Glob over the signature (`*` any run, `?` one char).
    pub pattern: String,
    /// `None` = unbounded.
    pub timeout: Option<Duration>,
}

#[derive(Deserialize)]
struct RulesFile {
    #[serde(default)]
    rule: Vec<RawRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    #[serde(rename = "match")]
    pattern: String,
    timeout: String,
}

/// Parse a `rules.toml` document.
pub fn parse_rules(text: &str) -> anyhow::Result<Vec<Rule>> {
    let f: RulesFile = toml::from_str(text)?;
    f.rule
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            anyhow::ensure!(!r.pattern.trim().is_empty(), "rule #{}: empty `match`", i + 1);
            let t = r.timeout.trim();
            let timeout = if t.eq_ignore_ascii_case("unbounded") {
                None
            } else {
                Some(parse_duration(t).ok_or_else(|| {
                    anyhow::anyhow!("rule #{} ({:?}): timeout {:?} is not a duration (\"90s\", \"10m\", \"2h\") or \"unbounded\"", i + 1, r.pattern, r.timeout)
                })?)
            };
            Ok(Rule { pattern: r.pattern.trim().to_string(), timeout })
        })
        .collect()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SigHistory {
    /// Last recorded (epoch ms), for eviction.
    updated_ms: u64,
    durations_ms: VecDeque<u64>,
}

#[derive(Deserialize)]
struct HistoryFile {
    #[allow(dead_code)]
    #[serde(default)]
    version: u32,
    signatures: HashMap<String, SigHistory>,
}

#[derive(Serialize)]
struct HistoryFileRef<'a> {
    version: u32,
    signatures: &'a HashMap<String, SigHistory>,
}

pub struct Estimator {
    dir: PathBuf,
    rules: Vec<Rule>,
    history: HashMap<String, SigHistory>,
    /// Strictly increasing stamp for `SigHistory::updated_ms` (≈ epoch ms).
    clock: u64,
    dirty: AtomicBool,
}

impl Estimator {
    /// Load rules (`rules.toml`, created from defaults if missing) and history.
    ///
    /// A broken `rules.toml` or `history.json` does not fail startup: the
    /// shipped rules / an empty history are used and a warning is logged.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let rules_path = dir.join("rules.toml");
        if !rules_path.exists() {
            crate::budget::write_atomic(&rules_path, DEFAULT_RULES.as_bytes())?;
        }
        let mut me = Self { dir: dir.to_path_buf(), rules: Vec::new(), history: HashMap::new(), clock: 0, dirty: AtomicBool::new(false) };
        if let Err(e) = me.reload_rules() {
            tracing::warn!(path = %rules_path.display(), "invalid rules.toml, using shipped defaults: {e:#}");
            me.rules = parse_rules(DEFAULT_RULES)?;
        }
        let hist_path = me.history_path();
        match std::fs::read(&hist_path) {
            Ok(bytes) => match serde_json::from_slice::<HistoryFile>(&bytes) {
                Ok(h) => {
                    me.history = h.signatures;
                    me.clock = me.history.values().map(|s| s.updated_ms).max().unwrap_or(0);
                    for s in me.history.values_mut() {
                        while s.durations_ms.len() > HISTORY_SAMPLES {
                            s.durations_ms.pop_front();
                        }
                    }
                }
                Err(e) => tracing::warn!(path = %hist_path.display(), "unreadable history, starting fresh: {e}"),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(path = %hist_path.display(), "cannot read history: {e}"),
        }
        Ok(me)
    }

    fn rules_path(&self) -> PathBuf { self.dir.join("rules.toml") }
    fn history_path(&self) -> PathBuf { self.dir.join("history.json") }

    /// Reload `rules.toml` (called when it changes). On error the previous
    /// rules stay in effect.
    pub fn reload_rules(&mut self) -> anyhow::Result<()> {
        let path = self.rules_path();
        let text = std::fs::read_to_string(&path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        self.rules = parse_rules(&text).map_err(|e| anyhow::anyhow!("{}: {e:#}", path.display()))?;
        Ok(())
    }

    /// Rules currently in effect.
    pub fn rules(&self) -> &[Rule] { &self.rules }

    /// Estimate for a process with no spawner deadline.
    pub fn estimate(&self, argv: &[String], signature: &str) -> Estimate {
        if let Some(e) = builtin(argv, 0) {
            return e;
        }
        let hist = self.history_estimate(signature);
        if let Some(rule) = self.rules.iter().find(|r| glob_match(&r.pattern, signature)) {
            let source = EstimateSource::Rule { pattern: rule.pattern.clone() };
            let Some(t) = rule.timeout else { return Estimate::unbounded(source) };
            let rule_ms = t.as_millis() as u64;
            return match hist {
                Some((p95, n)) if p95.saturating_mul(2) > rule_ms => {
                    Estimate::bounded(p95.saturating_mul(2), EstimateSource::History { p95_ms: p95, samples: n })
                }
                _ => Estimate::bounded(rule_ms, source),
            };
        }
        match hist {
            Some((p95, n)) => Estimate::bounded(p95.saturating_mul(2), EstimateSource::History { p95_ms: p95, samples: n }),
            None => Estimate::unbounded(EstimateSource::Unknown),
        }
    }

    /// `(p95_ms, samples)` once there are enough samples.
    fn history_estimate(&self, signature: &str) -> Option<(u64, u32)> {
        let h = self.history.get(signature)?;
        (h.durations_ms.len() >= HISTORY_MIN_SAMPLES).then(|| (p95(&h.durations_ms), h.durations_ms.len() as u32))
    }

    /// Record an observed run (exited normally) for `signature`.
    pub fn record(&mut self, signature: &str, duration_ms: u64) {
        if signature.trim().is_empty() {
            return;
        }
        self.clock = mlc_protocol::now_ms().max(self.clock.saturating_add(1));
        let h = self.history.entry(signature.to_string()).or_default();
        h.durations_ms.push_back(duration_ms);
        while h.durations_ms.len() > HISTORY_SAMPLES {
            h.durations_ms.pop_front();
        }
        h.updated_ms = self.clock;
        if self.history.len() > HISTORY_MAX_SIGNATURES {
            let mut by_age: Vec<(u64, String)> = self.history.iter().map(|(k, v)| (v.updated_ms, k.clone())).collect();
            by_age.sort();
            let drop = self.history.len() - HISTORY_MAX_SIGNATURES;
            for (_, k) in by_age.into_iter().take(drop) {
                self.history.remove(&k);
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Persist history (atomic write). No-op when nothing changed since the last save.
    pub fn save(&self) -> anyhow::Result<()> {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let file = HistoryFileRef { version: 1, signatures: &self.history };
        let res = serde_json::to_vec(&file)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| crate::budget::write_atomic(&self.history_path(), &bytes));
        if res.is_err() {
            self.dirty.store(true, Ordering::Relaxed);
        }
        res
    }
}

/// Nearest-rank 95th percentile.
fn p95(v: &VecDeque<u64>) -> u64 {
    let mut s: Vec<u64> = v.iter().copied().collect();
    s.sort_unstable();
    let rank = (s.len() * 95).div_ceil(100).max(1);
    s[rank - 1]
}

// ---------------------------------------------------------------------------
// Durations

/// Rule durations: `90s`, `10m`, `2h`, `1d`, `500ms`, compound `1h30m`, or a
/// bare number of seconds. Decimals allowed (`1.5h`).
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(secs) = s.parse::<f64>() {
        return secs_to_duration(secs);
    }
    let mut total = 0f64;
    let mut rest = s;
    while !rest.is_empty() {
        let n_end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
        if n_end == 0 {
            return None;
        }
        let n: f64 = rest[..n_end].parse().ok()?;
        let after = &rest[n_end..];
        let u_end = after.find(|c: char| c.is_ascii_digit() || c == '.').unwrap_or(after.len());
        let mult = match after[..u_end].trim() {
            "ms" => 0.001,
            "s" | "sec" | "secs" => 1.0,
            "m" | "min" | "mins" => 60.0,
            "h" | "hr" | "hrs" => 3600.0,
            "d" => 86400.0,
            _ => return None,
        };
        total += n * mult;
        rest = &after[u_end..];
    }
    secs_to_duration(total)
}

/// coreutils `timeout`/`sleep` operand: a number (decimals ok) with an optional
/// single suffix `s`/`m`/`h`/`d`.
fn parse_coreutils_duration(s: &str) -> Option<Duration> {
    let (num, mult) = match s.as_bytes().last()? {
        b's' => (&s[..s.len() - 1], 1.0),
        b'm' => (&s[..s.len() - 1], 60.0),
        b'h' => (&s[..s.len() - 1], 3600.0),
        b'd' => (&s[..s.len() - 1], 86400.0),
        _ => (s, 1.0),
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    secs_to_duration(num.parse::<f64>().ok()? * mult)
}

fn secs_to_duration(secs: f64) -> Option<Duration> {
    (0.0..1e12).contains(&secs).then(|| Duration::from_secs_f64(secs))
}

fn ms(d: Duration) -> u64 { d.as_millis() as u64 }

// ---------------------------------------------------------------------------
// Glob

/// `*` matches any run (including empty), `?` exactly one char. Whole-string match.
pub fn glob_match(pattern: &str, s: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = s.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

// ---------------------------------------------------------------------------
// argv helpers

fn basename(s: &str) -> &str { s.rsplit('/').next().unwrap_or(s) }

/// Drop transparent wrappers (`env VAR=x`, `nohup`, `nice -n 5`, `time`,
/// `npx`/`bunx`/`pnpx`) so `env FOO=1 cargo test` is seen as `cargo test`.
fn strip_wrappers(mut argv: &[String]) -> &[String] {
    loop {
        let Some(first) = argv.first() else { return argv };
        let rest = &argv[1..];
        let next = match basename(first) {
            "env" => {
                let mut i = 0;
                while i < rest.len() {
                    let a = rest[i].as_str();
                    if a == "-u" || a == "-C" || a == "-P" || a == "-S" {
                        i += 2;
                    } else if a == "--" {
                        i += 1;
                        break;
                    } else if a.starts_with('-') || (a.contains('=') && !a.starts_with('=')) {
                        i += 1;
                    } else {
                        break;
                    }
                }
                &rest[i.min(rest.len())..]
            }
            "nohup" | "time" => rest,
            "nice" => {
                let mut i = 0;
                while i < rest.len() && rest[i].starts_with('-') {
                    i += if rest[i] == "-n" { 2 } else { 1 };
                }
                &rest[i.min(rest.len())..]
            }
            "npx" | "bunx" | "pnpx" => {
                let mut i = 0;
                while i < rest.len() && rest[i].starts_with('-') {
                    i += if rest[i] == "-p" || rest[i] == "--package" { 2 } else { 1 };
                }
                &rest[i.min(rest.len())..]
            }
            _ => return argv,
        };
        if next.is_empty() {
            // `env` alone / `nohup` with nothing after: keep the wrapper itself.
            return argv;
        }
        argv = next;
    }
}

/// Built-in argv rules. `depth` bounds recursion through `timeout 0` / `sh -c`.
fn builtin(argv: &[String], depth: u32) -> Option<Estimate> {
    if depth > 4 {
        return None;
    }
    let argv = strip_wrappers(argv);
    let cmd = basename(argv.first()?);
    let args = &argv[1..];

    match cmd {
        "timeout" | "gtimeout" => return builtin_timeout(cmd, args, depth),
        "sleep" | "gsleep" => return builtin_sleep(args),
        "watch" | "fswatch" | "entr" | "nodemon" => return Some(Estimate::builtin_unbounded("watch")),
        "less" | "more" | "top" | "htop" | "btop" | "vi" | "vim" | "nvim" | "nano" | "emacs" => {
            return Some(Estimate::builtin_unbounded("interactive"));
        }
        "tail" if tail_follows(args) => return Some(Estimate::builtin_unbounded("follow")),
        "journalctl" if args.iter().any(|a| a == "-f" || a == "--follow") => {
            return Some(Estimate::builtin_unbounded("follow"));
        }
        "docker" | "podman" | "kubectl" | "stern"
            if (cmd == "stern" || args.iter().any(|a| a == "logs"))
                && args.iter().any(|a| a == "-f" || a == "--follow" || a.starts_with("--follow=")) =>
        {
            return Some(Estimate::builtin_unbounded("follow"));
        }
        "mlc" if args.iter().any(|a| a == "tail") && args.iter().any(|a| a == "-f" || a == "--follow") => {
            return Some(Estimate::builtin_unbounded("follow"));
        }
        // macOS `log stream`.
        "log" if args.first().is_some_and(|a| a == "stream") => return Some(Estimate::builtin_unbounded("follow")),
        "ping" if !args.iter().any(|a| a.starts_with("-c")) => return Some(Estimate::builtin_unbounded("follow")),
        "tsc" | "webpack" | "rollup" | "sass" | "esbuild" if args.iter().any(|a| a == "-w") => {
            return Some(Estimate::builtin_unbounded("watch"));
        }
        "sh" | "bash" | "zsh" | "dash" => {
            if let Some(e) = shell_c(args, depth) {
                return Some(e);
            }
        }
        _ => {}
    }
    // Generic watch flags (`tsc --watch`, `jest --watchAll`, `cargo build --watch=…`).
    // Not `--follow`: `git log --follow` is not a follow mode.
    if args.iter().any(|a| a == "--watch" || a == "--watchAll" || a.starts_with("--watch=")) {
        return Some(Estimate::builtin_unbounded("watch"));
    }
    None
}

fn builtin_timeout(cmd: &str, args: &[String], depth: u32) -> Option<Estimate> {
    let mut i = 0;
    let mut kill_after = Duration::ZERO;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            i += 1;
            break;
        } else if a == "-k" || a == "--kill-after" {
            kill_after = args.get(i + 1).and_then(|v| parse_coreutils_duration(v)).unwrap_or_default();
            i += 2;
        } else if let Some(v) = a.strip_prefix("--kill-after=") {
            kill_after = parse_coreutils_duration(v).unwrap_or_default();
            i += 1;
        } else if a == "-s" || a == "--signal" {
            i += 2;
        } else if a.starts_with('-') && a.len() > 1 {
            // `-v`, `--preserve-status`, `--foreground`, `--signal=…`, `-sKILL`, `-k5`.
            if let Some(v) = a.strip_prefix("-k") {
                kill_after = parse_coreutils_duration(v).unwrap_or_default();
            }
            i += 1;
        } else {
            break;
        }
    }
    let d = parse_coreutils_duration(args.get(i)?)?;
    if d.is_zero() {
        // `timeout 0 cmd` disables the timeout: estimate the command itself.
        return builtin(&args[i + 1..], depth + 1);
    }
    Some(Estimate::builtin_bounded(cmd, ms(d + kill_after)))
}

fn builtin_sleep(args: &[String]) -> Option<Estimate> {
    let mut total = Duration::ZERO;
    let mut any = false;
    for a in args {
        if a.eq_ignore_ascii_case("infinity") || a.eq_ignore_ascii_case("inf") {
            return Some(Estimate::builtin_unbounded("sleep"));
        }
        total += parse_coreutils_duration(a)?;
        any = true;
    }
    any.then(|| Estimate::builtin_bounded("sleep", ms(total)))
}

/// `tail -f`, `-F`, `--follow[=…]`, or a short cluster containing `f`/`F`
/// before a value-taking option (`-n5f` is `-n 5f`, not follow).
fn tail_follows(args: &[String]) -> bool {
    let mut skip_next = false;
    for a in args {
        if std::mem::take(&mut skip_next) {
            continue;
        }
        if a == "--" {
            return false;
        }
        if a == "--follow" || a.starts_with("--follow=") {
            return true;
        }
        if a.starts_with("--") {
            continue;
        }
        if let Some(cluster) = a.strip_prefix('-') {
            for (i, c) in cluster.char_indices() {
                match c {
                    'f' | 'F' => return true,
                    'n' | 'c' | 's' | 'b' => {
                        if i + c.len_utf8() == cluster.len() {
                            skip_next = true;
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    false
}

/// `sh -c 'simple command'` (or `-lc`, `-ec`…): apply built-ins to the script
/// when it is a single plain command (no pipes, lists, substitutions, quotes).
fn shell_c(args: &[String], depth: u32) -> Option<Estimate> {
    let mut i = 0;
    let mut has_c = false;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
            has_c |= a.contains('c');
            i += 1;
        } else if a.starts_with("--") {
            i += 1;
        } else {
            break;
        }
    }
    if !has_c {
        return None;
    }
    let script = args.get(i)?;
    if script.chars().any(|c| ";|&$`<>(){}\n'\"\\*?[]".contains(c)) {
        return None;
    }
    let inner: Vec<String> = script.split_whitespace().map(str::to_string).collect();
    if inner.is_empty() {
        return None;
    }
    builtin(&inner, depth + 1)
}

// ---------------------------------------------------------------------------
// Signatures

/// Tools whose first non-flag argument is a subcommand worth keeping.
const MULTI_COMMAND: &[&str] = &[
    "cargo", "git", "npm", "pnpm", "yarn", "bun", "deno", "go", "uv", "pip", "pip3", "poetry", "make", "gmake", "just",
    "docker", "podman", "kubectl", "helm", "terraform", "brew", "rustup", "swift", "gh", "mlc", "gradle", "mvn",
    "dotnet", "nix", "mise", "xcrun", "launchctl", "pod",
];

/// Global options that take a separate value, per tool (so `git -C dir status` → `git status`).
fn takes_value(tool: &str, flag: &str) -> bool {
    match tool {
        "git" => matches!(flag, "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"),
        "cargo" => matches!(flag, "-C" | "-Z" | "--config" | "--manifest-path" | "--color"),
        "make" | "gmake" => matches!(flag, "-C" | "-f" | "--file" | "--directory" | "-I" | "-o" | "-W"),
        "npm" => matches!(flag, "--prefix" | "-w" | "--workspace"),
        "pnpm" => matches!(flag, "-C" | "--dir" | "-F" | "--filter"),
        "yarn" => matches!(flag, "--cwd"),
        "uv" => matches!(flag, "--directory" | "--project" | "--python" | "-p"),
        "docker" | "podman" => matches!(flag, "--context" | "-c" | "-H" | "--host" | "--log-level" | "-l" | "--config"),
        "kubectl" | "helm" => matches!(flag, "-n" | "--namespace" | "--context" | "--kubeconfig"),
        "just" => matches!(flag, "-f" | "--justfile" | "-d" | "--working-directory"),
        "go" => matches!(flag, "-C"),
        "terraform" => false,
        _ => false,
    }
}

/// Subcommands that take another meaningful word (`npm run dev`, `docker compose up`).
fn wants_second(tool: &str, sub: &str) -> bool {
    matches!(
        (tool, sub),
        ("npm" | "pnpm" | "yarn" | "bun", "run" | "run-script" | "exec")
            | ("docker" | "podman", "compose" | "buildx" | "container" | "image")
            | ("uv", "run" | "tool" | "pip")
            | ("cargo", "watch")
            | ("go", "tool")
            | ("mlc", "subzero")
    )
}

fn next_word<'a>(tool: &str, args: &'a [String]) -> Option<(usize, &'a str)> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            return None;
        }
        if a.starts_with('-') || a.starts_with('+') {
            i += if !a.contains('=') && takes_value(tool, a) { 2 } else { 1 };
            continue;
        }
        return Some((i, a));
    }
    None
}

/// Drop a trailing cargo test-binary hash: `mlc_vcs-0123456789abcdef` → `mlc_vcs`.
fn strip_build_hash(s: &str) -> &str {
    if let Some((stem, hash)) = s.rsplit_once('-')
        && hash.len() == 16
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && !stem.is_empty()
    {
        return stem;
    }
    s
}

/// Fallback signature: basename(argv0) + first non-flag argument when argv0 is
/// a known multi-command tool (cargo, git, npm, pnpm, yarn, bun, go, uv, pip, make, docker, …).
///
/// Also: wrappers (`env`, `nohup`, `nice`, `time`, `npx`) are skipped; a few
/// subcommands keep one more word (`npm run dev`, `docker compose up`);
/// interpreters (`node`, `python3`, `bash -c …`) keep just argv0; cargo build
/// hashes are dropped from binary names.
pub fn signature_of(argv: &[String]) -> String {
    let argv = strip_wrappers(argv);
    let Some(first) = argv.first() else { return String::new() };
    let tool = strip_build_hash(basename(first));
    if !MULTI_COMMAND.contains(&tool) {
        return tool.to_string();
    }
    let args = &argv[1..];
    let Some((i, sub)) = next_word(tool, args) else { return tool.to_string() };
    let mut sig = format!("{tool} {sub}");
    if wants_second(tool, sub)
        && let Some((_, w)) = next_word(tool, &args[i + 1..])
    {
        sig.push(' ');
        sig.push_str(basename(w));
    }
    sig
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Vec<String> { s.split_whitespace().map(str::to_string).collect() }

    fn est_builtin(s: &str) -> Option<Estimate> { builtin(&v(s), 0) }

    fn open_tmp() -> (tempfile::TempDir, Estimator) {
        let dir = tempfile::tempdir().unwrap();
        let e = Estimator::open(dir.path()).unwrap();
        (dir, e)
    }

    fn rule(p: &str) -> EstimateSource { EstimateSource::Rule { pattern: p.into() } }

    #[test]
    fn default_rules_parse() {
        let rules = parse_rules(DEFAULT_RULES).unwrap();
        assert!(!rules.is_empty());
        assert!(rules.iter().any(|r| r.pattern == "cargo test" && r.timeout.is_some()));
        assert!(rules.iter().any(|r| r.pattern == "cargo run" && r.timeout.is_none()));
    }

    #[test]
    fn rules_errors() {
        assert!(parse_rules("[[rule]]\nmatch = \"x\"\ntimeout = \"soon\"\n").is_err());
        assert!(parse_rules("[[rule]]\nmatch = \"\"\ntimeout = \"1m\"\n").is_err());
        assert!(parse_rules("[[rule]]\nmatch = \"x\"\n").is_err());
        assert!(parse_rules("[[rule]]\nmatch = \"x\"\ntimeout = \"1m\"\ntypo = 1\n").is_err());
        assert_eq!(parse_rules("").unwrap(), vec![]);
        let r = parse_rules("[[rule]]\nmatch = \" a \"\ntimeout = \"Unbounded\"\n").unwrap();
        assert_eq!(r, vec![Rule { pattern: "a".into(), timeout: None }]);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("10m"), Some(Duration::from_secs(600)));
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration("1d"), Some(Duration::from_secs(86400)));
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("1.5h"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("45"), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration(" 2 m "), Some(Duration::from_secs(120)));
        for bad in ["", "m", "10x", "-5s", "1h-2m", "inf", "NaN"] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
        assert_eq!(parse_coreutils_duration("1.5m"), Some(Duration::from_secs(90)));
        assert_eq!(parse_coreutils_duration("2d"), Some(Duration::from_secs(172800)));
        assert_eq!(parse_coreutils_duration("7"), Some(Duration::from_secs(7)));
        assert_eq!(parse_coreutils_duration("ms"), None);
        assert_eq!(parse_coreutils_duration("s"), None);
        assert_eq!(parse_coreutils_duration("-1"), None);
    }

    #[test]
    fn globs() {
        assert!(glob_match("cargo test", "cargo test"));
        assert!(!glob_match("cargo test", "cargo testx"));
        assert!(glob_match("git *", "git status"));
        assert!(!glob_match("git *", "git"));
        assert!(glob_match("vite*", "vite"));
        assert!(glob_match("vite*", "vite build"));
        assert!(glob_match("python*", "python3.12"));
        assert!(glob_match("*", ""));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("a*b*c", "aXXbYY"));
        assert!(glob_match("ca?go", "cargo"));
        assert!(glob_match("*test", "cargo test"));
        assert!(!glob_match("", "x"));
    }

    #[test]
    fn builtin_timeout_and_sleep() {
        let e = est_builtin("timeout 30 cargo test").unwrap();
        assert_eq!(e, Estimate::builtin_bounded("timeout", 30_000));
        assert_eq!(est_builtin("gtimeout 2m make").unwrap().timeout_ms, Some(120_000));
        assert_eq!(est_builtin("/usr/bin/timeout 1.5h x").unwrap().timeout_ms, Some(5_400_000));
        assert_eq!(est_builtin("timeout 1d x").unwrap().timeout_ms, Some(86_400_000));
        assert_eq!(est_builtin("timeout -s KILL 10s x").unwrap().timeout_ms, Some(10_000));
        assert_eq!(est_builtin("timeout --signal=INT --preserve-status 10 x").unwrap().timeout_ms, Some(10_000));
        assert_eq!(est_builtin("timeout -k 5 10 x").unwrap().timeout_ms, Some(15_000));
        assert_eq!(est_builtin("timeout --kill-after=1m 10 x").unwrap().timeout_ms, Some(70_000));
        assert_eq!(est_builtin("timeout -- 10 x").unwrap().timeout_ms, Some(10_000));
        // timeout 0 = no timeout: look through to the command.
        assert_eq!(est_builtin("timeout 0 sleep 4").unwrap().timeout_ms, Some(4_000));
        assert_eq!(est_builtin("timeout 0 cargo test"), None);
        assert_eq!(est_builtin("timeout"), None);
        assert_eq!(est_builtin("timeout soon x"), None);

        assert_eq!(est_builtin("sleep 5").unwrap(), Estimate::builtin_bounded("sleep", 5_000));
        assert_eq!(est_builtin("sleep 0.25").unwrap().timeout_ms, Some(250));
        assert_eq!(est_builtin("sleep 1m 30").unwrap().timeout_ms, Some(90_000));
        assert_eq!(est_builtin("sleep infinity").unwrap(), Estimate::builtin_unbounded("sleep"));
        assert_eq!(est_builtin("sleep"), None);
        assert_eq!(est_builtin("sleep x"), None);
        // Wrappers are transparent.
        assert_eq!(est_builtin("env FOO=1 -u BAR nohup nice -n 5 sleep 3").unwrap().timeout_ms, Some(3_000));
    }

    #[test]
    fn builtin_follow_and_watch() {
        let unb = |s: &str| est_builtin(s).map(|e| e.lifetime) == Some(LifetimeKind::Unbounded);
        for s in [
            "tail -f log",
            "tail -F log",
            "tail -n 100 -f log",
            "tail -fn100 log",
            "tail --follow=name log",
            "tail -qf a b",
            "journalctl -f",
            "docker logs -f web",
            "docker compose logs --follow",
            "kubectl logs -n prod --follow pod",
            "log stream --predicate x",
            "ping example.com",
            "watch -n 1 ls",
            "tsc --watch",
            "tsc -w",
            "jest --watchAll",
            "vite build --watch=true",
            "less +F log",
            "mlc tail proj/#general -f",
            "npx tsc --watch",
            "sh -c tail\t-f\tx",
            "bash -lc sleep\tinfinity",
        ] {
            let argv: Vec<String> = s.split(' ').map(|a| a.replace('\t', " ")).collect();
            assert_eq!(builtin(&argv, 0).map(|e| e.lifetime), Some(LifetimeKind::Unbounded), "{s}");
        }
        for s in [
            "tail -n 5 log",
            "tail -n5 log",
            "tail -n f",
            "git log --follow x",
            "grep -f pats x",
            "wc -w x",
            "cargo test",
            "ping -c 3 host",
            "docker run -f x",
            "make -f Makefile",
            "mlc tail proj/#general",
        ] {
            assert!(!unb(s), "{s}");
        }
        assert_eq!(est_builtin("tail -f x").unwrap().source, rule("builtin:follow"));
        // Shell scripts that are not a single plain command are left alone.
        let argv = vec!["bash".to_string(), "-c".into(), "sleep 1; tail -f x".into()];
        assert_eq!(builtin(&argv, 0), None);
        let argv = vec!["bash".to_string(), "-c".into(), "sleep 7".into()];
        assert_eq!(builtin(&argv, 0).unwrap().timeout_ms, Some(7_000));
        // bash without -c: script file, nothing to say.
        assert_eq!(est_builtin("bash script.sh"), None);
    }

    #[test]
    fn signatures() {
        let s = |x: &str| signature_of(&v(x));
        assert_eq!(s("/Users/me/.cargo/bin/cargo test -p mlc-vcs"), "cargo test");
        assert_eq!(s("cargo +nightly -Z unstable-options build"), "cargo build");
        assert_eq!(s("cargo --manifest-path a/Cargo.toml check"), "cargo check");
        assert_eq!(s("git -C /repo status --short"), "git status");
        assert_eq!(s("git -c core.x=1 log"), "git log");
        assert_eq!(s("git"), "git");
        assert_eq!(s("git --version"), "git");
        assert_eq!(s("npm run dev"), "npm run dev");
        assert_eq!(s("pnpm -C web run build"), "pnpm run build");
        assert_eq!(s("npm install"), "npm install");
        assert_eq!(s("docker compose up -d"), "docker compose up");
        assert_eq!(s("make -C dir -j8 all"), "make all");
        assert_eq!(s("env RUST_LOG=debug cargo run --bin mlcd"), "cargo run");
        assert_eq!(s("npx vite --port 3000"), "vite");
        assert_eq!(s("node server.js"), "node");
        assert_eq!(s("/usr/bin/python3 -m pytest"), "python3");
        assert_eq!(s("bash -c cargo test"), "bash");
        assert_eq!(s("rg foo"), "rg");
        assert_eq!(s("/repo/target/debug/deps/mlc_vcs-0123456789abcdef --nocapture"), "mlc_vcs");
        assert_eq!(s("my-tool-v2"), "my-tool-v2");
        assert_eq!(s("env"), "env");
        assert_eq!(s(""), "");
    }

    #[test]
    fn p95_nearest_rank() {
        let d = |xs: &[u64]| p95(&xs.iter().copied().collect());
        assert_eq!(d(&[5]), 5);
        assert_eq!(d(&[3, 1, 2]), 3);
        let hundred: Vec<u64> = (1..=100).collect();
        assert_eq!(d(&hundred), 95);
        let twenty: Vec<u64> = (1..=20).collect();
        assert_eq!(d(&twenty), 19);
    }

    #[test]
    fn open_writes_defaults_and_estimates() {
        let (dir, e) = open_tmp();
        assert_eq!(std::fs::read_to_string(dir.path().join("rules.toml")).unwrap(), DEFAULT_RULES);
        // Rule hit.
        let r = e.estimate(&v("cargo test -p x"), "cargo test");
        assert_eq!(r, Estimate::bounded(15 * 60_000, rule("cargo test")));
        // Unbounded rule.
        let r = e.estimate(&v("cargo run"), "cargo run");
        assert_eq!(r, Estimate::unbounded(rule("cargo run")));
        // Built-in beats rules.
        let r = e.estimate(&v("timeout 5 cargo test"), "timeout");
        assert_eq!(r.timeout_ms, Some(5_000));
        // Nothing known.
        let r = e.estimate(&v("frobnicate"), "frobnicate");
        assert_eq!(r, Estimate::unbounded(EstimateSource::Unknown));
    }

    #[test]
    fn existing_rules_file_is_kept_and_first_match_wins() {
        let dir = tempfile::tempdir().unwrap();
        let custom = "[[rule]]\nmatch = \"cargo *\"\ntimeout = \"1m\"\n\n[[rule]]\nmatch = \"cargo test\"\ntimeout = \"1h\"\n";
        std::fs::write(dir.path().join("rules.toml"), custom).unwrap();
        let e = Estimator::open(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("rules.toml")).unwrap(), custom);
        assert_eq!(e.estimate(&v("cargo test"), "cargo test"), Estimate::bounded(60_000, rule("cargo *")));
    }

    #[test]
    fn history_raises_but_never_lowers_rules() {
        let (_dir, mut e) = open_tmp();
        // Two samples: not trusted yet.
        e.record("cargo test", 20 * 60_000);
        e.record("cargo test", 20 * 60_000);
        assert_eq!(e.estimate(&[], "cargo test").source, rule("cargo test"));
        e.record("cargo test", 10 * 60_000);
        let r = e.estimate(&[], "cargo test");
        assert_eq!(r.source, EstimateSource::History { p95_ms: 20 * 60_000, samples: 3 });
        assert_eq!(r.timeout_ms, Some(40 * 60_000));
        assert_eq!(r.lifetime, LifetimeKind::Bounded);

        // Fast history does not lower a rule.
        for _ in 0..5 {
            e.record("cargo check", 1_000);
        }
        assert_eq!(e.estimate(&[], "cargo check"), Estimate::bounded(10 * 60_000, rule("cargo check")));

        // History never overrides an unbounded rule.
        for _ in 0..5 {
            e.record("cargo run", 1_000);
        }
        assert_eq!(e.estimate(&[], "cargo run").lifetime, LifetimeKind::Unbounded);

        // History alone.
        for ms in [100, 200, 300] {
            e.record("frob", ms);
        }
        assert_eq!(e.estimate(&[], "frob"), Estimate::bounded(600, EstimateSource::History { p95_ms: 300, samples: 3 }));
        // Empty signatures are ignored.
        e.record("", 5);
        assert!(!e.history.contains_key(""));
    }

    #[test]
    fn history_window_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut e = Estimator::open(dir.path()).unwrap();
            for i in 0..40u64 {
                e.record("frob", i);
            }
            assert_eq!(e.history["frob"].durations_ms.len(), HISTORY_SAMPLES);
            assert_eq!(e.history["frob"].durations_ms.front(), Some(&8));
            e.save().unwrap();
            // Second save without changes is a no-op (and still Ok).
            e.save().unwrap();
        }
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        let e = Estimator::open(dir.path()).unwrap();
        assert_eq!(e.history["frob"].durations_ms.len(), HISTORY_SAMPLES);
        let r = e.estimate(&[], "frob");
        assert_eq!(r.source, EstimateSource::History { p95_ms: 38, samples: 32 });
    }

    #[test]
    fn history_evicts_oldest_signatures() {
        let (_dir, mut e) = open_tmp();
        for i in 0..HISTORY_MAX_SIGNATURES + 5 {
            e.record(&format!("sig{i}"), 1);
        }
        assert_eq!(e.history.len(), HISTORY_MAX_SIGNATURES);
        assert!(!e.history.contains_key("sig0"));
        assert!(e.history.contains_key(&format!("sig{}", HISTORY_MAX_SIGNATURES + 4)));
    }

    #[test]
    fn broken_files_do_not_fail_open_and_reload_keeps_old_rules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("rules.toml"), "this is [not toml").unwrap();
        std::fs::write(dir.path().join("history.json"), "{garbage").unwrap();
        let mut e = Estimator::open(dir.path()).unwrap();
        assert_eq!(e.rules(), parse_rules(DEFAULT_RULES).unwrap().as_slice());
        assert!(e.history.is_empty());

        std::fs::write(dir.path().join("rules.toml"), "[[rule]]\nmatch = \"frob\"\ntimeout = \"2h\"\n").unwrap();
        e.reload_rules().unwrap();
        assert_eq!(e.estimate(&[], "frob").timeout_ms, Some(7_200_000));
        std::fs::write(dir.path().join("rules.toml"), "[[rule]]\nmatch = \"frob\"\ntimeout = \"later\"\n").unwrap();
        let err = e.reload_rules().unwrap_err().to_string();
        assert!(err.contains("later"), "{err}");
        assert_eq!(e.estimate(&[], "frob").timeout_ms, Some(7_200_000));
    }
}
