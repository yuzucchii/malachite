//! `MLC_ENGINE_SECRET=… mlc-engine --data <folder> [--port N]`

use clap::Parser;
use futures::FutureExt;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::spawn_blocking;
use tokio::time::{sleep, timeout};

/// Time for running requests to end after a signal, and then the same again to
/// save the indexes. `docker stop` kills after 10 seconds.
const PATIENCE: Duration = Duration::from_secs(4);

/// Serves Malachite repositories to the hub on this machine.
#[derive(Parser)]
#[command(name = "mlc-engine", version, after_help = "MLC_ENGINE_SECRET must hold the secret the hub sends (32 characters or more).")]
struct Args {
    /// Folder with one repository per project.
    #[arg(long, env = "MLC_ENGINE_DATA")]
    data: PathBuf,
    /// Port on 127.0.0.1. No other address is ever served.
    #[arg(long, env = "MLC_ENGINE_PORT", default_value_t = 7420)]
    port: u16,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_writer(std::io::stderr).init();
    let args = Args::parse();
    let secret = std::env::var("MLC_ENGINE_SECRET").unwrap_or_default();
    anyhow::ensure!(secret.len() >= 32, "set MLC_ENGINE_SECRET to 32 characters or more, e.g. from `openssl rand -hex 32`");
    raise_file_limit();
    let engine = mlc_engine::Engine::open(&args.data, &secret)?;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, args.port)).await?;
    tracing::info!("serving {} on http://{}", args.data.display(), listener.local_addr()?);

    let (mut term, mut int) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    let stop = async move {
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
    };
    let stop = stop.shared();
    let too_long = stop.clone().then(|_| sleep(PATIENCE));
    tokio::select! {
        ended = axum::serve(listener, mlc_engine::router(engine.clone())).with_graceful_shutdown(stop) => ended?,
        _ = too_long => tracing::warn!("stopping before every request has ended"),
    }
    match timeout(PATIENCE, spawn_blocking(move || engine.close())).await {
        Ok(closed) => closed?,
        Err(_) => tracing::warn!("stopping before every index is saved: the next start takes longer"),
    }
    // Returning would wait for work that still runs. What was confirmed is on disk.
    std::process::exit(0)
}

/// Every open repository and every upload holds a few files; many systems start
/// a program with a limit of 256.
fn raise_file_limit() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: both calls get a valid `rlimit`.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < 10_240 {
            limit.rlim_cur = limit.rlim_max.min(10_240);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}
