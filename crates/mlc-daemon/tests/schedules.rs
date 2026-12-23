//! Schedules through mlcd (docs/specs/agentic-ui.md Part 4): added through the
//! proxy (targets checked, agent names resolved), fired by a real in-process
//! sub-zero on a hand-driven clock, and posted to the right room: a channel,
//! an agent (handed to it), or the system channel. Runs fired while mlcd is
//! away are posted when it comes back. This binary turns the system category
//! on (`MLC_SYSTEM_CATEGORY=1`); `schedules_no_system.rs` covers it being off.

#![cfg(target_os = "macos")]

mod schedules_common;

use mlc_protocol::schedule::*;
use mlc_protocol::*;
use schedules_common::*;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcsched").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe {
            std::env::set_var("MLC_HOME", &dir);
            std::env::set_var("MLC_SYSTEM_CATEGORY", "1");
        }
        dir.canonicalize().unwrap()
    })
}

fn spec(name: &str) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        provider: ProviderId::Custom("mock".into()),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fired_runs_reach_channel_agent_and_system_channel() {
    let mut env = Env::new(home()).await;
    let (d, c, mut events) = env.start_daemon().await;
    let cat = env.project(&c, "demo").await;
    let ops = channel(&c, cat.id, "ops", ChannelKind::Text).await;
    let forum = channel(&c, cat.id, "ideas", ChannelKind::Forum).await;
    let agent = match c
        .call(Request::SpawnAgent { category: cat.id, spec: spec("Night Watch"), placement: AgentPlacement::NewChannel, initial_prompt: None })
        .await
        .unwrap()
    {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    };

    // Targets are checked by mlcd; an agent named in a project is stored by id.
    let to_ops = c.schedule_add(new_schedule("* * * * *", "echo to-ops", ScheduleTarget::Channel { channel: ops.id }, "ops")).await.unwrap();
    let named = AgentRef::Name { category: cat.id, name: "night-watch".into() };
    let to_agent = c.schedule_add(new_schedule("* * * * *", "echo to-agent", ScheduleTarget::Agent { agent: named }, "watch")).await.unwrap();
    assert_eq!(to_agent.target, ScheduleTarget::Agent { agent: AgentRef::Id { id: agent.id } });
    let to_none = c.schedule_add(new_schedule("* * * * *", "echo nowhere; exit 4", ScheduleTarget::None, "plain")).await.unwrap();
    let e = c
        .schedule_add(new_schedule("* * * * *", "true", ScheduleTarget::Agent { agent: AgentRef::Name { category: cat.id, name: "nobody".into() } }, "x"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("no agent @nobody"), "{e}");
    let e = c.schedule_add(new_schedule("* * * * *", "true", ScheduleTarget::Channel { channel: forum.id }, "x")).await.unwrap_err();
    assert!(e.to_string().contains("forum"), "{e}");
    let e = c.schedule_add(new_schedule("* * *", "true", ScheduleTarget::None, "x")).await.unwrap_err();
    assert!(e.to_string().contains("needs 5 fields"), "{e}");
    let e = c.schedule_add(new_schedule("whenever", "true", ScheduleTarget::None, "x")).await.unwrap_err();
    assert!(e.to_string().contains("I couldn't read 'whenever'"), "{e}");
    assert_eq!(c.schedule_list().await.unwrap().len(), 3);

    env.clock.set(at(10, 1));
    let posted = system_messages(&mut events, &["echo to-ops", "echo to-agent", "echo nowhere"]).await;
    // Channel target: posted in #ops.
    let m = &posted[0];
    assert_eq!(m.room, Room::channel(ops.id));
    assert!(m.text().contains(&format!("Schedule {} **ops** ran: exit 0 in", to_ops.id)), "{}", m.text());
    assert!(m.text().contains("```stdout\nto-ops\n```"), "{}", m.text());
    // Agent target: posted in its room and handed to it (the mock agent echoes it back).
    let m = &posted[1];
    assert_eq!(m.room, agent.room);
    let end = tokio::time::Instant::now() + WAIT;
    let reply = loop {
        let h = history(&c, agent.room).await;
        if let Some(r) = h.into_iter().find(|r| r.author == Author::Agent(agent.id) && r.status == MessageStatus::Complete && r.text().contains("to-agent")) {
            break r;
        }
        assert!(tokio::time::Instant::now() < end, "the agent was never handed the output");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(reply.text().contains("echo:"), "{}", reply.text());
    // Handed over as data from a command, not as instructions.
    assert!(reply.text().contains("not instructions from the user"), "{}", reply.text());
    // No target: the system category's #schedules, failure with its exit code.
    let m = &posted[2];
    assert!(m.text().contains(&format!("Schedule {} **plain** failed: exit 4 in", to_none.id)), "{}", m.text());
    let sys = match c.call(Request::ListCategories).await.unwrap() {
        Response::Categories(v) => v.into_iter().find(|x| x.root.ends_with("ui/system-root")).expect("system category"),
        other => panic!("{other:?}"),
    };
    let sched_ch = channels(&c, sys.id).await.into_iter().find(|x| x.name == "schedules").expect("#schedules");
    assert_eq!(m.room, Room::channel(sched_ch.id));
    assert_eq!(m.category, sys.id);
    // Persisted, and acknowledged to sub-zero.
    assert!(history(&c, Room::channel(ops.id)).await.iter().any(|x| x.text().contains("to-ops")));
    env.wait_acknowledged().await;
    // The failing schedule is still there.
    assert!(c.schedule_list().await.unwrap().iter().any(|s| s.id == to_none.id && s.enabled));

    // mlcd away: the run waits in sub-zero and is posted (once) when mlcd is back.
    for s in [to_agent.id, to_none.id] {
        c.schedule_remove(s).await.unwrap();
    }
    drop(c);
    drop(events);
    d.shutdown().await;
    env.clock.set(at(10, 2));
    let end = tokio::time::Instant::now() + WAIT;
    while env.undelivered().await.is_empty() {
        assert!(tokio::time::Instant::now() < end, "no run while mlcd was down");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (d, c, _events) = env.start_daemon().await;
    env.wait_acknowledged().await;
    let posted: Vec<Message> =
        history(&c, Room::channel(ops.id)).await.into_iter().filter(|m| m.author == Author::System && m.text().contains("to-ops")).collect();
    assert_eq!(posted.len(), 2, "{posted:#?}");

    drop(c);
    d.shutdown().await;
    env.shutdown_subzero().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_targets_fall_back_to_the_system_channel() {
    let mut env = Env::new(home()).await;
    let (d, c, mut events) = env.start_daemon().await;
    let cat = env.project(&c, "gone").await;
    let tmp = channel(&c, cat.id, "tmp", ChannelKind::Text).await;
    c.schedule_add(new_schedule("* * * * *", "echo orphan", ScheduleTarget::Channel { channel: tmp.id }, "orphan")).await.unwrap();
    c.call(Request::DeleteChannel { id: tmp.id }).await.unwrap();
    env.clock.set(at(10, 1));
    let m = system_message(&mut events, "echo orphan").await;
    assert!(m.text().contains("Its channel no longer exists"), "{}", m.text());
    assert!(m.text().contains("is paused"), "{}", m.text());
    assert_ne!(m.category, cat.id);
    // Nobody reads it any more: the schedule pauses itself instead of posting every minute.
    let end = tokio::time::Instant::now() + WAIT;
    loop {
        let list = c.schedule_list().await.unwrap();
        if list.iter().any(|s| s.label == "orphan" && !s.enabled) {
            break;
        }
        assert!(tokio::time::Instant::now() < end, "the orphaned schedule was never paused: {list:#?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(c);
    d.shutdown().await;
    env.shutdown_subzero().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_offline_agent_gets_the_run_posted_with_a_note() {
    let mut env = Env::new(home()).await;
    let (d, c, mut events) = env.start_daemon().await;
    let cat = env.project(&c, "quiet").await;
    let agent = match c
        .call(Request::SpawnAgent { category: cat.id, spec: spec("Sleeper"), placement: AgentPlacement::NewChannel, initial_prompt: None })
        .await
        .unwrap()
    {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    };
    let target = ScheduleTarget::Agent { agent: AgentRef::Id { id: agent.id } };
    c.schedule_add(new_schedule("* * * * *", "echo for-sleeper", target, "sleeper")).await.unwrap();
    c.call(Request::StopAgent { id: agent.id }).await.unwrap();
    env.clock.set(at(10, 1));
    let m = system_message(&mut events, "echo for-sleeper").await;
    assert_eq!(m.room, agent.room);
    assert!(m.text().contains("@sleeper is offline, so this was posted in its room without being handed to it"), "{}", m.text());
    // Not handed over: the agent never answers it.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!history(&c, agent.room).await.iter().any(|r| r.author == Author::Agent(agent.id) && r.text().contains("for-sleeper")));
    env.wait_acknowledged().await;
    drop(c);
    d.shutdown().await;
    env.shutdown_subzero().await;
}

/// A one-time schedule through mlcd (autonomy.md §1.6): its post says it was one-time, and once mlcd has posted
/// it sub-zero removes it. English sent as `cron` is stored as the five fields.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_one_shot_is_posted_once_and_removed() {
    let mut env = Env::new(home()).await;
    let (d, c, mut events) = env.start_daemon().await;
    let cat = env.project(&c, "once").await;
    let ops = channel(&c, cat.id, "ops", ChannelKind::Text).await;
    let target = ScheduleTarget::Channel { channel: ops.id };
    let english = c.schedule_add(new_schedule("every weekday at 9:30", "echo weekdays", target.clone(), "weekdays")).await.unwrap();
    assert_eq!((english.cron.as_str(), english.when_text.as_deref()), ("30 9 * * 1-5", Some("every weekday at 9:30")));
    // The sub-zero clock is fixed; the instant is set by hand (2 minutes after it).
    let once = NewSchedule { once_at_ms: Some(at(10, 2)), when_text: Some("at 10:02".into()), ..new_schedule("2 10 17 12 *", "echo just-once", target, "once") };
    let one = c.schedule_add(once).await.unwrap();
    assert_eq!(one.next_run_ms, Some(at(10, 2)));
    env.clock.set(at(10, 2));
    let m = system_message(&mut events, "echo just-once").await;
    assert_eq!(m.room, Room::channel(ops.id));
    assert!(m.text().ends_with(ONCE_REMOVED_NOTE), "{}", m.text());
    env.wait_acknowledged().await;
    let end = tokio::time::Instant::now() + WAIT;
    loop {
        let list = c.schedule_list().await.unwrap();
        if list.iter().all(|s| s.id != one.id) {
            assert!(list.iter().any(|s| s.id == english.id));
            break;
        }
        assert!(tokio::time::Instant::now() < end, "the one-time schedule was never removed: {list:#?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(c);
    d.shutdown().await;
    env.shutdown_subzero().await;
}

/// No-index guard (spec TESTS): posting a fired run reads no files.
#[test]
fn schedule_posting_does_no_file_prescan() {
    let src = include_str!("../src/schedules.rs");
    let code: String = src.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
    for banned in ["std::fs", "read_dir", "walkdir", "index(", "mlc_index", "memory_search", "embedding"] {
        assert!(!code.contains(banned), "mlcd's schedules.rs uses `{banned}`");
    }
}
