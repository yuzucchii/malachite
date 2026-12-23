//! Letting agents go (docs/specs/providers.md §11). **Owner: package N7 (`fire-agent`).**
//!
//! `FireAgent` stops the agent (a running turn is cancelled, its process and per-task dirs are released like "off"
//! does), marks it `AgentMeta::fired` (reason, who, when), posts a note in its room and tells the UIs. Its room,
//! history, working copy and branch stay. Children it spawned are let go with it. Nothing brings a fired agent online
//! until `RehireAgent`: [`refuse_if_fired`] is the check at the one place that starts agents (`Core::agent_on`);
//! mentions, the Chordinator and schedules all start agents through it.
//! `fire_child` is the same for the agent that spawned it, restricted to its own children.
//!
//! Where it is kept: the agent record (`AgentInfo::meta`, what clients receive) and the settings key
//! `agent.<id>.meta`. The second copy is what survives a late write of a stale record by an actor that did not stop in
//! time; [`fired_of`] reads both.

use crate::core::{Core, RpcResult};
use crate::lifecycle::is_builtin;
use crate::routing::at_name;
use anyhow::{Result, anyhow};
use mlc_agent::AgentCtx;
use mlc_protocol::tuning::settings;
use mlc_protocol::*;
use std::collections::HashSet;
use std::sync::Arc;

/// Reason of a firing that gave none.
const DEFAULT_REASON: &str = "no reason given";
/// Longest stored reason, in characters.
const MAX_REASON_CHARS: usize = 400;
/// Reason of the children let go with their parent. Rehiring the parent brings back exactly the children that carry
/// it (one fired on its own account keeps its own reason and stays let go).
const PARENT_REASON: &str = "its parent was let go";
/// Who fired when a person did (requests from a client carry no name).
const BY_PERSON: &str = "you";

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::FireAgent { agent, reason } => {
            let _guard = core.lifecycle.lock().await;
            fire_locked(core, agent, clean_reason(reason.as_deref()), BY_PERSON.to_string()).await?;
            Ok(Response::Ok)
        }
        Request::RehireAgent { agent } => {
            let _guard = core.lifecycle.lock().await;
            rehire_locked(core, agent).await?;
            Ok(Response::Ok)
        }
        _ => Err(RpcError::internal("not a firing request")),
    }
}

/// The hook of `Core::agent_on`: a fired agent is not brought online.
pub(crate) fn refuse_if_fired(core: &Core, id: AgentId) -> RpcResult<()> {
    match fired_of(core, id)? {
        Some((name, _)) => Err(RpcError::new(ErrorCode::Conflict, format!("{} was let go; rehire it first", at_name(&name)))),
        None => Ok(()),
    }
}

pub(crate) async fn fire_child(core: &Arc<Core>, ctx: &AgentCtx, child: &str, reason: &str) -> Result<ChildInfo> {
    let token = child.trim().trim_start_matches('@');
    if token.is_empty() {
        return Err(anyhow!("say which of your children to let go, as @name"));
    }
    let _guard = core.lifecycle.lock().await;
    // Only agents this caller spawned. An agent that exists but is not its child gets the same answer as one that
    // does not exist: a child may not probe or touch its siblings or its parent.
    let mut hits: Vec<AgentInfo> = core
        .store
        .list_agents(Some(ctx.category))
        .map_err(|e| anyhow!("list agents: {e}"))?
        .into_iter()
        .filter(|a| a.meta.parent == Some(ctx.agent) && mlc_protocol::mention::matches(&a.spec.name, token))
        .collect();
    let target = match hits.len() {
        0 => {
            return Err(anyhow!(
                "{} is not one of your children: you can only let go of agents you spawned (`list_children` shows them)",
                at_name(token)
            ));
        }
        1 => hits.remove(0),
        n => {
            let ids = hits.iter().map(|a| format!("ag_{}", a.id)).collect::<Vec<_>>().join(", ");
            return Err(anyhow!("{n} of your children are called {} ({ids}); rename one first", at_name(token)));
        }
    };
    let by = if ctx.name.trim().is_empty() { at_name(&ctx.name) } else { ctx.name.trim().to_string() };
    let fired = fire_locked(core, target.id, clean_reason(Some(reason)), by).await.map_err(|e| anyhow!(e.message))?;
    Ok(ChildInfo {
        agent: fired.id,
        name: fired.spec.name.clone(),
        provider: fired.spec.provider.to_string(),
        model: fired.spec.model.clone(),
        status: "fired".into(),
        summary: fired.meta.fired.as_ref().map(|f| format!("let go: {}", f.reason)),
        note: None,
    })
}

/// Trimmed, at most [`MAX_REASON_CHARS`] characters, [`DEFAULT_REASON`] when empty.
fn clean_reason(reason: Option<&str>) -> String {
    let r: String = reason.unwrap_or("").trim().chars().take(MAX_REASON_CHARS).collect();
    let r = r.trim_end();
    if r.is_empty() { DEFAULT_REASON.to_string() } else { r.to_string() }
}

/// The agent's `fired` mark as `(name, fired)`: from its record, or from the settings copy when a stale record write
/// lost it.
fn fired_of(core: &Core, id: AgentId) -> RpcResult<Option<(String, Fired)>> {
    let rec = match core.store.get_agent(id)? {
        Some(r) => r,
        None => core.agent_info(id)?,
    };
    if let Some(f) = rec.meta.fired.clone() {
        return Ok(Some((rec.spec.name, f)));
    }
    Ok(stored_meta(core, id).and_then(|m| m.fired).map(|f| (rec.spec.name, f)))
}

/// The settings copy of the agent's meta, when there is a readable one.
fn stored_meta(core: &Core, id: AgentId) -> Option<AgentMeta> {
    match core.store.get_setting(&settings::agent_meta(&id)) {
        Ok(Some(v)) => serde_json::from_value(v).ok(),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("read meta of agent {id:?}: {e}");
            None
        }
    }
}

/// Write `fired` into both copies of the agent's meta (the rest of the meta, parent, depth and stats, is the
/// record's) and leave the agent stopped.
fn set_fired(core: &Core, id: AgentId, fired: Option<Fired>) -> RpcResult<AgentInfo> {
    let info = core.store.update_agent(id, |a| {
        a.meta.fired = fired;
        a.state = AgentState::Stopped;
    })?;
    let value = serde_json::to_value(&info.meta).map_err(RpcError::internal)?;
    core.store.set_setting(&settings::agent_meta(&id), &value)?;
    Ok(info)
}

fn note(core: &Core, info: &AgentInfo, text: &str) {
    core.publish(Event::MessageCreated(crate::agents::text_message(info.category, info.room, Author::System, text)));
}

/// Agents spawned by `root`, their children and so on (parents before children), each at most once; the walk goes
/// only through agents `keep` accepts.
fn descendants(core: &Core, root: &AgentInfo, keep: impl Fn(&AgentInfo) -> bool) -> RpcResult<Vec<AgentInfo>> {
    let all = core.store.list_agents(Some(root.category))?;
    let mut seen: HashSet<AgentId> = HashSet::from([root.id]);
    let mut out = Vec::new();
    let mut queue = vec![root.id];
    while let Some(parent) = queue.pop() {
        for a in all.iter().filter(|a| a.meta.parent == Some(parent) && keep(a)) {
            // A parent cycle (corrupt data) must not loop.
            if seen.insert(a.id) {
                queue.push(a.id);
                out.push(a.clone());
            }
        }
    }
    Ok(out)
}

/// Fire `id` and its descendants. Call with `core.lifecycle` held. Returns the fired agent's new record.
async fn fire_locked(core: &Arc<Core>, id: AgentId, reason: String, by: String) -> RpcResult<AgentInfo> {
    let rec = core.store.get_agent(id)?.ok_or_else(|| RpcError::not_found(format!("agent {id}")))?;
    if is_builtin(&rec) {
        return Err(RpcError::new(ErrorCode::Conflict, format!("{} can't be let go: it coordinates this project", at_name(&rec.spec.name))));
    }
    if let Some((_, f)) = fired_of(core, id)? {
        return Err(RpcError::new(ErrorCode::Conflict, format!("{} was already let go: {}", at_name(&rec.spec.name), f.reason)));
    }
    let children = descendants(core, &rec, |a| a.meta.fired.is_none())?;

    let info = fire_one(core, &rec, reason, by.clone()).await?;
    for child in children {
        // One that fails to stop does not keep the others (or the parent) from being let go.
        if let Err(e) = fire_one(core, &child, PARENT_REASON.to_string(), rec.spec.name.clone()).await {
            tracing::warn!("let go of {} ({:?}), child of {}: {}", child.spec.name, child.id, rec.spec.name, e.message);
        }
    }
    tracing::info!("agent {} ({id:?}) was let go by {by}", info.spec.name);
    Ok(info)
}

/// Stop one agent and mark it; no descendants.
async fn fire_one(core: &Arc<Core>, rec: &AgentInfo, reason: String, by: String) -> RpcResult<AgentInfo> {
    let id = rec.id;
    // Permission requests first: a turn waiting on a person would otherwise hold the stop until its timeout.
    core.deny_pending_of(rec.category, &[id], "the agent was let go");
    // The stop waits for the actor to exit, so its last write to the record is behind us when `fired` is set.
    core.turn_off(id, None).await?;
    let info = set_fired(core, id, Some(Fired { reason: reason.clone(), by: Some(by), ms: now_ms() }))?;
    core.publish(Event::AgentUpserted(info.clone()));
    note(core, &info, &format!("{} was let go: {reason}", at_name(&info.spec.name)));
    Ok(info)
}

/// Clear `fired` of `id` and of the descendants let go with it. Call with `core.lifecycle` held.
async fn rehire_locked(core: &Arc<Core>, id: AgentId) -> RpcResult<()> {
    let rec = core.store.get_agent(id)?.ok_or_else(|| RpcError::not_found(format!("agent {id}")))?;
    if fired_of(core, id)?.is_none() {
        return Err(RpcError::new(ErrorCode::Conflict, format!("{} was not let go", at_name(&rec.spec.name))));
    }
    // Only along children that went with their parent; a child let go for its own reason stays let go, and so does
    // everything below it.
    let with_parent = descendants(core, &rec, |a| a.meta.fired.as_ref().is_some_and(|f| f.reason == PARENT_REASON))?;
    for a in std::iter::once(rec).chain(with_parent) {
        let info = set_fired(core, a.id, None)?;
        core.publish(Event::AgentUpserted(info.clone()));
        note(core, &info, &format!("{} was rehired", at_name(&info.spec.name)));
        tracing::info!("agent {} ({:?}) was rehired", info.spec.name, info.id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Daemon, DaemonConfig, DaemonHandle};
    use mlc_protocol::lifecycle::Lifecycle;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::time::Duration;

    /// One MLC_HOME for this test module (the daemon crate's unit tests share a process).
    fn home() -> &'static Path {
        static HOME: OnceLock<PathBuf> = OnceLock::new();
        HOME.get_or_init(|| {
            let dir = tempfile::Builder::new().prefix("mlcfire").tempdir().unwrap().keep();
            // SAFETY: set once, before any daemon of this test module starts.
            unsafe { std::env::set_var("MLC_HOME", &dir) };
            dir.canonicalize().unwrap()
        })
    }

    struct Env {
        dir: PathBuf,
        d: DaemonHandle,
        cat: Category,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            self.d.request_shutdown();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn env() -> Env {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
        let project = dir.join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let cat = match d.request(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() {
            Response::Category(c) => c,
            other => panic!("{other:?}"),
        };
        Env { dir, d, cat }
    }

    impl Env {
        async fn spawn(&self, name: &str) -> AgentInfo {
            let spec = AgentSpec {
                name: name.into(),
                provider: ProviderId::Custom("mock".into()),
                model: "mock".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            };
            match self
                .d
                .request(Request::SpawnAgent { category: self.cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None })
                .await
                .unwrap()
            {
                Response::Agent(a) => a,
                other => panic!("{other:?}"),
            }
        }

        /// A child of `parent`: spawned, turned off (so no actor holds a stale record), then given its parent.
        async fn spawn_child_of(&self, name: &str, parent: &AgentInfo) -> AgentInfo {
            let a = self.spawn(name).await;
            self.d.request(Request::AgentOff { agent: AgentRef::Id { id: a.id }, confirm_busy: true }).await.unwrap();
            let meta = AgentMeta { parent: Some(parent.id), depth: parent.meta.depth + 1, ..Default::default() };
            self.d.store().update_agent(a.id, |x| x.meta = meta).unwrap();
            self.core().agent_info(a.id).unwrap()
        }

        fn core(&self) -> &Arc<Core> { &self.d.core }

        async fn fire(&self, id: AgentId, reason: Option<&str>) -> RpcResult<Response> {
            self.d.request(Request::FireAgent { agent: id, reason: reason.map(String::from) }).await
        }

        async fn on(&self, id: AgentId) -> RpcResult<Response> { self.d.request(Request::AgentOn { agent: AgentRef::Id { id }, deliver: None }).await }

        fn record(&self, id: AgentId) -> AgentInfo { self.d.store().get_agent(id).unwrap().unwrap() }

        fn messages(&self, room: Room) -> Vec<Message> { self.d.store().messages_through(room, None).unwrap().0 }

        fn texts(&self, room: Room) -> Vec<String> { self.messages(room).iter().map(|m| m.text()).collect() }
    }

    #[tokio::test]
    async fn firing_stops_marks_and_notes_and_rehiring_does_not_start() {
        let e = env().await;
        let a = e.spawn("atlas").await;
        assert!(e.core().effective_state(&a).lifecycle().is_online());
        let mut rx = e.d.subscribe();
        e.fire(a.id, Some("  keeps breaking the build  ")).await.unwrap();

        let rec = e.record(a.id);
        let f = rec.meta.fired.clone().expect("marked");
        assert_eq!((f.reason.as_str(), f.by.as_deref()), ("keeps breaking the build", Some("you")));
        assert_eq!(rec.state, AgentState::Stopped);
        assert!(e.core().agent_rt(a.id).is_none(), "actor is gone");
        assert_eq!(e.core().effective_state(&rec).lifecycle(), Lifecycle::Offline);
        // The second copy, next to the spec's tuning.
        let stored: AgentMeta = serde_json::from_value(e.d.store().get_setting(&settings::agent_meta(&a.id)).unwrap().unwrap()).unwrap();
        assert_eq!(stored.fired, Some(f));
        assert!(e.texts(a.room).iter().any(|t| t == "@atlas was let go: keeps breaking the build"), "{:?}", e.texts(a.room));
        // The UIs hear it as a stopped agent with the mark.
        let mut upsert = None;
        while let Ok(ev) = rx.try_recv() {
            if let Event::AgentUpserted(i) = ev
                && i.id == a.id
                && i.meta.fired.is_some()
            {
                upsert = Some(i);
            }
        }
        assert_eq!(upsert.expect("AgentUpserted with meta.fired").state, AgentState::Stopped);

        // Refused until rehired, with or without a message to deliver.
        for deliver in [None, Some(MessageId::new())] {
            let err = e.d.request(Request::AgentOn { agent: AgentRef::Id { id: a.id }, deliver }).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::Conflict);
            assert_eq!(err.message, "@atlas was let go; rehire it first");
        }
        assert_eq!(e.fire(a.id, None).await.unwrap_err().code, ErrorCode::Conflict, "already let go");

        e.d.request(Request::RehireAgent { agent: a.id }).await.unwrap();
        let rec = e.record(a.id);
        assert!(rec.meta.fired.is_none());
        assert_eq!(e.core().effective_state(&rec).lifecycle(), Lifecycle::Offline, "rehiring does not start it");
        assert!(e.texts(a.room).iter().any(|t| t == "@atlas was rehired"));
        e.on(a.id).await.expect("online again");
        assert!(e.core().effective_state(&e.record(a.id)).lifecycle().is_online());
    }

    #[tokio::test]
    async fn delivering_a_message_does_not_start_a_fired_agent() {
        let e = env().await;
        let a = e.spawn("atlas").await;
        e.fire(a.id, None).await.unwrap();
        // The routing path "Bring online" goes through AgentOn { deliver }: the same refusal.
        let m = e.d.core.send_human_message(a.room, "ping").unwrap();
        let err = e.d.request(Request::AgentOn { agent: AgentRef::Id { id: a.id }, deliver: Some(m.id) }).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert!(e.core().agent_rt(a.id).is_none());
    }

    #[tokio::test]
    async fn a_lost_record_mark_is_still_refused_from_the_settings_copy() {
        // An actor that did not stop in time can write its stale record after the firing.
        let e = env().await;
        let a = e.spawn("atlas").await;
        e.fire(a.id, None).await.unwrap();
        e.d.store().update_agent(a.id, |x| x.meta.fired = None).unwrap();
        assert_eq!(e.on(a.id).await.unwrap_err().code, ErrorCode::Conflict);
    }

    #[test]
    fn reasons_are_trimmed_defaulted_and_capped() {
        assert_eq!(clean_reason(None), "no reason given");
        assert_eq!(clean_reason(Some(" \n ")), "no reason given");
        assert_eq!(clean_reason(Some("  late  ")), "late");
        let long = "é".repeat(900);
        assert_eq!(clean_reason(Some(&long)).chars().count(), MAX_REASON_CHARS);
    }

    #[tokio::test]
    async fn firing_keeps_history_branch_and_working_copy() {
        let e = env().await;
        let a = e.spawn("atlas").await;
        e.d.core.send_human_message(a.room, "hello atlas").unwrap();
        // The mock answers: the human message and the reply, both finished.
        let mut waited = 0;
        while !(e.messages(a.room).len() >= 2 && e.messages(a.room).iter().all(|m| m.status != MessageStatus::Streaming)) && waited < 200 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited += 1;
        }
        let before = e.texts(a.room);
        assert!(before.len() >= 2, "the mock answered: {before:?}");
        e.fire(a.id, Some("done")).await.unwrap();
        let after = e.texts(a.room);
        assert!(before.iter().all(|t| after.contains(t)), "history stays readable: {after:?}");
        assert_eq!(after.len(), before.len() + 1, "only the note was added");
        let rec = e.record(a.id);
        assert_eq!(rec.branch, a.branch);
        assert!(rec.workdir.exists(), "its working copy stays");
    }

    #[tokio::test]
    async fn the_chordinator_cannot_be_fired_and_unknown_agents_are_not_found() {
        let e = env().await;
        let c = e.d.store().list_agents(Some(e.cat.id)).unwrap().into_iter().find(is_builtin).expect("every project has one");
        let err = e.fire(c.id, Some("nope")).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert!(err.message.contains("can't be let go"), "{}", err.message);
        assert!(e.record(c.id).meta.fired.is_none());
        assert_eq!(e.fire(AgentId::new(), None).await.unwrap_err().code, ErrorCode::NotFound);
        assert_eq!(e.d.request(Request::RehireAgent { agent: AgentId::new() }).await.unwrap_err().code, ErrorCode::NotFound);
        let a = e.spawn("atlas").await;
        assert_eq!(e.d.request(Request::RehireAgent { agent: a.id }).await.unwrap_err().code, ErrorCode::Conflict, "not let go");
    }

    #[tokio::test]
    async fn children_go_with_their_parent_and_come_back_only_for_that_reason() {
        let e = env().await;
        let p = e.spawn("boss").await;
        let c1 = e.spawn_child_of("kid-one", &p).await;
        let c2 = e.spawn_child_of("kid-two", &p).await;
        let g = e.spawn_child_of("grandkid", &c1).await;
        // kid-two was let go earlier for its own reason.
        e.fire(c2.id, Some("slow")).await.unwrap();

        e.fire(p.id, Some("restructuring")).await.unwrap();
        for id in [p.id, c1.id, g.id] {
            assert!(e.record(id).meta.fired.is_some(), "{id:?}");
        }
        let f = e.record(c1.id).meta.fired.unwrap();
        assert_eq!((f.reason.as_str(), f.by.as_deref()), ("its parent was let go", Some("boss")));
        assert!(e.texts(c1.room).iter().any(|t| t == "@kid-one was let go: its parent was let go"));
        assert_eq!(e.record(c2.id).meta.fired.unwrap().reason, "slow", "not overwritten");

        e.d.request(Request::RehireAgent { agent: p.id }).await.unwrap();
        for id in [p.id, c1.id, g.id] {
            assert!(e.record(id).meta.fired.is_none(), "{id:?}");
        }
        assert!(e.record(c2.id).meta.fired.is_some(), "fired for its own reason: stays");
        assert!(e.on(c2.id).await.is_err());
    }

    #[tokio::test]
    async fn fire_child_is_for_the_callers_own_children_only() {
        let e = env().await;
        let p = e.spawn("boss").await;
        let kid = e.spawn_child_of("kid", &p).await;
        let other = e.spawn("stranger").await;
        let rival = e.spawn("rival").await;
        let cousin = e.spawn_child_of("cousin", &rival).await;
        let ctx = |a: &AgentInfo| AgentCtx::from_info(a);

        // Not its child: its parent, another agent's child, a stranger, the Chordinator, nobody, nothing.
        for (caller, target) in [(&kid, "boss"), (&p, "cousin"), (&p, "@stranger"), (&p, "chordinator"), (&p, "nobody"), (&p, "  ")] {
            assert!(fire_child(e.core(), &ctx(caller), target, "reason").await.is_err(), "{target}");
        }
        for id in [p.id, kid.id, other.id, cousin.id] {
            assert!(e.record(id).meta.fired.is_none());
        }

        let info = fire_child(e.core(), &ctx(&p), "@Kid", "  produced nothing  ").await.unwrap();
        assert_eq!((info.agent, info.name.as_str(), info.status.as_str()), (kid.id, "kid", "fired"));
        assert_eq!((info.provider.as_str(), info.model.as_str()), ("custom:mock", "mock"));
        let f = e.record(kid.id).meta.fired.unwrap();
        assert_eq!((f.reason.as_str(), f.by.as_deref()), ("produced nothing", Some("boss")));
        assert!(e.texts(kid.room).iter().any(|t| t == "@kid was let go: produced nothing"));
        assert!(fire_child(e.core(), &ctx(&p), "kid", "again").await.is_err(), "already let go");
        assert!(e.record(p.id).meta.fired.is_none(), "the parent is untouched");
    }
}
