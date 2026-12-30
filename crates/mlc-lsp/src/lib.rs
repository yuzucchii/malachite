//! A small client for language servers (docs/specs/lsp.md): the framing, the handshake, the documents, and knowing
//! when a server is done working. The caller prepares the process (sandbox, sub-zero tag) and reads the answers.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;

const MAX_MESSAGE: usize = 32 * 1024 * 1024;
/// JSON-RPC: the document changed while the server was answering. The protocol says: ask again.
const CONTENT_MODIFIED: i64 = -32801;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the language server ended{}", if .0.is_empty() { String::new() } else { format!(": {}", .0) })]
    Closed(String),
    #[error("the language server did not answer in time")]
    Timeout,
    #[error("the language server answered with an error: {1}")]
    Server(i64, String),
    #[error("{0}")]
    Io(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
struct Shared {
    waiting: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    /// Published diagnostics by document address.
    diagnostics: Mutex<HashMap<String, Vec<Value>>>,
    /// Work the server said it began and has not ended.
    busy: Mutex<HashSet<String>>,
    /// rust-analyzer says when it has nothing left to do (`experimental/serverStatus`); others never say otherwise.
    quiescent: AtomicBool,
    last_news: Mutex<Instant>,
    stderr: Mutex<String>,
    closed: AtomicBool,
}

#[derive(Debug)]
pub struct Server {
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    shared: Arc<Shared>,
    next: AtomicU64,
    child: Mutex<Child>,
    pid: u32,
    /// Open documents: version and text.
    open: tokio::sync::Mutex<HashMap<PathBuf, (i64, String)>>,
    pulls: AtomicBool,
}

/// `file://` address of an absolute path.
pub fn uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.as_os_str().as_encoded_bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => out.push(*b as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// The path of a `file://` address.
pub fn path_of(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        let hex = (rest[i] == b'%').then(|| rest.get(i + 1..i + 3)).flatten().and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(rest[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

async fn read_message(reader: &mut (impl tokio::io::AsyncBufRead + Unpin)) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.take(8192).read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            length = v.trim().parse::<usize>().ok();
        }
    }
    let length = length.filter(|n| *n <= MAX_MESSAGE)?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.ok()?;
    serde_json::from_slice(&body).ok()
}

async fn write_message(stdin: &tokio::sync::Mutex<ChildStdin>, message: &Value) -> Result<()> {
    let body = message.to_string();
    let mut w = stdin.lock().await;
    let done = async {
        w.write_all(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await?;
        w.flush().await
    };
    done.await.map_err(|e| Error::Io(e.to_string()))
}

fn take_news(s: &Shared, method: &str, params: &Value) {
    match method {
        "textDocument/publishDiagnostics" => {
            if let (Some(uri), Some(list)) = (params["uri"].as_str(), params["diagnostics"].as_array()) {
                s.diagnostics.lock().unwrap().insert(uri.to_string(), list.clone());
            }
        }
        "$/progress" => {
            let token = params["token"].to_string();
            match params["value"]["kind"].as_str() {
                Some("begin") => drop(s.busy.lock().unwrap().insert(token)),
                Some("end") => drop(s.busy.lock().unwrap().remove(&token)),
                _ => {}
            }
        }
        "experimental/serverStatus" => s.quiescent.store(params["quiescent"].as_bool().unwrap_or(true), Ordering::SeqCst),
        _ => return,
    }
    *s.last_news.lock().unwrap() = Instant::now();
}

impl Server {
    /// Start the server in its own process group and do the handshake for the workspace `root`.
    pub async fn start(mut command: Command, root: &Path, options: Value, wait: Duration) -> Result<Server> {
        Self::prepare(&mut command);
        let child = command.spawn().map_err(|e| Error::Io(format!("the language server could not be started: {e}")))?;
        Self::attach(child, "", root, options, wait).await
    }

    /// Give `command` the pipes and the process group that [`Server::attach`] needs.
    pub fn prepare(command: &mut Command) {
        command.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        // The sandbox of Linux has made the process a leader already, and refuses to when it is one before.
        #[cfg(target_os = "linux")]
        // SAFETY: between fork and exec only plain system calls.
        unsafe {
            command.pre_exec(|| match libc::getpgrp() == libc::getpid() || libc::setpgid(0, 0) == 0 {
                true => Ok(()),
                false => Err(std::io::Error::last_os_error()),
            });
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        command.process_group(0);
    }

    /// Talk to a server that was started from a [prepared](Server::prepare) command. `said`: what was read of its stderr already.
    pub async fn attach(mut child: tokio::process::Child, said: &str, root: &Path, options: Value, wait: Duration) -> Result<Server> {
        let pid = child.id().unwrap_or(0);
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err(Error::Io("the language server has no pipes".into()));
        };
        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        let shared = Arc::new(Shared {
            waiting: Default::default(),
            diagnostics: Default::default(),
            busy: Default::default(),
            quiescent: AtomicBool::new(true),
            last_news: Mutex::new(Instant::now()),
            stderr: Mutex::new(said.to_string()),
            closed: AtomicBool::new(false),
        });

        let s = shared.clone();
        tokio::spawn(async move {
            let mut stderr = stderr;
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = stderr.read(&mut chunk).await {
                let mut tail = s.stderr.lock().unwrap();
                tail.push_str(&String::from_utf8_lossy(&chunk[..n]));
                if tail.len() > 2000 {
                    let mut cut = tail.len() - 2000;
                    while !tail.is_char_boundary(cut) {
                        cut += 1;
                    }
                    tail.drain(..cut);
                }
            }
        });

        let (s, out) = (shared.clone(), stdin.clone());
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            while let Some(message) = read_message(&mut reader).await {
                let id = message.get("id").filter(|v| !v.is_null()).cloned();
                match (message.get("method").and_then(Value::as_str), id) {
                    // Requests of the server: it waits for an answer, and none of them needs more than an empty one.
                    (Some(method), Some(id)) => {
                        let result = match method {
                            "workspace/configuration" => Value::Array(vec![Value::Null; message["params"]["items"].as_array().map_or(0, Vec::len)]),
                            _ => Value::Null,
                        };
                        let _ = write_message(&out, &json!({ "jsonrpc": "2.0", "id": id, "result": result })).await;
                    }
                    (Some(method), None) => take_news(&s, method, &message["params"]),
                    (None, Some(id)) => {
                        if let Some(tx) = id.as_u64().and_then(|id| s.waiting.lock().unwrap().remove(&id)) {
                            let _ = tx.send(message);
                        }
                    }
                    (None, None) => {}
                }
            }
            s.closed.store(true, Ordering::SeqCst);
            s.waiting.lock().unwrap().clear();
        });

        let server = Server { stdin, shared, next: AtomicU64::new(1), child: Mutex::new(child), pid, open: Default::default(), pulls: AtomicBool::new(false) };
        let params = json!({
            "processId": std::process::id(),
            "rootUri": uri(root),
            "workspaceFolders": [{ "uri": uri(root), "name": "workspace" }],
            "initializationOptions": options,
            "capabilities": {
                "window": { "workDoneProgress": true },
                "textDocument": {
                    "synchronization": { "didSave": true },
                    "publishDiagnostics": { "relatedInformation": true },
                    "diagnostic": {},
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                },
                "experimental": { "serverStatusNotification": true },
            },
        });
        let answer = server.request("initialize", params, wait).await?;
        server.pulls.store(!answer["capabilities"]["diagnosticProvider"].is_null(), Ordering::SeqCst);
        server.notify("initialized", json!({})).await?;
        Ok(server)
    }

    pub fn pid(&self) -> u32 { self.pid }
    pub fn is_open(&self) -> bool { !self.shared.closed.load(Ordering::SeqCst) }
    /// Whether diagnostics can be asked for (else they are only published).
    pub fn pulls_diagnostics(&self) -> bool { self.pulls.load(Ordering::SeqCst) }

    /// The error of a server that ended, with the end of its stderr.
    pub fn closed(&self) -> Error { Error::Closed(self.shared.stderr.lock().unwrap().trim().to_string()) }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        write_message(&self.stdin, &json!({ "jsonrpc": "2.0", "method": method, "params": params })).await
    }

    async fn once(&self, method: &str, params: &Value) -> Result<Value> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.shared.waiting.lock().unwrap().insert(id, tx);
        if !self.is_open() {
            return Err(self.closed());
        }
        write_message(&self.stdin, &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await?;
        let message = rx.await.map_err(|_| self.closed())?;
        match message.get("error") {
            Some(e) => Err(Error::Server(e["code"].as_i64().unwrap_or(0), e["message"].as_str().unwrap_or("unknown").chars().take(500).collect())),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        }
    }

    pub async fn request(&self, method: &str, params: Value, wait: Duration) -> Result<Value> {
        let asking = async {
            loop {
                match self.once(method, &params).await {
                    Err(Error::Server(CONTENT_MODIFIED, _)) => tokio::time::sleep(Duration::from_millis(200)).await,
                    other => return other,
                }
            }
        };
        tokio::time::timeout(wait, asking).await.map_err(|_| Error::Timeout)?
    }

    /// Make the server's copy of `path` match `text`, and tell it the file was saved (which starts a check).
    pub async fn sync(&self, path: &Path, language: &str, text: String) -> Result<()> {
        let mut open = self.open.lock().await;
        let doc = uri(path);
        match open.get_mut(path) {
            None => {
                self.notify("textDocument/didOpen", json!({ "textDocument": { "uri": doc, "languageId": language, "version": 1, "text": text } })).await?;
                open.insert(path.to_path_buf(), (1, text));
            }
            Some((version, held)) if *held != text => {
                *version += 1;
                self.notify("textDocument/didChange", json!({ "textDocument": { "uri": doc, "version": *version }, "contentChanges": [{ "text": text }] })).await?;
                *held = text;
            }
            Some(_) => {}
        }
        self.notify("textDocument/didSave", json!({ "textDocument": { "uri": doc } })).await
    }

    /// The documents held, so that the caller can read them again after an edit.
    pub async fn documents(&self) -> Vec<PathBuf> { self.open.lock().await.keys().cloned().collect() }

    /// Wait until the server has said nothing new for `calm` and has no work open, at most `wait`. False: still busy.
    pub async fn settle(&self, calm: Duration, wait: Duration) -> bool {
        let start = Instant::now();
        loop {
            let still = self.shared.last_news.lock().unwrap().elapsed().min(start.elapsed());
            if still >= calm && self.shared.quiescent.load(Ordering::SeqCst) && self.shared.busy.lock().unwrap().is_empty() {
                return true;
            }
            if start.elapsed() >= wait || !self.is_open() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// What was published for `path`.
    pub fn published(&self, path: &Path) -> Vec<Value> { self.shared.diagnostics.lock().unwrap().get(&uri(path)).cloned().unwrap_or_default() }
}

impl Drop for Server {
    /// The whole process group: a language server runs compilers as children.
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.pid > 1 && matches!(self.child.lock().unwrap().try_wait(), Ok(None)) {
            // SAFETY: a plain system call on the group this value started, whose leader has not been reaped.
            unsafe { libc::kill(-(self.pid as i32), libc::SIGKILL) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_go_there_and_back() {
        let p = Path::new("/tmp/a b/ü#.rs");
        assert_eq!(uri(p), "file:///tmp/a%20b/%C3%BC%23.rs");
        assert_eq!(path_of(&uri(p)).unwrap(), p);
    }
}
