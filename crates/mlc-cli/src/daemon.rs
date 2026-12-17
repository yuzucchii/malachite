//! Locating, starting and stopping `mlcd`.

use anyhow::{Context, Result, bail};
use mlc_client::{Client, ClientError};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Env override for the daemon binary.
pub const MLCD_BIN_ENV: &str = "MLCD_BIN";
/// How long `start` waits for the socket to answer `Hello`.
pub const START_TIMEOUT: Duration = Duration::from_secs(20);
/// After our `mlcd` exited, keep polling the socket this long (another
/// concurrently started daemon may be the one that wins the data-dir lock).
const EXITED_GRACE: Duration = Duration::from_secs(3);

pub const CLIENT_NAME: &str = "mlc-cli";

/// `$MLCD_BIN`, then `mlcd` next to the current executable, then `$PATH`.
pub fn find_mlcd() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(MLCD_BIN_ENV) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let exe = exe.canonicalize().unwrap_or(exe);
        if let Some(dir) = exe.parent() {
            let cand = dir.join("mlcd");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join("mlcd"))
        .find(|p| is_executable(p))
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

/// Start `mlcd` detached (new session, output appended to `paths::log_path()`)
/// and wait until its socket answers. Returns the connected client and pid.
pub async fn start_detached(socket: &Path, pass_socket: bool) -> Result<(Client, u32)> {
    let bin = find_mlcd()
        .context("cannot find the `mlcd` binary (looked next to `mlc`, in $MLCD_BIN and $PATH)")?;
    let log = paths::log_path();
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    if let Some(dir) = socket.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("opening log {}", log.display()))?;
    let err = out.try_clone()?;
    let mut cmd = Command::new(&bin);
    cmd.args(daemon_args(socket, pass_socket))
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning {}", bin.display()))?;
    let pid = child.id();
    let deadline = Instant::now() + START_TIMEOUT;
    let mut exited: Option<(std::process::ExitStatus, Instant)> = None;
    loop {
        if let Some(c) = try_connect(socket).await? {
            // Dropping a std Child neither kills nor waits: the daemon outlives us.
            drop(child);
            return Ok((c, pid));
        }
        if exited.is_none()
            && let Some(status) = child.try_wait()?
        {
            exited = Some((status, Instant::now()));
        }
        // Our mlcd may have exited because another one (started concurrently
        // by another `mlc`) holds the data-dir lock: give that one a moment
        // to come up before reporting the failure.
        if let Some((status, at)) = exited
            && at.elapsed() > EXITED_GRACE
        {
            bail!(
                "mlcd exited during startup ({status}); last log lines:\n{}",
                log_tail(&log, 15)
            );
        }
        if Instant::now() > deadline {
            bail!(
                "mlcd (pid {pid}) did not answer on {} within {}s; see {}",
                socket.display(),
                START_TIMEOUT.as_secs(),
                log.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Replace this process with `mlcd` running in the foreground.
pub fn exec_foreground(socket: &Path, pass_socket: bool) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let bin = find_mlcd()
        .context("cannot find the `mlcd` binary (looked next to `mlc`, in $MLCD_BIN and $PATH)")?;
    let err = Command::new(&bin)
        .args(daemon_args(socket, pass_socket))
        .exec();
    Err(err).with_context(|| format!("exec {}", bin.display()))
}

/// Ask the daemon to shut down and wait until the socket stops answering.
/// Returns false if no daemon was running.
pub async fn stop(socket: &Path) -> Result<bool> {
    let Some(client) = try_connect(socket).await? else {
        return Ok(false);
    };
    match client.call(Request::Shutdown).await {
        Ok(_) | Err(ClientError::Closed) => {}
        Err(e) => return Err(e.into()),
    }
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if try_connect(socket).await?.is_none() {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!(
        "mlcd is still answering on {} after Shutdown",
        socket.display()
    )
}

/// Last `n` lines of a file (empty string if unreadable).
pub fn log_tail(path: &Path, n: usize) -> String {
    let Ok(s) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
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
}
