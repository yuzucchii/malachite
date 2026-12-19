//! REVIEW of the integration of the update system (mlc half): how `mlc` answers its identity flags and how it
//! reads the feed that mlcd was told about. Every `mlc` runs with `MLC_HOME`/`HOME` in a temp dir and the
//! sockets in it; nothing outside it is touched.

use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

fn mlc(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", home)
        .env("HOME", home)
        .env("MLC_SUBZERO", "inproc")
        .env("MLC_SUBZERO_SOCKET", home.join("sz.sock"))
        .env("MLC_SOCKET", home.join("mlcd.sock"))
        .env("PATH", home.join("no-tools"))
        .env("NO_COLOR", "1")
        .env_remove("MLC_UPDATE_URL")
        .env_remove("MLC_UPDATE_FEED_DIR")
        .env_remove("MLC_UPDATE_CHANNEL")
        .stdin(std::process::Stdio::null());
    c
}

/// A fake mlcd that answers `Hello` and `GetSetting` only.
async fn serve(stream: UnixStream, url: String) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let result = match frame.request {
            Request::Hello { .. } => Ok(Response::Hello {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: "0.1.0-fake".into(),
                build: Some(mlc_protocol::build::current("mlcd")),
            }),
            Request::GetSetting { key } if key == "updates.url" => Ok(Response::Setting(Some(serde_json::Value::String(url.clone())))),
            Request::GetSetting { .. } => Ok(Response::Setting(None)),
            other => Err(RpcError::bad_request(format!("fake mlcd does not handle {other:?}"))),
        };
        if write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result }).await.is_err() {
            break;
        }
    }
}

/// mlcd accepts `updates.url = file:///dir` (local mirrors; `make_feed` in mlc-daemon, and the GUI's Check now
/// works on it). `mlc update check` reads the same setting and must not turn it into a hard error about the
/// scheme: it has the directory feed (`FileFeed`) at hand.
#[tokio::test]
async fn a_file_feed_url_in_mlcds_settings_is_not_refused_by_the_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    let feed = home.join("feed");
    std::fs::create_dir_all(&feed).unwrap();
    let listener = UnixListener::bind(home.join("mlcd.sock")).unwrap();
    let url = format!("file://{}", feed.display());
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve(s, url.clone()));
        }
    });
    let cmd = {
        let mut c = tokio::process::Command::from(mlc(&home));
        c.args(["update", "check"]).kill_on_drop(true);
        c
    };
    let mut cmd = cmd;
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output()).await.expect("mlc timed out").unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("scheme file is not accepted") && !stderr.contains("https only"),
        "mlcd's own feed setting was refused by `mlc update check`: {stderr}"
    );
}
