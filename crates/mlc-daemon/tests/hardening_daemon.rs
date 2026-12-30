//! Audit fixes of the daemon: a default model is never the made-up "default", a base URL set through the generic
//! settings request takes effect, and every listed model carries its intelligence.

mod provider_common;

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::*;
use mlc_protocol::*;
use provider_common::{Fake, Harness, isolate};
use std::sync::Arc;

/// A provider whose model list cannot be read (bad key, network down, slow API).
struct NoList(ProviderId);

#[async_trait::async_trait]
impl ChatBackend for NoList {
    fn provider(&self) -> ProviderId { self.0.clone() }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Err(LlmError::Other("HTTP 401".into())) }
    async fn stream(&self, _r: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { Err(LlmError::Other("unused".into())) }
}

async fn start_with_unreadable(providers: &[&str]) -> (DaemonHandle, Client, Category, std::path::PathBuf) {
    let root = isolate(None);
    let dir = tempfile::Builder::new().prefix("d").tempdir_in(root).unwrap().keep();
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.extra_backends = providers.iter().map(|p| Backend::Chat(Arc::new(NoList(ProviderId::Hosted((*p).into()))))).collect();
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "hardening").await.expect("client connects");
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!("no category") };
    (d, c, cat, dir)
}

fn spec(name: &str, provider: &str, model: &str) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        provider: provider.parse().unwrap(),
        model: model.into(),
        system_prompt: None,
        permission_mode: PermissionMode::ReadOnly,
        reasoning_effort: None,
        tuning: Default::default(),
    }
}

async fn spawn(c: &Client, cat: CategoryId, spec: AgentSpec) -> Result<AgentInfo, mlc_client::ClientError> {
    match c.call(Request::SpawnAgent { category: cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await? {
        Response::Agent(a) => Ok(a),
        other => panic!("{other:?}"),
    }
}

/// Conversations and the socket are for the person who runs mlcd, whatever the folder allowed before.
#[tokio::test]
async fn other_users_of_the_computer_see_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let root = isolate(None);
    let dir = tempfile::Builder::new().prefix("d").tempdir_in(root).unwrap().keep();
    let data = dir.join("h");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = DaemonConfig::with_data_dir(&data);
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    (cfg.index_watch, cfg.sandbox, cfg.subzero, cfg.chordinator) = (false, false, false, false);
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&data), mode(d.socket_path())), (0o700, 0o600));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn an_unreadable_model_list_gives_the_catalogs_best_model_or_a_refusal_never_default() {
    // `deepseek` is a catalog provider with models of its own; `together` is an aggregator: the catalog knows no
    // model that is its own.
    let (_d, c, cat, dir) = start_with_unreadable(&["deepseek", "together"]).await;

    let a = spawn(&c, cat.id, spec("Ada", "hosted:deepseek", "")).await.expect("the catalog knows deepseek's models");
    assert_ne!(a.spec.model, "default");
    assert!(a.spec.model.starts_with("deepseek-"), "the provider's own name for a model, not OpenRouter's `deepseek/...`: {}", a.spec.model);

    let refused = spawn(&c, cat.id, spec("Bo", "hosted:together", "")).await.expect_err("nothing is known of together's models");
    let text = refused.to_string();
    assert!(text.contains("could not be read"), "{text}");
    // Nothing was created for the refused agent.
    let Response::Agents(all) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert!(all.iter().all(|a| a.spec.name != "Bo"), "{all:?}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_stored_default_model_is_replaced_when_the_agent_starts() {
    let (_d, c, cat, dir) = start_with_unreadable(&["deepseek"]).await;
    // What older builds stored.
    let a = spawn(&c, cat.id, spec("Cy", "hosted:deepseek", "default")).await.unwrap();
    assert_eq!(a.spec.model, "default");
    let r = AgentRef::Id { id: a.id };
    c.call(Request::AgentOff { agent: r.clone(), confirm_busy: true }).await.unwrap();
    c.call(Request::AgentOn { agent: r, deliver: None }).await.unwrap();
    let Response::Agents(all) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    let model = &all.iter().find(|x| x.id == a.id).unwrap().spec.model;
    assert!(model.starts_with("deepseek-"), "re-resolved from the catalog: {model}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_base_url_set_by_the_generic_setting_request_rebuilds_the_backends() {
    isolate(None);
    let h = Harness::start().await;
    let ds = ProviderId::Hosted("deepseek".into());
    h.set_key(&ds, None, "ds-key-0123456789abcdef", false).await.unwrap();
    // Dead end first (through the dedicated request), so nothing here ever leaves the machine.
    h.ok(Request::SetProviderConfig { provider: ds.clone(), base_url: Some(Some("http://127.0.0.1:1/v1".into())) }).await;
    let fake = Fake::start(200, r#"{"data":[{"id":"deepseek-fake-model"}]}"#).await;

    h.ok(Request::SetSetting { key: "providers.deepseek.base_url".into(), value: serde_json::json!(format!("{}/v1", fake.url)) }).await;
    let Response::Models(models) = h.ok(Request::ListModels { provider: Some(ds.clone()) }).await else { panic!() };
    assert!(models.iter().any(|m| m.id == "deepseek-fake-model"), "the backend still talks to the old address: {models:?}");
    assert!(fake.requests().iter().any(|r| r.starts_with("get /v1/models ")), "{:?}", fake.requests());
}

#[tokio::test]
async fn listed_models_carry_their_intelligence() {
    isolate(None);
    let h = Harness::start().await;
    let Response::Models(all) = h.ok(Request::ListModels { provider: None }).await else { panic!() };
    assert!(!all.is_empty());

    let claude: Vec<&ModelInfo> = all.iter().filter(|m| m.provider == ProviderId::ClaudeCode).collect();
    assert!(!claude.is_empty() && claude.iter().all(|m| m.caps.intelligence == Some(60.0)), "{claude:?}");

    let or: Vec<&ModelInfo> = all.iter().filter(|m| m.provider == ProviderId::OpenRouter).collect();
    assert!(or.len() > 100);
    let known = or.iter().filter(|m| m.caps.intelligence.is_some()).count();
    assert!(known * 10 >= or.len() * 7, "only {known} of {} OpenRouter models have an intelligence", or.len());
    let opus = or.iter().find(|m| m.id == "anthropic/claude-opus-5.5").expect("in the snapshot");
    assert_eq!(opus.caps.intelligence, Some(47.6), "the table's value, not a guess");
}
