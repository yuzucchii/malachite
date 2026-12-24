//! A client for Model Context Protocol servers (docs/specs/mcp.md): the two standard transports (stdio and streamable
//! HTTP), the handshake, `tools/list` and `tools/call`. It starts no policy of its own: the caller prepares the process
//! of a local server (sandbox, sub-zero tag) and decides who may call what.

mod http;
mod stdio;

pub use http::Http;
pub use stdio::Stdio;

use serde_json::{Value, json};
use std::time::Duration;

/// The protocol version offered; a server may answer with an older one.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// The most one message of a server may take.
pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;
/// The most tools taken from one server.
pub const MAX_TOOLS: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The connection is gone: a new one is needed.
    #[error("the connection to the server ended: {0}")]
    Closed(String),
    #[error("the server did not answer within {0} seconds")]
    Timeout(u64),
    #[error("the server answered with an error: {0}")]
    Server(String),
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Transport(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// The server says the tool changes nothing (`annotations.readOnlyHint`).
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallResult {
    pub text: String,
    pub is_error: bool,
}

#[derive(Debug)]
pub enum Connection {
    Stdio(Stdio),
    Http(Http),
}

impl Connection {
    async fn request(&self, method: &str, params: Value, wait: Duration) -> Result<Value> {
        let answer = async {
            match self {
                Connection::Stdio(c) => c.request(method, params).await,
                Connection::Http(c) => c.request(method, params).await,
            }
        };
        tokio::time::timeout(wait, answer).await.map_err(|_| Error::Timeout(wait.as_secs()))?
    }

    /// The handshake. Must be the first call.
    pub async fn initialize(&self, client_version: &str, wait: Duration) -> Result<()> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "malachite", "version": client_version },
        });
        let answer = self.request("initialize", params, wait).await?;
        let version = answer.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION);
        let done = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        match self {
            Connection::Stdio(c) => c.send(done).await,
            Connection::Http(c) => {
                c.set_version(version);
                c.notify(done).await
            }
        }
    }

    /// Every tool of the server, page by page.
    pub async fn list_tools(&self, wait: Duration) -> Result<Vec<Tool>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor.as_ref().map_or_else(|| json!({}), |c| json!({ "cursor": c }));
            let page = self.request("tools/list", params, wait).await?;
            let listed = page.get("tools").and_then(Value::as_array).ok_or_else(|| Error::Protocol("tools/list without `tools`".into()))?;
            tools.extend(listed.iter().filter_map(tool_of));
            let next = page.get("nextCursor").and_then(Value::as_str).map(str::to_string);
            // A server that repeats a cursor would be asked forever.
            if tools.len() >= MAX_TOOLS || next.is_none() || next == cursor || listed.is_empty() {
                tools.truncate(MAX_TOOLS);
                return Ok(tools);
            }
            cursor = next;
        }
    }

    pub async fn call_tool(&self, name: &str, arguments: Value, wait: Duration) -> Result<CallResult> {
        let answer = self.request("tools/call", json!({ "name": name, "arguments": arguments }), wait).await?;
        Ok(result_of(&answer))
    }

    /// Whether another request can be sent.
    pub fn is_open(&self) -> bool {
        match self {
            Connection::Stdio(c) => c.is_open(),
            Connection::Http(_) => true,
        }
    }
}

fn tool_of(v: &Value) -> Option<Tool> {
    Some(Tool {
        name: v.get("name")?.as_str().filter(|n| !n.is_empty())?.to_string(),
        description: v.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
        input_schema: match v.get("inputSchema") {
            Some(s) if s.is_object() => s.clone(),
            _ => json!({ "type": "object", "properties": {} }),
        },
        read_only: v.pointer("/annotations/readOnlyHint").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// The content blocks of a tool result as text. What is not text is named, never dropped in silence.
fn result_of(v: &Value) -> CallResult {
    let mut parts: Vec<String> = Vec::new();
    for block in v.get("content").and_then(Value::as_array).into_iter().flatten() {
        let text = |k: &str| block.get(k).and_then(Value::as_str);
        parts.push(match text("type") {
            Some("text") => text("text").unwrap_or_default().to_string(),
            Some("resource") => match block.pointer("/resource/text").and_then(Value::as_str) {
                Some(t) => t.to_string(),
                None => "[a binary resource, not shown]".to_string(),
            },
            Some("resource_link") => format!("[resource: {}]", text("uri").unwrap_or("?")),
            Some(other) => format!("[{other} content, not shown]"),
            None => continue,
        });
    }
    if parts.is_empty()
        && let Some(s) = v.get("structuredContent")
    {
        parts.push(s.to_string());
    }
    CallResult { text: parts.join("\n"), is_error: v.get("isError").and_then(Value::as_bool).unwrap_or(false) }
}

/// The `result` of a JSON-RPC answer, or its error.
fn outcome(message: &Value) -> Result<Value> {
    if let Some(e) = message.get("error") {
        let text = e.get("message").and_then(Value::as_str).unwrap_or("unknown error");
        return Err(Error::Server(text.chars().take(500).collect()));
    }
    Ok(message.get("result").cloned().unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_keeps_text_and_names_the_rest() {
        let r = result_of(&json!({"content": [{"type": "text", "text": "a"}, {"type": "image", "data": "x"}], "isError": true}));
        assert_eq!(r, CallResult { text: "a\n[image content, not shown]".into(), is_error: true });
        assert_eq!(result_of(&json!({"content": [], "structuredContent": {"n": 1}})).text, r#"{"n":1}"#);
    }
}
