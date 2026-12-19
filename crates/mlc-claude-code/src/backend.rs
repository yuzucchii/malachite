//! [`ClaudeCodeBackend`]: one long-lived `claude -p` stream-json process per agent.
//!
//! Process discipline: `claude` runs as the leader of its own process group,
//! tagged for sub-zero (`MLC_SZ`, owner = the agent, lifetime `lease`). Stopping
//! or dropping a session — and an unexpected exit of `claude` — ends the whole
//! group (SIGTERM, then SIGKILL after `interrupt_grace`), so its descendants
//! (the `mlc mcp` bridge, Bash tool commands, language servers) never orphan.

use crate::bridge::BridgeProxy;
use crate::sandbox::{claude_profile, default_deny_paths, is_withheld_env, sandbox_default, ClaudeSandbox, SANDBOX_EXEC};
use crate::stream::StreamMapper;
use futures::channel::mpsc::{self, UnboundedSender};
use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, LlmError, LlmResult};
use mlc_protocol::subzero::{tag_env_here, LifetimeKind, ProcOwner};
use mlc_protocol::reasoning::{FastCaps, FastKind, ModelCaps, ReasoningCaps};
use mlc_protocol::tuning::Speed;
use mlc_protocol::{AgentId, ModelInfo, ProviderId};
use serde_json::json;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::Notify;

/// Name of the MCP server registered with Claude Code (tools appear as `mcp__malachite__*`).
pub const MCP_SERVER_NAME: &str = "malachite";
/// Tool passed to `--permission-prompt-tool`.
pub const PERMISSION_PROMPT_TOOL: &str = "mcp__malachite__authorize";
/// Env var overriding the `claude` binary location.
pub const CLAUDE_BIN_ENV: &str = "MLC_CLAUDE_BIN";

const STDERR_TAIL: usize = 30;

/// Locate the `claude` CLI: `$MLC_CLAUDE_BIN`, then `PATH`, then `~/.local/bin/claude`.
pub fn locate_claude() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(CLAUDE_BIN_ENV) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(p) = which::which("claude") {
        return Some(p);
    }
    let home = std::env::var_os("HOME")?;
    let p = PathBuf::from(home).join(".local/bin/claude");
    p.is_file().then_some(p)
}

/// The `--mcp-config` JSON pointing Claude Code at `mlc mcp --agent <id> --socket <sock>`.
pub fn mcp_config_json(cfg: &AgentSessionConfig) -> String {
    json!({
        "mcpServers": {
            MCP_SERVER_NAME: {
                "type": "stdio",
                "command": cfg.mlc_binary.to_string_lossy(),
                "args": ["mcp", "--agent", cfg.agent_id, "--socket", cfg.daemon_socket.to_string_lossy()],
            }
        }
    })
    .to_string()
}

/// Permission mode passed to `claude` (everything not pre-allowed goes to the
/// `--permission-prompt-tool`).
pub const PERMISSION_MODE: &str = "default";

/// The `--settings` JSON: no hooks (from any settings source), no bypass mode,
/// no project MCP servers.
pub fn session_settings_json() -> String { settings_value().to_string() }

fn settings_value() -> serde_json::Value {
    json!({
        "disableAllHooks": true,
        "enableAllProjectMcpServers": false,
        "permissions": { "defaultMode": PERMISSION_MODE, "disableBypassPermissionsMode": "disable" },
    })
}

/// [`session_settings_json`] plus the speed of this session. `fastMode` is always written, `false` included:
/// the user's own `~/.claude/settings.json` may have fast mode on (it persists across their interactive sessions),
/// and an agent that was not given fast mode must not bill usage credits at the fast rate because of it.
pub fn session_settings_json_for(cfg: &AgentSessionConfig) -> String {
    let mut v = settings_value();
    if let Some(o) = v.as_object_mut() {
        o.insert("fastMode".into(), json!(claude_knobs(cfg).fast));
    }
    v.to_string()
}

// ───────────────────── effort, thinking, fast mode, compaction ─────────────────────

/// What `claude --effort` accepts (`claude --help`: low, medium, high, xhigh, max), weakest first.
const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The model name without the `[1m]` window suffix, lowercased.
fn model_key(model: &str) -> String {
    let m = model.trim().to_ascii_lowercase();
    m.strip_suffix("[1m]").unwrap_or(&m).trim().to_string()
}

/// Can thinking be switched off on this model? Per the Claude Code model docs it cannot on Opus 5.5, Sonnet 5.5,
/// Haiku 5.5 and the Fable models, and the aliases (`opus`, `sonnet`, `haiku`, `fable`, the empty/`default` model)
/// resolve to exactly those on the Anthropic API, so `MAX_THINKING_TOKENS=0` would be ignored for them. A full model
/// id that is not one of those (`claude-opus-5`, `claude-haiku-4-5`) accepts it.
fn thinking_can_be_disabled(model: &str) -> bool {
    let m = model_key(model);
    let alias = matches!(m.as_str(), "" | "default" | "best" | "opus" | "sonnet" | "haiku" | "fable" | "opusplan");
    !(alias || m.contains("fable") || ["opus-5-5", "sonnet-5-5", "haiku-5-5"].iter().any(|f| m.contains(f)))
}

/// Does the CLI have a fast mode for this model? Only where launching with `fastMode` in `--settings` is enough:
/// Opus 5.5 (what `opus` resolves to) and Opus 5. Fable 5.2 also has one, but there the setting alone does nothing
/// until `/fast` is run inside the session, which a headless stream cannot do safely.
fn has_fast_mode(model: &str) -> bool {
    let m = model_key(model);
    matches!(m.as_str(), "opus" | "best") || m.contains("opus-5")
}

/// The capabilities of one `claude --model` value (an alias or a full id). Unknown ids get the generic row: every
/// level, thinking switchable, no fast mode.
pub fn model_caps(model: &str) -> ModelCaps {
    let can_disable = thinking_can_be_disabled(model);
    ModelCaps {
        reasoning: ReasoningCaps {
            supported: true,
            mandatory: !can_disable,
            default_enabled: true,
            efforts: EFFORT_LEVELS.iter().map(|e| e.to_string()).collect(),
            // The CLI picks the default itself (medium on the 5.5 models, high on older ones).
            default_effort: None,
            budget_tokens: false,
            can_disable,
        },
        tools: Some(true),
        vision: true,
        max_output: None,
        price: None,
        vendor: Some("anthropic".into()),
        intelligence: None,
        fast: has_fast_mode(model).then(|| FastCaps {
            kind: FastKind::ClaudeFast,
            note: Some("Up to 2.5x faster at a higher price per token; billed from usage credits.".into()),
        }),
        open_weight: false,
        input_modalities: Vec::new(),
        output_modalities: Vec::new(),
        native: Default::default(),
    }
}

/// The session's effort, thinking and speed once resolved against the model's capabilities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeKnobs {
    /// Value of `--effort`; `None`: the flag is left out and the CLI uses its own default.
    pub effort: Option<&'static str>,
    /// Thinking is switched off (`MAX_THINKING_TOKENS=0`).
    pub thinking_off: bool,
    /// Fast mode is launched on (`fastMode` in `--settings`).
    pub fast: bool,
}

/// Resolve `cfg.reasoning_effort` and `cfg.tuning.speed` for `cfg.model`. A request the model cannot honour (off on
/// a model that cannot be switched off, an unknown level, fast on a model without fast mode) is mapped or dropped,
/// never an error: an agent moved to another model must still start.
pub fn claude_knobs(cfg: &AgentSessionConfig) -> ClaudeKnobs {
    let caps = model_caps(&cfg.model);
    let requested = cfg.reasoning_effort.as_deref().map(|e| e.trim().to_ascii_lowercase());
    let resolved = caps.reasoning.resolve(requested.as_deref());
    // `resolve` only returns levels the model has; the lookup keeps the argv to values the CLI is known to accept.
    let effort = resolved.effort.as_deref().and_then(|e| EFFORT_LEVELS.iter().copied().find(|l| *l == e));
    ClaudeKnobs {
        effort: if resolved.enabled { effort } else { None },
        thinking_off: !resolved.enabled,
        fast: cfg.tuning.speed == Speed::Fast && caps.fast.is_some(),
    }
}

/// Environment changes for the `claude` process: variables to set and variables to drop. Dropping matters because the
/// daemon's own environment (or the user's) may carry a value that would silently override what the agent asked for
/// (`CLAUDE_CODE_EFFORT_LEVEL` beats `--effort`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeEnv {
    pub set: Vec<(&'static str, String)>,
    pub unset: Vec<&'static str>,
}

/// The CLI's auto-compaction follows the agent's [`CompactionPolicy`](mlc_protocol::tuning::CompactionPolicy)
/// (`CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`, or `DISABLE_AUTO_COMPACT` when compaction is off), and thinking is switched
/// off with `MAX_THINKING_TOKENS=0` (the CLI has no flag for it).
pub fn claude_env(cfg: &AgentSessionConfig) -> ClaudeEnv {
    let knobs = claude_knobs(cfg);
    let mut env = ClaudeEnv::default();
    if knobs.thinking_off {
        env.set.push(("MAX_THINKING_TOKENS", "0".into()));
    } else if cfg.reasoning_effort.as_deref().is_some_and(|e| !e.trim().is_empty()) {
        // An explicit request to think must not be undone by a stray `MAX_THINKING_TOKENS=0`.
        env.unset.push("MAX_THINKING_TOKENS");
    }
    if knobs.effort.is_some() {
        env.unset.push("CLAUDE_CODE_EFFORT_LEVEL");
    }
    let policy = &cfg.tuning.compaction;
    if policy.enabled {
        // The same 10..=95 range `CompactionPolicy::with_tuning` enforces.
        env.set.push(("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", policy.threshold_pct.clamp(10, 95).to_string()));
        env.unset.extend(["DISABLE_AUTO_COMPACT", "DISABLE_COMPACT"]);
    } else {
        env.set.push(("DISABLE_AUTO_COMPACT", "1".into()));
        env.unset.push("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE");
    }
    env
}

/// Full argv (excluding the program) used to start `claude` for `cfg`.
/// `resume` overrides `cfg.resume_session`.
///
/// Only user settings are loaded (`--setting-sources user`: the workspace's
/// `.claude/settings*.json` could define hooks or allow rules), only the
/// Malachite MCP server is used (`--strict-mcp-config`: a workspace
/// `.mcp.json` would start arbitrary programs), and hooks are disabled.
pub fn claude_args(cfg: &AgentSessionConfig, resume: Option<&str>, extra: &[String]) -> Vec<String> {
    let mut a: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let model = cfg.model.trim();
    if !model.is_empty() && model != "default" {
        a.push("--model".into());
        a.push(model.to_string());
    }
    if !cfg.system_prompt_append.trim().is_empty() {
        a.push("--append-system-prompt".into());
        a.push(cfg.system_prompt_append.clone());
    }
    if let Some(e) = claude_knobs(cfg).effort {
        a.push("--effort".into());
        a.push(e.to_string());
    }
    a.push("--setting-sources".into());
    a.push("user".into());
    a.push("--settings".into());
    a.push(session_settings_json_for(cfg));
    a.push("--permission-mode".into());
    a.push(PERMISSION_MODE.into());
    a.push("--mcp-config".into());
    a.push(mcp_config_json(cfg));
    a.push("--strict-mcp-config".into());
    a.push("--permission-prompt-tool".into());
    a.push(PERMISSION_PROMPT_TOOL.into());
    if !cfg.disallowed_tools.is_empty() {
        a.push("--disallowedTools".into());
        a.push(cfg.disallowed_tools.join(","));
    }
    if let Some(r) = resume.or(cfg.resume_session.as_deref()).filter(|s| !s.is_empty()) {
        a.push("--resume".into());
        a.push(r.to_string());
    }
    a.extend(extra.iter().cloned());
    a
}

/// One stream-json user turn line (without the trailing newline).
pub fn user_message_line(text: &str) -> String {
    json!({
        "type": "user",
        "session_id": "",
        "parent_tool_use_id": null,
        "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
    })
    .to_string()
}

/// [`AgentBackend`] that runs the official `claude` CLI headless.
#[derive(Clone, Debug)]
pub struct ClaudeCodeBackend {
    binary: Option<PathBuf>,
    extra_args: Vec<String>,
    interrupt_grace: Duration,
    /// None = [`sandbox_default`].
    sandbox: Option<bool>,
    pub(crate) deny_paths: Vec<PathBuf>,
    pub(crate) deny_sockets: Vec<PathBuf>,
}

impl Default for ClaudeCodeBackend {
    fn default() -> Self { Self::new() }
}

impl ClaudeCodeBackend {
    /// Uses [`locate_claude`] at `start` time.
    pub fn new() -> Self {
        Self {
            binary: None,
            extra_args: vec![],
            interrupt_grace: Duration::from_secs(10),
            sandbox: None,
            deny_paths: vec![],
            deny_sockets: vec![],
        }
    }

    /// Run `claude` under Seatbelt (see [`crate::sandbox`]) with the MCP bridge
    /// talking to a filtering [`BridgeProxy`] instead of the daemon socket.
    /// Default: on when `sandbox-exec` exists and `MLC_CLAUDE_SANDBOX` is not `0`.
    pub fn sandbox(mut self, on: bool) -> Self {
        self.sandbox = Some(on);
        self
    }

    /// Credential files/dirs the sandboxed `claude` tree may neither read nor
    /// write (default: [`crate::sandbox::default_deny_paths`]).
    pub fn deny_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.deny_paths = paths;
        self
    }

    /// Unix sockets that must stay unreachable from the sandbox, in addition to
    /// the session's `daemon_socket` and the default socket path.
    pub fn deny_sockets(mut self, paths: Vec<PathBuf>) -> Self {
        self.deny_sockets = paths;
        self
    }

    /// Whether sessions run sandboxed.
    pub fn is_sandboxed(&self) -> bool { self.sandbox.unwrap_or_else(sandbox_default) }

    /// Use an explicit `claude` binary (tests point this at a fake script).
    pub fn with_binary(path: impl Into<PathBuf>) -> Self {
        Self { binary: Some(path.into()), ..Self::new() }
    }

    /// Replace the `claude` binary of an already configured backend.
    pub fn binary_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.binary = Some(path.into());
        self
    }

    /// Extra CLI arguments appended after the standard ones.
    pub fn extra_args(mut self, args: Vec<String>) -> Self {
        self.extra_args = args;
        self
    }

    /// How long `interrupt` waits for the turn to end before sending SIGINT
    /// (and the same again before SIGKILL). Default 10s.
    pub fn interrupt_grace(mut self, d: Duration) -> Self {
        self.interrupt_grace = d;
        self
    }

    /// The binary that would be used, if any.
    pub fn binary(&self) -> Option<PathBuf> { self.binary.clone().or_else(locate_claude) }

    /// True if a `claude` binary can be found.
    pub fn is_available(&self) -> bool { self.binary().is_some() }

    /// Static model list (aliases accepted by `claude --model`; users may type any id). The capabilities are
    /// [`model_caps`]: efforts low..max, thinking that cannot be switched off for the aliases, fast mode for Opus.
    pub fn model_list() -> Vec<ModelInfo> {
        [("opus", "Claude Opus"), ("sonnet", "Claude Sonnet"), ("haiku", "Claude Haiku"), ("fable", "Claude Fable")]
            .into_iter()
            .map(|(id, name)| ModelInfo {
                provider: ProviderId::ClaudeCode,
                id: id.into(),
                display_name: name.into(),
                context_window: 200_000,
                supports_reasoning: true,
                caps: model_caps(id),
            })
            .collect()
    }

    /// Concrete start (same as the trait method, but returns the concrete type).
    pub async fn start_session(&self, mut cfg: AgentSessionConfig) -> LlmResult<ClaudeSession> {
        let binary = self.binary().ok_or_else(|| {
            LlmError::Other("`claude` CLI not found (install Claude Code or set MLC_CLAUDE_BIN)".into())
        })?;
        if !cfg.cwd.is_dir() {
            return Err(LlmError::Other(format!("agent workdir {} does not exist", cfg.cwd.display())));
        }
        if !binary.is_file() {
            // (sandbox-exec would start and only then fail to exec it)
            return Err(LlmError::Transport(format!("failed to spawn {}: no such file", binary.display())));
        }
        let (proxy, sandbox) = if self.is_sandboxed() {
            if !std::path::Path::new(SANDBOX_EXEC).exists() {
                return Err(LlmError::Other(format!("{SANDBOX_EXEC} is not available (set MLC_CLAUDE_SANDBOX=0 to run claude unconfined)")));
            }
            let proxy = BridgeProxy::start(cfg.daemon_socket.clone(), cfg.agent_id.clone())
                .map_err(|e| LlmError::Other(format!("starting the MCP bridge proxy: {e}")))?;
            let mut deny_sockets = vec![cfg.daemon_socket.clone(), mlc_protocol::paths::socket_path()];
            deny_sockets.extend(self.deny_sockets.iter().cloned());
            let deny_paths = if self.deny_paths.is_empty() { default_deny_paths() } else { self.deny_paths.clone() };
            let sb = ClaudeSandbox {
                workdir: cfg.cwd.clone(),
                home: std::env::var_os("HOME").map(PathBuf::from),
                bridge_dir: Some(proxy.dir().to_path_buf()),
                deny_paths,
                deny_sockets,
                extra_write: cfg.extra_write_paths.clone(),
            };
            cfg.daemon_socket = proxy.socket_path().to_path_buf();
            (Some(proxy), Some(sb))
        } else {
            (None, None)
        };
        let shared = Arc::new(Shared {
            sandbox,
            _proxy: proxy,
            binary,
            extra_args: self.extra_args.clone(),
            interrupt_grace: self.interrupt_grace,
            session_id: Mutex::new(cfg.resume_session.clone().filter(|s| !s.is_empty())),
            cfg,
            proc: tokio::sync::Mutex::new(None),
            turn: Mutex::new(None),
            turn_ended: Notify::new(),
            announced: Mutex::new(None),
            stderr_tail: Mutex::new(VecDeque::new()),
            shut_down: AtomicBool::new(false),
            turn_seq: AtomicU64::new(0),
            req_seq: AtomicU64::new(0),
            proc_gen: AtomicU64::new(0),
        });
        {
            let mut p = shared.proc.lock().await;
            *p = Some(Shared::spawn(&shared).await?);
        }
        Ok(ClaudeSession { shared })
    }
}

#[async_trait::async_trait]
impl AgentBackend for ClaudeCodeBackend {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(Self::model_list()) }

    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        Ok(Box::new(self.start_session(cfg).await?))
    }
}

/// A running `claude -p` process bound to one agent.
pub struct ClaudeSession {
    shared: Arc<Shared>,
}

impl ClaudeSession {
    /// Latest Claude Code session id (persist it to resume later).
    pub fn session_id(&self) -> Option<String> { self.shared.session_id.lock().unwrap().clone() }

    /// True while a turn is in progress.
    pub fn is_busy(&self) -> bool { self.shared.turn.lock().unwrap().is_some() }

    /// OS pid of the current CLI process, if it is running.
    pub async fn pid(&self) -> Option<u32> {
        self.shared.proc.lock().await.as_ref().filter(|p| p.alive.load(Ordering::SeqCst)).map(|p| p.pid)
    }
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        self.shared.shut_down.store(true, Ordering::SeqCst);
        // Closing stdin makes `claude -p` exit; the group is terminated too.
        if let Ok(mut p) = self.shared.proc.try_lock()
            && let Some(p) = p.take()
        {
            let grace = self.shared.interrupt_grace;
            let pgid = p.pid;
            drop(p);
            if group_alive(pgid) {
                signal_group(pgid, libc::SIGTERM);
                match tokio::runtime::Handle::try_current() {
                    Ok(h) => {
                        h.spawn(terminate_group(pgid, grace));
                    }
                    Err(_) => tracing::debug!(target: "mlc_claude_code", "no runtime: process group {pgid} got SIGTERM only"),
                }
            }
        }
    }
}

struct ActiveTurn {
    seq: u64,
    /// Generation of the process this turn was sent to.
    generation: u64,
    tx: UnboundedSender<LlmResult<AgentEvent>>,
    interrupted: bool,
}

struct Proc {
    stdin: ChildStdin,
    pid: u32,
    generation: u64,
    alive: Arc<AtomicBool>,
    exited: Arc<Notify>,
}

struct Shared {
    cfg: AgentSessionConfig,
    /// Seatbelt confinement of the process (None = unconfined).
    sandbox: Option<ClaudeSandbox>,
    /// Kept alive for the session: the MCP bridge connects to it.
    _proxy: Option<BridgeProxy>,
    binary: PathBuf,
    extra_args: Vec<String>,
    interrupt_grace: Duration,
    proc: tokio::sync::Mutex<Option<Proc>>,
    turn: Mutex<Option<ActiveTurn>>,
    turn_ended: Notify,
    session_id: Mutex<Option<String>>,
    /// Last session id delivered to a consumer as `SessionStarted`.
    announced: Mutex<Option<String>>,
    stderr_tail: Mutex<VecDeque<String>>,
    shut_down: AtomicBool,
    turn_seq: AtomicU64,
    req_seq: AtomicU64,
    proc_gen: AtomicU64,
}

fn signal(pid: u32, sig: libc::c_int) {
    if pid > 0 {
        // SAFETY: plain kill(2) on a pid we spawned and believe alive.
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

/// Signal the process group led by the `claude` process we spawned
/// (`process_group(0)`: pgid = its pid).
pub(crate) fn signal_group(pgid: u32, sig: libc::c_int) {
    if pgid > 1 {
        // SAFETY: plain killpg(2) on the group created for our child.
        unsafe {
            libc::killpg(pgid as libc::pid_t, sig);
        }
    }
}

/// Does the process group still have members?
pub(crate) fn group_alive(pgid: u32) -> bool {
    // SAFETY: signal 0 only checks for existence/permission.
    pgid > 1 && unsafe { libc::killpg(pgid as libc::pid_t, 0) } == 0
}

/// End every process left in the group: SIGTERM, then SIGKILL once `grace`
/// has passed. Returns as soon as the group is empty.
pub(crate) async fn terminate_group(pgid: u32, grace: Duration) {
    if !group_alive(pgid) {
        return;
    }
    signal_group(pgid, libc::SIGTERM);
    let deadline = tokio::time::Instant::now() + grace;
    while group_alive(pgid) {
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(target: "mlc_claude_code", "process group {pgid} survived SIGTERM; sending SIGKILL");
            signal_group(pgid, libc::SIGKILL);
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// sub-zero owner of an agent's `claude` process tree.
fn agent_owner(agent_id: &str) -> ProcOwner {
    match agent_id.parse::<AgentId>() {
        Ok(id) => ProcOwner::Agent(id),
        Err(_) => ProcOwner::Other(format!("agent-{agent_id}")),
    }
}

impl Shared {
    async fn spawn(this: &Arc<Shared>) -> LlmResult<Proc> {
        let resume = this.session_id.lock().unwrap().clone();
        let args = claude_args(&this.cfg, resume.as_deref(), &this.extra_args);
        tracing::info!(target: "mlc_claude_code", agent = %this.cfg.agent_id, binary = %this.binary.display(), resume = ?resume, "starting claude");
        let mut cmd = match &this.sandbox {
            Some(sb) => {
                let mut c = Command::new(SANDBOX_EXEC);
                c.arg("-p").arg(claude_profile(sb)).arg(&this.binary);
                c
            }
            None => Command::new(&this.binary),
        };
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy();
            if is_withheld_env(&k) {
                cmd.env_remove(k.as_ref());
            }
        }
        cmd.args(&args)
            // The binary must not replace itself (or be replaced) from inside the session.
            .env("DISABLE_AUTOUPDATER", "1")
            .current_dir(&this.cfg.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Nested launches from inside a Claude Code terminal are refused otherwise.
            .env_remove("CLAUDECODE")
            .envs(this.cfg.env.iter().map(|(k, v)| (k, v)))
            .env("MLC_AGENT_ID", &this.cfg.agent_id)
            // Own process group: stop/drop/exit end claude's descendants too.
            .process_group(0)
            .kill_on_drop(true);
        // After `cfg.env`: what the agent's tuning resolved to wins over a per-task variable of the same name.
        let knobs_env = claude_env(&this.cfg);
        for k in &knobs_env.unset {
            cmd.env_remove(k);
        }
        for (k, v) in &knobs_env.set {
            cmd.env(k, v);
        }
        // sub-zero attribution; inherited by the MCP bridge, Bash tools, LSPs…
        for (k, v) in tag_env_here(&agent_owner(&this.cfg.agent_id), LifetimeKind::Lease, None, Some("claude")) {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| LlmError::Transport(format!("failed to spawn {}: {e}", this.binary.display())))?;
        let pid = child.id().unwrap_or(0);
        if pid > 0 {
            // Hardened-runtime / platform binaries hide their env tag: report explicitly.
            mlc_protocol::subzero::report_spawn(mlc_protocol::subzero::Spawned {
                pid,
                owner: agent_owner(&this.cfg.agent_id),
                lifetime: LifetimeKind::Lease,
                deadline_ms: None,
                signature: Some("claude".into()),
            });
        }
        let stdin = child.stdin.take().ok_or_else(|| LlmError::Transport("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| LlmError::Transport("no stdout".into()))?;
        let stderr = child.stderr.take();
        let generation = this.proc_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let alive = Arc::new(AtomicBool::new(true));
        let exited = Arc::new(Notify::new());
        this.stderr_tail.lock().unwrap().clear();

        let stderr_task = stderr.map(|stderr| {
            let sh = Arc::downgrade(this);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "mlc_claude_code", "claude stderr: {line}");
                    let Some(sh) = sh.upgrade() else { continue };
                    let mut t = sh.stderr_tail.lock().unwrap();
                    if t.len() >= STDERR_TAIL {
                        t.pop_front();
                    }
                    t.push_back(line);
                }
            })
        });

        let sh = Arc::downgrade(this);
        let alive_r = alive.clone();
        let exited_r = exited.clone();
        let grace = this.interrupt_grace;
        tokio::spawn(async move {
            let mut mapper = StreamMapper::new();
            let mut lines = BufReader::new(stdout).lines();
            loop {
                let line = match lines.next_line().await {
                    Ok(Some(l)) => l,
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!(target: "mlc_claude_code", "claude stdout read failed: {e}");
                        break;
                    }
                };
                let Some(sh) = sh.upgrade() else { break };
                let mapped = mapper.map_line(&line);
                if let Some((req_id, subtype)) = mapped.control_request {
                    // We answer permission prompts over MCP, so any host-side request is unsupported.
                    let resp = json!({
                        "type": "control_response",
                        "response": { "subtype": "error", "request_id": req_id,
                                      "error": format!("malachite host does not handle `{subtype}`") },
                    });
                    let sh2 = sh.clone();
                    tokio::spawn(async move {
                        let _ = sh2.write_line(&resp.to_string()).await;
                    });
                }
                for ev in mapped.events {
                    sh.dispatch(ev);
                }
            }
            let status = child.wait().await;
            if let Some(t) = stderr_task {
                // Grandchildren (the MCP bridge) may keep stderr open: don't wait forever.
                let _ = tokio::time::timeout(Duration::from_millis(300), t).await;
            }
            alive_r.store(false, Ordering::SeqCst);
            if let Some(sh) = sh.upgrade() {
                let tail: Vec<String> = sh.stderr_tail.lock().unwrap().iter().cloned().collect();
                let status = match status {
                    Ok(s) => s.to_string(),
                    Err(e) => e.to_string(),
                };
                let mut msg = format!("claude exited ({status})");
                if !tail.is_empty() {
                    msg.push_str(": ");
                    msg.push_str(tail.join("\n").trim());
                }
                if !sh.shut_down.load(Ordering::SeqCst) {
                    tracing::warn!(target: "mlc_claude_code", agent = %sh.cfg.agent_id, "{msg}");
                }
                let turn = {
                    let mut slot = sh.turn.lock().unwrap();
                    if slot.as_ref().is_some_and(|t| t.generation == generation) { slot.take() } else { None }
                };
                if let Some(t) = turn {
                    let error = if t.interrupted { "interrupted".to_string() } else { msg };
                    let _ = t.tx.unbounded_send(Ok(AgentEvent::TurnDone { error: Some(error) }));
                    sh.turn_ended.notify_waiters();
                }
            }
            exited_r.notify_waiters();
            // Whatever claude left behind in its group (it crashed, or was
            // killed) is ended too.
            terminate_group(pid, grace).await;
        });

        Ok(Proc { stdin, pid, generation, alive, exited })
    }

    /// Route one mapped event to the active turn.
    fn dispatch(&self, ev: AgentEvent) {
        if let AgentEvent::SessionStarted { session_id } = &ev {
            *self.session_id.lock().unwrap() = Some(session_id.clone());
        }
        let mut turn = self.turn.lock().unwrap();
        let Some(t) = turn.as_mut() else {
            tracing::debug!(target: "mlc_claude_code", "event outside of a turn: {ev:?}");
            return;
        };
        let ev = match ev {
            AgentEvent::SessionStarted { session_id } => {
                let mut ann = self.announced.lock().unwrap();
                if ann.as_deref() == Some(session_id.as_str()) {
                    return;
                }
                *ann = Some(session_id.clone());
                AgentEvent::SessionStarted { session_id }
            }
            AgentEvent::TurnDone { .. } if t.interrupted => AgentEvent::TurnDone { error: Some("interrupted".into()) },
            other => other,
        };
        let done = matches!(ev, AgentEvent::TurnDone { .. });
        let _ = t.tx.unbounded_send(Ok(ev));
        if done {
            *turn = None;
            drop(turn);
            self.turn_ended.notify_waiters();
        }
    }

    async fn write_line(&self, line: &str) -> LlmResult<()> {
        let mut p = self.proc.lock().await;
        let Some(p) = p.as_mut() else { return Err(LlmError::Transport("claude is not running".into())) };
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        p.stdin.write_all(&buf).await.map_err(|e| LlmError::Transport(format!("write to claude: {e}")))?;
        p.stdin.flush().await.map_err(|e| LlmError::Transport(format!("write to claude: {e}")))
    }

    async fn send_interrupt(&self) -> LlmResult<()> {
        let n = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let line = json!({
            "type": "control_request",
            "request_id": format!("mlc-{n}"),
            "request": { "subtype": "interrupt" },
        });
        self.write_line(&line.to_string()).await
    }

    /// Wait until no turn is active, or `timeout` elapses. Returns true if idle.
    async fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.turn_ended.notified();
            if self.turn.lock().unwrap().is_none() {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.turn.lock().unwrap().is_none();
            }
        }
    }

    async fn current_pid(&self) -> Option<u32> {
        self.proc.lock().await.as_ref().filter(|p| p.alive.load(Ordering::SeqCst)).map(|p| p.pid)
    }

    /// Interrupt the active turn: control_request, then SIGINT, then SIGKILL.
    async fn interrupt(self: &Arc<Self>) -> LlmResult<()> {
        let seq = {
            let mut t = self.turn.lock().unwrap();
            match t.as_mut() {
                Some(t) => {
                    t.interrupted = true;
                    t.seq
                }
                None => return Ok(()),
            }
        };
        if let Err(e) = self.send_interrupt().await {
            tracing::warn!(target: "mlc_claude_code", "interrupt request failed: {e}; sending SIGINT");
            if let Some(pid) = self.current_pid().await {
                signal(pid, libc::SIGINT);
            }
        }
        let this = self.clone();
        tokio::spawn(async move {
            let still = |this: &Shared| this.turn.lock().unwrap().as_ref().is_some_and(|t| t.seq == seq);
            for sig in [libc::SIGINT, libc::SIGKILL] {
                this.wait_idle(this.interrupt_grace).await;
                if !still(&this) {
                    return;
                }
                if let Some(pid) = this.current_pid().await {
                    tracing::warn!(target: "mlc_claude_code", "turn did not stop; sending signal {sig} to claude");
                    if sig == libc::SIGKILL { signal_group(pid, sig) } else { signal(pid, sig) }
                }
            }
        });
        Ok(())
    }

    async fn send(self: &Arc<Self>, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(LlmError::Other("claude session was shut down".into()));
        }
        // A previous turn whose consumer went away is interrupted first.
        let abandoned = match self.turn.lock().unwrap().as_ref() {
            Some(t) if !t.tx.is_closed() => return Err(LlmError::Other("a turn is already running".into())),
            Some(_) => true,
            None => false,
        };
        if abandoned {
            self.interrupt().await?;
            if !self.wait_idle(self.interrupt_grace * 2 + Duration::from_secs(1)).await {
                *self.turn.lock().unwrap() = None;
            }
        }

        // (Re)start the process if it died; resume the known session.
        let generation = {
            let mut p = self.proc.lock().await;
            let dead = p.as_ref().is_none_or(|p| !p.alive.load(Ordering::SeqCst));
            if dead {
                *p = Some(Shared::spawn(self).await?);
            }
            p.as_ref().map(|p| p.generation).unwrap_or(0)
        };

        let (tx, rx) = mpsc::unbounded();
        let seq = self.turn_seq.fetch_add(1, Ordering::Relaxed);
        {
            let mut turn = self.turn.lock().unwrap();
            if turn.is_some() {
                return Err(LlmError::Other("a turn is already running".into()));
            }
            // Announce a session id learned outside of a turn (or from `resume`).
            let sid = self.session_id.lock().unwrap().clone();
            if let Some(sid) = sid {
                let mut ann = self.announced.lock().unwrap();
                if ann.as_deref() != Some(sid.as_str()) {
                    *ann = Some(sid.clone());
                    let _ = tx.unbounded_send(Ok(AgentEvent::SessionStarted { session_id: sid }));
                }
            }
            *turn = Some(ActiveTurn { seq, generation, tx, interrupted: false });
        }
        if let Err(e) = self.write_line(&user_message_line(&text)).await {
            let mut turn = self.turn.lock().unwrap();
            if turn.as_ref().is_some_and(|t| t.seq == seq) {
                *turn = None;
            }
            return Err(e);
        }
        Ok(rx.boxed())
    }

    /// Stop the process and everything in its group: stdin EOF (claude -p
    /// exits on its own), then SIGTERM to the group, then SIGKILL after
    /// `interrupt_grace`. The session id is kept.
    async fn shutdown(&self) -> LlmResult<()> {
        self.shut_down.store(true, Ordering::SeqCst);
        let proc = self.proc.lock().await.take();
        let Some(proc) = proc else { return Ok(()) };
        let Proc { stdin, pid, alive, exited, .. } = proc;
        let notified = exited.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        drop(stdin); // EOF → claude -p exits after the current turn
        if alive.load(Ordering::SeqCst) {
            let _ = tokio::time::timeout(Duration::from_secs(3), notified.as_mut()).await;
        }
        terminate_group(pid, self.interrupt_grace).await;
        Ok(())
    }
}

#[async_trait::async_trait]
impl AgentSession for ClaudeSession {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        self.shared.send(text).await
    }

    async fn interrupt(&self) -> LlmResult<()> { self.shared.interrupt().await }

    async fn shutdown(&self) -> LlmResult<()> { self.shared.shutdown().await }
}


#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::tuning::{CompactionPolicy, GuardrailPreset};

    fn cfg(model: &str, effort: Option<&str>) -> AgentSessionConfig {
        AgentSessionConfig {
            model: model.into(),
            cwd: PathBuf::from("/tmp/w"),
            system_prompt_append: String::new(),
            resume_session: None,
            agent_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            daemon_socket: PathBuf::from("/tmp/mlcd-test.sock"),
            mlc_binary: PathBuf::from("/usr/local/bin/mlc"),
            reasoning_effort: effort.map(str::to_string),
            env: vec![],
            extra_write_paths: vec![],
            disallowed_tools: vec![],
            tuning: Default::default(),
            extra_read_dirs: vec![],
        }
    }

    fn arg_after(args: &[String], flag: &str) -> Option<String> {
        args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1).cloned())
    }

    fn settings(c: &AgentSessionConfig) -> serde_json::Value {
        serde_json::from_str(&arg_after(&claude_args(c, None, &[]), "--settings").unwrap()).unwrap()
    }

    fn set(env: &ClaudeEnv, k: &str) -> Option<String> { env.set.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()) }

    #[test]
    fn an_effort_level_becomes_the_flag_and_clears_the_env_override_that_would_beat_it() {
        let c = cfg("sonnet", Some("high"));
        assert_eq!(arg_after(&claude_args(&c, None, &[]), "--effort").as_deref(), Some("high"));
        let env = claude_env(&c);
        assert!(env.unset.contains(&"CLAUDE_CODE_EFFORT_LEVEL"), "the variable outranks --effort");
        assert!(env.unset.contains(&"MAX_THINKING_TOKENS"), "an explicit effort must not meet a leaked MAX_THINKING_TOKENS=0");
        assert_eq!(set(&env, "MAX_THINKING_TOKENS"), None);
    }

    #[test]
    fn a_level_the_model_lacks_maps_to_the_nearest_and_unknown_strings_are_dropped() {
        // `minimal` is not a CLI level: the nearest one is `low`.
        assert_eq!(claude_knobs(&cfg("opus", Some("minimal"))).effort, Some("low"));
        assert_eq!(claude_knobs(&cfg("opus", Some("  XHigh "))).effort, Some("xhigh"));
        for bad in ["ultra", "persistent", "bogus", "--dangerously-skip-permissions", "", "  "] {
            let c = cfg("opus", Some(bad));
            assert_eq!(claude_knobs(&c).effort, None, "{bad:?}");
            let a = claude_args(&c, None, &[]);
            assert!(!a.contains(&"--effort".to_string()), "{bad:?}");
            assert!(!a.iter().any(|x| x.contains("dangerously")), "{bad:?}");
            assert_eq!(set(&claude_env(&c), "MAX_THINKING_TOKENS"), None, "{bad:?}: an unreadable request is not `off`");
        }
        assert_eq!(claude_knobs(&cfg("opus", None)).effort, None, "the model's own default");
    }

    #[test]
    fn thinking_off_is_an_env_var_and_only_where_the_cli_honours_it() {
        // A full id that accepts it: no --effort, MAX_THINKING_TOKENS=0.
        let c = cfg("claude-opus-5", Some("none"));
        assert!(!claude_args(&c, None, &[]).contains(&"--effort".to_string()));
        assert_eq!(set(&claude_env(&c), "MAX_THINKING_TOKENS").as_deref(), Some("0"));
        // The aliases resolve to models that cannot be switched off (Opus 5.5, Sonnet 5.5, Haiku 5.5, Fable):
        // off is refused, the CLI runs at its default and no variable is set that it would ignore anyway.
        for alias in ["opus", "sonnet", "haiku", "fable", "sonnet[1m]", "default", "", "claude-sonnet-5-5"] {
            let c = cfg(alias, Some("none"));
            assert!(!claude_knobs(&c).thinking_off, "{alias:?}");
            assert_eq!(set(&claude_env(&c), "MAX_THINKING_TOKENS"), None, "{alias:?}");
            assert!(!claude_args(&c, None, &[]).contains(&"--effort".to_string()), "{alias:?}");
        }
    }

    #[test]
    fn fast_mode_is_launched_only_for_a_fast_speed_on_a_model_that_has_it() {
        let fast = |model: &str, speed: Speed| {
            let mut c = cfg(model, None);
            c.tuning.speed = speed;
            settings(&c)["fastMode"].clone()
        };
        assert_eq!(fast("opus", Speed::Fast), true);
        assert_eq!(fast("claude-opus-5-5", Speed::Fast), true);
        // No fast tier: the request is ignored, never an error.
        assert_eq!(fast("sonnet", Speed::Fast), false);
        assert_eq!(fast("haiku", Speed::Fast), false);
        // Standard is written as false so the user's own persisted fast mode does not leak into agents.
        assert_eq!(fast("opus", Speed::Standard), false);
        // The rest of the settings (hooks off, no bypass) is untouched.
        let mut c = cfg("opus", None);
        c.tuning.speed = Speed::Fast;
        let s = settings(&c);
        assert_eq!(s["disableAllHooks"], true);
        assert_eq!(s["permissions"]["disableBypassPermissionsMode"], "disable");
    }

    #[test]
    fn the_auto_compaction_threshold_follows_the_policy_within_the_range_the_policy_allows() {
        let mut c = cfg("sonnet", None);
        c.tuning.compaction = CompactionPolicy::for_preset(GuardrailPreset::Moderate);
        let env = claude_env(&c);
        assert_eq!(set(&env, "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").as_deref(), Some("50"));
        assert!(env.unset.contains(&"DISABLE_AUTO_COMPACT"));
        // `threshold_pct` is a public field: out-of-range values are clamped, not passed on (`0` or `100` would
        // mean "never" or "always" to the CLI).
        for (given, sent) in [(0u8, "10"), (5, "10"), (73, "73"), (100, "95"), (255, "95")] {
            c.tuning.compaction.threshold_pct = given;
            assert_eq!(set(&claude_env(&c), "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").as_deref(), Some(sent), "{given}");
        }
        // Compaction off: the CLI's own is switched off and no threshold is left over.
        c.tuning.compaction.enabled = false;
        let env = claude_env(&c);
        assert_eq!(set(&env, "DISABLE_AUTO_COMPACT").as_deref(), Some("1"));
        assert_eq!(set(&env, "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"), None);
        assert!(env.unset.contains(&"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"));
    }

    #[test]
    fn the_model_list_offers_exactly_what_session_start_accepts() {
        let list = ClaudeCodeBackend::model_list();
        assert!(!list.is_empty());
        for m in &list {
            let r = &m.caps.reasoning;
            assert_eq!(r.efforts, ["low", "medium", "high", "xhigh", "max"], "{}", m.id);
            assert!(r.supported && m.caps.tools == Some(true) && m.caps.vision, "{}", m.id);
            // Every level the picker shows reaches the CLI unchanged.
            for choice in r.choices() {
                if choice.value == "none" || choice.value == "on" {
                    continue;
                }
                assert_eq!(claude_knobs(&cfg(&m.id, Some(&choice.value))).effort, Some(choice.value.as_str()), "{}", m.id);
            }
            // The list never promises an off switch that session start would ignore.
            assert_eq!(r.can_disable, claude_knobs(&cfg(&m.id, Some("none"))).thinking_off, "{}", m.id);
            // ...nor a fast mode it would not launch.
            let mut c = cfg(&m.id, None);
            c.tuning.speed = Speed::Fast;
            assert_eq!(m.caps.fast.is_some(), claude_knobs(&c).fast, "{}", m.id);
        }
        let fast: Vec<&str> = list.iter().filter(|m| m.caps.fast.is_some()).map(|m| m.id.as_str()).collect();
        assert_eq!(fast, ["opus"]);
        assert!(list.iter().all(|m| m.caps.fast.as_ref().is_none_or(|f| f.kind == FastKind::ClaudeFast)));
    }

    /// The knobs reach the real process: a fake `claude` reports its argv and the variables that matter.
    #[tokio::test]
    async fn the_knobs_reach_the_spawned_process() {
        const FAKE: &str = r#"#!/bin/sh
printf '%s\n' "$@" > args.txt
for v in MAX_THINKING_TOKENS CLAUDE_AUTOCOMPACT_PCT_OVERRIDE DISABLE_AUTO_COMPACT CLAUDE_CODE_EFFORT_LEVEL; do
  eval "val=\${$v-UNSET}"
  echo "$v=$val" >> env.txt
done
echo '{"type":"system","subtype":"init","session_id":"s1","tools":[]}'
while IFS= read -r line; do
  echo '{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"s1"}'
done
"#;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        std::fs::write(&bin, FAKE).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let run = |name: &'static str, build: Box<dyn Fn(&mut AgentSessionConfig)>| {
            let work = dir.path().join(name);
            std::fs::create_dir_all(&work).unwrap();
            let bin = bin.clone();
            async move {
                let mut c = cfg("opus", Some("max"));
                c.cwd = work.clone();
                build(&mut c);
                let backend = ClaudeCodeBackend::with_binary(bin).sandbox(false);
                let session = backend.start(c).await.unwrap();
                let turn = session.send("hi".into()).await.unwrap();
                let _ = tokio::time::timeout(Duration::from_secs(10), turn.collect::<Vec<_>>()).await.expect("turn timed out");
                session.shutdown().await.unwrap();
                let args: Vec<String> =
                    std::fs::read_to_string(work.join("args.txt")).unwrap().lines().map(str::to_string).collect();
                let env = std::fs::read_to_string(work.join("env.txt")).unwrap();
                (args, env)
            }
        };

        // Max effort, fast, a 40% threshold; a per-task CLAUDE_CODE_EFFORT_LEVEL that would beat --effort is dropped.
        let (args, env) = run("fast", Box::new(|c| {
            c.tuning.speed = Speed::Fast;
            c.tuning.compaction.threshold_pct = 40;
            c.env = vec![("CLAUDE_CODE_EFFORT_LEVEL".into(), "low".into())];
        }))
        .await;
        assert_eq!(arg_after(&args, "--effort").as_deref(), Some("max"));
        let settings: serde_json::Value = serde_json::from_str(&arg_after(&args, "--settings").unwrap()).unwrap();
        assert_eq!(settings["fastMode"], true);
        assert!(env.contains("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE=40\n"), "{env}");
        assert!(env.contains("CLAUDE_CODE_EFFORT_LEVEL=UNSET\n"), "{env}");
        assert!(env.contains("MAX_THINKING_TOKENS=UNSET\n") && env.contains("DISABLE_AUTO_COMPACT=UNSET\n"), "{env}");

        // Thinking off on a model that allows it, compaction disabled.
        let (args, env) = run("off", Box::new(|c| {
            c.model = "claude-opus-5".into();
            c.reasoning_effort = Some("none".into());
            c.tuning.compaction.enabled = false;
        }))
        .await;
        assert!(!args.contains(&"--effort".to_string()));
        assert!(env.contains("MAX_THINKING_TOKENS=0\n") && env.contains("DISABLE_AUTO_COMPACT=1\n"), "{env}");
        assert!(env.contains("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE=UNSET\n"), "{env}");
        assert!(!args.iter().any(|a| a.contains("dangerously")));
    }
}
