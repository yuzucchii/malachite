//! `mlc subzero …` (install / uninstall / status of the LaunchAgent or systemd service) and
//! `mlc sz …` (talk to a running sub-zero directly over its socket).
//!
//! `mlc` does not link against sub-zero: installing and removing the
//! service is done by the `subzero` binary, which we run as a supervised
//! child (inherited stdio, hard timeout, killed if we go away).

use crate::cli::{SubzeroCmd, SzCmd, SzUiCmd};
use crate::commands::Ctx;
use crate::daemon::{self, sz_call};
use crate::format::*;
use crate::style::*;
use crate::{out, out_json, outln};
use anyhow::{Result, anyhow, bail};
use mlc_client::subzero::{SubzeroMissing, SzClient};
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use serde_json::json;
use std::io::IsTerminal;
use std::time::Duration;

/// `subzero install|uninstall` may load/unload a service and stop
/// supervised processes; give it time, but never hang forever.
pub const SUBZERO_CMD_TIMEOUT: Duration = Duration::from_secs(120);
/// `subzero status` is a quick query.
pub const SUBZERO_STATUS_TIMEOUT: Duration = Duration::from_secs(15);

/// Connect to sub-zero, or print why Malachite refuses to run.
/// `Err(exit_code)` when it is missing.
pub async fn require() -> std::result::Result<SzClient, i32> {
    match mlc_client::subzero::require(daemon::CLIENT_NAME, daemon::SUBZERO_WAIT).await {
        Ok(c) => Ok(c),
        Err(e) => {
            eprintln!("{} {}", red("error:"), refusal(&e));
            Err(1)
        }
    }
}

/// The refusal message shown when sub-zero is missing.
pub fn refusal(e: &SubzeroMissing) -> String {
    format!("Malachite refuses to run without sub-zero.\n{e}")
}

// ───────────────────────────── mlc subzero ─────────────────────────────

/// What `mlc subzero install` does, shown before asking.
pub fn install_explanation() -> String {
    let file = tilde(&paths::service_file());
    let service = if cfg!(target_os = "linux") {
        format!(
            "\x20 • writes the systemd service {file}\n\
             \x20 • enables it, so systemd starts `subzero run` now and at every login\n\
             \x20   (after a logout too with `loginctl enable-linger`)\n"
        )
    } else {
        format!(
            "\x20 • writes the LaunchAgent {file}\n\
             \x20   (label {LAUNCHD_LABEL}, RunAtLoad + KeepAlive)\n\
             \x20 • loads it with launchctl, so launchd starts `subzero run` now and at every login\n"
        )
    };
    format!(
        "`mlc subzero install` sets up sub-zero, Malachite's init system:\n\
         {service}\
         \x20 • enables the mlcd daemon ({daemons}/mlcd.bash)\n\
         sub-zero supervises only the processes Malachite starts (resource budget, timeouts,\n\
         no orphans). It never watches or touches your other processes.\n\
         Undo it at any time with `mlc subzero uninstall`.",
        daemons = tilde(&paths::daemons_dir()),
    )
}

pub fn uninstall_explanation() -> String {
    format!(
        "`mlc subzero uninstall` stops sub-zero and everything it supervises (mlcd, agents, the UI),\n\
         {ends} and removes {file}.\n\
         Your projects and Malachite's data in {data} are kept.\n\
         Malachite will refuse to run until you install sub-zero again.",
        ends = if cfg!(target_os = "linux") { "disables its systemd service" } else { "unloads the LaunchAgent" },
        file = tilde(&paths::service_file()),
        data = tilde(&paths::data_dir()),
    )
}

/// Ask a yes/no question on the terminal. Non-interactive stdin → `None`.
/// The command's deadline is paused while waiting; the answer itself is
/// awaited at most the idle limit.
async fn confirm(ctx: &Ctx, question: &str) -> Option<bool> {
    if !std::io::stdin().is_terminal() {
        return None;
    }
    eprint!("{question} [y/N] ");
    let line = match ctx
        .clock
        .prompt(|| {
            let mut s = String::new();
            std::io::stdin().read_line(&mut s).map(|_| s)
        })
        .await
    {
        Ok(Ok(line)) => line,
        Ok(Err(_)) => return Some(false),
        Err(e) => {
            eprintln!();
            eprintln!("{} {e:#}", red("error:"));
            return Some(false);
        }
    };
    Some(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub async fn cmd_subzero(ctx: &Ctx, cmd: SubzeroCmd) -> Result<i32> {
    match cmd {
        SubzeroCmd::Install { yes } => {
            if !yes {
                eprintln!("{}\n", install_explanation());
                match confirm(ctx, "Install sub-zero?").await {
                    Some(true) => {}
                    Some(false) => {
                        eprintln!("{}", dim("not installed"));
                        return Ok(1);
                    }
                    None => {
                        eprintln!(
                            "{} confirmation needed: run `mlc subzero install --yes` to install non-interactively",
                            red("error:")
                        );
                        return Ok(1);
                    }
                }
            }
            run_subzero_bin(ctx, "install", SUBZERO_CMD_TIMEOUT).await
        }
        SubzeroCmd::Uninstall { yes } => {
            if !yes {
                eprintln!("{}\n", uninstall_explanation());
                match confirm(ctx, "Uninstall sub-zero?").await {
                    Some(true) => {}
                    Some(false) => {
                        eprintln!("{}", dim("nothing changed"));
                        return Ok(1);
                    }
                    None => {
                        eprintln!(
                            "{} confirmation needed: run `mlc subzero uninstall --yes`",
                            red("error:")
                        );
                        return Ok(1);
                    }
                }
            }
            run_subzero_bin(ctx, "uninstall", SUBZERO_CMD_TIMEOUT).await
        }
        SubzeroCmd::Status => {
            if !ctx.json && daemon::find_subzero().is_some() {
                return run_subzero_bin(ctx, "status", SUBZERO_STATUS_TIMEOUT).await;
            }
            builtin_status(ctx).await
        }
    }
}

/// Run `subzero <sub>` with inherited stdio (stdout goes to our stderr in
/// `--json` mode), a hard timeout (`--for` replaces it), and kill-on-drop.
/// Returns its exit code.
async fn run_subzero_bin(ctx: &Ctx, sub: &str, timeout: Duration) -> Result<i32> {
    let timeout = ctx.clock.for_().unwrap_or(timeout);
    let bin = daemon::find_subzero().ok_or_else(|| {
        anyhow!(
            "cannot find the `subzero` binary (looked in ${}, next to `mlc` and in $PATH)",
            daemon::SUBZERO_BIN_ENV
        )
    })?;
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg(sub)
        .stdin(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    if ctx.json {
        cmd.stdout(std::io::stderr());
    } else {
        cmd.stdout(std::process::Stdio::inherit());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("spawning {}: {e}", bin.display()))?;
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(s) => s.map_err(|e| anyhow!("waiting for {}: {e}", bin.display()))?,
        Err(_) => {
            let _ = child.kill().await; // kill + reap
            bail!(
                "`subzero {sub}` did not finish within {}s and was stopped",
                timeout.as_secs()
            );
        }
    };
    let code = status.code().unwrap_or(1);
    if ctx.json {
        out_json(
            &json!({ "command": sub, "binary": bin, "exit_code": code, "ok": status.success() }),
        );
    }
    Ok(code)
}

/// What starts sub-zero here, and its name in `--json`.
const SERVICE: &str = if cfg!(target_os = "linux") { "systemd service" } else { "LaunchAgent" };
const SERVICE_KEY: &str = if cfg!(target_os = "linux") { "unit" } else { "plist" };

/// Status from what `mlc` can see itself (no `subzero` binary needed).
async fn builtin_status(ctx: &Ctx) -> Result<i32> {
    let service = paths::service_file();
    let installed = service.is_file();
    let inproc = mlc_client::subzero::inproc_mode();
    let socket = paths::subzero_socket();
    let status = match SzClient::connect(&socket, daemon::CLIENT_NAME).await {
        Ok(c) => match sz_call(&c, SzRequest::Status).await {
            Ok(SzResponse::Status(s)) => Some(s),
            _ => None,
        },
        Err(_) => None,
    };
    // On Linux one that a person started counts (`mlc_client::subzero::require`).
    let ok = (installed || inproc || cfg!(target_os = "linux")) && status.is_some();
    if ctx.json {
        out_json(&json!({
            "installed": installed,
            "inproc": inproc,
            SERVICE_KEY: service,
            "socket": socket,
            "running": status.is_some(),
            "status": status,
        }));
        return Ok(if ok { 0 } else { 1 });
    }
    let mut s = String::new();
    if installed {
        s.push_str(&format!(
            "{} {SERVICE} installed ({})\n",
            green("●"),
            tilde(&service)
        ));
    } else if inproc {
        s.push_str(&format!(
            "{} in-process test mode (MLC_SUBZERO=inproc)\n",
            yellow("●")
        ));
    } else {
        s.push_str(&format!(
            "{} {SERVICE} not installed — run `mlc subzero install`\n",
            red("●")
        ));
    }
    match &status {
        Some(st) => s.push_str(&status_text(st, now_ms())),
        None => s.push_str(&format!(
            "{} sub-zero is not answering on {}\n",
            red("●"),
            tilde(&socket)
        )),
    }
    out(&s);
    Ok(if ok { 0 } else { 1 })
}

// ───────────────────────────── mlc sz ─────────────────────────────

pub async fn cmd_sz(ctx: &Ctx, sz: &SzClient, cmd: SzCmd) -> Result<i32> {
    let now = now_ms();
    match cmd {
        SzCmd::Status => {
            let st = match sz_call(sz, SzRequest::Status).await? {
                SzResponse::Status(s) => s,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&st);
            } else {
                out(&status_text(&st, now));
            }
            Ok(0)
        }
        SzCmd::Ps { owner, attention } => {
            let owner = owner.as_deref().map(parse_owner).transpose()?;
            let mut procs = list_procs(sz, owner).await?;
            if attention {
                procs.retain(|p| needs_attention(p, now));
            }
            sort_procs(&mut procs);
            if ctx.json {
                out_json(&procs);
            } else if procs.is_empty() {
                eprintln!(
                    "{}",
                    dim(if attention {
                        "nothing needs attention"
                    } else {
                        "no supervised processes"
                    })
                );
            } else {
                out(&procs_table(&procs, now));
                outln(&procs_footer(&procs, now));
            }
            Ok(0)
        }
        SzCmd::Budget => {
            let b = match sz_call(sz, SzRequest::Budget).await? {
                SzResponse::Budget(b) => b,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&b);
            } else {
                out(&budget_text(&b));
            }
            Ok(0)
        }
        SzCmd::Kill { pid } => {
            let key = key_of(sz, pid).await?;
            let r = sz_call(sz, SzRequest::Kill { key }).await?;
            done(
                ctx,
                &r,
                &format!("terminating pid {pid} (TERM, then KILL after the grace period)"),
            );
            Ok(0)
        }
        SzCmd::Extend { pid, by } => {
            let key = key_of(sz, pid).await?;
            let r = sz_call(
                sz,
                SzRequest::Extend {
                    key,
                    by_ms: Some(by),
                },
            )
            .await?;
            done(ctx, &r, &format!("extended pid {pid} by {}", short_dur(by)));
            Ok(0)
        }
        SzCmd::Ack { pid } => {
            let key = key_of(sz, pid).await?;
            let r = sz_call(sz, SzRequest::Extend { key, by_ms: None }).await?;
            done(
                ctx,
                &r,
                &format!("acknowledged pid {pid}; it is no longer flagged"),
            );
            Ok(0)
        }
        SzCmd::Daemons => {
            let v = match sz_call(sz, SzRequest::ListDaemons).await? {
                SzResponse::Daemons(v) => v,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&v);
            } else if v.is_empty() {
                eprintln!(
                    "{}",
                    dim(&format!("no daemons in {}", tilde(&paths::daemons_dir())))
                );
            } else {
                out(&daemons_table(&v));
            }
            Ok(0)
        }
        SzCmd::Enable { name } => {
            let r = sz_call(sz, SzRequest::EnableDaemon { name: name.clone() }).await?;
            done(ctx, &r, &format!("enabled {name}"));
            Ok(0)
        }
        SzCmd::Disable { name } => {
            let r = sz_call(sz, SzRequest::DisableDaemon { name: name.clone() }).await?;
            done(ctx, &r, &format!("disabled {name}"));
            Ok(0)
        }
        SzCmd::Restart { name } => {
            let r = sz_call(sz, SzRequest::RestartDaemon { name: name.clone() }).await?;
            done(ctx, &r, &format!("restarted {name}"));
            Ok(0)
        }
        SzCmd::Promote { pid, name } => {
            let key = key_of(sz, pid).await?;
            let r = sz_call(
                sz,
                SzRequest::PromoteToDaemon {
                    key,
                    name: name.clone(),
                },
            )
            .await?;
            let path = match &r {
                SzResponse::Daemon(d) => tilde(&d.path),
                _ => tilde(&paths::daemons_dir().join(format!("{name}.bash"))),
            };
            done(
                ctx,
                &r,
                &format!("wrote {path} (not enabled: review it, then `mlc sz enable {name}`)"),
            );
            Ok(0)
        }
        SzCmd::Ui { cmd } => match cmd {
            SzUiCmd::Builds => {
                let v = match sz_call(sz, SzRequest::ListUiBuilds).await? {
                    SzResponse::UiBuilds(v) => v,
                    other => return Err(unexpected(&other)),
                };
                if ctx.json {
                    out_json(&v);
                } else if v.is_empty() {
                    eprintln!("{}", dim("no UI builds staged"));
                } else {
                    out(&ui_builds_table(&v, now));
                }
                Ok(0)
            }
            SzUiCmd::Apply { id } => {
                let r = sz_call(sz, SzRequest::ApplyUiBuild { id: id.clone() }).await?;
                done(
                    ctx,
                    &r,
                    &format!(
                        "applied UI build {id}; the UI restarts (auto-rollback on a crash within 30 s)"
                    ),
                );
                Ok(0)
            }
            SzUiCmd::Rollback => {
                let r = sz_call(sz, SzRequest::RollbackUi).await?;
                done(ctx, &r, "rolled back to the previous UI build");
                Ok(0)
            }
        },
    }
}

fn unexpected(r: &SzResponse) -> anyhow::Error {
    anyhow!("unexpected answer from sub-zero: {r:?}")
}

fn done(ctx: &Ctx, r: &SzResponse, msg: &str) {
    if ctx.json {
        out_json(r);
        return;
    }
    outln(msg);
    if let SzResponse::Proc(p) = r {
        outln(&dim(&format!(
            "  now: {} · {}",
            state_text(&p.state),
            deadline_text(p, now_ms())
        )));
    }
}

async fn list_procs(sz: &SzClient, owner: Option<ProcOwner>) -> Result<Vec<ProcInfo>> {
    match sz_call(sz, SzRequest::ListProcs { owner }).await? {
        SzResponse::Procs(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

/// Resolve a pid to the identity sub-zero knows it by. Only supervised
/// processes can be addressed; anything else is refused here already.
async fn key_of(sz: &SzClient, pid: u32) -> Result<ProcKey> {
    let procs = list_procs(sz, None).await?;
    pick_key(&procs, pid)
        .ok_or_else(|| anyhow!("pid {pid} is not a process sub-zero supervises (see `mlc sz ps`)"))
}

/// The live process with this pid (or, failing that, the newest exited one).
pub fn pick_key(procs: &[ProcInfo], pid: u32) -> Option<ProcKey> {
    let mut cands: Vec<&ProcInfo> = procs.iter().filter(|p| p.key.pid == pid).collect();
    cands.sort_by_key(|p| (!matches!(p.state, ProcState::Exited { .. }), p.key.start_us));
    cands.last().map(|p| p.key)
}

/// `--owner` forms: `mlcd` (any bare name = a daemon), `ui`, `cli`, `subzero`,
/// `daemon:<name>`, `agent:<id>`, `ag_<id>`, `other:<name>`.
pub fn parse_owner(s: &str) -> Result<ProcOwner> {
    let s = s.trim();
    if let Some(o) = ProcOwner::parse_tag(s) {
        return Ok(o);
    }
    if s.starts_with("ag_") || s.starts_with("agent:") {
        let id = s.strip_prefix("agent:").unwrap_or(s);
        return id
            .parse::<AgentId>()
            .map(ProcOwner::Agent)
            .map_err(|_| anyhow!("invalid agent id `{id}`"));
    }
    if let Ok(id) = s.parse::<AgentId>() {
        return Ok(ProcOwner::Agent(id));
    }
    if s.is_empty() || s.contains(':') || s.contains('/') {
        bail!(
            "invalid owner `{s}` (use mlcd, ui, cli, subzero, daemon:<name>, agent:<id>, ag_<id> or other:<name>)"
        );
    }
    Ok(ProcOwner::Daemon(s.to_string()))
}

// ───────────────────────────── formatting (pure) ─────────────────────────────

/// `45s`, `7m`, `2h05m`, `3d4h`.
pub fn short_dur(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        let (h, m) = (s / 3600, (s % 3600) / 60);
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m:02}m")
        }
    } else {
        let (d, h) = (s / 86_400, (s % 86_400) / 3600);
        if h == 0 {
            format!("{d}d")
        } else {
            format!("{d}d{h}h")
        }
    }
}

/// Short display of an owner (`agent-1a2b3c` for agents).
pub fn owner_text(o: &ProcOwner) -> String {
    match o {
        ProcOwner::Agent(a) => short_id(&a.to_string()),
        other => other.tag(),
    }
}

fn is_live(p: &ProcInfo) -> bool {
    !matches!(p.state, ProcState::Exited { .. })
}

fn past_deadline(p: &ProcInfo, now: Millis) -> bool {
    is_live(p)
        && matches!(p.lifetime, LifetimeKind::Bounded | LifetimeKind::Lease)
        && p.deadline_ms.is_some_and(|d| d < now)
}

/// Overdue, past its deadline, or unbounded: the human decides (extend / kill / ack / promote).
pub fn needs_attention(p: &ProcInfo, now: Millis) -> bool {
    is_live(p)
        && (matches!(p.state, ProcState::Overdue)
            || p.lifetime == LifetimeKind::Unbounded
            || past_deadline(p, now))
}

pub fn state_text(s: &ProcState) -> String {
    match s {
        ProcState::Running => "running".into(),
        ProcState::Deprioritized => "background".into(),
        ProcState::Overdue => "OVERDUE".into(),
        ProcState::Terminating => "terminating".into(),
        ProcState::Exited { code: Some(c), .. } => format!("exited {c}"),
        ProcState::Exited {
            signal: Some(s), ..
        } => format!("killed sig{s}"),
        ProcState::Exited { .. } => "exited".into(),
    }
}

fn state_colored(s: &ProcState) -> String {
    let t = state_text(s);
    match s {
        ProcState::Running => green(&t),
        ProcState::Deprioritized => cyan(&t),
        ProcState::Overdue => paint("1;31", &t),
        ProcState::Terminating => red(&t),
        ProcState::Exited { .. } => dim(&t),
    }
}

/// When the process should end, relative to `now` (plain text).
pub fn deadline_text(p: &ProcInfo, now: Millis) -> String {
    match (p.lifetime, p.deadline_ms) {
        (LifetimeKind::Daemon, _) => "daemon".into(),
        (LifetimeKind::Unbounded, _) => "∞ unbounded".into(),
        (_, Some(d)) if d < now => format!("over by {}", short_dur(now - d)),
        (LifetimeKind::Lease, Some(d)) => format!("lease, {} left", short_dur(d - now)),
        (_, Some(d)) => format!("in {}", short_dur(d - now)),
        (LifetimeKind::Lease, None) => "lease".into(),
        (LifetimeKind::Bounded, None) => "-".into(),
    }
}

fn deadline_colored(p: &ProcInfo, now: Millis) -> String {
    let t = deadline_text(p, now);
    if !is_live(p) {
        return dim(&t);
    }
    if past_deadline(p, now) {
        return paint("1;31", &t);
    }
    match p.lifetime {
        LifetimeKind::Daemon => dim(&t),
        LifetimeKind::Unbounded => paint("1;33", &t),
        _ => t,
    }
}

fn command_text(p: &ProcInfo) -> String {
    let s = if p.argv.is_empty() {
        p.signature.clone()
    } else {
        one_line(&p.argv.join(" "))
    };
    truncate(&s, 72)
}

/// Group by owner, oldest first.
pub fn sort_procs(v: &mut [ProcInfo]) {
    v.sort_by(|a, b| {
        a.owner
            .tag()
            .cmp(&b.owner.tag())
            .then(a.started_ms.cmp(&b.started_ms))
            .then(a.key.cmp(&b.key))
    });
}

pub fn procs_table(procs: &[ProcInfo], now: Millis) -> String {
    let rows: Vec<Vec<String>> = procs
        .iter()
        .map(|p| {
            let mark = if past_deadline(p, now) || (is_live(p) && p.state == ProcState::Overdue) {
                paint("1;31", "!")
            } else if is_live(p) && p.lifetime == LifetimeKind::Unbounded {
                paint("1;33", "∞")
            } else {
                " ".into()
            };
            vec![
                mark,
                p.key.pid.to_string(),
                name_color(&owner_text(&p.owner)),
                state_colored(&p.state),
                format!("{:.1}", p.cpu_cores),
                bytes(p.mem_bytes),
                short_dur(now.saturating_sub(p.started_ms)),
                deadline_colored(p, now),
                command_text(p),
            ]
        })
        .collect();
    table(
        &[
            "", "PID", "OWNER", "STATE", "CPU", "MEM", "AGE", "ENDS", "COMMAND",
        ],
        &rows,
    )
}

pub fn procs_footer(procs: &[ProcInfo], now: Millis) -> String {
    let live = procs.iter().filter(|p| is_live(p)).count();
    let overdue = procs
        .iter()
        .filter(|p| is_live(p) && (p.state == ProcState::Overdue || past_deadline(p, now)))
        .count();
    let unbounded = procs
        .iter()
        .filter(|p| is_live(p) && p.lifetime == LifetimeKind::Unbounded)
        .count();
    let mut s = format!("{live} process{}", if live == 1 { "" } else { "es" });
    s.push_str(" · ");
    s.push_str(&if overdue > 0 {
        paint("1;31", &format!("{overdue} overdue"))
    } else {
        dim("0 overdue")
    });
    s.push_str(" · ");
    s.push_str(&if unbounded > 0 {
        paint("1;33", &format!("{unbounded} unbounded"))
    } else {
        dim("0 unbounded")
    });
    if overdue + unbounded > 0 {
        s.push('\n');
        s.push_str(&dim(
            "decide with: mlc sz extend <pid> [--by 10m] · mlc sz kill <pid> · mlc sz ack <pid> · mlc sz promote <pid> <name>",
        ));
    }
    s
}

pub fn status_text(st: &SzStatus, now: Millis) -> String {
    let mut s = format!(
        "{} sub-zero {} · pid {} · run {} · up {}{}\n",
        green("●"),
        st.version,
        st.pid,
        st.run,
        short_dur(now.saturating_sub(st.started_ms)),
        if st.launchd {
            String::new()
        } else {
            format!(" · {}", yellow(if cfg!(target_os = "linux") { "not started by systemd" } else { "not started by launchd" }))
        }
    );
    s.push_str(&format!(
        "{} process{} supervised · {} · {}\n",
        st.procs,
        if st.procs == 1 { "" } else { "es" },
        if st.overdue > 0 {
            paint(
                "1;31",
                &format!("{} overdue (mlc sz ps --attention)", st.overdue),
            )
        } else {
            dim("0 overdue")
        },
        if st.unbounded > 0 {
            paint("1;33", &format!("{} unbounded", st.unbounded))
        } else {
            dim("0 unbounded")
        },
    ));
    s
}

fn pct(used: f64, total: f64) -> String {
    if total <= 0.0 {
        return "-".into();
    }
    let p = (used / total * 100.0).round();
    let t = format!("{p:.0}%");
    if p >= 100.0 {
        red(&t)
    } else if p >= 80.0 {
        yellow(&t)
    } else {
        t
    }
}

pub fn budget_text(b: &BudgetUsage) -> String {
    let h = &b.hardware;
    let mut s = String::new();
    s.push_str(&format!(
        "{}  {} · {} cores ({}P + {}E) · {}\n",
        dim("hardware"),
        h.cpu_model,
        h.cores,
        h.perf_cores,
        h.efficiency_cores,
        bytes(h.mem_bytes)
    ));
    s.push_str(&format!(
        "{}    {:.1} cores · {} RAM · {} GPU · disk {}\n",
        dim("budget"),
        b.budget.cpu_cores,
        bytes(b.budget.mem_bytes),
        bytes(b.budget.gpu_mem_bytes),
        b.budget
            .disk_bytes
            .map(bytes)
            .unwrap_or_else(|| "unlimited".into())
    ));
    s.push_str(&format!(
        "{}     CPU {:.1} / {:.1} cores ({}) · RAM {} / {} ({})\n",
        dim("usage"),
        b.cpu_cores,
        b.budget.cpu_cores,
        pct(b.cpu_cores as f64, b.budget.cpu_cores as f64),
        bytes(b.mem_bytes),
        bytes(b.budget.mem_bytes),
        pct(b.mem_bytes as f64, b.budget.mem_bytes as f64),
    ));
    if !b.per_owner.is_empty() {
        s.push('\n');
        let rows: Vec<Vec<String>> = b
            .per_owner
            .iter()
            .map(|o| {
                let cpu = format!("{:.1} / {:.1}", o.cpu_cores, o.share.cpu_cores);
                let mem = format!("{} / {}", bytes(o.mem_bytes), bytes(o.share.mem_bytes));
                let cpu_over = o.cpu_cores > o.share.cpu_cores && o.share.cpu_cores > 0.0;
                let mem_over = o.mem_bytes > o.share.mem_bytes && o.share.mem_bytes > 0;
                vec![
                    name_color(&owner_text(&o.owner)),
                    o.procs.to_string(),
                    if cpu_over { red(&cpu) } else { cpu },
                    if mem_over { red(&mem) } else { mem },
                ]
            })
            .collect();
        s.push_str(&table(
            &["OWNER", "PROCS", "CPU USED/SHARE", "MEM USED/SHARE"],
            &rows,
        ));
    }
    s
}

fn restart_name(r: RestartPolicy) -> &'static str {
    match r {
        RestartPolicy::Always => "always",
        RestartPolicy::OnFailure => "on-failure",
        RestartPolicy::Never => "never",
    }
}

pub fn daemons_table(v: &[DaemonInfo]) -> String {
    let rows: Vec<Vec<String>> = v
        .iter()
        .map(|d| {
            let state = match (&d.running, &d.last_exit) {
                (Some(k), _) => green(&format!("running (pid {})", k.pid)),
                (None, Some(e)) if d.enabled => red(&format!("down ({})", state_text(e))),
                (None, Some(e)) => dim(&format!("stopped ({})", state_text(e))),
                (None, None) if d.enabled => yellow("starting"),
                (None, None) => dim("stopped"),
            };
            vec![
                bold(&d.name),
                if d.enabled { "yes".into() } else { dim("no") },
                state,
                d.restarts.to_string(),
                restart_name(d.header.restart).to_string(),
                d.header.description.clone().unwrap_or_default(),
            ]
        })
        .collect();
    table(
        &[
            "NAME",
            "ENABLED",
            "STATE",
            "RESTARTS",
            "RESTART",
            "DESCRIPTION",
        ],
        &rows,
    )
}

pub fn ui_builds_table(v: &[UiBuild], now: Millis) -> String {
    let rows: Vec<Vec<String>> = v
        .iter()
        .map(|b| {
            let status = match b.status {
                UiBuildStatus::Candidate => yellow("candidate"),
                UiBuildStatus::Good => green("good"),
                UiBuildStatus::Bad => red("bad"),
                UiBuildStatus::Stale => yellow("stale"),
            };
            let role = if b.current {
                bold("current")
            } else if b.previous {
                "previous".into()
            } else {
                String::new()
            };
            vec![
                b.id.clone(),
                status,
                role,
                ago(b.created_ms, now),
                one_line(b.note.as_deref().unwrap_or("")),
            ]
        })
        .collect();
    table(&["ID", "STATUS", "", "CREATED", "NOTE"], &rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(
        pid: u32,
        lifetime: LifetimeKind,
        deadline: Option<Millis>,
        state: ProcState,
    ) -> ProcInfo {
        ProcInfo {
            key: ProcKey {
                pid,
                start_us: pid as u64,
            },
            ppid: 1,
            pgid: pid,
            owner: ProcOwner::Daemon("mlcd".into()),
            argv: vec!["cargo".into(), "test".into()],
            signature: "cargo test".into(),
            started_ms: 1_000,
            lifetime,
            estimate: EstimateSource::Unknown,
            deadline_ms: deadline,
            mem_bytes: 2048,
            cpu_cores: 0.5,
            state,
            tracked_via: TrackedVia::Tag,
        }
    }

    #[test]
    fn durations() {
        assert_eq!(short_dur(45_000), "45s");
        assert_eq!(short_dur(7 * 60_000), "7m");
        assert_eq!(short_dur(2 * 3_600_000 + 5 * 60_000), "2h05m");
        assert_eq!(short_dur(3_600_000), "1h");
        assert_eq!(short_dur(3 * 86_400_000 + 4 * 3_600_000), "3d4h");
    }

    #[test]
    fn attention_and_deadlines() {
        let now = 100_000;
        let over = proc(1, LifetimeKind::Bounded, Some(40_000), ProcState::Running);
        let ok = proc(2, LifetimeKind::Bounded, Some(160_000), ProcState::Running);
        let unb = proc(3, LifetimeKind::Unbounded, None, ProcState::Running);
        let dmn = proc(4, LifetimeKind::Daemon, None, ProcState::Running);
        let flagged = proc(5, LifetimeKind::Bounded, None, ProcState::Overdue);
        let gone = proc(
            6,
            LifetimeKind::Unbounded,
            None,
            ProcState::Exited {
                code: Some(0),
                signal: None,
            },
        );
        assert!(needs_attention(&over, now));
        assert!(!needs_attention(&ok, now));
        assert!(needs_attention(&unb, now));
        assert!(!needs_attention(&dmn, now));
        assert!(needs_attention(&flagged, now));
        assert!(!needs_attention(&gone, now));
        assert_eq!(deadline_text(&over, now), "over by 1m");
        assert_eq!(deadline_text(&ok, now), "in 1m");
        assert_eq!(deadline_text(&unb, now), "∞ unbounded");
        assert_eq!(deadline_text(&dmn, now), "daemon");
        set_color(false);
        let t = procs_table(&[over.clone(), unb.clone(), dmn], now);
        assert!(t.lines().next().unwrap().contains("PID"));
        assert!(t.contains("\n!  1  "), "{t}");
        assert!(t.contains("\n∞  3  "), "{t}");
        let f = procs_footer(&[over, unb], now);
        assert!(
            f.starts_with("2 processes · 1 overdue · 1 unbounded"),
            "{f}"
        );
        assert!(f.contains("mlc sz extend"));
    }

    #[test]
    fn owners() {
        assert_eq!(
            parse_owner("mlcd").unwrap(),
            ProcOwner::Daemon("mlcd".into())
        );
        assert_eq!(parse_owner("ui").unwrap(), ProcOwner::Ui);
        assert_eq!(
            parse_owner("daemon:x").unwrap(),
            ProcOwner::Daemon("x".into())
        );
        let a = AgentId::new();
        assert_eq!(
            parse_owner(&format!("ag_{a}")).unwrap(),
            ProcOwner::Agent(a)
        );
        assert_eq!(
            parse_owner(&format!("agent:{a}")).unwrap(),
            ProcOwner::Agent(a)
        );
        assert!(parse_owner("agent:nope").is_err());
        assert!(parse_owner("weird:x").is_err());
    }

    #[test]
    fn picks_live_key() {
        let mut dead = proc(
            7,
            LifetimeKind::Bounded,
            None,
            ProcState::Exited {
                code: None,
                signal: Some(9),
            },
        );
        dead.key.start_us = 999;
        let live = proc(7, LifetimeKind::Bounded, None, ProcState::Running);
        assert_eq!(pick_key(&[dead.clone(), live.clone()], 7), Some(live.key));
        assert_eq!(pick_key(&[dead.clone()], 7), Some(dead.key));
        assert_eq!(pick_key(&[live], 8), None);
    }

    #[test]
    fn explanations_mention_the_service() {
        let file = if cfg!(target_os = "linux") { "malachite.service" } else { "dev.malachite.subzero.plist" };
        assert!(install_explanation().contains(file));
        assert!(install_explanation().contains("mlc subzero uninstall"));
        assert!(uninstall_explanation().contains(file));
    }
}
