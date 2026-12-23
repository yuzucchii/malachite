//! Claude Code runs its commands itself, with the environment its session was started with. The daemon runs under a
//! LaunchAgent with a bare PATH, so the session gets the PATH of the owner's own shell, as `bash` and `run_code` do.

use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Backend, LlmResult};
use mlc_protocol::*;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// A backend with its own loop that reports the PATH each session is started with.
struct External(mpsc::UnboundedSender<Option<String>>);

struct Session;

#[async_trait::async_trait]
impl AgentSession for Session {
    async fn send(&self, _: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        Ok(futures::stream::iter([AgentEvent::TextDelta { text: "ok".into() }, AgentEvent::TurnDone { error: None }].map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

#[async_trait::async_trait]
impl AgentBackend for External {
    fn provider(&self) -> ProviderId { ProviderId::Custom("ext".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        let _ = self.0.send(cfg.env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone()));
        Ok(Box::new(Session))
    }
}

#[tokio::test]
async fn claude_codes_shell_has_the_owners_path() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    // The owner's shell: what `-lic 'printf … "$PATH"'` prints there.
    let shell = dir.join("shell");
    std::fs::write(&shell, "#!/bin/sh\nPATH=/owner/tools/bin:/usr/bin:/bin\nexec /bin/sh -c \"$2\"\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    // SAFETY: the only test of this binary, before any daemon starts.
    unsafe {
        std::env::set_var("MLC_HOME", dir.join("mlc"));
        std::env::set_var("MLC_SHELL_HOME", &dir);
        std::env::set_var("SHELL", &shell);
    }
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();

    let (tx, mut started) = mpsc::unbounded_channel();
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    cfg.extra_backends = vec![Backend::Agent(Arc::new(External(tx)))];
    let d = Daemon::start(cfg).await.unwrap();
    let c = Client::connect(d.socket_path(), "path-test").await.unwrap();
    let category = match c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() {
        Response::Category(cat) => cat.id,
        other => panic!("{other:?}"),
    };
    let spec = AgentSpec {
        name: "Worker".into(),
        provider: ProviderId::Custom("ext".into()),
        model: "mock".into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    c.call(Request::SpawnAgent { category, spec, placement: AgentPlacement::NewChannel, initial_prompt: Some("go".into()) }).await.unwrap();
    let path = tokio::time::timeout(Duration::from_secs(30), started.recv()).await.unwrap().unwrap().expect("a PATH");
    assert!(path.starts_with("/owner/tools/bin:"), "{path}");
}
