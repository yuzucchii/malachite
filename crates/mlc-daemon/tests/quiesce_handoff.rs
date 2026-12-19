//! Quiesce (docs/specs/updates.md §7.3) and agent hand-offs.
//!
//! An agent that posts to its room while mlcd is quiesced has its message stored and shown at once, but waking the
//! other agents of the room is new work, which is refused. Quiesce waits for busy agents to FINISH, and the
//! natural last act of a turn is to hand work to a teammate, so the forwarding is held and done at `Resume`
//! (an activation that was refused or rolled back before the restart): a chain of agents must not stall silently.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcreviewq").tempdir().unwrap().keep();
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

    async fn start(&self) -> (DaemonHandle, Client) {
        let d = Daemon::start(self.config()).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "review").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spec(name: &str) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        provider: "custom:mock".parse().unwrap(),
        model: "mock".into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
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
    match c.call(Request::History { room, before: None, limit: 100 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

async fn post_as(c: &Client, agent: AgentId, text: &str) {
    match c.call(Request::InvokeTool { agent, name: "post_message".into(), input: json!({ "text": text }) }).await.unwrap() {
        Response::ToolOutput(_) => {}
        other => panic!("{other:?}"),
    }
}

/// Alice hands work to Bob during a quiesce that is then ended with `Resume` (the activation was refused,
/// or rolled back before the restart). Bob gets the hand-off when new work is accepted again, and not before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hand_off_posted_while_quiesced_is_held_and_delivered_after_resume() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let mut events = c.events();
    let cat = match c.call(Request::CreateCategory { name: "demo".into(), root: env.project.clone() }).await.unwrap() {
        Response::Category(cat) => cat,
        other => panic!("{other:?}"),
    };
    let spawn = |s: AgentSpec, placement: AgentPlacement| {
        let c = c.clone();
        async move {
            match c.call(Request::SpawnAgent { category: cat.id, spec: s, placement, initial_prompt: None }).await.unwrap() {
                Response::Agent(a) => a,
                other => panic!("{other:?}"),
            }
        }
    };
    let alice = spawn(spec("Alice"), AgentPlacement::NewChannel).await;
    let bob = spawn(spec("Bob"), AgentPlacement::Existing { room: alice.room }).await;
    let bob_spoke = |msgs: &[Message]| msgs.iter().any(|m| m.author == Author::Agent(bob.id));

    // Baseline: the post wakes Bob.
    post_as(&c, alice.id, "hello Bob (before)").await;
    wait_for(&mut events, "Bob to answer", |e| matches!(e, Event::MessageFinished { room, .. } if *room == alice.room)).await;
    assert!(bob_spoke(&history(&c, alice.room).await));
    let bob_messages_before = history(&c, alice.room).await.iter().filter(|m| m.author == Author::Agent(bob.id)).count();

    // The update flow: quiesce (nobody is busy), Alice finishes her last act, the activation is aborted.
    assert!(matches!(c.call(Request::Quiesce { deadline_ms: 1_000 }).await.unwrap(), Response::Quiesced { .. }));
    post_as(&c, alice.id, "@Bob please review my change (during quiesce)").await;
    // Shown at once, not forwarded yet: waking Bob is new work.
    assert!(history(&c, alice.room).await.iter().any(|m| m.text().contains("please review my change")));
    tokio::time::sleep(Duration::from_millis(800)).await;
    let n = history(&c, alice.room).await.iter().filter(|m| m.author == Author::Agent(bob.id)).count();
    assert_eq!(n, bob_messages_before, "Bob must not be woken while mlcd is quiesced");
    assert!(matches!(c.call(Request::Resume).await.unwrap(), Response::Ok));

    // Give Bob all the time a turn needs.
    let end = Instant::now() + Duration::from_secs(5);
    let answered = loop {
        let n = history(&c, alice.room).await.iter().filter(|m| m.author == Author::Agent(bob.id)).count();
        if n > bob_messages_before {
            break true;
        }
        if Instant::now() > end {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    drop(c);
    d.shutdown().await;
    assert!(
        answered,
        "Alice's hand-off to Bob was posted while mlcd was quiesced; it was stored and shown, Alice's tool call succeeded, \
         but Bob never received it, not even after Resume"
    );
}
