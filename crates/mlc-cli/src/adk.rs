//! `mlc adk install|status`: Google's ADK runtime for `hosted:google-adk` agents (docs/specs/gemini.md §9, G16).
//! **Owner: package P7.**
//!
//! ADK is not bundled. `install` creates `<data>/adk/venv` with `uv` and installs `google-adk[mcp]` at the pinned
//! version into it; each `uv` run is a `Bounded` process (10 minutes) in its own process group, tagged and
//! reported for sub-zero. It is a person's command: it refuses to run inside an agent (`MLC_AGENT_ID` set).
//! `status` prints the venv, the installed ADK version, the runner script mlcd wrote (`<data>/adk/runner/`) with its
//! hash, `uv`, and the Google sign-in lines when mlcd is running. Neither needs mlcd or sub-zero to be up.

use crate::commands::Ctx;
use crate::format::tilde;
use crate::lifetime::{self, Kind};
use crate::style::*;
use crate::{out_json, outln};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mlc_protocol::providers::{GOOGLE_ADK, GOOGLE_CLOUD};
use mlc_protocol::subzero::{LifetimeKind, ProcOwner, Spawned, report_spawn, tag_env_here};
use mlc_protocol::{ProviderId, now_ms, paths};
use serde::Serialize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// The ADK version `mlc adk install` installs. Keep equal to `mlc_adk`'s pin (docs/specs/gemini.md §9).
pub const ADK_PIN: &str = "2.11.0";
/// The Python the venv is made with (ADK needs 3.10 or later; macOS's own `python3` is 3.9). `uv` downloads it
/// when the Mac has none.
pub const ADK_PYTHON: &str = "3.12";
/// The runner script's file name under `<data>/adk/runner/` (written by mlcd, `mlc_adk`).
pub const RUNNER_FILE: &str = "malachite_adk_runner.py";
/// Each `uv` run must end within this.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long `status` waits for mlcd's provider list.
const SIGNIN_TIMEOUT: Duration = Duration::from_secs(5);
/// What the provider row and `status` say while the venv is missing (the same line as the daemon's).
pub const INSTALL_HINT: &str = "Install the ADK runtime: `mlc adk install`";

#[derive(Subcommand, Debug)]
pub enum AdkCmd {
    /// Install Google's ADK (pinned version) into Malachite's data dir with uv, for agents on hosted:google-adk.
    ///
    /// A person's command: agents cannot run it. Needs `uv` (brew install uv).
    Install {
        /// Install the pinned ADK again even when it is already there.
        #[arg(long)]
        reinstall: bool,
    },
    /// The ADK runtime: its venv, ADK version, the runner script mlcd wrote, uv and the Google sign-in.
    Status,
}

/// How long each subcommand may run: two `uv` steps of at most 10 minutes each, plus headroom.
pub fn kind(cmd: &AdkCmd) -> Kind {
    match cmd {
        AdkCmd::Install { .. } => Kind::OneShot(STEP_TIMEOUT * 2 + Duration::from_secs(60)),
        AdkCmd::Status => Kind::OneShot(lifetime::one_shot_deadline()),
    }
}

pub async fn run(ctx: &Ctx, cmd: AdkCmd) -> Result<i32> {
    let layout = Layout::new(paths::data_dir());
    match cmd {
        AdkCmd::Install { reinstall } => install(ctx, &layout, reinstall).await,
        AdkCmd::Status => status(ctx, &layout).await,
    }
}

// ───────────────────────────── layout ─────────────────────────────

/// Where the ADK runtime lives under the data dir.
#[derive(Clone, Debug)]
pub struct Layout {
    /// `<data>/adk`
    pub dir: PathBuf,
}

impl Layout {
    pub fn new(data_dir: PathBuf) -> Self { Layout { dir: data_dir.join("adk") } }
    pub fn venv(&self) -> PathBuf { self.dir.join("venv") }
    pub fn python(&self) -> PathBuf { self.venv().join("bin").join("python") }
    pub fn runner(&self) -> PathBuf { self.dir.join("runner").join(RUNNER_FILE) }
    pub fn installed(&self) -> bool { self.python().exists() }

    /// The installed `google-adk` version, from its `.dist-info` directory (no Python is run).
    pub fn adk_version(&self) -> Option<String> {
        let lib = std::fs::read_dir(self.venv().join("lib")).ok()?;
        let mut found: Vec<String> = Vec::new();
        for py in lib.flatten() {
            let Ok(site) = std::fs::read_dir(py.path().join("site-packages")) else { continue };
            for e in site.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some(v) = name.strip_prefix("google_adk-").and_then(|r| r.strip_suffix(".dist-info"))
                    && !v.is_empty()
                {
                    found.push(v.to_string());
                }
            }
        }
        found.sort();
        found.pop()
    }

    /// The first 12 hex digits of the runner script's SHA-256, when mlcd has written it.
    pub fn runner_hash(&self) -> Option<String> {
        let bytes = std::fs::read(self.runner()).ok()?;
        Some(mlc_release::verify::sha256_hex(&bytes)[..12].to_string())
    }
}

// ───────────────────────────── install ─────────────────────────────

/// One `uv` run of the install plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Step {
    /// What the step does, in plain words.
    pub label: &'static str,
    /// Full argv, `uv` first.
    pub argv: Vec<OsString>,
}

/// The install plan: make the venv (unless it is there), then install `google-adk[mcp]==ADK_PIN` into it.
pub fn install_plan(uv: &Path, layout: &Layout, reinstall: bool) -> Vec<Step> {
    let mut steps = Vec::new();
    if !layout.installed() {
        steps.push(Step {
            label: "create the venv",
            argv: vec![
                uv.into(),
                "venv".into(),
                "--python".into(),
                ADK_PYTHON.into(),
                layout.venv().into(),
            ],
        });
    }
    let mut argv: Vec<OsString> = vec![uv.into(), "pip".into(), "install".into(), "--python".into(), layout.python().into()];
    if reinstall {
        argv.push("--reinstall".into());
    }
    argv.push(format!("google-adk[mcp]=={ADK_PIN}").into());
    steps.push(Step { label: "install google-adk", argv });
    steps
}

/// `uv` on PATH, then where its installers put it (a GUI or launchd PATH is short).
pub fn find_uv() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let exec = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    // Not under a test MLC_HOME: a test sees only the uv it put on PATH.
    if std::env::var_os("MLC_HOME").is_none() {
        dirs.push("/opt/homebrew/bin".into());
        dirs.push("/usr/local/bin".into());
    }
    dirs.into_iter().map(|d| d.join("uv")).find(|p| exec(p))
}

/// Inside an agent (its `claude` process or the ADK runner sets `MLC_AGENT_ID`).
pub(crate) fn in_agent() -> bool { std::env::var_os("MLC_AGENT_ID").is_some_and(|v| !v.is_empty()) }

#[derive(Serialize)]
struct StepRun {
    label: &'static str,
    argv: Vec<String>,
    code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tail: Option<String>,
}

async fn install(ctx: &Ctx, layout: &Layout, reinstall: bool) -> Result<i32> {
    if in_agent() {
        eprintln!(
            "{} `mlc adk install` is for a person to run, not an agent. Ask the person to run it.",
            red("error:")
        );
        return Ok(2);
    }
    let Some(uv) = find_uv() else {
        eprintln!(
            "{} uv is not installed. Install it with `brew install uv` (or see https://docs.astral.sh/uv/), then run `mlc adk install` again.",
            red("error:")
        );
        return Ok(1);
    };
    std::fs::create_dir_all(&layout.dir).with_context(|| format!("cannot create {}", layout.dir.display()))?;
    let steps = install_plan(&uv, layout, reinstall);
    let mut runs = Vec::new();
    for step in &steps {
        if !ctx.json {
            eprintln!("{}", dim(&format!("{}: {}", step.label, show_argv(&step.argv))));
        }
        let r = run_step(step, ctx.json).await;
        let (code, tail) = match r {
            Ok(o) => (o.code, o.tail),
            Err(e) => {
                if ctx.json {
                    out_json(&serde_json::json!({ "ok": false, "error": e.to_string(), "steps": runs }));
                } else {
                    eprintln!("{} {e}", red("error:"));
                }
                return Ok(1);
            }
        };
        let ok = code == Some(0);
        runs.push(StepRun {
            label: step.label,
            argv: step.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect(),
            code,
            output_tail: tail.filter(|_| !ok),
        });
        if !ok {
            let what = match code {
                Some(c) => format!("exit code {c}"),
                None => "a signal".to_string(),
            };
            if ctx.json {
                out_json(&serde_json::json!({
                    "ok": false,
                    "error": format!("uv could not {} ({what})", step.label),
                    "steps": runs,
                }));
            } else {
                eprintln!("{} uv could not {} ({what}). Its output is above.", red("error:"), step.label);
            }
            return Ok(1);
        }
    }
    let version = layout.adk_version();
    if ctx.json {
        out_json(&serde_json::json!({
            "ok": layout.installed(),
            "venv": layout.venv(),
            "adk_version": version,
            "pinned": ADK_PIN,
            "steps": runs,
        }));
    } else if layout.installed() {
        outln(&format!(
            "{} ADK {} in {}",
            green("installed"),
            version.as_deref().unwrap_or(ADK_PIN),
            tilde(&layout.venv())
        ));
        outln(&dim("Agents on hosted:google-adk start once you are signed in to Google: `mlc adk status`."));
    } else {
        eprintln!("{} uv finished but {} is missing.", red("error:"), tilde(&layout.python()));
        return Ok(1);
    }
    Ok(if layout.installed() { 0 } else { 1 })
}

fn show_argv(argv: &[OsString]) -> String {
    argv.iter()
        .enumerate()
        .map(|(i, a)| {
            let s = a.to_string_lossy();
            if i == 0 { Path::new(&*s).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(s.into_owned()) } else { tilde(Path::new(&*s)) }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

struct StepOut {
    code: Option<i32>,
    /// The last 16 KiB of what it printed (only captured with `--json`).
    tail: Option<String>,
}

/// Run one step: own process group, tagged `Bounded` with a 10-minute deadline, reported for sub-zero, stopped
/// (whole group) on timeout or Ctrl-C. Output goes to the terminal, or is captured with `--json`.
async fn run_step(step: &Step, capture: bool) -> Result<StepOut> {
    let (bin, args) = step.argv.split_first().context("empty step")?;
    let deadline = now_ms().saturating_add(u64::try_from(STEP_TIMEOUT.as_millis()).unwrap_or(600_000));
    let signature = format!("mlc adk install: uv {}", args.first().map(|a| a.to_string_lossy()).unwrap_or_default());
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        // No key reaches uv or the packages' build scripts.
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY");
    if capture {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    }
    for (k, v) in tag_env_here(&ProcOwner::Cli, LifetimeKind::Bounded, Some(deadline), Some(&signature)) {
        cmd.env(k, v);
    }
    let child = cmd.spawn().with_context(|| format!("cannot run {}", bin.to_string_lossy()))?;
    let pid = child.id();
    if let Some(pid) = pid {
        report_spawn(Spawned {
            pid,
            owner: ProcOwner::Cli,
            lifetime: LifetimeKind::Bounded,
            deadline_ms: Some(deadline),
            signature: Some(signature),
        });
    }
    let stop_group = |sig: i32| {
        if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
            // SAFETY: killpg only signals the group this step started (process_group(0) above).
            unsafe { libc::killpg(pid, sig) };
        }
    };
    tokio::select! {
        r = tokio::time::timeout(STEP_TIMEOUT, child.wait_with_output()) => match r {
            Ok(out) => {
                let out = out.context("waiting for uv")?;
                let tail = capture.then(|| {
                    let mut all = String::from_utf8_lossy(&out.stdout).into_owned();
                    all.push_str(&String::from_utf8_lossy(&out.stderr));
                    tail_of(&all, 16 * 1024)
                });
                // Anything uv left running in its group ends with it.
                stop_group(libc::SIGKILL);
                Ok(StepOut { code: out.status.code(), tail })
            }
            Err(_) => {
                stop_group(libc::SIGKILL);
                bail!("uv did not finish within {} and was stopped", lifetime::human(STEP_TIMEOUT))
            }
        },
        _ = tokio::signal::ctrl_c() => {
            stop_group(libc::SIGTERM);
            tokio::time::sleep(Duration::from_millis(500)).await;
            stop_group(libc::SIGKILL);
            bail!("stopped; run `mlc adk install` again to finish")
        }
    }
}

/// The last `max` bytes of `s`, cut at a character boundary.
fn tail_of(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut i = s.len() - max;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    s[i..].to_string()
}

// ───────────────────────────── status ─────────────────────────────

/// What `mlc adk status` reports.
#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub venv: PathBuf,
    pub installed: bool,
    pub adk_version: Option<String>,
    pub pinned: &'static str,
    pub runner: PathBuf,
    /// First 12 hex digits of the runner's SHA-256; `None` until mlcd has written it.
    pub runner_sha256: Option<String>,
    pub uv: Option<PathBuf>,
    /// The Google sign-in rows as mlcd reports them; `None` when mlcd is not running.
    pub signin: Option<Vec<SignIn>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SignIn {
    pub provider: String,
    pub signed_in: bool,
    pub text: String,
}

impl Status {
    pub fn local(layout: &Layout) -> Self {
        Status {
            venv: layout.venv(),
            installed: layout.installed(),
            adk_version: layout.adk_version(),
            pinned: ADK_PIN,
            runner: layout.runner(),
            runner_sha256: layout.runner_hash(),
            uv: find_uv(),
            signin: None,
        }
    }

    /// The next thing the person has to do, if any.
    pub fn next_step(&self) -> Option<String> {
        if !self.installed {
            return Some(INSTALL_HINT.to_string());
        }
        if let Some(rows) = &self.signin
            && let Some(cloud) = rows.iter().find(|r| r.provider == GOOGLE_CLOUD)
            && !cloud.signed_in
        {
            return Some(cloud.text.clone());
        }
        None
    }

    /// The plain text `status` prints (colours from [`crate::style`]).
    pub fn render(&self) -> String {
        let mut o = format!("{}\n", bold("ADK runtime"));
        let venv = if self.installed {
            tilde(&self.venv)
        } else {
            format!("{}  {}", tilde(&self.venv), yellow("not installed"))
        };
        o.push_str(&format!("  venv     {venv}\n"));
        let adk = match &self.adk_version {
            Some(v) if v == self.pinned => green(v),
            Some(v) => format!("{}  {}", yellow(v), dim(&format!("(pinned {}; `mlc adk install --reinstall`)", self.pinned))),
            None if self.installed => format!("{}  {}", yellow("not found in the venv"), dim(&format!("(pinned {})", self.pinned))),
            None => dim(&format!("none (pinned {})", self.pinned)),
        };
        o.push_str(&format!("  ADK      {adk}\n"));
        let runner = match &self.runner_sha256 {
            Some(h) => format!("sha256 {h}  {}", dim(&tilde(&self.runner))),
            None => dim("not written yet (mlcd writes it when an ADK agent starts)"),
        };
        o.push_str(&format!("  runner   {runner}\n"));
        let uv = match &self.uv {
            Some(p) => tilde(p),
            None => yellow("not found (brew install uv)"),
        };
        o.push_str(&format!("  uv       {uv}\n"));
        match &self.signin {
            None => o.push_str(&format!("  sign-in  {}\n", dim("unknown: mlcd is not running"))),
            Some(rows) if rows.is_empty() => o.push_str(&format!("  sign-in  {}\n", dim("this mlcd has no Google sign-in rows"))),
            Some(rows) => {
                let w = rows.iter().map(|r| r.provider.chars().count()).max().unwrap_or(0);
                for (i, r) in rows.iter().enumerate() {
                    let head = if i == 0 { "  sign-in  " } else { "           " };
                    let text = if r.signed_in { green(&r.text) } else { yellow(&r.text) };
                    o.push_str(&format!("{head}{:<w$}  {text}\n", r.provider));
                }
            }
        }
        if let Some(next) = self.next_step() {
            o.push_str(&format!("\n{next}\n"));
        }
        o
    }
}

async fn status(ctx: &Ctx, layout: &Layout) -> Result<i32> {
    let mut st = Status::local(layout);
    st.signin = signin_rows(ctx).await;
    if ctx.json {
        let mut v = serde_json::to_value(&st)?;
        v["next"] = serde_json::json!(st.next_step());
        out_json(&v);
    } else {
        crate::out(&st.render());
    }
    Ok(0)
}

/// The Google sign-in rows from a running mlcd (never starts one).
async fn signin_rows(ctx: &Ctx) -> Option<Vec<SignIn>> {
    let ask = async {
        let c = mlc_client::Client::connect(&ctx.socket, crate::daemon::CLIENT_NAME).await.ok()?;
        let states = crate::providers::list(&c, false).await.ok()?;
        let rows = states
            .iter()
            .filter(|s| matches!(&s.id, ProviderId::Hosted(h) if h == GOOGLE_CLOUD || h == GOOGLE_ADK))
            .filter_map(|s| {
                crate::providers::signin(s).map(|l| SignIn {
                    provider: crate::providers::slug_of(&s.id),
                    signed_in: l.signed_in,
                    text: l.text,
                })
            })
            .collect();
        Some(rows)
    };
    tokio::time::timeout(SIGNIN_TIMEOUT, ask).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> (tempfile::TempDir, Layout) {
        let t = tempfile::tempdir().unwrap();
        let l = Layout::new(t.path().to_path_buf());
        (t, l)
    }

    fn strs(s: &Step) -> Vec<String> { s.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect() }

    #[test]
    fn plan_makes_the_venv_then_installs_the_pin() {
        let (_t, l) = layout();
        let uv = Path::new("/x/uv");
        let p = install_plan(uv, &l, false);
        assert_eq!(p.len(), 2);
        let venv = l.venv().display().to_string();
        let py = l.python().display().to_string();
        assert_eq!(strs(&p[0]), ["/x/uv", "venv", "--python", ADK_PYTHON, venv.as_str()]);
        assert_eq!(strs(&p[1]), ["/x/uv", "pip", "install", "--python", py.as_str(), &format!("google-adk[mcp]=={ADK_PIN}")]);
    }

    #[test]
    fn plan_skips_an_existing_venv_and_reinstalls_on_request() {
        let (_t, l) = layout();
        std::fs::create_dir_all(l.python().parent().unwrap()).unwrap();
        std::fs::write(l.python(), "").unwrap();
        let p = install_plan(Path::new("uv"), &l, true);
        assert_eq!(p.len(), 1);
        assert!(strs(&p[0]).contains(&"--reinstall".to_string()));
    }

    #[test]
    fn version_from_dist_info_and_runner_hash() {
        let (_t, l) = layout();
        assert_eq!(l.adk_version(), None);
        assert_eq!(l.runner_hash(), None);
        let site = l.venv().join("lib/python3.12/site-packages");
        std::fs::create_dir_all(site.join("google_adk-2.11.0.dist-info")).unwrap();
        std::fs::create_dir_all(site.join("google_genai-1.0.0.dist-info")).unwrap();
        assert_eq!(l.adk_version().as_deref(), Some("2.11.0"));
        std::fs::create_dir_all(l.runner().parent().unwrap()).unwrap();
        std::fs::write(l.runner(), "abc").unwrap();
        // sha256("abc")
        assert_eq!(l.runner_hash().as_deref(), Some("ba7816bf8f01"));
    }

    #[test]
    fn status_text_without_a_venv() {
        set_color(false);
        let (_t, l) = layout();
        let mut st = Status::local(&l);
        st.uv = None;
        let text = st.render();
        assert!(text.contains("not installed"), "{text}");
        assert!(text.contains(&format!("none (pinned {ADK_PIN})")), "{text}");
        assert!(text.contains("runner   not written yet"), "{text}");
        assert!(text.contains("uv       not found (brew install uv)"), "{text}");
        assert!(text.contains("sign-in  unknown: mlcd is not running"), "{text}");
        assert!(text.ends_with(&format!("\n{INSTALL_HINT}\n")), "{text}");
    }

    #[test]
    fn status_points_at_the_sign_in_once_installed() {
        set_color(false);
        let (_t, l) = layout();
        std::fs::create_dir_all(l.python().parent().unwrap()).unwrap();
        std::fs::write(l.python(), "").unwrap();
        let mut st = Status::local(&l);
        st.signin = Some(vec![
            SignIn { provider: GOOGLE_CLOUD.into(), signed_in: false, text: "Sign in with `agents-cli login -i`".into() },
            SignIn { provider: GOOGLE_ADK.into(), signed_in: false, text: "waiting for the sign-in".into() },
        ]);
        let text = st.render();
        assert!(text.contains("  sign-in  google-cloud  Sign in with"), "{text}");
        assert!(text.contains("           google-adk    waiting"), "{text}");
        assert_eq!(st.next_step().as_deref(), Some("Sign in with `agents-cli login -i`"));
        st.signin.as_mut().unwrap()[0].signed_in = true;
        assert_eq!(st.next_step(), None);
    }

    #[test]
    fn tail_keeps_the_end_on_a_char_boundary() {
        assert_eq!(tail_of("abc", 10), "abc");
        assert_eq!(tail_of("aé", 1), "");
        assert_eq!(tail_of("abcdef", 3), "def");
    }
}
