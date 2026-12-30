//! [`AdkBackend`]: one long-lived ADK runner process per agent (gemini.md §9).
//!
//! Command: `[sandbox prefix…] <venv>/bin/python -I <data>/adk/runner/malachite_adk_runner.py`, cwd = the agent's
//! working copy. The process leads its own process group, is tagged for sub-zero (owner = the agent, lifetime
//! `lease`, signature `adk`) and reported. Its environment is cleared to `PATH`, `HOME`, `LANG`, `TMPDIR` plus the
//! `MLC_*` and Google variables of [`adk_env`]; no API key variable ever reaches it (G15).
//!
//! Stopping: stdin is closed, SIGTERM goes to the group after 5 s, SIGKILL 10 s later. Interrupt: an `interrupt`
//! line, SIGINT to the group after 3 s without `turn_done`, SIGKILL after the stop grace. A crash ends the turn
//! with "The ADK runner stopped: <last stderr line>"; three crashes within 10 minutes refuse further turns of the
//! session with that line. The next message after a stop starts the process again with `MLC_ADK_SESSION`.

use crate::install::INSTALL_HINT;
use crate::stream::{interrupt_line, user_line, Mapped, StreamMapper, MAX_LINE_BYTES};
use crate::{ensure_runner, AdkPaths};
use futures::channel::mpsc::{self, UnboundedSender};
use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, LlmError, LlmResult, MediaInput};
use mlc_protocol::process::group_alive;
use mlc_protocol::subzero::{report_spawn, tag_env_here, LifetimeKind, ProcOwner, Spawned};
use mlc_protocol::{AgentId, ModelInfo, ProviderId};
use std::any::Any;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::Notify;

/// Slug of the provider (`hosted:google-adk`).
pub const ADK_PROVIDER_SLUG: &str = "google-adk";

/// The daemon's environment variables the child keeps; everything else is cleared.
pub const ENV_ALLOW: [&str; 4] = ["PATH", "HOME", "LANG", "TMPDIR"];

/// Variables that are never passed, whatever the per-task environment says (G15).
pub const ENV_DENY: [&str; 4] = ["GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_GENAI_API_KEY", "GOOGLE_CLOUD_API_KEY"];

/// Bytes of stderr kept for error messages.
const STDERR_TAIL_BYTES: usize = 16 * 1024;
/// Crashes within [`CRASH_WINDOW`] that stop the session.
const CRASH_LIMIT: usize = 3;
const CRASH_WINDOW: Duration = Duration::from_secs(600);

/// The Google side of the child's environment, asked for at every process start (a sign-in may have changed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoogleEnv {
    /// The ADC file (`AdcSource` path) for `GOOGLE_APPLICATION_CREDENTIALS`. The child reads it with google-auth.
    pub adc_path: Option<PathBuf>,
    pub project: String,
    pub location: String,
}

/// Where the daemon gets [`GoogleEnv`]: an error (signed out, no project) refuses the start with its message.
pub type GoogleEnvSource = Arc<dyn Fn() -> LlmResult<GoogleEnv> + Send + Sync>;

/// How the daemon confines a session (G14): the argv put before the interpreter (`sandbox-exec -p <profile>`), a
/// replacement daemon socket for the MCP bridge (a filtering proxy), and whatever must live as long as the
/// session (the proxy). On Linux the sandbox is `jail` instead of a prefix.
#[derive(Default)]
pub struct SandboxPlan {
    pub prefix: Vec<String>,
    #[cfg(target_os = "linux")]
    pub jail: Option<mlc_jail::Jail>,
    pub daemon_socket: Option<PathBuf>,
    pub guard: Option<Box<dyn Any + Send + Sync>>,
}

/// Builds the [`SandboxPlan`] of a session from its config and its state dir (which must stay writable).
pub type SandboxWrapper = Arc<dyn Fn(&AgentSessionConfig, &Path) -> LlmResult<SandboxPlan> + Send + Sync>;

/// The per-agent state dir (SQLite session store, instruction file).
pub type StateDirFn = Arc<dyn Fn(&AgentSessionConfig) -> PathBuf + Send + Sync>;

/// [`AgentBackend`] for `hosted:google-adk`.
#[derive(Clone)]
pub struct AdkBackend {
    paths: AdkPaths,
    python: Option<PathBuf>,
    google: GoogleEnvSource,
    models: Arc<Mutex<Vec<ModelInfo>>>,
    wrapper: Option<SandboxWrapper>,
    state_dir: Option<StateDirFn>,
    interrupt_grace: Duration,
    rate_waits: Vec<Duration>,
    stop_grace: Duration,
    kill_grace: Duration,
}

impl std::fmt::Debug for AdkBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdkBackend").field("paths", &self.paths).field("python", &self.python).finish_non_exhaustive()
    }
}

impl AdkBackend {
    /// A backend whose runtime lives under `paths` and whose Google side comes from `google`.
    pub fn new(paths: AdkPaths, google: impl Fn() -> LlmResult<GoogleEnv> + Send + Sync + 'static) -> Self {
        Self {
            paths,
            python: None,
            google: Arc::new(google),
            models: Arc::new(Mutex::new(Vec::new())),
            wrapper: None,
            state_dir: None,
            interrupt_grace: Duration::from_secs(3),
            rate_waits: RATE_WAITS.to_vec(),
            stop_grace: Duration::from_secs(5),
            kill_grace: Duration::from_secs(10),
        }
    }

    /// The same Google side for every start.
    pub fn with_google_env(paths: AdkPaths, env: GoogleEnv) -> Self { Self::new(paths, move || Ok(env.clone())) }

    /// Use this interpreter instead of `<venv>/bin/python` (tests point it at a fake runner script).
    pub fn python(mut self, path: impl Into<PathBuf>) -> Self {
        self.python = Some(path.into());
        self
    }

    /// Confine every session with the daemon's wrapper (G14).
    pub fn sandbox(mut self, wrapper: SandboxWrapper) -> Self {
        self.wrapper = Some(wrapper);
        self
    }

    /// Where an agent's ADK state lives (default `<data>/adk/agents/<agent id>`).
    pub fn state_dir(mut self, f: StateDirFn) -> Self {
        self.state_dir = Some(f);
        self
    }

    /// How long `interrupt` waits for `turn_done` before SIGINT (default 3 s).
    /// The waits of a rate-limited turn before it continues by itself ([`RATE_WAITS`]; empty ends it at once).
    pub fn rate_waits(mut self, waits: Vec<Duration>) -> Self {
        self.rate_waits = waits;
        self
    }

    pub fn interrupt_grace(mut self, d: Duration) -> Self {
        self.interrupt_grace = d;
        self
    }

    /// How long a stop waits after closing stdin before SIGTERM (default 5 s), and after SIGTERM before SIGKILL
    /// (default 10 s; also the wait between SIGINT and SIGKILL of an interrupt).
    pub fn stop_grace(mut self, after_eof: Duration, after_term: Duration) -> Self {
        self.stop_grace = after_eof;
        self.kill_grace = after_term;
        self
    }

    /// The models (the chat models of `google-cloud`; the daemon refreshes them).
    pub fn set_models(&self, models: Vec<ModelInfo>) { *self.models.lock().unwrap() = models; }

    /// The interpreter that would run the runner.
    pub fn interpreter(&self) -> PathBuf { self.python.clone().unwrap_or_else(|| self.paths.python()) }

    /// The runtime is installed (or a test interpreter is set).
    pub fn is_installed(&self) -> bool { self.interpreter().is_file() }

    pub fn paths(&self) -> &AdkPaths { &self.paths }

    /// The models an ADK agent may run: those that call tools and do not make images (G12, §10).
    pub fn model_list(&self) -> Vec<ModelInfo> {
        let provider = ProviderId::Hosted(ADK_PROVIDER_SLUG.into());
        self.models
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.caps.can_drive_agent() && !m.caps.output_modalities.iter().any(|o| o == "image") && !m.id.contains("-image"))
            .map(|m| ModelInfo { provider: provider.clone(), ..m.clone() })
            .collect()
    }

    /// The state dir of the agent of `cfg`.
    pub fn agent_state_dir(&self, cfg: &AgentSessionConfig) -> PathBuf {
        match &self.state_dir {
            Some(f) => f(cfg),
            None => self.paths.agent_state(&cfg.agent_id),
        }
    }

    /// Concrete start (same as the trait method, but returns the concrete type). Starts the process.
    pub async fn start_session(&self, mut cfg: AgentSessionConfig) -> LlmResult<AdkSession> {
        let python = self.interpreter();
        if !python.is_file() {
            return Err(LlmError::Other(INSTALL_HINT.into()));
        }
        if !cfg.cwd.is_dir() {
            return Err(LlmError::Other(format!("agent workdir {} does not exist", cfg.cwd.display())));
        }
        if cfg.model.trim().is_empty() {
            cfg.model = self.model_list().first().map(|m| m.id.clone()).ok_or_else(|| LlmError::Other("No Gemini model for the ADK agent.".into()))?;
        }
        let runner = ensure_runner(&self.paths).map_err(|e| LlmError::Other(format!("writing the ADK runner: {e}")))?;
        let state_dir = self.agent_state_dir(&cfg);
        std::fs::create_dir_all(&state_dir).map_err(|e| LlmError::Other(format!("creating {}: {e}", state_dir.display())))?;
        let plan = match &self.wrapper {
            Some(w) => w(&cfg, &state_dir)?,
            None => SandboxPlan::default(),
        };
        if let Some(sock) = &plan.daemon_socket {
            cfg.daemon_socket = sock.clone();
        }
        let shared = Arc::new(Shared {
            session_id: Mutex::new(cfg.resume_session.clone().filter(|s| !s.is_empty())),
            cfg,
            state_dir,
            prefix: plan.prefix,
            #[cfg(target_os = "linux")]
            jail: plan.jail,
            _guard: plan.guard,
            python,
            runner,
            google: self.google.clone(),
            interrupt_grace: self.interrupt_grace,
            rate_waits: self.rate_waits.clone(),
            stop_grace: self.stop_grace,
            kill_grace: self.kill_grace,
            proc: tokio::sync::Mutex::new(None),
            turn: Mutex::new(None),
            turn_ended: Notify::new(),
            announced: Mutex::new(None),
            stderr_tail: Mutex::new(VecDeque::new()),
            fatal: Mutex::new(None),
            crashes: Mutex::new(VecDeque::new()),
            broken: Mutex::new(None),
            adk_version: Mutex::new(None),
            shut_down: AtomicBool::new(false),
            turn_seq: AtomicU64::new(0),
            proc_gen: AtomicU64::new(0),
        });
        {
            let mut p = shared.proc.lock().await;
            *p = Some(Shared::spawn(&shared).await?);
        }
        Ok(AdkSession { shared })
    }
}

#[async_trait::async_trait]
impl AgentBackend for AdkBackend {
    fn provider(&self) -> ProviderId { ProviderId::Hosted(ADK_PROVIDER_SLUG.into()) }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(self.model_list()) }

    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> { Ok(Box::new(self.start_session(cfg).await?)) }
}

/// The effort the runner gets in `MLC_ADK_THINKING`: `none`, `minimal`, `low`, `medium` or `high` (xhigh and max
/// are `high`, Gemini's top). Unknown strings are dropped (the model's default).
pub fn effort_for_adk(effort: Option<&str>) -> Option<&'static str> {
    Some(match mlc_protocol::reasoning::request_effort(effort)?.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => "none",
        "minimal" => "minimal",
        "low" => "low",
        "medium" => "medium",
        "high" | "xhigh" | "max" => "high",
        _ => return None,
    })
}

/// The Malachite and Google variables of the child (after the allow-listed ones and the per-task ones).
/// `instruction` is the file holding the system prompt (`MLC_ADK_INSTRUCTION`).
pub fn adk_env(cfg: &AgentSessionConfig, google: &GoogleEnv, state_dir: &Path, instruction: &Path) -> Vec<(String, String)> {
    let p = |p: &Path| p.to_string_lossy().into_owned();
    let mut v: Vec<(String, String)> = vec![
        ("MLC_AGENT_ID".into(), cfg.agent_id.clone()),
        ("MLC_DAEMON_SOCKET".into(), p(&cfg.daemon_socket)),
        ("MLC_BIN".into(), p(&cfg.mlc_binary)),
        ("MLC_ADK_MODEL".into(), cfg.model.clone()),
        ("MLC_ADK_DB".into(), p(&state_dir.join("sessions.db"))),
        ("MLC_ADK_INSTRUCTION".into(), p(instruction)),
        ("GOOGLE_GENAI_USE_ENTERPRISE".into(), "True".into()),
        ("GOOGLE_GENAI_USE_VERTEXAI".into(), "True".into()),
        ("GOOGLE_CLOUD_PROJECT".into(), google.project.clone()),
        ("GOOGLE_CLOUD_LOCATION".into(), google.location.clone()),
        ("PYTHONUNBUFFERED".into(), "1".into()),
        ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
    ];
    if let Some(t) = effort_for_adk(cfg.reasoning_effort.as_deref()) {
        v.push(("MLC_ADK_THINKING".into(), t.into()));
    }
    if let Some(adc) = &google.adc_path {
        v.push(("GOOGLE_APPLICATION_CREDENTIALS".into(), p(adc)));
    }
    v
}

/// A per-task variable that is never passed: a key-like name, a name [`adk_env`] owns, or a sub-zero tag.
fn withheld(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    ENV_DENY.contains(&n.as_str())
        || n.contains("API_KEY")
        || mlc_protocol::keys::is_credential_env(&n)
        || n.starts_with("GOOGLE_")
        || n.starts_with("MLC_")
        || n.starts_with("PYTHON")
}

/// A running ADK runner bound to one agent.
pub struct AdkSession {
    shared: Arc<Shared>,
}

impl AdkSession {
    /// The ADK session id (persist it to resume later).
    pub fn session_id(&self) -> Option<String> { self.shared.session_id.lock().unwrap().clone() }

    /// True while a turn is in progress.
    pub fn is_busy(&self) -> bool { self.shared.turn.lock().unwrap().is_some() }

    /// OS pid of the runner (its process group id), if it is running.
    pub async fn pid(&self) -> Option<u32> { self.shared.current_pid().await }

    /// The ADK version the runner reported.
    pub fn adk_version(&self) -> Option<String> { self.shared.adk_version.lock().unwrap().clone() }
}

impl Drop for AdkSession {
    fn drop(&mut self) {
        self.shared.shut_down.store(true, Ordering::SeqCst);
        if let Ok(mut p) = self.shared.proc.try_lock()
            && let Some(p) = p.take()
        {
            let pgid = p.pid;
            let grace = self.shared.kill_grace;
            drop(p);
            if group_alive(pgid) {
                signal_group(pgid, libc::SIGTERM);
                if let Ok(h) = tokio::runtime::Handle::try_current() {
                    h.spawn(terminate_group(pgid, grace));
                }
            }
        }
    }
}

struct ActiveTurn {
    seq: u64,
    generation: u64,
    tx: UnboundedSender<LlmResult<AgentEvent>>,
    interrupted: bool,
    /// Rate-limit waits taken in this turn (see [`RATE_WAITS`]).
    rate_waits: usize,
    /// Waiting out a rate limit: the runner is idle, the turn is not over.
    rate_waiting: bool,
}

/// When Google still rate-limits after the runner's own retries, the turn is not ended: it waits this long and
/// continues by itself, at most this many times. Then the turn ends with the plain sentence.
pub const RATE_WAITS: [Duration; 3] = [Duration::from_secs(60), Duration::from_secs(120), Duration::from_secs(240)];
/// What the runner is sent to continue a rate-limited turn.
pub const RATE_CONTINUE: &str = "(Malachite: Google rate-limited the last step and the wait is over. Continue exactly where you stopped; do not repeat finished steps.)";

struct Proc {
    stdin: ChildStdin,
    pid: u32,
    generation: u64,
    alive: Arc<AtomicBool>,
    exited: Arc<Notify>,
}

struct Shared {
    cfg: AgentSessionConfig,
    state_dir: PathBuf,
    prefix: Vec<String>,
    #[cfg(target_os = "linux")]
    jail: Option<mlc_jail::Jail>,
    _guard: Option<Box<dyn Any + Send + Sync>>,
    python: PathBuf,
    runner: PathBuf,
    google: GoogleEnvSource,
    interrupt_grace: Duration,
    rate_waits: Vec<Duration>,
    stop_grace: Duration,
    kill_grace: Duration,
    proc: tokio::sync::Mutex<Option<Proc>>,
    turn: Mutex<Option<ActiveTurn>>,
    turn_ended: Notify,
    session_id: Mutex<Option<String>>,
    announced: Mutex<Option<String>>,
    stderr_tail: Mutex<VecDeque<String>>,
    fatal: Mutex<Option<String>>,
    crashes: Mutex<VecDeque<Instant>>,
    /// Set after [`CRASH_LIMIT`] crashes: every new turn is refused with it.
    broken: Mutex<Option<String>>,
    adk_version: Mutex<Option<String>>,
    shut_down: AtomicBool,
    turn_seq: AtomicU64,
    proc_gen: AtomicU64,
}

fn signal_group(pgid: u32, sig: libc::c_int) {
    if pgid > 1 {
        // SAFETY: killpg(2) on the group created for our child (`process_group(0)`: pgid = its pid).
        unsafe {
            libc::killpg(pgid as libc::pid_t, sig);
        }
    }
}

/// SIGTERM to the group, SIGKILL once `grace` has passed. Returns as soon as the group is empty.
async fn terminate_group(pgid: u32, grace: Duration) {
    if !group_alive(pgid) {
        return;
    }
    signal_group(pgid, libc::SIGTERM);
    let deadline = tokio::time::Instant::now() + grace;
    while group_alive(pgid) {
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(target: "mlc_adk", "process group {pgid} survived SIGTERM; sending SIGKILL");
            signal_group(pgid, libc::SIGKILL);
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn agent_owner(agent_id: &str) -> ProcOwner {
    match agent_id.parse::<AgentId>() {
        Ok(id) => ProcOwner::Agent(id),
        Err(_) => ProcOwner::Other(format!("agent-{agent_id}")),
    }
}

/// What a read of one stdout line gave.
enum LineRead {
    Line,
    Eof,
    TooLong,
}

/// Read one `\n`-terminated line into `buf` (without the newline), refusing lines over `max` bytes.
async fn read_line_limited<R: AsyncBufRead + Unpin>(r: &mut R, buf: &mut Vec<u8>, max: usize) -> std::io::Result<LineRead> {
    buf.clear();
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(if buf.is_empty() { LineRead::Eof } else { LineRead::Line });
        }
        let (take, done) = match memchr(chunk) {
            Some(i) => (i, true),
            None => (chunk.len(), false),
        };
        if buf.len() + take > max {
            return Ok(LineRead::TooLong);
        }
        buf.extend_from_slice(&chunk[..take]);
        r.consume(if done { take + 1 } else { take });
        if done {
            return Ok(LineRead::Line);
        }
    }
}

fn memchr(b: &[u8]) -> Option<usize> { b.iter().position(|&c| c == b'\n') }

/// Write `text` to `path` through a temp file and a rename.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

impl Shared {
    async fn spawn(this: &Arc<Shared>) -> LlmResult<Proc> {
        let google = (this.google)()?;
        let instruction = this.state_dir.join("instruction.md");
        write_atomic(&instruction, &this.cfg.system_prompt_append)
            .map_err(|e| LlmError::Other(format!("writing {}: {e}", instruction.display())))?;
        let resume = this.session_id.lock().unwrap().clone();
        tracing::info!(target: "mlc_adk", agent = %this.cfg.agent_id, model = %this.cfg.model, resumed = resume.is_some(), "starting the ADK runner");
        // sub-zero attribution; inherited by the `mlc mcp` bridge the runner starts.
        let owner = agent_owner(&this.cfg.agent_id);
        let dress = |cmd: &mut Command| {
            cmd.arg("-I").arg(&this.runner).env_clear();
            for k in ENV_ALLOW {
                if let Some(v) = std::env::var_os(k) {
                    cmd.env(k, v);
                }
            }
            for (k, v) in &this.cfg.env {
                if !withheld(k) {
                    cmd.env(k, v);
                }
            }
            for (k, v) in adk_env(&this.cfg, &google, &this.state_dir, &instruction) {
                cmd.env(k, v);
            }
            if let Some(sid) = &resume {
                cmd.env("MLC_ADK_SESSION", sid);
            }
            for (k, v) in tag_env_here(&owner, LifetimeKind::Lease, None, Some("adk")) {
                cmd.env(k, v);
            }
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        };
        let failed = |e: std::io::Error| LlmError::Transport(format!("failed to start the ADK runner {}: {e}", this.python.display()));
        #[cfg(target_os = "linux")]
        let jailed = match &this.jail {
            Some(jail) => {
                let make = || {
                    let mut cmd = Command::from(jail.command(&this.python)?);
                    dress(&mut cmd);
                    // The shared folder for temporary files is not there; its own one is found under this name.
                    cmd.env("TMPDIR", "/tmp");
                    std::io::Result::Ok(cmd)
                };
                // What it said already goes on being the beginning of its stderr.
                Some(mlc_jail::spawn(make).await.map_err(|e| LlmError::Other(e.to_string()))?)
            }
            None => None,
        };
        #[cfg(not(target_os = "linux"))]
        let jailed: Option<(tokio::process::Child, Vec<u8>)> = None;
        let (mut child, said) = match jailed {
            Some(c) => c,
            None => {
                let mut cmd = match this.prefix.split_first() {
                    Some((prog, rest)) => {
                        let mut c = Command::new(prog);
                        c.args(rest).arg(&this.python);
                        c
                    }
                    None => Command::new(&this.python),
                };
                dress(&mut cmd);
                cmd.current_dir(&this.cfg.cwd).process_group(0);
                (cmd.spawn().map_err(failed)?, Vec::new())
            }
        };
        let pid = child.id().unwrap_or(0);
        if pid > 0 {
            report_spawn(Spawned { pid, owner, lifetime: LifetimeKind::Lease, deadline_ms: None, signature: Some("adk".into()) });
        }
        let stdin = child.stdin.take().ok_or_else(|| LlmError::Transport("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| LlmError::Transport("no stdout".into()))?;
        let stderr = child.stderr.take().map(|rest| tokio::io::AsyncReadExt::chain(std::io::Cursor::new(said), rest));
        let generation = this.proc_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let alive = Arc::new(AtomicBool::new(true));
        let exited = Arc::new(Notify::new());
        this.stderr_tail.lock().unwrap().clear();
        *this.fatal.lock().unwrap() = None;

        let stderr_task = stderr.map(|stderr| {
            let sh = Arc::downgrade(this);
            tokio::spawn(async move {
                // A line longer than the tail comes in pieces (the limit is above the reader's 8 KiB buffer, so every
                // read takes something).
                let mut stderr = BufReader::new(stderr);
                let mut buf = Vec::new();
                while let Ok(LineRead::Line | LineRead::TooLong) = read_line_limited(&mut stderr, &mut buf, STDERR_TAIL_BYTES).await {
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    let Some(sh) = sh.upgrade() else { continue };
                    tracing::debug!(target: "mlc_adk", agent = %sh.cfg.agent_id, "adk stderr: {line}");
                    let mut t = sh.stderr_tail.lock().unwrap();
                    t.push_back(line);
                    while t.iter().map(|l| l.len() + 1).sum::<usize>() > STDERR_TAIL_BYTES && t.len() > 1 {
                        t.pop_front();
                    }
                }
            })
        });

        let sh = Arc::downgrade(this);
        let alive_r = alive.clone();
        let exited_r = exited.clone();
        let kill_grace = this.kill_grace;
        tokio::spawn(async move {
            let mut mapper = StreamMapper::new();
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            let mut broke = false;
            loop {
                let read = read_line_limited(&mut reader, &mut buf, MAX_LINE_BYTES).await;
                let Some(sh) = sh.upgrade() else { break };
                let mapped = match read {
                    Ok(LineRead::Line) => mapper.map_line(&String::from_utf8_lossy(&buf)),
                    Ok(LineRead::TooLong) => mapper.oversize(),
                    Ok(LineRead::Eof) => break,
                    Err(e) => {
                        tracing::warn!(target: "mlc_adk", "ADK runner stdout read failed: {e}");
                        break;
                    }
                };
                let Mapped { events, fatal, stop, adk_version } = mapped;
                if let Some(v) = adk_version {
                    *sh.adk_version.lock().unwrap() = Some(v);
                }
                if let Some(f) = fatal {
                    tracing::warn!(target: "mlc_adk", agent = %sh.cfg.agent_id, "ADK runner: {f}");
                    *sh.fatal.lock().unwrap() = Some(f);
                }
                for ev in events {
                    sh.dispatch(ev, generation);
                }
                if stop {
                    broke = true;
                    // Dead from here on: the next turn starts a new process.
                    alive_r.store(false, Ordering::SeqCst);
                    tracing::warn!(target: "mlc_adk", agent = %sh.cfg.agent_id, "ADK runner broke the line protocol; stopping it");
                    signal_group(pid, libc::SIGKILL);
                    break;
                }
            }
            drop(reader);
            let status = child.wait().await;
            alive_r.store(false, Ordering::SeqCst);
            if let Some(t) = stderr_task {
                // The MCP bridge may keep stderr open: do not wait forever.
                let _ = tokio::time::timeout(Duration::from_millis(300), t).await;
            }
            if let Some(sh) = sh.upgrade() {
                sh.on_exit(generation, status, broke);
            }
            exited_r.notify_waiters();
            terminate_group(pid, kill_grace).await;
        });

        Ok(Proc { stdin, pid, generation, alive, exited })
    }

    /// The process of `generation` ended: end its turn, count the crash.
    fn on_exit(&self, generation: u64, status: std::io::Result<std::process::ExitStatus>, broke: bool) {
        let stopping = self.shut_down.load(Ordering::SeqCst);
        let fatal = self.fatal.lock().unwrap().clone();
        let last = self.stderr_tail.lock().unwrap().iter().rev().find(|l| !l.trim().is_empty()).cloned();
        let why = fatal.or(last).unwrap_or_else(|| match &status {
            Ok(s) => format!("it exited ({s})"),
            Err(e) => e.to_string(),
        });
        let msg = format!("The ADK runner stopped: {}", why.trim());
        let turn = {
            let mut slot = self.turn.lock().unwrap();
            if slot.as_ref().is_some_and(|t| t.generation == generation) { slot.take() } else { None }
        };
        let interrupted = turn.as_ref().is_some_and(|t| t.interrupted);
        if !stopping && !interrupted && !broke {
            tracing::warn!(target: "mlc_adk", agent = %self.cfg.agent_id, "{msg}");
            let mut crashes = self.crashes.lock().unwrap();
            let now = Instant::now();
            crashes.push_back(now);
            while crashes.front().is_some_and(|t| now.duration_since(*t) > CRASH_WINDOW) {
                crashes.pop_front();
            }
            if crashes.len() >= CRASH_LIMIT {
                *self.broken.lock().unwrap() = Some(msg.clone());
            }
        }
        if let Some(t) = turn {
            let error = if t.interrupted { "interrupted".to_string() } else { msg };
            let _ = t.tx.unbounded_send(Ok(AgentEvent::TurnDone { error: Some(error) }));
            self.turn_ended.notify_waiters();
        }
    }

    /// Route one mapped event to the active turn of `generation`.
    fn dispatch(self: &Arc<Self>, ev: AgentEvent, generation: u64) {
        if let AgentEvent::SessionStarted { session_id } = &ev {
            *self.session_id.lock().unwrap() = Some(session_id.clone());
        }
        let mut turn = self.turn.lock().unwrap();
        let Some(t) = turn.as_mut().filter(|t| t.generation == generation) else {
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
            AgentEvent::TurnDone { error: Some(e) } if e == crate::stream::RATE_LIMITED && t.rate_waits < self.rate_waits.len() => {
                // Wait the rate limit out and continue the same turn, instead of ending it for nobody to resume.
                let wait = self.rate_waits[t.rate_waits];
                t.rate_waits += 1;
                t.rate_waiting = true;
                let secs = wait.as_secs();
                let after = if secs >= 60 { format!("{} min", secs.div_ceil(60)) } else { format!("{} s", secs.max(1)) };
                let note = format!("\n\n_Google is rate-limiting this project; continuing in {after} by itself._\n\n");
                let _ = t.tx.unbounded_send(Ok(AgentEvent::TextDelta { text: note }));
                let seq = t.seq;
                let this = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    let go = {
                        let mut turn = this.turn.lock().unwrap();
                        match turn.as_mut().filter(|t| t.seq == seq && t.rate_waiting && !t.interrupted) {
                            Some(t) => {
                                t.rate_waiting = false;
                                true
                            }
                            None => false,
                        }
                    };
                    if !go || this.shut_down.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Err(e) = this.write_line(&user_line(RATE_CONTINUE, &[])).await {
                        let mut turn = this.turn.lock().unwrap();
                        if let Some(t) = turn.take_if(|t| t.seq == seq) {
                            let _ = t.tx.unbounded_send(Ok(AgentEvent::TurnDone { error: Some(e.to_string()) }));
                        }
                        drop(turn);
                        this.turn_ended.notify_waiters();
                    }
                });
                return;
            }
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
        let Some(p) = p.as_mut() else { return Err(LlmError::Transport("the ADK runner is not running".into())) };
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        p.stdin.write_all(&buf).await.map_err(|e| LlmError::Transport(format!("write to the ADK runner: {e}")))?;
        p.stdin.flush().await.map_err(|e| LlmError::Transport(format!("write to the ADK runner: {e}")))
    }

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

    /// `sig` for the runner and what it started. In a sandbox the group is bubblewrap, which would end at a SIGINT and take
    /// everything with it.
    fn signal(&self, pid: u32, sig: i32) {
        #[cfg(target_os = "linux")]
        if self.jail.is_some() && sig != libc::SIGKILL {
            mlc_jail::signal_inside(pid, sig, true);
            return;
        }
        signal_group(pid, sig);
    }

    /// `interrupt` line; SIGINT to the group after `interrupt_grace`; SIGKILL after `kill_grace` more.
    async fn interrupt(self: &Arc<Self>) -> LlmResult<()> {
        let seq = {
            let mut t = self.turn.lock().unwrap();
            match t.as_mut() {
                // Waiting out a rate limit: the runner is idle, so the turn just ends here.
                Some(w) if w.rate_waiting => {
                    if let Some(w) = t.take() {
                        let _ = w.tx.unbounded_send(Ok(AgentEvent::TurnDone { error: Some("interrupted".into()) }));
                    }
                    drop(t);
                    self.turn_ended.notify_waiters();
                    return Ok(());
                }
                Some(t) => {
                    t.interrupted = true;
                    t.seq
                }
                None => return Ok(()),
            }
        };
        if let Err(e) = self.write_line(&interrupt_line()).await {
            tracing::warn!(target: "mlc_adk", "interrupt line failed: {e}; sending SIGINT");
            if let Some(pid) = self.current_pid().await {
                self.signal(pid, libc::SIGINT);
            }
        }
        let this = self.clone();
        tokio::spawn(async move {
            let still = |this: &Shared| this.turn.lock().unwrap().as_ref().is_some_and(|t| t.seq == seq);
            for (sig, wait) in [(libc::SIGINT, this.interrupt_grace), (libc::SIGKILL, this.kill_grace)] {
                this.wait_idle(wait).await;
                if !still(&this) {
                    return;
                }
                if let Some(pid) = this.current_pid().await {
                    tracing::warn!(target: "mlc_adk", "turn did not stop; sending signal {sig} to the ADK runner's group");
                    this.signal(pid, sig);
                }
            }
        });
        Ok(())
    }

    async fn send(self: &Arc<Self>, line: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(LlmError::Other("the ADK session was shut down".into()));
        }
        if let Some(msg) = self.broken.lock().unwrap().clone() {
            return Err(LlmError::Other(format!("{msg} (it stopped {CRASH_LIMIT} times in 10 minutes)")));
        }
        let abandoned = match self.turn.lock().unwrap().as_ref() {
            Some(t) if !t.tx.is_closed() => return Err(LlmError::Other("a turn is already running".into())),
            Some(_) => true,
            None => false,
        };
        if abandoned {
            self.interrupt().await?;
            if !self.wait_idle(self.interrupt_grace + self.kill_grace + Duration::from_secs(1)).await {
                *self.turn.lock().unwrap() = None;
            }
        }
        // (Re)start the process if it died; it resumes the known session.
        let generation = {
            let mut p = self.proc.lock().await;
            if p.as_ref().is_none_or(|p| !p.alive.load(Ordering::SeqCst)) {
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
            let sid = self.session_id.lock().unwrap().clone();
            if let Some(sid) = sid {
                let mut ann = self.announced.lock().unwrap();
                if ann.as_deref() != Some(sid.as_str()) {
                    *ann = Some(sid.clone());
                    let _ = tx.unbounded_send(Ok(AgentEvent::SessionStarted { session_id: sid }));
                }
            }
            *turn = Some(ActiveTurn { seq, generation, tx, interrupted: false, rate_waits: 0, rate_waiting: false });
        }
        if let Err(e) = self.write_line(&line).await {
            let mut turn = self.turn.lock().unwrap();
            if turn.as_ref().is_some_and(|t| t.seq == seq) {
                *turn = None;
            }
            return Err(e);
        }
        Ok(rx.boxed())
    }

    /// stdin EOF (the runner exits on its own), SIGTERM to the group after `stop_grace`, SIGKILL after
    /// `kill_grace`. The session id is kept.
    async fn shutdown(&self) -> LlmResult<()> {
        self.shut_down.store(true, Ordering::SeqCst);
        let proc = self.proc.lock().await.take();
        let Some(Proc { stdin, pid, alive, exited, .. }) = proc else { return Ok(()) };
        let notified = exited.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        drop(stdin);
        if alive.load(Ordering::SeqCst) {
            let _ = tokio::time::timeout(self.stop_grace, notified.as_mut()).await;
        }
        terminate_group(pid, self.kill_grace).await;
        Ok(())
    }
}

#[async_trait::async_trait]
impl AgentSession for AdkSession {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> { self.shared.send(user_line(&text, &[])).await }

    /// Images, PDFs and audio go inline as `inlineData`; other files are named in a note.
    async fn send_with_media(&self, text: String, media: Vec<MediaInput>) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        self.shared.send(user_line(&text, &media)).await
    }

    async fn interrupt(&self) -> LlmResult<()> { self.shared.interrupt().await }

    async fn shutdown(&self) -> LlmResult<()> { self.shared.shutdown().await }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(effort: Option<&str>) -> AgentSessionConfig {
        AgentSessionConfig {
            model: "gemini-3.5-flash".into(),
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
            project_dirs: vec![],
        }
    }

    #[test]
    fn efforts_map_to_gemini_levels() {
        assert_eq!(effort_for_adk(Some("XHigh")), Some("high"));
        assert_eq!(effort_for_adk(Some("max")), Some("high"));
        assert_eq!(effort_for_adk(Some("pragma")), Some("high"), "Pragma is the harness's level: the model gets its strongest");
        assert_eq!(effort_for_adk(Some("none")), Some("none"));
        assert_eq!(effort_for_adk(Some("minimal")), Some("minimal"));
        assert_eq!(effort_for_adk(Some("bogus")), None);
        assert_eq!(effort_for_adk(None), None);
    }

    #[test]
    fn the_env_has_the_google_variables_and_never_a_key() {
        let g = GoogleEnv { adc_path: Some("/h/adc.json".into()), project: "p1".into(), location: "global".into() };
        let env = adk_env(&cfg(Some("high")), &g, Path::new("/s"), Path::new("/s/instruction.md"));
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("GOOGLE_APPLICATION_CREDENTIALS"), Some("/h/adc.json"));
        assert_eq!(get("GOOGLE_CLOUD_PROJECT"), Some("p1"));
        assert_eq!(get("GOOGLE_CLOUD_LOCATION"), Some("global"));
        assert_eq!(get("GOOGLE_GENAI_USE_ENTERPRISE"), Some("True"));
        assert_eq!(get("GOOGLE_GENAI_USE_VERTEXAI"), Some("True"));
        assert_eq!(get("MLC_ADK_DB"), Some("/s/sessions.db"));
        assert_eq!(get("MLC_ADK_THINKING"), Some("high"));
        assert_eq!(get("MLC_BIN"), Some("/usr/local/bin/mlc"));
        assert!(env.iter().all(|(k, _)| !k.contains("API_KEY")));
        for k in ["GEMINI_API_KEY", "GOOGLE_API_KEY", "OPENAI_API_KEY", "GITHUB_TOKEN", "MLC_SZ", "GOOGLE_APPLICATION_CREDENTIALS", "PYTHONPATH"] {
            assert!(withheld(k), "{k}");
        }
        assert!(!withheld("CARGO_TARGET_DIR"));
    }

    #[tokio::test]
    async fn line_reading_is_bounded() {
        let data = b"short\nthis one is far too long\nlast".to_vec();
        let mut r = BufReader::with_capacity(4, &data[..]);
        let mut buf = Vec::new();
        assert!(matches!(read_line_limited(&mut r, &mut buf, 10).await.unwrap(), LineRead::Line));
        assert_eq!(buf, b"short");
        assert!(matches!(read_line_limited(&mut r, &mut buf, 10).await.unwrap(), LineRead::TooLong));
        let mut r = BufReader::new(&b"a\nlast"[..]);
        read_line_limited(&mut r, &mut buf, 10).await.unwrap();
        assert!(matches!(read_line_limited(&mut r, &mut buf, 10).await.unwrap(), LineRead::Line));
        assert_eq!(buf, b"last");
        assert!(matches!(read_line_limited(&mut r, &mut buf, 10).await.unwrap(), LineRead::Eof));
    }

    #[test]
    fn image_and_tool_less_models_are_not_offered() {
        let b = AdkBackend::with_google_env(AdkPaths::from_data_dir(Path::new("/d")), GoogleEnv {
            adc_path: None,
            project: "p".into(),
            location: "global".into(),
        });
        let m = |id: &str, out: &[&str], tools: Option<bool>| ModelInfo {
            provider: ProviderId::Hosted("google-cloud".into()),
            id: id.into(),
            display_name: id.into(),
            context_window: 1_000_000,
            supports_reasoning: true,
            caps: mlc_protocol::ModelCaps { tools, output_modalities: out.iter().map(|s| s.to_string()).collect(), ..Default::default() },
        };
        b.set_models(vec![
            m("gemini-3.5-flash", &["text"], Some(true)),
            m("gemini-3.1-flash-image", &["text", "image"], Some(false)),
            m("gemini-next-image-preview", &["text"], None),
            m("gemini-x", &["text"], Some(false)),
        ]);
        let ids: Vec<_> = b.model_list().into_iter().map(|m| (m.id, m.provider)).collect();
        assert_eq!(ids, vec![("gemini-3.5-flash".to_string(), ProviderId::Hosted("google-adk".into()))]);
    }
}
