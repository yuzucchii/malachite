//! The stdio transport: newline-delimited JSON-RPC over the pipes of a process the caller prepared.

use crate::{Error, MAX_MESSAGE, Result, outcome};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;

/// How much of the server's stderr is kept to say why it ended.
const STDERR_LINES: usize = 20;

#[derive(Debug, Default)]
struct Shared {
    waiting: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    stderr: Mutex<VecDeque<String>>,
    closed: AtomicBool,
}

#[derive(Debug)]
pub struct Stdio {
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    shared: Arc<Shared>,
    next: AtomicU64,
    child: Mutex<Child>,
    pid: u32,
}

/// One line of at most [`MAX_MESSAGE`] bytes; `None` at the end, or for a longer line (the stream is then unusable).
async fn line(reader: &mut (impl AsyncBufRead + Unpin), limit: usize) -> Option<String> {
    let mut buf = Vec::new();
    let n = reader.take(limit as u64 + 1).read_until(b'\n', &mut buf).await.ok()?;
    (n > 0 && n <= limit).then(|| String::from_utf8_lossy(&buf).into_owned())
}

impl Stdio {
    /// Start the server. Its pipes are taken, it gets its own process group, and it is killed when this is dropped.
    pub fn spawn(mut command: Command) -> Result<Stdio> {
        Self::prepare(&mut command);
        Self::attach(command.spawn().map_err(|e| Error::Transport(format!("it could not be started: {e}")))?, "")
    }

    /// Give `command` the pipes and the process group that [`Stdio::attach`] needs.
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

    /// Talk to a server that was started from a [prepared](Stdio::prepare) command. `said`: what was read of its stderr already.
    pub fn attach(mut child: tokio::process::Child, said: &str) -> Result<Stdio> {
        let pid = child.id().unwrap_or(0);
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err(Error::Transport("it has no pipes".into()));
        };
        let shared = Arc::new(Shared::default());
        shared.stderr.lock().unwrap().extend(said.lines().map(|l| l.chars().take(300).collect::<String>()));
        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));

        let s = shared.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            while let Some(l) = line(&mut reader, 64 * 1024).await {
                let mut tail = s.stderr.lock().unwrap();
                tail.push_back(l.trim_end().chars().take(300).collect());
                if tail.len() > STDERR_LINES {
                    tail.pop_front();
                }
            }
        });

        let (s, out) = (shared.clone(), stdin.clone());
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            while let Some(l) = line(&mut reader, MAX_MESSAGE).await {
                // Servers that print other things on stdout are common: what is not JSON is passed over.
                let Ok(message) = serde_json::from_str::<Value>(&l) else { continue };
                let id = message.get("id").filter(|v| !v.is_null()).cloned();
                match (message.get("method").and_then(Value::as_str), id) {
                    // A request of the server: only `ping` is offered.
                    (Some(method), Some(id)) => {
                        let answer = if method == "ping" {
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        } else {
                            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "not supported" } })
                        };
                        let _ = write(&out, &answer).await;
                    }
                    (Some(_), None) => {}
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

        Ok(Stdio { stdin, shared, next: AtomicU64::new(1), child: Mutex::new(child), pid })
    }

    pub fn pid(&self) -> u32 { self.pid }

    pub fn is_open(&self) -> bool { !self.shared.closed.load(Ordering::SeqCst) }

    /// The last lines the server wrote to stderr.
    pub fn stderr_tail(&self) -> String { self.shared.stderr.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n") }

    pub(crate) async fn send(&self, message: Value) -> Result<()> { write(&self.stdin, &message).await }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.shared.waiting.lock().unwrap().insert(id, tx);
        let _forget = Forget(&self.shared, id);
        if !self.is_open() {
            return Err(self.ended(String::new()).await);
        }
        if let Err(e) = self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await {
            return Err(match e {
                Error::Closed(why) => self.ended(why).await,
                e => e,
            });
        }
        match rx.await {
            Ok(message) => outcome(&message),
            Err(_) => Err(self.ended(String::new()).await),
        }
    }

    /// The server is gone: what it said last, which may still be on its way, else `why`.
    async fn ended(&self, why: String) -> Error {
        for _ in 0..20 {
            let tail = self.stderr_tail();
            if !tail.is_empty() {
                return Error::Closed(tail);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Error::Closed(why)
    }
}

/// A request that is given up (answered, timed out, cancelled) leaves nothing waiting.
struct Forget<'a>(&'a Shared, u64);

impl Drop for Forget<'_> {
    fn drop(&mut self) { self.0.waiting.lock().unwrap().remove(&self.1); }
}

async fn write(stdin: &tokio::sync::Mutex<ChildStdin>, message: &Value) -> Result<()> {
    let mut text = message.to_string();
    text.push('\n');
    let mut w = stdin.lock().await;
    let done = async {
        w.write_all(text.as_bytes()).await?;
        w.flush().await
    };
    done.await.map_err(|e| Error::Closed(e.to_string()))
}

impl Drop for Stdio {
    /// The whole process group: `npx` and its kind start the real server as a child.
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.pid > 1 && matches!(self.child.lock().unwrap().try_wait(), Ok(None)) {
            // SAFETY: a plain system call on the group this value started, whose leader has not been reaped.
            unsafe { libc::kill(-(self.pid as i32), libc::SIGKILL) };
        }
    }
}
