//! Effort clamping and per-agent tuning through the real spawn and update paths, and the statistics that come back
//! after a turn (docs/specs/providers.md §5, §7, §11). The model list comes from a fake provider `custom:tuned`.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::mock::ScriptedChat;
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, LlmResult};
use mlc_protocol::manage::AgentPatch;
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);

/// One MLC_HOME per test binary, and a shell home with nothing in it: the daemon looks for API keys in shell files.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlctuning").tempdir().unwrap().keep().canonicalize().unwrap();
        // SAFETY: set once, before any daemon of this test binary starts.
        unsafe {
            std::env::set_var("MLC_HOME", dir.join("mlc"));
            std::env::set_var("MLC_SHELL_HOME", &dir);
            std::env::set_var("HOME", &dir);
        }
        dir
    })
}

fn reasoning(efforts: &[&str], mandatory: bool) -> ReasoningCaps {
    let e: Vec<String> = efforts.iter().map(|s| s.to_string()).collect();
    ReasoningCaps::from_levels(true, mandatory, None, &e, None, false)
}

fn model(id: &str, reasoning: ReasoningCaps) -> ModelInfo {
    ModelInfo {
        provider: ProviderId::Custom("tuned".into()),
        id: id.into(),
        display_name: id.into(),
        context_window: 64_000,
        supports_reasoning: reasoning.supported,
        caps: ModelCaps { reasoning, ..Default::default() },
    }
}

/// `small` thinks at low..high and cannot be switched off, `big` can be switched off, `plain` does not reason.
/// Everything else is `inner` (an echo that records its requests).
struct Tuned {
    inner: Arc<ScriptedChat>,
}

#[async_trait::async_trait]
impl ChatBackend for Tuned {
    fn provider(&self) -> ProviderId { ProviderId::Custom("tuned".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        Ok(vec![
            model("small", reasoning(&["low", "medium", "high"], true)),
            model("big", reasoning(&["none", "low", "medium", "high"], false)),
            model("plain", ReasoningCaps::none()),
        ])
    }
    async fn stream(&self, r: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { self.inner.stream(r).await }
}

struct Env {
    dir: PathBuf,
    project: PathBuf,
    rec: Arc<ScriptedChat>,
}

impl Env {
    async fn start() -> (Env, DaemonHandle, Client) {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
        let project = dir.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("lib.rs"), "pub fn a() {}\n").unwrap();
        let rec = Arc::new(ScriptedChat::echo());
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.extra_backends = vec![Backend::Chat(Arc::new(Tuned { inner: rec.clone() }))];
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "tuning").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (Env { dir, project, rec }, d, c)
    }
}

impl Drop for Env {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

fn spec(name: &str, model: &str, effort: Option<&str>) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        provider: ProviderId::Custom("tuned".into()),
        model: model.into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: effort.map(str::to_string),
        tuning: Default::default(),
    }
}

async fn wait_for(rx: &mut broadcast::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(ev) if f(&ev) => return ev,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn create_category(c: &Client, env: &Env) -> Category {
    match c.call(Request::CreateCategory { name: "demo".into(), root: env.project.clone() }).await.unwrap() {
        Response::Category(cat) => cat,
        other => panic!("{other:?}"),
    }
}

async fn spawn(c: &Client, cat: CategoryId, spec: AgentSpec) -> AgentInfo {
    match c.call(Request::SpawnAgent { category: cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

async fn update(c: &Client, id: AgentId, patch: AgentPatch) -> AgentInfo {
    match c.call(Request::UpdateAgent { id, patch }).await.unwrap() {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

async fn listed(c: &Client, cat: CategoryId, id: AgentId) -> AgentInfo {
    match c.call(Request::ListAgents { category: Some(cat) }).await.unwrap() {
        Response::Agents(a) => a.into_iter().find(|a| a.id == id).expect("listed"),
        other => panic!("{other:?}"),
    }
}

fn effort_patch(e: Option<&str>) -> AgentPatch { AgentPatch { reasoning_effort: Some(e.map(str::to_string)), ..Default::default() } }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_effort_follows_the_model_at_spawn_and_on_every_update() {
    let (env, daemon, c) = Env::start().await;
    let cat = create_category(&c, &env).await;

    // Spawn: a level the model lacks becomes the nearest; the stored spec says so everywhere.
    let a = spawn(&c, cat.id, spec("alpha", "small", Some("max"))).await;
    assert_eq!(a.spec.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(daemon.store().get_agent(a.id).unwrap().unwrap().spec.reasoning_effort.as_deref(), Some("high"));
    // A model that does not reason keeps no effort; one the provider does not list keeps the request.
    assert_eq!(spawn(&c, cat.id, spec("beta", "plain", Some("high"))).await.spec.reasoning_effort, None);
    assert_eq!(spawn(&c, cat.id, spec("gamma", "unlisted", Some("high"))).await.spec.reasoning_effort.as_deref(), Some("high"));

    // A new model re-clamps what was chosen before.
    let up = update(&c, a.id, AgentPatch { model: Some("plain".into()), ..Default::default() }).await;
    assert_eq!((up.spec.model.as_str(), up.spec.reasoning_effort.clone()), ("plain", None));
    let up = update(&c, a.id, AgentPatch { model: Some("big".into()), reasoning_effort: Some(Some("none".into())), ..Default::default() }).await;
    assert_eq!(up.spec.reasoning_effort.as_deref(), Some("none"));
    let up = update(&c, a.id, AgentPatch { model: Some("small".into()), ..Default::default() }).await;
    assert_eq!(up.spec.reasoning_effort, None, "a model that cannot be switched off does not keep `none`");

    // A new level is clamped to the model, and a request that clamps to what is stored changes nothing.
    assert_eq!(update(&c, a.id, effort_patch(Some("xhigh"))).await.spec.reasoning_effort.as_deref(), Some("high"));
    let mut events = c.events();
    let same = update(&c, a.id, effort_patch(Some("max"))).await;
    assert_eq!(same.spec.reasoning_effort.as_deref(), Some("high"));
    assert!(tokio::time::timeout(Duration::from_millis(300), wait_for(&mut events, "a restart", |e| matches!(e, Event::MessageCreated(_)))).await.is_err(), "no notice, no restart");

    // The clamped value is what the provider is asked for.
    let mut events = c.events();
    c.call(Request::SendMessage { room: a.room, text: "hello".into() }).await.unwrap();
    wait_for(&mut events, "the answer", |e| matches!(e, Event::MessageFinished { room, .. } if *room == a.room)).await;
    assert_eq!(env.rec.requests.lock().unwrap().last().unwrap().reasoning_effort.as_deref(), Some("high"));
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tuning_is_stored_with_the_spec_in_range_and_announced() {
    let (env, daemon, c) = Env::start().await;
    let cat = create_category(&c, &env).await;
    let mut s = spec("alpha", "big", None);
    s.tuning = AgentTuning { compact: Some(CompactTuning { enabled: None, threshold_pct: Some(1), model: None }), ..Default::default() };
    let a = spawn(&c, cat.id, s).await;
    assert_eq!(a.spec.tuning.compact.as_ref().and_then(|c| c.threshold_pct), Some(10));

    let mut events = c.events();
    let tuning = AgentTuning { guardrails: Some(GuardrailPreset::High), speed: Some(Speed::Fast), key: Some(" work ".into()), ..Default::default() };
    let up = update(&c, a.id, AgentPatch { tuning: Some(tuning), ..Default::default() }).await;
    assert_eq!((up.spec.tuning.guardrails, up.spec.tuning.speed, up.spec.tuning.key.as_deref()), (Some(GuardrailPreset::High), Some(Speed::Fast), Some("work")));
    let ev = wait_for(&mut events, "the notice", |e| matches!(e, Event::MessageCreated(m) if m.room == a.room && m.author == Author::System)).await;
    let Event::MessageCreated(notice) = ev else { unreachable!() };
    assert!(notice.text().contains("Guardrails are now High") && notice.text().contains("Fast mode is on"), "{}", notice.text());
    // It survives in the store and in what clients list; the effort was not touched by a tuning-only change.
    assert_eq!(daemon.store().get_agent(a.id).unwrap().unwrap().spec.tuning.guardrails, Some(GuardrailPreset::High));
    assert_eq!(listed(&c, cat.id, a.id).await.spec.tuning.speed, Some(Speed::Fast));
    // The same tuning again is nothing to do.
    let again = update(&c, a.id, AgentPatch { tuning: Some(up.spec.tuning.clone()), ..Default::default() }).await;
    assert_eq!(again.spec, up.spec);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turns_are_counted_and_the_numbers_reach_clients_and_survive_updates() {
    let (env, daemon, c) = Env::start().await;
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("alpha", "big", None)).await;
    assert_eq!(listed(&c, cat.id, a.id).await.meta.stats.turns, 0);

    let mut events = c.events();
    for text in ["one", "two"] {
        c.call(Request::SendMessage { room: a.room, text: text.into() }).await.unwrap();
        wait_for(&mut events, "the answer", |e| matches!(e, Event::MessageFinished { room, .. } if *room == a.room)).await;
    }
    // Reported before the turn's last message, announced as an agent update with the totals.
    let ev = wait_for(&mut events, "stats in an update", |e| matches!(e, Event::AgentUpserted(i) if i.id == a.id && i.meta.stats.turns == 2)).await;
    let Event::AgentUpserted(info) = ev else { unreachable!() };
    assert_eq!((info.meta.stats.failed_turns, info.meta.stats.compactions), (0, 0));
    let l = listed(&c, cat.id, a.id).await;
    assert_eq!(l.meta.stats.turns, 2);
    assert!(l.meta.stats.avg_turn_ms < 30_000);

    // An update restarts the actor; its numbers stay, in the answer and in the stored record's list entry.
    let up = update(&c, a.id, AgentPatch { name: Some("alpha two".into()), ..Default::default() }).await;
    assert_eq!(up.meta.stats.turns, 2);
    assert_eq!(listed(&c, cat.id, a.id).await.meta.stats.turns, 2);
    daemon.shutdown().await;
}
