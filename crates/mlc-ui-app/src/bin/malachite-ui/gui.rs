//! The GPUI desktop client proper, shared by the `malachite-ui` binary (what
//! sub-zero supervises) and the `malachite` launcher (which runs it in-process
//! for `--mock`).
//!
//! ```text
//! malachite-ui [--mock [--empty]] [--socket PATH] [--no-autostart]
//! ```
//! `--mock` (or `MLC_UI_MOCK=1`) runs on in-memory showcase data (`--empty`:
//! no projects at all); otherwise the app
//! talks to `mlcd` over its Unix socket (`MLC_SOCKET` / `--socket`), starting
//! the daemon if nothing is listening.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{App, TaskExt as _};
use mlc_ui_state::{DaemonOptions, DaemonSource, DataSource};

pub const USAGE: &str = "\
malachite — multi-agent coding harness (desktop client)

USAGE:
    malachite [OPTIONS]       Ask sub-zero to start (or focus) the supervised UI
    malachite-ui [OPTIONS]    The UI itself (what sub-zero runs)

OPTIONS:
    --mock            Use in-memory demo data instead of the daemon (also MLC_UI_MOCK=1).
                      `malachite --mock` runs the UI directly, without sub-zero (development).
    --empty           With --mock: start without demo projects
    --socket <PATH>   Daemon socket (default: $MLC_SOCKET or <data dir>/mlcd.sock)
    --no-autostart    Do not start mlcd when it is not running
    -h, --help        Print this help
    -V, --version     Print the version
";

#[derive(Debug, Default, PartialEq)]
pub struct Args {
    pub mock: bool,
    /// With `mock`: start on an empty mock (no projects).
    pub empty: bool,
    pub socket: Option<PathBuf>,
    pub no_autostart: bool,
}

pub enum Parsed {
    Run(Args),
    Exit(String),
}

pub fn parse_args(args: impl IntoIterator<Item = String>, env_mock: Option<&str>) -> Result<Parsed, String> {
    let mut out = Args {
        mock: env_mock.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
        ..Args::default()
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--mock" => out.mock = true,
            "--empty" => out.empty = true,
            "--no-autostart" => out.no_autostart = true,
            "--socket" => out.socket = Some(it.next().ok_or("--socket needs a path")?.into()),
            s if s.starts_with("--socket=") => out.socket = Some(s["--socket=".len()..].into()),
            "-h" | "--help" => return Ok(Parsed::Exit(USAGE.to_string())),
            "-V" | "--version" => return Ok(Parsed::Exit(format!("malachite {}", env!("CARGO_PKG_VERSION")))),
            other => return Err(format!("unknown argument `{other}`\n\n{USAGE}")),
        }
    }
    Ok(Parsed::Run(out))
}

fn make_source(args: &Args) -> Arc<dyn DataSource> {
    if args.mock {
        tracing::info!("using mock data{}", if args.empty { " (empty)" } else { "" });
        return Arc::new(mlc_ui_app::mock_source(args.empty));
    }
    if args.empty {
        // Forwarded untouched by the launcher; only meaningful with --mock.
        tracing::warn!("--empty is ignored without --mock");
    }
    let mut opts = DaemonOptions::default();
    if let Some(s) = &args.socket {
        opts.socket = s.clone();
    }
    opts.autostart = !args.no_autostart;
    tracing::info!("connecting to mlcd at {}", opts.socket.display());
    match DaemonSource::with_options(opts) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::error!("cannot start the daemon connection thread ({e}); using mock data");
            Arc::new(mlc_ui_app::mock_source(false))
        }
    }
}

pub fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,naga=warn,wgpu=warn"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();
}

/// Run the app until the user quits.
pub fn run(args: Args) {
    // The theme crate owns the brand assets (`mark.svg`, …) and the fonts
    // (`mlc_ui_theme::init`, called by `mlc_ui_app::init`, loads them).
    gpui_platform::application().with_assets(mlc_ui_theme::assets::Assets).run(move |cx: &mut App| {
        mlc_ui_app::init(make_source(&args), cx);
        // sub-zero restarts the UI with SIGTERM: quit cleanly so terminal
        // sessions end and the layout is saved.
        mlc_ui_app::quit_on_termination_signals(cx);
        mlc_ui_app::start_watchers(cx);
        mlc_ui_app::open_main_window(cx).detach_and_log_err(cx);
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], env: Option<&str>) -> Result<Parsed, String> {
        parse_args(args.iter().map(|s| s.to_string()), env)
    }

    fn run_args(args: &[&str], env: Option<&str>) -> Args {
        match parse(args, env) {
            Ok(Parsed::Run(a)) => a,
            _ => panic!("expected run"),
        }
    }

    #[test]
    fn args() {
        assert_eq!(run_args(&[], None), Args::default());
        assert!(run_args(&["--mock"], None).mock);
        assert!(run_args(&[], Some("1")).mock);
        assert!(run_args(&[], Some("TRUE")).mock);
        assert!(!run_args(&[], Some("0")).mock);
        assert_eq!(run_args(&["--socket", "/tmp/s.sock"], None).socket, Some("/tmp/s.sock".into()));
        assert_eq!(run_args(&["--socket=/x"], None).socket, Some("/x".into()));
        assert!(run_args(&["--no-autostart"], None).no_autostart);
        let empty = run_args(&["--mock", "--empty"], None);
        assert!(empty.mock && empty.empty);
        assert!(!run_args(&["--mock"], None).empty);
        // Accepted (and ignored) without --mock so the launcher can forward args untouched.
        assert!(run_args(&["--empty"], None).empty);
        assert!(matches!(parse(&["--help"], None), Ok(Parsed::Exit(_))));
        assert!(parse(&["--socket"], None).is_err());
        assert!(parse(&["--bogus"], None).is_err());
    }
}
