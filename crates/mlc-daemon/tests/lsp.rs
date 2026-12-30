//! Language servers for agents (docs/specs/lsp.md): a real mlcd with the sandbox on, and the real rust-analyzer and
//! sourcekit-lsp. A computer without one of them says so and that half passes over it.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

async fn tool(c: &Client, agent: AgentId, name: &str, input: Value) -> ToolOutput {
    let r = tokio::time::timeout(Duration::from_secs(400), c.call(Request::InvokeTool { agent, name: name.into(), input })).await.expect("an answer");
    match r.unwrap() {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

fn installed(program: &str, args: &[&str]) -> bool { std::process::Command::new(program).args(args).output().is_ok_and(|o| o.status.success()) }

/// A daemon, a project made of `files`, and an agent in it.
async fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, mlc_daemon::DaemonHandle, Client, AgentId, std::path::PathBuf) {
    let dir = tempfile::Builder::new().prefix("mlcl").tempdir_in("/tmp").unwrap();
    let root = dir.path().join("p");
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(daemon.socket_path(), "lsp-test").await.unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root }).await.unwrap() else { panic!() };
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
    let workdir = daemon.workdir(cat.id, agent.id);
    (dir, daemon, c, agent.id, workdir)
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_analyzer_answers_on_the_working_copy() {
    if !installed("rustup", &["which", "rust-analyzer"]) {
        eprintln!("rust-analyzer is not installed; skipping");
        return;
    }
    let lib = "pub mod util;\n\npub fn total() -> u32 {\n    util::double(2)\n}\n";
    let (_dir, daemon, c, agent, workdir) = project(&[
        ("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        ("src/lib.rs", lib),
        ("src/util.rs", "/// Twice `n`.\npub fn double(n: u32) -> u32 {\n    n * 2\n}\n"),
    ])
    .await;
    let Response::Tools(tools) = c.call(Request::ListTools { agent }).await.unwrap() else { panic!() };
    assert!(tools.iter().any(|t| t.name == "code_diagnostics"));

    let at = json!({"path": "src/lib.rs", "line": 4, "symbol": "double"});
    let out = tool(&c, agent, "code_definition", at.clone()).await;
    assert!(out.output.contains("src/util.rs:2: pub fn double"), "{}", out.output);
    let out = tool(&c, agent, "code_references", at.clone()).await;
    assert!(out.output.contains("src/lib.rs:4") && out.output.contains("src/util.rs:2"), "{}", out.output);
    let out = tool(&c, agent, "code_hover", at).await;
    assert!(out.output.contains("Twice"), "{}", out.output);
    let out = tool(&c, agent, "code_diagnostics", json!({"path": "src/lib.rs"})).await;
    assert!(out.output.contains("No errors"), "{}", out.output);

    // An edit is seen: the next answer is about the new text.
    std::fs::write(workdir.join("src/lib.rs"), lib.replace("double(2)", "double(\"two\")")).unwrap();
    let out = tool(&c, agent, "code_diagnostics", json!({"path": "src/lib.rs"})).await;
    assert!(out.output.contains("src/lib.rs:4:") && out.output.contains("error"), "{}", out.output);

    let out = tool(&c, agent, "code_diagnostics", json!({"path": "../../../etc/hosts"})).await;
    assert!(out.is_error, "{}", out.output);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sourcekit_lsp_answers_on_the_working_copy() {
    if !installed("xcrun", &["--find", "sourcekit-lsp"]) {
        eprintln!("sourcekit-lsp is not installed; skipping");
        return;
    }
    let main = "public func total() -> Int {\n    return double(2)\n}\n";
    let (_dir, daemon, c, agent, workdir) = project(&[
        ("Package.swift", "// swift-tools-version:5.9\nimport PackageDescription\nlet package = Package(name: \"Demo\", targets: [.target(name: \"Demo\")])\n"),
        ("Sources/Demo/Total.swift", main),
        ("Sources/Demo/Util.swift", "/// Twice `n`.\npublic func double(_ n: Int) -> Int {\n    return n * 2\n}\n"),
    ])
    .await;
    let at = json!({"path": "Sources/Demo/Total.swift", "line": 2, "symbol": "double"});
    // Off until the owner says it may run outside the sandbox.
    let out = tool(&c, agent, "code_hover", at.clone()).await;
    assert!(out.is_error && out.output.contains("mlc setting lsp.swift_outside_sandbox true"), "{}", out.output);
    c.call(Request::SetSetting { key: "lsp.swift_outside_sandbox".into(), value: json!(true) }).await.unwrap();
    let out = tool(&c, agent, "code_definition", at.clone()).await;
    assert!(out.output.contains("Sources/Demo/Util.swift:2:"), "{}", out.output);
    let out = tool(&c, agent, "code_hover", at.clone()).await;
    assert!(out.output.contains("Twice"), "{}", out.output);
    let out = tool(&c, agent, "code_references", at).await;
    assert!(out.output.contains("Total.swift:2") && out.output.contains("Util.swift:2"), "{}", out.output);
    let out = tool(&c, agent, "code_diagnostics", json!({"path": "Sources/Demo/Total.swift"})).await;
    assert!(out.output.contains("No errors"), "{}", out.output);

    std::fs::write(workdir.join("Sources/Demo/Total.swift"), main.replace("double(2)", "double(\"two\")")).unwrap();
    let out = tool(&c, agent, "code_diagnostics", json!({"path": "Sources/Demo/Total.swift"})).await;
    assert!(out.output.contains("Total.swift:2:") && out.output.contains("error"), "{}", out.output);
    c.call(Request::SetSetting { key: "lsp.swift_outside_sandbox".into(), value: json!(false) }).await.unwrap();
    assert!(tool(&c, agent, "code_diagnostics", json!({"path": "Sources/Demo/Total.swift"})).await.is_error);
    daemon.shutdown().await;
}
