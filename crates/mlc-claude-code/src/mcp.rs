//! MCP stdio bridge (`mlc mcp --agent <id>`): a newline-delimited JSON-RPC 2.0
//! MCP server that exposes Malachite's tools to Claude Code, plus the
//! `authorize` tool used as `--permission-prompt-tool`.
//!
//! The transport-independent core is [`serve`], driven by a [`ToolHandler`].
//! [`serve_stdio`] wires it to stdin/stdout and the daemon ([`DaemonTools`]).

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use mlc_protocol::{AgentId, Request, Response, ToolDef, ToolOutput};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Protocol version we implement (also accepted: older versions the client asks for).
pub const PROTOCOL_VERSION: &str = "2025-06-18";
const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
/// Name of the permission-prompt tool (Claude Code sees `mcp__malachite__authorize`).
pub const AUTHORIZE_TOOL: &str = "authorize";
/// Claude Code defers MCP tools behind its tool search when there are many. These two are what an agent on Pragma is
/// taught to use and what it is asked to answer with, so they are always in its context.
const ALWAYS_LOADED: &[&str] = &["run_workflow", "steer_workflow"];

/// Answer to a permission prompt.
#[derive(Clone, Debug, PartialEq)]
pub struct Authorization {
    pub allow: bool,
    pub message: Option<String>,
    pub updated_input: Option<Value>,
}

/// What the MCP server needs from Malachite. Implemented by [`DaemonTools`];
/// tests use an in-memory fake.
#[async_trait::async_trait]
pub trait ToolHandler: Send + Sync + 'static {
    /// Malachite tools exposed to the agent (the `authorize` tool is added by the server).
    async fn list_tools(&self) -> Result<Vec<ToolDef>, String>;
    async fn invoke_tool(&self, name: &str, input: Value) -> Result<ToolOutput, String>;
    /// Claude Code asks whether it may run `tool_name` with `input`. May block on a human.
    async fn authorize(&self, tool_name: &str, input: Value) -> Result<Authorization, String>;
}

/// [`ToolHandler`] backed by the daemon over [`mlc_client::Client`].
#[derive(Clone)]
pub struct DaemonTools {
    pub client: mlc_client::Client,
    pub agent: AgentId,
}

#[async_trait::async_trait]
impl ToolHandler for DaemonTools {
    async fn list_tools(&self) -> Result<Vec<ToolDef>, String> {
        match self.client.call(Request::ListTools { agent: self.agent }).await.map_err(|e| e.to_string())? {
            Response::Tools(t) => Ok(t),
            other => Err(format!("unexpected response to ListTools: {other:?}")),
        }
    }

    async fn invoke_tool(&self, name: &str, input: Value) -> Result<ToolOutput, String> {
        let req = Request::InvokeTool { agent: self.agent, name: name.to_string(), input };
        match self.client.call(req).await.map_err(|e| e.to_string())? {
            Response::ToolOutput(o) => Ok(o),
            Response::Ok => Ok(ToolOutput { output: "ok".into(), is_error: false }),
            other => Err(format!("unexpected response to InvokeTool: {other:?}")),
        }
    }

    async fn authorize(&self, tool_name: &str, input: Value) -> Result<Authorization, String> {
        let req = Request::AuthorizeTool { agent: self.agent, name: tool_name.to_string(), input };
        match self.client.call(req).await.map_err(|e| e.to_string())? {
            Response::Authorization { allow, message, updated_input } => Ok(Authorization { allow, message, updated_input }),
            other => Err(format!("unexpected response to AuthorizeTool: {other:?}")),
        }
    }
}

/// Serve MCP on this process's stdin/stdout for `agent`, until stdin closes.
/// Logging must go to stderr: stdout carries the protocol.
pub async fn serve_stdio(client: mlc_client::Client, agent: AgentId) -> anyhow::Result<()> {
    let handler = Arc::new(DaemonTools { client, agent });
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve(handler, stdin, stdout).await
}

/// The `authorize` tool definition advertised next to the daemon's tools.
pub fn authorize_tool_def() -> ToolDef {
    ToolDef {
        name: AUTHORIZE_TOOL.into(),
        description: "Permission prompt for Claude Code: decides whether a tool use may run (used via \
                      --permission-prompt-tool; not meant to be called directly)."
            .into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "tool_name": { "type": "string", "description": "Tool requesting permission" },
                "input": { "type": "object", "description": "Input of the tool use" },
                "tool_use_id": { "type": "string" }
            },
            "required": ["tool_name", "input"]
        }),
    }
}

/// Serve MCP over any newline-delimited duplex until `reader` hits EOF (requests
/// still in flight at EOF are answered before returning).
/// Requests are handled concurrently (an `authorize` waiting for a human does
/// not block `ping` or other tool calls).
pub async fn serve<R, W>(handler: Arc<dyn ToolHandler>, reader: R, mut writer: W) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = reader.lines();
    let mut inflight: FuturesUnordered<BoxFuture<'static, Option<Value>>> = FuturesUnordered::new();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                if line.trim().is_empty() { continue; }
                match serde_json::from_str::<Value>(&line) {
                    Ok(msg) => inflight.push(handle_message(handler.clone(), msg).boxed()),
                    Err(e) => write_msg(&mut writer, &error_response(Value::Null, -32700, &format!("parse error: {e}"))).await?,
                }
            }
            Some(resp) = inflight.next(), if !inflight.is_empty() => {
                if let Some(resp) = resp {
                    write_msg(&mut writer, &resp).await?;
                }
            }
        }
    }
    // EOF on input: still answer what was already asked.
    while let Some(resp) = inflight.next().await {
        if let Some(resp) = resp {
            write_msg(&mut writer, &resp).await?;
        }
    }
    Ok(())
}

async fn write_msg<W: AsyncWrite + Unpin>(w: &mut W, v: &Value) -> anyhow::Result<()> {
    let mut buf = serde_json::to_vec(v)?;
    buf.push(b'\n');
    w.write_all(&buf).await?;
    w.flush().await?;
    Ok(())
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn ok_response(id: Value, result: Value) -> Value { json!({ "jsonrpc": "2.0", "id": id, "result": result }) }

fn text_result(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

/// Handle one JSON-RPC message; `None` for notifications and responses.
async fn handle_message(handler: Arc<dyn ToolHandler>, msg: Value) -> Option<Value> {
    if !msg.is_object() {
        return Some(error_response(Value::Null, -32600, "invalid request (batches are not supported)"));
    }
    let method = msg.get("method").and_then(Value::as_str).map(str::to_string);
    let id = msg.get("id").cloned();
    let Some(method) = method else {
        // A response to a server→client request (we send none) — ignore.
        return None;
    };
    let Some(id) = id.filter(|i| !i.is_null()) else {
        // Notification: `notifications/initialized`, `notifications/cancelled`, …
        tracing::debug!(target: "mlc_claude_code::mcp", "notification {method}");
        return None;
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    Some(match method.as_str() {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION);
            let version = if SUPPORTED_VERSIONS.contains(&requested) { requested } else { PROTOCOL_VERSION };
            ok_response(id, json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "malachite", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Malachite collaboration tools: read and post to the channels of your project, \
                                 search the code index, and commit / inspect your VCS branch.",
            }))
        }
        "ping" => ok_response(id, json!({})),
        "tools/list" => {
            let mut tools = match handler.list_tools().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(target: "mlc_claude_code::mcp", "list_tools failed: {e}");
                    vec![]
                }
            };
            tools.retain(|t| t.name != AUTHORIZE_TOOL);
            tools.push(authorize_tool_def());
            let tools: Vec<Value> = tools.into_iter().map(listed).collect();
            ok_response(id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(error_response(id, -32602, "tools/call: missing `name`"));
            };
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            ok_response(id, call_tool(&*handler, name, args).await)
        }
        "resources/list" => ok_response(id, json!({ "resources": [] })),
        "prompts/list" => ok_response(id, json!({ "prompts": [] })),
        other => error_response(id, -32601, &format!("method not found: {other}")),
    })
}

/// A tool as `tools/list` shows it.
fn listed(t: ToolDef) -> Value {
    let always = ALWAYS_LOADED.contains(&t.name.as_str());
    let mut v = json!({ "name": t.name, "description": t.description, "inputSchema": normalize_schema(t.input_schema) });
    if always {
        v["_meta"] = json!({ "anthropic/alwaysLoad": true });
    }
    v
}

/// MCP requires `inputSchema` to be an object schema.
fn normalize_schema(s: Value) -> Value {
    match s {
        Value::Object(mut m) => {
            m.entry("type").or_insert_with(|| json!("object"));
            Value::Object(m)
        }
        _ => json!({ "type": "object", "properties": {} }),
    }
}

async fn call_tool(handler: &dyn ToolHandler, name: &str, args: Value) -> Value {
    if name == AUTHORIZE_TOOL {
        let tool_name = args.get("tool_name").and_then(Value::as_str).unwrap_or_default().to_string();
        let input = args.get("input").cloned().unwrap_or_else(|| json!({}));
        let decision = match handler.authorize(&tool_name, input.clone()).await {
            Ok(a) if a.allow => json!({ "behavior": "allow", "updatedInput": a.updated_input.unwrap_or(input) }),
            Ok(a) => json!({ "behavior": "deny", "message": a.message.unwrap_or_else(|| "Denied by Malachite".into()) }),
            Err(e) => json!({ "behavior": "deny", "message": format!("Malachite could not authorize this tool use: {e}") }),
        };
        return text_result(decision.to_string(), false);
    }
    match handler.invoke_tool(name, args).await {
        Ok(o) => text_result(o.output, o.is_error),
        Err(e) => text_result(e, true),
    }
}
