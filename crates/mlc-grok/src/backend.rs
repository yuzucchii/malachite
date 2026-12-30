//! [`GrokBackend`]: one long-lived `grok agent stdio` per agent (docs/specs/grok.md).
//!
//! The process leads its own process group, is tagged for sub-zero (owner = the agent, lifetime `lease`, signature `grok`)
//! and reported. Its environment is emptied to [`ENV_ALLOW`], the variables of the task and [`own_env`]: no key ever reaches
//! it. Its settings, sessions and logs are in the folder of the agent (`GROK_HOME`), not in the owner's `~/.grok`, of which it
//! only uses the sign-in (`GROK_AUTH_PATH`).
//!
//! Stopping: stdin is closed, SIGTERM goes to the group after a while, then SIGKILL. Interrupt: `session/cancel`, then SIGKILL
//! when the turn goes on. A crash ends the turn with the last line of stderr; three within 10 minutes refuse further turns.
//! The next message after a stop starts the process again and loads the session.

use crate::acp::{self, About, Failure, Incoming, Turn, MAX_LINE_BYTES};
use crate::{agent_state, Login, INSTALL_HINT, SIGN_IN_HINT};
use futures::channel::mpsc::{self, UnboundedSender};
use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, LlmError, LlmResult, MediaInput};
use mlc_protocol::process::group_alive;
use mlc_protocol::subzero::{report_spawn, tag_env_here, LifetimeKind, ProcOwner, Spawned};
use mlc_protocol::usage::UsageMeter;
use mlc_protocol::{AgentId, ModelInfo, ProviderId};
use serde_json::{json, Value};
use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{oneshot, watch, Notify};

/// The daemon's environment variables the program keeps; everything else is cleared.
pub const ENV_ALLOW: [&str; 4] = ["PATH", "HOME", "LANG", "TMPDIR"];

const STDERR_TAIL_BYTES: usize = 16 * 1024;
/// Crashes within [`CRASH_WINDOW`] that stop the session.
const CRASH_LIMIT: usize = 3;
const CRASH_WINDOW: Duration = Duration::from_secs(600);
/// The program is there and the session is open.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// The bridge usually answers in well under a second. A turn that starts before has no tools.
const BRIDGE_TIMEOUT: Duration = Duration::from_secs(20);
const BILLING_TIMEOUT: Duration = Duration::from_secs(15);
/// A working agent asks what its account used this often, at the start of a turn.
const BILLING_EVERY: Duration = Duration::from_secs(60);

/// How the daemon confines a session: what is put before the program (`sandbox-exec -p <profile>`), a replacement for the
/// daemon's socket (a filtering proxy), where the sign-in is found inside, and what must live as long as the session. On Linux
/// the sandbox is `jail` instead of a prefix.
#[derive(Default)]
pub struct SandboxPlan {
    pub prefix: Vec<String>,
    #[cfg(target_os = "linux")]
    pub jail: Option<mlc_jail::Jail>,
    pub daemon_socket: Option<PathBuf>,
    pub auth_path: Option<PathBuf>,
    pub guard: Option<Box<dyn Any + Send + Sync>>,
}

/// Builds the [`SandboxPlan`] of a session from its config, the program and its state folder (which must stay writable).
pub type SandboxWrapper = Arc<dyn Fn(&AgentSessionConfig, &Path, &Path) -> LlmResult<SandboxPlan> + Send + Sync>;

/// [`AgentBackend`] for `hosted:grok-cli`.
#[derive(Clone)]
pub struct GrokBackend {
    data_dir: PathBuf,
    binary: Option<PathBuf>,
    login: Option<Login>,
    models: Arc<Mutex<Vec<ModelInfo>>>,
    wrapper: Option<SandboxWrapper>,
    interrupt_grace: Duration,
    stop_grace: Duration,
    kill_grace: Duration,
}

impl GrokBackend {
    /// The state of the agents goes to `<data_dir>/grok`.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            binary: None,
            login: None,
            models: Arc::new(Mutex::new(crate::known_models())),
            wrapper: None,
            interrupt_grace: Duration::from_secs(5),
            stop_grace: Duration::from_secs(5),
            kill_grace: Duration::from_secs(5),
        }
    }

    /// This program instead of the installed one.
    pub fn binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.binary = Some(path.into());
        self
    }

    /// This sign-in instead of the owner's.
    pub fn login(mut self, login: Login) -> Self {
        self.login = Some(login);
        self
    }

    pub fn sandbox(mut self, wrapper: SandboxWrapper) -> Self {
        self.wrapper = Some(wrapper);
        self
    }

    /// How long an interrupted turn, a closed stdin and a SIGTERM get before the next step.
    pub fn graces(mut self, interrupt: Duration, stop: Duration, kill: Duration) -> Self {
        (self.interrupt_grace, self.stop_grace, self.kill_grace) = (interrupt, stop, kill);
        self
    }

    fn ready(&self) -> LlmResult<(PathBuf, Login)> {
        let binary = self.binary.clone().or_else(crate::locate).filter(|b| b.is_file()).ok_or_else(|| LlmError::Other(INSTALL_HINT.into()))?;
        let login = self.login.clone().or_else(Login::find).filter(Login::is_there).ok_or_else(|| LlmError::Unauthorized(SIGN_IN_HINT.into()))?;
        Ok((binary, login))
    }

    fn shared(&self, mut cfg: AgentSessionConfig) -> LlmResult<Arc<Shared>> {
        let (binary, login) = self.ready()?;
        if !cfg.cwd.is_dir() {
            return Err(LlmError::Other(format!("agent workdir {} does not exist", cfg.cwd.display())));
        }
        let state_dir = agent_state(&self.data_dir, &cfg.agent_id);
        make_private(&state_dir.join("home"))
            .and_then(|()| std::fs::write(state_dir.join("home/config.toml"), CONFIG))
            .map_err(|e| LlmError::Other(format!("creating {}: {e}", state_dir.display())))?;
        let plan = match &self.wrapper {
            Some(w) => w(&cfg, &binary, &state_dir)?,
            None => SandboxPlan::default(),
        };
        if let Some(sock) = &plan.daemon_socket {
            cfg.daemon_socket = sock.clone();
        }
        Ok(Arc::new(Shared {
            session_id: Mutex::new(cfg.resume_session.clone().filter(|s| !s.is_empty())),
            auth_path: plan.auth_path.unwrap_or_else(|| login.file()),
            cfg,
            state_dir,
            prefix: plan.prefix,
            #[cfg(target_os = "linux")]
            jail: plan.jail,
            _guard: plan.guard,
            binary,
            models: self.models.clone(),
            interrupt_grace: self.interrupt_grace,
            stop_grace: self.stop_grace,
            kill_grace: self.kill_grace,
            proc: tokio::sync::Mutex::new(None),
            turn: Mutex::new(None),
            turn_ended: Notify::new(),
            announced: Mutex::new(None),
            crashes: Mutex::new(VecDeque::new()),
            broken: Mutex::new(None),
            billed: Mutex::new(None),
            shut_down: AtomicBool::new(false),
            turn_seq: AtomicU64::new(0),
        }))
    }

    /// As the trait's `start`, with the concrete type. Starts the program and opens the session.
    pub async fn start_session(&self, mut cfg: AgentSessionConfig) -> LlmResult<GrokSession> {
        if cfg.model.trim().is_empty() {
            cfg.model = self.models.lock().unwrap().first().map(|m| m.id.clone()).unwrap_or_default();
        }
        let shared = self.shared(cfg)?;
        {
            let mut p = shared.proc.lock().await;
            *p = Some(Shared::open(&shared).await?);
        }
        Ok(GrokSession { shared })
    }

    /// The account's windows, asked by a program that gets no session and no tools.
    async fn ask_usage(&self) -> LlmResult<Option<UsageMeter>> {
        if self.ready().is_err() {
            return Ok(None);
        }
        let cwd = agent_state(&self.data_dir, "usage").join("work");
        make_private(&cwd).map_err(|e| LlmError::Other(format!("creating {}: {e}", cwd.display())))?;
        let shared = self.shared(AgentSessionConfig {
            model: String::new(),
            cwd,
            system_prompt_append: String::new(),
            resume_session: None,
            agent_id: "usage".into(),
            daemon_socket: PathBuf::from("/nonexistent"),
            mlc_binary: PathBuf::from("/nonexistent"),
            reasoning_effort: None,
            env: vec![],
            extra_write_paths: vec![],
            disallowed_tools: vec![],
            tuning: Default::default(),
            extra_read_dirs: vec![],
            project_dirs: vec![],
        })?;
        let link = {
            let mut p = shared.proc.lock().await;
            let proc = Shared::connect(&shared).await?;
            let link = proc.link.clone();
            *p = Some(proc);
            link
        };
        let answer = match tokio::time::timeout(START_TIMEOUT, link.call("initialize", acp::initialize())).await {
            Ok(Ok(about)) => {
                shared.learn(&About::read(&about));
                link.billing(false).await
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(CallError::Slow),
        };
        shared.shutdown().await?;
        Ok(Some(answer.map_err(CallError::into_llm)?).filter(|w| !w.is_empty()).map(|windows| UsageMeter::Windows { windows }))
    }
}

#[async_trait::async_trait]
impl AgentBackend for GrokBackend {
    fn provider(&self) -> ProviderId { crate::provider() }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(self.models.lock().unwrap().clone()) }

    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> { Ok(Box::new(self.start_session(cfg).await?)) }

    async fn usage(&self) -> LlmResult<Option<UsageMeter>> { self.ask_usage().await }
}

/// What has no variable: the hooks and skills of Codex stay out as well.
const CONFIG: &str = "[compat.codex]\nhooks = false\nskills = false\n";

/// The program's own settings. It brings no other servers, hooks, skills or helpers along, does not update itself and sends no
/// statistics.
fn own_env(home: &Path, auth: &Path) -> Vec<(&'static str, String)> {
    let mut v = vec![("GROK_HOME", home.to_string_lossy().into_owned()), ("GROK_AUTH_PATH", auth.to_string_lossy().into_owned())];
    v.extend(["GROK_DISABLE_AUTOUPDATER", "DISABLE_TELEMETRY", "GROK_DISABLE_API_KEY_AUTH"].map(|k| (k, "1".to_string())));
    let off = [
        "GROK_TELEMETRY_ENABLED",
        "GROK_MEMORY",
        "GROK_SUBAGENTS",
        "GROK_WORKFLOWS",
        "GROK_MANAGED_MCPS_ENABLED",
        "GROK_CLAUDE_MCPS_ENABLED",
        "GROK_CLAUDE_HOOKS_ENABLED",
        "GROK_CLAUDE_SKILLS_ENABLED",
        "GROK_CLAUDE_RULES_ENABLED",
        "GROK_CLAUDE_AGENTS_ENABLED",
        "GROK_CURSOR_MCPS_ENABLED",
        "GROK_CURSOR_HOOKS_ENABLED",
        "GROK_CURSOR_SKILLS_ENABLED",
        "GROK_CURSOR_RULES_ENABLED",
        "GROK_CURSOR_AGENTS_ENABLED",
    ];
    v.extend(off.map(|k| (k, "0".to_string())));
    v
}

/// A variable of the task that never reaches the program: a key, or one that changes what the program is.
pub fn withheld(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    n.contains("API_KEY") || mlc_protocol::keys::is_credential_env(&n) || ["GROK_", "XAI_", "MLC_"].iter().any(|p| n.starts_with(p))
}

/// A running Grok CLI bound to one agent.
pub struct GrokSession {
    shared: Arc<Shared>,
}

impl GrokSession {
    /// The session to resume later.
    pub fn session_id(&self) -> Option<String> { self.shared.session_id.lock().unwrap().clone() }

    /// The program's pid (its process group), if it is running.
    pub async fn pid(&self) -> Option<u32> { self.shared.current_pid().await }
}

impl Drop for GrokSession {
    fn drop(&mut self) {
        self.shared.shut_down.store(true, Ordering::SeqCst);
        if let Ok(mut p) = self.shared.proc.try_lock() {
            p.take();
        }
    }
}

/// Why a request got no result.
#[derive(Clone, Debug)]
enum CallError {
    Failed(Failure),
    /// The program ended: why.
    Gone(String),
    Slow,
}

impl CallError {
    fn plain(&self) -> String {
        match self {
            CallError::Failed(f) => f.plain(),
            CallError::Gone(why) => format!("Grok stopped: {why}"),
            CallError::Slow => "Grok did not answer in time.".into(),
        }
    }

    fn into_llm(self) -> LlmError {
        match &self {
            CallError::Failed(f) if f.is_signed_out() => LlmError::Unauthorized(self.plain()),
            CallError::Failed(f) if f.is_rate_limited() => LlmError::RateLimited { message: self.plain(), retry_after_ms: None },
            CallError::Failed(_) => LlmError::Other(self.plain()),
            _ => LlmError::Transport(self.plain()),
        }
    }
}

/// The conversation with one process.
struct Link {
    /// Lines for its stdin; `None` closes it.
    lines: UnboundedSender<Option<String>>,
    pending: Mutex<Pending>,
    next: AtomicU64,
    bridge: watch::Sender<bool>,
}

#[derive(Default)]
struct Pending {
    calls: HashMap<u64, oneshot::Sender<Result<Value, Failure>>>,
    /// Set once the process ended.
    ended: Option<String>,
}

impl Link {
    fn say(&self, line: String) -> bool { self.lines.unbounded_send(Some(line)).is_ok() }

    async fn call(&self, method: &str, params: Value) -> Result<Value, CallError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut p = self.pending.lock().unwrap();
            if let Some(why) = &p.ended {
                return Err(CallError::Gone(why.clone()));
            }
            p.calls.insert(id, tx);
        }
        self.say(acp::request(id, method, params));
        match rx.await {
            Ok(r) => r.map_err(CallError::Failed),
            Err(_) => Err(CallError::Gone(self.pending.lock().unwrap().ended.clone().unwrap_or_else(|| "it ended".into()))),
        }
    }

    async fn billing(&self, refused: bool) -> Result<Vec<mlc_protocol::usage::UsageWindow>, CallError> {
        let answer = tokio::time::timeout(BILLING_TIMEOUT, self.call("_x.ai/billing", json!({}))).await.map_err(|_| CallError::Slow)??;
        Ok(acp::billing(&answer, refused))
    }

    /// The process ended: nothing that was asked gets an answer any more.
    fn end(&self, why: String) {
        let mut p = self.pending.lock().unwrap();
        p.ended = Some(why);
        p.calls.clear();
    }

    fn is_alive(&self) -> bool { self.pending.lock().unwrap().ended.is_none() }
}

struct Proc {
    link: Arc<Link>,
    pid: u32,
    exited: Arc<Notify>,
    kill_grace: Duration,
}

/// Nobody has it any more, also when a start was given up halfway: it ends.
impl Drop for Proc {
    fn drop(&mut self) {
        if !self.link.is_alive() || !group_alive(self.pid) {
            return;
        }
        signal_group(self.pid, libc::SIGTERM);
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(terminate_group(self.pid, self.kill_grace));
        }
    }
}

struct ActiveTurn {
    seq: u64,
    link: Arc<Link>,
    tx: UnboundedSender<LlmResult<AgentEvent>>,
    map: Turn,
    interrupted: bool,
}

struct Shared {
    cfg: AgentSessionConfig,
    state_dir: PathBuf,
    prefix: Vec<String>,
    #[cfg(target_os = "linux")]
    jail: Option<mlc_jail::Jail>,
    _guard: Option<Box<dyn Any + Send + Sync>>,
    binary: PathBuf,
    /// The sign-in as the program finds it.
    auth_path: PathBuf,
    models: Arc<Mutex<Vec<ModelInfo>>>,
    interrupt_grace: Duration,
    stop_grace: Duration,
    kill_grace: Duration,
    proc: tokio::sync::Mutex<Option<Proc>>,
    turn: Mutex<Option<ActiveTurn>>,
    turn_ended: Notify,
    session_id: Mutex<Option<String>>,
    announced: Mutex<Option<String>>,
    crashes: Mutex<VecDeque<Instant>>,
    /// Set after [`CRASH_LIMIT`] crashes: every new turn is refused with it.
    broken: Mutex<Option<String>>,
    billed: Mutex<Option<Instant>>,
    shut_down: AtomicBool,
    turn_seq: AtomicU64,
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
            tracing::warn!(target: "mlc_grok", "process group {pgid} survived SIGTERM; sending SIGKILL");
            signal_group(pgid, libc::SIGKILL);
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn agent_owner(agent_id: &str) -> ProcOwner {
    match agent_id.parse::<AgentId>() {
        Ok(id) => ProcOwner::Agent(id),
        Err(_) => ProcOwner::Other(format!("grok-{agent_id}")),
    }
}

/// Conversations are in there.
fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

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
        let end = chunk.iter().position(|&c| c == b'\n');
        let take = end.unwrap_or(chunk.len());
        if buf.len() + take > max {
            return Ok(LineRead::TooLong);
        }
        buf.extend_from_slice(&chunk[..take]);
        r.consume(if end.is_some() { take + 1 } else { take });
        if end.is_some() {
            return Ok(LineRead::Line);
        }
    }
}

impl Shared {
    fn learn(&self, about: &About) {
        if !about.models.is_empty() {
            *self.models.lock().unwrap() = about.models.clone();
        }
    }

    /// A process with the agent's session open and the bridge connected.
    async fn open(this: &Arc<Shared>) -> LlmResult<Proc> {
        let proc = Shared::connect(this).await?;
        let opened = match tokio::time::timeout(START_TIMEOUT, this.greet(&proc.link)).await {
            Ok(r) => r,
            Err(_) => Err(CallError::Slow.into_llm()),
        };
        opened?;
        let mut bridge = proc.link.bridge.subscribe();
        if !matches!(tokio::time::timeout(BRIDGE_TIMEOUT, bridge.wait_for(|ready| *ready)).await, Ok(Ok(_))) {
            tracing::warn!(target: "mlc_grok", agent = %this.cfg.agent_id, "the MCP bridge is not connected yet; the turn starts without it");
        }
        Ok(proc)
    }

    async fn greet(&self, link: &Link) -> LlmResult<()> {
        let about = About::read(&link.call("initialize", acp::initialize()).await.map_err(CallError::into_llm)?);
        tracing::debug!(target: "mlc_grok", version = about.version.as_deref(), signed_in = about.signed_in, "the Grok CLI answered");
        if !about.signed_in {
            return Err(LlmError::Unauthorized(SIGN_IN_HINT.into()));
        }
        self.learn(&about);
        let params = |resume: Option<&str>| acp::session(&self.cfg.cwd, &self.cfg.mlc_binary, &self.cfg.agent_id, &self.cfg.daemon_socket, &self.cfg.system_prompt_append, resume);
        let resume = self.session_id.lock().unwrap().clone();
        let mut loaded = None;
        if let Some(id) = &resume {
            match link.call("session/load", params(Some(id))).await {
                Ok(v) => loaded = Some((id.clone(), v)),
                Err(CallError::Failed(f)) if !f.is_signed_out() => {
                    tracing::warn!(target: "mlc_grok", agent = %self.cfg.agent_id, "the session could not be loaded ({}); a new one starts", f.message);
                }
                Err(e) => return Err(e.into_llm()),
            }
        }
        let (id, opened) = match loaded {
            Some(l) => l,
            None => {
                let v = link.call("session/new", params(None)).await.map_err(CallError::into_llm)?;
                let id = v["sessionId"].as_str().ok_or_else(|| LlmError::Protocol("Grok opened no session".into()))?.to_string();
                (id, v)
            }
        };
        *self.session_id.lock().unwrap() = Some(id.clone());
        if !self.cfg.model.is_empty() && opened.pointer("/models/currentModelId").and_then(Value::as_str) != Some(&self.cfg.model) {
            link.call("session/set_model", json!({"sessionId": id, "modelId": self.cfg.model})).await.map_err(CallError::into_llm)?;
        }
        if let Some(effort) = self.effort() {
            let params = json!({"sessionId": id, "configId": "reasoning_effort", "value": effort});
            if let Err(e) = link.call("session/set_config_option", params).await {
                tracing::warn!(target: "mlc_grok", agent = %self.cfg.agent_id, "effort {effort}: {}", e.plain());
            }
        }
        Ok(())
    }

    /// The effort of the agent as the nearest level its model has.
    fn effort(&self) -> Option<String> {
        let models = self.models.lock().unwrap();
        models.iter().find(|m| m.id == self.cfg.model)?.caps.reasoning.resolve(self.cfg.reasoning_effort.as_deref()).effort
    }

    async fn connect(this: &Arc<Shared>) -> LlmResult<Proc> {
        tracing::info!(target: "mlc_grok", agent = %this.cfg.agent_id, model = %this.cfg.model, "starting the Grok CLI");
        // sub-zero attribution; inherited by the `mlc mcp` bridge the program starts.
        let owner = agent_owner(&this.cfg.agent_id);
        let dress = |cmd: &mut Command| {
            cmd.args(["agent", "--no-leader"]);
            if !this.cfg.model.is_empty() {
                cmd.args(["--model", &this.cfg.model]);
            }
            cmd.arg("stdio").env_clear();
            for k in ENV_ALLOW {
                if let Some(v) = std::env::var_os(k) {
                    cmd.env(k, v);
                }
            }
            cmd.envs(this.cfg.env.iter().filter(|(k, _)| !withheld(k)).map(|(k, v)| (k, v)));
            cmd.envs(own_env(&this.state_dir.join("home"), &this.auth_path));
            cmd.envs(tag_env_here(&owner, LifetimeKind::Lease, None, Some("grok")));
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        };
        #[cfg(target_os = "linux")]
        let jailed = match &this.jail {
            Some(jail) => {
                let make = || {
                    let mut cmd = Command::from(jail.command(&this.binary)?);
                    dress(&mut cmd);
                    // The shared folder for temporary files is not there; its own one is found under this name.
                    cmd.env("TMPDIR", "/tmp");
                    std::io::Result::Ok(cmd)
                };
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
                        c.args(rest).arg(&this.binary);
                        c
                    }
                    None => Command::new(&this.binary),
                };
                dress(&mut cmd);
                cmd.current_dir(&this.cfg.cwd).process_group(0);
                let failed = |e: std::io::Error| LlmError::Transport(format!("failed to start the Grok CLI {}: {e}", this.binary.display()));
                (cmd.spawn().map_err(failed)?, Vec::new())
            }
        };
        let pid = child.id().unwrap_or(0);
        if pid > 0 {
            report_spawn(Spawned { pid, owner, lifetime: LifetimeKind::Lease, deadline_ms: None, signature: Some("grok".into()) });
        }
        let mut stdin = child.stdin.take().ok_or_else(|| LlmError::Transport("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| LlmError::Transport("no stdout".into()))?;
        let stderr = child.stderr.take().map(|rest| tokio::io::AsyncReadExt::chain(std::io::Cursor::new(said), rest));
        let (lines, mut to_write) = mpsc::unbounded::<Option<String>>();
        let link = Arc::new(Link { lines, pending: Mutex::default(), next: AtomicU64::new(1), bridge: watch::Sender::new(false) });
        let exited = Arc::new(Notify::new());
        tokio::spawn(async move {
            while let Some(Some(mut line)) = to_write.next().await {
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
        let stderr_task = stderr.map(|stderr| {
            let (tail, agent) = (tail.clone(), this.cfg.agent_id.clone());
            tokio::spawn(async move {
                let mut stderr = BufReader::new(stderr);
                let mut buf = Vec::new();
                // A line longer than the tail comes in pieces (the limit is above the reader's buffer).
                while let Ok(LineRead::Line | LineRead::TooLong) = read_line_limited(&mut stderr, &mut buf, STDERR_TAIL_BYTES).await {
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    tracing::debug!(target: "mlc_grok", %agent, "grok stderr: {line}");
                    let mut t = tail.lock().unwrap();
                    t.push_back(line);
                    while t.iter().map(|l| l.len() + 1).sum::<usize>() > STDERR_TAIL_BYTES && t.len() > 1 {
                        t.pop_front();
                    }
                }
            })
        });

        let (sh, reader_link, reader_exited, kill_grace) = (Arc::downgrade(this), link.clone(), exited.clone(), this.kill_grace);
        tokio::spawn(async move {
            let link = reader_link;
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            let mut broke = None;
            loop {
                let read = read_line_limited(&mut reader, &mut buf, MAX_LINE_BYTES).await;
                let Some(sh) = sh.upgrade() else { break };
                match read {
                    Ok(LineRead::Line) => match acp::read(&buf) {
                        Some(m) => sh.hear(&link, m),
                        None => tracing::debug!(target: "mlc_grok", "a line that is no message was left out"),
                    },
                    Ok(LineRead::TooLong) => {
                        broke = Some(format!("it sent a line over {} MiB", MAX_LINE_BYTES >> 20));
                        break;
                    }
                    Ok(LineRead::Eof) | Err(_) => break,
                }
            }
            drop(reader);
            if broke.is_some() || sh.upgrade().is_none() {
                signal_group(pid, libc::SIGKILL);
            }
            let status = child.wait().await;
            if let Some(t) = stderr_task {
                // The bridge may keep stderr open: do not wait forever.
                let _ = tokio::time::timeout(Duration::from_millis(300), t).await;
            }
            let last = tail.lock().unwrap().iter().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string());
            let why = broke.or(last).unwrap_or_else(|| match &status {
                Ok(s) => format!("it exited ({s})"),
                Err(e) => e.to_string(),
            });
            if let Some(sh) = sh.upgrade() {
                sh.count_crash(&link, &why);
            }
            link.end(why);
            reader_exited.notify_waiters();
            terminate_group(pid, kill_grace).await;
        });
        Ok(Proc { link, pid, exited, kill_grace: this.kill_grace })
    }

    /// One message of the program.
    fn hear(&self, link: &Arc<Link>, m: Incoming) {
        match m {
            Incoming::Answer { id, result } => {
                if let Some(tx) = link.pending.lock().unwrap().calls.remove(&id) {
                    let _ = tx.send(result);
                }
            }
            Incoming::Request { id, method, params } => {
                link.say(acp::answer(&id, &method, &params));
            }
            Incoming::Notice { method, params } if method == "session/update" => {
                let mut turn = self.turn.lock().unwrap();
                // Without a turn: the history of a session that is being loaded.
                if let Some(t) = turn.as_mut().filter(|t| Arc::ptr_eq(&t.link, link)) {
                    for ev in t.map.update(&params) {
                        let _ = t.tx.unbounded_send(Ok(ev));
                    }
                }
            }
            Incoming::Notice { method, params } => {
                if acp::bridge_ready(&method, &params) {
                    link.bridge.send_replace(true);
                }
            }
        }
    }

    fn count_crash(&self, link: &Arc<Link>, why: &str) {
        let interrupted = self.turn.lock().unwrap().as_ref().is_some_and(|t| t.interrupted && Arc::ptr_eq(&t.link, link));
        if interrupted || self.shut_down.load(Ordering::SeqCst) {
            return;
        }
        tracing::warn!(target: "mlc_grok", agent = %self.cfg.agent_id, "the Grok CLI stopped: {why}");
        let mut crashes = self.crashes.lock().unwrap();
        let now = Instant::now();
        crashes.push_back(now);
        while crashes.front().is_some_and(|t| now.duration_since(*t) > CRASH_WINDOW) {
            crashes.pop_front();
        }
        if crashes.len() >= CRASH_LIMIT {
            *self.broken.lock().unwrap() = Some(format!("Grok stopped {CRASH_LIMIT} times in 10 minutes: {why}"));
        }
    }

    /// Send `ev` to the turn `seq` if it still runs.
    fn tell(&self, seq: u64, ev: AgentEvent) {
        if let Some(t) = self.turn.lock().unwrap().as_ref().filter(|t| t.seq == seq) {
            let _ = t.tx.unbounded_send(Ok(ev));
        }
    }

    /// Wait for the end of the turn `seq` and close it. Every turn ends here.
    async fn run(&self, seq: u64, link: Arc<Link>, params: Value) {
        let answer = link.call("session/prompt", params).await;
        if let Err(CallError::Failed(f)) = &answer
            && f.is_rate_limited()
            && let Ok(windows) = link.billing(true).await
            && !windows.is_empty()
        {
            self.tell(seq, AgentEvent::Meter(UsageMeter::Windows { windows }));
        }
        let Some(t) = self.turn.lock().unwrap().take_if(|t| t.seq == seq) else { return };
        let error = match &answer {
            Ok(v) => {
                if let Some(u) = acp::turn_usage(v) {
                    let _ = t.tx.unbounded_send(Ok(AgentEvent::Usage(u)));
                }
                acp::turn_error(v, t.interrupted)
            }
            Err(_) if t.interrupted => Some("interrupted".into()),
            Err(e) => Some(e.plain()),
        };
        let _ = t.tx.unbounded_send(Ok(AgentEvent::TurnDone { error }));
        self.turn_ended.notify_waiters();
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

    async fn current_pid(&self) -> Option<u32> { self.proc.lock().await.as_ref().filter(|p| p.link.is_alive()).map(|p| p.pid) }

    async fn interrupt(self: &Arc<Self>) -> LlmResult<()> {
        let (seq, link) = {
            let mut t = self.turn.lock().unwrap();
            let Some(t) = t.as_mut() else { return Ok(()) };
            t.interrupted = true;
            (t.seq, t.link.clone())
        };
        let session = self.session_id.lock().unwrap().clone();
        link.say(acp::notice("session/cancel", json!({"sessionId": session})));
        let this = self.clone();
        tokio::spawn(async move {
            this.wait_idle(this.interrupt_grace).await;
            if this.turn.lock().unwrap().as_ref().is_some_and(|t| t.seq == seq)
                && let Some(pid) = this.current_pid().await
            {
                tracing::warn!(target: "mlc_grok", "the turn did not stop; the Grok CLI is ended");
                signal_group(pid, libc::SIGKILL);
            }
        });
        Ok(())
    }

    async fn send(self: &Arc<Self>, text: &str, media: &[MediaInput]) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(LlmError::Other("the Grok session was shut down".into()));
        }
        if let Some(msg) = self.broken.lock().unwrap().clone() {
            return Err(LlmError::Other(msg));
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
        let link = {
            let mut p = self.proc.lock().await;
            match p.as_ref().filter(|p| p.link.is_alive()) {
                Some(p) => p.link.clone(),
                None => {
                    let opened = Shared::open(self).await?;
                    let link = opened.link.clone();
                    *p = Some(opened);
                    link
                }
            }
        };
        let session = self.session_id.lock().unwrap().clone().unwrap_or_default();
        let (tx, rx) = mpsc::unbounded();
        let seq = self.turn_seq.fetch_add(1, Ordering::Relaxed);
        {
            let mut turn = self.turn.lock().unwrap();
            if turn.is_some() {
                return Err(LlmError::Other("a turn is already running".into()));
            }
            let mut announced = self.announced.lock().unwrap();
            if announced.as_deref() != Some(session.as_str()) {
                *announced = Some(session.clone());
                let _ = tx.unbounded_send(Ok(AgentEvent::SessionStarted { session_id: session.clone() }));
            }
            *turn = Some(ActiveTurn { seq, link: link.clone(), tx, map: Turn::default(), interrupted: false });
        }
        let params = acp::prompt(&session, text, media);
        let due = {
            let mut billed = self.billed.lock().unwrap();
            let due = billed.is_none_or(|t| t.elapsed() >= BILLING_EVERY);
            if due {
                *billed = Some(Instant::now());
            }
            due
        };
        let (this, asked) = (self.clone(), link.clone());
        tokio::spawn(async move { this.run(seq, asked, params).await });
        if due {
            let this = self.clone();
            tokio::spawn(async move {
                match link.billing(false).await {
                    Ok(windows) if !windows.is_empty() => this.tell(seq, AgentEvent::Meter(UsageMeter::Windows { windows })),
                    Ok(_) => {}
                    Err(e) => tracing::debug!(target: "mlc_grok", "usage: {}", e.plain()),
                }
            });
        }
        Ok(rx.boxed())
    }

    /// stdin is closed (the program exits by itself), then SIGTERM and SIGKILL. The session can be resumed.
    async fn shutdown(&self) -> LlmResult<()> {
        self.shut_down.store(true, Ordering::SeqCst);
        let Some(proc) = self.proc.lock().await.take() else { return Ok(()) };
        let notified = proc.exited.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let _ = proc.link.lines.unbounded_send(None);
        if proc.link.is_alive() {
            let _ = tokio::time::timeout(self.stop_grace, notified.as_mut()).await;
        }
        terminate_group(proc.pid, self.kill_grace).await;
        Ok(())
    }
}

#[async_trait::async_trait]
impl AgentSession for GrokSession {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> { self.shared.send(&text, &[]).await }

    async fn send_with_media(&self, text: String, media: Vec<MediaInput>) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        self.shared.send(&text, &media).await
    }

    async fn interrupt(&self) -> LlmResult<()> { self.shared.interrupt().await }

    async fn shutdown(&self) -> LlmResult<()> { self.shared.shutdown().await }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_key_and_no_setting_of_the_task_reaches_the_program() {
        for k in ["XAI_API_KEY", "OPENAI_API_KEY", "GITHUB_TOKEN", "GROK_CONFIG", "GROK_AUTH", "MLC_SOCKET", "grok_home"] {
            assert!(withheld(k), "{k}");
        }
        assert!(!withheld("CARGO_TARGET_DIR"));
        let env = own_env(Path::new("/s/home"), Path::new("/l/auth.json"));
        assert!(env.contains(&("GROK_AUTH_PATH", "/l/auth.json".into())) && env.contains(&("GROK_SUBAGENTS", "0".into())));
    }
}
