//! `subzero` — Malachite's init system.
//!
//! ```text
//! subzero run                 # what launchd runs (RunAtLoad + KeepAlive)
//! subzero install|uninstall   # LaunchAgent (also via `mlc subzero install`)
//! subzero status
//! ```
//!
//! `install` / `uninstall` do not ask for confirmation: running them is the
//! explicit user action (`mlc subzero install` explains and asks first).

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};
use mlc_protocol::subzero::*;
use mlc_protocol::wire;
use mlc_subzero::launchd::{self, LaunchdStatus};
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
    /// Supervise (what the LaunchAgent runs). Refuses to start if another sub-zero answers.
    Run {
        /// Data dir (default: $MLC_HOME or ~/Library/Application Support/malachite).
        #[arg(long)]
        home: Option<PathBuf>,
        /// Log filter (overrides RUST_LOG), e.g. `info,mlc_subzero=debug`.
        #[arg(long)]
        log: Option<String>,
    },
    /// Install and load the LaunchAgent, write and enable `daemons/mlcd.bash`.
    Install {
        /// Accepted for scripts; install never prompts.
        #[arg(long, short)]
        yes: bool,
        /// Data dir to supervise (default: $MLC_HOME or the default data dir).
        #[arg(long)]
        home: Option<PathBuf>,
    },
    /// Unload and remove the LaunchAgent (stops sub-zero and everything it runs).
    Uninstall {
        /// Accepted for scripts; uninstall never prompts.
        #[arg(long, short)]
        yes: bool,
    },
    /// LaunchAgent state and, if sub-zero is running, its status.
    Status {
        #[arg(long)]
        json: bool,
    },
}

fn main() {
    if let Some(code) = identity_flags(|| mlc_protocol::build::current("subzero")) {
        std::process::exit(code);
    }
    let cli = Cli::parse();
    let res = match cli.cmd {
        Cmd::Run { home, log } => run(home, log),
        Cmd::Install { yes: _, home } => install(home),
        Cmd::Uninstall { yes: _ } => uninstall(),
        Cmd::Status { json } => status(json),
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
    cfg.launchd = launchd::started_by_launchd();
    std::fs::create_dir_all(cfg.subzero_dir()).with_context(|| format!("creating {}", cfg.subzero_dir().display()))?;

    let filter = match &log {
        Some(f) => EnvFilter::new(f),
        None => EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
    };
    if cfg.launchd {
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

fn install(home: Option<PathBuf>) -> anyhow::Result<i32> {
    let data_dir = data_dir(home);
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("cannot locate the subzero binary")?;
    // Run from inside a release (`releases/<id>/bin/subzero`, what §7.9 tells the user to do after an update),
    // the LaunchAgent must name the stable `releases/current/bin/subzero`: a versioned directory goes away when
    // old releases are pruned, and sub-zero would then never move on to a newer release.
    let exe = mlc_subzero::releases::launch_agent_binary(&data_dir, &exe);
    let bin_dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();

    let set = mlc_subzero::daemons::DaemonSet::new(data_dir.join("daemons"));
    set.ensure_defaults()?;
    set.enable("mlcd")?;
    println!("enabled daemon mlcd ({})", set.script_path("mlcd").display());
    if !bin_dir.join("mlcd").is_file() {
        println!("warning: {} not found; mlcd.bash runs \"$MLC_BIN_DIR/mlcd\" and will fail until it exists", bin_dir.join("mlcd").display());
    }

    launchd::install(&exe, &data_dir)?;
    println!("installed LaunchAgent {LAUNCHD_LABEL} ({})", mlc_protocol::paths::launch_agent_plist().display());

    let socket = socket_for(&data_dir);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match query_status(&socket) {
            Ok(st) => {
                println!("sub-zero is running (pid {}, run {}) on {}", st.pid, st.run, socket.display());
                return Ok(0);
            }
            Err(e) if Instant::now() >= deadline => {
                eprintln!("sub-zero did not answer on {} yet: {e:#}", socket.display());
                eprintln!("check {} and `launchctl print gui/$(id -u)/{LAUNCHD_LABEL}`", data_dir.join("subzero/subzero.log").display());
                return Ok(1);
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn uninstall() -> anyhow::Result<i32> {
    launchd::uninstall()?;
    println!("removed LaunchAgent {LAUNCHD_LABEL}; sub-zero and everything it ran were stopped");
    Ok(0)
}

fn status(json: bool) -> anyhow::Result<i32> {
    let ld = launchd::status();
    let socket = mlc_protocol::paths::subzero_socket();
    let sz = query_status(&socket);
    if json {
        let (installed, running, pid) = match &ld {
            LaunchdStatus::NotInstalled => (false, false, None),
            LaunchdStatus::Installed { running, pid } => (true, *running, *pid),
        };
        let v = serde_json::json!({
            "launch_agent": { "installed": installed, "running": running, "pid": pid,
                              "plist": mlc_protocol::paths::launch_agent_plist() },
            "socket": socket,
            "status": sz.as_ref().ok(),
            "error": sz.as_ref().err().map(|e| format!("{e:#}")),
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        match &ld {
            LaunchdStatus::NotInstalled => println!("LaunchAgent: not installed (run `mlc subzero install`)"),
            LaunchdStatus::Installed { running, pid } => println!(
                "LaunchAgent: installed, {}{}",
                if *running { "running" } else { "not running" },
                pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
            ),
        }
        match &sz {
            Ok(st) => println!(
                "sub-zero {}: run {}, pid {}, {} processes ({} overdue, {} unbounded){}",
                st.version,
                st.run,
                st.pid,
                st.procs,
                st.overdue,
                st.unbounded,
                if st.launchd { "" } else { ", not started by launchd" }
            ),
            Err(e) => println!("sub-zero: not answering on {}: {e:#}", socket.display()),
        }
    }
    Ok(if sz.is_ok() { 0 } else { 1 })
}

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
