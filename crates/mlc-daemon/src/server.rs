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
        match ev.category() {
            None => self.any(),
            Some(c) => self.all || self.cats.contains(&c),
        }
    }
}

pub(crate) async fn accept_loop(core: Arc<Core>, listener: UnixListener) {
    let mut shutdown = core.shutdown_tx.subscribe();
    loop {
        tokio::select! {
            r = listener.accept() => match r {
                Ok((stream, _)) => { tokio::spawn(connection(core.clone(), stream)); }
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            _ = async { let _ = shutdown.wait_for(|v| *v).await; } => break,
        }
    }
}

async fn connection(core: Arc<Core>, stream: UnixStream) {
    let (mut rd, mut wr) = stream.into_split();
    let (tx, mut out_rx) = mpsc::channel::<ServerFrame>(512);
    let subs = Arc::new(Mutex::new(Subs::default()));
    let mut shutdown = core.shutdown_tx.subscribe();

    let writer = tokio::spawn(async move {
        while let Some(f) = out_rx.recv().await {
            if let Err(e) = wire::write_frame(&mut wr, &f).await {
                tracing::debug!("client write: {e}");
                break;
            }
        }
    });

    let mut bus_rx = core.bus.subscribe();
    let ev_subs = subs.clone();
    let ev_tx = tx.clone();
    let events = tokio::spawn(async move {
        loop {
            match bus_rx.recv().await {
                Ok(event) => {
                    if !ev_subs.lock().wants(&event) {
                        continue;
                    }
                    if ev_tx.send(ServerFrame::Event { event }).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    if ev_subs.lock().any() && ev_tx.send(ServerFrame::Event { event: Event::Lagged { skipped } }).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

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
    events.abort();
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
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
}
