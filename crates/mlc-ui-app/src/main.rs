//! `malachite` — launcher for the desktop client.
//!
//! ```text
//! malachite [--mock [--empty]] [--socket PATH] [--no-autostart]
//! ```
//! The UI itself is `malachite-ui`, owned by sub-zero (versioned builds, hot
//! swap, rollback on a crash). This launcher connects to sub-zero, sends
//! `SzRequest::LaunchUi { args }` (start, or no-op if the UI is already
//! running) and exits. Without sub-zero, Malachite refuses to run: the error
//! explains how to install it (`mlc subzero install`).
//!
//! `--mock` (or `MLC_UI_MOCK=1`) is a development convenience: the UI runs
//! right here, in-process, on in-memory demo data (`--empty`: no projects),
//! without sub-zero. (It runs the same code as `malachite-ui`, so
//! `cargo run --bin malachite -- --mock` never starts a stale or missing
//! sibling binary.)

#[path = "bin/malachite-ui/gui.rs"]
mod gui;

use mlc_client::subzero::SzClient;
use mlc_protocol::subzero::SzRequest;
use std::time::Duration;

// The identity `mlc_protocol::build::read_embedded` finds in this file without running it.
mlc_protocol::embed_build_info!("malachite");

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
                eprintln!("malachite: cannot print the build info: {e}");
                return Some(1);
            }
        }
    } else {
        println!("{} {} ({})", info.component, info.version, info.commit);
    }
    Some(0)
}

/// How long to wait for the sub-zero socket (launchd may still be starting it).
const CONNECT_WAIT: Duration = Duration::from_secs(3);
/// One-shot request deadline.
const REQUEST_DEADLINE: Duration = Duration::from_secs(30);

fn main() {
    if let Some(code) = identity_flags(|| mlc_protocol::build::current("malachite")) {
        std::process::exit(code);
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match gui::parse_args(argv.clone(), std::env::var("MLC_UI_MOCK").ok().as_deref()) {
        Ok(gui::Parsed::Run(a)) => a,
        Ok(gui::Parsed::Exit(msg)) => {
            println!("{msg}");
            return;
        }
        Err(e) => {
            eprintln!("malachite: {e}");
            std::process::exit(2);
        }
    };
    if args.mock {
        gui::init_logging();
        gui::run(args);
        return;
    }
    if let Err(e) = launch(argv) {
        eprintln!("malachite: {e}");
        std::process::exit(1);
    }
}

/// Connect to sub-zero and ask it to start the supervised UI.
fn launch(args: Vec<String>) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the async runtime: {e}"))?;
    rt.block_on(async {
        let client = mlc_client::subzero::require("malachite", CONNECT_WAIT).await.map_err(|e| e.to_string())?;
        request_launch(&client, args, REQUEST_DEADLINE).await
    })
}

async fn request_launch(client: &SzClient, args: Vec<String>, deadline: Duration) -> Result<(), String> {
    match tokio::time::timeout(deadline, client.call(SzRequest::LaunchUi { args })).await {
        Err(_) => Err(format!("sub-zero did not answer within {}s", deadline.as_secs())),
        Ok(Err(e)) => Err(format!("sub-zero could not start the UI: {e}")),
        Ok(Ok(_)) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::RpcError;
    use mlc_protocol::subzero::*;
    use mlc_protocol::wire;

    /// A fake sub-zero on one end of a socket pair: answers Hello, then
    /// `LaunchUi` with `answer`, recording the args it was sent.
    async fn fake_subzero(
        answer: Result<SzResponse, RpcError>,
    ) -> (SzClient, tokio::task::JoinHandle<Option<Vec<String>>>) {
        let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            let (mut rd, mut wr) = theirs.into_split();
            let mut launched = None;
            while let Ok(Some(f)) = wire::read_frame::<_, SzClientFrame>(&mut rd).await {
                let result = match f.request {
                    SzRequest::Hello { .. } => {
                        Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "test".into(), build: None })
                    }
                    SzRequest::LaunchUi { args } => {
                        launched = Some(args);
                        answer.clone()
                    }
                    other => Err(RpcError::bad_request(format!("unexpected {other:?}"))),
                };
                let frame = SzServerFrame::Response { id: f.id, result };
                if wire::write_frame(&mut wr, &frame).await.is_err() {
                    break;
                }
            }
            launched
        });
        let client = SzClient::from_stream(ours, "malachite").await.unwrap();
        (client, server)
    }

    #[tokio::test]
    async fn sends_launch_ui_with_args() {
        let (client, server) = fake_subzero(Ok(SzResponse::Ok)).await;
        let args = vec!["--socket".to_string(), "/x.sock".to_string()];
        request_launch(&client, args.clone(), Duration::from_secs(5)).await.unwrap();
        drop(client);
        assert_eq!(server.await.unwrap(), Some(args));
    }

    #[tokio::test]
    async fn reports_launch_errors() {
        let (client, server) = fake_subzero(Err(RpcError::internal("no UI build"))).await;
        let err = request_launch(&client, vec![], Duration::from_secs(5)).await.unwrap_err();
        assert!(err.contains("no UI build"), "{err}");
        drop(client);
        server.await.unwrap();
    }
}
