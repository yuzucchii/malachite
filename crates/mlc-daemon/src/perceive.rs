//! Perception primitives (docs/specs/capabilities.md §5): the macOS tools that turn a file a model cannot take as it is
//! into something it can. Pure async functions; nothing here knows about agents, settings or the cache.
//!
//! * [`image::prepare_image`]: PNG and JPEG inside the input limits go as they are; anything else is resized and
//!   converted by `sips` (PNG for screenshots and transparency, JPEG quality 85 for photos).
//! * [`audio::prepare_audio`]: WAV and MP3 up to 20 MB and 420 s go as they are; anything else becomes 16 kHz mono
//!   WAV (`afconvert`; `ffmpeg` only when it is installed and afconvert cannot read the format).
//! * [`pdf`]: page count, text per page and page images through PDFKit (`osascript -l JavaScript` with one fixed
//!   script; the file path is an argument, never part of the script).
//! * [`office::office_text`]: doc, docx, odt, rtf, rtfd, html and webarchive to plain text with `textutil`.
//!
//! Every tool runs through `mlc_policy::exec` ([`Runner`]): its own process group, tagged and reported to sub-zero,
//! a 30 s timeout, capped output, no network, and every argument quoted by `mlc_policy::sh_join` (no command text is
//! ever built from a name or from file content). sips, afconvert, afinfo, textutil and ffmpeg run in the agents'
//! Seatbelt profile with only a private scratch folder writable. That profile refuses `osascript`, so PDFKit runs in a
//! narrower profile of its own: no network, no Apple Events or LaunchServices, no other programs, no forks, writes
//! only to its scratch folder, credentials unreadable. Each call works in its own scratch folder (mode 0700) under
//! [`Runner::scratch`] and removes it when it ends. Text read from a file is untrusted content: callers fence it. On Linux
//! none of the macOS tools exist and a file that needs one is refused; what does run there (`ffmpeg`) runs in the sandbox of
//! the agents' commands, and the narrower one is `crate::jail::narrow`.
//!
//! On top of them, `service` answers the agents' media-in requests (the native route, the vision and audio helpers,
//! PDF and document text) and `cache` keeps its answers under `<data>/perceive/cache`.

pub mod audio;
pub(crate) mod cache;
pub mod cutout;
pub mod image;
pub mod office;
pub mod pdf;
pub(crate) mod service;

use mlc_policy::ExecRequest;
use mlc_protocol::attachment as att;
use mlc_protocol::subzero::ProcOwner;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

// ─────────────────────────────────── limits ──────────────────────────────────
// The values of capabilities.md §5 live in `mlc_protocol::media`; the names are kept here for the primitives.

pub use mlc_protocol::media::{MAX_AUDIO_SECONDS, MAX_INPUT_IMAGE_BYTES, MAX_INPUT_IMAGE_EDGE, MAX_INPUT_IMAGE_PIXELS};
/// The (edge, pixels) limits of an image given to `ctx`'s model: larger for a model that makes images (it edits what
/// it is given, so it gets more detail: `mlc_protocol::media::input_image_limits`), the usual ones for every other.
pub(crate) async fn image_limits(core: &crate::core::Core, ctx: &mlc_agent::AgentCtx) -> (u32, u64) {
    let makes_media = match core.agent_info(ctx.agent) {
        Ok(info) => crate::spawn::makes_media(core, &info.spec.provider, &info.spec.model).await,
        Err(_) => false,
    };
    mlc_protocol::media::input_image_limits(makes_media)
}

/// WAV and MP3 up to this size go as they are; larger ones are re-encoded as 16 kHz mono WAV.
pub const MAX_AUDIO_BYTES: usize = 20 * 1024 * 1024;

/// How long one tool may run.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// stdout and stderr kept per run (tools write their results to files; this is for messages and small answers).
const MAX_LOG: usize = 64 * 1024;
/// A scratch folder older than this is left over from a crash and is removed.
const STALE: Duration = Duration::from_secs(3600);

pub(crate) const SIPS: &str = "/usr/bin/sips";
pub(crate) const OSASCRIPT: &str = "/usr/bin/osascript";
pub(crate) const AFCONVERT: &str = "/usr/bin/afconvert";
pub(crate) const AFINFO: &str = "/usr/bin/afinfo";
pub(crate) const TEXTUTIL: &str = "/usr/bin/textutil";

// ─────────────────────────────────── tests ───────────────────────────────────

/// The daemon's `AgentEnv` and an agent's context, so `tests/perceive.rs` can call the media-in methods
/// (`attachment_media`, `prepare_media`, `perceive`, `attachment_by_handle`, `attachment_file`, `read_dirs`) the way
/// the agent loop does.
#[doc(hidden)]
pub fn agent_env(daemon: &crate::DaemonHandle, agent: mlc_protocol::AgentId) -> anyhow::Result<(std::sync::Arc<dyn mlc_agent::AgentEnv>, mlc_agent::AgentCtx)> {
    let info = daemon.core.agent_info(agent).map_err(|e| anyhow::anyhow!(e.message))?;
    Ok((std::sync::Arc::new(crate::env::DaemonEnv { core: daemon.core.clone() }), mlc_agent::AgentCtx::from_info(&info)))
}

// ─────────────────────────────────── errors ──────────────────────────────────

/// Why a file could not be prepared. `Display` is a plain sentence for the agent or the owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PerceiveError {
    /// A macOS tool this needs is not on this Mac (`tool` is its name: `sips`, `osascript`, …).
    Missing { tool: &'static str },
    /// The input cannot be used: not what its name says, locked, too long or too large. The text says what to do.
    Input(String),
    /// The tool ran and failed, or ran out of time.
    Failed { tool: &'static str, message: String },
    /// Malachite could not use its scratch folder.
    Io(String),
}

impl std::fmt::Display for PerceiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PerceiveError::Missing { tool } if cfg!(target_os = "linux") => write!(f, "`{tool}` is part of macOS and not on this computer, so Malachite cannot read this file"),
            PerceiveError::Missing { tool } => write!(f, "`{tool}` is not on this Mac (it is part of macOS), so Malachite cannot read this file"),
            PerceiveError::Input(s) | PerceiveError::Io(s) => f.write_str(s),
            PerceiveError::Failed { tool, message } => write!(f, "`{tool}` failed: {message}"),
        }
    }
}

impl std::error::Error for PerceiveError {}

// ─────────────────────────────────── runner ──────────────────────────────────

/// Where ffmpeg is: found on first use (the converters' detection, cached ten minutes), never used, or a given binary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Ffmpeg {
    #[default]
    Detect,
    Off,
    At(PathBuf),
}

/// How the primitives run their tools.
#[derive(Clone, Debug)]
pub struct Runner {
    /// Root of the scratch folders; each call makes its own folder inside and removes it afterwards.
    pub scratch: PathBuf,
    /// Run tools in a Seatbelt profile (the daemon's `sandbox` setting). Off only in tests and when the owner turned
    /// the sandbox off. Has no effect on Linux.
    pub sandboxed: bool,
    /// Sockets the tools must never reach (the daemon's control socket).
    pub deny_unix_sockets: Vec<PathBuf>,
    /// Files and folders the tools can neither read nor write (the daemon's auth dir and database).
    pub secret_paths: Vec<PathBuf>,
    /// The sandbox's private state (tool caches, `$TMPDIR`); `None` = `<data>/sandbox`.
    pub state_dir: Option<PathBuf>,
    /// Who the processes belong to for sub-zero (default `other:perceive`).
    pub owner: ProcOwner,
    /// Per tool run.
    pub timeout: Duration,
    pub ffmpeg: Ffmpeg,
}

impl Runner {
    /// Sandboxed tools working under `scratch`, owned by `other:perceive`, 30 s per run, ffmpeg detected.
    pub fn new(scratch: impl Into<PathBuf>) -> Self {
        Runner {
            scratch: scratch.into(),
            sandboxed: true,
            deny_unix_sockets: Vec::new(),
            secret_paths: Vec::new(),
            state_dir: None,
            owner: ProcOwner::Other("perceive".into()),
            timeout: TIMEOUT,
            ffmpeg: Ffmpeg::Detect,
        }
    }

    /// The daemon's runner: scratch under `<data>/perceive/tmp`, its sandbox setting, its socket and secrets denied.
    pub fn for_daemon(cfg: &crate::config::DaemonConfig) -> Self {
        Runner {
            sandboxed: cfg.sandbox,
            deny_unix_sockets: vec![cfg.socket.clone()],
            secret_paths: vec![cfg.auth_dir(), cfg.db_path()],
            state_dir: Some(cfg.sandbox_state_dir()),
            ..Runner::new(cfg.data_dir.join("perceive").join("tmp"))
        }
    }

    /// Attribute the processes to `owner` (an agent, when the work is done for one).
    pub fn owner(mut self, owner: ProcOwner) -> Self {
        self.owner = owner;
        self
    }

    /// A fresh private scratch folder for one call.
    pub(crate) fn scratch(&self) -> Result<Scratch, PerceiveError> { Scratch::new(&self.scratch) }

    /// The ffmpeg binary to use, if any.
    pub(crate) async fn ffmpeg_path(&self) -> Option<PathBuf> {
        match &self.ffmpeg {
            Ffmpeg::Off => None,
            Ffmpeg::At(p) => is_executable(p).then(|| p.clone()),
            Ffmpeg::Detect => {
                let tools = crate::media::media_tools().await;
                tools.find(mlc_protocol::media::MediaEngine::Ffmpeg).map(|t| PathBuf::from(&t.path))
            }
        }
    }

    /// Run `program args…` in `dir` (the only folder it may write) under the agents' profile.
    pub(crate) async fn run(&self, tool: &'static str, program: &Path, args: &[String], dir: &Scratch) -> Result<Ran, PerceiveError> {
        self.exec(tool, program, args, dir, false).await
    }

    /// [`Runner::run`] under the narrow profile of [`own_profile`] (for `osascript`, which the agents' profile refuses).
    pub(crate) async fn run_narrow(&self, tool: &'static str, program: &Path, args: &[String], dir: &Scratch) -> Result<Ran, PerceiveError> {
        self.exec(tool, program, args, dir, true).await
    }

    async fn exec(&self, tool: &'static str, program: &Path, args: &[String], dir: &Scratch, narrow: bool) -> Result<Ran, PerceiveError> {
        if !is_executable(program) {
            return Err(PerceiveError::Missing { tool });
        }
        #[cfg(target_os = "linux")]
        if narrow {
            return self.exec_narrow(tool, program, args, dir).await;
        }
        let program = program.to_string_lossy().into_owned();
        let mut words: Vec<String> = Vec::with_capacity(args.len() + 4);
        let mut sandboxed = self.sandboxed;
        if narrow && self.sandboxed {
            // The agents' profile refuses this program: sandbox-exec with a profile of its own, started unconfined.
            if !mlc_policy::sandbox::sandbox_available() {
                return Err(PerceiveError::Failed { tool, message: format!("{} is missing, so it cannot run sandboxed", mlc_policy::sandbox::SANDBOX_EXEC) });
            }
            words.extend([mlc_policy::sandbox::SANDBOX_EXEC.to_string(), "-p".into(), self.own_profile(&program, dir.path())]);
            sandboxed = false;
        }
        words.push(program);
        words.extend(args.iter().cloned());
        let mut req = ExecRequest::new(mlc_policy::sh_join(&words), dir.path()).timeout(self.timeout).max_output(MAX_LOG).network(false).owner(&self.owner);
        req.sandboxed = sandboxed;
        req.deny_unix_sockets = self.deny_unix_sockets.clone();
        req.secret_paths = self.secret_paths.clone();
        req.state_dir = self.state_dir.clone();
        // Absolute program paths: the owner's login PATH (which would start their shell) is not needed.
        req.env.push(("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()));
        let out = mlc_policy::exec(req).await.map_err(|e| PerceiveError::Failed { tool, message: format!("it could not start: {e}") })?;
        if out.timed_out {
            return Err(self.too_slow(tool));
        }
        if out.exit_code != 0 {
            return Err(PerceiveError::Failed { tool, message: format!("it exited with code {}{}", out.exit_code, tail(&out.stderr)) });
        }
        Ok(Ran { stdout: out.stdout, stderr: out.stderr })
    }

    /// The program itself in `crate::jail::narrow`: no shell, which would need to start it.
    #[cfg(target_os = "linux")]
    async fn exec_narrow(&self, tool: &'static str, program: &Path, args: &[String], dir: &Scratch) -> Result<Ran, PerceiveError> {
        use mlc_claude_code::oneshot::{AnswerFormat, Supervised, run_supervised};
        let run = Supervised {
            program: program.to_path_buf(),
            args: args.iter().map(Into::into).collect(),
            cwd: dir.path().to_path_buf(),
            env: vec![("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()), ("TMPDIR".into(), dir.path().display().to_string())],
            withhold_env: mlc_policy::sandbox::is_secret_env,
            timeout: self.timeout,
            owner: self.owner.clone(),
            signature: tool.into(),
            format: AnswerFormat::Text,
            max_output: MAX_LOG,
            kill_grace: Duration::ZERO,
            jail: crate::jail::narrow(program, dir.path(), &self.secret_paths, &self.deny_unix_sockets),
        };
        let out = run_supervised(run).await.map_err(|e| PerceiveError::Failed { tool, message: format!("it could not start: {e}") })?;
        if out.timed_out {
            return Err(self.too_slow(tool));
        }
        if out.exit_code != 0 {
            return Err(PerceiveError::Failed { tool, message: format!("it exited with code {}{}", out.exit_code, tail(&out.stderr_tail)) });
        }
        Ok(Ran { stdout: out.text, stderr: out.stderr_tail })
    }

    fn too_slow(&self, tool: &'static str) -> PerceiveError {
        let limit = if self.timeout.as_secs() >= 1 { format!("{} seconds", self.timeout.as_secs()) } else { format!("{} ms", self.timeout.as_millis()) };
        PerceiveError::Failed { tool, message: format!("it did not finish within {limit} and was stopped") }
    }

    /// The Seatbelt profile for a program the agents' profile refuses (PDFKit through `osascript`): everything not
    /// named is allowed as in the agents' profile, but there is no network at all, no Apple Events or LaunchServices
    /// (nothing else can be started that way), no other program and no fork, writes only to `dir`, and the
    /// credential locations cannot be read.
    fn own_profile(&self, program: &str, dir: &Path) -> String {
        let mut p = String::from("(version 1)\n(allow default)\n(deny network*)\n(deny process-fork)\n(deny process-exec)\n");
        p.push_str(&format!("(allow process-exec (literal {}))\n", sbpl(Path::new(program))));
        p.push_str("(deny file-write*)\n(allow file-write*");
        for f in forms(dir) {
            p.push_str(&format!(" (subpath {})", sbpl(&f)));
        }
        p.push_str(" (literal \"/dev/null\"))\n");
        p.push_str(
            "(deny appleevent-send)\n(deny mach-lookup (global-name \"com.apple.coreservices.launchservicesd\") \
             (global-name \"com.apple.coreservices.appleevents\") (global-name \"com.apple.coreservices.quarantine-resolver\") \
             (global-name-regex #\"^com\\.apple\\.lsd\\.\"))\n",
        );
        let mut secrets: Vec<PathBuf> = Vec::new();
        for s in mlc_policy::secret_dirs().iter().chain(&self.secret_paths).chain(&self.deny_unix_sockets) {
            for f in forms(s) {
                if !secrets.contains(&f) {
                    secrets.push(f);
                }
            }
        }
        if !secrets.is_empty() {
            p.push_str("(deny file-read* file-write*");
            for s in &secrets {
                p.push_str(&format!(" (subpath {})", sbpl(s)));
            }
            p.push_str(")\n");
        }
        p
    }
}

/// What a finished run printed.
pub(crate) struct Ran {
    pub stdout: String,
    pub stderr: String,
}

/// A path as an SBPL string.
fn sbpl(p: &Path) -> String {
    let mut out = String::from("\"");
    for c in p.to_string_lossy().chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// `p` and its resolved form (Seatbelt matches resolved paths: `/var/…` is `/private/var/…`).
fn forms(p: &Path) -> Vec<PathBuf> {
    let mut v = vec![p.to_path_buf()];
    if let Ok(c) = std::fs::canonicalize(p)
        && c != p
    {
        v.push(c);
    }
    v
}

pub(crate) fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The last telling line of a tool's stderr, for an error text (macOS framework chatter is skipped).
pub(crate) fn tail(stderr: &str) -> String {
    const NOISE: [&str; 3] = ["_LSModifyNotification", "CoreGraphics PDF has logged an error", "CG_PDF_VERBOSE"];
    let line = stderr.lines().rev().find(|l| !l.trim().is_empty() && !NOISE.iter().any(|n| l.contains(n))).unwrap_or("");
    let clean: String = att::sanitize_text(line).chars().take(200).collect();
    if clean.trim().is_empty() { String::new() } else { format!(": {}", clean.trim()) }
}

// ─────────────────────────────────── scratch ─────────────────────────────────

/// One call's private folder (mode 0700), removed on drop.
pub(crate) struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(root: &Path) -> Result<Self, PerceiveError> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let io = |what: &str, e: std::io::Error| PerceiveError::Io(format!("Malachite could not {what} its scratch folder {}: {e}", root.display()));
        std::fs::create_dir_all(root).map_err(|e| io("create", e))?;
        let _ = std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700));
        sweep_once(root);
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        for _ in 0..16 {
            let name = format!("{}-{:08x}-{}", std::process::id(), nanos, SEQ.fetch_add(1, Ordering::Relaxed));
            let dir = root.join(name);
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {
                    // Seatbelt and the tools see resolved paths.
                    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
                    return Ok(Scratch { dir });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io("use", e)),
            }
        }
        Err(PerceiveError::Io(format!("Malachite could not make a scratch folder in {}", root.display())))
    }

    pub(crate) fn path(&self) -> &Path { &self.dir }

    /// A file of this folder.
    pub(crate) fn file(&self, name: &str) -> PathBuf { self.dir.join(name) }

    /// Write `data` to a new file of this folder.
    pub(crate) async fn write(&self, name: &str, data: &[u8]) -> Result<PathBuf, PerceiveError> {
        let p = self.file(name);
        tokio::fs::write(&p, data).await.map_err(|e| PerceiveError::Io(format!("Malachite could not write its scratch file: {e}")))?;
        Ok(p)
    }

    /// Read a file a tool wrote here: a regular file of at most `max` bytes, else an error naming `tool`.
    pub(crate) async fn read(&self, tool: &'static str, name: &str, max: u64) -> Result<Vec<u8>, PerceiveError> {
        let p = self.file(name);
        let meta = tokio::fs::symlink_metadata(&p).await.map_err(|_| PerceiveError::Failed { tool, message: "it wrote no output".into() })?;
        if !meta.file_type().is_file() {
            return Err(PerceiveError::Failed { tool, message: "its output is not a regular file".into() });
        }
        if meta.len() > max {
            return Err(PerceiveError::Failed { tool, message: format!("its output is {}, over the {} limit", att::human_size(meta.len()), att::human_size(max)) });
        }
        tokio::fs::read(&p).await.map_err(|e| PerceiveError::Failed { tool, message: format!("its output could not be read: {e}") })
    }

    /// The first `max` bytes of a file a tool wrote here, and whether there was more.
    pub(crate) async fn read_head(&self, tool: &'static str, name: &str, max: usize) -> Result<(Vec<u8>, bool), PerceiveError> {
        use tokio::io::AsyncReadExt;
        let p = self.file(name);
        let meta = tokio::fs::symlink_metadata(&p).await.map_err(|_| PerceiveError::Failed { tool, message: "it wrote no output".into() })?;
        if !meta.file_type().is_file() {
            return Err(PerceiveError::Failed { tool, message: "its output is not a regular file".into() });
        }
        let f = tokio::fs::File::open(&p).await.map_err(|e| PerceiveError::Failed { tool, message: format!("its output could not be read: {e}") })?;
        let mut buf = Vec::with_capacity(max.min(meta.len() as usize) + 1);
        f.take(max as u64 + 1).read_to_end(&mut buf).await.map_err(|e| PerceiveError::Failed { tool, message: format!("its output could not be read: {e}") })?;
        let more = buf.len() > max;
        buf.truncate(max);
        Ok((buf, more))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

/// Remove scratch folders a crashed run left behind (once per root and process).
fn sweep_once(root: &Path) {
    static SWEPT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    {
        let mut done = SWEPT.lock().unwrap_or_else(|e| e.into_inner());
        if done.iter().any(|d| d == root) {
            return;
        }
        done.push(root.to_path_buf());
    }
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for e in entries.flatten() {
        let old = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).is_some_and(|age| age > STALE);
        if old && e.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

// ─────────────────────────────────── shared ──────────────────────────────────

/// Plain text from a tool: valid UTF-8 (a cut character at the end dropped), no control or bidi-override characters,
/// no object placeholders, `\n` line ends.
pub(crate) fn clean_text(bytes: &[u8]) -> String {
    let s = match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(e) if e.error_len().is_none() => String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    };
    let s = s.replace("\r\n", "\n").replace(['\r', '\u{2028}', '\u{2029}'], "\n").replace('\u{FFFC}', "");
    att::sanitize_text(&s)
}

/// At most `max` characters of `s`; whether it was cut.
pub(crate) fn cap_chars(s: &mut String, max: usize) -> bool {
    match s.char_indices().nth(max) {
        Some((i, _)) => {
            s.truncate(i);
            true
        }
        None => false,
    }
}

/// A file the caller names: it must exist and be a regular file (a folder for `rtfd`), at most `max` bytes. Returns
/// its resolved path. A FIFO or device would hang the tool, so it is refused here.
pub(crate) fn input_file(path: &Path, shown: &str, max: u64, folder_ok: bool) -> Result<PathBuf, PerceiveError> {
    let real = std::fs::canonicalize(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => PerceiveError::Input(format!("{shown} does not exist")),
        _ => PerceiveError::Input(format!("{shown} cannot be opened: {e}")),
    })?;
    let meta = std::fs::metadata(&real).map_err(|e| PerceiveError::Input(format!("{shown} cannot be opened: {e}")))?;
    if meta.is_dir() && folder_ok {
        return Ok(real);
    }
    if !meta.is_file() {
        return Err(PerceiveError::Input(format!("{shown} is not a regular file")));
    }
    if meta.len() == 0 {
        return Err(PerceiveError::Input(format!("{shown} is empty")));
    }
    if meta.len() > max {
        return Err(PerceiveError::Input(format!("{shown} is {}; Malachite reads files of this kind up to {}", att::human_size(meta.len()), att::human_size(max))));
    }
    Ok(real)
}

/// The first `n` bytes of a file.
pub(crate) fn head_of(path: &Path, n: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::with_capacity(n);
    std::fs::File::open(path)?.take(n as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// The name to show for a path in a message.
pub(crate) fn shown_name(path: &Path) -> String { att::clean_name(&path.to_string_lossy(), "the file") }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_narrow_profile_allows_only_the_program_and_the_scratch_folder() {
        let mut r = Runner::new("/tmp/x");
        r.secret_paths = vec![PathBuf::from("/opt/m/auth"), PathBuf::from("/opt/m/m.db")];
        r.deny_unix_sockets = vec![PathBuf::from("/opt/m/mlcd.sock")];
        let p = r.own_profile("/usr/bin/osascript", Path::new("/opt/scratch/a\"b"));
        assert!(p.starts_with("(version 1)\n(allow default)\n(deny network*)"), "{p}");
        assert!(p.contains("(deny process-exec)\n(allow process-exec (literal \"/usr/bin/osascript\"))"), "{p}");
        assert!(p.contains("(allow file-write* (subpath \"/opt/scratch/a\\\"b\") (literal \"/dev/null\"))"), "{p}");
        assert!(p.contains("(deny appleevent-send)") && p.contains("launchservicesd"), "{p}");
        assert!(p.contains("(subpath \"/opt/m/auth\")") && p.contains("(subpath \"/opt/m/m.db\")") && p.contains("(subpath \"/opt/m/mlcd.sock\")"), "{p}");
        assert!(p.contains(".ssh"), "the built-in credential list is denied too: {p}");
    }

    #[test]
    fn text_is_cleaned_and_capped_on_character_boundaries() {
        assert_eq!(clean_text(b"a\r\nb\rc\x07d\xef\xbf\xbce"), "a\nb\ncde");
        // A multi-byte character cut at the end is dropped, not turned into a replacement character.
        assert_eq!(clean_text("caf\u{e9}".as_bytes().split_last().unwrap().1), "caf");
        let mut s = "h\u{e9}llo".to_string();
        assert!(cap_chars(&mut s, 2));
        assert_eq!(s, "h\u{e9}");
        assert!(!cap_chars(&mut s, 2));
    }

    #[test]
    fn errors_read_as_sentences() {
        let missing = PerceiveError::Missing { tool: "sips" }.to_string();
        let words = if cfg!(target_os = "linux") { "`sips` is part of macOS and not on this computer" } else { "`sips` is not on this Mac (it is part of macOS)" };
        assert_eq!(missing, format!("{words}, so Malachite cannot read this file"));
        assert_eq!(PerceiveError::Failed { tool: "afconvert", message: "it exited with code 1".into() }.to_string(), "`afconvert` failed: it exited with code 1");
        assert_eq!(tail("2026-12-19 osascript[1:2] _LSModifyNotification returned -50\nexecution error: Error: boom (-2700)\n"), ": execution error: Error: boom (-2700)");
        assert_eq!(tail("2026-12-19 osascript[1:2] _LSModifyNotification returned -50\n"), "");
    }

    /// The narrow profile really holds: the program runs, writes inside its folder, and cannot write anywhere else,
    /// start another program or reach the network.
    #[tokio::test]
    async fn the_narrow_profile_confines_osascript() {
        if !Path::new(OSASCRIPT).exists() || !mlc_policy::sandbox::sandbox_available() {
            eprintln!("skipped: osascript or sandbox-exec is missing");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let root_real = root.path().canonicalize().unwrap();
        let outside = root_real.join("outside.txt");
        let mut run = Runner::new(root_real.join("scratch"));
        run.state_dir = Some(root_real.join("sandbox"));
        let dir = run.scratch().unwrap();
        let inside = dir.file("inside.txt");
        let script = "ObjC.import('Foundation'); function run(a) { var r = []; \
            r.push($('x').writeToFileAtomicallyEncodingError(a[0], false, 4, $())); \
            r.push($('x').writeToFileAtomicallyEncodingError(a[1], false, 4, $())); \
            var t = $.NSTask.alloc.init; t.launchPath = '/bin/echo'; try { t.launch; r.push('launched'); } catch (e) { r.push('refused'); } \
            var d = $.NSData.dataWithContentsOfURL($.NSURL.URLWithString(a[2])); r.push(d.isNil() ? 'offline' : 'online'); \
            return r.join(','); }";
        // Network: a listener of this test on localhost (nothing leaves the machine even if the profile failed).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://127.0.0.1:{}/", listener.local_addr().unwrap().port());
        let args: Vec<String> =
            ["-l", "JavaScript", "-e", script].iter().map(|s| s.to_string()).chain([inside.display().to_string(), outside.display().to_string(), url]).collect();
        let ran = run.run_narrow("osascript", Path::new(OSASCRIPT), &args, &dir).await.unwrap();
        assert_eq!(ran.stdout.trim(), "true,false,refused,offline", "{}", ran.stderr);
        assert!(inside.exists());
        assert!(!outside.exists());
        assert!(listener.accept().is_err(), "nothing connected");
        // Unsandboxed (the owner turned the sandbox off) it is an ordinary run.
        run.sandboxed = false;
        let ran = run.run_narrow("osascript", Path::new(OSASCRIPT), &["-l".into(), "JavaScript".into(), "-e".into(), "1 + 1".into()], &dir).await.unwrap();
        assert_eq!(ran.stdout.trim(), "2");
    }

    /// The same on Linux, with python in the place of osascript.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_narrow_sandbox_confines_a_reader() {
        // Outside `/tmp`, which is not shown anyway.
        let root = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::write(root.join("m.db"), "sekrit").unwrap();
        let mut run = Runner::new(root.join("scratch"));
        run.sandboxed = false; // opens nothing here
        run.secret_paths = vec![root.join("m.db")];
        let dir = run.scratch().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let script = r#"
import os, socket, sys
def can(f):
    try: f(); return "yes"
    except OSError: return "no"
a = sys.argv
print(can(lambda: open(a[1], "w").write("x")), can(lambda: open(a[2], "w").write("x")), can(lambda: open(a[3]).read()),
      can(lambda: socket.create_connection(("127.0.0.1", int(a[4])), 2)), can(lambda: os.posix_spawn("/bin/true", ["true"], {})), can(os.fork))
"#;
        let args = |w: &Path| {
            let (inside, outside, db) = (w.join("in.txt"), root.join("out.txt"), root.join("m.db"));
            let port = listener.local_addr().unwrap().port();
            ["-c".to_string(), script.into(), inside.display().to_string(), outside.display().to_string(), db.display().to_string(), port.to_string()]
        };
        let ran = run.run_narrow("python3", Path::new("/usr/bin/python3"), &args(dir.path()), &dir).await.unwrap();
        assert_eq!(ran.stdout.trim(), "yes no no no no no", "{}", ran.stderr);
        assert!(dir.path().join("in.txt").exists() && !root.join("out.txt").exists());
        assert!(listener.accept().is_err(), "nothing connected");
        run.timeout = Duration::from_millis(300);
        let e = run.run_narrow("python3", Path::new("/usr/bin/python3"), &["-c".into(), "import time; time.sleep(9)".into()], &dir).await.err().unwrap();
        assert_eq!(e.to_string(), "`python3` failed: it did not finish within 300 ms and was stopped");
    }

    #[tokio::test]
    async fn a_missing_tool_and_a_slow_one_are_named() {
        let root = tempfile::tempdir().unwrap();
        let mut run = Runner::new(root.path().join("scratch"));
        run.sandboxed = false;
        run.state_dir = Some(root.path().join("sandbox"));
        let dir = run.scratch().unwrap();
        let e = run.run("sips", Path::new("/nonexistent/sips"), &[], &dir).await.err().unwrap();
        assert_eq!(e, PerceiveError::Missing { tool: "sips" });
        run.timeout = Duration::from_millis(200);
        let e = run.run("sleep", Path::new("/bin/sleep"), &["5".into()], &dir).await.err().unwrap();
        assert_eq!(e.to_string(), "`sleep` failed: it did not finish within 200 ms and was stopped");
        let e = run.run("ls", Path::new("/bin/ls"), &["/nonexistent/x".into()], &dir).await.err().unwrap();
        // Its code and its words differ between macOS and Linux.
        assert!(e.to_string().starts_with("`ls` failed: it exited with code ") && e.to_string().contains("/nonexistent/x"), "{e}");
    }

    #[test]
    fn scratch_folders_are_private_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let s = Scratch::new(root.path()).unwrap();
        let p = s.path().to_path_buf();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o700);
        let t = Scratch::new(root.path()).unwrap();
        assert_ne!(t.path(), p);
        drop(s);
        assert!(!p.exists());
        assert!(t.path().exists());
    }
}
