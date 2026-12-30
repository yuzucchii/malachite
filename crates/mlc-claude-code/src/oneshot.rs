//! One-shot, supervised runs of subscription CLIs (create → wait → delete).
//!
//! * [`run_supervised`] runs any CLI non-interactively: stdin is null, the
//!   child leads its own process group, carries the sub-zero tag of its owner
//!   (`bounded`, deadline = now + timeout) and is reported through
//!   [`mlc_protocol::subzero::report_spawn`]. At the timeout the whole group
//!   gets SIGTERM, then SIGKILL; when the leader exits, whatever it left in its
//!   group is ended the same way; dropping the future SIGKILLs the group.
//! * Only the final answer is kept, as it streams: reasoning, tool calls and
//!   tool results are dropped on arrival ([`FinalAnswer`]), and the answer is
//!   capped to its last [`DEFAULT_MAX_OUTPUT`] bytes.
//! * [`ClaudeCodeBackend::one_shot`] is the `claude -p` flavour: same
//!   hardening flags and Seatbelt confinement as the long-lived sessions, no
//!   MCP servers, no permission bypass, `--output-format stream-json`.

use crate::backend::{session_settings_json, signal_group, terminate_group, ClaudeCodeBackend, PERMISSION_MODE};
use crate::sandbox::{is_withheld_env, ClaudeSandbox};
#[cfg(not(target_os = "linux"))]
use crate::sandbox::{claude_profile, SANDBOX_EXEC};
use crate::stream::StreamMapper;
use mlc_llm::{AgentEvent, LlmError, LlmResult};
use mlc_protocol::process::group_alive;
use mlc_protocol::subzero::{report_spawn, tag_env_here, LifetimeKind, ProcOwner, Spawned};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::Instant;

/// Default cap of the kept answer (its tail).
pub const DEFAULT_MAX_OUTPUT: usize = 64 * 1024;
/// stderr kept for error reports.
const STDERR_KEEP: usize = 4 * 1024;
/// A single stream-json line longer than this is skipped.
const MAX_LINE: usize = 8 * 1024 * 1024;
/// How long the pipes may stay open after the leader exited / was killed
/// (a descendant that escaped the group could hold them forever).
const DRAIN: Duration = Duration::from_secs(2);

/// How stdout turns into the final answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnswerFormat {
    /// `claude -p --output-format stream-json --verbose`.
    ClaudeStreamJson,
    /// Plain text: stdout is the answer (`codex exec`, `gemini -p`).
    Text,
}

/// A supervised one-shot child.
#[derive(Clone, Debug)]
pub struct Supervised {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// Variables set for the child (after scrubbing, before the sub-zero tag).
    pub env: Vec<(String, String)>,
    /// Inherited variables matching this are not passed on.
    pub withhold_env: fn(&str) -> bool,
    pub timeout: Duration,
    pub owner: ProcOwner,
    /// sub-zero signature (e.g. `delegate claude`).
    pub signature: String,
    pub format: AnswerFormat,
    /// Answer cap in bytes (its tail is kept); 0 = [`DEFAULT_MAX_OUTPUT`].
    pub max_output: usize,
    /// SIGTERM → SIGKILL grace when the group is ended.
    pub kill_grace: Duration,
    /// What the program may do. On macOS the caller puts `sandbox-exec` into `program`; here nothing runs without.
    #[cfg(target_os = "linux")]
    pub jail: mlc_jail::Jail,
}

/// Outcome of a supervised run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OneShotOutput {
    /// The final answer (empty if the CLI produced none).
    pub text: String,
    /// Exit code of the CLI, `-1` if it was ended by a signal.
    pub exit_code: i32,
    pub timed_out: bool,
    /// The answer was longer than the cap.
    pub truncated: bool,
    /// Error reported by the CLI itself (claude `result` with `is_error`).
    pub error: Option<String>,
    /// Last few KiB of stderr.
    pub stderr_tail: String,
}

/// Find `name` as an executable in `search` (a `PATH`-style list).
pub fn locate_in(name: &str, search: &std::ffi::OsStr) -> Option<PathBuf> {
    let cwd = std::env::temp_dir();
    which::which_in(name, Some(search), cwd).ok()
}

/// A prompt as one argv element that no option parser takes for a flag.
pub fn prompt_arg(prompt: &str) -> String {
    if prompt.starts_with('-') { format!(" {prompt}") } else { prompt.to_string() }
}

/// `PATH` for a child with `dir` (the CLI's own directory, where npm-installed
/// CLIs also find `node`) in front.
pub fn path_with(dir: &Path) -> String {
    let mut dirs: Vec<PathBuf> = vec![dir.to_path_buf()];
    if let Some(p) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&p).filter(|d| d != dir));
    }
    std::env::join_paths(dirs).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Keeps the last `max` bytes of a byte stream.
#[derive(Debug)]
struct ByteTail {
    buf: Vec<u8>,
    max: usize,
    total: usize,
}

impl ByteTail {
    fn new(max: usize) -> Self { Self { buf: Vec::new(), max, total: 0 } }

    fn push(&mut self, data: &[u8]) {
        self.total += data.len();
        self.buf.extend_from_slice(data);
        if self.buf.len() > self.max.saturating_mul(2).max(8192) {
            let cut = self.buf.len() - self.max;
            self.buf.drain(..cut);
        }
    }

    fn clear(&mut self) {
        self.buf.clear();
        self.total = 0;
    }

    fn is_empty(&self) -> bool { self.buf.is_empty() }

    /// (text, truncated). Never starts inside a UTF-8 sequence.
    fn finish(mut self) -> (String, bool) {
        let truncated = self.total > self.max;
        if self.buf.len() > self.max {
            let cut = self.buf.len() - self.max;
            self.buf.drain(..cut);
        }
        if truncated {
            let skip = self.buf.iter().take(4).take_while(|b| (**b & 0xC0) == 0x80).count();
            self.buf.drain(..skip);
        }
        let body = String::from_utf8_lossy(&self.buf).into_owned();
        if truncated {
            (format!("[… {} bytes truncated …]\n{body}", self.total - self.buf.len()), true)
        } else {
            (body, false)
        }
    }
}

/// Extracts the final answer from `claude -p --output-format stream-json`
/// lines. Text is kept only since the last tool step; reasoning and tool
/// traffic are dropped as they arrive. The `result` message, when it comes,
/// is the answer.
#[derive(Debug)]
pub struct FinalAnswer {
    mapper: StreamMapper,
    text: ByteTail,
    result: Option<ByteTail>,
    error: Option<String>,
}

impl FinalAnswer {
    pub fn new(max: usize) -> Self {
        let max = if max == 0 { DEFAULT_MAX_OUTPUT } else { max };
        Self { mapper: StreamMapper::new(), text: ByteTail::new(max), result: None, error: None }
    }

    /// Feed one stdout line (without the newline).
    pub fn push_line(&mut self, line: &[u8]) {
        let Ok(v) = serde_json::from_slice::<Value>(line) else { return };
        if v.get("type").and_then(Value::as_str) == Some("result")
            && let Some(r) = v.get("result").and_then(Value::as_str)
        {
            let mut t = ByteTail::new(self.text.max);
            t.push(r.as_bytes());
            self.result = Some(t);
        }
        for ev in self.mapper.map_value(&v).events {
            match ev {
                AgentEvent::TextDelta { text } => {
                    if !self.text.is_empty() {
                        self.text.push(b"\n\n");
                    }
                    self.text.push(text.as_bytes());
                }
                // Text before a tool step is narration, not the answer.
                AgentEvent::ToolCall { .. } | AgentEvent::ToolResult { .. } => self.text.clear(),
                AgentEvent::TurnDone { error } => self.error = error,
                _ => {} // reasoning, usage, session ids: dropped
            }
        }
    }

    /// (answer, truncated, error).
    pub fn finish(self) -> (String, bool, Option<String>) {
        let (text, truncated) = match self.result {
            Some(r) if !r.is_empty() => r.finish(),
            _ => self.text.finish(),
        };
        (text, truncated, self.error)
    }
}

/// Splits a byte stream into lines for [`FinalAnswer`].
struct LineSplitter {
    pending: Vec<u8>,
    overlong: bool,
}

impl LineSplitter {
    fn push(&mut self, mut data: &[u8], answer: &mut FinalAnswer) {
        while let Some(i) = data.iter().position(|b| *b == b'\n') {
            if !self.overlong {
                self.pending.extend_from_slice(&data[..i]);
                answer.push_line(&self.pending);
            }
            self.pending.clear();
            self.overlong = false;
            data = &data[i + 1..];
        }
        if !self.overlong {
            self.pending.extend_from_slice(data);
            if self.pending.len() > MAX_LINE {
                self.pending = Vec::new();
                self.overlong = true;
            }
        }
    }

    fn finish(&mut self, answer: &mut FinalAnswer) {
        if !self.overlong && !self.pending.is_empty() {
            answer.push_line(&self.pending);
        }
        self.pending.clear();
    }
}

enum Sink {
    Claude(LineSplitter, FinalAnswer),
    Text(ByteTail),
}

impl Sink {
    fn push(&mut self, data: &[u8]) {
        match self {
            Sink::Claude(lines, answer) => lines.push(data, answer),
            Sink::Text(t) => t.push(data),
        }
    }

    fn finish(self) -> (String, bool, Option<String>) {
        match self {
            Sink::Claude(mut lines, mut answer) => {
                lines.finish(&mut answer);
                answer.finish()
            }
            Sink::Text(t) => {
                let (text, truncated) = t.finish();
                (text.trim().to_string(), truncated, None)
            }
        }
    }
}

/// SIGKILLs the child's group if the run is abandoned (future dropped).
struct GroupGuard {
    pgid: u32,
    armed: bool,
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if self.armed && group_alive(self.pgid) {
            signal_group(self.pgid, libc::SIGKILL);
        }
    }
}

/// Run `s` to completion or its timeout (see the module docs).
pub async fn run_supervised(s: Supervised) -> std::io::Result<OneShotOutput> {
    let timeout = s.timeout.max(Duration::from_millis(1));
    let max = if s.max_output == 0 { DEFAULT_MAX_OUTPUT } else { s.max_output };
    let deadline_ms = mlc_protocol::now_ms() + timeout.as_millis() as u64;

    let dress = |cmd: &mut Command| {
        cmd.args(&s.args);
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy();
            if (s.withhold_env)(&k) {
                cmd.env_remove(k.as_ref());
            }
        }
        for (k, v) in &s.env {
            cmd.env(k, v);
        }
        for (k, v) in tag_env_here(&s.owner, LifetimeKind::Bounded, Some(deadline_ms), Some(&s.signature)) {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    };
    #[cfg(target_os = "linux")]
    let (mut child, said) = {
        let jail = mlc_jail::Jail { cwd: s.cwd.clone(), ..s.jail.clone() };
        mlc_jail::spawn(|| {
            let mut cmd = Command::from(jail.command(&s.program)?);
            dress(&mut cmd);
            Ok::<_, std::io::Error>(cmd)
        })
        .await?
    };
    #[cfg(not(target_os = "linux"))]
    let mut child = {
        let mut cmd = Command::new(&s.program);
        dress(&mut cmd);
        cmd.current_dir(&s.cwd).process_group(0).spawn()?
    };
    let pid = child.id().unwrap_or(0);
    let mut guard = GroupGuard { pgid: pid, armed: pid > 1 };
    if pid > 0 {
        report_spawn(Spawned {
            pid,
            owner: s.owner.clone(),
            lifetime: LifetimeKind::Bounded,
            deadline_ms: Some(deadline_ms),
            signature: Some(s.signature.clone()),
        });
    }
    tracing::debug!(target: "mlc_claude_code", pid, program = %s.program.display(), cwd = %s.cwd.display(), "one-shot started");

    let mut stdout = child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout"))?;
    let mut stderr = child.stderr.take().ok_or_else(|| std::io::Error::other("no stderr"))?;
    let mut sink = match s.format {
        AnswerFormat::ClaudeStreamJson => {
            Sink::Claude(LineSplitter { pending: Vec::new(), overlong: false }, FinalAnswer::new(max))
        }
        AnswerFormat::Text => Sink::Text(ByteTail::new(max)),
    };
    let mut err_tail = ByteTail::new(STDERR_KEEP);
    #[cfg(target_os = "linux")]
    err_tail.push(&said);
    let (mut obuf, mut ebuf) = (vec![0u8; 16 * 1024], vec![0u8; 4 * 1024]);
    let (mut out_open, mut err_open) = (true, true);
    let mut status: Option<i32> = None;
    let mut timed_out = false;
    let deadline = tokio::time::sleep_until(Instant::now() + timeout);
    tokio::pin!(deadline);
    // Armed once the leader is gone: bounds how long the pipes may stay open.
    let drain = tokio::time::sleep(Duration::from_secs(365 * 24 * 3600));
    tokio::pin!(drain);

    while status.is_none() || out_open || err_open {
        tokio::select! {
            r = stdout.read(&mut obuf), if out_open => match r {
                Ok(0) | Err(_) => out_open = false,
                Ok(n) => sink.push(&obuf[..n]),
            },
            r = stderr.read(&mut ebuf), if err_open => match r {
                Ok(0) | Err(_) => err_open = false,
                Ok(n) => err_tail.push(&ebuf[..n]),
            },
            r = child.wait(), if status.is_none() => {
                status = Some(r.ok().and_then(|st| st.code()).unwrap_or(-1));
                // The leader is done: end whatever it left behind in its group.
                terminate_group(pid, s.kill_grace).await;
                drain.as_mut().reset(Instant::now() + DRAIN);
            }
            _ = &mut deadline, if !timed_out && status.is_none() => {
                timed_out = true;
                tracing::info!(target: "mlc_claude_code", pid, "one-shot timed out after {timeout:?}; ending its process group");
                terminate_group(pid, s.kill_grace).await;
                drain.as_mut().reset(Instant::now() + s.kill_grace + DRAIN);
            }
            _ = &mut drain => {
                tracing::warn!(target: "mlc_claude_code", pid, "one-shot pipes still open after its exit; giving up on them");
                break;
            }
        }
    }
    if group_alive(pid) {
        signal_group(pid, libc::SIGKILL);
    }
    guard.armed = false;
    drop(child);

    let (text, truncated, error) = sink.finish();
    let (stderr_tail, _) = err_tail.finish();
    Ok(OneShotOutput {
        text,
        exit_code: status.unwrap_or(-1),
        timed_out,
        truncated,
        error,
        stderr_tail: stderr_tail.trim().to_string(),
    })
}

/// A one-shot `claude -p` request.
#[derive(Clone, Debug)]
pub struct ClaudeOneShot {
    pub prompt: String,
    /// Where `claude` runs (inside `workdir`).
    pub cwd: PathBuf,
    /// The writable root of the Seatbelt confinement.
    pub workdir: PathBuf,
    pub timeout: Duration,
    pub owner: ProcOwner,
    /// `None` / `default` = the CLI's default model.
    pub model: Option<String>,
    /// 0 = [`DEFAULT_MAX_OUTPUT`].
    pub max_output: usize,
    pub kill_grace: Duration,
}

/// argv (excluding the program) of a one-shot `claude -p` run: user settings
/// only, hooks off, no bypass mode, no MCP servers (none of the workspace's),
/// no permission prompt tool (anything not pre-allowed is denied).
pub fn one_shot_args(prompt: &str, model: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-p".into(),
        prompt_arg(prompt),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
    ];
    if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty() && *m != "default") {
        a.push("--model".into());
        a.push(m.to_string());
    }
    a.extend(
        [
            "--setting-sources",
            "user",
            "--settings",
            &session_settings_json(),
            "--permission-mode",
            PERMISSION_MODE,
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--strict-mcp-config",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    a
}

fn claude_withheld(name: &str) -> bool { is_withheld_env(name) || name == "CLAUDECODE" || name.starts_with("MLC_AGENT") }

impl ClaudeCodeBackend {
    /// Run one self-contained prompt through `claude -p` and return only its
    /// final answer (see the module docs).
    pub async fn one_shot(&self, req: ClaudeOneShot) -> LlmResult<OneShotOutput> {
        let binary = self.binary().ok_or_else(|| {
            LlmError::Other("`claude` CLI not found (install Claude Code or set MLC_CLAUDE_BIN)".into())
        })?;
        if !binary.is_file() {
            return Err(LlmError::Transport(format!("failed to spawn {}: no such file", binary.display())));
        }
        if !req.cwd.is_dir() {
            return Err(LlmError::Other(format!("{} is not a directory", req.cwd.display())));
        }
        let args = one_shot_args(&req.prompt, req.model.as_deref());
        let mut deny_sockets = vec![mlc_protocol::paths::socket_path()];
        deny_sockets.extend(self.deny_sockets.iter().cloned());
        let sb = ClaudeSandbox {
            workdir: req.workdir.clone(),
            home: std::env::var_os("HOME").map(PathBuf::from),
            bridge_dir: None,
            deny_paths: if self.deny_paths.is_empty() { crate::sandbox::default_deny_paths() } else { self.deny_paths.clone() },
            deny_sockets,
            extra_write: vec![],
            read: vec![binary.clone()],
        };
        #[cfg(target_os = "linux")]
        let (program, args, jail, jail_env, watch) = {
            let (jail, env, watch) = crate::jail::jail(&sb, &req.cwd).map_err(|r| LlmError::Other(r.0))?;
            (binary.clone(), args.into_iter().map(OsString::from).collect(), jail, env, watch)
        };
        #[cfg(not(target_os = "linux"))]
        let (program, args): (PathBuf, Vec<OsString>) = if self.is_sandboxed() {
            if !Path::new(SANDBOX_EXEC).exists() {
                return Err(LlmError::Other(format!("{SANDBOX_EXEC} is not available (set MLC_CLAUDE_SANDBOX=0 to run claude unconfined)")));
            }
            let mut v: Vec<OsString> = vec!["-p".into(), claude_profile(&sb).into(), binary.clone().into()];
            v.extend(args.into_iter().map(OsString::from));
            (PathBuf::from(SANDBOX_EXEC), v)
        } else {
            (binary.clone(), args.into_iter().map(OsString::from).collect())
        };
        let mut env = vec![
            // The binary must not replace itself from inside the run.
            ("DISABLE_AUTOUPDATER".to_string(), "1".to_string()),
            ("NO_COLOR".to_string(), "1".to_string()),
        ];
        if let Some(dir) = binary.parent().filter(|d| d.is_absolute()) {
            env.push(("PATH".into(), path_with(dir)));
        }
        #[cfg(target_os = "linux")]
        env.extend(jail_env.into_iter().map(|(k, v)| (k.to_string(), v.to_string_lossy().into_owned())));
        let run = run_supervised(Supervised {
            program,
            args,
            cwd: req.cwd,
            env,
            withhold_env: claude_withheld,
            timeout: req.timeout,
            owner: req.owner,
            signature: "delegate claude".into(),
            format: AnswerFormat::ClaudeStreamJson,
            max_output: req.max_output,
            kill_grace: req.kill_grace,
            #[cfg(target_os = "linux")]
            jail,
        });
        #[cfg(target_os = "linux")]
        let out = tokio::select! {
            out = run => out,
            // Leaving `run` ends the group.
            () = watch.until_open() => return Err(LlmError::Other(crate::jail::COVERS_GONE.into())),
        };
        #[cfg(not(target_os = "linux"))]
        let out = run.await;
        out.map_err(|e| LlmError::Transport(format!("failed to spawn {}: {e}", binary.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn feed(a: &mut FinalAnswer, lines: &[Value]) {
        for l in lines {
            a.push_line(l.to_string().as_bytes());
        }
    }

    #[test]
    fn final_answer_drops_reasoning_and_tool_chatter() {
        let mut a = FinalAnswer::new(0);
        feed(&mut a, &[
            json!({"type":"system","subtype":"init","session_id":"s"}),
            json!({"type":"assistant","message":{"id":"m1","content":[{"type":"thinking","thinking":"SECRET-REASONING"},{"type":"text","text":"Let me look."},{"type":"tool_use","id":"t1","name":"Read","input":{}}]},"parent_tool_use_id":null}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"TOOL-OUTPUT"}]}}),
            json!({"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"The answer is 42."}]},"parent_tool_use_id":null}),
        ]);
        let (text, truncated, err) = FinalAnswer::finish(std::mem::replace(&mut a, FinalAnswer::new(0)));
        assert_eq!(text, "The answer is 42.");
        assert!(!truncated && err.is_none());

        // The `result` message wins when present.
        feed(&mut a, &[
            json!({"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"partial"}]},"parent_tool_use_id":null}),
            json!({"type":"result","subtype":"success","is_error":false,"result":"FINAL"}),
        ]);
        assert_eq!(a.finish().0, "FINAL");
    }

    #[test]
    fn final_answer_reports_errors_and_caps_the_tail() {
        let mut a = FinalAnswer::new(0);
        feed(&mut a, &[json!({"type":"result","subtype":"error_during_execution","is_error":true,"errors":["bad"]})]);
        let (_, _, err) = a.finish();
        assert_eq!(err.as_deref(), Some("bad"));

        let mut a = FinalAnswer::new(16);
        let long = format!("{}END", "x".repeat(100));
        feed(&mut a, &[json!({"type":"result","subtype":"success","result":long})]);
        let (text, truncated, _) = a.finish();
        assert!(truncated);
        assert!(text.ends_with("xxxxxxxxxxxxxEND"), "{text}");
        assert!(text.len() < 64, "{text}");
    }

    #[test]
    fn line_splitter_handles_chunks_and_overlong_lines() {
        let mut a = FinalAnswer::new(0);
        let mut s = LineSplitter { pending: Vec::new(), overlong: false };
        let line = json!({"type":"result","subtype":"success","result":"chunked"}).to_string() + "\n";
        let (x, y) = line.as_bytes().split_at(10);
        s.push(x, &mut a);
        s.push(y, &mut a);
        s.finish(&mut a);
        assert_eq!(a.finish().0, "chunked");
    }

    #[test]
    fn args_never_bypass_permissions() {
        let a = one_shot_args("-rf everything", Some("sonnet"));
        assert_eq!(a[0], "-p");
        assert_eq!(a[1], " -rf everything");
        assert!(a.windows(2).any(|w| w[0] == "--output-format" && w[1] == "stream-json"));
        assert!(a.contains(&"--verbose".to_string()));
        assert!(a.windows(2).any(|w| w[0] == "--model" && w[1] == "sonnet"));
        assert!(a.contains(&"--strict-mcp-config".to_string()));
        assert!(!a.iter().any(|x| x.contains("dangerously")));
        assert!(!one_shot_args("hi", Some("default")).contains(&"--model".to_string()));
    }
}
