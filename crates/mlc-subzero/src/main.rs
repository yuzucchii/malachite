//! `subzero` — Malachite's init system.
//!
//! ```text
//! subzero run                 # what launchd or systemd runs, and always starts again
//! subzero install|uninstall   # LaunchAgent or systemd service (also via `mlc subzero install`)
//! subzero status
//! ```
//!
//! `install` / `uninstall` do not ask for confirmation: running them is the
//! explicit user action (`mlc subzero install` explains and asks first).
//!
//! On Linux an installer that runs as root sets up a service of the whole system, which runs as an ordinary user:
//! `subzero install --system --user <name> --env-file <file>`.

use anyhow::{bail, Context};
use clap::{Args, Parser, Subcommand};
#[cfg(target_os = "linux")]
use mlc_protocol::service::{self, Kind};
use mlc_protocol::subzero::*;
use mlc_protocol::wire;
#[cfg(target_os = "macos")]
use mlc_subzero::launchd::{self, LaunchdStatus};
#[cfg(target_os = "linux")]
use mlc_subzero::systemd;
use mlc_subzero::{Config, SubZero};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing_subscriber::fmt::writer::MakeWriterExt;
use tracing_subscriber::EnvFilter;

// The identity `mlc_protocol::build::read_embedded` finds in this file without running it.
mlc_protocol::embed_build_info!("subzero");

/// `--build-info` / `--version` (docs/specs/updates.md §3.5): answered before anything else is initialised (no
/// window, no socket, no logging), so that sub-zero and the updater can ask a binary who it is without side
/// effects. Returns the exit code when a flag was handled.
fn identity_flags(info: impl FnOnce() -> mlc_protocol::BuildInfo) -> Option<i32> {
    let mut args = std::env::args().skip(1);
    let flag = args.find(|a| matches!(a.as_str(), "--build-info" | "--version" | "-V"))?;
    let info = info();
    if flag == "--build-info" {
        match serde_json::to_string_pretty(&info) {
            Ok(json) => println!("{json}"),
            Err(e) => {
                eprintln!("subzero: cannot print the build info: {e}");
                return Some(1);
            }
        }
    } else {
        println!("{} {} ({})", info.component, info.version, info.commit);
    }
    Some(0)
}

#[derive(Parser, Debug)]
#[command(name = "subzero", version, about = "sub-zero: Malachite's init system")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Supervise (what the LaunchAgent or the systemd service runs). Refuses to start if another sub-zero answers.
    Run {
        /// Data dir (default: $MLC_HOME, or ~/Library/Application Support/malachite, on Linux ~/.local/share/malachite).
        #[arg(long)]
        home: Option<PathBuf>,
        /// Log filter (overrides RUST_LOG), e.g. `info,mlc_subzero=debug`.
        #[arg(long)]
        log: Option<String>,
    },
    /// Install and load the LaunchAgent (on Linux: a systemd service), write and enable `daemons/mlcd.bash`.
    Install {
        /// Accepted for scripts; install never prompts.
        #[arg(long, short)]
        yes: bool,
        /// Data dir to supervise (default: $MLC_HOME or the default data dir).
        #[arg(long)]
        home: Option<PathBuf>,
        #[command(flatten)]
        service: InstallArgs,
    },
    /// Unload and remove the LaunchAgent or systemd service (stops sub-zero and everything it runs).
    Uninstall {
        /// Accepted for scripts; uninstall never prompts.
        #[arg(long, short)]
        yes: bool,
        #[command(flatten)]
        service: UninstallArgs,
    },
    /// State of the LaunchAgent or systemd service and, if sub-zero is running, its status.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Prepare the data dir as the user who owns it (`install --system` starts this as that user).
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    Prepare {
        #[arg(long)]
        home: PathBuf,
    },
}

#[derive(Args, Debug)]
struct InstallArgs {
    /// A service of the system, from the start of the machine on, for a machine set up by an installer. Needs root.
    #[cfg(target_os = "linux")]
    #[arg(long, requires = "user")]
    system: bool,
    /// The ordinary user it runs as.
    #[cfg(target_os = "linux")]
    #[arg(long, requires = "system")]
    user: Option<String>,
    /// NAME=value lines for sub-zero and everything it starts; also read from `<FILE>.local`, if that is there.
    #[cfg(target_os = "linux")]
    #[arg(long, value_name = "FILE", requires = "system")]
    env_file: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct UninstallArgs {
    /// The service of the system. Needs root.
    #[cfg(target_os = "linux")]
    #[arg(long)]
    system: bool,
}

fn main() {
    if let Some(code) = identity_flags(|| mlc_protocol::build::current("subzero")) {
        std::process::exit(code);
    }
    let cli = Cli::parse();
    let res = match cli.cmd {
        Cmd::Run { home, log } => run(home, log),
        Cmd::Install { yes: _, home, service } => install(home, service),
        Cmd::Uninstall { yes: _, service } => uninstall(service),
        Cmd::Status { json } => status(json),
        #[cfg(target_os = "linux")]
        Cmd::Prepare { home } => prepare(&home),
    };
    match res {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("subzero: {e:#}");
            std::process::exit(1);
        }
    }
}

fn run(home: Option<PathBuf>, log: Option<String>) -> anyhow::Result<i32> {
    if let Some(home) = &home {
        // SAFETY: single-threaded here (no runtime, no logging threads yet).
        unsafe { std::env::set_var("MLC_HOME", home) };
    }
    let run_id = ulid::Ulid::new().to_string();
    // Everything sub-zero spawns (and `tag_env_here` in this process) carries the run id.
    // SAFETY: still single-threaded.
    unsafe { std::env::set_var(ENV_RUN, &run_id) };

    let mut cfg = Config::from_env();
    cfg.run = Some(run_id);
    #[cfg(target_os = "macos")]
    let by_service = launchd::started_by_launchd();
    #[cfg(target_os = "linux")]
    let by_service = systemd::started_by_systemd();
    cfg.launchd = by_service;
    std::fs::create_dir_all(cfg.subzero_dir()).with_context(|| format!("creating {}", cfg.subzero_dir().display()))?;

    let filter = match &log {
        Some(f) => EnvFilter::new(f),
        None => EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
    };
    if cfg!(target_os = "macos") && cfg.launchd {
        // launchd already sends stdout/stderr to subzero.log.
        tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(std::io::stderr).init();
    } else {
        let log_path = cfg.subzero_dir().join("subzero.log");
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::io::stderr.and(std::sync::Mutex::new(file)))
            .init();
    }

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let res = rt.block_on(async move {
        let handle = SubZero::start(cfg).await?;
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        tokio::select! {
            _ = handle.wait() => {}
            _ = term.recv() => { tracing::info!("SIGTERM"); handle.shutdown().await }
            _ = int.recv() => { tracing::info!("SIGINT"); handle.shutdown().await }
        }
        anyhow::Ok(())
    });
    rt.shutdown_timeout(Duration::from_secs(2));
    res.map(|()| 0)
}

fn data_dir(home: Option<PathBuf>) -> PathBuf { home.unwrap_or_else(mlc_protocol::paths::data_dir) }

/// The daemon scripts, with mlcd enabled. The scripts exist from the first start on, but only this enables one.
fn prepare(data_dir: &Path) -> anyhow::Result<i32> {
    let set = mlc_subzero::daemons::DaemonSet::new(data_dir.join("daemons"));
    set.ensure_defaults()?;
    set.enable("mlcd")?;
    println!("enabled daemon mlcd ({})", set.script_path("mlcd").display());
    Ok(0)
}

fn install(home: Option<PathBuf>, service: InstallArgs) -> anyhow::Result<i32> {
    #[cfg(target_os = "linux")]
    if !systemd::booted() {
        bail!(systemd::NO_SYSTEMD);
    }
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("cannot locate the subzero binary")?;
    #[cfg(target_os = "linux")]
    if service.system {
        return install_system(home, service, &exe);
    }
    #[cfg(target_os = "linux")]
    if service::installed() == Some(Kind::System) {
        bail!("sub-zero is a service of this system already ({})", service::unit_file(Kind::System).display());
    }
    let InstallArgs { .. } = service;
    let data_dir = data_dir(home);
    // Run from inside a release (`releases/<id>/bin/subzero`, what §7.9 tells the user to do after an update),
    // the LaunchAgent must name the stable `releases/current/bin/subzero`: a versioned directory goes away when
    // old releases are pruned, and sub-zero would then never move on to a newer release.
    let exe = mlc_subzero::releases::launch_agent_binary(&data_dir, &exe);
    prepare(&data_dir)?;
    warn_without_mlcd(&exe);

    #[cfg(target_os = "macos")]
    {
        launchd::install(&exe, &data_dir)?;
        println!("installed LaunchAgent {LAUNCHD_LABEL} ({})", mlc_protocol::paths::launch_agent_plist().display());
        let hint = format!("launchctl print gui/$(id -u)/{LAUNCHD_LABEL}");
        wait_until_running(&data_dir, &socket_for(&data_dir), &hint)
    }
    #[cfg(target_os = "linux")]
    {
        let exe = systemd::stable_binary(&exe);
        // systemd starts it in another folder than this one.
        let home = std::path::absolute(&data_dir)?;
        systemd::install(&systemd::Unit { subzero: exe, home: Some(home), scope: systemd::Scope::User })?;
        println!("installed the systemd service {} ({})", service::UNIT, service::unit_file(Kind::User).display());
        if !systemd::lingers() {
            println!("it ends when you log out; to keep it running: loginctl enable-linger");
        }
        wait_for_service(Kind::User, &data_dir, &socket_for(&data_dir))
    }
}

fn warn_without_mlcd(subzero: &Path) {
    let mlcd = subzero.with_file_name("mlcd");
    if !mlcd.is_file() {
        println!("warning: {} not found; mlcd.bash runs \"$MLC_BIN_DIR/mlcd\" and will fail until it exists", mlcd.display());
    }
}

fn wait_until_running(data_dir: &Path, socket: &Path, hint: &str) -> anyhow::Result<i32> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match query_status(socket) {
            Ok(st) => {
                println!("sub-zero is running (pid {}, run {}) on {}", st.pid, st.run, socket.display());
                return Ok(0);
            }
            Err(e) if Instant::now() >= deadline => {
                eprintln!("sub-zero did not answer on {} yet: {e:#}", socket.display());
                eprintln!("check {} and `{hint}`", data_dir.join("subzero/subzero.log").display());
                return Ok(1);
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// `install --system`, for an installer. Safe to repeat: after an update of the programs it starts the new ones.
#[cfg(target_os = "linux")]
fn install_system(home: Option<PathBuf>, args: InstallArgs, exe: &Path) -> anyhow::Result<i32> {
    use std::os::unix::process::CommandExt;
    // SAFETY: geteuid never fails.
    if unsafe { libc::geteuid() } != 0 {
        bail!("a service of the system can be set up only by root: run this with sudo");
    }
    let user = args.user.unwrap_or_default();
    let request = systemd::SystemRequest { user: user.clone(), env_file: args.env_file.clone(), home };
    let plan = request.plan()?;
    let exe = systemd::stable_binary(&mlc_subzero::releases::launch_agent_binary(&plan.home, exe));
    systemd::make_home(&plan.home, &plan.account)?;
    // As that user, so that nothing in their folder belongs to root; it also shows that they can run the program.
    let done = std::process::Command::new(&exe)
        .arg("prepare")
        .arg("--home")
        .arg(&plan.home)
        .uid(plan.account.uid)
        .gid(plan.account.gid)
        .current_dir("/")
        .status()
        .with_context(|| format!("running {} as {user}", exe.display()))?;
    if !done.success() {
        bail!("{user} cannot prepare {}", plan.home.display());
    }
    warn_without_mlcd(&exe);

    let scope = systemd::Scope::System { user: user.clone(), env_file: args.env_file };
    systemd::install(&systemd::Unit { subzero: exe, home: plan.home_in_unit.then(|| plan.home.clone()), scope })?;
    println!("installed the systemd service {} ({}), as {user}", service::UNIT, service::unit_file(Kind::System).display());
    wait_for_service(Kind::System, &plan.home, &plan.socket)
}

#[cfg(target_os = "linux")]
fn wait_for_service(kind: Kind, data_dir: &Path, socket: &Path) -> anyhow::Result<i32> {
    let log = if kind == Kind::User { "journalctl --user -u malachite" } else { "journalctl -u malachite" };
    let code = wait_until_running(data_dir, socket, log)?;
    // One that somebody started by hand answers on the same socket and keeps ours from starting.
    if let Ok(st) = query_status(socket)
        && systemd::status(kind).pid != Some(st.pid)
    {
        eprintln!("but it is not the one of the service: end the sub-zero with pid {}, then the service takes over", st.pid);
        return Ok(1);
    }
    Ok(code)
}

#[cfg(target_os = "macos")]
fn uninstall(_: UninstallArgs) -> anyhow::Result<i32> {
    launchd::uninstall()?;
    println!("removed LaunchAgent {LAUNCHD_LABEL}; sub-zero and everything it ran were stopped");
    Ok(0)
}

#[cfg(target_os = "linux")]
fn uninstall(args: UninstallArgs) -> anyhow::Result<i32> {
    let kind = if args.system { Kind::System } else { Kind::User };
    let unit = service::unit_file(kind);
    if !unit.exists() {
        if service::installed() == Some(Kind::System) {
            bail!("sub-zero is a service of this system: remove it as root with `subzero uninstall --system`");
        }
        println!("there is no systemd service {} to remove", unit.display());
        return Ok(0);
    }
    systemd::uninstall(kind)?;
    println!("removed the systemd service {}; sub-zero and everything it ran were stopped", service::UNIT);
    Ok(0)
}

#[cfg(target_os = "macos")]
fn service_state() -> (&'static str, serde_json::Value, String) {
    let ld = launchd::status();
    let (installed, running, pid) = match &ld {
        LaunchdStatus::NotInstalled => (false, false, None),
        LaunchdStatus::Installed { running, pid } => (true, *running, *pid),
    };
    let v = serde_json::json!({ "installed": installed, "running": running, "pid": pid,
                                "plist": mlc_protocol::paths::launch_agent_plist() });
    ("launch_agent", v, format!("LaunchAgent: {}", state_text(installed, running, pid)))
}

/// Name for `--json`, the state for it, and the line for people.
#[cfg(target_os = "linux")]
fn service_state() -> (&'static str, serde_json::Value, String) {
    let kind = service::installed();
    let st = kind.map(systemd::status).unwrap_or_default();
    let unit = service::unit_file(kind.unwrap_or(Kind::User));
    let of = if kind == Some(Kind::System) { "system" } else { "user" };
    let v = serde_json::json!({ "installed": kind.is_some(), "running": st.running, "pid": st.pid, "kind": of, "unit": unit });
    let line = match kind {
        None if !systemd::booted() => format!("systemd service: {}", systemd::NO_SYSTEMD),
        _ => format!("systemd service of the {of}: {}", state_text(kind.is_some(), st.running, st.pid)),
    };
    ("service", v, line)
}

fn state_text(installed: bool, running: bool, pid: Option<u32>) -> String {
    if !installed {
        return "not installed (run `mlc subzero install`)".into();
    }
    let pid = pid.map(|p| format!(" (pid {p})")).unwrap_or_default();
    format!("installed, {}{pid}", if running { "running" } else { "not running" })
}

fn status(json: bool) -> anyhow::Result<i32> {
    let (name, state, line) = service_state();
    let socket = mlc_protocol::paths::subzero_socket();
    let sz = query_status(&socket);
    if json {
        let v = serde_json::json!({
            name: state,
            "socket": socket,
            "status": sz.as_ref().ok(),
            "error": sz.as_ref().err().map(|e| format!("{e:#}")),
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        println!("{line}");
        match &sz {
            Ok(st) => println!(
                "sub-zero {}: run {}, pid {}, {} processes ({} overdue, {} unbounded){}",
                st.version,
                st.run,
                st.pid,
                st.procs,
                st.overdue,
                st.unbounded,
                if st.launchd { "" } else { NOT_BY_SERVICE }
            ),
            Err(e) => println!("sub-zero: not answering on {}: {e:#}", socket.display()),
        }
    }
    Ok(if sz.is_ok() { 0 } else { 1 })
}

const NOT_BY_SERVICE: &str = if cfg!(target_os = "macos") { ", not started by launchd" } else { ", not started by systemd" };

fn socket_for(data_dir: &Path) -> PathBuf {
    match std::env::var_os("MLC_SUBZERO_SOCKET") {
        Some(p) => PathBuf::from(p),
        None => data_dir.join("subzero.sock"),
    }
}

/// Minimal blocking client: Hello + Status, 5 s timeouts.
fn query_status(socket: &Path) -> anyhow::Result<SzStatus> {
    let mut s = std::os::unix::net::UnixStream::connect(socket).with_context(|| format!("connecting {}", socket.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    let hello = SzRequest::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, client: "subzero-cli".into() };
    for (id, request) in [(1u64, hello), (2, SzRequest::Status)] {
        wire::write_frame_blocking(&mut s, &SzClientFrame { id, request })?;
        loop {
            match wire::read_frame_blocking::<_, SzServerFrame>(&mut s)? {
                Some(SzServerFrame::Response { id: rid, result }) if rid == id => match result? {
                    SzResponse::Status(st) => return Ok(st),
                    SzResponse::Hello { .. } => break,
                    other => bail!("unexpected answer: {other:?}"),
                },
                Some(_) => continue,
                None => bail!("sub-zero closed the connection"),
            }
        }
    }
    bail!("no status answer")
}
