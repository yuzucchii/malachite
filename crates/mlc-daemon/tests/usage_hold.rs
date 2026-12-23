//! Holds end to end (docs/specs/usage.md §4): an agent at a provider's limit waits for the reset instead of failing.
//! Its messages wait on the hold (one notice in the room) and reach it in order after the agent is told to continue;
//! the owner can resume or cancel; holds come back after a restart; a whole account is held; a dollar cap stops an
//! agent until it is raised and resumed; quiesce wins over a reset. The usage clock is moved by the tests' hook
//! (`mlc_daemon::usage::testing`), never by waiting.

use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_client::{Client, ClientError};
use mlc_daemon::usage::testing;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Backend, LlmResult};
use mlc_protocol::usage::{self, CapScope, CostSource, HoldReason, UsageHold, UsageMeter, UsageStatus};
use mlc_protocol::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);
const MIN: u64 = 60_000;
const HOUR: u64 = 60 * MIN;

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcusage").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

struct TestEnv {
    dir: PathBuf,
    project: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
        let project = dir.join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
        Self { dir, project }
    }

    fn config(&self) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = false;
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg
    }

    async fn start(&self) -> (DaemonHandle, Client) { self.start_with(Vec::new()).await }

    async fn start_with(&self, extra: Vec<Backend>) -> (DaemonHandle, Client) {
        let mut cfg = self.config();
        cfg.extra_backends = extra;
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "usage-test").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }

    async fn category(&self, c: &Client) -> CategoryId {
        match c.call(Request::CreateCategory { name: "demo".into(), root: self.project.clone() }).await.unwrap() {
            Response::Category(cat) => cat.id,
            other => panic!("{other:?}"),
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn mock() -> ProviderId { "custom:mock".parse().unwrap() }

/// An external-loop backend (Claude Code style) that records what its session is sent. Its first turn waits for
/// `gate`, so a message can be in the agent's mailbox when a hold begins.
struct Ext {
    sent: Arc<parking_lot::Mutex<Vec<String>>>,
    gate: Arc<tokio::sync::Semaphore>,
}

struct ExtSession {
    sent: Arc<parking_lot::Mutex<Vec<String>>>,
    gate: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl AgentSession for ExtSession {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        let first = {
            let mut sent = self.sent.lock();
            sent.push(text);
            sent.len() == 1
        };
        if first {
            let _ = self.gate.acquire().await;
        }
        let evs = vec![AgentEvent::SessionStarted { session_id: "sess-ext".into() }, AgentEvent::TextDelta { text: "ok".into() }, AgentEvent::TurnDone { error: None }];
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

#[async_trait::async_trait]
impl AgentBackend for Ext {
    fn provider(&self) -> ProviderId { ProviderId::Custom("ext".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, _cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        Ok(Box::new(ExtSession { sent: self.sent.clone(), gate: self.gate.clone() }))
    }
}

async fn spawn(c: &Client, category: CategoryId, name: &str) -> AgentInfo { spawn_on(c, category, name, mock()).await }

async fn spawn_on(c: &Client, category: CategoryId, name: &str, provider: ProviderId) -> AgentInfo {
    let spec = AgentSpec {
        name: name.into(),
        provider,
        model: "mock".into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    match c.call(Request::SpawnAgent { category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

async fn wait_for(rx: &mut broadcast::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(ev) if f(&ev) => return ev,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 200 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

/// The agent's finished answers, in order.
fn replies(msgs: &[Message], agent: AgentId) -> Vec<String> {
    msgs.iter().filter(|m| m.author == Author::Agent(agent) && m.status == MessageStatus::Complete).map(|m| m.text()).collect()
}

/// The room's system notices, in order.
fn notices(msgs: &[Message]) -> Vec<String> { msgs.iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect() }

/// Poll the room until `f` holds.
async fn wait_room(c: &Client, room: Room, what: &str, f: impl Fn(&[Message]) -> bool) -> Vec<Message> {
    let end = Instant::now() + WAIT;
    loop {
        let msgs = history(c, room).await;
        if f(&msgs) {
            return msgs;
        }
        if Instant::now() > end {
            let seen: Vec<(String, String)> = msgs.iter().map(|m| (format!("{:?}", m.author), m.text())).collect();
            panic!("timed out waiting for {what}: {seen:#?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn agent(c: &Client, id: AgentId) -> AgentInfo {
    match c.call(Request::ListAgents { category: None }).await.unwrap() {
        Response::Agents(list) => list.into_iter().find(|a| a.id == id).expect("the agent is listed"),
        other => panic!("{other:?}"),
    }
}

async fn hold_of(c: &Client, id: AgentId) -> Option<UsageHold> { agent(c, id).await.meta.hold }

/// Poll until the agent's hold is gone.
async fn wait_released(c: &Client, id: AgentId) {
    let end = Instant::now() + WAIT;
    while hold_of(c, id).await.is_some() {
        assert!(Instant::now() < end, "the hold of {id:?} never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn status(c: &Client) -> UsageStatus {
    match c.call(Request::UsageStatus { agent: None }).await.unwrap() {
        Response::Usage(s) => s,
        other => panic!("{other:?}"),
    }
}

async fn send(c: &Client, room: Room, text: &str) { c.call(Request::SendMessage { room, text: text.into() }).await.unwrap(); }

async fn rpc_err(c: &Client, req: Request) -> RpcError {
    match c.call(req).await {
        Err(ClientError::Rpc(e)) => e,
        other => panic!("the request should have been refused: {other:?}"),
    }
}

/// Let anything that would (wrongly) happen happen.
async fn settle() { tokio::time::sleep(Duration::from_millis(600)).await; }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_agent_parks_its_messages_and_continues_in_order_after_the_reset() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let mut events = c.events();
    let cat = env.category(&c).await;
    let alice = spawn(&c, cat, "Alice").await;

    let until = testing::now(&d) + 10 * MIN;
    testing::limit_reached(&d, alice.id, Some(until), Some("5-hour"), HoldReason::LimitReached).await;
    // Clients see the hold on the agent.
    let Event::AgentUpserted(info) =
        wait_for(&mut events, "the hold on Alice", |e| matches!(e, Event::AgentUpserted(a) if a.id == alice.id && a.meta.hold.is_some())).await
    else {
        unreachable!()
    };
    let hold = info.meta.hold.unwrap();
    assert_eq!((hold.reason, hold.until_ms, hold.window.as_deref()), (HoldReason::LimitReached, Some(until), Some("5-hour")));
    assert_eq!((hold.provider.clone(), hold.account.as_str()), (mock(), "default"));
    // The agent loop asks before every step: refused, with when it resumes.
    let refusal = testing::spend_check(&d, alice.id).await.expect("a held agent's step is refused");
    assert!(refusal.starts_with("Paused: ") && refusal.contains("5-hour limit. Resumes "), "{refusal}");

    send(&c, alice.room, "first").await;
    send(&c, alice.room, "second").await;
    wait_room(&c, alice.room, "the hold notice", |m| notices(m).iter().any(|t| t.contains("is waiting for"))).await;
    settle().await;
    let msgs = history(&c, alice.room).await;
    let waiting: Vec<String> = notices(&msgs).into_iter().filter(|t| t.contains("is waiting for")).collect();
    assert_eq!(waiting.len(), 1, "one notice per hold, not per message: {waiting:?}");
    assert!(waiting[0].starts_with("@alice is waiting for ") && waiting[0].contains("; it resumes by itself "), "{}", waiting[0]);
    assert!(replies(&msgs, alice.id).is_empty(), "a held agent does not answer");
    let st = status(&c).await;
    let mine = st.agents.iter().find(|a| a.agent == alice.id).unwrap();
    assert_eq!(mine.hold.as_ref().map(|h| h.queued.len()), Some(2));

    // Not yet: one minute before the reset nothing moves.
    testing::advance_clock(&d, (9 * MIN) as i64);
    testing::tick(&d).await;
    settle().await;
    assert!(replies(&history(&c, alice.room).await, alice.id).is_empty());

    // The reset (plus its minute of slack) passes: told to continue, then both messages, in order.
    testing::advance_clock(&d, (3 * MIN) as i64);
    let msgs = wait_room(&c, alice.room, "the continue and both answers", |m| replies(m, alice.id).len() >= 3).await;
    let r = replies(&msgs, alice.id);
    assert!(r[0].contains(usage::RESUMED_NOTICE), "{r:?}");
    assert!(r[1].contains("echo: first") && r[2].contains("echo: second"), "{r:?}");
    assert!(notices(&msgs).iter().any(|t| t == usage::RESUMED_NOTICE));
    assert_eq!(hold_of(&c, alice.id).await, None);
    assert_eq!(testing::spend_check(&d, alice.id).await, None);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_continues_now_and_cancel_drops_what_waited() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let cat = env.category(&c).await;
    let alice = spawn(&c, cat, "Alice").await;

    // No reset time: only the owner continues it.
    testing::limit_reached(&d, alice.id, None, None, HoldReason::LimitReached).await;
    send(&c, alice.room, "one").await;
    let msgs = wait_room(&c, alice.room, "the hold notice", |m| notices(m).iter().any(|t| t.contains("is waiting for"))).await;
    assert!(notices(&msgs).iter().any(|t| t.contains("; resume it when the limit has room.")), "{:?}", notices(&msgs));
    testing::advance_clock(&d, (6 * HOUR) as i64);
    testing::tick(&d).await;
    settle().await;
    assert!(replies(&history(&c, alice.room).await, alice.id).is_empty(), "a hold without a reset time never resumes by itself");

    assert!(matches!(c.call(Request::ResumeHold { agent: Some(alice.id), provider: None }).await.unwrap(), Response::Ok));
    let msgs = wait_room(&c, alice.room, "the resumed agent's answers", |m| replies(m, alice.id).len() >= 2).await;
    let r = replies(&msgs, alice.id);
    assert!(r[0].contains("Resumed; continuing.") && r[1].contains("echo: one"), "{r:?}");
    assert_eq!(hold_of(&c, alice.id).await, None);

    // Cancel: the hold ends, what waited stays in the room and is not handed over.
    testing::limit_reached(&d, alice.id, Some(testing::now(&d) + HOUR), Some("5-hour"), HoldReason::LimitReached).await;
    send(&c, alice.room, "two").await;
    wait_room(&c, alice.room, "the second hold notice", |m| notices(m).iter().filter(|t| t.contains("is waiting for")).count() == 2).await;
    assert!(matches!(c.call(Request::CancelHold { agent: Some(alice.id), provider: None }).await.unwrap(), Response::Ok));
    let msgs = wait_room(&c, alice.room, "the cancel notice", |m| notices(m).iter().any(|t| t.starts_with("Hold ended without continuing"))).await;
    assert!(
        notices(&msgs).contains(&"Hold ended without continuing: the message that came meanwhile was not handed over (it stays here).".to_string()),
        "{:?}",
        notices(&msgs)
    );
    assert_eq!(hold_of(&c, alice.id).await, None);
    send(&c, alice.room, "three").await;
    let msgs = wait_room(&c, alice.room, "the answer after the cancel", |m| replies(m, alice.id).iter().any(|t| t.contains("echo: three"))).await;
    let r = replies(&msgs, alice.id);
    // No continue after a cancel, and the cancelled message never reached it.
    assert_eq!(r.len(), 3, "{r:?}");
    assert!(!r.iter().any(|t| t.contains("echo: two")), "{r:?}");
    assert!(msgs.iter().any(|m| m.text() == "two"), "the cancelled message stays posted");
    // The reset passing later changes nothing.
    testing::advance_clock(&d, (2 * HOUR) as i64);
    testing::tick(&d).await;
    settle().await;
    assert_eq!(replies(&history(&c, alice.room).await, alice.id).len(), 3);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn holds_come_back_after_a_restart_and_a_reset_that_passed_meanwhile_resumes_at_start() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let cat = env.category(&c).await;
    let alice = spawn(&c, cat, "Alice").await;
    let until = testing::now(&d) + HOUR;
    testing::limit_reached(&d, alice.id, Some(until), Some("5-hour"), HoldReason::LimitReached).await;
    send(&c, alice.room, "before the restart").await;
    wait_room(&c, alice.room, "the hold notice", |m| notices(m).iter().any(|t| t.contains("is waiting for"))).await;
    drop(c);
    d.shutdown().await;
    drop(d);

    // Back with its hold and what waited.
    let (d, c) = env.start().await;
    let hold = hold_of(&c, alice.id).await.expect("the hold survives a restart");
    assert_eq!((hold.until_ms, hold.queued.len()), (Some(until), 1));
    assert!(testing::spend_check(&d, alice.id).await.is_some());
    send(&c, alice.room, "after the restart").await;
    settle().await;
    assert!(replies(&history(&c, alice.room).await, alice.id).is_empty());
    testing::advance_clock(&d, (2 * HOUR) as i64);
    let msgs = wait_room(&c, alice.room, "the answers after the reset", |m| replies(m, alice.id).len() >= 3).await;
    let r = replies(&msgs, alice.id);
    assert!(r[0].contains(usage::RESUMED_NOTICE), "{r:?}");
    assert!(r[1].contains("echo: before the restart") && r[2].contains("echo: after the restart"), "{r:?}");

    // A reset that passes while mlcd is down: the agent continues as soon as mlcd is back.
    testing::limit_reached(&d, alice.id, Some(testing::now(&d) + HOUR), Some("5-hour"), HoldReason::LimitReached).await;
    send(&c, alice.room, "while it was down").await;
    wait_room(&c, alice.room, "the second hold notice", |m| notices(m).iter().filter(|t| t.contains("is waiting for")).count() == 2).await;
    drop(c);
    d.shutdown().await;
    let past = now_ms() - 10 * MIN;
    let key = usage::settings::hold(&mock(), "default");
    let mut h = d.store().get_setting(&key).unwrap().expect("the account's hold is stored");
    h["until_ms"] = json!(past);
    d.store().set_setting(&key, &h).unwrap();
    let meta_key = mlc_protocol::tuning::settings::agent_meta(&alice.id);
    let mut meta = d.store().get_setting(&meta_key).unwrap().expect("the agent's meta is stored");
    meta["hold"]["until_ms"] = json!(past);
    d.store().set_setting(&meta_key, &meta).unwrap();
    drop(d);

    let (d, c) = env.start().await;
    let msgs = wait_room(&c, alice.room, "the answers after the start", |m| replies(m, alice.id).len() >= 5).await;
    let r = replies(&msgs, alice.id);
    assert!(r[3].contains(usage::RESUMED_NOTICE) && r[4].contains("echo: while it was down"), "{r:?}");
    assert_eq!(hold_of(&c, alice.id).await, None);
    assert!(d.store().get_setting(&key).unwrap().is_none(), "an ended hold leaves nothing in the store");
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_offline_at_the_reset_continues_when_it_is_brought_online() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let cat = env.category(&c).await;
    let alice = spawn(&c, cat, "Alice").await;
    testing::limit_reached(&d, alice.id, Some(testing::now(&d) + 10 * MIN), Some("5-hour"), HoldReason::LimitReached).await;
    send(&c, alice.room, "first").await;
    wait_room(&c, alice.room, "the hold notice", |m| notices(m).iter().any(|t| t.contains("is waiting for"))).await;
    // It is turned off while it waits (by the owner, or the online cap).
    let off = c.call(Request::AgentOff { agent: AgentRef::Id { id: alice.id }, confirm_busy: true }).await.unwrap();
    assert!(matches!(off, Response::AgentSwitched(AgentSwitch { outcome: SwitchOutcome::Done { .. }, .. })), "{off:?}");

    // The reset passes while it is offline: the room says so, and nothing is lost.
    testing::advance_clock(&d, (12 * MIN) as i64);
    let msgs = wait_room(&c, alice.room, "the offline notice", |m| notices(m).iter().any(|t| t.contains("is offline"))).await;
    let said: Vec<String> = notices(&msgs).into_iter().filter(|t| t.contains("is offline")).collect();
    assert_eq!(said, ["The limit reset, but @alice is offline: it continues, and gets the message that came meanwhile, when it is brought online."]);
    assert!(!notices(&msgs).iter().any(|t| t == usage::RESUMED_NOTICE), "it did not continue: {:?}", notices(&msgs));
    assert_eq!(hold_of(&c, alice.id).await, None);
    settle().await;
    assert!(replies(&history(&c, alice.room).await, alice.id).is_empty());

    // What it was kept survives a restart.
    drop(c);
    d.shutdown().await;
    drop(d);
    let (d, c) = env.start().await;
    settle().await;
    assert!(replies(&history(&c, alice.room).await, alice.id).is_empty(), "it stays offline after the restart");

    // Brought online: told to continue first, then the message that waited.
    let on = c.call(Request::AgentOn { agent: AgentRef::Id { id: alice.id }, deliver: None }).await.unwrap();
    assert!(matches!(on, Response::AgentSwitched(AgentSwitch { outcome: SwitchOutcome::Done { .. }, .. })), "{on:?}");
    let msgs = wait_room(&c, alice.room, "the continue and the answer", |m| replies(m, alice.id).len() >= 2).await;
    let r = replies(&msgs, alice.id);
    assert!(r[0].contains("Back online; continuing") && r[1].contains("echo: first"), "{r:?}");
    // Once only: off and on again hands nothing over twice.
    c.call(Request::AgentOff { agent: AgentRef::Id { id: alice.id }, confirm_busy: true }).await.unwrap();
    c.call(Request::AgentOn { agent: AgentRef::Id { id: alice.id }, deliver: None }).await.unwrap();
    settle().await;
    assert_eq!(replies(&history(&c, alice.room).await, alice.id).len(), 2);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_limit_holds_every_agent_on_the_same_account() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let mut events = c.events();
    let cat = env.category(&c).await;
    let alice = spawn(&c, cat, "Alice").await;
    let bob = spawn(&c, cat, "Bob").await;

    testing::limit_reached(&d, alice.id, Some(testing::now(&d) + 10 * MIN), Some("weekly"), HoldReason::LimitReached).await;
    let Event::AgentUpserted(b) =
        wait_for(&mut events, "the hold on Bob", |e| matches!(e, Event::AgentUpserted(a) if a.id == bob.id && a.meta.hold.is_some())).await
    else {
        unreachable!()
    };
    assert_eq!(b.meta.hold.as_ref().map(|h| (h.provider.clone(), h.account.clone())), Some((mock(), "default".to_string())));
    // Bob's turn is under way: its next step waits too, and Bob is told to continue at the reset.
    assert!(testing::spend_check(&d, bob.id).await.is_some(), "Bob's next step waits too");

    send(&c, bob.room, "hello bob").await;
    let msgs = wait_room(&c, bob.room, "the hold notice in Bob's room", |m| notices(m).iter().any(|t| t.contains("is waiting for"))).await;
    assert!(notices(&msgs).iter().any(|t| t.starts_with("@bob is waiting for ") && t.contains("weekly limit")), "{:?}", notices(&msgs));
    settle().await;
    assert!(replies(&history(&c, bob.room).await, bob.id).is_empty());
    let st = status(&c).await;
    assert!(st.agents.iter().filter(|a| a.agent == alice.id || a.agent == bob.id).all(|a| a.hold.is_some()));

    testing::advance_clock(&d, (12 * MIN) as i64);
    let msgs = wait_room(&c, bob.room, "Bob's answers", |m| replies(m, bob.id).len() >= 2).await;
    let r = replies(&msgs, bob.id);
    assert!(r[0].contains(usage::RESUMED_NOTICE) && r[1].contains("echo: hello bob"), "{r:?}");
    let msgs = wait_room(&c, alice.room, "Alice continues", |m| !replies(m, alice.id).is_empty()).await;
    assert!(replies(&msgs, alice.id)[0].contains(usage::RESUMED_NOTICE));
    wait_released(&c, alice.id).await;
    wait_released(&c, bob.id).await;
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spending_cap_stops_the_next_turn_until_it_is_raised_and_resumed() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let cat = env.category(&c).await;
    let alice = spawn(&c, cat, "Alice").await;

    assert!(matches!(c.call(Request::SetSpendCap { scope: CapScope::Agent(alice.id), micro_usd: Some(10_000) }).await.unwrap(), Response::Ok));
    assert!(testing::spend_check(&d, alice.id).await.is_none(), "nothing spent yet");
    // A turn the provider says cost 3 cents.
    let meter = UsageMeter::Metered {
        input_tokens: 1_000,
        output_tokens: 100,
        cached_tokens: 0,
        spent_micro_usd: Some(30_000),
        cost_source: CostSource::Provider,
        credits_left_micro_usd: None,
        credit_limit_micro_usd: None,
    };
    testing::record_meter(&d, alice.id, meter).await;
    let info = agent(&c, alice.id).await;
    assert_eq!((info.meta.spend.micro_usd, info.meta.spend.estimated), (30_000, false));
    let hold = info.meta.hold.expect("stopped at its cap");
    assert_eq!((hold.reason, hold.until_ms, hold.note.as_deref()), (HoldReason::SpendCap, None, Some("Stopped at its $0.01 cap: $0.03 spent")));
    assert_eq!(testing::spend_check(&d, alice.id).await.as_deref(), Some("Stopped at its $0.01 cap: $0.03 spent"));
    wait_room(&c, alice.room, "the cap notice", |m| notices(m).contains(&"@alice: Stopped at its $0.01 cap: $0.03 spent. Raise its cap, then resume it.".to_string())).await;

    send(&c, alice.room, "more please").await;
    wait_room(&c, alice.room, "the waiting notice", |m| notices(m).iter().any(|t| t.ends_with("Messages to it wait until it is resumed."))).await;
    // No reset ever ends a cap.
    testing::advance_clock(&d, (48 * HOUR) as i64);
    testing::tick(&d).await;
    settle().await;
    assert!(replies(&history(&c, alice.room).await, alice.id).is_empty());
    let e = rpc_err(&c, Request::ResumeHold { agent: Some(alice.id), provider: None }).await;
    assert_eq!(e.code, ErrorCode::BadRequest);
    assert!(e.message.contains("still over its cap") && e.message.contains("raise the cap first"), "{}", e.message);

    // Raising the cap does not resume by itself; Resume does.
    assert!(matches!(c.call(Request::SetSpendCap { scope: CapScope::Agent(alice.id), micro_usd: Some(1_000_000) }).await.unwrap(), Response::Ok));
    assert!(hold_of(&c, alice.id).await.is_some());
    assert!(matches!(c.call(Request::ResumeHold { agent: Some(alice.id), provider: None }).await.unwrap(), Response::Ok));
    let msgs = wait_room(&c, alice.room, "the answers after the resume", |m| replies(m, alice.id).len() >= 2).await;
    let r = replies(&msgs, alice.id);
    assert!(r[0].contains("Resumed; continuing.") && r[1].contains("echo: more please"), "{r:?}");
    let st = status(&c).await;
    let mine = st.agents.iter().find(|a| a.agent == alice.id).unwrap();
    assert_eq!((mine.cap_micro_usd, mine.spend.micro_usd, mine.hold.is_none()), (Some(1_000_000), 30_000, true));

    // A default cap under the spend applies once the agent's own cap is removed.
    c.call(Request::SetSpendCap { scope: CapScope::Default, micro_usd: Some(20_000) }).await.unwrap();
    assert!(hold_of(&c, alice.id).await.is_none(), "its own cap wins over the default");
    c.call(Request::SetSpendCap { scope: CapScope::Agent(alice.id), micro_usd: None }).await.unwrap();
    let hold = hold_of(&c, alice.id).await.expect("the default cap stops it");
    assert_eq!(hold.note.as_deref(), Some("Stopped at its $0.02 cap: $0.03 spent"));
    let e = rpc_err(&c, Request::SetSpendCap { scope: CapScope::Agent(AgentId::new()), micro_usd: Some(1) }).await;
    assert_eq!(e.code, ErrorCode::NotFound);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_during_a_quiesce_waits_for_the_resume() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let cat = env.category(&c).await;
    let alice = spawn(&c, cat, "Alice").await;
    testing::limit_reached(&d, alice.id, Some(testing::now(&d) + 10 * MIN), Some("5-hour"), HoldReason::LimitReached).await;
    send(&c, alice.room, "queued").await;
    wait_room(&c, alice.room, "the hold notice", |m| notices(m).iter().any(|t| t.contains("is waiting for"))).await;

    assert!(matches!(c.call(Request::Quiesce { deadline_ms: 1_000 }).await.unwrap(), Response::Quiesced { .. }));
    testing::advance_clock(&d, (12 * MIN) as i64);
    testing::tick(&d).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(hold_of(&c, alice.id).await.is_some(), "no turn starts while mlcd waits to restart");
    assert!(replies(&history(&c, alice.room).await, alice.id).is_empty());
    rpc_err(&c, Request::ResumeHold { agent: Some(alice.id), provider: None }).await;

    assert!(matches!(c.call(Request::Resume).await.unwrap(), Response::Ok));
    let msgs = wait_room(&c, alice.room, "the answers after the quiesce", |m| replies(m, alice.id).len() >= 2).await;
    let r = replies(&msgs, alice.id);
    assert!(r[0].contains(usage::RESUMED_NOTICE) && r[1].contains("echo: queued"), "{r:?}");
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_limit_that_comes_back_right_after_each_reset_ends_up_waiting_for_the_owner() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let cat = env.category(&c).await;
    let alice = spawn(&c, cat, "Alice").await;
    for round in 0..usage::MAX_AUTO_REHOLDS {
        testing::limit_reached(&d, alice.id, Some(testing::now(&d) + MIN), Some("5-hour"), HoldReason::LimitReached).await;
        assert_eq!(hold_of(&c, alice.id).await.map(|h| h.rehold_count), Some(round));
        testing::advance_clock(&d, (3 * MIN) as i64);
        wait_released(&c, alice.id).await;
    }
    testing::limit_reached(&d, alice.id, Some(testing::now(&d) + MIN), Some("5-hour"), HoldReason::LimitReached).await;
    let hold = hold_of(&c, alice.id).await.unwrap();
    assert_eq!(hold.rehold_count, usage::MAX_AUTO_REHOLDS);
    assert!(hold.note.as_deref().is_some_and(|n| n.contains("waits for you")), "{hold:?}");
    assert!(testing::spend_check(&d, alice.id).await.unwrap().ends_with("It waits for you to resume it."));
    testing::advance_clock(&d, (3 * HOUR) as i64);
    testing::tick(&d).await;
    settle().await;
    assert!(hold_of(&c, alice.id).await.is_some(), "after three re-holds it waits for the owner");
    c.call(Request::ResumeHold { agent: Some(alice.id), provider: None }).await.unwrap();
    wait_released(&c, alice.id).await;
    // The owner's resume starts the count again.
    testing::limit_reached(&d, alice.id, Some(testing::now(&d) + MIN), None, HoldReason::LimitReached).await;
    assert_eq!(hold_of(&c, alice.id).await.map(|h| h.rehold_count), Some(0));
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_external_agents_refused_message_is_handed_over_again_at_the_resume() {
    let env = TestEnv::new();
    let sent: Arc<parking_lot::Mutex<Vec<String>>> = Default::default();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let ext = Backend::Agent(Arc::new(Ext { sent: sent.clone(), gate: gate.clone() }));
    let (d, c) = env.start_with(vec![ext]).await;
    let cat = env.category(&c).await;
    let cli = spawn_on(&c, cat, "Cli", "custom:ext".parse().unwrap()).await;

    // A turn is under way; the next message waits in the agent's mailbox when the limit is reached.
    send(&c, cli.room, "the first request").await;
    let end = Instant::now() + WAIT;
    while sent.lock().is_empty() {
        assert!(Instant::now() < end, "the first turn never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send(&c, cli.room, "the second request").await;
    testing::limit_reached(&d, cli.id, Some(testing::now(&d) + 10 * MIN), Some("5-hour"), HoldReason::LimitReached).await;
    gate.add_permits(1);
    // The second turn is refused before the session is sent anything; its message waits on the hold.
    let msgs = wait_room(&c, cli.room, "the refused turn", |m| replies(m, cli.id).iter().any(|t| t.contains("Paused: "))).await;
    assert_eq!(sent.lock().len(), 1, "{:?}", sent.lock());
    let second = msgs.iter().find(|m| m.text() == "the second request").unwrap().id;
    assert_eq!(hold_of(&c, cli.id).await.map(|h| h.queued), Some(vec![second]));

    testing::advance_clock(&d, (12 * MIN) as i64);
    let end = Instant::now() + WAIT;
    while !sent.lock().iter().any(|t| t.contains("the second request")) {
        assert!(Instant::now() < end, "the refused message was never handed over: {:?}", sent.lock());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let sent = sent.lock().clone();
    let cont = sent.iter().position(|t| t.contains(usage::RESUMED_NOTICE)).expect("told to continue");
    let again = sent.iter().position(|t| t.contains("the second request")).unwrap();
    assert!(cont < again, "{sent:?}");
    drop(c);
    d.shutdown().await;
}

// ───────────────────────────────── a limit that is reset early ─────────────────────────────────

/// A subscription whose weekly window is used up until `open`. It answers as the `claude` CLI does: the windows, then
/// the end of the turn (an error while the limit stands).
#[derive(Clone, Default)]
struct Sub {
    open: Arc<std::sync::atomic::AtomicBool>,
    sent: Arc<parking_lot::Mutex<Vec<(String, String)>>>,
}

impl Sub {
    /// The requests that were sent only to look, with their model.
    fn looks(&self) -> Vec<String> { self.sent.lock().iter().filter(|(_, t)| t.contains("single word ok")).map(|(m, _)| m.clone()).collect() }
}

struct SubSession(Sub, String);

fn window(id: &str, status: usage::LimitStatus, pct: f32, resets: u64) -> usage::UsageWindow {
    usage::UsageWindow { used_pct: Some(pct), resets_at_ms: Some(resets), ..usage::UsageWindow::new(id, status) }
}

fn windows(list: Vec<usage::UsageWindow>) -> UsageMeter { UsageMeter::Windows { windows: list } }

#[async_trait::async_trait]
impl AgentSession for SubSession {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        self.0.sent.lock().push((self.1.clone(), text.clone()));
        let open = self.0.open.load(std::sync::atomic::Ordering::SeqCst);
        let sat = now_ms() + 96 * HOUR;
        let evs = if open {
            vec![
                AgentEvent::Meter(windows(vec![window("seven_day", usage::LimitStatus::Allowed, 0.0, sat)])),
                AgentEvent::TextDelta { text: format!("echo: {text}") },
                AgentEvent::TurnDone { error: None },
            ]
        } else {
            vec![
                AgentEvent::Meter(windows(vec![window("seven_day", usage::LimitStatus::Rejected, 100.0, sat)])),
                AgentEvent::TurnDone { error: Some("limit reached".into()) },
            ]
        };
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

#[async_trait::async_trait]
impl AgentBackend for Sub {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> { Ok(Box::new(SubSession(self.clone(), cfg.model))) }
}

const EARLY: &str = "It was reset early: the wait was until ";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reading_with_room_in_the_awaited_window_ends_every_wait_on_the_account() {
    let env = TestEnv::new();
    let sub = Sub::default();
    sub.open.store(true, std::sync::atomic::Ordering::SeqCst);
    let (d, c) = env.start_with(vec![Backend::Agent(Arc::new(sub.clone()))]).await;
    let cat = env.category(&c).await;
    let alice = spawn_on(&c, cat, "Alice", ProviderId::ClaudeCode).await;
    let bob = spawn_on(&c, cat, "Bob", ProviderId::ClaudeCode).await;
    let sat = testing::now(&d) + 96 * HOUR;
    testing::limit_reached(&d, alice.id, Some(sat), Some("weekly"), HoldReason::LimitReached).await;
    // A 5-hour limit met by a turn that was still running does not rename what is waited for.
    testing::limit_reached(&d, bob.id, Some(testing::now(&d) + HOUR), Some("5-hour"), HoldReason::LimitReached).await;
    let hold = hold_of(&c, bob.id).await.unwrap();
    assert_eq!((hold.window.as_deref(), hold.until_ms), (Some("weekly"), Some(sat)));
    send(&c, bob.room, "hello bob").await;

    use usage::LimitStatus::{Allowed, Rejected, Warning};
    let five = |s, p| window("five_hour", s, p, testing::now(&d) + 5 * HOUR);
    // Room in the other window; a figure from just before the limit; the weekly window still used up.
    for list in [vec![five(Allowed, 0.0)], vec![window("seven_day", Warning, 99.0, sat)], vec![five(Allowed, 0.0), window("seven_day", Rejected, 100.0, sat)]] {
        testing::record_meter(&d, alice.id, windows(list)).await;
    }
    settle().await;
    assert!(hold_of(&c, alice.id).await.is_some() && hold_of(&c, bob.id).await.is_some(), "nobody was freed by a reading that does not say so");

    // The week was given back while the 5-hour window is used up: that one is waited for.
    testing::record_meter(&d, alice.id, windows(vec![five(Rejected, 100.0), window("seven_day", Allowed, 0.0, sat)])).await;
    let hold = hold_of(&c, bob.id).await.unwrap();
    assert_eq!((hold.window.as_deref(), hold.until_ms.is_some_and(|t| t < sat), hold.queued.len()), (Some("5-hour"), true, 1), "{hold:?}");
    // And that one too.
    testing::record_meter(&d, alice.id, windows(vec![five(Allowed, 0.0), window("seven_day", Allowed, 0.0, sat)])).await;
    let start = Instant::now();
    wait_released(&c, alice.id).await;
    wait_released(&c, bob.id).await;
    assert!(start.elapsed() >= Duration::from_millis(usage::RESUME_STAGGER_MS - 200), "one after the other");
    let msgs = wait_room(&c, bob.room, "Bob's answer", |m| replies(m, bob.id).iter().any(|t| t.contains("hello bob"))).await;
    assert!(notices(&msgs).iter().any(|t| t.starts_with(usage::RESUMED_NOTICE) && t.contains(EARLY)), "{:?}", notices(&msgs));
    let msgs = history(&c, alice.room).await;
    assert!(notices(&msgs).iter().any(|t| t.contains(EARLY)), "{:?}", notices(&msgs));
    assert!(sub.looks().is_empty(), "nobody had to ask");
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_account_that_waits_is_asked_now_and_then_and_goes_on_when_it_is_served() {
    let env = TestEnv::new();
    let sub = Sub::default();
    let backend = || vec![Backend::Agent(Arc::new(sub.clone()))];
    let (d, c) = env.start_with(backend()).await;
    let cat = env.category(&c).await;
    let alice = spawn_on(&c, cat, "Alice", ProviderId::ClaudeCode).await;
    testing::limit_reached(&d, alice.id, Some(testing::now(&d) + 96 * HOUR), Some("weekly"), HoldReason::LimitReached).await;
    testing::tick(&d).await;
    settle().await;
    assert!(sub.looks().is_empty(), "not right after the limit");
    testing::advance_clock(&d, (16 * MIN) as i64);
    for _ in 0..3 {
        testing::tick(&d).await;
        settle().await;
    }
    assert_eq!(sub.looks(), ["haiku"], "asked once, with the smallest model");
    assert!(hold_of(&c, alice.id).await.is_some(), "still refused");
    // The owner's refresh right after it asks nothing; a while later it does.
    let refresh = || c.call(Request::RefreshUsage { provider: Some(ProviderId::ClaudeCode) });
    refresh().await.unwrap();
    settle().await;
    assert_eq!(sub.looks().len(), 1);
    testing::advance_clock(&d, (3 * MIN) as i64);
    refresh().await.unwrap();
    settle().await;
    assert_eq!(sub.looks().len(), 2);
    assert!(hold_of(&c, alice.id).await.is_some(), "still refused");

    // The limit is reset; nobody else uses the account.
    sub.open.store(true, std::sync::atomic::Ordering::SeqCst);
    testing::advance_clock(&d, (16 * MIN) as i64);
    wait_released(&c, alice.id).await;
    assert_eq!(sub.looks().len(), 3);
    let msgs = wait_room(&c, alice.room, "the answer", |m| !replies(m, alice.id).is_empty()).await;
    assert!(notices(&msgs).iter().any(|t| t.contains(EARLY)), "{:?}", notices(&msgs));
    testing::advance_clock(&d, (2 * HOUR) as i64);
    testing::tick(&d).await;
    settle().await;
    assert_eq!(sub.looks().len(), 3, "nobody waits, nobody asks");
    drop(c);
    d.shutdown().await;
}
