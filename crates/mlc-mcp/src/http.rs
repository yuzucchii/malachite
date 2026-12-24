//! The streamable HTTP transport: every message is a POST; the answer comes as JSON or as an event stream.

use crate::{Error, MAX_MESSAGE, Result, outcome};
use futures::StreamExt;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

const SESSION: &str = "mcp-session-id";

#[derive(Debug)]
pub struct Http {
    client: reqwest::Client,
    url: String,
    headers: reqwest::header::HeaderMap,
    session: Mutex<Option<String>>,
    version: Mutex<Option<String>>,
    next: AtomicU64,
}

/// `https`, or `http` to this computer: the headers carry the owner's token.
pub fn check_url(url: &str) -> Result<()> {
    let bad = |why: &str| Err(Error::Transport(why.to_string()));
    let Ok(u) = reqwest::Url::parse(url) else { return bad("not a web address") };
    if !u.username().is_empty() || u.password().is_some() {
        return bad("put credentials in a header, not in the address");
    }
    match u.scheme() {
        "https" => Ok(()),
        "http" if matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) => Ok(()),
        _ => bad("only https addresses, or http to this computer"),
    }
}

impl Http {
    pub fn new<'a>(url: &str, headers: impl IntoIterator<Item = (&'a String, &'a String)>) -> Result<Http> {
        check_url(url)?;
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in headers {
            let name: reqwest::header::HeaderName = name.parse().map_err(|_| Error::Transport(format!("`{name}` is not a header name")))?;
            let mut value: reqwest::header::HeaderValue = value.parse().map_err(|_| Error::Transport(format!("the value of `{name}` has characters a header cannot")))?;
            value.set_sensitive(true);
            map.insert(name, value);
        }
        // No redirects: they would take the headers to another address.
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().map_err(|e| Error::Transport(e.to_string()))?;
        Ok(Http { client, url: url.to_string(), headers: map, session: Mutex::new(None), version: Mutex::new(None), next: AtomicU64::new(1) })
    }

    pub(crate) fn set_version(&self, v: &str) { *self.version.lock().unwrap() = Some(v.to_string()); }

    async fn post(&self, body: &Value) -> Result<reqwest::Response> {
        let mut r = self.client.post(&self.url).headers(self.headers.clone()).header("accept", "application/json, text/event-stream").json(body);
        let session = self.session.lock().unwrap().clone();
        if let Some(s) = &session {
            r = r.header(SESSION, s);
        }
        if let Some(v) = self.version.lock().unwrap().clone() {
            r = r.header("mcp-protocol-version", v);
        }
        // The address may carry a token in its query: it is taken out of the error.
        let answer = r.send().await.map_err(|e| Error::Transport(e.without_url().to_string()))?;
        let status = answer.status();
        if status == reqwest::StatusCode::NOT_FOUND && session.is_some() {
            return Err(Error::Closed("the session expired".into()));
        }
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(Error::Transport(format!("the server refused the sign-in ({}). Give a token with a header; OAuth sign-in is not supported", status.as_u16())));
        }
        if !status.is_success() {
            return Err(Error::Transport(format!("the server answered {status}")));
        }
        if let Some(s) = answer.headers().get(SESSION).and_then(|v| v.to_str().ok()) {
            *self.session.lock().unwrap() = Some(s.to_string());
        }
        Ok(answer)
    }

    pub(crate) async fn notify(&self, message: Value) -> Result<()> { self.post(&message).await.map(drop) }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let answer = self.post(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await?;
        let events = answer.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|t| t.starts_with("text/event-stream"));
        let mut stream = answer.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut data = String::new();
        let mut total = 0usize;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| Error::Transport(e.without_url().to_string()))?;
            total += chunk.len();
            if total > MAX_MESSAGE {
                return Err(Error::Protocol("the answer is too large".into()));
            }
            buf.extend_from_slice(&chunk);
            if !events {
                continue;
            }
            while let Some(end) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end_matches(['\n', '\r']);
                if let Some(d) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(d.strip_prefix(' ').unwrap_or(d));
                } else if line.is_empty() {
                    // The end of one event. Notifications and requests of the server are passed over.
                    if let Ok(m) = serde_json::from_str::<Value>(&std::mem::take(&mut data))
                        && m.get("method").is_none()
                        && m.get("id").and_then(Value::as_u64) == Some(id)
                    {
                        return outcome(&m);
                    }
                }
            }
        }
        if events {
            return Err(Error::Protocol("the stream ended without an answer".into()));
        }
        let m: Value = serde_json::from_slice(&buf).map_err(|_| Error::Protocol("the answer is not JSON".into()))?;
        outcome(&m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_leaves_the_computer() {
        assert!(check_url("https://mcp.example.com/x").is_ok());
        assert!(check_url("http://127.0.0.1:8080/mcp").is_ok());
        for u in ["http://example.com", "https://a:b@example.com", "ftp://x", "nonsense"] {
            assert!(check_url(u).is_err(), "{u}");
        }
    }
}
