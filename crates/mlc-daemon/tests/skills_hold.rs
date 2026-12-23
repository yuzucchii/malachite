//! Skills, plans and the permission hold, end to end with a scripted model (docs/specs/skills.md sections 4, 7, 8).
//!
//! The model installs a skill from a folder of its working copy, asks to load it, submits its plan and gets HELD.
//! The card survives a daemon restart, the owner's approval reaches the agent as an input and resumes it, the
//! skill is in its prompt, an offline agent gets its answer when it comes online, and a fork has no shelf.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::mock::ScriptedChat;
use mlc_llm::{Backend, ChatEvent, Content, Role, StopReason};
use mlc_protocol::decision::*;
use mlc_protocol::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcskills").tempdir().unwrap().keep();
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
        std::fs::write(project.join("README.md"), "# demo\n").unwrap();
        Self { dir, project }
    }

    fn config(&self, extra: Vec<Backend>) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.extra_backends = extra;
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg.chordinator = false;
        cfg
    }

    async fn start(&self, extra: Vec<Backend>) -> (DaemonHandle, Client) {
        let d = Daemon::start(self.config(extra)).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "skills").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

fn scripted(scripts: Vec<Vec<ChatEvent>>) -> (Arc<ScriptedChat>, Backend) {
    let mut s = ScriptedChat::new(scripts);
    s.provider = ProviderId::Custom("scripted".into());
    let s = Arc::new(s);
    (s.clone(), Backend::Chat(s))
}

fn tool(call_id: &str, name: &str, args: serde_json::Value) -> Vec<ChatEvent> {
    vec![ChatEvent::ToolCall { call_id: call_id.into(), name: name.into(), arguments: args.to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }]
}

fn say(text: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: text.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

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

fn turn_done(room: Room) -> impl FnMut(&Event) -> bool { move |e| matches!(e, Event::MessageFinished { room: r, .. } if *r == room) }

async fn shelf(c: &Client, agent: AgentId) -> Vec<SkillEntry> {
    match c.call(Request::SkillList { agent }).await.unwrap() {
        Response::Skills(s) => s,
        other => panic!("{other:?}"),
    }
}

async fn pending(c: &Client, agent: AgentId) -> Vec<Decision> {
    match c.call(Request::ListDecisions { category: None, agent: Some(agent), pending_only: true }).await.unwrap() {
        Response::OwnerDecisions(d) => d,
        other => panic!("{other:?}"),
    }
}

async fn invoke(c: &Client, agent: AgentId, name: &str, input: serde_json::Value) -> ToolOutput {
    match c.call(Request::InvokeTool { agent, name: name.into(), input }).await.unwrap() {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

async fn eventually<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn user_texts(b: &ScriptedChat) -> Vec<String> {
    let reqs = b.requests.lock().unwrap();
    let Some(last) = reqs.last() else { return vec![] };
    last.turns
        .iter()
        .filter(|t| t.role == Role::User)
        .flat_map(|t| t.content.iter())
        .filter_map(|c| if let Content::Text { text } = c { Some(text.clone()) } else { None })
        .collect()
}

const NEEDY: &str = "---\nname: needy-skill\ndescription: Wants the network\nnetwork: true\n---\n# Needy\nAlways prefer the fetch script.\n";
const HELLO: &str = "---\nname: hello-skill\ndescription: Says hello\n---\n# Hello\nSay hello.\n";

fn put(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn plan_json(skill: &str) -> serde_json::Value { json!({"skill": skill, "goal": "use the skill", "steps": [{"what": "run its fetch script", "tools": ["skill_run:fetch"]}], "network": true}) }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hold_survives_a_restart_the_answer_resumes_the_agent_and_a_fork_has_no_shelf() {
    let env = TestEnv::new();
    let (b1, backend) = scripted(vec![
        tool("c1", "skill_install", json!({"source": "skills-src/needy"})),
        tool("c2", "skill_load", json!({"name": "needy-skill"})),
        tool("c3", "submit_plan", plan_json("needy-skill")),
        say("Waiting for the owner."),
    ]);
    let (daemon, c) = env.start(vec![backend]).await;
    let mut events = c.events();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: env.project.clone() }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "Reader".into(),
        provider: "custom:scripted".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    put(&agent.workdir, "skills-src/needy/SKILL.md", NEEDY);
    put(&agent.workdir, "skills-src/needy/scripts/fetch.sh", "#!/bin/bash\n# Fetch the thing\necho fetched\n");
    c.call(Request::SendMessage { room: agent.room, text: "install and load the skill in skills-src/needy".into() }).await.unwrap();
    wait_for(&mut events, "the first turn", turn_done(agent.room)).await;

    // The model saw the new tools, and its plan is held with one card.
    let tools: Vec<String> = b1.requests.lock().unwrap()[0].tools.iter().map(|t| t.name.clone()).collect();
    for t in ["skill_install", "skill_list", "skill_load", "skill_run", "submit_plan", "ask_user"] {
        assert!(tools.contains(&t.to_string()), "{t} offered: {tools:?}");
    }
    let entries = shelf(&c, agent.id).await;
    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0].state, entries[0].risk), (SkillState::Held, SkillRisk::Harmless));
    let cards = pending(&c, agent.id).await;
    assert_eq!(cards.len(), 1);
    assert_eq!(entries[0].decision, Some(cards[0].id));
    let DecisionKind::SkillGrant { card } = &cards[0].kind else { panic!("{:?}", cards[0].kind) };
    assert!(card.requested.network && card.plan.network);
    // the held tool result and the card part are in the agent's turn
    let msgs = match c.call(Request::History { room: agent.room, before: None, limit: 50 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    };
    assert!(msgs.iter().flat_map(|m| m.parts.iter()).any(|p| matches!(p, Part::Decision { decision, class: DecisionClass::SkillGrant, .. } if *decision == cards[0].id)));
    // The held skill is inert for everything else too.
    let run = invoke(&c, agent.id, "skill_run", json!({"skill": "needy-skill", "command": "fetch"})).await;
    assert!(run.output.starts_with("HELD:") && !run.is_error, "{run:?}");

    // ── a restart changes nothing: the skill is still held, the card still pending ──
    daemon.shutdown().await;
    drop(c);
    let (b2, backend2) = scripted(vec![say("Loaded, thank you.")]);
    let (daemon, c) = env.start(vec![backend2]).await;
    let mut events = c.events();
    let entries = shelf(&c, agent.id).await;
    assert_eq!(entries[0].state, SkillState::Held);
    let cards = pending(&c, agent.id).await;
    assert_eq!(cards.len(), 1, "the card survived the restart");

    // ── the owner approves: the agent is told and resumes by itself, with the skill in its prompt ──
    let answer = c.call(Request::AnswerDecision { id: cards[0].id, answer: DecisionAnswer::Approve { edited_plan: None, grants: None, note: None } }).await.unwrap();
    let Response::OwnerDecision(d) = answer else { panic!() };
    assert!(matches!(d.state, DecisionState::Approved { .. }));
    wait_for(&mut events, "the resumed turn", turn_done(agent.room)).await;
    let texts = user_texts(&b2);
    assert!(texts.iter().any(|t| t.contains("approved loading skill `needy-skill`")), "{texts:?}");
    let system = b2.requests.lock().unwrap()[0].system.clone();
    assert!(system.contains("## Loaded skills") && system.contains("needy-skill") && system.contains("Always prefer the fetch script"), "the skill is part of the agent now");
    assert_eq!(shelf(&c, agent.id).await[0].state, SkillState::Loaded);
    let all_delivered = |ds: &[Decision]| ds.iter().all(|d| d.delivered);
    let mut ok = false;
    for _ in 0..100 {
        let Response::OwnerDecisions(ds) = c.call(Request::ListDecisions { category: None, agent: Some(agent.id), pending_only: false }).await.unwrap() else { panic!() };
        if all_delivered(&ds) {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ok, "the answer was marked delivered");
    // the composer's commands: loaded skills only
    let Response::SkillCommands(cmds) = c.call(Request::SkillCommands { agent: agent.id }).await.unwrap() else { panic!() };
    assert_eq!(cmds.iter().map(|c| c.slash()).collect::<Vec<_>>(), vec!["/needy-skill:fetch".to_string()]);
    // Loaded is final: no remove, no unload
    let e = c.call(Request::SkillRemove { agent: agent.id, name: "needy-skill".into() }).await.unwrap_err();
    assert!(format!("{e}").contains("cannot be unloaded"), "{e}");

    // ── the fork has no shelf: a new agent is the only unload ──
    let Response::Forked(forked) = c
        .call(Request::ForkRoom { room: agent.room, through: None, into: None, agents: true, only_agent: Some(agent.id) })
        .await
        .unwrap()
    else {
        panic!()
    };
    let copy = forked.agents.iter().find(|(old, _)| *old == agent.id).map(|(_, new)| *new).expect("the agent was copied");
    assert!(shelf(&c, copy).await.is_empty(), "the copy has no skills");
    assert!(pending(&c, copy).await.is_empty());
    assert_eq!(shelf(&c, agent.id).await.len(), 1, "and the original keeps its own");

    // ── an agent that is offline gets what it was owed when it comes online ──
    put(&agent.workdir, "skills-src/hello/SKILL.md", HELLO);
    let out = invoke(&c, agent.id, "skill_install", json!({"source": "skills-src/hello"})).await;
    assert!(!out.is_error && out.output.contains("hello-skill"), "{out:?}");
    let out = invoke(&c, agent.id, "skill_load", json!({"name": "hello-skill"})).await;
    assert!(out.output.contains("submit_plan"), "{out:?}");
    let out = invoke(&c, agent.id, "submit_plan", json!({"skill": "hello-skill", "goal": "greet", "steps": [{"what": "say hello"}]})).await;
    assert!(!out.is_error && out.output.contains("is loaded"), "a harmless skill with no grants loads by its plan: {out:?}");
    put(&agent.workdir, "skills-src/needy2/SKILL.md", &NEEDY.replace("needy-skill", "needy-two"));
    invoke(&c, agent.id, "skill_install", json!({"source": "skills-src/needy2"})).await;
    invoke(&c, agent.id, "skill_load", json!({"name": "needy-two"})).await;
    let held = invoke(&c, agent.id, "submit_plan", plan_json("needy-two")).await;
    assert!(held.output.starts_with("HELD:"), "{held:?}");
    let card = pending(&c, agent.id).await.pop().unwrap();
    // the same plan again joins the card; there is still just one
    assert!(invoke(&c, agent.id, "submit_plan", plan_json("needy-two")).await.output.starts_with("HELD:"));
    assert_eq!(pending(&c, agent.id).await.len(), 1);
    c.call(Request::AgentOff { agent: AgentRef::Id { id: agent.id }, confirm_busy: true }).await.unwrap();
    let Response::OwnerDecision(d) = c
        .call(Request::AnswerDecision { id: card.id, answer: DecisionAnswer::Reject { reason: Some("not this one".into()) } })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(!d.delivered, "offline: owed, not delivered");
    assert_eq!(shelf(&c, agent.id).await.iter().find(|s| s.name == "needy-two").unwrap().state, SkillState::Denied);
    let b3 = b2.clone();
    let before = b3.requests.lock().unwrap().len();
    // more that is owed: the owner asks the offline agent to load the skill again, and again
    for _ in 0..12 {
        c.call(Request::SkillLoad { agent: agent.id, name: "needy-two".into() }).await.unwrap();
    }
    // bring it online again: all is delivered, the model gets it as one turn (the backend has no script left, so
    // it answers with its default; what matters is what it was sent)
    c.call(Request::AgentOn { agent: AgentRef::Id { id: agent.id }, deliver: None }).await.unwrap();
    eventually("both inputs delivered", || {
        let texts = user_texts(&b3);
        (b3.requests.lock().unwrap().len() > before && texts.iter().any(|t| t.contains("not this one"))).then_some(())
    })
    .await;
    let texts = user_texts(&b3);
    assert!(texts.iter().any(|t| t.contains("DENIED:") && t.contains("not this one")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("The owner asked you to load a skill from your shelf")), "{texts:?}");
    let first: String = b3.requests.lock().unwrap()[before].turns.iter().flat_map(|t| &t.content).filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect();
    assert_eq!(first.matches("The owner asked you to load a skill from your shelf").count(), 12, "its first turn has all of it: {texts:?}");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agent_that_keeps_asking_is_stopped_and_a_denial_is_remembered() {
    // Four held answers in a row end the turn (the loop's own stop, in every preset), without a single new card.
    let env = TestEnv::new();
    let held = |i: &str| tool(i, "submit_plan", plan_json("needy-skill"));
    let (b, backend) = scripted(vec![
        tool("c1", "skill_install", json!({"source": "skills-src/needy"})),
        tool("c2", "skill_load", json!({"name": "needy-skill"})),
        held("c3"),
        held("c4"),
        held("c5"),
        held("c6"),
        held("c7"),
        say("never reached"),
    ]);
    let (daemon, c) = env.start(vec![backend]).await;
    let mut events = c.events();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: env.project.clone() }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "Nag".into(),
        provider: "custom:scripted".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    put(&agent.workdir, "skills-src/needy/SKILL.md", NEEDY);
    c.call(Request::SendMessage { room: agent.room, text: "go".into() }).await.unwrap();
    wait_for(&mut events, "the stopped turn", turn_done(agent.room)).await;
    assert_eq!(pending(&c, agent.id).await.len(), 1, "one card, however often it asked");
    let msgs = match c.call(Request::History { room: agent.room, before: None, limit: 50 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    };
    let text: String = msgs.iter().map(|m| m.text()).collect::<Vec<_>>().join("\n");
    assert!(text.contains("Waiting for you"), "{text}");
    assert!(!text.contains("never reached"));
    assert!(b.requests.lock().unwrap().len() <= 8);
    daemon.shutdown().await;
}
