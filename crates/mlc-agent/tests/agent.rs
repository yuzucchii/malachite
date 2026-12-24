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

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ChatEvent {
    ChatEvent::ToolCall { call_id: id.into(), name: name.into(), arguments: args.to_string() }
}
fn text(t: &str) -> ChatEvent { ChatEvent::TextDelta { text: t.into() } }
fn done(stop: StopReason) -> ChatEvent { ChatEvent::Done { stop } }

fn last_agent_message(env: &FakeEnv) -> Message {
    let events = env.events.lock().clone();
    messages_from_events(&events).pop().expect("a message")
}

#[tokio::test]
async fn plain_reply() {
    let mut h = harness();
    let chat = Arc::new(ScriptedChat::new(vec![vec![
        ChatEvent::ReasoningDelta { text: "thinking".into() },
        text("Hello"),
        text(" world"),
        ChatEvent::Usage(Usage { input_tokens: 100, output_tokens: 5, cached_tokens: 0 }),
        done(StopReason::EndTurn),
    ]]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    assert!(agent.user_message("hi"));
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let m = last_agent_message(&h.env);
    assert_eq!(m.author, Author::Agent(h.info.id));
    assert_eq!(m.text(), "Hello world");
    assert!(matches!(&m.parts[0], Part::ContextInjected { tokens, .. } if *tokens > 0));
    // Reasoning streamed to the UI, but the finished message does not keep it.
    assert!(h.env.events.lock().iter().any(|e| matches!(e, Event::MessageDelta { delta: PartDelta::Reasoning { text, .. }, .. } if text == "thinking")));
    assert!(m.parts.iter().all(|p| !matches!(p, Part::Reasoning { .. })), "{:?}", m.parts);
    assert!(m.parts.iter().any(|p| matches!(p, Part::Usage { input_tokens: 100, output_tokens: 5, .. })));
    assert!(h.env.commits.lock().is_empty(), "nothing changed, nothing committed");

    let reqs = chat.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert!(req.system.contains("Malachite") && req.system.contains("delete_file") && req.system.contains("builder"));
    assert!(req.system.contains("You build things."));
    assert!(req.system.contains("fn main()"), "repo map injected into the system prompt");
    assert_eq!(req.turns, vec![Turn::user("hi")]);
    // Everything but `delegate` (no subscription CLI in this env), memory (none here), spawning and the web (not
    // configured here: spawn_agent, ask_child, list_children, fire_child, run_workflow, steer_workflow, workflow_status,
    // cancel_workflow, web_search, web_fetch), the nine tools of skills, plans and media (their flags are off here) and
    // `goal_done` (no goal) and the language server tools (no language server here).
    assert_eq!(req.tools.len(), ALL_TOOLS.len() - 1 - MEMORY_TOOLS.len() - 10 - 9 - 1 - mlc_agent::LSP_TOOLS.len());
    assert!(req.tools.iter().all(|t| t.name != "goal_done"));
    assert!(req.tools.iter().all(|t| t.name != "delegate"));

    // Agent is idle again and counted tokens.
    let info = agent.info();
    assert_eq!(info.state, AgentState::Idle);
    assert_eq!(info.input_tokens, 100);
    assert!(agent.current_message().is_none());
    agent.stop().await;
    assert!(!agent.is_alive());
    assert!(h.env.events.lock().iter().any(|e| matches!(e, Event::AgentUpserted(a) if a.state == AgentState::Stopped)));
}

/// A bug that ends the agent's task: its state says so instead of "thinking" for good, and nobody waits for it.
#[tokio::test]
async fn an_agent_whose_task_panics_reads_as_failed() {
    struct Breaks;
    #[async_trait::async_trait]
    impl ChatBackend for Breaks {
        fn provider(&self) -> ProviderId { ProviderId::OpenAi }
        async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
        async fn stream(&self, _: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { panic!("a bug (this test)") }
    }
    let mut h = harness();
    let agent = spawn_agent(h.info.clone(), Backend::Chat(Arc::new(Breaks)), h.env.clone());
    agent.user_message("hi");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Cancelled, "its message does not stay streaming");
    tokio::time::timeout(std::time::Duration::from_secs(5), agent.stop()).await.expect("stop does not wait for a dead task");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !matches!(agent.info().state, AgentState::Failed { .. }) {
        assert!(std::time::Instant::now() < end, "{:?}", agent.info().state);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!agent.is_alive() && !agent.has_pending_input() && agent.at_rest() && !agent.is_resident());
    assert!(!agent.user_message("still there?"));
    assert!(h.env.events.lock().iter().any(|e| matches!(e, Event::AgentUpserted(a) if matches!(a.state, AgentState::Failed { .. }))));
}

#[tokio::test]
async fn multi_step_tool_loop_write_then_commit() {
    let mut h = harness();
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![text("Writing."), tool_call("c1", "write_file", json!({"path": "src/a.txt", "content": "hello\n"})), done(StopReason::ToolUse)],
        vec![tool_call("c2", "commit", json!({"message": "Add a.txt"})), done(StopReason::ToolUse)],
        vec![text("Done: added a.txt."), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("create a.txt");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    assert_eq!(h.env.file("src/a.txt").as_deref(), Some("hello\n"));
    let commits = h.env.commits.lock().clone();
    assert_eq!(commits.len(), 1, "explicit commit only, no auto-commit");
    assert_eq!(commits[0].message, "Add a.txt");
    assert!(h.env.events.lock().iter().any(|e| matches!(e, Event::Committed { .. })));

    let m = last_agent_message(&h.env);
    let names: Vec<&str> = m.parts.iter().filter_map(|p| match p { Part::ToolCall { name, .. } => Some(name.as_str()), _ => None }).collect();
    assert_eq!(names, ["write_file", "commit"]);
    assert!(m.parts.iter().any(|p| matches!(p, Part::Commit { summary, files_changed: 1, .. } if summary == "Add a.txt")));
    assert!(m.parts.iter().all(|p| !matches!(p, Part::ToolResult { is_error: true, .. })));

    let reqs = chat.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);
    // Second request carries the assistant tool call and its result.
    let t = &reqs[1].turns;
    assert_eq!(t.len(), 3);
    assert!(matches!(&t[1].content[..], [Content::Text { .. }, Content::ToolCall { name, .. }] if name == "write_file"));
    assert!(matches!(&t[2].content[0], Content::ToolResult { is_error: false, output, .. } if output.contains("Created src/a.txt")));
    agent.stop().await;
}

/// A turn used to end at the step cap in the middle of its work, with no word to the owner. The model is warned four
/// steps before the cap and told before the last step that it is the report; tools asked for in that step do not run.
#[tokio::test]
async fn the_last_step_of_a_turn_is_the_report() {
    let mut h = harness();
    h.env.put_file("a.txt", "a\n");
    let read = |i: usize| vec![tool_call(&format!("c{i}"), "read_file", json!({"path": "a.txt"})), done(StopReason::ToolUse)];
    let mut script: Vec<Vec<ChatEvent>> = (1..6).map(read).collect();
    script.push(vec![text("Read a.txt five times; it holds `a`. Next: edit it."), tool_call("c6", "write_file", json!({"path": "b.txt", "content": "b"})), done(StopReason::ToolUse)]);
    let chat = Arc::new(ScriptedChat::new(script));
    let opts = AgentOptions { max_steps: 6, auto_commit: false, ..Default::default() };
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone(), opts);
    agent.user_message("look at a.txt");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let reqs = chat.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 6);
    let last_result = |r: &ChatRequest| match r.turns.last().and_then(|t| t.content.last()) {
        Some(Content::ToolResult { output, .. }) => output.clone(),
        other => panic!("{other:?}"),
    };
    assert!(!last_result(&reqs[1]).contains("[Malachite"), "no notice early on");
    assert!(last_result(&reqs[2]).contains("3 more steps with tools are left"), "{}", last_result(&reqs[2]));
    assert!(last_result(&reqs[5]).contains("Your next answer is the last one of the turn"), "{}", last_result(&reqs[5]));
    assert!(h.env.file("b.txt").is_none(), "a tool asked for in the last step does not run");
    let m = last_agent_message(&h.env);
    assert!(m.text().contains("Next: edit it."), "{}", m.text());
    assert!(!m.text().contains("Stopped after"), "{}", m.text());
    assert!(!m.parts.iter().any(|p| matches!(p, Part::ToolCall { name, .. } if name == "write_file")));
    agent.stop().await;
}

/// Work that takes hundreds of steps is done in one turn (agents used to stop after 64 and wait to be told to go on).
/// A message that waits is answered soon all the same.
#[tokio::test]
async fn a_long_turn_goes_on_until_a_message_waits() {
    let mut h = harness();
    let step = |i: usize| vec![tool_call(&format!("c{i}"), "write_file", json!({"path": "log.txt", "content": format!("{i}")})), done(StopReason::ToolUse)];
    let report = |t: &str| vec![text(t), done(StopReason::EndTurn)];
    let mut script: Vec<Vec<ChatEvent>> = (0..150).map(step).collect();
    script.push(report("All 150 done."));
    let chat = Arc::new(ScriptedChat::new(script));
    let opts = AgentOptions { auto_commit: false, ..Default::default() };
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone(), opts.clone());
    agent.user_message("do all of it");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(chat.requests.lock().unwrap().len(), 151);
    let m = last_agent_message(&h.env);
    assert!(m.text().contains("All 150 done.") && !m.text().contains("Stopped after"), "{}", m.text());
    assert!(m.parts.iter().all(|p| !matches!(p, Part::ToolResult { output, .. } if output.contains("[Malachite"))), "no notice while nobody waits");
    agent.stop().await;

    // The second message comes while the first is worked on, whose script would go on for ever.
    let mut h = harness();
    let mut script: Vec<Vec<ChatEvent>> = (0..67).map(step).collect();
    script.push(report("Got as far as 66."));
    script.push(report("Here is your answer."));
    let chat = Arc::new(ScriptedChat::new(script));
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone(), opts);
    agent.user_message("do all of it");
    agent.user_message("and what about this?");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let reqs = chat.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 69);
    let result = |r: &ChatRequest| match r.turns.last().and_then(|t| t.content.last()) {
        Some(Content::ToolResult { output, .. }) => output.clone(),
        other => panic!("{other:?}"),
    };
    assert!(result(&reqs[64]).contains("a new message waits for you and is your next turn. 3 more steps with tools are left"), "{}", result(&reqs[64]));
    assert!(result(&reqs[67]).contains("Your next answer is the last one of the turn"), "{}", result(&reqs[67]));
    assert!(last_agent_message(&h.env).text().contains("Here is your answer."));
    agent.stop().await;
}

/// A spawned agent reports with `finish_task`: in the last step of a turn it still runs (and nothing else does).
#[tokio::test]
async fn finish_task_still_runs_in_the_last_step() {
    let mut h = harness();
    h.env.put_file("a.txt", "a\n");
    let mut script: Vec<Vec<ChatEvent>> = (1..3).map(|i| vec![tool_call(&format!("c{i}"), "read_file", json!({"path": "a.txt"})), done(StopReason::ToolUse)]).collect();
    script.push(vec![
        tool_call("c3", "write_file", json!({"path": "b.txt", "content": "b"})),
        tool_call("c4", "finish_task", json!({"summary": "Read a.txt; it holds `a`. Not done: b.txt."})),
        done(StopReason::ToolUse),
    ]);
    let chat = Arc::new(ScriptedChat::new(script));
    let opts = AgentOptions { max_steps: 3, auto_commit: false, ..Default::default() };
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone(), opts);
    agent.user_message("look at a.txt");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(chat.requests.lock().unwrap().len(), 3);
    assert!(h.env.file("b.txt").is_none(), "only finish_task runs in the last step");
    let names: Vec<String> = messages_from_events(&h.env.events.lock().clone())
        .iter()
        .flat_map(|m| m.parts.iter().filter_map(|p| if let Part::ToolCall { name, .. } = p { Some(name.clone()) } else { None }))
        .collect();
    assert!(names.contains(&"finish_task".to_string()) && !names.contains(&"write_file".to_string()), "{names:?}");
    agent.stop().await;
}

#[tokio::test]
async fn auto_commit_after_turn() {
    let mut h = harness();
    h.env.put_file("README.md", "old\n");
    *h.env.committed.lock() = h.env.files.lock().clone();
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![tool_call("c1", "edit_file", json!({"path": "README.md", "old_string": "old", "new_string": "new"})), done(StopReason::ToolUse)],
        vec![tool_call("c2", "delete_file", json!({"path": "README.md"})), tool_call("c3", "write_file", json!({"path": "b.txt", "content": "b"})), done(StopReason::ToolUse)],
        vec![text("ok"), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat), h.env.clone());
    agent.user_message("Update the readme\nplease");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert!(h.env.file("README.md").is_none());
    let commits = h.env.commits.lock().clone();
    assert_eq!(commits.len(), 1);
    assert!(commits[0].message.starts_with("Update the readme\n"));
    let m = last_agent_message(&h.env);
    assert!(matches!(m.parts.iter().rev().find(|p| matches!(p, Part::Commit { .. })), Some(Part::Commit { files_changed: 2, .. })));
    agent.stop().await;
}

/// A turn the system began ("go on where you stopped") has no request to name the work after: the commit names the files.
#[tokio::test]
async fn an_auto_commit_is_not_named_after_a_notice() {
    let mut h = harness();
    let write = |id: &str, path: &str| tool_call(id, "write_file", json!({"path": path, "content": "x"}));
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![write("c1", "notes/a.md"), done(StopReason::ToolUse)],
        vec![text("ok"), done(StopReason::EndTurn)],
        vec![write("c2", "b.txt"), write("c3", "c.txt"), done(StopReason::ToolUse)],
        vec![text("ok"), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat), h.env.clone());
    for _ in 0..2 {
        agent.send(AgentCommand::UserMessage { text: "You are back after an interruption. Go on.".into(), author: Author::System, message: None });
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    }
    let named: Vec<String> = h.env.commits.lock().iter().map(|c| c.message.lines().next().unwrap().to_string()).collect();
    assert_eq!(named, ["Add notes/a.md", "Add b.txt and 1 more file"]);
    agent.stop().await;
}

/// A tool typed as a shell command is no program: the agent is told, the owner is not asked.
#[tokio::test]
async fn a_tool_typed_as_a_shell_command_is_named_as_a_tool() {
    let mut h = harness();
    for sig in ["vcs_status", "cd && vcs_status", "commit", "my_tool"] {
        h.env.decide(sig, PolicyDecision::Ask { reason: "unknown command".into(), signature: sig.into() });
    }
    let ctx = AgentCtx::from_info(&h.info);
    for cmd in ["vcs_status", "cd && vcs_status"] {
        let out = invoke_tool(&*h.env, &ctx, "bash", json!({"command": cmd})).await;
        assert!(out.is_error && out.output.contains("`vcs_status` is one of your tools, not a shell command"), "{}", out.output);
        assert!(h.perms.try_recv().is_err(), "nobody is asked");
    }
    // A program of that name may exist, and one with another name is asked about as before.
    for cmd in ["commit", "my_tool"] {
        let (env, ctx) = (h.env.clone(), ctx.clone());
        let call = tokio::spawn(async move { invoke_tool(&*env, &ctx, "bash", json!({"command": cmd})).await });
        let (req, reply) = tokio::time::timeout(std::time::Duration::from_secs(5), h.perms.recv()).await.unwrap().unwrap();
        assert_eq!(req.signature, cmd);
        reply.send(PermissionResolution::Denied { reason: None }).unwrap();
        assert!(call.await.unwrap().is_error);
    }
}

async fn permission_flow(allow: bool) {
    let mut h = harness();
    h.env.decide("cargo publish", PolicyDecision::Ask { reason: "publishes a crate".into(), signature: "cargo publish".into() });
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![tool_call("c1", "bash", json!({"command": "cargo publish"})), done(StopReason::ToolUse)],
        vec![text("finished"), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("publish it");

    let (req, reply) = tokio::time::timeout(std::time::Duration::from_secs(5), h.perms.recv()).await.unwrap().unwrap();
    assert_eq!(req.signature, "cargo publish");
    assert_eq!(req.agent, h.info.id);
    assert!(matches!(&req.subject, PermissionSubject::Command { command, .. } if command == "cargo publish"));
    assert_eq!(agent.info().state, AgentState::AwaitingPermission { request: req.id });
    // The pending prompt is visible in the streaming message.
    let m = last_agent_message(&h.env);
    assert!(m.parts.iter().any(|p| matches!(p, Part::Permission { request } if request.resolution == PermissionResolution::Pending)));

    let resolution = if allow {
        PermissionResolution::Allowed { scope: PermissionScope::Once }
    } else {
        PermissionResolution::Denied { reason: None }
    };
    reply.send(resolution.clone()).unwrap();
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let m = last_agent_message(&h.env);
    let perms: Vec<_> = m.parts.iter().filter_map(|p| match p { Part::Permission { request } => Some(request.clone()), _ => None }).collect();
    assert_eq!(perms.len(), 1, "permission part replaced in place");
    assert_eq!(perms[0].resolution, resolution);
    let result = m.parts.iter().find_map(|p| match p { Part::ToolResult { output, is_error, .. } => Some((output.clone(), *is_error)), _ => None }).unwrap();
    if allow {
        assert_eq!(h.env.exec_log.lock().clone(), vec!["cargo publish".to_string()]);
        assert!(!result.1 && result.0.contains("ran: cargo publish") && result.0.contains("[exit code 0]"), "{result:?}");
    } else {
        assert!(h.env.exec_log.lock().is_empty());
        assert!(result.1 && result.0.contains("denied"), "{result:?}");
    }
    agent.stop().await;
}

#[tokio::test]
async fn permission_ask_allow() { permission_flow(true).await; }

#[tokio::test]
async fn permission_ask_deny() { permission_flow(false).await; }

#[tokio::test]
async fn hard_locked_command_is_refused() {
    let mut h = harness();
    h.env.decide("rm", PolicyDecision::Deny { reason: "rm is hard-locked".into() });
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![tool_call("c1", "bash", json!({"command": "rm -rf src"})), done(StopReason::ToolUse)],
        vec![text("ok"), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("clean up");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert!(h.env.exec_log.lock().is_empty());
    let reqs = chat.requests.lock().unwrap().clone();
    let res = reqs[1].turns.last().unwrap();
    assert!(matches!(&res.content[0], Content::ToolResult { is_error: true, output, .. } if output.contains("delete_file")));
    agent.stop().await;
}

#[tokio::test]
async fn read_only_mode_asks_before_writing() {
    let mut h = harness();
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![tool_call("c1", "write_file", json!({"path": "x.txt", "content": "x"})), done(StopReason::ToolUse)],
        vec![text("ok"), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat), h.env.clone());
    agent.set_mode(PermissionMode::ReadOnly);
    agent.user_message("write x");
    let (req, reply) = tokio::time::timeout(std::time::Duration::from_secs(5), h.perms.recv()).await.unwrap().unwrap();
    assert!(matches!(&req.subject, PermissionSubject::Tool { name, .. } if name == "write_file"));
    reply.send(PermissionResolution::Denied { reason: Some("read only please".into()) }).unwrap();
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert!(h.env.file("x.txt").is_none());
    assert_eq!(agent.info().spec.permission_mode, PermissionMode::ReadOnly);
    agent.stop().await;
}

/// First call: streams one delta, then hangs forever. Later calls: echo.
struct HangingChat {
    inner: ScriptedChat,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl ChatBackend for HangingChat {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { self.inner.models().await }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            let first = futures::stream::iter(vec![Ok(ChatEvent::TextDelta { text: "partial answer".into() })]);
            Ok(first.chain(futures::stream::pending()).boxed())
        } else {
            self.inner.stream(req).await
        }
    }
}

#[tokio::test]
async fn cancel_mid_stream() {
    let mut h = harness();
    let chat = Arc::new(HangingChat { inner: ScriptedChat::echo(), calls: Default::default() });
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("long task");
    wait_event(&mut h.events, |e| matches!(e, Event::MessageDelta { delta: PartDelta::Text { .. }, .. })).await;
    let current = agent.current_message().expect("streaming message id");
    assert!(agent.cancel());
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Cancelled);
    let m = last_agent_message(&h.env);
    assert_eq!(m.id, current);
    assert_eq!(m.text(), "partial answer");

    // The agent keeps working afterwards and remembers the partial answer.
    agent.user_message("next");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(last_agent_message(&h.env).text(), "echo: next");
    let reqs = chat.inner.requests.lock().unwrap().clone();
    assert_eq!(reqs[0].turns, vec![Turn::user("long task"), Turn::assistant("partial answer"), Turn::user("next")]);
    agent.stop().await;
}

#[tokio::test]
async fn stop_during_permission_wait() {
    let mut h = harness();
    h.env.decide("make", PolicyDecision::Ask { reason: "unknown".into(), signature: "make".into() });
    let chat = Arc::new(ScriptedChat::new(vec![vec![tool_call("c1", "bash", json!({"command": "make deploy"})), done(StopReason::ToolUse)]]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat), h.env.clone());
    agent.user_message("deploy");
    let _pending = h.perms.recv().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), agent.stop()).await.expect("stop finishes");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Cancelled);
    assert!(h.env.exec_log.lock().is_empty());
}

/// The owner stops an agent that waits for a permission: the prompt is closed with a denial right after the cancel. The
/// cancel counts first, so its model is not asked what to do about the denial.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denial_after_a_cancel_asks_the_model_nothing() {
    for _ in 0..20 {
        let mut h = harness();
        h.env.decide("make", PolicyDecision::Ask { reason: "unknown".into(), signature: "make".into() });
        let chat = Arc::new(ScriptedChat::new(vec![vec![tool_call("c1", "bash", json!({"command": "make deploy"})), done(StopReason::ToolUse)], vec![done(StopReason::EndTurn)]]));
        let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
        agent.user_message("deploy");
        let (_, reply) = h.perms.recv().await.unwrap();
        assert!(agent.cancel());
        let _ = reply.send(PermissionResolution::Denied { reason: Some("stopped".into()) });
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Cancelled);
        assert_eq!(chat.requests.lock().unwrap().len(), 1);
        agent.stop().await;
    }
}

/// From the moment a message is handed over until its turn ends the agent never looks idle: whoever turns idle agents
/// off (the online cap, a workflow) would cut the turn. After it, it is at rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_with_a_message_never_looks_idle_before_its_turn_ends() {
    let mut h = harness();
    let agent = spawn_agent(h.info.clone(), Backend::Chat(Arc::new(ScriptedChat::echo())), h.env.clone());
    for i in 0..200 {
        assert!(agent.at_rest() && !agent.has_pending_input());
        let turn = agent.turn();
        agent.user_message(format!("message {i}"));
        let looks = {
            let agent = agent.clone();
            std::thread::spawn(move || {
                let mut n = 0u32;
                loop {
                    // The state first, as those who ask do.
                    let idle = agent.info().state == AgentState::Idle;
                    let pending = agent.has_pending_input();
                    // Its turn was the next one: over once the state reads idle with that turn counted.
                    if idle && !pending {
                        return (n, agent.turn());
                    }
                    n += 1;
                }
            })
        };
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
        assert_eq!(looks.join().unwrap().1, turn + 1, "it looked idle before its turn began");
        while !agent.at_rest() {
            tokio::task::yield_now().await;
        }
    }
    agent.stop().await;
}

#[tokio::test]
async fn compaction_trigger() {
    let mut h = harness();
    let chat = Arc::new(ScriptedChat::echo());
    let opts = AgentOptions { context_window: Some(8_000), repo_map_budget: Some(0), ..Default::default() };
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone(), opts);
    let big = "lorem ipsum dolor sit amet ".repeat(80); // ~2.1 KB ≈ 540 tokens
    for i in 0..6 {
        agent.user_message(format!("{i}: {big}"));
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    }
    let reqs = chat.requests.lock().unwrap().clone();
    let summaries: Vec<usize> = reqs.iter().enumerate().filter(|(_, r)| r.system == mlc_agent::prompt::COMPACTION_PROMPT).map(|(i, _)| i).collect();
    assert!(!summaries.is_empty(), "compaction should have run");
    let after = &reqs[summaries[0] + 1];
    assert!(matches!(&after.turns[0].content[0], Content::Text { text } if text.starts_with("[Summary of the earlier conversation")));
    let last = reqs.last().unwrap();
    assert!(last.turns.len() < 11, "transcript was compacted: {} turns", last.turns.len());
    let events = h.env.events.lock().clone();
    assert!(messages_from_events(&events).iter().any(|m| m.parts.iter().any(|p| matches!(p, Part::ContextInjected { summary, .. } if summary.starts_with("Compacted")))));
    agent.stop().await;
}

#[tokio::test]
async fn history_is_loaded_on_first_turn() {
    let mut h = harness();
    let room = h.info.room;
    let mk = |author, t: &str| Message {
        id: MessageId::new(),
        category: h.info.category,
        room,
        author,
        created_ms: 1,
        parts: vec![Part::Text { text: t.into() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    };
    let trigger = mk(Author::Human, "second question");
    h.env.messages.lock().extend([mk(Author::Human, "first question"), mk(Author::Agent(h.info.id), "first answer"), trigger.clone()]);
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.send(AgentCommand::UserMessage { text: "second question".into(), author: Author::Human, message: Some(trigger.id) });
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let reqs = chat.requests.lock().unwrap().clone();
    assert_eq!(reqs[0].turns, vec![Turn::user("first question"), Turn::assistant("first answer"), Turn::user("second question")]);
    agent.stop().await;
}

// ───────────────────────────── invoke_tool ──────────────────────────────────

#[tokio::test]
async fn invoke_tool_collaboration_and_index() {
    let h = harness();
    let ctx = AgentCtx::from_info(&h.info);
    let env: &dyn AgentEnv = &*h.env;

    let out = invoke_tool(env, &ctx, "list_channels", json!({})).await;
    assert!(!out.is_error);
    assert!(out.output.contains("#general (your room)") && out.output.contains("builder (you)"), "{}", out.output);
    assert!(out.output.contains("\"port parser\""));

    let out = invoke_tool(env, &ctx, "post_message", json!({"channel": "tasks", "thread": "port", "text": "parser API changed"})).await;
    assert!(!out.is_error, "{}", out.output);
    let out = invoke_tool(env, &ctx, "read_channel", json!({"channel": "#tasks", "thread": "port parser"})).await;
    assert!(out.output.contains("you: parser API changed"), "{}", out.output);
    let by_title = invoke_tool(env, &ctx, "read_channel", json!({"channel": "Port parser"})).await;
    assert!(by_title.output.contains("tasks / \"port parser\"") && by_title.output.contains("you: parser API changed"), "a post named as the channel: {}", by_title.output);
    let out = invoke_tool(env, &ctx, "read_channel", json!({"channel": "tasks"})).await;
    assert!(out.is_error && out.output.contains("forum"));
    let out = invoke_tool(env, &ctx, "read_channel", json!({"channel": "nope"})).await;
    assert!(out.is_error && out.output.contains("general"));

    let out = invoke_tool(env, &ctx, "search_symbols", json!({"query": "main"})).await;
    assert!(out.output.contains("src/main.rs:3  function  main"), "{}", out.output);
    let out = invoke_tool(env, &ctx, "grep", json!({"pattern": "main"})).await;
    assert!(out.output.contains("src/main.rs:1: fn main() {}"));
    let out = invoke_tool(env, &ctx, "outline", json!({"path": "src/main.rs"})).await;
    assert!(out.output.contains("fn main()"));
    let out = invoke_tool(env, &ctx, "repo_map", json!({})).await;
    assert!(out.output.contains("main.rs"));

    // File tools + VCS.
    h.env.put_file("src/lib.rs", "a\nb\nb\n");
    let out = invoke_tool(env, &ctx, "read_file", json!({"path": "src/lib.rs", "offset": 2})).await;
    assert_eq!(out.output, "     2\tb\n     3\tb\n");
    let out = invoke_tool(env, &ctx, "edit_file", json!({"path": "src/lib.rs", "old_string": "b", "new_string": "c"})).await;
    assert!(out.is_error && out.output.contains("2 times"));
    let out = invoke_tool(env, &ctx, "edit_file", json!({"path": "src/lib.rs", "old_string": "b", "new_string": "c", "replace_all": true})).await;
    assert!(!out.is_error, "{}", out.output);
    assert_eq!(h.env.file("src/lib.rs").as_deref(), Some("a\nc\nc\n"));
    let out = invoke_tool(env, &ctx, "list_dir", json!({})).await;
    assert_eq!(out.output, "src/\n");
    let out = invoke_tool(env, &ctx, "vcs_status", json!({})).await;
    assert!(out.output.contains("A src/lib.rs"), "{}", out.output);
    let out = invoke_tool(env, &ctx, "vcs_diff", json!({"path": "src/lib.rs"})).await;
    assert!(out.output.contains("src/lib.rs"));
    let out = invoke_tool(env, &ctx, "commit", json!({"message": "Add lib"})).await;
    assert!(out.output.starts_with("Committed"), "{}", out.output);
    let out = invoke_tool(env, &ctx, "commit", json!({"message": "again"})).await;
    assert!(out.output.contains("Nothing to commit"));
    let out = invoke_tool(env, &ctx, "delete_file", json!({"path": "../escape"})).await;
    assert!(out.is_error);
    let out = invoke_tool(env, &ctx, "frobnicate", json!({})).await;
    assert!(out.is_error && out.output.contains("unknown tool"));
}

// ───────────────────────────── external loop ─────────────────────────────────

struct FakeSession {
    sent: Arc<parking_lot::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl AgentSession for FakeSession {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        self.sent.lock().push(text);
        let evs = vec![
            AgentEvent::SessionStarted { session_id: "sess-1".into() },
            AgentEvent::ReasoningDelta { text: "hmm".into() },
            AgentEvent::ToolCall { call_id: "t1".into(), name: "Write".into(), input: json!({"file_path": "x"}) },
            AgentEvent::ToolResult { call_id: "t1".into(), output: "ok".into(), is_error: false },
            AgentEvent::TextDelta { text: "All done".into() },
            AgentEvent::Usage(Usage { input_tokens: 10, output_tokens: 2, cached_tokens: 0 }),
            AgentEvent::TurnDone { error: None },
        ];
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

struct FakeAgentBackend {
    cfgs: parking_lot::Mutex<Vec<AgentSessionConfig>>,
    sent: Arc<parking_lot::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl AgentBackend for FakeAgentBackend {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        self.cfgs.lock().push(cfg);
        Ok(Box::new(FakeSession { sent: self.sent.clone() }))
    }
}

#[tokio::test]
async fn external_agent_loop() {
    let mut h = harness();
    let backend = Arc::new(FakeAgentBackend { cfgs: Default::default(), sent: Default::default() });
    let agent = spawn_agent(h.info.clone(), Backend::Agent(backend.clone()), h.env.clone());
    // Simulate Claude Code writing a file (through its own tools) during the turn.
    h.env.put_file("x", "data");
    agent.user_message("write x");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let cfg = backend.cfgs.lock()[0].clone();
    assert_eq!(cfg.cwd, h.info.workdir);
    assert_eq!(cfg.agent_id, h.info.id.to_string());
    assert!(cfg.system_prompt_append.contains("mcp__malachite__delete_file"));
    assert!(cfg.system_prompt_append.contains("You build things."));
    let sent = backend.sent.lock().clone();
    assert!(sent[0].contains("<malachite-context>") && sent[0].ends_with("write x"));
    assert_eq!(h.env.saved_session.lock().as_deref(), Some("sess-1"));

    let m = last_agent_message(&h.env);
    assert_eq!(m.text(), "All done");
    assert!(m.parts.iter().any(|p| matches!(p, Part::ToolCall { name, .. } if name == "Write")));
    assert!(m.parts.iter().any(|p| matches!(p, Part::Commit { .. })), "auto-commit after TurnDone");
    assert_eq!(h.env.commits.lock().len(), 1);

    // Second turn reuses the session and does not re-inject the map.
    agent.user_message("again");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(backend.cfgs.lock().len(), 1);
    assert_eq!(backend.sent.lock()[1], "again");
    agent.stop().await;
}

#[test]
fn external_tool_subset() {
    let defs = tool_defs(true);
    let names: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
    assert!(names.contains(&"delete_file".to_string()) && names.contains(&"read_channel".to_string()));
    assert!(!names.contains(&"bash".to_string()) && !names.contains(&"write_file".to_string()));
    // `read_file` reaches what Claude Code's own Read cannot open (attachment handles, audio); it says so.
    let read = defs.iter().find(|d| d.name == "read_file").expect("read_file over MCP");
    assert!(read.description.contains("attachment:att_") && read.description.contains("use your own Read"), "{}", read.description);
    assert_eq!(read.input_schema, tool_defs(false).into_iter().find(|d| d.name == "read_file").unwrap().input_schema);
}

// ───────────────────────────── stage_ui_build ────────────────────────────────

#[tokio::test]
async fn stage_ui_build_tool_defaults_to_unsupported() {
    let h = harness();
    let ctx = AgentCtx::from_info(&h.info);
    let env: &dyn AgentEnv = &*h.env;
    assert!(tool_defs(false).iter().any(|d| d.name == "stage_ui_build"));
    assert!(tool_defs(true).iter().any(|d| d.name == "stage_ui_build"));
    assert!(ALL_TOOLS.contains(&"stage_ui_build") && EXTERNAL_TOOLS.contains(&"stage_ui_build"));
    // An env without a sub-zero connection keeps compiling (default method) and says so.
    let out = invoke_tool(env, &ctx, "stage_ui_build", json!({"binary": "target/debug/malachite-ui"})).await;
    assert!(out.is_error && out.output.contains("not supported"), "{}", out.output);
}
