//! Agentic UI in the view-model (docs/specs/agentic-ui.md): `@` autocomplete
//! order, `/` suggestions, slash commands → requests → inline replies,
//! mention outcomes, the mock's lifecycle and attachment handling, and the
//! AppStore actions on gpui's TestAppContext.

use gpui::TestAppContext;
use mlc_protocol::attachment::{AttachmentKind, AttachmentSource, MAX_BYTES_SETTING};
use mlc_protocol::lifecycle::MAX_ONLINE_SETTING;
use mlc_protocol::slash::{self, SlashCommand};
use mlc_protocol::watch;
use mlc_protocol::*;
use mlc_ui_state::agentic::*;
use mlc_ui_state::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

// ───────────────────────────── pure helpers ─────────────────────────────

fn agent(category: CategoryId, name: &str, state: AgentState, created_ms: u64) -> AgentInfo {
    AgentInfo {
        id: AgentId::new(),
        category,
        room: Room::channel(ChannelId::new()),
        spec: AgentSpec {
            name: name.into(),
            provider: ProviderId::Custom("mock".into()),
            model: "echo".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state,
        branch: "agent/x".into(),
        workdir: PathBuf::from("/tmp/w"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms,
        meta: Default::default(),
    }
}

fn handles(v: &[MentionCandidate]) -> Vec<&str> { v.iter().map(|c| c.handle.as_str()).collect() }

#[test]
fn autocomplete_lists_online_first_and_always_offers_the_chordinator() {
    let mut s = StoreState::new();
    let cat = CategoryId::new();
    let other = CategoryId::new();
    for a in [
        agent(cat, "Zed", AgentState::Idle, 1),
        agent(cat, "Bolt", AgentState::Thinking, 2),
        agent(cat, "Atlas", AgentState::Stopped, 3),
        agent(cat, "Fix Flaky", AgentState::Failed { error: "429".into() }, 4),
        agent(cat, "Quill", AgentState::AwaitingPermission { request: PermissionId::new() }, 5),
        // A stopped namesake of a live agent is listed once, with the live state.
        agent(cat, "zed", AgentState::Stopped, 0),
        agent(other, "Elsewhere", AgentState::Idle, 6),
    ] {
        s.upsert_agent(a);
    }
    let all = s.mention_candidates(cat, "");
    assert_eq!(handles(&all), ["chordinator", "bolt", "quill", "zed", "fix-flaky", "atlas"]);
    assert!(all[0].builtin && all[0].agent.is_none() && all[0].is_online(), "synthetic Chordinator before the store knows it");
    assert!(all.iter().take(4).all(MentionCandidate::is_online) && !all.iter().skip(4).any(MentionCandidate::is_online));
    assert_eq!(all.iter().find(|c| c.handle == "zed").unwrap().lifecycle, Lifecycle::OnlineIdle);

    // Filtering: prefix before word start before substring before subsequence; still online first.
    assert_eq!(handles(&s.mention_candidates(cat, "fl")), ["fix-flaky"]);
    assert_eq!(handles(&s.mention_candidates(cat, "a")), ["chordinator", "atlas", "fix-flaky"]);
    assert_eq!(handles(&s.mention_candidates(cat, "ch")), ["chordinator"]);
    assert_eq!(handles(&s.mention_candidates(cat, "AT")), ["chordinator", "atlas"]);
    assert!(s.mention_candidates(cat, "nobody").is_empty());

    // A real Chordinator replaces the synthetic one (and keeps its place).
    let ch = agent(cat, "chordinator", AgentState::Thinking, 9);
    let ch_id = ch.id;
    s.upsert_agent(ch);
    let all = s.mention_candidates(cat, "");
    assert_eq!(all[0].agent, Some(ch_id));
    assert_eq!(all.iter().filter(|c| c.builtin).count(), 1);
    assert_eq!(s.agent_by_handle(cat, "@ZED").unwrap().state, AgentState::Idle);
    assert_eq!(s.agent_by_handle(cat, "fix flaky").unwrap().spec.name, "Fix Flaky");
}

/// What `@` autocomplete inserts reaches the agent it listed, whatever the
/// agent's name (DECISIONS 76: free-form names stay mentionable).
#[test]
fn completed_mentions_reach_the_listed_agent() {
    let mut s = StoreState::new();
    let cat = CategoryId::new();
    for name in ["Ivy", "Ivy's helper", "Review: auth (CI)", "review"] {
        s.upsert_agent(agent(cat, name, AgentState::Idle, 1));
    }
    for (query, name) in [("ivy", "Ivy's helper"), ("rev", "Review: auth (CI)")] {
        let c = s.mention_candidates(cat, query).into_iter().find(|c| c.name == name).unwrap_or_else(|| panic!("{name} listed"));
        let text = format!("hey @{query}");
        let (done, _) = complete_mention(&text, 4, text.len(), &c.handle);
        let parsed = mention::parse(&done);
        assert_eq!(parsed.names().len(), 1, "{done:?}");
        let to = s.agent_by_handle(cat, parsed.names()[0]).map(|a| a.spec.name.as_str());
        assert_eq!(to, Some(name), "{done:?}");
    }
}

#[test]
fn slash_suggestions_follow_what_is_typed() {
    let cmds = |t: &str| slash_suggestions(t).into_iter().map(|s| s.command).collect::<Vec<_>>();
    assert_eq!(cmds("/").len(), slash::COMMANDS.len());
    assert_eq!(cmds("/ag"), ["/agent on", "/agent off", "/agent status"]);
    assert_eq!(cmds("/agent o"), ["/agent on", "/agent off"]);
    assert_eq!(cmds("/AGENT ON"), ["/agent on"]);
    assert_eq!(cmds("/agent on @at"), ["/agent on"], "arguments being typed keep the command's help");
    assert_eq!(cmds("/sch"), ["/schedule add", "/schedule list", "/schedule remove", "/schedule pause", "/schedule resume"]);
    assert_eq!(cmds("/schedule add \"*/5 * * * *\""), ["/schedule add"]);
    assert_eq!(cmds("/go"), ["/goal", "/goal clear", "/goals"]);
    assert_eq!(cmds("/goal @kit finish"), ["/goal"]);
    assert_eq!(cmds("/goals"), ["/goals"]);
    assert_eq!(cmds("/nudge"), ["/nudge", "/nudge", "/nudges"], "set and off share the words, each with its own help");
    assert!(cmds("/usr/bin").is_empty());
    assert!(cmds("hello /agent").is_empty());
    assert!(cmds("/agent on\nmore").is_empty());
}

#[test]
fn composer_tokens_and_completion() {
    use ComposerToken::*;
    assert_eq!(composer_token("/ag", 3), Some(Slash));
    assert_eq!(composer_token("/usr/bin", 8), None);
    assert_eq!(composer_token("hey @at", 7), Some(Mention { start: 4, query: "at".into() }));
    assert_eq!(composer_token("@", 1), Some(Mention { start: 0, query: String::new() }));
    assert_eq!(composer_token("/agent on @q", 12), Some(Mention { start: 10, query: "q".into() }), "a mention inside a command wins");
    assert_eq!(composer_token("mail bob@ex", 11), None, "emails are not mentions");
    assert_eq!(composer_token("hey @at now", 11), None, "cursor past the token");
    assert_eq!(composer_token("hey @at", 5), Some(Mention { start: 4, query: String::new() }));

    assert_eq!(complete_mention("hey @at", 4, 7, "atlas"), ("hey @atlas ".to_string(), 11));
    assert_eq!(complete_mention("hey @at please", 4, 7, "atlas"), ("hey @atlas please".to_string(), 10));
    assert_eq!(complete_mention("@atl, go", 0, 2, "atlas"), ("@atlas , go".to_string(), 7));
}

#[test]
fn replies_and_notices() {
    let mut s = StoreState::new();
    let cat = CategoryId::new();
    let bolt = agent(cat, "Bolt", AgentState::Thinking, 1);
    let atlas = agent(cat, "Atlas", AgentState::Stopped, 2);
    s.upsert_agent(atlas.clone());
    let entry = |a: &AgentInfo, task: Option<&str>| AgentStatusEntry {
        agent: a.clone(),
        lifecycle: a.state.lifecycle(),
        current_task: task.map(str::to_string),
        last_active_ms: 1_000,
        resident: true,
        builtin: false,
    };
    let now = 3_600_000 + 1_000;
    let r = describe_reply(&s, &SlashCommand::AgentStatus, &Response::AgentStatuses(vec![entry(&atlas, None), entry(&bolt, Some("fix the test\nmore"))]), now).unwrap();
    assert_eq!(
        r,
        CommandReply::Info {
            title: "Agents: 1 online of 2".into(),
            lines: vec!["@bolt · busy · fix the test".into(), "@atlas · offline · last active 1h ago".into()]
        }
    );
    let off = SlashCommand::AgentOff { name: "bolt".into(), confirm: false };
    let sw = AgentSwitch { status: entry(&bolt, None), outcome: SwitchOutcome::NeedsConfirm { reason: "busy".into() } };
    assert_eq!(
        describe_reply(&s, &off, &Response::AgentSwitched(sw), now).unwrap(),
        CommandReply::NeedsConfirm { agent: AgentRef::Id { id: bolt.id }, name: "@bolt".into(), reason: "busy".into() }
    );
    let on = SlashCommand::AgentOn { name: "bolt".into() };
    let sw = AgentSwitch { status: entry(&bolt, None), outcome: SwitchOutcome::Done { evicted: vec![atlas.id] } };
    assert_eq!(
        describe_reply(&s, &on, &Response::AgentSwitched(sw), now).unwrap(),
        CommandReply::Info { title: "@bolt is online".into(), lines: vec!["Turned off to stay within the online limit: @atlas".into()] }
    );
    assert!(describe_reply(&s, &on, &Response::Ok, now).is_err());

    let message = Message {
        id: MessageId::new(),
        category: cat,
        room: Room::channel(ChannelId::new()),
        author: Author::Human,
        created_ms: 1,
        parts: vec![],
        status: MessageStatus::Complete,
        place: Default::default(),
    };
    let r = PostResult {
        message: message.clone(),
        mentions: vec![
            MentionOutcome::Routed { agent: bolt.id, name: "Bolt".into() },
            MentionOutcome::Offline { agent: atlas.id, name: "Atlas".into(), lifecycle: Lifecycle::Offline },
            MentionOutcome::Unknown { name: "nobody".into(), error: "no agent named @nobody in this project".into() },
        ],
        route: RouteOutcome::Addressed,
    };
    assert_eq!(
        post_notices(&r),
        [
            PostNotice::BringOnline { agent: atlas.id, name: "Atlas".into(), lifecycle: Lifecycle::Offline, message: message.id },
            PostNotice::Unknown { name: "nobody".into(), error: "no agent named @nobody in this project".into() },
        ]
    );
    assert_eq!(error_text("BadRequest: x is 30 MB"), "x is 30 MB");
    assert_eq!(error_text("connection lost"), "connection lost");
}

// ───────────────────────────── mock source ─────────────────────────────

fn mock() -> MockSource { MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }) }

fn ok(src: &MockSource, req: Request) -> Response { src.handle(req).unwrap_or_else(|e| panic!("{e}")) }

fn malachite(src: &MockSource) -> (CategoryId, Vec<Channel>) {
    let Response::Categories(c) = ok(src, Request::ListCategories) else { panic!() };
    let cat = c.iter().find(|c| c.name == "malachite").unwrap().id;
    let Response::Channels(ch) = ok(src, Request::ListChannels { category: cat }) else { panic!() };
    (cat, ch)
}

fn named(cat: CategoryId, name: &str) -> AgentRef { AgentRef::Name { category: cat, name: name.into() } }

fn switched(r: Response) -> AgentSwitch {
    match r {
        Response::AgentSwitched(s) => s,
        other => panic!("{other:?}"),
    }
}

#[test]
fn mock_lifecycle_confirmation_and_cap() {
    let src = mock();
    let (cat, _) = malachite(&src);
    // Bolt waits on a permission: busy. Off asks first and changes nothing.
    let sw = switched(ok(&src, Request::AgentOff { agent: named(cat, "@Bolt"), confirm_busy: false }));
    let SwitchOutcome::NeedsConfirm { reason } = &sw.outcome else { panic!("{sw:?}") };
    assert!(reason.contains("busy"), "{reason}");
    assert_eq!(sw.status.lifecycle, Lifecycle::Busy);
    let Response::Permissions(p) = ok(&src, Request::ListPermissions { category: None }) else { panic!() };
    assert_eq!(p.len(), 1, "still waiting");
    let sw = switched(ok(&src, Request::AgentOff { agent: named(cat, "bolt"), confirm_busy: true }));
    assert_eq!((sw.outcome, sw.status.lifecycle), (SwitchOutcome::Done { evicted: vec![] }, Lifecycle::Offline));
    let Response::Permissions(p) = ok(&src, Request::ListPermissions { category: None }) else { panic!() };
    assert!(p.is_empty(), "its question is withdrawn");
    assert_eq!(switched(ok(&src, Request::AgentOff { agent: named(cat, "bolt"), confirm_busy: false })).outcome, SwitchOutcome::Unchanged);

    // The Chordinator can't be turned off; unknown names are not found.
    let e = src.handle(Request::AgentOff { agent: named(cat, "chordinator"), confirm_busy: true }).unwrap_err();
    assert!(e.contains("can't be turned off"), "{e}");
    let e = src.handle(Request::AgentOn { agent: named(cat, "nobody"), deliver: None }).unwrap_err();
    assert!(e.contains("no agent named @nobody"), "{e}");

    // Status lists every agent of the project, online first.
    let Response::AgentStatuses(v) = ok(&src, Request::AgentStatus { category: Some(cat) }) else { panic!() };
    let names: Vec<(&str, Lifecycle)> = v.iter().map(|e| (e.agent.spec.name.as_str(), e.lifecycle)).collect();
    assert_eq!(names, [("Atlas", Lifecycle::OnlineIdle), ("Quill", Lifecycle::OnlineIdle), ("Bolt", Lifecycle::Offline)]);

    // Cap of 2 online (Atlas, Quill, Iris are): turning Bolt on turns off the least recently active idle ones.
    ok(&src, Request::SetSetting { key: MAX_ONLINE_SETTING.into(), value: serde_json::json!(2) });
    let sw = switched(ok(&src, Request::AgentOn { agent: named(cat, "bolt"), deliver: None }));
    let SwitchOutcome::Done { evicted } = &sw.outcome else { panic!("{sw:?}") };
    assert_eq!(evicted.len(), 2);
    assert_eq!(sw.status.lifecycle, Lifecycle::OnlineIdle);
    let Response::AgentStatuses(v) = ok(&src, Request::AgentStatus { category: None }) else { panic!() };
    assert_eq!(v.iter().filter(|e| e.lifecycle.is_online()).count(), 2);
    assert!(v.iter().all(|e| !evicted.contains(&e.agent.id) || e.lifecycle == Lifecycle::Offline));
    assert_eq!(switched(ok(&src, Request::AgentOn { agent: named(cat, "bolt"), deliver: None })).outcome, SwitchOutcome::Unchanged);
}

#[test]
fn mock_posting_routes_mentions_and_keeps_the_message() {
    let src = mock();
    let (cat, chans) = malachite(&src);
    let Response::Threads(t) = ok(&src, Request::ListThreads { forum: chans.iter().find(|c| c.name == "tasks").unwrap().id }) else { panic!() };
    let port = t.iter().find(|t| t.title.starts_with("Port")).unwrap();
    let room = Room::thread(port.channel, port.id);
    switched(ok(&src, Request::AgentOff { agent: named(cat, "atlas"), confirm_busy: false }));
    let Response::Posted(r) = ok(&src, Request::PostMessage { room, text: "@atlas @nobody please look".into(), attachments: vec![] }) else { panic!() };
    let atlas = match &r.mentions[0] {
        MentionOutcome::Offline { agent, name, lifecycle } => {
            assert_eq!((name.as_str(), *lifecycle), ("Atlas", Lifecycle::Offline));
            *agent
        }
        other => panic!("{other:?}"),
    };
    assert!(matches!(&r.mentions[1], MentionOutcome::Unknown { name, error } if name == "nobody" && error.contains("no agent named @nobody")));
    assert_eq!(r.route, RouteOutcome::Addressed);
    let Response::Messages(h) = ok(&src, Request::History { room, before: None, limit: 10 }) else { panic!() };
    assert_eq!(h.last().unwrap().id, r.message.id, "the message is kept");

    // "Bring online" delivers that message.
    let sw = switched(ok(&src, Request::AgentOn { agent: AgentRef::Id { id: atlas }, deliver: Some(r.message.id) }));
    assert_eq!(sw.status.lifecycle, Lifecycle::OnlineIdle);
    let e = src.handle(Request::PostMessage { room, text: "  ".into(), attachments: vec![] }).unwrap_err();
    assert!(e.contains("empty"), "{e}");
}

#[test]
fn mock_attachments_are_limited_and_attached_as_parts() {
    let src = mock();
    let (cat, chans) = malachite(&src);
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    let Response::Attachment(a) = ok(&src, Request::AddAttachment { category: cat, source: AttachmentSource::Bytes { name: "pasted.png".into(), data: png.clone() } })
    else {
        panic!()
    };
    assert_eq!((a.kind, a.size, a.id.as_str().len()), (AttachmentKind::Image, png.len() as u64, 64));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let Response::Attachment(code) = ok(&src, Request::AddAttachment { category: cat, source: AttachmentSource::Path { path: file.clone() } }) else { panic!() };
    assert_eq!((code.kind, code.language.as_deref()), (AttachmentKind::Text, Some("rust")));
    let Response::AttachmentFile { path, size } = ok(&src, Request::ReadAttachment { id: code.id.clone() }) else { panic!() };
    assert_eq!((path, size), (file, 13));

    let general = Room::channel(chans.iter().find(|c| c.name == "tasks").unwrap().id);
    let Response::Posted(r) = ok(&src, Request::PostMessage { room: general, text: String::new(), attachments: vec![a.id.clone(), code.id.clone()] }) else {
        panic!()
    };
    let kinds: Vec<AttachmentKind> = r
        .message
        .parts
        .iter()
        .map(|p| match p {
            Part::Attachment { attachment } => attachment.kind,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(kinds, [AttachmentKind::Image, AttachmentKind::Text]);

    ok(&src, Request::SetSetting { key: MAX_BYTES_SETTING.into(), value: serde_json::json!(8) });
    let e = src.handle(Request::AddAttachment { category: cat, source: AttachmentSource::Bytes { name: "pasted.png".into(), data: png } }).unwrap_err();
    assert_eq!(e, "BadRequest: pasted.png is 16 B; attachments can be at most 8 B (setting `attachments.max_bytes`)");
}

// ───────────────────────────── AppStore actions ─────────────────────────────

fn pump(cx: &mut TestAppContext, store: &gpui::Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

#[gpui::test]
fn slash_commands_become_requests_and_replies(cx: &mut TestAppContext) {
    let store = cx.update(|cx| AppStore::init(Arc::new(mock()), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4);
    let cat = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "malachite").unwrap().id);
    let run = |line: &str, cx: &mut TestAppContext| {
        let cmd = slash::parse(line).expect("a command").expect("valid");
        let t = store.update(cx, |s, cx| s.run_slash(cmd, cat, cx));
        cx.run_until_parked();
        cx.foreground_executor().block_test(t)
    };

    let CommandReply::Info { title, lines } = run("/agent status", cx).unwrap() else { panic!() };
    assert_eq!(title, "Agents: 3 online of 3");
    assert!(lines[0].starts_with("@bolt · busy"), "{lines:?}");

    // Busy: a question, then the confirmed request.
    let CommandReply::NeedsConfirm { agent, name, .. } = run("/agent off @bolt", cx).unwrap() else { panic!() };
    assert_eq!(name, "@bolt");
    let t = store.update(cx, |s, cx| s.agent_off(agent, true, cx));
    cx.run_until_parked();
    let sw = cx.foreground_executor().block_test(t).unwrap();
    assert_eq!(sw.outcome, SwitchOutcome::Done { evicted: vec![] });
    let bolt = sw.status.agent.id;
    assert_eq!(store.read_with(cx, |s, _| s.agents[&bolt].state.clone()), AgentState::Stopped, "applied to the store");

    let CommandReply::Info { title, .. } = run("/agent on @bolt", cx).unwrap() else { panic!() };
    assert_eq!(title, "@bolt is online");
    assert_eq!(store.read_with(cx, |s, _| s.agents[&bolt].state.lifecycle()), Lifecycle::OnlineIdle);
    assert!(run("/agent on @nobody", cx).unwrap_err().contains("no agent named @nobody"));
    assert!(run("/schedule add \"*/5 * * * *\" \"true\" #nowhere \"x\"", cx).unwrap_err().contains("no channel #nowhere"));
    assert_eq!(store.read_with(cx, |s, _| s.last_error.clone()), None, "inline errors are not raised as the store's error");
}

// ───────────────────────────── goals and nudges (autonomy.md §3) ─────────────────────────────

fn watch(id: u64, kind: watch::WatchKind, a: &AgentInfo) -> watch::Watch {
    use mlc_protocol::watch::*;
    Watch {
        id: WatchId(id),
        kind,
        agent: a.id,
        category: a.category,
        on: if kind == WatchKind::Goal { WatchOn::AgentIdle } else { WatchOn::Timetable { when: "every 10 minutes".into() } },
        action: WatchDo::Nudge { text: None },
        goal: (kind == WatchKind::Goal).then(|| "finish the Live2D rig".to_string()),
        until_ms: None,
        made_by: Author::Human,
        created_ms: 1,
        fires: 0,
        last_fired_ms: None,
        next_ms: None,
        stalls: 0,
        state: WatchState::Active,
        by_coordinator: false,
        tied_to: None,
        waited_on: vec![],
    }
}

#[test]
fn goal_and_nudge_replies_are_english() {
    use mlc_protocol::watch::{WatchDo, WatchKind, WatchState};
    let mut s = StoreState::new();
    let cat = CategoryId::new();
    let kit = agent(cat, "Kitsune", AgentState::Idle, 1);
    let bolt = agent(cat, "Bolt", AgentState::Thinking, 2);
    s.upsert_agent(kit.clone());
    s.upsert_agent(bolt.clone());
    let now = 10 * 60_000;
    let reply = |cmd: SlashCommand, r: Response| match describe_reply(&s, &cmd, &r, now).unwrap() {
        CommandReply::Info { title, lines } => (title, lines),
        other => panic!("{other:?}"),
    };
    let set = SlashCommand::GoalSet { name: "kitsune".into(), text: "finish the Live2D rig".into(), until: None };
    let g = watch(1, WatchKind::Goal, &kit);
    let (title, lines) = reply(set, Response::Watch(g.clone()));
    assert_eq!(title, "Goal set for @kitsune");
    assert_eq!(lines[0], "@kitsune · Goal: finish the Live2D rig · 0 nudges");

    let fired = watch::Watch { fires: 4, last_fired_ms: Some(now - 2 * 60_000), ..g.clone() };
    let (title, lines) = reply(SlashCommand::GoalShow { name: "kitsune".into() }, Response::Watches(vec![fired.clone()]));
    assert_eq!(title, "@kitsune's goal");
    assert_eq!(lines, ["Goal: finish the Live2D rig", "Active", "4 nudges so far · last 2 min ago"]);
    let (title, lines) = reply(SlashCommand::GoalShow { name: "bolt".into() }, Response::Watches(vec![]));
    assert_eq!((title.as_str(), lines[0].as_str()), ("@bolt has no goal", "Set one with /goal @bolt <goal>"));
    assert_eq!(reply(SlashCommand::GoalClear { name: "kitsune".into() }, Response::Ok).0, "Cleared @kitsune's goal");

    let paused = watch::Watch { id: watch::WatchId(2), agent: bolt.id, state: WatchState::Paused { why: "no progress after 6 nudges".into() }, fires: 6, ..g.clone() };
    let nudge = watch(3, WatchKind::Nudge, &kit);
    let (title, lines) = reply(SlashCommand::Goals, Response::Watches(vec![fired.clone(), paused, nudge.clone()]));
    assert_eq!(title, "Goals: 2 open of 2");
    assert_eq!(lines, [
        "@bolt · Goal: finish the Live2D rig · 6 nudges · Paused: no progress after 6 nudges",
        "@kitsune · Goal: finish the Live2D rig · 4 nudges · last 2 min ago",
    ]);
    let met = watch::Watch { state: WatchState::Met { evidence: "exported model.json".into() }, ..fired };
    assert_eq!(reply(SlashCommand::Goals, Response::Watches(vec![met])).1, ["@kitsune · Goal: finish the Live2D rig · 4 nudges · last 2 min ago · Met: exported model.json"]);
    assert_eq!(reply(SlashCommand::Goals, Response::Watches(vec![])).0, "No goals in this project");

    let set = SlashCommand::NudgeSet { name: "kitsune".into(), every: Some("every 10 minutes".into()), message: Some("check CI and report".into()) };
    let n = watch::Watch { action: WatchDo::Nudge { text: Some("check CI and report".into()) }, next_ms: Some(now + 4 * 60_000), ..nudge.clone() };
    let (title, lines) = reply(set, Response::Watch(n.clone()));
    assert_eq!(title, "Nudging @kitsune every 10 minutes");
    assert_eq!(lines, ["@kitsune · Nudged every 10 min · next in 4 min · \"check CI and report\""]);
    let calendar = watch::Watch { on: watch::WatchOn::Timetable { when: "30 9 * * 1-5".into() }, next_ms: None, agent: bolt.id, ..nudge };
    let (title, lines) = reply(SlashCommand::Nudges, Response::Watches(vec![n, calendar]));
    assert_eq!(title, "Nudges (2)");
    assert_eq!(lines[0], "@bolt · Nudged every weekday at 9:30 am · next when idle", "busy agents are nudged when idle; never cron");
    assert_eq!(reply(SlashCommand::NudgeOff { name: "kitsune".into() }, Response::Ok).0, "Stopped nudging @kitsune");
    assert_eq!(reply(SlashCommand::Nudges, Response::Watches(vec![])).0, "No nudges in this project");
    assert!(describe_reply(&s, &SlashCommand::Goals, &Response::Ok, now).is_err());
}

#[gpui::test]
fn goal_and_nudge_commands_reach_the_store(cx: &mut TestAppContext) {
    use mlc_protocol::decision::PromptRef;
    let src = Arc::new(mock());
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4);
    let cat = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "malachite").unwrap().id);
    let run = |line: &str, cx: &mut TestAppContext| {
        let cmd = slash::parse(line).expect("a command").expect("valid");
        let t = store.update(cx, |s, cx| s.run_slash(cmd, cat, cx));
        cx.run_until_parked();
        cx.foreground_executor().block_test(t)
    };
    let CommandReply::Info { title, .. } = run("/goal @atlas finish the json flag until tomorrow at 6pm", cx).unwrap() else { panic!() };
    assert_eq!(title, "Goal set for @atlas");
    let atlas = store.read_with(cx, |s, _| s.agent_by_handle(cat, "atlas").unwrap().id);
    let chips = store.read_with(cx, |s, _| s.autonomy_chips(atlas, now_ms()));
    assert_eq!(chips.len(), 1);
    assert_eq!(chips[0].text, "Goal: finish the json flag · 0 nudges");
    let CommandReply::Info { lines, .. } = run("/goal @atlas", cx).unwrap() else { panic!() };
    assert!(lines.iter().any(|l| l.starts_with("Until tomorrow at 6:00 pm")), "{lines:?}");

    assert!(slash::parse("/nudge @atlas every 2 minutes").unwrap().unwrap_err().0.contains("5 minutes"), "refused before it is sent");
    let CommandReply::Info { title, .. } = run("/nudge @atlas", cx).unwrap() else { panic!() };
    assert_eq!(title, "Nudging @atlas every 10 minutes");
    let CommandReply::Info { title, lines } = run("/nudges", cx).unwrap() else { panic!() };
    assert_eq!((title.as_str(), lines.len()), ("Nudges (1)", 1));
    assert!(!lines[0].contains('*'), "never cron: {lines:?}");

    // A fired goal shows in the chip and its history; the nudge renders as one.
    let goal = store.read_with(cx, |s, _| s.goal_of(atlas).unwrap().id);
    assert!(src.fire_watch(goal));
    pump(cx, &store, |s| s.watch(goal).is_some_and(|w| w.fires == 1) && !s.watch_fires(goal).is_empty());
    let chips = store.read_with(cx, |s, _| s.autonomy_chips(atlas, now_ms()));
    assert!(chips[0].text.starts_with("Goal: finish the json flag · 1 nudge · last"), "{chips:?}");

    let CommandReply::Info { title, .. } = run("/goal clear @atlas", cx).unwrap() else { panic!() };
    assert_eq!(title, "Cleared @atlas's goal");
    pump(cx, &store, |s| s.goal_of(atlas).is_none());
    let CommandReply::Info { title, .. } = run("/nudge @atlas off", cx).unwrap() else { panic!() };
    assert_eq!(title, "Stopped nudging @atlas");
    pump(cx, &store, |s| s.nudge_of(atlas).is_none());
    let CommandReply::Info { title, .. } = run("/goals", cx).unwrap() else { panic!() };
    assert_eq!(title, "Goals: 0 open of 1", "the cleared goal stays in the history");

    // "Wait for me" on Bolt's card (the demo's has no deadline: still Ok, nothing changes).
    let perm = store.read_with(cx, |s, _| *s.permissions.keys().next().unwrap());
    let t = store.update(cx, |s, cx| s.wait_for_me(PromptRef::Permission(perm), cx));
    cx.run_until_parked();
    assert_eq!(cx.foreground_executor().block_test(t), Ok(()));
    assert_eq!(store.read_with(cx, |s, _| s.soonest_deadline(None)), None);
}

#[gpui::test]
fn the_showcase_has_chips_and_a_countdown(cx: &mut TestAppContext) {
    let store = cx.update(|cx| AppStore::init(Arc::new(MockSource::showcase()), cx));
    pump(cx, &store, |s| s.autonomy.loaded && !s.permissions.is_empty());
    let (quill, atlas, soonest) = store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "malachite").unwrap().id;
        (s.agent_by_handle(cat, "quill").unwrap().id, s.agent_by_handle(cat, "atlas").unwrap().id, s.soonest_deadline(Some(cat)))
    });
    let now = now_ms();
    let chips = store.read_with(cx, |s, _| s.autonomy_chips(quill, now));
    assert!(chips[0].text.starts_with("Goal: finish the xargs-aware parser") && chips[0].text.contains("4 nudges · last 2 min ago"), "{chips:?}");
    let chips = store.read_with(cx, |s, _| s.autonomy_chips(atlas, now));
    assert!(chips[0].text.starts_with("Nudged every 10 min · next"), "{chips:?}");
    let left = soonest.unwrap() - now;
    assert!((26 * 60_000..=27 * 60_000).contains(&left), "{left}");
    // Quill's room shows the nudge as one.
    let nudged = store.read_with(cx, |s, _| {
        let room = s.agents[&quill].room;
        s.rooms.get(&room).map(|h| h.messages.iter().any(|m| s.is_nudge_message(m)))
    });
    assert_ne!(nudged, Some(false));
}
