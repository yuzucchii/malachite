//! Child processes: each in its own process group, tagged and reported for sub-zero, and killed with its guard.
use std::path::Path;
use std::process::Stdio;

use mlc_protocol::subzero::{LifetimeKind, ProcOwner, Spawned, report_spawn, tag_env_here};
use tokio::process::{Child, Command};

pub(crate) struct Process {
    pub child: Child,
    pgid: i32,
    reaped: bool,
}

impl Process {
    /// `deadline` of `None` is a process that lives as long as it is used.
    pub fn spawn(program: &Path, args: &[&str], signature: &str, deadline: Option<std::time::Duration>) -> std::io::Result<Self> {
        let lifetime = if deadline.is_some() { LifetimeKind::Bounded } else { LifetimeKind::Unbounded };
        let deadline_ms = deadline.map(|d| mlc_protocol::now_ms() + d.as_millis() as u64);
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .envs(tag_env_here(&ProcOwner::Ui, lifetime, deadline_ms, Some(signature)))
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().unwrap_or(0);
        report_spawn(Spawned { pid, owner: ProcOwner::Ui, lifetime, deadline_ms, signature: Some(signature.to_owned()) });
        Ok(Self { child, pgid: pid as i32, reaped: false })
    }

    fn signal(&self, signal: i32) {
        if self.pgid > 1 && !self.reaped {
            // SAFETY: the group of a child this value started and has not reaped, so the id is still its own.
            unsafe { libc::killpg(self.pgid, signal) };
        }
    }

    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await;
        self.reaped |= status.is_ok();
        status
    }

    /// SIGTERM, then SIGKILL if it has not gone in two seconds; returns when it is reaped.
    pub async fn stop(mut self) {
        self.signal(libc::SIGTERM);
        if tokio::time::timeout(std::time::Duration::from_secs(2), self.wait()).await.is_err() {
            self.signal(libc::SIGKILL);
            if let Err(e) = self.wait().await {
                tracing::warn!("could not reap process {}: {e}", self.pgid);
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
    }
}
