//! Capabilities per model through the socket (docs/specs/capabilities.md §2.2, §6, §7, §8): what Malachite
//! provides, an agent's resolved capabilities, the helper settings, and native wins (a Claude Code agent is not
//! offered Malachite's web tools while its own WebSearch and WebFetch do the work).

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
use mlc_protocol::capability::{Capability, Resolution, ResolvedCapabilities, fixes};
use mlc_protocol::tuning::settings;
use mlc_protocol::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// One MLC_HOME per test binary; each test gets its own data dir and socket inside it.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlccap").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

/// A self-hosted Firecrawl needs no key: web search is then provided by Malachite. Nothing listens there; no test
/// searches for real.
const LOCAL_FIRECRAWL: &str = "http://127.0.0.1:9/";

struct Env {
    _dir: tempfile::TempDir,
    daemon: DaemonHandle,
    c: Client,
    category: CategoryId,
}

async fn start(extra: Vec<Backend>) -> Env { start_with(extra, false).await }

async fn start_with(extra: Vec<Backend>, chordinator: bool) -> Env {
    let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
    cfg.extra_backends = extra;
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.checkpoint_interval = Duration::from_millis(200);
    cfg.claude_binary = Some(dir.path().join("no-claude-here"));
    cfg.chordinator = chordinator;
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(daemon.socket_path(), "caps").await.unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
    Env { _dir: dir, daemon, c, category: cat.id }
}

impl Env {
    async fn agent(&self, name: &str, provider: ProviderId, model: &str) -> AgentInfo {
        let spec = AgentSpec {
            name: name.into(),
            provider,
            model: model.into(),
            system_prompt: None,
            permission_mode: PermissionMode::FullAuto,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let r = self.c.call(Request::SpawnAgent { category: self.category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap();
        let Response::Agent(a) = r else { panic!("{r:?}") };
        a
    }

    async fn set(&self, key: &str, value: serde_json::Value) -> Result<(), String> {
        self.c.call(Request::SetSetting { key: key.into(), value }).await.map(|_| ()).map_err(|e| e.to_string())
    }

    async fn services(&self) -> capability::HarnessServices {
        let r = self.c.call(Request::HarnessServices).await.unwrap();
        let Response::HarnessServices(s) = r else { panic!("{r:?}") };
        s
    }

    async fn resolve(&self, provider: ProviderId, model: &str, agent: Option<AgentId>) -> ResolvedCapabilities {
        let r = self.c.call(Request::ResolveCapabilities { provider, model: model.into(), agent }).await.unwrap();
        let Response::Capabilities(caps) = r else { panic!("{r:?}") };
        caps
    }

    async fn tools(&self, agent: AgentId) -> Vec<String> {
        let r = self.c.call(Request::ListTools { agent }).await.unwrap();
        let Response::Tools(tools) = r else { panic!("{r:?}") };
        tools.into_iter().map(|t| t.name).collect()
    }
}

fn mock() -> ProviderId { ProviderId::Custom("mock".into()) }

fn resolution(caps: &ResolvedCapabilities, cap: Capability) -> Resolution { caps.get(cap).unwrap_or_else(|| panic!("{cap:?} missing")).resolution.clone() }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_code_uses_its_own_web_tools_and_is_not_offered_malachites() {
    let env = start(vec![]).await;
    env.set("providers.firecrawl.base_url", json!(LOCAL_FIRECRAWL)).await.unwrap();
    let cc = env.agent("cc", ProviderId::ClaudeCode, "").await;
    let chat = env.agent("chat", mock(), "mock").await;

    // The chat-loop agent gets Malachite's search, so the tool would be there to offer.
    let chat_tools = env.tools(chat.id).await;
    assert!(chat_tools.iter().any(|t| t == "web_search") && chat_tools.iter().any(|t| t == "web_fetch"), "{chat_tools:?}");
    let tools = env.tools(cc.id).await;
    assert!(!tools.iter().any(|t| t == "web_search" || t == "web_fetch"), "{tools:?}");
    assert!(tools.iter().any(|t| t == "vcs_status"), "the rest stays: {tools:?}");

    for (tool, native) in [("web_search", "WebSearch"), ("web_fetch", "WebFetch")] {
        let input = if tool == "web_search" { json!({"query": "rust"}) } else { json!({"url": "https://docs.rs/"}) };
        let e = env.c.call(Request::InvokeTool { agent: cc.id, name: tool.into(), input }).await.unwrap_err();
        let m = e.to_string();
        assert!(m.contains(tool) && m.contains(native), "{tool}: {m}");
    }
    // Other tools still run.
    let r = env.c.call(Request::InvokeTool { agent: cc.id, name: "vcs_status".into(), input: json!({}) }).await.unwrap();
    assert!(matches!(r, Response::ToolOutput(_)), "{r:?}");

    // What the UI is told about that agent.
    let caps = env.resolve(ProviderId::ClaudeCode, "", Some(cc.id)).await;
    assert_eq!(resolution(&caps, Capability::WebSearch), Resolution::Native { via: Some("WebSearch".into()) });
    assert_eq!(resolution(&caps, Capability::WebFetch), Resolution::Native { via: Some("WebFetch".into()) });
    assert!(caps.is_native(Capability::ImageIn) && caps.is_native(Capability::FileIn));
    assert_eq!(resolution(&caps, Capability::Browser), Resolution::Unavailable { fix: None }, "its Bash has no sandbox browser");
    assert_eq!(caps.suppressed_tools().len(), 2);
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_model_searches_through_malachite_and_is_told_the_fix_when_nobody_can() {
    let env = start(vec![]).await;
    let chat = env.agent("chat", mock(), "mock").await;
    // Nothing set up: no search, and the fix says where to get it.
    assert_eq!(env.services().await.web_search, None);
    let caps = env.resolve(mock(), "mock", Some(chat.id)).await;
    assert_eq!(resolution(&caps, Capability::WebSearch), Resolution::Unavailable { fix: Some(fixes::SEARCH_KEY.into()) });
    assert!(!env.tools(chat.id).await.iter().any(|t| t == "web_search"));
    // Reading pages works without a key (a guarded plain GET).
    assert_eq!(resolution(&caps, Capability::WebFetch).tool(), Some("web_fetch"));

    // A self-hosted Firecrawl: Malachite searches with it.
    env.set("providers.firecrawl.base_url", json!(LOCAL_FIRECRAWL)).await.unwrap();
    assert_eq!(env.services().await.web_search.as_deref(), Some("Firecrawl"));
    let caps = env.resolve(mock(), "mock", Some(chat.id)).await;
    assert_eq!(resolution(&caps, Capability::WebSearch), Resolution::Malachite { tool: "web_search".into(), via: Some("Firecrawl".into()) });
    assert!(env.tools(chat.id).await.iter().any(|t| t == "web_search"));
    assert!(caps.suppressed_tools().is_empty());
    // Without an agent: the model as any agent would have it.
    let any = env.resolve(mock(), "mock", None).await;
    assert_eq!(resolution(&any, Capability::WebSearch).tool(), Some("web_search"));
    // An agent that does not exist is an error, not a guess.
    let e = env.c.call(Request::ResolveCapabilities { provider: mock(), model: "mock".into(), agent: Some(AgentId::new()) }).await.unwrap_err();
    assert!(matches!(e, mlc_client::ClientError::Rpc(RpcError { code: ErrorCode::NotFound, .. })), "{e:?}");
    env.daemon.shutdown().await;
}

/// A provider that lists one model that makes images and reads only text.
struct Painters;

#[async_trait::async_trait]
impl ChatBackend for Painters {
    fn provider(&self) -> ProviderId { ProviderId::Custom("painters".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        let caps = ModelCaps { input_modalities: vec!["text".into()], output_modalities: vec!["image".into()], ..Default::default() };
        Ok(vec![ModelInfo { provider: self.provider(), id: "pic".into(), display_name: "Pic".into(), context_window: 8_000, supports_reasoning: false, caps }])
    }
    async fn stream(&self, _r: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { Err(LlmError::Other("unused".into())) }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_helper_settings_are_checked_and_honoured() {
    let env = start(vec![Backend::Chat(Arc::new(Painters))]).await;
    for bad in [json!("sometimes"), json!(7), json!({"provider": "custom:mock"}), json!({"provider": "custom:mock", "model": " "})] {
        let e = env.set(settings::VISION_HELPER, bad.clone()).await.unwrap_err();
        assert!(e.contains("auto") && e.contains("off"), "{bad}: {e}");
    }
    // A model its list says cannot read the input itself is no helper.
    for (key, can) in [(settings::VISION_HELPER, "see images"), (settings::AUDIO_HELPER, "hear audio")] {
        let e = env.set(key, json!({"provider": "custom:painters", "model": "pic"})).await.unwrap_err();
        assert!(e.contains(&format!("Pic cannot {can} itself: choose a model that can")), "{e}");
    }
    assert!(env.set(settings::FILE_TEXT, json!("maybe")).await.is_err());
    // Only the mock and the painters are here, Auto never picks the mock, and the painters' model only paints.
    let s = env.services().await;
    assert_eq!((s.vision_helper, s.audio_helper, s.image_maker.map(|m| m.model)), (None, None, Some("pic".into())));
    let caps = env.resolve(mock(), "mock", None).await;
    assert_eq!(resolution(&caps, Capability::ImageIn), Resolution::Unavailable { fix: Some(fixes::VISION_HELPER.into()) });

    // The owner picks a model: it is the helper, named for people.
    env.set(settings::VISION_HELPER, json!({"provider": "custom:mock", "model": "mock-vision"})).await.unwrap();
    let s = env.services().await;
    let h = s.vision_helper.expect("the chosen helper");
    assert_eq!((h.provider.clone(), h.model.as_str()), (mock(), "mock-vision"));
    assert!(h.label.contains("Mock (vision)"), "{}", h.label);
    let caps = env.resolve(mock(), "mock", None).await;
    let Resolution::Malachite { tool, via } = resolution(&caps, Capability::ImageIn) else { panic!() };
    assert_eq!(tool, "read_file");
    assert!(via.unwrap().contains("vision helper"));
    // A model that sees needs no helper.
    assert!(env.resolve(mock(), "mock-vision", None).await.is_native(Capability::ImageIn));

    // Off is off.
    env.set(settings::VISION_HELPER, json!("off")).await.unwrap();
    assert_eq!(env.services().await.vision_helper, None);
    // PDF text can be switched off.
    env.set(settings::FILE_TEXT, json!("off")).await.unwrap();
    assert!(!env.services().await.file_text);
    let caps = env.resolve(mock(), "mock", None).await;
    assert_eq!(resolution(&caps, Capability::FileIn), Resolution::Unavailable { fix: Some(fixes::FILE_TEXT.into()) });
    env.daemon.shutdown().await;
}

/// Every Malachite route an agent is shown goes through a tool it is offered; an input a helper serves on delivery
/// needs none, so the Chordinator keeps those.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_malachite_route_goes_through_a_tool_the_agent_is_offered() {
    let env = start_with(vec![], true).await;
    env.set("providers.firecrawl.base_url", json!(LOCAL_FIRECRAWL)).await.unwrap();
    for key in [settings::VISION_HELPER, settings::AUDIO_HELPER] {
        env.set(key, json!({"provider": "custom:mock", "model": "mock-vision"})).await.unwrap();
    }
    let Response::Agents(all) = env.c.call(Request::ListAgents { category: Some(env.category) }).await.unwrap() else { panic!() };
    let chord = all.into_iter().find(|a| a.spec.name.eq_ignore_ascii_case("chordinator")).expect("every project has one");
    let cc = env.agent("cc", ProviderId::ClaudeCode, "").await;
    let chat = env.agent("chat", mock(), "mock").await;
    for (a, coordinator) in [(&chord, true), (&cc, false), (&chat, false)] {
        let caps = env.resolve(a.spec.provider.clone(), "", Some(a.id)).await;
        let tools = env.tools(a.id).await;
        let mut routes = 0;
        for item in &caps.items {
            let Resolution::Malachite { tool, .. } = &item.resolution else { continue };
            routes += 1;
            if coordinator && matches!(item.cap, Capability::ImageIn | Capability::FileIn | Capability::AudioIn) {
                continue;
            }
            // The resolver's `run_command` is Claude Code's own Bash, and the chat loop's `bash`.
            let tool = match tool.as_str() {
                "run_command" if a.spec.provider == ProviderId::ClaudeCode => continue,
                "run_command" => "bash",
                t => t,
            };
            assert!(tools.iter().any(|t| t == tool), "{}: {:?} goes through {tool}, which it is not offered: {tools:?}", a.spec.name, item.cap);
        }
        assert!(routes > 0, "{}: nothing went through Malachite", a.spec.name);
    }
    // The Chordinator is offered no web tools: the web is out of its reach, with nothing to fix.
    let caps = env.resolve(chord.spec.provider.clone(), "", Some(chord.id)).await;
    for cap in [Capability::WebSearch, Capability::WebFetch] {
        assert_eq!(resolution(&caps, cap), Resolution::Unavailable { fix: None }, "{cap:?}");
    }
    let caps = env.resolve(mock(), "mock", Some(chat.id)).await;
    assert_eq!(resolution(&caps, Capability::WebSearch).tool(), Some("web_search"));
    env.daemon.shutdown().await;
}

/// A provider whose model list never comes.
struct Hung;

#[async_trait::async_trait]
impl ChatBackend for Hung {
    fn provider(&self) -> ProviderId { ProviderId::Custom("hung".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        tokio::time::sleep(Duration::from_secs(600)).await;
        Ok(Vec::new())
    }
    async fn stream(&self, _r: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { Err(LlmError::Other("unused".into())) }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_services_answer_within_three_seconds_with_a_provider_down() {
    let env = start(vec![Backend::Chat(Arc::new(Hung))]).await;
    for _ in 0..2 {
        let t = Instant::now();
        let s = env.services().await;
        assert!(t.elapsed() < Duration::from_secs(3), "took {:?}", t.elapsed());
        assert!(s.web_fetch);
        let t = Instant::now();
        env.resolve(ProviderId::Custom("hung".into()), "anything", None).await;
        assert!(t.elapsed() < Duration::from_secs(3), "took {:?}", t.elapsed());
    }
    env.daemon.shutdown().await;
}
