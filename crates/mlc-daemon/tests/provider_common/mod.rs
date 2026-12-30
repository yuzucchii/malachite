//! Shared by `provider_keys.rs` and `provider_import.rs`: an in-process daemon with a temp data directory, a shell
//! home of its own, a recorder of everything the daemon said, and a local fake API server.
#![allow(dead_code)]

use mlc_client::{Client, ClientError};
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// One MLC_HOME and one shell home per test binary. The shell home holds `.zshrc` when `zshrc` is given. Every
/// variable a key could be read from is removed from the environment first, so the machine running the tests does
/// not leak into them.
pub fn isolate(zshrc: Option<&str>) -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcprov").tempdir().unwrap().keep().canonicalize().unwrap();
        let shell = dir.join("shell");
        std::fs::create_dir_all(&shell).unwrap();
        if let Some(text) = zshrc {
            std::fs::write(shell.join(".zshrc"), text).unwrap();
        }
        // SAFETY: runs once, before any daemon of this test binary starts.
        unsafe {
            std::env::set_var("MLC_HOME", dir.join("mlc"));
            std::env::set_var("MLC_SHELL_HOME", &shell);
            for e in mlc_protocol::providers::catalog() {
                for v in &e.key_env {
                    std::env::remove_var(v);
                }
            }
            std::env::remove_var("XAI_API_KEY");
        }
        dir
    })
}

/// Everything the daemon sent to this client: responses and errors as text, events as values.
#[derive(Default)]
pub struct Transcript {
    pub text: Mutex<Vec<String>>,
    pub events: Mutex<Vec<Event>>,
}

pub struct Harness {
    pub client: Client,
    pub daemon: DaemonHandle,
    pub log: Arc<Transcript>,
    dir: PathBuf,
}

impl Harness {
    pub async fn start() -> Harness { Self::start_with(vec![]).await }

    /// With these backends in place of the daemon's own for their providers.
    pub async fn start_with(backends: Vec<mlc_llm::Backend>) -> Harness {
        let root = isolate(None);
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(root).unwrap().keep();
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = false;
        cfg.restore_agents = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        cfg.extra_backends = backends;
        let daemon = Daemon::start(cfg).await.expect("daemon starts");
        let client = Client::connect(daemon.socket_path(), "providers-test").await.expect("client connects");
        client.call(Request::Subscribe { category: None }).await.unwrap();
        let log = Arc::new(Transcript::default());
        let (mut rx, l) = (client.events(), log.clone());
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                l.text.lock().unwrap().push(serde_json::to_string(&ev).unwrap_or_default());
                l.events.lock().unwrap().push(ev);
            }
        });
        Harness { client, daemon, log, dir }
    }

    /// Call and remember what came back.
    pub async fn call(&self, req: Request) -> Result<Response, RpcError> {
        match self.client.call(req).await {
            Ok(r) => {
                self.log.text.lock().unwrap().push(serde_json::to_string(&r).unwrap_or_default());
                Ok(r)
            }
            Err(ClientError::Rpc(e)) => {
                self.log.text.lock().unwrap().push(format!("{e:?}"));
                Err(e)
            }
            Err(other) => panic!("transport failure: {other}"),
        }
    }

    pub async fn ok(&self, req: Request) -> Response { self.call(req).await.unwrap_or_else(|e| panic!("request failed: {e}")) }

    pub async fn err(&self, req: Request) -> RpcError { self.call(req).await.expect_err("the request should have been refused") }

    pub async fn providers(&self, include_non_chat: bool) -> Vec<ProviderState> {
        match self.ok(Request::ListProviders { include_non_chat }).await {
            Response::Providers(v) => v,
            other => panic!("unexpected {other:?}"),
        }
    }

    pub async fn provider(&self, id: &ProviderId) -> ProviderState {
        self.providers(true).await.into_iter().find(|p| &p.id == id).unwrap_or_else(|| panic!("{id} is not listed"))
    }

    pub async fn set_key(&self, provider: &ProviderId, label: Option<&str>, key: &str, activate: bool) -> Result<Response, RpcError> {
        self.call(Request::SetKey { provider: provider.clone(), slot: None, label: label.map(str::to_string), key: key.into(), activate }).await
    }

    /// The `ProviderChanged` events about `id` seen so far, oldest first.
    pub fn changes(&self, id: &ProviderId) -> Vec<ProviderState> {
        self.log
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::ProviderChanged(s) if &s.id == id => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// Wait until `id` has had `n` change events and return the last.
    pub async fn wait_changes(&self, id: &ProviderId, n: usize) -> ProviderState {
        for _ in 0..200 {
            let c = self.changes(id);
            if c.len() >= n {
                return c[c.len() - 1].clone();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no {n} change events for {id}: {:?}", self.changes(id).len());
    }

    /// Assert that none of `secrets` (or, for long ones, their first 12 characters) was ever said.
    pub fn assert_never_said(&self, secrets: &[&str]) {
        let all = self.log.text.lock().unwrap().join("\n");
        for s in secrets {
            let head: String = s.chars().take(12).collect();
            assert!(!all.contains(s) && !all.contains(&head), "a key leaked into a response or an event");
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

/// A local HTTP server: answers every request with the current status and body, remembers the request heads
/// (lowercased).
pub struct Fake {
    pub url: String,
    pub status: Arc<AtomicU16>,
    pub body: Arc<Mutex<Vec<u8>>>,
    pub seen: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    pub async fn start(status: u16, body: &str) -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Fake {
            url: format!("http://{}", listener.local_addr().unwrap()),
            status: Arc::new(AtomicU16::new(status)),
            body: Arc::new(Mutex::new(body.as_bytes().to_vec())),
            seen: Arc::new(Mutex::new(Vec::new())),
        };
        let (st, bd, seen) = (fake.status.clone(), fake.body.clone(), fake.seen.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let (st, bd, seen) = (st.clone(), bd.clone(), seen.clone());
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 2048];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    seen.lock().unwrap().push(String::from_utf8_lossy(&head).to_lowercase());
                    let body = bd.lock().unwrap().clone();
                    let reply = format!("HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", st.load(Ordering::SeqCst), body.len());
                    let _ = sock.write_all(reply.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        fake
    }

    pub fn set(&self, status: u16, body: &str) {
        self.status.store(status, Ordering::SeqCst);
        *self.body.lock().unwrap() = body.as_bytes().to_vec();
    }

    pub fn requests(&self) -> Vec<String> { self.seen.lock().unwrap().clone() }
}
