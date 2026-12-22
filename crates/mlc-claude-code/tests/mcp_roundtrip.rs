//! MCP bridge round-trip over an in-memory duplex with a fake tool handler.

use mlc_claude_code::mcp::{self, Authorization, ToolHandler};
use mlc_protocol::{ToolDef, ToolOutput};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

#[derive(Default)]
struct FakeTools {
    invoked: Mutex<Vec<(String, Value)>>,
    release_slow: Notify,
}

#[async_trait::async_trait]
impl ToolHandler for FakeTools {
    async fn list_tools(&self) -> Result<Vec<ToolDef>, String> {
        Ok(vec![
            ToolDef {
                name: "post_message".into(),
                description: "Post to a channel".into(),
                input_schema: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
            },
            ToolDef { name: "repo_map".into(), description: "Map".into(), input_schema: Value::Null },
        ])
    }

    async fn invoke_tool(&self, name: &str, input: Value) -> Result<ToolOutput, String> {
        self.invoked.lock().unwrap().push((name.to_string(), input.clone()));
        match name {
            "post_message" => Ok(ToolOutput { output: format!("posted: {}", input["text"].as_str().unwrap_or("")), is_error: false }),
            "fails" => Ok(ToolOutput { output: "bad input".into(), is_error: true }),
            _ => Err(format!("unknown tool {name}")),
        }
    }

    async fn authorize(&self, tool_name: &str, input: Value) -> Result<Authorization, String> {
        match tool_name {
            "Read" => Ok(Authorization { allow: true, message: None, updated_input: None }),
            "Edit" => Ok(Authorization { allow: true, message: None, updated_input: Some(json!({"rewritten": true})) }),
            "Slow" => {
                self.release_slow.notified().await;
                Ok(Authorization { allow: true, message: None, updated_input: Some(input) })
            }
            _ => Ok(Authorization { allow: false, message: Some("rm is hard-locked".into()), updated_input: None }),
        }
    }
}

struct Peer {
    w: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    r: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
}

impl Peer {
    async fn send(&mut self, v: Value) {
        let mut s = v.to_string();
        s.push('\n');
        self.w.write_all(s.as_bytes()).await.unwrap();
    }
    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.r.next_line()).await.expect("timeout").unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    }
    async fn call(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
        let resp = self.recv().await;
        assert_eq!(resp["id"], id, "{resp}");
        assert_eq!(resp["jsonrpc"], "2.0");
        resp
    }
}

fn decision(resp: &Value) -> Value {
    assert_eq!(resp["result"]["isError"], false);
    serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn mcp_round_trip() {
    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_end);
    let tools = Arc::new(FakeTools::default());
    let server = tokio::spawn(mcp::serve(tools.clone(), BufReader::new(sr), sw));
    let (cr, cw) = tokio::io::split(client_end);
    let mut p = Peer { w: cw, r: BufReader::new(cr).lines() };

    let init = p.call(1, "initialize", json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"claude-code","version":"2.1"}})).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "malachite");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    // Unknown version → we answer with ours.
    let init2 = p.call(2, "initialize", json!({"protocolVersion":"1999-01-01"})).await;
    assert_eq!(init2["result"]["protocolVersion"], mcp::PROTOCOL_VERSION);
    // Notification: no response.
    p.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;

    let list = p.call(3, "tools/list", json!({})).await;
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["post_message", "repo_map", "authorize"]);
    assert_eq!(list["result"]["tools"][0]["inputSchema"]["required"], json!(["text"]));
    assert_eq!(list["result"]["tools"][1]["inputSchema"]["type"], "object");

    let call = p.call(4, "tools/call", json!({"name":"post_message","arguments":{"text":"hi all"}})).await;
    assert_eq!(call["result"], json!({"content":[{"type":"text","text":"posted: hi all"}],"isError":false}));
    let call = p.call(5, "tools/call", json!({"name":"fails","arguments":{}})).await;
    assert_eq!(call["result"]["isError"], true);
    let call = p.call(6, "tools/call", json!({"name":"nope"})).await;
    assert_eq!(call["result"]["isError"], true);
    assert!(call["result"]["content"][0]["text"].as_str().unwrap().contains("unknown tool"));

    // authorize: allow keeps the original input, allow with rewrite, deny.
    let a = p.call(7, "tools/call", json!({"name":"authorize","arguments":{"tool_name":"Read","input":{"file_path":"/x"},"tool_use_id":"t1"}})).await;
    assert_eq!(decision(&a), json!({"behavior":"allow","updatedInput":{"file_path":"/x"}}));
    let a = p.call(8, "tools/call", json!({"name":"authorize","arguments":{"tool_name":"Edit","input":{"a":1}}})).await;
    assert_eq!(decision(&a), json!({"behavior":"allow","updatedInput":{"rewritten":true}}));
    let a = p.call(9, "tools/call", json!({"name":"authorize","arguments":{"tool_name":"Bash","input":{"command":"rm -rf /"}}})).await;
    assert_eq!(decision(&a), json!({"behavior":"deny","message":"rm is hard-locked"}));

    // A blocked authorize does not stop ping from being answered.
    p.send(json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"authorize","arguments":{"tool_name":"Slow","input":{"k":"v"}}}})).await;
    let ping = p.call(11, "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));
    tools.release_slow.notify_one();
    let slow = p.recv().await;
    assert_eq!(slow["id"], 10);
    assert_eq!(decision(&slow), json!({"behavior":"allow","updatedInput":{"k":"v"}}));

    // Errors.
    let e = p.call(12, "no/such", json!({})).await;
    assert_eq!(e["error"]["code"], -32601);
    let e = p.call(13, "tools/call", json!({})).await;
    assert_eq!(e["error"]["code"], -32602);
    p.w.write_all(b"{not json\n").await.unwrap();
    let e = p.recv().await;
    assert_eq!(e["error"]["code"], -32700);
    assert!(e["id"].is_null());

    // String ids are echoed verbatim.
    p.send(json!({"jsonrpc":"2.0","id":"abc","method":"ping"})).await;
    assert_eq!(p.recv().await["id"], "abc");

    assert_eq!(tools.invoked.lock().unwrap()[0], ("post_message".to_string(), json!({"text":"hi all"})));

    // EOF on input ends the server cleanly.
    drop(p);
    tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap().unwrap();
}

/// A request followed immediately by EOF on stdin is still answered.
#[tokio::test]
async fn answers_requests_in_flight_at_eof() {
    let handler: Arc<dyn ToolHandler> = Arc::new(FakeTools::default());
    let input = format!(
        "{}\n",
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"post_message","arguments":{"text":"bye"}}})
    );
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), mcp::serve(handler, BufReader::new(input.as_bytes()), &mut out))
        .await
        .expect("serve returns")
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    let resp: Value = serde_json::from_str(text.lines().next().expect("one response")).unwrap();
    assert_eq!(resp["id"], 7);
    assert_eq!(resp["result"]["content"][0]["text"], "posted: bye");
}

struct Swarm;

#[async_trait::async_trait]
impl ToolHandler for Swarm {
    async fn list_tools(&self) -> Result<Vec<ToolDef>, String> {
        let tool = |n: &str| ToolDef { name: n.into(), description: n.into(), input_schema: json!({"type": "object"}) };
        Ok(["commit", "run_workflow", "steer_workflow", "workflow_status"].map(tool).to_vec())
    }
    async fn invoke_tool(&self, _: &str, _: Value) -> Result<ToolOutput, String> { Err("not here".into()) }
    async fn authorize(&self, _: &str, _: Value) -> Result<Authorization, String> { Err("not here".into()) }
}

/// Claude Code hides MCP tools behind its tool search when there are many: the two an agent on Pragma is taught to use are
/// always there, and no others.
#[tokio::test]
async fn the_workflow_tools_are_always_loaded() {
    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_end);
    let _server = tokio::spawn(mcp::serve(Arc::new(Swarm), BufReader::new(sr), sw));
    let (cr, cw) = tokio::io::split(client_end);
    let mut p = Peer { w: cw, r: BufReader::new(cr).lines() };
    let list = p.call(1, "tools/list", json!({})).await;
    let always: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().filter(|t| t["_meta"]["anthropic/alwaysLoad"] == true).map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(always, ["run_workflow", "steer_workflow"], "{list}");
    assert!(list["result"]["tools"][0].get("_meta").is_none(), "{list}");
}
