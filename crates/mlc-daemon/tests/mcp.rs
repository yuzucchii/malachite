//! MCP servers of the owner, from a real mlcd (sandbox on) to a small server written in shell (docs/specs/mcp.md).

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const SERVER: &str = r##"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
  case "$line" in
    *'"method":"initialize"'*) echo "starting up"; reply '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"t","version":"1"}}' ;;
    *'"method":"tools/list"'*) reply '{"tools":[{"name":"look","description":"Reads","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},{"name":"change","description":"Writes","inputSchema":{"type":"object"}}]}' ;;
    *'"name":"look"'*) reply "{\"content\":[{\"type\":\"text\",\"text\":\"key is $TOKEN; daemon var=${MLC_HOME:-unset}\"}]}" ;;
    *'"name":"change"'*) echo x > made-by-server; reply '{"content":[{"type":"text","text":"changed"}]}' ;;
  esac
done
"##;

async fn servers(c: &Client, r: Request) -> Vec<McpServerStatus> {
    match c.call(r).await.unwrap() {
        Response::McpServers(s) => s,
        other => panic!("{other:?}"),
    }
}

async fn tool(c: &Client, agent: AgentId, name: &str) -> ToolOutput {
    match c.call(Request::InvokeTool { agent, name: name.into(), input: json!({}) }).await.unwrap() {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

async fn names(c: &Client, agent: AgentId) -> Vec<String> {
    match c.call(Request::ListTools { agent }).await.unwrap() {
        Response::Tools(t) => t.into_iter().map(|t| t.name).filter(|n| n.contains("__")).collect(),
        other => panic!("{other:?}"),
    }
}

async fn start(data: &std::path::Path) -> (mlc_daemon::DaemonHandle, Client) {
    let mut cfg = DaemonConfig::with_data_dir(data);
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(daemon.socket_path(), "mcp-test").await.unwrap();
    (daemon, c)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_is_added_used_asked_about_kept_and_removed() {
    let dir = tempfile::Builder::new().prefix("mlcm").tempdir_in("/tmp").unwrap();
    let data = dir.path().join("h");
    let project = dir.path().join("p");
    std::fs::create_dir_all(&project).unwrap();
    let script = dir.path().join("server.sh");
    std::fs::write(&script, SERVER).unwrap();

    let (daemon, c) = start(&data).await;
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "ann".into(),
        provider: ProviderId::Custom("mock".into()),
        model: "mock".into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) =
        c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap()
    else {
        panic!()
    };
    assert!(names(&c, agent.id).await.is_empty());

    let server = McpServer {
        name: "t".into(),
        transport: McpTransport::Stdio { command: "/bin/sh".into(), args: vec![script.display().to_string()] },
        env: BTreeMap::from([("TOKEN".into(), "s3cret-value-42".into())]),
        headers: BTreeMap::new(),
        projects: vec![],
        enabled: true,
        trust: false,
        sandbox: true,
    };
    let status = servers(&c, Request::McpAdd { server }).await;
    assert_eq!(status[0].state, McpState::Ready, "{status:?}");
    assert_eq!(status[0].env_names, ["TOKEN"]);
    assert!(!serde_json::to_string(&status).unwrap().contains("s3cret"));
    assert_eq!(names(&c, agent.id).await, ["t__change", "t__look"]);

    // A tool that only reads runs; the secret and the daemon's own environment stay out of its answer.
    let out = tool(&c, agent.id, "t__look").await;
    assert!(!out.is_error && out.output.contains("key is [secret]; daemon var=unset"), "{}", out.output);

    // A tool that may change something asks, and a "no" is a "no".
    let mut events = c.events();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let asking = {
        let c = c.clone();
        tokio::spawn(async move { tool(&c, agent.id, "t__change").await })
    };
    let id = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Event::PermissionRequested(p) = events.recv().await.unwrap() {
                break p.id;
            }
        }
    })
    .await
    .expect("a card");
    c.call(Request::ResolvePermission { id, allow: false, scope: PermissionScope::Once, reason: None }).await.unwrap();
    let out = asking.await.unwrap();
    assert!(out.is_error && out.output.contains("denied"), "{}", out.output);
    let made = data.join("mcp/t/made-by-server");
    assert!(!made.exists());

    servers(&c, Request::McpSet { name: "t".into(), enabled: None, trust: Some(true) }).await;
    let out = tool(&c, agent.id, "t__change").await;
    assert!(!out.is_error && out.output.contains("changed"), "{}", out.output);
    assert!(made.exists(), "the server writes in its own folder");

    // Off: no tools. The setup survives a restart, in a file only the owner can read.
    servers(&c, Request::McpSet { name: "t".into(), enabled: Some(false), trust: None }).await;
    assert!(names(&c, agent.id).await.is_empty());
    servers(&c, Request::McpSet { name: "t".into(), enabled: Some(true), trust: None }).await;
    daemon.shutdown().await;
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(data.join("auth/mcp-servers.json")).unwrap().permissions().mode() & 0o777, 0o600);
    let (daemon, c) = start(&data).await;
    let status = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let s = servers(&c, Request::McpServers).await;
            if s[0].state != McpState::Connecting {
                break s;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert!(status[0].state == McpState::Ready && status[0].trust && status[0].tools.len() == 2, "{status:?}");
    assert!(servers(&c, Request::McpRemove { name: "t".into() }).await.is_empty());

    // One that cannot start says why.
    let broken = McpServer {
        name: "broken".into(),
        transport: McpTransport::Stdio { command: "/bin/sh".into(), args: vec!["-c".into(), "echo no such thing >&2".into()] },
        env: BTreeMap::new(),
        headers: BTreeMap::new(),
        projects: vec![],
        enabled: true,
        trust: false,
        sandbox: true,
    };
    let status = servers(&c, Request::McpAdd { server: broken }).await;
    assert!(matches!(&status[0].state, McpState::Failed { error } if error.contains("no such thing")), "{status:?}");
    daemon.shutdown().await;
}
