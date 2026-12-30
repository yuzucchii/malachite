//! `delegate` tool backend: run one self-contained sub-task on an installed
//! subscription CLI (auto-detected; `claude` today, `codex` / `gemini` when
//! present) as a supervised create-wait-delete child.
//!
//! * The child gets the sub-zero tag of the delegating agent
//!   (`LifetimeKind::Bounded`, deadline = now + timeout), its own process group,
//!   is reported via `mlc_protocol::subzero::report_spawn`, and the whole group
//!   is killed at the timeout or when the call is dropped
//!   ([`mlc_claude_code::oneshot::run_supervised`]).
//! * Anthropic models only through the official `claude` CLI (`claude -p`),
//!   never with `--dangerously-skip-permissions`, never touching OAuth tokens.
//!   `claude` runs under the same Seatbelt confinement as Claude Code agents.
//! * The delegate answers; it does not edit: `claude` gets no permission
//!   prompt tool (anything not pre-allowed by the user is denied), `codex exec`
//!   runs with `--sandbox read-only`, `gemini -p` without auto-approval.
//! * On Linux all three run in Malachite's own sandbox. `codex` cannot build
//!   its own inside that one, so there it gets `danger-full-access`: full access
//!   to what the outer sandbox shows, with a read-only working copy.
//! * Only the final answer comes back (its last 64 KiB); reasoning and tool
//!   chatter are dropped as they stream (artifacts are never kept).
//!
//! Detection: `claude` = `DaemonConfig::claude_binary` (when set, nothing
//! else), `$MLC_CLAUDE_BIN`, then the search path; `codex` / `gemini` = the
//! search path. The search path is `$MLC_DELEGATE_PATH` when set (tests point
//! it at fake CLIs; nothing else is searched then), otherwise `$PATH` plus the
//! usual install dirs. Results are cached for [`RECHECK`].

use crate::core::Core;
use anyhow::{anyhow, bail, Context, Result};
use mlc_agent::{AgentCtx, DelegateOutput, DelegateRequest};
use mlc_claude_code::oneshot::{
    locate_in, path_with, prompt_arg, run_supervised, AnswerFormat, ClaudeOneShot, OneShotOutput, Supervised,
    DEFAULT_MAX_OUTPUT,
};
use mlc_protocol::subzero::ProcOwner;
use parking_lot::Mutex;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Overrides the directories searched for delegate CLIs (`PATH` syntax).
pub(crate) const DELEGATE_PATH_ENV: &str = "MLC_DELEGATE_PATH";
/// Supported CLIs, in preference order.
pub(crate) const CLIS: [&str; 3] = ["claude", "codex", "gemini"];
/// Detection is re-run at most this often.
const RECHECK: Duration = Duration::from_secs(60);
/// Used when a request carries no timeout.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_TIMEOUT: Duration = Duration::from_secs(2 * 3600);
/// SIGTERM → SIGKILL grace for the delegate's process group.
const KILL_GRACE: Duration = Duration::from_secs(3);

/// Everything detection depends on (a change invalidates the cache).
#[derive(Clone, Debug, PartialEq, Eq)]
struct DetectKey {
    claude_cfg: Option<PathBuf>,
    claude_env: Option<OsString>,
    search: OsString,
    /// Also look at `~/.local/bin/claude` (not when the search path is overridden).
    home_fallback: bool,
}

impl DetectKey {
    fn current(core: &Core) -> Self {
        let claude_env = std::env::var_os(mlc_claude_code::CLAUDE_BIN_ENV).filter(|v| !v.is_empty());
        let (search, home_fallback) = match std::env::var_os(DELEGATE_PATH_ENV) {
            Some(p) => (p, false),
            None => (default_search_path(), true),
        };
        Self { claude_cfg: core.cfg.claude_binary.clone(), claude_env, search, home_fallback }
    }
}

/// `$PATH` plus the usual install dirs (mlcd may be started with a minimal `PATH`).
fn default_search_path() -> OsString {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    let mut extra = vec![PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")];
    if let Some(h) = std::env::var_os("HOME").map(PathBuf::from) {
        extra.push(h.join(".local/bin"));
        extra.push(h.join(".npm-global/bin"));
    }
    for d in extra {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

/// The sandbox of `codex exec` for its own commands.
const CODEX_SANDBOX: &str = if cfg!(target_os = "linux") { "danger-full-access" } else { "read-only" };

/// Installed CLIs for `key`, in preference order.
fn detect(key: &DetectKey) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let claude = match (&key.claude_cfg, &key.claude_env) {
        // An explicitly configured binary is the only candidate.
        (Some(p), _) => p.is_file().then(|| p.clone()),
        (None, Some(p)) if Path::new(p).is_file() => Some(PathBuf::from(p)),
        _ => locate_in("claude", &key.search).or_else(|| {
            let h = std::env::var_os("HOME").filter(|_| key.home_fallback)?;
            let p = PathBuf::from(h).join(".local/bin/claude");
            p.is_file().then_some(p)
        }),
    };
    if let Some(p) = claude {
        out.push(("claude".to_string(), p));
    }
    for name in ["codex", "gemini"] {
        if let Some(p) = locate_in(name, &key.search) {
            out.push((name.to_string(), p));
        }
    }
    out
}

struct Detected {
    key: DetectKey,
    at: Instant,
    clis: Vec<(String, PathBuf)>,
}

static CACHE: Mutex<Option<Detected>> = Mutex::new(None);

/// Detected CLIs (cached for [`RECHECK`] per [`DetectKey`]).
fn detected(core: &Core) -> Vec<(String, PathBuf)> {
    let key = DetectKey::current(core);
    let mut cache = CACHE.lock();
    if let Some(d) = cache.as_ref()
        && d.key == key
        && d.at.elapsed() < RECHECK
    {
        return d.clis.clone();
    }
    let clis = detect(&key);
    tracing::debug!(clis = ?clis, "delegate CLIs detected");
    *cache = Some(Detected { key, at: Instant::now(), clis: clis.clone() });
    clis
}

/// Installed delegate CLIs, in preference order.
pub(crate) fn available(core: &Arc<Core>) -> Vec<String> {
    detected(core).into_iter().map(|(n, _)| n).collect()
}

/// Pick the CLI for `wanted` (`None` = the first available).
fn choose(clis: &[(String, PathBuf)], wanted: Option<&str>) -> Result<(String, PathBuf)> {
    let names = || clis.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
    match wanted.map(str::trim).filter(|w| !w.is_empty()) {
        None => clis.first().cloned().ok_or_else(|| anyhow!("no delegate CLI is installed (looked for {})", CLIS.join(", "))),
        Some(w) => {
            let w = w.to_ascii_lowercase();
            if let Some(c) = clis.iter().find(|(n, _)| *n == w) {
                return Ok(c.clone());
            }
            if !CLIS.contains(&w.as_str()) {
                bail!("unknown delegate CLI `{w}` (supported: {})", CLIS.join(", "));
            }
            if clis.is_empty() {
                bail!("delegate CLI `{w}` is not installed (none are)");
            }
            bail!("delegate CLI `{w}` is not installed (available: {})", names())
        }
    }
}

/// The directory to run in: `cwd` (absolute, or relative to `workdir`; empty
/// = `workdir`), resolved, and required to lie inside `workdir`.
fn resolve_cwd(workdir: &Path, cwd: &Path) -> Result<PathBuf> {
    let joined = if cwd.as_os_str().is_empty() {
        workdir.to_path_buf()
    } else if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        workdir.join(cwd)
    };
    let root = std::fs::canonicalize(workdir).with_context(|| format!("working copy {} is unavailable", workdir.display()))?;
    let real = std::fs::canonicalize(&joined).with_context(|| format!("delegate cwd {} does not exist", joined.display()))?;
    if !real.starts_with(&root) {
        bail!("delegate cwd {} is outside the agent's working copy {}", joined.display(), workdir.display());
    }
    if !real.is_dir() {
        bail!("delegate cwd {} is not a directory", joined.display());
    }
    Ok(real)
}

fn clamp_timeout(t: Duration) -> Duration {
    if t.is_zero() { DEFAULT_TIMEOUT } else { t.min(MAX_TIMEOUT) }
}

/// Secret-looking variables (as for agent commands) are withheld, except the
/// CLI's own credentials: codex keeps `OPENAI_*` / `CODEX_*`.
fn codex_withheld(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    mlc_policy::sandbox::is_secret_env(&n) && !(n.starts_with("OPENAI_") || n.starts_with("CODEX_"))
}

/// As [`codex_withheld`]; gemini keeps `GEMINI_*` / `GOOGLE_*`.
fn gemini_withheld(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    mlc_policy::sandbox::is_secret_env(&n) && !(n.starts_with("GEMINI_") || n.starts_with("GOOGLE_"))
}

/// argv of the non-Claude CLIs.
fn cli_args(cli: &str, prompt: &str) -> Vec<OsString> {
    let a: Vec<String> = match cli {
        "codex" => vec![
            "exec".into(),
            "--skip-git-repo-check".into(),
            "--sandbox".into(),
            CODEX_SANDBOX.into(),
            "--color".into(),
            "never".into(),
            prompt_arg(prompt),
        ],
        _ => vec!["-p".into(), prompt_arg(prompt)],
    };
    a.into_iter().map(OsString::from).collect()
}

/// What the agent gets back: the answer, or (when there is none) why.
fn answer_text(cli: &str, out: &OneShotOutput, timeout: Duration) -> String {
    let mut text = out.text.trim().to_string();
    if text.is_empty() {
        if let Some(e) = &out.error {
            text = format!("{cli} reported an error: {e}");
        } else if out.timed_out {
            text = format!("{cli} produced no answer within {}s", timeout.as_secs());
        } else if out.exit_code != 0 {
            text = format!("{cli} exited with code {} and no answer", out.exit_code);
            if !out.stderr_tail.is_empty() {
                text.push_str(":\n");
                text.push_str(&out.stderr_tail);
            }
        }
    }
    text
}

/// Run `req` to completion (or its timeout).
pub(crate) async fn run(core: &Arc<Core>, ctx: &AgentCtx, req: DelegateRequest) -> Result<DelegateOutput> {
    let (cli, binary) = choose(&detected(core), req.cli.as_deref())?;
    if req.prompt.trim().is_empty() {
        bail!("the delegate prompt is empty");
    }
    let cwd = resolve_cwd(&ctx.workdir, &req.cwd)?;
    let workdir = std::fs::canonicalize(&ctx.workdir)?;
    let timeout = clamp_timeout(req.timeout);
    let owner = ProcOwner::Agent(ctx.agent);
    tracing::info!(agent = %ctx.agent, cli = %cli, cwd = %cwd.display(), "delegating a sub-task");

    let out = if cli == "claude" {
        crate::backends::claude_backend(&core.cfg)
            .binary_path(&binary)
            .one_shot(ClaudeOneShot {
                prompt: req.prompt,
                cwd,
                workdir,
                timeout,
                owner,
                model: None,
                max_output: DEFAULT_MAX_OUTPUT,
                kill_grace: KILL_GRACE,
            })
            .await
            .map_err(|e| anyhow!("{e}"))?
    } else {
        let mut env = vec![("NO_COLOR".to_string(), "1".to_string())];
        if let Some(dir) = binary.parent() {
            env.push(("PATH".to_string(), path_with(dir)));
        }
        #[cfg(target_os = "linux")]
        let jail = {
            let root = core.category(ctx.category).ok().map(|c| c.root);
            let (jail, own) = crate::jail::delegate(&core.cfg, &cli, &binary, &workdir, root, &cwd)?;
            env.extend(own);
            jail
        };
        run_supervised(Supervised {
            program: binary.clone(),
            args: cli_args(&cli, &req.prompt),
            cwd,
            env,
            withhold_env: if cli == "codex" { codex_withheld } else { gemini_withheld },
            timeout,
            owner,
            signature: format!("delegate {cli}"),
            format: AnswerFormat::Text,
            max_output: DEFAULT_MAX_OUTPUT,
            kill_grace: KILL_GRACE,
            #[cfg(target_os = "linux")]
            jail,
        })
        .await
        .with_context(|| format!("failed to start {}", binary.display()))?
    };
    Ok(DelegateOutput { text: answer_text(&cli, &out, timeout), exit_code: out.exit_code, timed_out: out.timed_out, cli })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn exe(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn key(claude_cfg: Option<PathBuf>, search: &Path) -> DetectKey {
        DetectKey { claude_cfg, claude_env: None, search: search.as_os_str().to_owned(), home_fallback: false }
    }

    #[test]
    fn detection_order_and_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        assert!(detect(&key(None, &bin)).is_empty());

        let gemini = exe(&bin, "gemini");
        let codex = exe(&bin, "codex");
        let claude = exe(&bin, "claude");
        // Not executable → not found.
        std::fs::write(bin.join("nope"), "x").unwrap();
        let names = |v: Vec<(String, PathBuf)>| v.into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert_eq!(names(detect(&key(None, &bin))), ["claude", "codex", "gemini"]);
        assert_eq!(detect(&key(None, &bin))[1].1, codex);
        assert_eq!(detect(&key(None, &bin))[2].1, gemini);
        assert_eq!(detect(&key(None, &bin))[0].1, claude);

        // A configured claude binary is the only candidate for claude.
        let other = exe(dir.path(), "my-claude");
        assert_eq!(detect(&key(Some(other.clone()), &bin))[0].1, other);
        assert_eq!(names(detect(&key(Some(dir.path().join("missing")), &bin))), ["codex", "gemini"]);
    }

    #[test]
    fn choosing_a_cli() {
        let clis = vec![("claude".to_string(), PathBuf::from("/c")), ("gemini".to_string(), PathBuf::from("/g"))];
        assert_eq!(choose(&clis, None).unwrap().0, "claude");
        assert_eq!(choose(&clis, Some(" Gemini ")).unwrap().0, "gemini");
        assert!(choose(&clis, Some("codex")).unwrap_err().to_string().contains("not installed"));
        assert!(choose(&clis, Some("bash")).unwrap_err().to_string().contains("unknown"));
        assert!(choose(&[], None).is_err());
    }

    #[test]
    fn cwd_must_stay_inside_the_workdir() {
        let dir = tempfile::tempdir().unwrap();
        let wd = dir.path().join("wd");
        std::fs::create_dir_all(wd.join("sub")).unwrap();
        let real_wd = wd.canonicalize().unwrap();
        assert_eq!(resolve_cwd(&wd, Path::new("")).unwrap(), real_wd);
        assert_eq!(resolve_cwd(&wd, Path::new("sub")).unwrap(), real_wd.join("sub"));
        assert_eq!(resolve_cwd(&wd, &wd.join("sub")).unwrap(), real_wd.join("sub"));
        assert!(resolve_cwd(&wd, dir.path()).is_err());
        assert!(resolve_cwd(&wd, Path::new("../")).is_err());
        assert!(resolve_cwd(&wd, Path::new("missing")).is_err());
        std::os::unix::fs::symlink(dir.path(), wd.join("escape")).unwrap();
        assert!(resolve_cwd(&wd, Path::new("escape")).is_err());
    }

    #[test]
    fn env_scrubbing_keeps_only_the_clis_own_credentials() {
        assert!(codex_withheld("GITHUB_TOKEN"));
        assert!(codex_withheld("ANTHROPIC_API_KEY"));
        assert!(!codex_withheld("OPENAI_API_KEY"));
        assert!(gemini_withheld("OPENAI_API_KEY"));
        assert!(!gemini_withheld("GEMINI_API_KEY"));
        assert!(codex_withheld("SSH_AUTH_SOCK") && gemini_withheld("MLC_SOCKET"));
        assert!(!codex_withheld("PATH"));
    }

    #[test]
    fn args_and_timeouts() {
        let a: Vec<String> = cli_args("codex", "-x").into_iter().map(|s| s.into_string().unwrap()).collect();
        assert_eq!(a.first().map(String::as_str), Some("exec"));
        assert_eq!(a.last().map(String::as_str), Some(" -x"));
        assert!(a.windows(2).any(|w| w[0] == "--sandbox" && w[1] == CODEX_SANDBOX));
        let g: Vec<String> = cli_args("gemini", "hi").into_iter().map(|s| s.into_string().unwrap()).collect();
        assert_eq!(g, ["-p", "hi"]);
        assert_eq!(clamp_timeout(Duration::ZERO), DEFAULT_TIMEOUT);
        assert_eq!(clamp_timeout(Duration::from_secs(1 << 30)), MAX_TIMEOUT);
    }
}
