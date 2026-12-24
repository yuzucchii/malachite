//! The HTTP transport against a hand-rolled local server: JSON and event-stream answers, the session and the headers.

use mlc_mcp::{Connection, Http};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn body_of(request: &str) -> Option<&str> {
    let (head, body) = request.split_once("\r\n\r\n")?;
    let length: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(str::trim).map(str::to_string))?.parse().ok()?;
    (body.len() >= length).then_some(body)
}

#[tokio::test]
async fn json_and_event_stream_answers_with_a_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let log = log.clone();
            tokio::spawn(async move {
                let mut got = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    got.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&got).into_owned();
                    let Some(body) = body_of(&text) else { continue };
                    let v: serde_json::Value = serde_json::from_str(body).unwrap();
                    log.lock().unwrap().push(text.clone());
                    got.clear();
                    let id = v["id"].clone();
                    let (kind, out) = match v["method"].as_str().unwrap() {
                        "initialize" => ("application/json", serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18"}}).to_string()),
                        "tools/list" => ("application/json", serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{"name":"a"}]}}).to_string()),
                        "tools/call" => (
                            "text/event-stream",
                            format!(
                                "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}}\n\ndata: {}\n\n",
                                serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"done"}]}})
                            ),
                        ),
                        _ => ("application/json", String::new()),
                    };
                    let answer = format!("HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\nmcp-session-id: s1\r\ncontent-length: {}\r\n\r\n{out}", out.len());
                    socket.write_all(answer.as_bytes()).await.unwrap();
                }
            });
        }
    });

    let headers = BTreeMap::from([("Authorization".to_string(), "Bearer t0ken".to_string())]);
    let c = Connection::Http(Http::new(&url, &headers).unwrap());
    let wait = Duration::from_secs(10);
    c.initialize("0", wait).await.unwrap();
    assert_eq!(c.list_tools(wait).await.unwrap()[0].name, "a");
    assert_eq!(c.call_tool("a", serde_json::json!({}), wait).await.unwrap().text, "done");
    let seen = seen.lock().unwrap();
    assert!(seen.iter().all(|r| r.to_ascii_lowercase().contains("authorization: bearer t0ken")));
    assert!(seen.last().unwrap().to_ascii_lowercase().contains("mcp-session-id: s1"));
}
