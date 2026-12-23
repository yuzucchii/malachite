//! The Chordinator's side of the agent runtime (docs/specs/agentic-ui.md,
//! Parts 2–3): its tools and prompt, how a routed message (`Delivery`) reads
//! to an agent, and the no-index guard — the Chordinator acts with no upfront
//! repo map, index query or file read (counted by a test double).

use anyhow::Result;
use mlc_agent::*;
use mlc_llm::mock::ScriptedChat;
use mlc_llm::{Backend, ChatEvent, Content, Role, StopReason};
use mlc_protocol::mention::{Delivery, MentionRole, MentionedAgent, MentionedBy};
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Counts every call that would scan the project (index, repo map, files).
struct CountEnv {
    events: mpsc::UnboundedSender<Event>,
    scans: AtomicUsize,
    /// Calls in order: `memory_search`, `coordinate:<action>`.
    calls: Mutex<Vec<String>>,
    role: String,
}

impl CountEnv {
    fn scan(&self) { self.scans.fetch_add(1, Ordering::SeqCst); }
}

#[async_trait::async_trait]
impl AgentEnv for CountEnv {
    fn emit(&self, e: Event) { let _ = self.events.send(e); }
    async fn history(&self, _: &AgentCtx, _: Room, _: u32) -> Result<Vec<Message>> { Ok(vec![]) }
    async fn fs_read(&self, _: &AgentCtx, _: &std::path::Path) -> Result<Vec<u8>> {
        self.scan();
        Ok(vec![])
    }
    async fn fs_list(&self, _: &AgentCtx, _: &std::path::Path) -> Result<Vec<DirEntry>> {
        self.scan();
        Ok(vec![])
    }
    async fn check_command(&self, _: &AgentCtx, command: &str) -> PolicyDecision {
        if command.starts_with("rm ") { PolicyDecision::Deny { reason: "rm is hard-locked".into() } } else { PolicyDecision::Allow }
    }
    /// Records the signature; approves only signatures containing `approve-me`.
    async fn request_permission(&self, r: PermissionRequest) -> PermissionResolution {
        self.calls.lock().push(format!("permission:{}", r.signature));
        if r.signature.contains("approve-me") {
            PermissionResolution::Allowed { scope: PermissionScope::Once }
        } else {
            PermissionResolution::Denied { reason: None }
        }
    }
    async fn exec(&self, _: &AgentCtx, _: ExecRequest) -> Result<ExecOutput> {
        self.scan();
        anyhow::bail!("no exec here")
    }
    async fn search_symbols(&self, _: &AgentCtx, _: &str, _: u32) -> Result<Vec<SymbolHit>> {
        self.scan();
        Ok(vec![])
    }
    async fn grep(&self, _: &AgentCtx, _: &str, _: u32) -> Result<Vec<GrepHit>> {
        self.scan();
        Ok(vec![])
    }
    async fn repo_map(&self, _: &AgentCtx, _: u32, _: Option<&str>) -> Result<(String, u32)> {
        self.scan();
        Ok(("src/lib.rs\n  fn answer()\n".into(), 10))
    }
    async fn outline(&self, _: &AgentCtx, _: &str) -> Result<Vec<SymbolHit>> {
        self.scan();
        Ok(vec![])
    }
    async fn list_channels(&self, _: &AgentCtx) -> Result<Vec<ChannelListing>> { Ok(vec![]) }
    async fn post_message(&self, ctx: &AgentCtx, room: Room, text: &str) -> Result<Message> {
        Ok(Message {
            id: MessageId::new(),
            category: ctx.category,
            room,
            author: Author::Agent(ctx.agent),
            created_ms: now_ms(),
            parts: vec![Part::Text { text: text.into() }],
            status: MessageStatus::Complete,
            place: Default::default(),
        })
    }
    async fn vcs_status(&self, _: &AgentCtx) -> Result<Vec<FileChange>> { Ok(vec![]) }
    async fn vcs_diff(&self, _: &AgentCtx, _: Option<&str>) -> Result<Vec<FileChange>> { Ok(vec![]) }
    async fn commit(&self, _: &AgentCtx, _: &str) -> Result<Option<ChangesetInfo>> { Ok(None) }
    async fn delete_file(&self, _: &AgentCtx, _: &str) -> Result<()> { Ok(()) }

    fn has_memory(&self) -> bool { true }
    async fn memory_search(&self, _: &AgentCtx, q: Vec<String>, _: u32, _: Option<MemoryId>) -> Result<MemorySearchResult> {
        self.calls.lock().push(format!("memory_search:{}", q.join("|")));
        Ok(MemorySearchResult::default())
    }

    async fn coordinator_prompt(&self, _: &AgentCtx) -> String { self.role.clone() }
    async fn coordinate(&self, _: &AgentCtx, action: CoordinatorAction) -> Result<String> {
        let label = match &action {
            CoordinatorAction::Assign { agent, memory, .. } => format!("assign:{agent}:{}", memory.len()),
            other => format!("{other:?}"),
        };
        self.calls.lock().push(format!("coordinate:{label}"));
        Ok("Handed to @alice.".into())
    }
}

fn info(name: &str) -> AgentInfo {
    AgentInfo {
        id: AgentId::new(),
        category: CategoryId::new(),
        room: Room::channel(ChannelId::new()),
        spec: AgentSpec {
            name: name.into(),
            provider: ProviderId::Custom("mock".into()),
            model: "mock".into(),
            system_prompt: None,
            permission_mode: PermissionMode::ReadOnly,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: format!("agent/{name}"),
        workdir: PathBuf::from("/w"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: now_ms(),
        meta: Default::default(),
    }
}

fn call(id: &str, name: &str, args: serde_json::Value) -> Vec<ChatEvent> {
    vec![
        ChatEvent::ToolCall { call_id: id.into(), name: name.into(), arguments: args.to_string() },
        ChatEvent::Done { stop: StopReason::ToolUse },
    ]
}

fn delivery(to: &AgentInfo, room: Room, role: MentionRole, memory: Vec<MemoryId>) -> Delivery {
    Delivery {
        text: "fix the flaky parser test".into(),
        mentioned_by: MentionedBy {
            author: Author::Human,
            message: MessageId::new(),
            room,
            mentioned: vec![MentionedAgent { id: to.id, name: to.spec.name.clone() }],
            role,
            memory,
        },
        attachments: vec![],
    }
}

fn last_user_text(req: &mlc_llm::ChatRequest) -> String {
    req.turns
        .iter()
        .rev()
        .find(|t| t.role == Role::User)
        .and_then(|t| t.content.iter().find_map(|c| match c {
            Content::Text { text } => Some(text.clone()),
            _ => None,
        }))
        .unwrap_or_default()
}

async fn turn_end(rx: &mut mpsc::UnboundedReceiver<Event>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(e) = rx.recv().await {
            if matches!(e, Event::MessageFinished { .. }) {
                return;
            }
        }
    })
    .await
    .expect("turn ends");
}

#[tokio::test]
async fn the_chordinator_acts_with_no_upfront_scan_and_searches_memory_before_it_delegates() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let env = Arc::new(CountEnv { events: tx, scans: AtomicUsize::new(0), calls: Mutex::new(vec![]), role: "ROLE FROM THE FILE".into() });
    let chat = Arc::new(ScriptedChat::new(vec![
        call("c1", "memory_search", json!({ "queries": ["flaky parser test", "parser decisions"] })),
        call("c2", "assign_task", json!({ "agent": "@alice", "task": "Fix the flaky parser test.", "memory": [] })),
        vec![ChatEvent::TextDelta { text: "Handed to @alice.".into() }, ChatEvent::Done { stop: StopReason::EndTurn }],
    ]));
    let me = info("chordinator");
    let handle = spawn_agent(me.clone(), Backend::Chat(chat.clone()), env.clone());
    let general = Room::channel(ChannelId::new());
    handle.send(AgentCommand::Deliver {
        delivery: delivery(&me, general, MentionRole::Routed, vec![]),
        room_label: Some("#general".into()),
    });
    turn_end(&mut rx).await;

    // No repo map, index query, file read or command: nothing scanned up front (or at all).
    assert_eq!(env.scans.load(Ordering::SeqCst), 0);
    // Memory was searched before the hand-off, each exactly once.
    assert_eq!(
        *env.calls.lock(),
        ["memory_search:flaky parser test|parser decisions", "coordinate:assign:@alice:0"]
    );
    let reqs = chat.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);
    // The user-editable role prompt is the system prompt; no repo map in it.
    assert!(reqs[0].system.starts_with("ROLE FROM THE FILE"), "{}", reqs[0].system);
    assert!(!reqs[0].system.contains("Repository map"));
    // Coordinator tools, no worker tools.
    let tools: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    for t in COORDINATOR_TOOLS {
        assert!(tools.contains(t), "{t}: {tools:?}");
    }
    for t in ["bash", "write_file", "edit_file", "commit", "read_file", "repo_map", "grep", "finish_task"] {
        assert!(!tools.contains(&t), "{t} offered to the coordinator: {tools:?}");
    }
    // The routed message reads with its mentioned_by header.
    let text = last_user_text(&reqs[0]);
    assert!(text.contains("routing rule sent it to you") && text.contains("#general") && text.ends_with("fix the flaky parser test"), "{text}");
    handle.stop().await;
}

#[tokio::test]
async fn a_worker_never_gets_coordinator_tools_and_the_coordinator_never_gets_worker_tools() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let env = CountEnv { events: tx, scans: AtomicUsize::new(0), calls: Mutex::new(vec![]), role: String::new() };
    let worker = AgentCtx::from_info(&info("alice"));
    let coord = AgentCtx::from_info(&info("Chordinator"));
    for external in [false, true] {
        let w: Vec<String> = agent_tool_defs_for(&env, &worker, external).into_iter().map(|d| d.name).collect();
        assert!(COORDINATOR_TOOLS.iter().all(|t| !w.contains(&t.to_string())), "{w:?}");
        let c: Vec<String> = agent_tool_defs_for(&env, &coord, external).into_iter().map(|d| d.name).collect();
        assert!(COORDINATOR_TOOLS.iter().all(|t| c.contains(&t.to_string())), "{c:?}");
        assert!(c.contains(&"memory_search".to_string()) && !c.contains(&"bash".to_string()));
    }
    // Calling across roles is refused (a model can name any tool).
    let out = invoke_tool(&env, &worker, "assign_task", json!({ "agent": "@bob", "task": "x", "memory": [] })).await;
    assert!(out.is_error && out.output.contains("only available to @chordinator"), "{}", out.output);
    let out = invoke_tool(&env, &coord, "bash", json!({ "command": "ls" })).await;
    assert!(out.is_error && out.output.contains("coordinates"), "{}", out.output);
    assert_eq!(env.scans.load(Ordering::SeqCst), 0);
    // The prompt names the tools and keeps the role text first.
    let p = prompt::coordinator_system_prompt(&coord, "My own words.");
    assert!(p.starts_with("My own words.") && p.contains("assign_task") && p.contains("agent_status"));
    assert!(prompt::coordinator_system_prompt(&coord, "  ").starts_with(prompt::DEFAULT_COORDINATOR_PROMPT));
}

#[tokio::test]
async fn deliveries_read_as_who_where_why_and_memory() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let env = Arc::new(CountEnv { events: tx, scans: AtomicUsize::new(0), calls: Mutex::new(vec![]), role: String::new() });
    let chat = Arc::new(ScriptedChat::echo());
    let me = info("alice");
    let bob = MentionedAgent { id: AgentId::new(), name: "Bob".into() };
    let handle = spawn_agent(me.clone(), Backend::Chat(chat.clone()), env.clone());

    // 1. Plain: the person wrote in alice's own room.
    handle.send(AgentCommand::Deliver { delivery: delivery(&me, me.room, MentionRole::Routed, vec![]), room_label: Some("#alice".into()) });
    turn_end(&mut rx).await;
    // 2. Mentioned in another room, with another agent.
    let mut d = delivery(&me, Room::channel(ChannelId::new()), MentionRole::Addressed, vec![]);
    d.mentioned_by.mentioned.push(bob.clone());
    handle.send(AgentCommand::Deliver { delivery: d, room_label: Some("#general".into()) });
    turn_end(&mut rx).await;
    // 3. Handed over with memory ids.
    let mem = MemoryId::new();
    let by = AgentId::new();
    handle.send(AgentCommand::Deliver { delivery: delivery(&me, me.room, MentionRole::Delegated { by }, vec![mem]), room_label: None });
    turn_end(&mut rx).await;

    let reqs = chat.requests.lock().unwrap().clone();
    let texts: Vec<String> = reqs.iter().map(last_user_text).collect();
    assert_eq!(texts[0], "fix the flaky parser test");
    assert!(texts[1].starts_with("[The person mentioned you in #general (message msg_"), "{}", texts[1]);
    assert!(texts[1].contains("Also mentioned: @bob.") && texts[1].contains("post a short one there with post_message"), "{}", texts[1]);
    assert!(!texts[1].contains("@alice"), "the mention token is not in the body: {}", texts[1]);
    assert!(texts[2].contains(&format!("Handed over to you by agent {by}")), "{}", texts[2]);
    assert!(texts[2].contains(&format!("Relevant memory: {mem:?}")) && texts[2].contains("memory_get"), "{}", texts[2]);
    // While a turn runs, the handle names the message it answers.
    assert_eq!(handle.current_input(), None);
    assert_eq!(handle.turn(), 3);
    handle.stop().await;
}

/// A scheduled command runs as the user, outside the sandbox (DECISIONS 91):
/// the Chordinator can't add one without the person's approval of that exact
/// command, and a hard-locked command can't be approved at all.
#[tokio::test]
async fn a_chordinator_schedule_needs_approval_and_locked_commands_are_refused() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let env = CountEnv { events: tx, scans: AtomicUsize::new(0), calls: Mutex::new(vec![]), role: String::new() };
    let coord = AgentCtx::from_info(&info("chordinator"));
    let add = |command: &str| json!({ "cron": "*/5 * * * *", "command": command, "label": "l" });

    let out = invoke_tool(&env, &coord, "schedule_add", add("rm -rf ~/x")).await;
    assert!(out.is_error && out.output.contains("hard-locked"), "{}", out.output);
    let out = invoke_tool(&env, &coord, "schedule_add", add("curl example.com")).await;
    assert!(out.is_error && out.output.contains("denied"), "{}", out.output);
    let out = invoke_tool(&env, &coord, "schedule_add", add("echo approve-me")).await;
    assert!(!out.is_error, "{}", out.output);

    let calls = env.calls.lock().clone();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[0], "permission:schedule_add curl example.com");
    assert_eq!(calls[1], "permission:schedule_add echo approve-me");
    assert!(calls[2].starts_with("coordinate:ScheduleAdd") && calls[2].contains("echo approve-me"), "{calls:?}");
}
