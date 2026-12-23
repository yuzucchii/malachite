//! MockSource protocol behaviour (async, no gpui).

use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use mlc_protocol::*;
use mlc_ui_state::*;
use std::time::Duration;

fn fast(permission_every: u32, seed_demo: bool) -> MockSource {
    MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo, permission_every })
}

async fn call(src: &MockSource, req: Request) -> Response {
    src.call(req).await.expect("request failed")
}

/// Collect events until `stop` matches (inclusive). Panics after 10s.
async fn until(rx: &mut UnboundedReceiver<SourceEvent>, mut stop: impl FnMut(&Event) -> bool) -> Vec<Event> {
    let mut out = Vec::new();
    let fut = async {
        while let Some(ev) = rx.next().await {
            if let SourceEvent::Event(ev) = ev {
                let done = stop(&ev);
                out.push(ev);
                if done {
                    return;
                }
            }
        }
        panic!("event stream ended");
    };
    tokio::time::timeout(Duration::from_secs(10), fut).await.expect("timed out waiting for event");
    out
}

async fn setup_agent(src: &MockSource) -> (CategoryId, AgentInfo) {
    let Response::Category(cat) = call(src, Request::CreateCategory { name: "proj".into(), root: "/tmp/proj".into() }).await else { panic!() };
    let spec = AgentSpec {
        name: "Test Bot".into(),
        provider: ProviderId::Custom("mock".into()),
        model: "echo".into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) = call(src, Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await
    else {
        panic!()
    };
    (cat.id, agent)
}

fn is_agent_finish(ev: &Event, agent_room: Room) -> bool {
    matches!(ev, Event::MessageFinished { room, .. } if *room == agent_room)
}

#[tokio::test]
async fn seeded_demo_data_and_history_paging() {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, ..Default::default() });
    let Response::Categories(cats) = call(&src, Request::ListCategories).await else { panic!() };
    assert_eq!(cats.len(), 2);
    let Response::Channels(chans) = call(&src, Request::ListChannels { category: cats[0].id }).await else { panic!() };
    assert!(chans.iter().any(|c| c.kind == ChannelKind::Forum));
    let general = chans.iter().find(|c| c.name == "general").unwrap();
    let room = Room::channel(general.id);

    let Response::Messages(page1) = call(&src, Request::History { room, before: None, limit: 20 }).await else { panic!() };
    assert_eq!(page1.len(), 20);
    let Response::Messages(page2) = call(&src, Request::History { room, before: Some(page1[0].id), limit: 20 }).await else { panic!() };
    assert_eq!(page2.len(), 20);
    assert!(page2.iter().all(|m| !page1.iter().any(|x| x.id == m.id)));
    assert!(page2.last().unwrap().created_ms <= page1[0].created_ms);

    let Response::Agents(agents) = call(&src, Request::ListAgents { category: None }).await else { panic!() };
    assert!(agents.len() >= 4);
    let Response::Permissions(perms) = call(&src, Request::ListPermissions { category: None }).await else { panic!() };
    assert_eq!(perms.len(), 1, "one seeded pending permission");
    // Resolving the seeded request unblocks its agent.
    let mut rx = src.events();
    call(&src, Request::ResolvePermission { id: perms[0].id, allow: true, scope: PermissionScope::Once, reason: None }).await;
    let evs = until(&mut rx, |e| matches!(e, Event::AgentUpserted(a) if a.state == AgentState::Idle)).await;
    assert!(evs.iter().any(|e| matches!(e, Event::PermissionResolved(p) if p.id == perms[0].id)));
    assert!(evs.iter().any(|e| matches!(e, Event::MessageDelta { delta: PartDelta::Replace { .. }, .. })));
    let Response::Permissions(perms) = call(&src, Request::ListPermissions { category: None }).await else { panic!() };
    assert!(perms.is_empty());
    // Second resolve fails.
    assert!(src.call(Request::ResolvePermission { id: PermissionId::new(), allow: true, scope: PermissionScope::Once, reason: None }).await.is_err());

    let Response::Symbols(hits) = call(&src, Request::SearchSymbols { category: cats[0].id, query: "store".into(), limit: 5 }).await else { panic!() };
    assert_eq!(hits[0].name, "Store");
    let Response::Log(log) = call(&src, Request::Log { category: cats[0].id, branch: None, limit: 10 }).await else { panic!() };
    assert!(!log.is_empty());
    let Response::Diff(diff) = call(&src, Request::Diff { category: cats[0].id, changeset: log[0].id }).await else { panic!() };
    assert!(!diff.is_empty());
}

#[tokio::test]
async fn first_event_is_connection_state() {
    let src = fast(3, false);
    let mut rx = src.events();
    assert_eq!(rx.next().await, Some(SourceEvent::Connection(ConnectionState::Connected)));
}

#[tokio::test]
async fn agent_streams_a_full_turn() {
    let src = fast(3, false);
    let mut rx = src.events();
    let (_cat, agent) = setup_agent(&src).await;
    assert!(agent.branch.starts_with("agent/test-bot-"));
    let Response::Message(human) = call(&src, Request::SendMessage { room: agent.room, text: "please refactor the parser".into() }).await else { panic!() };
    assert_eq!(human.author, Author::Human);

    let evs = until(&mut rx, |e| is_agent_finish(e, agent.room)).await;

    // Rebuild the streamed message from events the way the UI does.
    let mut msg = evs
        .iter()
        .find_map(|e| match e {
            Event::MessageCreated(m) if m.author == Author::Agent(agent.id) => Some(m.clone()),
            _ => None,
        })
        .expect("agent message created");
    assert_eq!(msg.status, MessageStatus::Streaming);
    let mut reasoning_deltas = 0;
    let mut text_deltas = 0;
    for e in &evs {
        match e {
            Event::MessageDelta { id, delta, .. } if *id == msg.id => {
                match delta {
                    PartDelta::Reasoning { .. } => reasoning_deltas += 1,
                    PartDelta::Text { .. } => text_deltas += 1,
                    _ => {}
                }
                msg.apply(delta);
            }
            Event::MessageFinished { id, status, .. } if *id == msg.id => msg.status = status.clone(),
            _ => {}
        }
    }
    assert!(reasoning_deltas > 5, "reasoning streamed word by word");
    assert!(text_deltas > 10, "text streamed word by word");
    assert_eq!(msg.status, MessageStatus::Complete);
    let kinds: Vec<&'static str> = msg
        .parts
        .iter()
        .map(|p| match p {
            Part::Text { .. } => "text",
            Part::Reasoning { .. } => "reasoning",
            Part::ToolCall { .. } => "tool_call",
            Part::ToolResult { .. } => "tool_result",
            Part::ContextInjected { .. } => "context",
            Part::Commit { .. } => "commit",
            Part::Permission { .. } => "permission",
            Part::Usage { .. } => "usage",
            Part::Attachment { .. } => "attachment",
            Part::Decision { .. } => "decision",
            Part::FilesSent { .. } => "files_sent",
        })
        .collect();
    assert_eq!(kinds, ["context", "reasoning", "tool_call", "tool_result", "text", "commit", "usage"]);
    assert!(msg.text().contains("refactor"));
    assert!(evs.iter().any(|e| matches!(e, Event::Committed { changeset, .. } if changeset.branch == agent.branch)));
    assert!(evs.iter().any(|e| matches!(e, Event::AgentUpserted(a) if matches!(a.state, AgentState::RunningTool { .. }))));

    // The history matches what the events produced, minus the reasoning
    // (streamed, never persisted).
    let Response::Messages(hist) = call(&src, Request::History { room: agent.room, before: None, limit: 50 }).await else { panic!() };
    assert_eq!(hist.len(), 2);
    msg.parts.retain(|p| !matches!(p, Part::Reasoning { .. }));
    assert_eq!(hist[1], msg);

    // Agent is idle again with token usage.
    let Response::Agents(agents) = call(&src, Request::ListAgents { category: Some(agent.category) }).await else { panic!() };
    assert_eq!(agents[0].state, AgentState::Idle);
    assert!(agents[0].input_tokens > 0);
}

#[tokio::test]
async fn every_third_turn_awaits_permission() {
    let src = fast(3, false);
    let mut rx = src.events();
    let (_cat, agent) = setup_agent(&src).await;
    for i in 0..2 {
        call(&src, Request::SendMessage { room: agent.room, text: format!("turn {i}") }).await;
        let evs = until(&mut rx, |e| is_agent_finish(e, agent.room)).await;
        assert!(!evs.iter().any(|e| matches!(e, Event::PermissionRequested(_))));
    }
    call(&src, Request::SendMessage { room: agent.room, text: "run the tests".into() }).await;
    let evs = until(&mut rx, |e| matches!(e, Event::AgentUpserted(a) if matches!(a.state, AgentState::AwaitingPermission { .. }))).await;
    let req = evs
        .iter()
        .find_map(|e| match e {
            Event::PermissionRequested(p) => Some(p.clone()),
            _ => None,
        })
        .expect("permission requested");
    assert_eq!(req.resolution, PermissionResolution::Pending);
    assert!(matches!(req.subject, PermissionSubject::Command { .. }));
    let Response::Permissions(p) = call(&src, Request::ListPermissions { category: None }).await else { panic!() };
    assert_eq!(p.len(), 1);

    // Nothing more happens until resolved.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let Response::Agents(a) = call(&src, Request::ListAgents { category: None }).await else { panic!() };
    assert_eq!(a[0].state, AgentState::AwaitingPermission { request: req.id });

    call(&src, Request::ResolvePermission { id: req.id, allow: true, scope: PermissionScope::Agent, reason: None }).await;
    let evs = until(&mut rx, |e| is_agent_finish(e, agent.room)).await;
    assert!(evs.iter().any(|e| matches!(e, Event::PermissionResolved(p) if p.id == req.id && p.resolution == PermissionResolution::Allowed { scope: PermissionScope::Agent })));
    assert!(evs.iter().any(|e| matches!(e, Event::MessageDelta { delta: PartDelta::Push { part: Part::ToolCall { name, .. } }, .. } if name == "bash")));
    assert!(evs.iter().any(|e| matches!(e, Event::MessageFinished { status: MessageStatus::Complete, .. })));

    let Response::Messages(hist) = call(&src, Request::History { room: agent.room, before: None, limit: 50 }).await else { panic!() };
    let last = hist.last().unwrap();
    let perm_part = last.parts.iter().find_map(|p| match p {
        Part::Permission { request } => Some(request.clone()),
        _ => None,
    });
    assert_eq!(perm_part.unwrap().resolution, PermissionResolution::Allowed { scope: PermissionScope::Agent });
}

#[tokio::test]
async fn cancel_while_awaiting_permission() {
    let src = fast(1, false);
    let mut rx = src.events();
    let (_cat, agent) = setup_agent(&src).await;
    call(&src, Request::SendMessage { room: agent.room, text: "go".into() }).await;
    let evs = until(&mut rx, |e| matches!(e, Event::PermissionRequested(_))).await;
    let msg_id = evs
        .iter()
        .find_map(|e| match e {
            Event::MessageCreated(m) if m.author == Author::Agent(agent.id) => Some(m.id),
            _ => None,
        })
        .unwrap();
    call(&src, Request::CancelMessage { id: msg_id }).await;
    let evs = until(&mut rx, |e| is_agent_finish(e, agent.room)).await;
    assert!(evs.iter().any(|e| matches!(e, Event::PermissionResolved(p) if matches!(p.resolution, PermissionResolution::Denied { .. }))));
    assert!(matches!(evs.last(), Some(Event::MessageFinished { status: MessageStatus::Cancelled, .. })));
    let Response::Permissions(p) = call(&src, Request::ListPermissions { category: None }).await else { panic!() };
    assert!(p.is_empty());
}

#[tokio::test]
async fn deny_permission_skips_tool() {
    let src = fast(1, false);
    let mut rx = src.events();
    let (_cat, agent) = setup_agent(&src).await;
    call(&src, Request::SendMessage { room: agent.room, text: "go".into() }).await;
    let evs = until(&mut rx, |e| matches!(e, Event::PermissionRequested(_))).await;
    let Some(Event::PermissionRequested(req)) = evs.last().cloned() else { panic!() };
    call(&src, Request::ResolvePermission { id: req.id, allow: false, scope: PermissionScope::Once, reason: Some("no".into()) }).await;
    let evs = until(&mut rx, |e| is_agent_finish(e, agent.room)).await;
    assert!(!evs.iter().any(|e| matches!(e, Event::MessageDelta { delta: PartDelta::Push { part: Part::ToolCall { name, .. } }, .. } if name == "bash")));
    assert!(matches!(evs.last(), Some(Event::MessageFinished { status: MessageStatus::Complete, .. })));
}

#[tokio::test]
async fn stopped_agent_does_not_reply() {
    let src = fast(3, false);
    let mut rx = src.events();
    let (_cat, agent) = setup_agent(&src).await;
    call(&src, Request::StopAgent { id: agent.id }).await;
    until(&mut rx, |e| matches!(e, Event::AgentUpserted(a) if a.state == AgentState::Stopped)).await;
    call(&src, Request::SendMessage { room: agent.room, text: "hello?".into() }).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let Response::Messages(hist) = call(&src, Request::History { room: agent.room, before: None, limit: 50 }).await else { panic!() };
    assert_eq!(hist.len(), 1);
}

#[tokio::test]
async fn structure_crud_and_cascade() {
    let src = fast(3, false);
    let mut rx = src.events();
    let Response::Category(cat) = call(&src, Request::CreateCategory { name: "p".into(), root: "/tmp/p".into() }).await else { panic!() };
    let Response::Channel(forum) =
        call(&src, Request::CreateChannel { category: cat.id, name: "tasks".into(), kind: ChannelKind::Forum, topic: None }).await
    else {
        panic!()
    };
    let Response::Thread(th) = call(&src, Request::CreateThread { forum: forum.id, title: "Do it".into(), tags: vec![] }).await else { panic!() };
    let Response::Threads(ts) = call(&src, Request::ListThreads { forum: forum.id }).await else { panic!() };
    assert_eq!(ts, vec![th.clone()]);
    // Threads cannot be created in text channels.
    let Response::Channel(text) =
        call(&src, Request::CreateChannel { category: cat.id, name: "general".into(), kind: ChannelKind::Text, topic: None }).await
    else {
        panic!()
    };
    assert!(src.call(Request::CreateThread { forum: text.id, title: "x".into(), tags: vec![] }).await.is_err());
    call(&src, Request::RenameChannel { id: text.id, name: "chat".into() }).await;
    // Spawn into a new forum thread.
    let spec = AgentSpec {
        name: "F".into(),
        provider: ProviderId::Custom("mock".into()),
        model: "echo".into(),
        system_prompt: None,
        permission_mode: PermissionMode::ReadOnly,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(a) = call(
        &src,
        Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewForumThread { forum: forum.id, title: "Agent task".into() }, initial_prompt: Some("start".into()) },
    )
    .await
    else {
        panic!()
    };
    assert_eq!(a.room.channel, forum.id);
    assert!(a.room.thread.is_some());
    let evs = until(&mut rx, |e| is_agent_finish(e, a.room)).await;
    assert!(evs.iter().any(|e| matches!(e, Event::ChannelUpserted(c) if c.name == "chat")));

    call(&src, Request::SetPermissionMode { agent: a.id, mode: PermissionMode::FullAuto }).await;
    call(&src, Request::DeleteCategory { id: cat.id }).await;
    let evs = until(&mut rx, |e| matches!(e, Event::CategoryDeleted { .. })).await;
    assert!(evs.iter().any(|e| matches!(e, Event::AgentUpserted(x) if x.spec.permission_mode == PermissionMode::FullAuto)));
    let Response::Categories(cats) = call(&src, Request::ListCategories).await else { panic!() };
    assert!(cats.is_empty());
    let Response::Agents(agents) = call(&src, Request::ListAgents { category: None }).await else { panic!() };
    assert!(agents.is_empty());
    assert!(src.call(Request::ListThreads { forum: forum.id }).await.is_ok());
}

#[tokio::test]
async fn auth_settings_and_policy() {
    let src = fast(3, true);
    let mut rx = src.events();
    let Response::AuthUrl { url } = call(&src, Request::Login { provider: ProviderId::OpenAi }).await else { panic!() };
    assert!(url.starts_with("https://"));
    let evs = until(&mut rx, |e| matches!(e, Event::AuthChanged(_))).await;
    assert!(matches!(evs.last(), Some(Event::AuthChanged(AuthStatus { provider: ProviderId::OpenAi, state: AuthState::SignedIn { .. } }))));
    call(&src, Request::SetSetting { key: "ui.layout".into(), value: serde_json::json!({"a": 1}) }).await;
    assert_eq!(call(&src, Request::GetSetting { key: "ui.layout".into() }).await, Response::Setting(Some(serde_json::json!({"a": 1}))));
    let cat = CategoryId::new();
    assert!(matches!(call(&src, Request::CheckCommand { category: cat, command: "rm -rf /".into() }).await, Response::Decision(PolicyDecision::Deny { .. })));
    assert!(matches!(call(&src, Request::CheckCommand { category: cat, command: "cargo test".into() }).await, Response::Decision(PolicyDecision::Allow)));
    assert!(matches!(call(&src, Request::CheckCommand { category: cat, command: "docker run x".into() }).await, Response::Decision(PolicyDecision::Ask { .. })));
    let Response::Models(m) = call(&src, Request::ListModels { provider: Some(ProviderId::Xai) }).await else { panic!() };
    assert!(m.iter().all(|m| m.provider == ProviderId::Xai) && !m.is_empty());
}

// ───────────────────────────── fake sub-zero ─────────────────────────────

mod subzero_mock {
    use super::*;
    use mlc_protocol::subzero::*;

    async fn sz(src: &MockSource, request: SzRequest) -> SzResponse {
        match src.call(Request::Subzero { request }).await.expect("sub-zero request failed") {
            Response::Subzero(r) => r,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn procs(src: &MockSource) -> Vec<ProcInfo> {
        let SzResponse::Procs(p) = sz(src, SzRequest::ListProcs { owner: None }).await else { panic!() };
        p
    }

    #[tokio::test]
    async fn seeded_processes_budget_daemons_builds() {
        let src = fast(0, true);
        let ps = procs(&src).await;
        let Response::Agents(agents) = call(&src, Request::ListAgents { category: None }).await else { panic!() };
        for a in &agents {
            let mine: Vec<&ProcInfo> = ps.iter().filter(|p| p.owner == ProcOwner::Agent(a.id)).collect();
            assert!(mine.iter().any(|p| p.lifetime == LifetimeKind::Lease), "{} has a backend lease", a.spec.name);
            assert!(mine.iter().any(|p| p.lifetime == LifetimeKind::Bounded), "{} has a bounded tool call", a.spec.name);
        }
        assert!(ps.iter().any(|p| p.lifetime == LifetimeKind::Unbounded && p.signature == "vite dev"));
        assert!(ps.iter().any(|p| p.state == ProcState::Overdue && p.signature == "cargo test"));
        assert!(ps.iter().any(|p| p.owner == ProcOwner::Daemon("mlcd".into())));

        let SzResponse::Budget(b) = sz(&src, SzRequest::Budget).await else { panic!() };
        assert_eq!(b.hardware.cores, 10);
        assert_eq!(b.budget.cpu_cores, 10.0);
        assert_eq!(b.budget.mem_bytes, 12 << 30, "16 GiB - 4 GiB headroom");
        assert_eq!(b.budget.gpu_mem_bytes, 12 << 30);
        assert!(b.cpu_cores > 0.0 && b.mem_bytes > 0);

        let SzResponse::Daemons(d) = sz(&src, SzRequest::ListDaemons).await else { panic!() };
        let mlcd = d.iter().find(|d| d.name == "mlcd").unwrap();
        assert!(mlcd.enabled && mlcd.running.is_some());

        let SzResponse::UiBuilds(builds) = sz(&src, SzRequest::ListUiBuilds).await else { panic!() };
        assert!(builds.iter().any(|b| b.status == UiBuildStatus::Candidate && !b.current));
        assert_eq!(builds.iter().filter(|b| b.current).count(), 1);
    }

    #[tokio::test]
    async fn actions_emit_events() {
        let src = fast(0, true);
        let mut rx = src.events();
        let ps = procs(&src).await;
        let overdue = ps.iter().find(|p| p.state == ProcState::Overdue).unwrap().clone();
        let vite = ps.iter().find(|p| p.lifetime == LifetimeKind::Unbounded).unwrap().clone();

        // Extend: back to running with a later deadline.
        let SzResponse::Proc(p) = sz(&src, SzRequest::Extend { key: overdue.key, by_ms: Some(600_000) }).await else { panic!() };
        assert_eq!(p.state, ProcState::Running);
        assert!(p.deadline_ms.unwrap() >= now_ms() + 590_000);
        until(&mut rx, |e| matches!(e, Event::Subzero(SzEvent::ProcUpdated(x)) if x.key == overdue.key)).await;

        // Promote, then kill.
        let SzResponse::Daemon(d) = sz(&src, SzRequest::PromoteToDaemon { key: vite.key, name: "vite-dev".into() }).await else { panic!() };
        assert!(!d.enabled, "promoted daemons are not enabled");
        until(&mut rx, |e| matches!(e, Event::Subzero(SzEvent::DaemonChanged(x)) if x.name == "vite-dev")).await;
        assert!(src.call(Request::Subzero { request: SzRequest::PromoteToDaemon { key: vite.key, name: "vite-dev".into() } }).await.is_err());
        assert!(src.call(Request::Subzero { request: SzRequest::PromoteToDaemon { key: vite.key, name: "bad name".into() } }).await.is_err());

        assert_eq!(sz(&src, SzRequest::Kill { key: vite.key }).await, SzResponse::Ok);
        let evs = until(&mut rx, |e| matches!(e, Event::Subzero(SzEvent::BudgetUpdated(_)))).await;
        assert!(evs.iter().any(|e| matches!(e, Event::Subzero(SzEvent::ProcExited { key, .. }) if *key == vite.key)));
        assert!(!procs(&src).await.iter().any(|p| p.key == vite.key));
        assert!(src.call(Request::Subzero { request: SzRequest::Kill { key: vite.key } }).await.is_err());

        // Daemons: enable starts a process, restart replaces it, disable stops it.
        let SzResponse::Daemon(d) = sz(&src, SzRequest::EnableDaemon { name: "vite-dev".into() }).await else { panic!() };
        let first = d.running.expect("running after enable");
        let SzResponse::Daemon(d) = sz(&src, SzRequest::RestartDaemon { name: "vite-dev".into() }).await else { panic!() };
        assert_eq!(d.restarts, 1);
        assert_ne!(d.running, Some(first));
        let SzResponse::Daemon(d) = sz(&src, SzRequest::DisableDaemon { name: "vite-dev".into() }).await else { panic!() };
        assert!(!d.enabled && d.running.is_none());
        assert!(!procs(&src).await.iter().any(|p| p.owner == ProcOwner::Daemon("vite-dev".into())));

        // UI builds: apply the candidate, then roll back.
        let SzResponse::UiBuilds(builds) = sz(&src, SzRequest::ListUiBuilds).await else { panic!() };
        let cand = builds.iter().find(|b| b.status == UiBuildStatus::Candidate).unwrap().id.clone();
        let SzResponse::UiBuild(b) = sz(&src, SzRequest::ApplyUiBuild { id: cand.clone() }).await else { panic!() };
        assert!(b.current);
        until(&mut rx, |e| matches!(e, Event::Subzero(SzEvent::UiBuildChanged(x)) if x.id == cand && x.current)).await;
        assert_eq!(sz(&src, SzRequest::RollbackUi).await, SzResponse::Ok);
        let evs = until(&mut rx, |e| matches!(e, Event::Subzero(SzEvent::UiRolledBack { .. }))).await;
        assert!(matches!(evs.last(), Some(Event::Subzero(SzEvent::UiRolledBack { from, .. })) if *from == cand));

        // Stopping an agent releases its processes.
        let Response::Agents(agents) = call(&src, Request::ListAgents { category: None }).await else { panic!() };
        let a = agents[0].id;
        call(&src, Request::StopAgent { id: a }).await;
        assert!(!procs(&src).await.iter().any(|p| p.owner == ProcOwner::Agent(a)));
    }
}

#[tokio::test]
async fn undo_and_branch_recovery() {
    let src = fast(3, false);
    let (cat, agent) = setup_agent(&src).await;
    // Only the import on main: nothing to undo.
    let e = src.call(Request::VcsUndo { category: cat, branch: None }).await.unwrap_err();
    assert!(e.contains("nothing more to undo on main"), "{e}");
    let Response::Log(before) = call(&src, Request::Log { category: cat, branch: Some("main".into()), limit: 10 }).await else { panic!() };
    call(&src, Request::Merge { category: cat, branch: agent.branch.clone(), into: None }).await;
    let Response::Undone { head } = call(&src, Request::VcsUndo { category: cat, branch: Some("main".into()) }).await else { panic!() };
    assert_eq!(head.id, before[0].id);
    let Response::Branches(branches) = call(&src, Request::Branches { category: cat }).await else { panic!() };
    assert_eq!(branches.iter().find(|b| b.name == "main").unwrap().head, before[0].id);
    assert!(src.call(Request::VcsUndo { category: cat, branch: Some("nope".into()) }).await.unwrap_err().contains("no such branch"));

    let Response::DeletedBranches(deleted) = call(&src, Request::DeletedBranches { category: cat }).await else { panic!() };
    assert!(deleted.is_empty());
    let e = src.call(Request::RecoverBranch { category: cat, name: "gone".into() }).await.unwrap_err();
    assert!(e.contains("gone can no longer be recovered"), "{e}");
    let e = src.call(Request::RecoverBranch { category: cat, name: "main".into() }).await.unwrap_err();
    assert!(e.contains("already exists"), "{e}");
}

// ───────────────────────────── C3: schedules ─────────────────────────────

#[tokio::test]
async fn mock_schedules_add_list_pause_resume_remove() {
    use mlc_protocol::schedule::*;
    use mlc_protocol::subzero::*;
    let src = fast(3, false);
    let mut rx = src.events();
    let sz = |request: SzRequest| src.call(Request::Subzero { request });
    let new = NewSchedule { cron: "0  9 * * 1-5".into(), command: "cargo test".into(), target: ScheduleTarget::None, label: "tests".into(), once_at_ms: None, when_text: None };
    let Ok(Response::Subzero(SzResponse::Schedule(s))) = sz(SzRequest::ScheduleAdd { schedule: new.clone() }).await else { panic!() };
    assert_eq!((s.id, s.cron.as_str(), s.enabled), (ScheduleId(1), "0 9 * * 1-5", true));
    assert!(s.next_run_ms.is_some_and(|n| n > now_ms()));
    until(&mut rx, |e| matches!(e, Event::Subzero(SzEvent::ScheduleChanged(x)) if x.id == s.id)).await;
    let e = sz(SzRequest::ScheduleAdd { schedule: new.clone() }).await.unwrap_err();
    assert!(e.contains("already runs this command"), "{e}");
    let e = sz(SzRequest::ScheduleAdd { schedule: NewSchedule { cron: "0 25 * * *".into(), ..new.clone() } }).await.unwrap_err();
    assert!(e.contains("invalid schedule"), "{e}");
    let Ok(Response::Subzero(SzResponse::Schedule(p))) = sz(SzRequest::SchedulePause { id: s.id }).await else { panic!() };
    assert!(!p.enabled && p.next_run_ms.is_none());
    let Ok(Response::Subzero(SzResponse::Schedule(r))) = sz(SzRequest::ScheduleResume { id: s.id }).await else { panic!() };
    assert!(r.enabled && r.next_run_ms.is_some());
    let Ok(Response::Subzero(SzResponse::Schedules(list))) = sz(SzRequest::ScheduleList).await else { panic!() };
    assert_eq!(list, vec![r]);
    assert!(matches!(sz(SzRequest::ScheduleRemove { id: s.id }).await, Ok(Response::Subzero(SzResponse::Ok))));
    until(&mut rx, |e| matches!(e, Event::Subzero(SzEvent::ScheduleRemoved { id }) if *id == s.id)).await;
    assert!(sz(SzRequest::ScheduleRemove { id: s.id }).await.unwrap_err().contains("schedule 1 not found"));
}
