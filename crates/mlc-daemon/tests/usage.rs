//! Usage requests and events end to end (docs/specs/usage.md §3, §5): `Event::UsageChanged` goes only to clients
//! that announced `usage.v1` (an older client stays connected and never sees it), the status shows the book, each
//! agent's spend and the caps, pause on warning is validated and kept, and `RefreshUsage` reads OpenRouter's credit
//! from its `/key` endpoint (a local fake server here) without ever saying the key. Claude Code on an API key books
//! the dollars its CLI reports and can be capped.

mod provider_common;

use mlc_client::Client;
use mlc_daemon::usage::testing;
use mlc_protocol::usage::{self, CapScope, CostSource, LimitStatus, MeterSource, UsageMeter, UsageStatus, UsageWindow};
use mlc_protocol::*;
use provider_common::{Fake, Harness, isolate};
use std::time::Duration;

const OR_KEY: &str = "sk-or-v1-0123456789abcdef0123456789ab-usag";

fn mock() -> ProviderId { "custom:mock".parse().unwrap() }

async fn agent(h: &Harness) -> AgentInfo { spawn(h, "Alice", mock(), "mock").await }

async fn spawn(h: &Harness, name: &str, provider: ProviderId, model: &str) -> AgentInfo {
    let root = tempfile::Builder::new().prefix("proj").tempdir_in(isolate(None)).unwrap().keep();
    let Response::Category(cat) = h.ok(Request::CreateCategory { name: "demo".into(), root }).await else { panic!("no category") };
    let spec = AgentSpec {
        name: name.into(),
        provider,
        model: model.into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    match h.ok(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

async fn status(h: &Harness) -> UsageStatus {
    match h.ok(Request::UsageStatus { agent: None }).await {
        Response::Usage(s) => s,
        other => panic!("{other:?}"),
    }
}

fn five_hour(pct: f32) -> UsageWindow {
    let mut w = UsageWindow::new("five_hour", LimitStatus::Allowed);
    w.used_pct = Some(pct);
    w.window_minutes = Some(300);
    w
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usage_changed_reaches_only_clients_that_speak_usage_v1() {
    isolate(None);
    let h = Harness::start().await;
    let alice = agent(&h).await;
    // The harness's client is an older one: its Hello lists nothing.
    let ui = Client::connect_as(h.daemon.socket_path(), "malachite-ui", Some(mlc_protocol::build::current("malachite-ui"))).await.unwrap();
    ui.call(Request::Subscribe { category: None }).await.unwrap();
    let mut ui_events = ui.events();

    testing::record_meter(&h.daemon, alice.id, UsageMeter::Windows { windows: vec![five_hour(42.0)] }).await;
    let report = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(Event::UsageChanged(r)) = ui_events.recv().await {
                return r;
            }
        }
    })
    .await
    .expect("a usage.v1 client is told");
    assert_eq!((report.provider.clone(), report.account.as_str(), report.source), (mock(), "default", MeterSource::Stream));
    assert_eq!(report.meter.windows().first().and_then(|w| w.used_pct), Some(42.0));

    // Something both see, after the report: the older client got that and nothing about usage before it.
    h.ok(Request::SendMessage { room: alice.room, text: "marker".into() }).await;
    let mut seen = false;
    for _ in 0..400 {
        seen = h.log.events.lock().unwrap().iter().any(|e| matches!(e, Event::MessageCreated(m) if m.text() == "marker"));
        if seen {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(seen, "the older client still gets events");
    assert!(!h.log.events.lock().unwrap().iter().any(|e| matches!(e, Event::UsageChanged(_))), "an older client is never sent UsageChanged");
    // And it is still connected and served.
    assert!(matches!(h.ok(Request::ListAgents { category: None }).await, Response::Agents(_)));
    // Both read the status.
    assert_eq!(status(&h).await.providers.len(), 1);
    let Response::Usage(s) = ui.call(Request::UsageStatus { agent: Some(alice.id) }).await.unwrap() else { panic!() };
    assert_eq!(s.agents.len(), 1);
    drop(ui);
    h.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_status_shows_the_book_spend_caps_and_pause_on_warning() {
    isolate(None);
    let h = Harness::start().await;
    let alice = agent(&h).await;
    let st = status(&h).await;
    assert!(st.providers.is_empty() && st.caps.is_empty() && !st.pause_on_warning && st.pause_at_pct.is_none(), "{st:?}");
    let mine = st.agents.iter().find(|a| a.agent == alice.id).unwrap();
    assert!(mine.spend.is_zero() && mine.hold.is_none() && mine.cap_micro_usd.is_none());

    // A request the provider priced, then one it did not (the model has no price either: tokens only).
    let metered = |spent: Option<u64>, source: CostSource| UsageMeter::Metered {
        input_tokens: 1_000,
        output_tokens: 200,
        cached_tokens: 0,
        spent_micro_usd: spent,
        cost_source: source,
        credits_left_micro_usd: None,
        credit_limit_micro_usd: None,
    };
    testing::record_meter(&h.daemon, alice.id, metered(Some(12_345), CostSource::Provider)).await;
    testing::record_meter(&h.daemon, alice.id, metered(None, CostSource::None)).await;
    let st = status(&h).await;
    let mine = st.agents.iter().find(|a| a.agent == alice.id).unwrap();
    assert_eq!((mine.spend.micro_usd, mine.spend.estimated), (12_345, false));
    let book = st.providers.iter().find(|r| r.provider == mock()).expect("the key's account is in the book");
    let UsageMeter::Metered { input_tokens, output_tokens, spent_micro_usd, cost_source, .. } = &book.meter else { panic!("{book:?}") };
    assert_eq!((*input_tokens, *output_tokens, *spent_micro_usd, *cost_source), (2_000, 400, Some(12_345), CostSource::Provider));

    // Caps: the default applies to every API-metered agent without its own.
    h.ok(Request::SetSpendCap { scope: CapScope::Default, micro_usd: Some(5_000_000) }).await;
    let st = status(&h).await;
    assert_eq!(st.caps.default_micro_usd, Some(5_000_000));
    assert_eq!(st.agents.iter().find(|a| a.agent == alice.id).unwrap().cap_micro_usd, Some(5_000_000));
    h.ok(Request::SetSpendCap { scope: CapScope::Swarm(alice.id), micro_usd: Some(9_000_000) }).await;
    assert_eq!(status(&h).await.caps.swarms.get(&alice.id), Some(&9_000_000), "a swarm cap is kept under the tree's root");
    let stored = h.ok(Request::GetSetting { key: usage::settings::CAPS.into() }).await;
    assert!(format!("{stored:?}").contains("5000000"), "{stored:?}");
    // A cap of nothing would stop the agent before its first step: refused, and the caps stay as they were.
    for scope in [CapScope::Default, CapScope::Agent(alice.id), CapScope::Swarm(alice.id)] {
        let e = h.err(Request::SetSpendCap { scope, micro_usd: Some(0) }).await;
        assert_eq!(e.code, ErrorCode::BadRequest);
        assert!(e.message.starts_with("A $0.00 cap would stop the agent before its first step"), "{}", e.message);
    }
    let st = status(&h).await;
    assert_eq!((st.caps.default_micro_usd, st.caps.agents.get(&alice.id), st.caps.swarms.get(&alice.id)), (Some(5_000_000), None, Some(&9_000_000)));

    // Pause on warning: off by default, validated, kept.
    let e = h.err(Request::SetPauseOnWarning { on: true, at_pct: Some(0) }).await;
    assert_eq!(e.code, ErrorCode::BadRequest);
    assert_eq!(e.message, "0% is not a threshold: give a percentage from 1 to 100");
    let e = h.err(Request::SetPauseOnWarning { on: true, at_pct: Some(101) }).await;
    assert_eq!(e.code, ErrorCode::BadRequest);
    h.ok(Request::SetPauseOnWarning { on: true, at_pct: Some(80) }).await;
    let st = status(&h).await;
    assert_eq!((st.pause_on_warning, st.pause_at_pct), (true, Some(80)));
    // A key's account is never paused near a window (it has dollars, not windows to protect).
    testing::record_meter(&h.daemon, alice.id, UsageMeter::Windows { windows: vec![five_hour(95.0)] }).await;
    assert!(status(&h).await.agents.iter().all(|a| a.hold.is_none()));
    h.ok(Request::SetPauseOnWarning { on: false, at_pct: None }).await;
    let st = status(&h).await;
    assert_eq!((st.pause_on_warning, st.pause_at_pct), (false, None));
    h.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_code_on_an_api_key_books_dollars_and_can_be_capped() {
    isolate(None);
    let h = Harness::start().await;
    let cody = spawn(&h, "Cody", ProviderId::ClaudeCode, "").await;
    let metered = |spent: Option<u64>, source: CostSource| UsageMeter::Metered {
        input_tokens: 1_000,
        output_tokens: 200,
        cached_tokens: 0,
        spent_micro_usd: spent,
        cost_source: source,
        credits_left_micro_usd: None,
        credit_limit_micro_usd: None,
    };
    let mine = |st: &UsageStatus| st.agents.iter().find(|a| a.agent == cody.id).cloned().unwrap();

    // On the sign-in: no dollars, no cap.
    h.ok(Request::SetSpendCap { scope: CapScope::Default, micro_usd: Some(5_000_000) }).await;
    testing::record_meter(&h.daemon, cody.id, metered(None, CostSource::None)).await;
    let st = status(&h).await;
    assert!(mine(&st).spend.is_zero() && mine(&st).cap_micro_usd.is_none(), "{:?}", mine(&st));
    assert!(st.providers.iter().all(|r| r.account != "api-key"), "{:?}", st.providers);

    // A session on an API key reports what it cost: those are dollars, on the key's account, and the default cap
    // applies from then on.
    testing::record_meter(&h.daemon, cody.id, metered(Some(1_250_000), CostSource::Provider)).await;
    let st = status(&h).await;
    assert_eq!((mine(&st).spend.micro_usd, mine(&st).spend.estimated, mine(&st).cap_micro_usd), (1_250_000, false, Some(5_000_000)));
    let book = st.providers.iter().find(|r| r.provider == ProviderId::ClaudeCode && r.account == "api-key").expect("the key's dollars are booked");
    let UsageMeter::Metered { input_tokens, spent_micro_usd, cost_source, .. } = &book.meter else { panic!("{book:?}") };
    assert_eq!((*input_tokens, *spent_micro_usd, *cost_source), (1_000, Some(1_250_000), CostSource::Provider));
    assert!(mine(&st).hold.is_none());

    // A cap below what it spent stops it.
    h.ok(Request::SetSpendCap { scope: CapScope::Agent(cody.id), micro_usd: Some(1_000_000) }).await;
    let hold = mine(&status(&h).await).hold.expect("stopped at its cap");
    assert_eq!((hold.reason, hold.account.as_str()), (usage::HoldReason::SpendCap, "api-key"));
    assert_eq!(hold.note.as_deref(), Some("Stopped at its $1.00 cap: $1.25 spent"));
    h.daemon.shutdown().await;
}

/// A subscription that says what is used when it is asked, until `broken`.
#[derive(Default)]
struct Plan {
    broken: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl mlc_llm::ChatBackend for Plan {
    fn provider(&self) -> ProviderId { ProviderId::OpenAi }

    async fn models(&self) -> mlc_llm::LlmResult<Vec<ModelInfo>> { Ok(vec![]) }

    async fn stream(&self, _: mlc_llm::ChatRequest) -> mlc_llm::LlmResult<futures::stream::BoxStream<'static, mlc_llm::LlmResult<mlc_llm::ChatEvent>>> {
        Err(mlc_llm::LlmError::Other("no turns here".into()))
    }

    async fn usage(&self) -> mlc_llm::LlmResult<Option<UsageMeter>> {
        if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(mlc_llm::LlmError::Unauthorized("sign in again".into()));
        }
        Ok(Some(UsageMeter::Windows { windows: vec![five_hour(42.0)] }))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscription_is_asked_before_any_agent_worked() {
    isolate(None);
    let plan = std::sync::Arc::new(Plan::default());
    let h = Harness::start_with(vec![mlc_llm::Backend::Chat(plan.clone())]).await;
    let refresh = || Request::RefreshUsage { provider: Some(ProviderId::OpenAi) };
    let Response::Usage(st) = h.ok(refresh()).await else { panic!() };
    let of_plan = |st: &UsageStatus| st.providers.iter().find(|r| r.provider == ProviderId::OpenAi).cloned().expect("ChatGPT is in the book");
    let r = of_plan(&st);
    assert_eq!((r.source, r.account.as_str(), r.meter.windows()[0].used_pct), (MeterSource::Endpoint, usage::SUBSCRIPTION, Some(42.0)));

    plan.broken.store(true, std::sync::atomic::Ordering::SeqCst);
    let e = h.err(refresh()).await;
    assert_eq!(e.code, ErrorCode::Unavailable);
    assert!(e.message.contains("could not be read") && e.message.contains("sign in again"), "{}", e.message);
    assert_eq!(of_plan(&status(&h).await).meter, r.meter, "the book keeps what it had");
    h.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_reads_openrouters_credit_from_its_key_endpoint() {
    isolate(None);
    let h = Harness::start().await;
    let fake = Fake::start(200, r#"{"data":{"label":"x","limit":10,"limit_remaining":4.1,"usage":5.9}}"#).await;
    h.ok(Request::SetProviderConfig { provider: ProviderId::OpenRouter, base_url: Some(Some(format!("{}/api/v1", fake.url))) }).await;

    // No key: nothing asked; said plainly when OpenRouter was named, quietly skipped when not.
    let e = h.err(Request::RefreshUsage { provider: Some(ProviderId::OpenRouter) }).await;
    assert_eq!(e.code, ErrorCode::NotFound);
    assert_eq!(e.message, "OpenRouter has no key, so it has no credit to show: add one under Settings → Providers");
    assert!(matches!(h.ok(Request::RefreshUsage { provider: None }).await, Response::Usage(_)));
    // Claude Code's numbers come with its turns: nothing is asked.
    assert!(matches!(h.ok(Request::RefreshUsage { provider: Some(ProviderId::ClaudeCode) }).await, Response::Usage(_)));
    assert!(fake.requests().is_empty());

    h.set_key(&ProviderId::OpenRouter, None, OR_KEY, true).await.unwrap();
    let Response::Usage(st) = h.ok(Request::RefreshUsage { provider: Some(ProviderId::OpenRouter) }).await else { panic!() };
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].starts_with("get /api/v1/key "), "{}", reqs[0]);
    let r = st.providers.iter().find(|r| r.provider == ProviderId::OpenRouter).expect("OpenRouter is in the book");
    assert_eq!(r.source, MeterSource::Endpoint);
    let UsageMeter::Metered { credits_left_micro_usd, credit_limit_micro_usd, .. } = &r.meter else { panic!("{r:?}") };
    assert_eq!((*credits_left_micro_usd, *credit_limit_micro_usd), (Some(4_100_000), Some(10_000_000)));

    // The key is refused: said, and the book keeps what it had.
    fake.set(401, r#"{"error":{"message":"nope"}}"#);
    let e = h.err(Request::RefreshUsage { provider: Some(ProviderId::OpenRouter) }).await;
    assert_eq!(e.code, ErrorCode::Unavailable);
    assert!(e.message.starts_with("OpenRouter's credit could not be read: The provider rejected this key"), "{}", e.message);
    assert!(status(&h).await.providers.iter().any(|r| r.provider == ProviderId::OpenRouter));
    h.assert_never_said(&[OR_KEY]);
    h.daemon.shutdown().await;
}
