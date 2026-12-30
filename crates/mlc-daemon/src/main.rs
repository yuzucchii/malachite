//! `mlcd [--socket P] [--home P]` — the Malachite daemon.
//! Logs to `<data dir>/mlcd.log` and stderr (`RUST_LOG` / `--log` filter).

use clap::Parser;
use mlc_daemon::{Daemon, DaemonConfig};
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::writer::MakeWriterExt;

// The identity `mlc_protocol::build::read_embedded` finds in this file without running it.
mlc_protocol::embed_build_info!("mlcd");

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
                eprintln!("mlcd: cannot print the build info: {e}");
                return Some(1);
            }
        }
    } else {
        println!("{} {} ({})", info.component, info.version, info.commit);
    }
    Some(0)
}

#[derive(Parser, Debug)]
#[command(name = "mlcd", version, about = "Malachite daemon")]
struct Args {
    /// Unix socket to serve (default: $MLC_SOCKET or <data dir>/mlcd.sock).
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Data dir (default: $MLC_HOME or ~/Library/Application Support/malachite).
    #[arg(long)]
    home: Option<PathBuf>,
    /// Log filter (overrides RUST_LOG), e.g. `info,mlc_daemon=debug`.
    #[arg(long)]
    log: Option<String>,
    /// Run agent commands without sandbox-exec (not recommended). Has no effect on Linux.
    #[arg(long)]
    no_sandbox: bool,
    /// Do not let sandboxed agent commands reach the network.
    #[arg(long)]
    no_network: bool,
}

fn main() -> anyhow::Result<()> {
    // This program is also the one that tries to get out of the sandbox at the start (`jail::prove`).
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some(mlc_jail::PROBE_FLAG) {
        mlc_jail::probe_main();
    }
    if let Some(code) = identity_flags(|| {
        let mut b = mlc_protocol::build::current("mlcd");
        b.store_schema = mlc_store::SCHEMA_VERSION;
        b
    }) {
        std::process::exit(code);
    }
    let args = Args::parse();
    if let Some(home) = &args.home {
        // SAFETY: single-threaded here (before the runtime starts). Library
        // crates read MLC_HOME through mlc_protocol::paths.
        unsafe { std::env::set_var("MLC_HOME", home) };
    }
    #[cfg(target_os = "linux")]
    if let Some(path) = std::env::var_os("PATH").and_then(|p| mlc_daemon::jail::without_windows(&p)) {
        // SAFETY: single-threaded here.
        unsafe { std::env::set_var("PATH", path) };
    }
    let mut cfg = DaemonConfig::default();
    if let Some(s) = args.socket {
        // Library crates (the sandbox profiles) deny paths::socket_path(): make
        // it the socket actually served. SAFETY: single-threaded here.
        unsafe { std::env::set_var("MLC_SOCKET", &s) };
        cfg.socket = s;
    }
    cfg.sandbox = !args.no_sandbox;
    cfg.allow_network = !args.no_network;

    std::fs::create_dir_all(&cfg.data_dir)?;
    let file = mlc_daemon::logfile::LogFile::open(&cfg.data_dir.join("mlcd.log"))?;
    let filter = match &args.log {
        Some(f) => EnvFilter::new(f),
        None => EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::io::stderr.and(std::sync::Mutex::new(file)))
        .init();
    mlc_daemon::logfile::log_panics();
    mlc_daemon::open_files::raise();
    if cfg!(target_os = "linux") && (args.no_sandbox || std::env::var_os(mlc_claude_code::sandbox::CLAUDE_SANDBOX_ENV).is_some_and(|v| v == "0")) {
        tracing::warn!("--no-sandbox and {}=0 have no effect on Linux: agents run in the sandbox or not at all", mlc_claude_code::sandbox::CLAUDE_SANDBOX_ENV);
    }

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        let handle = Daemon::start(cfg).await?;
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = handle.wait() => {}
            _ = tokio::signal::ctrl_c() => handle.shutdown().await,
            _ = term.recv() => handle.shutdown().await,
        }
        anyhow::Ok(())
    })?;
    // Agent sessions may leave blocking tasks behind; don't wait for them.
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    Ok(())
}
