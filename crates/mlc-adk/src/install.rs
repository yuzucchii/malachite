//! Installing the ADK runtime (gemini.md §9 "Install", G16).
//!
//! ADK is not bundled. `mlc adk install` (a person's command; agents cannot run it) creates `<data>/adk/venv` with
//! `uv` and installs the pinned `google-adk[mcp]` into it. This module builds that plan as argv lists
//! ([`install_plan`]) and runs one step supervised ([`run_step`]: own process group, sub-zero tag `bounded`,
//! reported, killed at its deadline). [`adk_status`] says what is installed without starting a process.

use crate::{adk_requirement, runner_hash, AdkPaths, RUNNER_SOURCE};
use mlc_protocol::subzero::{report_spawn, tag_env_here, LifetimeKind, ProcOwner, Spawned};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Explicit `uv` binary (tests point it at a fake script).
pub const UV_BIN_ENV: &str = "MLC_UV_BIN";

/// How long the whole install may take (sub-zero `bounded`, 10 minutes).
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);

/// The Python the venv is made with: ADK 2.x needs 3.11 or newer; `uv` fetches a managed 3.12 if none is found.
pub const PYTHON_REQUEST: &str = "3.12";

/// The line shown while the runtime is missing (provider state External, the UI's copy button).
pub const INSTALL_HINT: &str = "Install the ADK runtime: `mlc adk install`";

/// `uv`: [`UV_BIN_ENV`], then `PATH`, then `~/.local/bin/uv` (where agents-cli's installer puts it).
pub fn locate_uv() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(UV_BIN_ENV) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    if let Ok(p) = which::which("uv") {
        return Some(p);
    }
    let p = PathBuf::from(std::env::var_os("HOME")?).join(".local/bin/uv");
    p.is_file().then_some(p)
}

/// One command of the install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallStep {
    /// What it does, in plain words ("Create the ADK environment").
    pub what: String,
    /// The command: `argv[0]` is the program.
    pub argv: Vec<String>,
}

/// The whole install, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallPlan {
    pub venv: PathBuf,
    pub steps: Vec<InstallStep>,
    /// Bound for all steps together.
    pub timeout: Duration,
}

/// `uv venv --allow-existing --python 3.12 <venv>`, then `uv pip install --python <venv>/bin/python
/// google-adk[mcp]==<pin>`. Re-running it repairs or upgrades the venv in place.
pub fn install_plan(uv: &Path, paths: &AdkPaths) -> InstallPlan {
    let uv = uv.to_string_lossy().into_owned();
    let venv = paths.venv();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    InstallPlan {
        steps: vec![
            InstallStep {
                what: "Create the ADK environment".into(),
                argv: vec![uv.clone(), "venv".into(), "--allow-existing".into(), "--python".into(), PYTHON_REQUEST.into(), s(&venv)],
            },
            InstallStep {
                what: format!("Install {}", adk_requirement()),
                argv: vec![
                    uv,
                    "pip".into(),
                    "install".into(),
                    "--no-progress".into(),
                    "--python".into(),
                    s(&paths.python()),
                    adk_requirement(),
                ],
            },
        ],
        venv,
        timeout: INSTALL_TIMEOUT,
    }
}

/// What ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepOutput {
    pub success: bool,
    /// Exit code (None: killed by a signal or by the deadline).
    pub code: Option<i32>,
    pub timed_out: bool,
    /// The last 16 KiB of stdout and stderr together, for an error message.
    pub tail: String,
}

const TAIL_BYTES: usize = 16 * 1024;

/// Run one step under sub-zero discipline: its own process group, tagged `bounded` with a deadline for `owner`,
/// reported; the group is killed when `timeout` passes. stdin is closed. Environment: the caller's.
pub async fn run_step(step: &InstallStep, owner: &ProcOwner, timeout: Duration) -> std::io::Result<StepOutput> {
    let Some((prog, args)) = step.argv.split_first() else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty command"));
    };
    let deadline_ms = now_ms() + timeout.as_millis() as u64;
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
    for (k, v) in tag_env_here(owner, LifetimeKind::Bounded, Some(deadline_ms), Some("adk-install")) {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    let pid = child.id().unwrap_or(0);
    if pid > 0 {
        report_spawn(Spawned {
            pid,
            owner: owner.clone(),
            lifetime: LifetimeKind::Bounded,
            deadline_ms: Some(deadline_ms),
            signature: Some("adk-install".into()),
        });
    }
    // Also when this future is dropped (the install was cancelled): `kill_on_drop` reaches `uv` only, not its children.
    let group = GroupGuard(pid);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let read = read_tail(child.stdout.take(), &mut out);
    let read_err = read_tail(child.stderr.take(), &mut err);
    let (status, timed_out) = {
        let mut reads = std::pin::pin!(async { tokio::join!(read, read_err) });
        let run = async {
            // The step ends when its program does; a process it left behind may hold the pipes open for longer.
            let status = tokio::select! {
                s = child.wait() => s,
                _ = &mut reads => return child.wait().await,
            };
            let _ = tokio::time::timeout(PIPE_GRACE, &mut reads).await;
            status
        };
        match tokio::time::timeout(timeout, run).await {
            Ok(status) => (Some(status?), false),
            Err(_) => (None, true),
        }
    };
    drop(group);
    if timed_out {
        let _ = child.wait().await;
    }
    out.append(&mut err);
    Ok(StepOutput {
        success: status.is_some_and(|s| s.success()),
        code: status.and_then(|s| s.code()),
        timed_out,
        tail: tail(&out),
    })
}

/// How long the output of a finished step is still waited for.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// Kills the process group of a step when it goes out of scope.
struct GroupGuard(u32);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if self.0 > 1 {
            // SAFETY: killpg(2) on the group we created for this child.
            unsafe { libc::killpg(self.0 as libc::pid_t, libc::SIGKILL) };
        }
    }
}

/// Reads to the end and keeps the last [`TAIL_BYTES`] or a little more.
async fn read_tail(from: Option<impl AsyncRead + Unpin>, into: &mut Vec<u8>) {
    let Some(mut from) = from else { return };
    let mut chunk = [0u8; 8 * 1024];
    while let Ok(n @ 1..) = from.read(&mut chunk).await {
        into.extend_from_slice(&chunk[..n]);
        if into.len() > 2 * TAIL_BYTES {
            into.drain(..into.len() - TAIL_BYTES);
        }
    }
}

fn tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(TAIL_BYTES);
    String::from_utf8_lossy(&bytes[start..]).trim().to_string()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// What is installed (no process is started: the ADK version is read from the venv's `dist-info`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdkStatus {
    pub venv: PathBuf,
    /// `<venv>/bin/python` exists.
    pub python: bool,
    /// Version of the `google-adk` distribution in the venv.
    pub adk_version: Option<String>,
    /// Hash of the runner this build carries.
    pub runner_hash: String,
    /// The runner written under `<data>/adk/runner/` is this build's (it is rewritten at the next agent start).
    pub runner_current: bool,
}

impl AdkStatus {
    /// Python and ADK are there.
    pub fn installed(&self) -> bool { self.python && self.adk_version.is_some() }

    /// The provider's External line while not installed ([`INSTALL_HINT`]).
    pub fn missing_line(&self) -> Option<&'static str> { (!self.installed()).then_some(INSTALL_HINT) }
}

/// The runtime's state under `paths`.
pub fn adk_status(paths: &AdkPaths) -> AdkStatus {
    let venv = paths.venv();
    AdkStatus {
        python: paths.python().exists(),
        adk_version: installed_adk_version(&venv),
        runner_hash: runner_hash(),
        runner_current: std::fs::read(paths.runner()).is_ok_and(|b| b == RUNNER_SOURCE.as_bytes()),
        venv,
    }
}

/// `<venv>/lib/python3.*/site-packages/google_adk-<version>.dist-info`.
fn installed_adk_version(venv: &Path) -> Option<String> {
    let lib = std::fs::read_dir(venv.join("lib")).ok()?;
    for py in lib.flatten() {
        if !py.file_name().to_string_lossy().starts_with("python") {
            continue;
        }
        let Ok(site) = std::fs::read_dir(py.path().join("site-packages")) else { continue };
        for e in site.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(v) = name.strip_prefix("google_adk-").and_then(|r| r.strip_suffix(".dist-info")) {
                return Some(v.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_makes_the_venv_then_installs_the_pinned_adk() {
        let paths = AdkPaths::from_data_dir(Path::new("/d"));
        let plan = install_plan(Path::new("/bin/uv"), &paths);
        assert_eq!(plan.venv, PathBuf::from("/d/adk/venv"));
        assert_eq!(plan.timeout, Duration::from_secs(600));
        let argv: Vec<Vec<String>> = plan.steps.iter().map(|s| s.argv.clone()).collect();
        assert_eq!(argv, vec![
            vec!["/bin/uv", "venv", "--allow-existing", "--python", "3.12", "/d/adk/venv"],
            vec!["/bin/uv", "pip", "install", "--no-progress", "--python", "/d/adk/venv/bin/python", "google-adk[mcp]==2.11.0"],
        ]
        .into_iter()
        .map(|v| v.into_iter().map(String::from).collect::<Vec<_>>())
        .collect::<Vec<_>>());
    }

    fn step(script: &str) -> InstallStep {
        InstallStep { what: "test".into(), argv: vec!["/bin/sh".into(), "-c".into(), script.into()] }
    }

    fn group_lives(pgid: &str) -> bool {
        let out = std::process::Command::new("ps").args(["-eo", "pgid=,stat="]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().any(|l| {
            let mut w = l.split_whitespace();
            w.next() == Some(pgid) && w.next().is_some_and(|s| !s.starts_with('Z'))
        })
    }

    async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(std::time::Instant::now() < end, "{what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn a_step_ends_with_its_program_and_keeps_only_the_end_of_its_output() {
        let owner = ProcOwner::Other("test".into());
        let long = step("head -c 3000000 /dev/zero | tr '\\0' x; echo; echo the end; sleep 300 & exit 3");
        let r = tokio::time::timeout(Duration::from_secs(20), run_step(&long, &owner, Duration::from_secs(60))).await.unwrap().unwrap();
        assert_eq!((r.success, r.code, r.timed_out), (false, Some(3), false));
        assert!(r.tail.ends_with("the end") && r.tail.len() <= TAIL_BYTES, "{} bytes", r.tail.len());

        let r = run_step(&step("echo so far; sleep 300 & sleep 300"), &owner, Duration::from_millis(700)).await.unwrap();
        assert_eq!((r.success, r.code, r.timed_out), (false, None, true));
        assert_eq!(r.tail, "so far");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_step_leaves_no_process_behind() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        let s = step(&format!("echo $$ > '{}'; sleep 300 & sleep 300", file.display()));
        let run = tokio::spawn(async move { run_step(&s, &ProcOwner::Other("test".into()), Duration::from_secs(60)).await.map(|_| ()) });
        let mut pgid = String::new();
        wait_until("the step started", || {
            pgid = std::fs::read_to_string(&file).unwrap_or_default().trim().to_string();
            !pgid.is_empty()
        })
        .await;
        run.abort();
        let _ = run.await;
        wait_until("its group is gone", || !group_lives(&pgid)).await;
    }

    #[test]
    fn status_reads_the_version_from_dist_info() {
        let dir = tempfile::tempdir().unwrap();
        let paths = AdkPaths::from_data_dir(dir.path());
        let st = adk_status(&paths);
        assert!(!st.installed());
        assert_eq!(st.missing_line(), Some(INSTALL_HINT));
        assert!(!st.runner_current);
        std::fs::create_dir_all(paths.venv().join("bin")).unwrap();
        std::fs::write(paths.python(), "").unwrap();
        std::fs::create_dir_all(paths.venv().join("lib/python3.12/site-packages/google_adk-2.11.0.dist-info")).unwrap();
        crate::ensure_runner(&paths).unwrap();
        let st = adk_status(&paths);
        assert!(st.installed() && st.runner_current);
        assert_eq!(st.adk_version.as_deref(), Some("2.11.0"));
        assert_eq!(st.missing_line(), None);
    }

    #[tokio::test]
    async fn a_step_runs_tagged_in_its_own_group_and_is_killed_at_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("env.txt");
        let step = InstallStep {
            what: "probe".into(),
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("printf '%s\\n' \"$MLC_SZ_LIFETIME\" \"$MLC_SZ_SIG\" \"$(ps -o pgid= -p $$ | tr -d ' ')\" \"$$\" > {}; echo done", out.display()),
            ],
        };
        let r = run_step(&step, &ProcOwner::Cli, Duration::from_secs(10)).await.unwrap();
        assert!(r.success, "{r:?}");
        assert_eq!(r.tail, "done");
        let env = std::fs::read_to_string(&out).unwrap();
        let l: Vec<&str> = env.lines().collect();
        assert_eq!(&l[..2], &["bounded", "adk-install"]);
        assert_eq!(l[2], l[3], "the step leads its own process group");

        let slow = InstallStep { what: "slow".into(), argv: vec!["/bin/sleep".into(), "30".into()] };
        let r = run_step(&slow, &ProcOwner::Cli, Duration::from_millis(200)).await.unwrap();
        assert!(r.timed_out && !r.success);
    }
}
