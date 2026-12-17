//! Resource discipline in the agent runtime: persistent agents whose
//! `finish_task` closes one task (they stay online-idle), reasoning that is
//! never kept, and `delegate`.

mod common;

use common::*;
use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_agent::*;
use mlc_llm::mock::ScriptedChat;
use mlc_llm::*;
use mlc_protocol::*;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ChatEvent {
    ChatEvent::ToolCall { call_id: id.into(), name: name.into(), arguments: args.to_string() }
}
fn text(t: &str) -> ChatEvent { ChatEvent::TextDelta { text: t.into() } }
fn done(stop: StopReason) -> ChatEvent { ChatEvent::Done { stop } }

fn states(env: &FakeEnv) -> Vec<AgentState> {
    env.events.lock().iter().filter_map(|e| match e { Event::AgentUpserted(a) => Some(a.state.clone()), _ => None }).collect()
}

fn agent_messages(env: &FakeEnv) -> Vec<Message> {
    let events = env.events.lock().clone();
    messages_from_events(&events)
}

// ───────────────────────────── finish_task ───────────────────────────────────

/// Wait until `f` holds (the actor finishes a task after its turn's `MessageFinished`).
async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn finish_task_commits_posts_releases_and_stays_online() {
    let mut h = harness();
    h.env.put_file("src/new.rs", "fn new() {}\n");
    let summary = "Added src/new.rs with fn new().\n\nVerified with cargo check.";
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![
            text("Done, finishing."),
            tool_call("c1", "finish_task", json!({"summary": summary})),
            tool_call("c2", "bash", json!({"command": "echo after"})),
            done(StopReason::ToolUse),
        ],
        vec![text("Next task done."), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("add new.rs");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    eventually("the task's resources are released", || !h.env.released.lock().is_empty()).await;

    // Committed with the summary, nothing ran after finish_task, no further model request.
    let commits = h.env.commits.lock().clone();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].message, summary);
    assert!(h.env.exec_log.lock().is_empty(), "tools after finish_task are not run");
    assert_eq!(chat.requests.lock().unwrap().len(), 1);
    let turn = agent_messages(&h.env).into_iter().find(|m| m.author == Author::Agent(h.info.id)).unwrap();
    assert!(turn.parts.iter().any(|p| matches!(p, Part::Commit { files_changed: 1, .. })));
    assert!(turn.parts.iter().any(|p| matches!(p, Part::ToolResult { call_id, output, is_error: false } if call_id == "c1" && output.contains("Task finished") && output.contains("stay online"))));
    assert!(turn.parts.iter().any(|p| matches!(p, Part::ToolResult { call_id, is_error: true, .. } if call_id == "c2")));

    // Online-idle (never Finished, never Stopped), summary posted, released once, actor alive.
    let st = states(&h.env);
    assert_eq!(st.last(), Some(&AgentState::Idle), "{st:?}");
    assert!(!st.iter().any(|s| matches!(s, AgentState::Finished { .. } | AgentState::Stopped)), "{st:?}");
    assert_eq!(st.last().unwrap().lifecycle(), mlc_protocol::lifecycle::Lifecycle::OnlineIdle);
    let posted = h.env.messages.lock().clone();
    assert!(posted.iter().any(|m| m.room == h.info.room && m.text().contains("Task finished") && m.text().contains(summary)), "{posted:?}");
    assert_eq!(*h.env.released.lock(), vec![h.info.id]);
    assert!(agent.is_alive() && agent.is_resident());
    assert_eq!(agent.current_task(), None);

    // The next message is a new task for the same agent (same conversation).
    assert!(agent.user_message("now the next thing"));
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let reqs = chat.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].turns.iter().any(|t| t.content.iter().any(|c| matches!(c, Content::Text { text } if text.contains("add new.rs")))), "conversation kept");
    assert_eq!(h.env.released.lock().len(), 1, "no finish_task, nothing released");
    agent.stop().await;
    assert_eq!(states(&h.env).last(), Some(&AgentState::Stopped));
}

#[tokio::test]
async fn messages_queued_behind_finish_task_are_answered() {
    let mut h = harness();
    let chat = Arc::new(
        ScriptedChat::new(vec![
            vec![tool_call("c1", "finish_task", json!({"summary": "Answered the question."})), done(StopReason::ToolUse)],
            vec![text("6"), done(StopReason::EndTurn)],
        ])
        .with_delay(Duration::from_millis(20)),
    );
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("what is 2+2?");
    agent.user_message("and 3+3?"); // queued behind the first turn
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    assert!(h.env.commits.lock().is_empty());
    let msgs = agent_messages(&h.env);
    assert!(msgs.iter().any(|m| m.parts.iter().any(|p| matches!(p, Part::ToolResult { output, .. } if output.contains("Nothing to commit")))));
    assert!(msgs.iter().all(|m| m.author != Author::System), "no notice: the agent is still online");
    assert_eq!(chat.requests.lock().unwrap().len(), 2, "the queued message reached the model");
    assert_eq!(h.env.released.lock().len(), 1);
    agent.stop().await;
}

#[tokio::test]
async fn current_task_and_activity_are_reported() {
    let mut h = harness();
    let chat = Arc::new(ScriptedChat::echo().with_delay(Duration::from_millis(150)));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    let spawned = agent.last_active_ms();
    assert!(spawned > 0 && agent.current_task().is_none());
    tokio::time::sleep(Duration::from_millis(5)).await;
    let long = format!("\n\n  fix the pager {}\nsecond line", "x".repeat(200));
    agent.user_message(long);
    eventually("the turn starts", || agent.current_task().is_some()).await;
    let task = agent.current_task().unwrap();
    assert!(task.starts_with("fix the pager") && task.ends_with('…') && task.chars().count() == 120, "{task}");
    assert!(agent.last_active_ms() > spawned);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    eventually("the task clears", || agent.current_task().is_none()).await;
    agent.stop().await;
    assert!(!agent.is_resident());
}

#[tokio::test]
async fn finish_task_requires_a_summary() {
    let h = harness();
    let ctx = AgentCtx::from_info(&h.info);
    let out = invoke_tool(&*h.env, &ctx, "finish_task", json!({"summary": "  "})).await;
    assert!(out.is_error);
    let out = invoke_tool(&*h.env, &ctx, "finish_task", json!({})).await;
    assert!(out.is_error);
    // Over MCP (daemon → invoke_tool) it commits and answers; the actor does the rest.
    h.env.put_file("a.txt", "a");
    let long = format!("{}\nsecond line", "x".repeat(100));
    let out = invoke_tool(&*h.env, &ctx, "finish_task", json!({"summary": long})).await;
    assert!(!out.is_error && out.output.contains("Committed") && out.output.contains("end your turn"), "{}", out.output);
    let msg = h.env.commits.lock()[0].message.clone();
    let subject = msg.lines().next().unwrap();
    assert!(subject.chars().count() <= 72 && subject.ends_with('…'), "{subject}");
    assert!(msg.ends_with("second line"));
    assert!(h.env.released.lock().is_empty(), "invoke_tool alone never releases");
}

#[tokio::test]
async fn finish_task_is_offered_and_explained() {
    assert!(tool_defs(false).iter().any(|d| d.name == "finish_task"));
    assert!(tool_defs(true).iter().any(|d| d.name == "finish_task"), "Claude Code gets it over MCP");
    assert!(EXTERNAL_TOOLS.contains(&"finish_task") && !EXTERNAL_TOOLS.contains(&"delegate"));

    let mut h = harness();
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("hi");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let req = chat.requests.lock().unwrap()[0].clone();
    assert!(req.tools.iter().any(|t| t.name == "finish_task"));
    assert!(!req.system.contains("task-scoped") && !req.system.contains("ends you"), "{}", req.system);
    assert!(req.system.contains("stay online") && req.system.contains("finish_task") && req.system.contains("separate agent"));
    agent.stop().await;
}

// External (Claude Code) agent: finish_task arrives as an MCP tool call.

struct FinishSession {
    shutdowns: Arc<parking_lot::Mutex<u32>>,
}

#[async_trait::async_trait]
impl AgentSession for FinishSession {
    async fn send(&self, _text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        let evs = vec![
            AgentEvent::ReasoningDelta { text: "secret thoughts".into() },
            AgentEvent::ToolCall { call_id: "t1".into(), name: "mcp__malachite__finish_task".into(), input: json!({"summary": "Wrote x."}) },
            AgentEvent::ToolResult { call_id: "t1".into(), output: "Task finished".into(), is_error: false },
            AgentEvent::TextDelta { text: "Bye".into() },
            AgentEvent::TurnDone { error: None },
        ];
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> {
        *self.shutdowns.lock() += 1;
        Ok(())
    }
}

struct FinishBackend {
    shutdowns: Arc<parking_lot::Mutex<u32>>,
    prompts: parking_lot::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl AgentBackend for FinishBackend {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        self.prompts.lock().push(cfg.system_prompt_append);
        Ok(Box::new(FinishSession { shutdowns: self.shutdowns.clone() }))
    }
}

#[tokio::test]
async fn external_agent_finishes_its_task_and_stays_online() {
    let mut h = harness();
    let backend = Arc::new(FinishBackend { shutdowns: Default::default(), prompts: Default::default() });
    let agent = spawn_agent(h.info.clone(), Backend::Agent(backend.clone()), h.env.clone());
    assert!(!agent.is_resident(), "the backend process starts with the first message");
    h.env.put_file("x", "data"); // written by Claude Code after the daemon-side commit
    agent.user_message("write x");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    eventually("the task's resources are released", || !h.env.released.lock().is_empty()).await;

    assert!(backend.prompts.lock()[0].contains("mcp__malachite__finish_task"));
    assert_eq!(*backend.shutdowns.lock(), 0, "the backend process stays for the next task");
    assert!(agent.is_alive() && agent.is_resident());
    assert_eq!(h.env.commits.lock().len(), 1, "leftovers auto-committed");
    assert_eq!(states(&h.env).last(), Some(&AgentState::Idle));
    assert_eq!(*h.env.released.lock(), vec![h.info.id]);
    let posted = h.env.messages.lock().clone();
    assert!(posted.iter().any(|m| m.text().contains("Task finished") && m.text().contains("Wrote x.")), "{posted:?}");
    let m = agent_messages(&h.env).into_iter().find(|m| m.author == Author::Agent(h.info.id)).unwrap();
    assert!(m.parts.iter().all(|p| !matches!(p, Part::Reasoning { .. })), "{:?}", m.parts);
    assert_eq!(m.text().trim(), "Bye");
    agent.stop().await;
    assert_eq!(*backend.shutdowns.lock(), 1);
}

#[tokio::test]
async fn idle_external_agent_releases_its_process_and_stays_online() {
    let mut h = harness();
    let backend = Arc::new(FinishBackend { shutdowns: Default::default(), prompts: Default::default() });
    let opts = AgentOptions { idle_stop: Some(Duration::from_millis(50)), ..Default::default() };
    let agent = spawn_agent_with(h.info.clone(), Backend::Agent(backend.clone()), h.env.clone(), opts);
    agent.user_message("write x");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    eventually("the idle process is released", || !h.env.processes_released.lock().is_empty()).await;
    assert_eq!(*backend.shutdowns.lock(), 1);
    assert!(agent.is_alive() && !agent.is_resident(), "online, without a process");
    assert_eq!(agent.info().state, AgentState::Idle);
    assert_eq!(*h.env.processes_released.lock(), vec![h.info.id]);

    // The next message starts the process again.
    agent.user_message("again");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(backend.prompts.lock().len(), 2);
    agent.stop().await;
}

// ───────────────────────────── reasoning ─────────────────────────────────────

#[tokio::test]
async fn reasoning_is_streamed_but_never_kept_nor_resent() {
    let mut h = harness();
    h.env.put_file("src/main.rs", "fn main() {}\n");
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![
            ChatEvent::ReasoningDelta { text: "let me think".into() },
            ChatEvent::ReasoningItem { id: Some("rs_1".into()), encrypted: Some("ENCRYPTED-BLOB".into()), summary: "SUMMARY-1".into() },
            tool_call("c1", "read_file", json!({"path": "src/main.rs"})),
            done(StopReason::ToolUse),
        ],
        vec![
            ChatEvent::ReasoningItem { id: Some("rs_2".into()), encrypted: Some("ENCRYPTED-BLOB-2".into()), summary: "SUMMARY-2".into() },
            text("It is empty."),
            done(StopReason::EndTurn),
        ],
        vec![text("Second answer."), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("what does main do?");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    agent.user_message("thanks");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    // Streamed to the UI...
    let streamed: String = h
        .env
        .events
        .lock()
        .iter()
        .filter_map(|e| match e { Event::MessageDelta { delta: PartDelta::Reasoning { text, .. }, .. } => Some(text.clone()), _ => None })
        .collect();
    assert!(streamed.contains("let me think") && streamed.contains("SUMMARY-2"), "{streamed}");
    // ...but no finished message keeps it.
    for m in agent_messages(&h.env) {
        assert!(m.parts.iter().all(|p| !matches!(p, Part::Reasoning { .. })), "{:?}", m.parts);
    }
    assert_eq!(agent_messages(&h.env)[0].text().trim(), "It is empty.");

    // Never re-sent: neither within the turn nor in the next one.
    let reqs = chat.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);
    for r in &reqs {
        for t in &r.turns {
            assert!(t.content.iter().all(|c| !matches!(c, Content::Reasoning { .. })), "{t:?}");
        }
        let wire = serde_json::to_string(r).unwrap();
        assert!(!wire.contains("ENCRYPTED") && !wire.contains("SUMMARY-") && !wire.contains("let me think"), "{wire}");
    }
    assert!(reqs[2].turns.iter().any(|t| t == &Turn::assistant("It is empty.")));
    agent.stop().await;
}

// ───────────────────────────── delegate ──────────────────────────────────────

#[tokio::test]
async fn delegate_is_hidden_without_subscription_clis() {
    let h = harness();
    let ctx = AgentCtx::from_info(&h.info);
    assert!(agent_tool_defs(&*h.env, false).iter().all(|d| d.name != "delegate"));
    let out = invoke_tool(&*h.env, &ctx, "delegate", json!({"task": "x"})).await;
    assert!(out.is_error && out.output.contains("not available"), "{}", out.output);
    assert!(h.env.delegated.lock().is_empty());

    h.env.delegate_clis.lock().push("claude".into());
    let defs = agent_tool_defs(&*h.env, false);
    let d = defs.iter().find(|d| d.name == "delegate").expect("listed once a CLI is available");
    assert_eq!(d.input_schema["properties"]["cli"]["enum"], json!(["claude"]));
    assert!(d.description.contains("never use it for code search") || d.description.contains("Never use it for code search"));
    assert!(agent_tool_defs(&*h.env, true).iter().all(|d| d.name != "delegate"), "not for Claude Code");
}

#[tokio::test]
async fn delegate_listed_in_prompt_and_routed_to_env() {
    let mut h = harness();
    h.env.delegate_clis.lock().push("claude".into());
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![tool_call("c1", "delegate", json!({"task": "write a haiku about rust", "timeout_s": 99999})), done(StopReason::ToolUse)],
        vec![text("ok"), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("haiku please");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let reqs = chat.requests.lock().unwrap().clone();
    assert!(reqs[0].tools.iter().any(|t| t.name == "delegate"));
    assert!(reqs[0].system.contains("`delegate`") && reqs[0].system.contains("claude"));
    let calls = h.env.delegated.lock().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].cli.as_deref(), Some("claude"));
    assert_eq!(calls[0].prompt, "write a haiku about rust");
    assert_eq!(calls[0].cwd, h.info.workdir);
    assert_eq!(calls[0].timeout, Duration::from_secs(1800), "clamped to the maximum");
    let result = reqs[1].turns.last().unwrap();
    assert!(
        matches!(&result.content[0], Content::ToolResult { is_error: false, output, .. } if output.contains("delegated answer to: write a haiku") && output.contains("[delegate claude: exit code 0]")),
        "{result:?}"
    );
    agent.stop().await;
}

#[tokio::test]
async fn delegate_is_gated_by_policy() {
    let mut h = harness();
    h.env.delegate_clis.lock().extend(["claude".to_string(), "codex".to_string()]);
    let ctx = AgentCtx::from_info(&h.info);

    // Hard-locked: refused, never asked.
    h.env.decide("delegate codex", PolicyDecision::Deny { reason: "disabled".into() });
    let out = invoke_tool(&*h.env, &ctx, "delegate", json!({"task": "t", "cli": "codex"})).await;
    assert!(out.is_error && out.output.contains("Blocked by policy"), "{}", out.output);
    // Unknown CLI.
    let out = invoke_tool(&*h.env, &ctx, "delegate", json!({"task": "t", "cli": "gemini"})).await;
    assert!(out.is_error && out.output.contains("claude, codex"), "{}", out.output);
    assert!(h.env.delegated.lock().is_empty());

    // Ask: the human sees `delegate claude`; denied → not run, allowed → run.
    h.env.decide("delegate claude", PolicyDecision::Ask { reason: "unknown command `delegate`".into(), signature: "delegate claude".into() });
    for allow in [false, true] {
        let env = h.env.clone();
        let ctx2 = ctx.clone();
        let call = tokio::spawn(async move { invoke_tool(&*env, &ctx2, "delegate", json!({"task": "summarize README"})).await });
        let (req, reply) = tokio::time::timeout(Duration::from_secs(5), h.perms.recv()).await.unwrap().unwrap();
        assert_eq!(req.signature, "delegate claude");
        assert!(req.reason.contains("network access") && req.reason.contains("claude"), "{}", req.reason);
        assert!(matches!(&req.subject, PermissionSubject::Command { command, cwd } if command == "delegate claude" && *cwd == h.info.workdir));
        let resolution = if allow { PermissionResolution::Allowed { scope: PermissionScope::Once } } else { PermissionResolution::Denied { reason: None } };
        reply.send(resolution).unwrap();
        let out = tokio::time::timeout(Duration::from_secs(5), call).await.unwrap().unwrap();
        if allow {
            assert!(!out.is_error, "{}", out.output);
            assert_eq!(h.env.delegated.lock().len(), 1);
            assert_eq!(h.env.delegated.lock()[0].timeout, Duration::from_secs(600), "default timeout");
        } else {
            assert!(out.is_error && out.output.contains("denied"), "{}", out.output);
            assert!(h.env.delegated.lock().is_empty());
        }
    }
}
