//! One `idb_companion` for one device, and its gRPC service over a unix socket.
use std::collections::VecDeque;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::mpsc;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tonic_prost::ProstCodec;

use crate::idb;
use crate::process::Process;

/// The companion ends by itself this long after its last request, should we die without killing it.
const IDLE_SHUTDOWN_S: &str = "60";

pub(crate) fn find() -> Option<PathBuf> {
    match std::env::var_os("MLC_IDB_COMPANION") {
        Some(set) => Some(PathBuf::from(set)),
        None => ["/opt/homebrew/bin/idb_companion", "/usr/local/bin/idb_companion"].iter().map(PathBuf::from).find(|p| p.is_file()),
    }
    .filter(|p| p.is_file())
}

/// A private directory for the socket, removed on drop. Socket paths hold 104 bytes at most.
struct SocketDir(PathBuf);

impl SocketDir {
    fn new() -> std::io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("mlcsim-{}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed), mlc_protocol::now_ms() % 100_000);
        let path = std::env::temp_dir().join(name);
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        // The companion's socket, then the directory. Failures leave an empty entry in the temp dir.
        let _ = std::fs::remove_file(self.0.join("s"));
        if let Err(e) = std::fs::remove_dir(&self.0) {
            tracing::debug!("socket directory not removed: {e}");
        }
    }
}

pub(crate) struct Companion {
    pub process: Process,
    pub client: Client,
    /// The last lines it wrote, for when it fails.
    said: Said,
    _dir: SocketDir,
}

impl Companion {
    /// Starts it and returns when it listens.
    pub async fn start(program: &std::path::Path, udid: &str) -> Result<Self, String> {
        let dir = SocketDir::new().map_err(|e| format!("no directory for the socket: {e}"))?;
        let socket = dir.0.join("s");
        let socket_arg = socket.to_str().ok_or("the temp directory's path is not text")?;
        let args = ["--udid", udid, "--grpc-domain-sock", socket_arg, "--idle-shutdown-time", IDLE_SHUTDOWN_S, "--log-level", "info"];
        let mut process = Process::spawn(program, &args, &format!("idb_companion {udid}"), None)
            .map_err(|e| format!("idb_companion could not be started: {e}"))?;
        let (Some(stdout), Some(stderr)) = (process.child.stdout.take(), process.child.stderr.take()) else {
            return Err("idb_companion has no output pipes".into());
        };
        let said = Said::default();
        let log = said.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(target: "idb_companion", "{line}");
                let mut log = log.0.lock().unwrap_or_else(|e| e.into_inner());
                log.push_back(line);
                if log.len() > 8 {
                    log.pop_front();
                }
            }
        });
        // It prints `{"grpc_path":…}` once the socket takes connections.
        let mut lines = BufReader::new(stdout).lines();
        let ready = tokio::time::timeout(Duration::from_secs(30), async {
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("grpc_path") {
                    return true;
                }
            }
            false
        })
        .await;
        if ready != Ok(true) {
            let why = said.last();
            process.stop().await;
            return Err(format!("idb_companion did not start: {why}"));
        }
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        let path = socket.clone();
        let channel = Endpoint::from_static("http://companion.invalid")
            .connect_with_connector(tower::service_fn(move |_: Uri| {
                let path = path.clone();
                async move { tokio::net::UnixStream::connect(path).await.map(hyper_util::rt::TokioIo::new) }
            }))
            .await
            .map_err(|e| format!("no connection to idb_companion: {e}"))?;
        Ok(Self { process, client: Client { channel }, said, _dir: dir })
    }

    pub fn said(&self) -> Said {
        self.said.clone()
    }
}

#[derive(Clone, Default)]
pub(crate) struct Said(Arc<Mutex<VecDeque<String>>>);

impl Said {
    /// The last line it wrote.
    pub fn last(&self) -> String {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).back().cloned().unwrap_or_else(|| "it said nothing".into())
    }
}

#[derive(Clone)]
pub(crate) struct Client {
    channel: Channel,
}

impl Client {
    async fn grpc(&self) -> Result<tonic::client::Grpc<Channel>, tonic::Status> {
        let mut grpc = tonic::client::Grpc::new(self.channel.clone()).max_decoding_message_size(64 << 20);
        grpc.ready().await.map_err(|e| tonic::Status::unavailable(e.to_string()))?;
        Ok(grpc)
    }

    /// The screen in points.
    pub async fn screen(&self) -> Result<(f32, f32), tonic::Status> {
        let codec: ProstCodec<idb::DescribeRequest, idb::DescribeResponse> = ProstCodec::default();
        let request = tonic::Request::new(idb::DescribeRequest::default());
        let reply = self.grpc().await?.unary(request, PathAndQuery::from_static(idb::DESCRIBE), codec).await?;
        reply
            .into_inner()
            .target_description
            .and_then(|t| t.screen_dimensions)
            .filter(|s| s.width_points > 0 && s.height_points > 0)
            .map(|s| (s.width_points as f32, s.height_points as f32))
            .ok_or_else(|| tonic::Status::internal("idb_companion did not say how large the screen is"))
    }

    /// The video lasts as long as the returned sender lives: ending the requests ends the stream.
    pub async fn video(
        &self,
        start: idb::VideoStart,
    ) -> Result<(mpsc::Sender<idb::VideoStreamRequest>, tonic::Streaming<idb::VideoStreamResponse>), tonic::Status> {
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(idb::VideoStreamRequest { start: Some(start) }).map_err(|e| tonic::Status::internal(e.to_string()))?;
        let codec: ProstCodec<idb::VideoStreamRequest, idb::VideoStreamResponse> = ProstCodec::default();
        let reply = self
            .grpc()
            .await?
            .streaming(tonic::Request::new(ReceiverStream::new(rx)), PathAndQuery::from_static(idb::VIDEO_STREAM), codec)
            .await?;
        Ok((tx, reply.into_inner()))
    }

    /// One `hid` call: events apply as they arrive; the answer comes when the sender is dropped.
    pub async fn hid(&self, events: mpsc::Receiver<idb::HidEvent>) -> Result<(), tonic::Status> {
        let codec: ProstCodec<idb::HidEvent, idb::HidResponse> = ProstCodec::default();
        self.grpc().await?.client_streaming(tonic::Request::new(ReceiverStream::new(events)), PathAndQuery::from_static(idb::HID), codec).await?;
        Ok(())
    }
}
