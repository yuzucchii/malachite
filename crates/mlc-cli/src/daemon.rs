//! Locating binaries, and getting `mlcd` up through sub-zero.
//!
//! `mlc` never spawns `mlcd` itself any more: `mlcd` is one of sub-zero's bash
//! daemons (`$MLC_HOME/daemons/mlcd.bash`). To start it, the CLI asks sub-zero to
//! enable (or restart) that daemon and waits for the socket. Only
//! `mlc daemon --foreground --unsupervised` (or `MLC_SUBZERO=inproc` in tests)
//! still execs `mlcd` directly, for debugging.

use anyhow::{Context, Result, bail};
use mlc_client::subzero::SzClient;
use mlc_client::{Client, ClientError};
use mlc_protocol::subzero::{DaemonInfo, ProcKey, SzRequest, SzResponse};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Env override for the daemon binary.
pub const MLCD_BIN_ENV: &str = "MLCD_BIN";
/// Env override for the sub-zero binary.
pub const SUBZERO_BIN_ENV: &str = "SUBZERO_BIN";
/// Name of mlcd's sub-zero daemon (`daemons/mlcd.bash`).
pub const MLCD_DAEMON: &str = "mlcd";
/// How long we wait for mlcd's socket after asking sub-zero to start it.
pub const START_TIMEOUT: Duration = Duration::from_secs(20);
/// How long `require` waits for sub-zero's socket (launchd or systemd may still be starting it).
pub const SUBZERO_WAIT: Duration = Duration::from_secs(5);
/// Deadline of one-shot requests.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);

pub const CLIENT_NAME: &str = "mlc-cli";

/// `$<env>`, then `<name>` next to the current executable, then `$PATH`.
pub fn find_bin(name: &str, env: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(env) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let exe = exe.canonicalize().unwrap_or(exe);
        if let Some(dir) = exe.parent() {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
}

/// `$MLCD_BIN`, then `mlcd` next to the current executable, then `$PATH`.
pub fn find_mlcd() -> Option<PathBuf> {
    find_bin("mlcd", MLCD_BIN_ENV)
}

/// `$SUBZERO_BIN`, then `subzero` next to the current executable, then `$PATH`.
pub fn find_subzero() -> Option<PathBuf> {
    find_bin("subzero", SUBZERO_BIN_ENV)
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Connect to a running daemon; `None` if nothing answers.
pub async fn try_connect(socket: &Path) -> Result<Option<Client>> {
    match Client::connect(socket, CLIENT_NAME).await {
        Ok(c) => Ok(Some(c)),
        Err(ClientError::Connect { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Daemon version reported by a second `Hello` (best effort).
pub async fn daemon_version(client: &Client) -> Option<String> {
    match client
        .call(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
            client: CLIENT_NAME.into(),
            build: Some(mlc_protocol::build::current("mlc")),
        })
        .await
    {
        Ok(Response::Hello { daemon_version, .. }) => Some(daemon_version),
        _ => None,
    }
}

fn daemon_args(socket: &Path, pass_socket: bool) -> Vec<String> {
    if pass_socket {
        vec!["--socket".into(), socket.display().to_string()]
    } else {
        vec![]
    }
}

/// One sub-zero request with the one-shot deadline.
pub async fn sz_call(sz: &SzClient, request: SzRequest) -> Result<SzResponse> {
    let what = sz_op(&request);
    match tokio::time::timeout(CALL_TIMEOUT, sz.call(request)).await {
        Ok(r) => r.with_context(|| format!("sub-zero {what}")),
        Err(_) => bail!(
            "sub-zero did not answer {what} within {}s",
            CALL_TIMEOUT.as_secs()
        ),
    }
}

fn sz_op(r: &SzRequest) -> String {
    serde_json::to_value(r)
        .ok()
        .and_then(|v| v.get("op").and_then(|o| o.as_str()).map(str::to_string))
        .unwrap_or_else(|| "request".into())
}

/// sub-zero's view of a daemon (None when there is no such script).
pub async fn find_daemon(sz: &SzClient, name: &str) -> Result<Option<DaemonInfo>> {
    match sz_call(sz, SzRequest::ListDaemons).await? {
        SzResponse::Daemons(v) => Ok(v.into_iter().find(|d| d.name == name)),
        other => bail!("unexpected sub-zero answer to list_daemons: {other:?}"),
    }
}

/// What [`ensure_mlcd`] had to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MlcdStart {
    /// It was already answering.
    AlreadyRunning,
    /// The daemon was disabled; sub-zero enabled (and started) it.
    Enabled,
    /// The daemon was enabled but not running; sub-zero restarted it.
    Restarted,
    /// sub-zero reported it running; we waited for its socket.
    Waited,
}

impl MlcdStart {
    pub fn started(self) -> bool {
        !matches!(self, MlcdStart::AlreadyRunning)
    }
    pub fn describe(self) -> &'static str {
        match self {
            MlcdStart::AlreadyRunning => "already running",
            MlcdStart::Enabled => "enabled and started by sub-zero",
            MlcdStart::Restarted => "restarted by sub-zero",
            MlcdStart::Waited => "started by sub-zero",
        }
    }
}

/// Make sure mlcd answers on `socket`: ask sub-zero to enable the `mlcd`
/// daemon if it isn't, to restart it if it is enabled but not running, then
/// wait for the socket.
pub async fn ensure_mlcd(sz: &SzClient, socket: &Path) -> Result<(Client, MlcdStart)> {
    if let Some(c) = try_connect(socket).await? {
        return Ok((c, MlcdStart::AlreadyRunning));
    }
    let how = match find_daemon(sz, MLCD_DAEMON).await? {
        None => bail!(
            "sub-zero has no `{MLCD_DAEMON}` daemon (expected {}); reinstall with `mlc subzero install`",
            tilde_path(&paths::daemons_dir().join("mlcd.bash"))
        ),
        Some(d) if !d.enabled => {
            sz_call(
                sz,
                SzRequest::EnableDaemon {
                    name: MLCD_DAEMON.into(),
                },
            )
            .await?;
            MlcdStart::Enabled
        }
        Some(d) if d.running.is_none() => {
            sz_call(
                sz,
                SzRequest::RestartDaemon {
                    name: MLCD_DAEMON.into(),
                },
            )
            .await?;
            MlcdStart::Restarted
        }
        Some(_) => MlcdStart::Waited,
    };
    let c = wait_for_socket(socket, START_TIMEOUT).await?;
    Ok((c, how))
}

/// Ask sub-zero to restart mlcd (enabling it first if needed) and wait until
/// the new instance answers.
pub async fn restart_mlcd(sz: &SzClient, socket: &Path) -> Result<Client> {
    let old: Option<ProcKey> = match find_daemon(sz, MLCD_DAEMON).await? {
        None => {
            bail!("sub-zero has no `{MLCD_DAEMON}` daemon; reinstall with `mlc subzero install`")
        }
        Some(d) if !d.enabled => {
            sz_call(
                sz,
                SzRequest::EnableDaemon {
                    name: MLCD_DAEMON.into(),
                },
            )
            .await?;
            return wait_for_socket(socket, START_TIMEOUT).await;
        }
        Some(d) => d.running,
    };
    sz_call(
        sz,
        SzRequest::RestartDaemon {
            name: MLCD_DAEMON.into(),
        },
    )
    .await?;
    // Wait until sub-zero reports a different mlcd process, so we don't
    // connect to the old one on its way out.
    if old.is_some() {
        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            match find_daemon(sz, MLCD_DAEMON).await? {
                Some(d) if d.running.is_some() && d.running != old => break,
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }
    wait_for_socket(socket, START_TIMEOUT).await
}

/// Stop mlcd by disabling its sub-zero daemon, then wait for the socket to go
/// quiet. Returns false if nothing was answering.
pub async fn stop_mlcd(sz: &SzClient, socket: &Path) -> Result<bool> {
    let was_running = try_connect(socket).await?.is_some();
    if find_daemon(sz, MLCD_DAEMON)
        .await?
        .is_some_and(|d| d.enabled)
    {
        sz_call(
            sz,
            SzRequest::DisableDaemon {
                name: MLCD_DAEMON.into(),
            },
        )
        .await?;
    }
    if !was_running {
        return Ok(false);
    }
    if wait_until_quiet(socket, Duration::from_secs(10)).await? {
        return Ok(true);
    }
    // Still answering (an unsupervised debug instance?): ask it directly.
    if let Some(c) = try_connect(socket).await? {
        match c.call(Request::Shutdown).await {
            Ok(_) | Err(ClientError::Closed) => {}
            Err(e) => return Err(e.into()),
        }
    }
    if wait_until_quiet(socket, Duration::from_secs(10)).await? {
        return Ok(true);
    }
    bail!(
        "mlcd is still answering on {} after being disabled",
        socket.display()
    )
}

async fn wait_until_quiet(socket: &Path, max: Duration) -> Result<bool> {
    let deadline = Instant::now() + max;
    while Instant::now() < deadline {
        if try_connect(socket).await?.is_none() {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(false)
}

/// Poll `socket` until a daemon answers `Hello`.
pub async fn wait_for_socket(socket: &Path, max: Duration) -> Result<Client> {
    let deadline = Instant::now() + max;
    loop {
        if let Some(c) = try_connect(socket).await? {
            return Ok(c);
        }
        if Instant::now() > deadline {
            let log = paths::log_path();
            let tail = log_tail(&log, 15);
            bail!(
                "mlcd did not answer on {} within {}s (check `mlc sz daemons` and {}){}",
                socket.display(),
                max.as_secs(),
                log.display(),
                if tail.is_empty() {
                    String::new()
                } else {
                    format!("; last log lines:\n{tail}")
                }
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Replace this process with `mlcd` running in the foreground (debugging only;
/// the caller checks `--unsupervised` / inproc mode).
pub fn exec_foreground(socket: &Path, pass_socket: bool) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let bin = find_mlcd()
        .context("cannot find the `mlcd` binary (looked next to `mlc`, in $MLCD_BIN and $PATH)")?;
    let err = Command::new(&bin)
        .args(daemon_args(socket, pass_socket))
        .exec();
    Err(err).with_context(|| format!("exec {}", bin.display()))
}

/// Last `n` lines of a file (empty string if unreadable).
pub fn log_tail(path: &Path, n: usize) -> String {
    let Ok(s) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn tilde_path(p: &Path) -> String {
    crate::format::tilde(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_and_tail() {
        assert!(daemon_args(Path::new("/s"), false).is_empty());
        assert_eq!(
            daemon_args(Path::new("/s"), true),
            vec!["--socket".to_string(), "/s".to_string()]
        );
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("log");
        std::fs::write(&p, "a\nb\nc\n").unwrap();
        assert_eq!(log_tail(&p, 2), "b\nc");
        assert_eq!(log_tail(&dir.path().join("missing"), 2), "");
    }

    #[test]
    fn op_names() {
        assert_eq!(sz_op(&SzRequest::ListDaemons), "list_daemons");
        assert_eq!(
            sz_op(&SzRequest::EnableDaemon { name: "x".into() }),
            "enable_daemon"
        );
    }

    #[test]
    fn mlcd_start_wording() {
        assert!(!MlcdStart::AlreadyRunning.started());
        assert!(MlcdStart::Enabled.started());
        assert!(MlcdStart::Restarted.describe().contains("sub-zero"));
    }
}
