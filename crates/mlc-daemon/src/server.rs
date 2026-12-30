//! Unix-socket server: one task per connection, per-connection subscription
//! filtering of the event bus, requests handled concurrently.

use crate::core::Core;
use crate::handlers;
use mlc_protocol::wire;
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};
use tokio::task::AbortHandle;

/// Which events a connection receives.
#[derive(Default, Debug)]
pub(crate) struct Subs {
    all: bool,
    cats: HashSet<CategoryId>,
    /// The client's `Hello` lists `usage.v1`: it is sent `Event::UsageChanged` (an older client could not read it).
    usage: bool,
    /// The client's `Hello` lists `watch.v1`: it is sent `Event::WatchChanged` / `WatchRemoved` / `WatchFired`.
    watch: bool,
    /// The client's `Hello` lists `live-turn.v1`: it is sent `Event::MessageCut`.
    live_turn: bool,
    /// The client's `Hello` lists `pragma.v1`: it is sent `Event::WorkflowChanged` (docs/specs/pragma.md §4.6).
    pragma: bool,
    /// The client's `Hello` lists `storage.v1`: it is sent `Event::StorageChanged`.
    storage: bool,
    /// The client's `Hello` lists `setting-changed.v1`: it is sent `Event::SettingChanged`.
    settings: bool,
}

impl Subs {
    pub fn subscribe(&mut self, c: Option<CategoryId>) {
        match c {
            None => self.all = true,
            Some(c) => {
                self.cats.insert(c);
            }
        }
    }
    pub fn unsubscribe(&mut self, c: Option<CategoryId>) {
        match c {
            None => {
                self.all = false;
                self.cats.clear();
            }
            Some(c) => {
                self.cats.remove(&c);
            }
        }
    }
    pub fn any(&self) -> bool { self.all || !self.cats.is_empty() }
    pub fn wants(&self, ev: &Event) -> bool {
        if matches!(ev, Event::UsageChanged(_)) && !self.usage {
            return false;
        }
        if matches!(ev, Event::WatchChanged(_) | Event::WatchRemoved { .. } | Event::WatchFired { .. }) && !self.watch {
            return false;
        }
        if matches!(ev, Event::MessageCut { .. }) && !self.live_turn {
            return false;
        }
        if matches!(ev, Event::WorkflowChanged(_)) && !self.pragma {
            return false;
        }
        if matches!(ev, Event::StorageChanged(_)) && !self.storage {
            return false;
        }
        if matches!(ev, Event::SettingChanged { .. }) && !self.settings {
            return false;
        }
        match ev.category() {
            None => self.any(),
            Some(c) => self.all || self.cats.contains(&c),
        }
    }
}

/// The client announced `usage.v1` (clients list it among what they want; a peer daemon among what it provides).
fn speaks_usage(build: Option<&BuildInfo>) -> bool { speaks(build, mlc_protocol::build::caps::USAGE_V1) }

/// The client announced a capability (among what it wants, or a peer daemon among what it provides).
fn speaks(build: Option<&BuildInfo>, cap: &str) -> bool { build.is_some_and(|b| b.caps.iter().chain(&b.wants).any(|c| c == cap)) }

pub(crate) async fn accept_loop(core: Arc<Core>, listener: UnixListener) {
    // Usage holds: re-armed from the store, the ones whose reset passed while mlcd was down resume now.
    crate::usage::start(&core);
    let mut shutdown = core.shutdown_tx.subscribe();
    loop {
        tokio::select! {
            r = listener.accept() => match r {
                Ok((stream, _)) => match stream.peer_cred() {
                    Ok(peer) if is_owner(peer.uid()) => { tokio::spawn(connection(core.clone(), stream)); }
                    Ok(peer) => tracing::warn!("a program of another user (uid {}) was turned away", peer.uid()),
                    Err(e) => tracing::warn!("a client was turned away: who runs it is not known ({e})"),
                },
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            _ = async { let _ = shutdown.wait_for(|v| *v).await; } => break,
        }
    }
}

/// Only the person mlcd runs for may ask it anything, and the administrator, who can do as they like anyway. The socket's
/// file is closed to others too; this also holds when somebody opened it up.
fn is_owner(uid: u32) -> bool {
    // SAFETY: it only answers a number.
    uid == 0 || uid == unsafe { libc::geteuid() }
}

async fn connection(core: Arc<Core>, stream: UnixStream) {
    let (mut rd, mut wr) = stream.into_split();
    let (tx, mut out_rx) = mpsc::channel::<ServerFrame>(512);
    let subs = Arc::new(Mutex::new(Subs::default()));
    let mut shutdown = core.shutdown_tx.subscribe();

    let writer = tokio::spawn(async move {
        if let Err(e) = write_frames(&mut wr, &mut out_rx).await {
            tracing::debug!("client write: {e}");
        }
    });

    // On the bus from its first `Subscribe` on. Claude Code's tools ask over a connection each and never subscribe.
    let mut events: Option<AbortHandle> = None;

    let mut hello = false;
    let mut inflight: Vec<AbortHandle> = Vec::new();
    loop {
        let frame = tokio::select! {
            f = wire::read_frame::<_, serde_json::Value>(&mut rd) => f,
            _ = async { let _ = shutdown.wait_for(|v| *v).await; } => break,
        };
        let raw = match frame {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                tracing::debug!("client read: {e}");
                break;
            }
        };
        // A well-framed request this mlcd doesn't know (a newer client) gets an
        // error answer; dropping the connection would make the client
        // reconnect and resend it forever.
        let raw_id = raw.get("id").and_then(serde_json::Value::as_u64);
        let ClientFrame { id, request } = match serde_json::from_value::<ClientFrame>(raw) {
            Ok(f) => f,
            Err(e) => {
                let Some(id) = raw_id else { break };
                let msg = format!("unsupported request ({e}); this mlcd {} is older than the client", crate::DAEMON_VERSION);
                if tx.send(ServerFrame::Response { id, result: Err(RpcError::bad_request(msg)) }).await.is_err() {
                    break;
                }
                continue;
            }
        };
        let immediate = match &request {
            Request::Hello { client, build, .. } => {
                // Only logged (debug): a client is never refused for its build (docs/specs/updates.md §3.4).
                crate::hello::note_client(client, build.as_ref());
                subs.lock().usage = speaks_usage(build.as_ref());
                subs.lock().watch = speaks(build.as_ref(), mlc_protocol::build::caps::WATCH_V1);
                subs.lock().live_turn = speaks(build.as_ref(), mlc_protocol::build::caps::LIVE_TURN_V1);
                subs.lock().storage = speaks(build.as_ref(), mlc_protocol::build::caps::STORAGE_V1);
                subs.lock().settings = speaks(build.as_ref(), mlc_protocol::build::caps::SETTING_CHANGED_V1);
                subs.lock().pragma = speaks(build.as_ref(), mlc_protocol::build::caps::PRAGMA_V1);
                hello = true;
                Some(Ok(Response::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    daemon_version: crate::DAEMON_VERSION.into(),
                    build: Some(crate::hello::build_info()),
                }))
            }
            _ if !hello => Some(Err(RpcError::bad_request("the first request on a connection must be Hello"))),
            Request::Subscribe { category } => {
                subs.lock().subscribe(*category);
                events.get_or_insert_with(|| tokio::spawn(forward(core.bus.subscribe(), subs.clone(), tx.clone())).abort_handle());
                Some(Ok(Response::Ok))
            }
            Request::Unsubscribe { category } => {
                subs.lock().unsubscribe(*category);
                Some(Ok(Response::Ok))
            }
            _ => None,
        };
        if let Some(result) = immediate {
            if tx.send(ServerFrame::Response { id, result }).await.is_err() {
                break;
            }
            continue;
        }
        if matches!(request, Request::Shutdown) {
            let _ = tx.send(ServerFrame::Response { id, result: Ok(Response::Ok) }).await;
            // Let the writer flush the answer before tearing down.
            tokio::time::sleep(Duration::from_millis(20)).await;
            core.request_shutdown();
            continue;
        }
        inflight.retain(|h| !h.is_finished());
        let (core, tx) = (core.clone(), tx.clone());
        let task = tokio::spawn(async move {
            let result = handlers::handle(&core, request).await;
            if let Err(e) = &result {
                tracing::debug!("request {id} failed: {e}");
            }
            let _ = tx.send(ServerFrame::Response { id, result }).await;
        });
        inflight.push(task.abort_handle());
    }
    // The client is gone: abandon its pending requests (e.g. AuthorizeTool
    // waiting for a human; dropping it expires the permission request).
    for h in inflight {
        h.abort();
    }
    if let Some(events) = events {
        events.abort();
    }
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
}

/// The events a connection wants, from the bus to its writer.
async fn forward(mut bus: broadcast::Receiver<Event>, subs: Arc<Mutex<Subs>>, tx: mpsc::Sender<ServerFrame>) {
    loop {
        let event = match bus.recv().await {
            Ok(event) if subs.lock().wants(&event) => event,
            Err(broadcast::error::RecvError::Lagged(skipped)) if subs.lock().any() => Event::Lagged { skipped },
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if tx.send(ServerFrame::Event { event }).await.is_err() {
            return;
        }
    }
}

/// Most bytes / frames gathered into one socket write. A streaming turn queues hundreds of tiny delta frames
/// faster than a client reads them: one write per frame cost one syscall (and one client wakeup) each.
const BATCH_BYTES: usize = 256 * 1024;
const BATCH_FRAMES: usize = 256;

/// Append `value` as one frame (length prefix + JSON, the same bytes as `wire::encode`) to `buf`; `buf` is
/// unchanged on error.
fn append_frame<T: serde::Serialize>(buf: &mut Vec<u8>, value: &T) -> Result<(), wire::WireError> {
    let start = buf.len();
    buf.extend_from_slice(&[0; 4]);
    if let Err(e) = serde_json::to_writer(&mut *buf, value) {
        buf.truncate(start);
        return Err(e.into());
    }
    let len = buf.len() - start - 4;
    match u32::try_from(len) {
        Ok(n) if len <= wire::MAX_FRAME => {
            buf[start..start + 4].copy_from_slice(&n.to_be_bytes());
            Ok(())
        }
        _ => {
            buf.truncate(start);
            Err(wire::WireError::TooLarge(len))
        }
    }
}

/// Send the queued frames of a connection: whatever is already waiting goes out in one write, so a burst costs
/// one syscall per batch, and a lone frame is still written at once (nothing waits for company). The bytes on
/// the wire are identical to writing the frames one by one. A frame that cannot be encoded ends the connection
/// (as before) after the frames in front of it were sent.
async fn write_frames<W: tokio::io::AsyncWrite + Unpin>(wr: &mut W, rx: &mut mpsc::Receiver<ServerFrame>) -> Result<(), wire::WireError> {
    use tokio::io::AsyncWriteExt;
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    while let Some(first) = rx.recv().await {
        buf.clear();
        let mut failed = append_frame(&mut buf, &first).err();
        let mut frames = 1;
        while failed.is_none() && frames < BATCH_FRAMES && buf.len() < BATCH_BYTES {
            let Ok(next) = rx.try_recv() else { break };
            failed = append_frame(&mut buf, &next).err();
            frames += 1;
        }
        if !buf.is_empty() {
            wr.write_all(&buf).await?;
            wr.flush().await?;
        }
        if let Some(e) = failed {
            return Err(e);
        }
        // A one-off huge frame must not pin its memory for the life of the connection.
        if buf.capacity() > 4 * BATCH_BYTES {
            buf = Vec::with_capacity(4096);
        }
    }
    Ok(())
}

/// `Ok(())` if `socket` is free (removing a stale socket file); an error if
/// another daemon (or process) is listening on it.
pub(crate) async fn claim_socket(socket: &Path) -> anyhow::Result<()> {
    if std::fs::symlink_metadata(socket).is_err() {
        return Ok(());
    }
    let mut stream = match UnixStream::connect(socket).await {
        Ok(s) => s,
        Err(_) => {
            tracing::info!("removing stale socket {}", socket.display());
            std::fs::remove_file(socket)?;
            return Ok(());
        }
    };
    let probe = async {
        let hello = ClientFrame { id: 0, request: Request::Hello { protocol_version: PROTOCOL_VERSION, client: "mlcd-probe".into(), build: None } };
        wire::write_frame(&mut stream, &hello).await?;
        let f: Option<ServerFrame> = wire::read_frame(&mut stream).await?;
        anyhow::Ok(matches!(f, Some(ServerFrame::Response { result: Ok(Response::Hello { .. }), .. })))
    };
    match tokio::time::timeout(Duration::from_secs(2), probe).await {
        Ok(Ok(true)) => anyhow::bail!("another mlcd is already running on {}", socket.display()),
        _ => anyhow::bail!("{} is in use by another process", socket.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_owner_connects() {
        // SAFETY: it only answers a number.
        let me = unsafe { libc::geteuid() };
        assert!(is_owner(me) && is_owner(0));
        assert!(!is_owner(me + 1) && !is_owner(65534));
    }

    #[test]
    fn subscription_filter() {
        let a = CategoryId::new();
        let b = CategoryId::new();
        let ev = |c| Event::CategoryDeleted { id: c };
        let global = Event::Lagged { skipped: 1 };
        let mut s = Subs::default();
        assert!(!s.wants(&ev(a)) && !s.wants(&global));
        s.subscribe(Some(a));
        assert!(s.wants(&ev(a)) && !s.wants(&ev(b)) && s.wants(&global));
        s.subscribe(None);
        assert!(s.wants(&ev(b)));
        s.unsubscribe(Some(a));
        assert!(s.wants(&ev(a)), "still subscribed to all");
        s.unsubscribe(None);
        assert!(!s.wants(&ev(a)) && !s.wants(&global));
    }

    #[test]
    fn storage_changed_goes_only_to_clients_that_speak_storage_v1() {
        let ev = Event::StorageChanged(Default::default());
        let mut s = Subs::default();
        s.subscribe(None);
        assert!(!s.wants(&ev) && s.wants(&Event::Lagged { skipped: 1 }));
        s.storage = true;
        assert!(s.wants(&ev));
    }

    #[test]
    fn a_changed_setting_goes_only_to_clients_that_know_the_event() {
        let ev = Event::SettingChanged { key: "agents.spawn.enabled".into() };
        let mut s = Subs::default();
        s.subscribe(None);
        assert!(!s.wants(&ev));
        s.settings = true;
        assert!(s.wants(&ev));
    }

    #[test]
    fn usage_changed_goes_only_to_clients_that_speak_usage_v1() {
        let report = Event::UsageChanged(mlc_protocol::usage::UsageReport {
            provider: ProviderId::ClaudeCode,
            account: mlc_protocol::usage::SUBSCRIPTION.into(),
            meter: mlc_protocol::usage::UsageMeter::Windows { windows: Vec::new() },
            source: mlc_protocol::usage::MeterSource::Stream,
            observed_ms: 1,
        });
        let mut s = Subs::default();
        s.subscribe(None);
        assert!(!s.wants(&report) && s.wants(&Event::Lagged { skipped: 1 }));
        s.usage = true;
        assert!(s.wants(&report));

        assert!(!speaks_usage(None));
        let mut b = mlc_protocol::build::current("mlc");
        b.caps.clear();
        b.wants.clear();
        assert!(!speaks_usage(Some(&b)));
        b.wants.push(mlc_protocol::build::caps::USAGE_V1.into());
        assert!(speaks_usage(Some(&b)));
        b.wants.clear();
        b.caps.push(mlc_protocol::build::caps::USAGE_V1.into());
        assert!(speaks_usage(Some(&b)));
    }

    #[test]
    fn workflow_changed_goes_only_to_clients_that_speak_pragma_v1() {
        let category = CategoryId::new();
        let ev = Event::WorkflowChanged(WorkflowStatus::from_spec("wf_1".into(), category, None, &WorkflowSpec::default(), 1));
        let mut s = Subs::default();
        s.subscribe(Some(category));
        assert!(!s.wants(&ev) && s.wants(&Event::CategoryDeleted { id: category }));
        s.pragma = true;
        assert!(s.wants(&ev));
        // Of its own projects only, like every event.
        s.unsubscribe(Some(category));
        s.subscribe(Some(CategoryId::new()));
        assert!(!s.wants(&ev));
    }

    async fn say(s: &mut UnixStream, id: u64, request: Request) -> Response {
        wire::write_frame(s, &ClientFrame { id, request }).await.unwrap();
        loop {
            match wire::read_frame(s).await.unwrap().unwrap() {
                ServerFrame::Response { id: of, result } if of == id => return result.unwrap(),
                _ => {}
            }
        }
    }

    /// Every receiver of `bus` is a copy of each word and a task to wake (docs/perf.md): only who shows words has one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_word_goes_only_to_the_clients_that_watch() {
        const WORDS: usize = 500;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::DaemonConfig::with_data_dir(dir.path().join("data"));
        cfg.socket = dir.path().join("mlcd.sock");
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.path().join("no-claude-here"));
        let daemon = crate::Daemon::start(cfg).await.unwrap();
        let core = daemon.core.clone();
        assert_eq!(core.bus.receiver_count(), 0, "a listener of the daemon itself is on `signals`");

        // What Claude Code's tools talk through: it asks and never subscribes.
        let hello = || Request::Hello { protocol_version: PROTOCOL_VERSION, client: "bridge".into(), build: None };
        let mut bridge = UnixStream::connect(daemon.socket_path()).await.unwrap();
        say(&mut bridge, 1, hello()).await;
        assert_eq!(core.bus.receiver_count(), 0);

        let mut app = UnixStream::connect(daemon.socket_path()).await.unwrap();
        say(&mut app, 1, hello()).await;
        say(&mut app, 2, Request::Subscribe { category: None }).await;
        say(&mut app, 3, Request::Subscribe { category: Some(CategoryId::new()) }).await;
        assert_eq!(core.bus.receiver_count(), 1, "once, however often it subscribes");

        // The app gets every word; the daemon's own listeners hear that somebody writes, and how it ends.
        let mut own = core.signals.subscribe();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let category = match daemon.request(Request::CreateCategory { name: "p".into(), root }).await.unwrap() {
            Response::Category(c) => c.id,
            other => panic!("{other:?}"),
        };
        let channel = match daemon.request(Request::ListChannels { category }).await.unwrap() {
            Response::Channels(c) => c[0].id,
            other => panic!("{other:?}"),
        };
        let (id, room) = (MessageId::new(), Room::channel(channel));
        let parts = vec![Part::Text { text: String::new() }];
        let m = Message { id, category, room, author: Author::System, created_ms: 1, parts, status: MessageStatus::Streaming, place: Default::default() };
        core.publish(Event::MessageCreated(m));
        let begun = std::time::Instant::now();
        for _ in 0..WORDS {
            core.publish(Event::MessageDelta { id, category, room, delta: PartDelta::Text { index: 0, text: "w ".into() } });
        }
        core.publish(Event::MessageFinished { id, category, room, status: MessageStatus::Complete });
        let most = 1 + begun.elapsed().as_millis() / 250;
        let mut words = 0;
        while let Some(ServerFrame::Event { event }) = wire::read_frame(&mut app).await.unwrap() {
            match event {
                Event::MessageDelta { id: of, .. } if of == id => words += 1,
                Event::MessageFinished { id: of, .. } if of == id => break,
                _ => {}
            }
        }
        assert_eq!(words, WORDS);
        let (mut heard, mut ended) = (0, false);
        while let Ok(ev) = own.try_recv() {
            heard += u128::from(matches!(&ev, Event::MessageDelta { id: of, .. } if *of == id));
            ended |= matches!(&ev, Event::MessageFinished { id: of, .. } if *of == id);
        }
        println!("PERF {WORDS} words: the app gets {words}, a listener of the daemon {heard}");
        assert!(ended && (1..=most).contains(&heard), "{heard} of at most {most}");
        daemon.request_shutdown();
        daemon.wait().await;
    }

    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// An `AsyncWrite` that records every `poll_write` as one syscall-sized write.
    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
    }
    impl tokio::io::AsyncWrite for CountingWriter {
        fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            self.writes += 1;
            self.bytes.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> { Poll::Ready(Ok(())) }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> { Poll::Ready(Ok(())) }
    }

    fn lagged(n: u64) -> ServerFrame { ServerFrame::Event { event: Event::Lagged { skipped: n } } }

    #[test]
    fn append_frame_is_the_wire_encoding() {
        let mut buf = vec![9, 9];
        append_frame(&mut buf, &lagged(7)).unwrap();
        assert_eq!(&buf[..2], &[9, 9]);
        assert_eq!(buf[2..], wire::encode(&lagged(7)).unwrap()[..]);
    }

    /// A burst that is already queued goes out in few writes, byte for byte what one write per frame would send,
    /// in order; a lone frame is not held back.
    #[tokio::test]
    async fn queued_frames_are_written_in_batches() {
        let (tx, mut rx) = mpsc::channel::<ServerFrame>(1024);
        for n in 0..600 {
            tx.send(lagged(n)).await.unwrap();
        }
        drop(tx);
        let mut out = CountingWriter::default();
        write_frames(&mut out, &mut rx).await.unwrap();
        let mut one_by_one = Vec::new();
        for n in 0..600 {
            one_by_one.extend(wire::encode(&lagged(n)).unwrap());
        }
        assert_eq!(out.bytes, one_by_one);
        assert!(out.writes <= 600usize.div_ceil(BATCH_FRAMES), "{} writes for 600 queued frames", out.writes);

        let (tx, mut rx) = mpsc::channel::<ServerFrame>(4);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut out = CountingWriter::default();
            let r = write_frames(&mut out, &mut rx).await;
            let _ = done_tx.send((r.is_ok(), out.writes, out.bytes.len()));
        });
        tx.send(lagged(1)).await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(tx);
        let (ok, writes, len) = done_rx.await.unwrap();
        assert!(ok && writes == 1 && len == wire::encode(&lagged(1)).unwrap().len());
    }
}
