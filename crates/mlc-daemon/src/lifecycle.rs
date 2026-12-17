//! Persistent agents (docs/specs/agentic-ui.md, Part 1): `/agent on|off|status`,
//! the online cap and per-task resources.
//!
//! * **States** are derived from `AgentState` (`AgentState::lifecycle`):
//!   offline (`Stopped`, legacy `Finished`), online-idle (`Idle`), busy
//!   (thinking, running a tool, awaiting permission), error (`Failed`). An
//!   agent is online only while its actor runs; a stored online state without
//!   an actor reads as offline.
//! * **On** (`AgentOn`) starts the actor of an offline agent, or restarts the
//!   one of an agent in error (the retry). Its working copy is opened again
//!   (or materialized from its branch); the backend process starts with the
//!   next message. `deliver` hands it the message that mentioned it.
//! * **Off** (`AgentOff`, `StopAgent`) stops the actor (record, working copy
//!   and branch stay), releases what sub-zero tracks for it and its per-task
//!   build dir and sandbox tmp. A busy agent needs `confirm_busy` (its turn is
//!   cancelled cleanly); `@chordinator` is refused.
//! * **Cap** (`agents.max_online`, default 8; the built-in `@chordinator` is
//!   not counted): bringing one more agent online turns off the least recently
//!   active *idle* agents. Busy agents are never evicted; when only busy ones
//!   are left, the request is refused. Lowering the setting applies at once.
//! * **Activity** (last turn start or end, `/agent on`, spawn) is kept in
//!   memory and in the store (`agents.last_active_ms`), so the LRU order
//!   survives restarts. On restart, the most recently active online agents
//!   come back online up to the cap.
//! * **Idle release** happens in the actor (`AgentOptions::idle_stop`, 10
//!   min): the backend process stops, `process_released` asks sub-zero to end
//!   what it left, and the agent stays online.

use crate::agents::{stop_rt, text_message};
use crate::core::{Core, RpcResult, blocking};
use mlc_agent::{AgentCommand, AgentCtx};
use mlc_protocol::lifecycle::*;
use mlc_protocol::mention;
use mlc_protocol::*;
use mlc_store::Store;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// Is this the built-in coordinator (never turned off, not counted by the cap)?
pub(crate) fn is_builtin(info: &AgentInfo) -> bool { is_builtin_name(&info.spec.name) }

/// Is `name` the built-in coordinator's name?
pub(crate) fn is_builtin_name(name: &str) -> bool { mention::matches(name, CHORDINATOR) }

/// `@handle` of an agent, as people type it.
fn at(info: &AgentInfo) -> String { format!("@{}", mention::handle(&info.spec.name)) }

/// When each agent last started or ended a turn (or was turned on).
#[derive(Default)]
pub(crate) struct Activity {
    inner: Mutex<HashMap<AgentId, (Millis, Lifecycle)>>,
}

impl Activity {
    /// Load the stored activity (at start).
    pub fn load(&self, store: &Store) {
        match store.agents_last_active() {
            Ok(m) => {
                let mut inner = self.inner.lock();
                for (id, ms) in m {
                    inner.entry(id).or_insert((ms, Lifecycle::Offline));
                }
            }
            Err(e) => tracing::warn!("load agent activity: {e}"),
        }
    }

    /// Last activity of `info` (its creation time if it never had any).
    pub fn last_active(&self, info: &AgentInfo) -> Millis {
        self.inner.lock().get(&info.id).map(|(ms, _)| *ms).unwrap_or(info.created_ms).max(info.created_ms)
    }

    /// An agent state was published: a turn starting or ending is activity.
    pub fn observe(&self, store: &Store, info: &AgentInfo) {
        let lc = info.state.lifecycle();
        let now = now_ms();
        let changed = {
            let mut inner = self.inner.lock();
            let e = inner.entry(info.id).or_insert((info.created_ms, Lifecycle::Offline));
            let turn_edge = e.1 != lc && (lc == Lifecycle::Busy || e.1 == Lifecycle::Busy);
            e.1 = lc;
            if turn_edge {
                e.0 = now;
            }
            turn_edge
        };
        if changed {
            persist(store, info.id, now);
        }
    }

    /// The agent was used (turned on, spawned) now.
    pub fn touch(&self, store: &Store, id: AgentId) {
        let now = now_ms();
        self.inner.lock().entry(id).or_insert((now, Lifecycle::OnlineIdle)).0 = now;
        persist(store, id, now);
    }
}

fn persist(store: &Store, id: AgentId, ms: Millis) {
    if let Err(e) = store.set_agent_active(id, ms)
        && !e.is_not_found()
    {
        tracing::debug!("persist activity of agent {id:?}: {e}");
    }
}

impl Core {
    /// The online cap (`agents.max_online`, at least 1).
    pub(crate) fn max_online(&self) -> usize {
        match self.store.get_setting(MAX_ONLINE_SETTING) {
            Ok(Some(v)) => match v.as_u64().filter(|n| *n >= 1) {
                Some(n) => n.min(10_000) as usize,
                None => {
                    tracing::warn!("setting {MAX_ONLINE_SETTING} is not a whole number of at least 1: {v}");
                    DEFAULT_MAX_ONLINE as usize
                }
            },
            _ => DEFAULT_MAX_ONLINE as usize,
        }
    }

    /// The agent's state as people see it: its actor's, or offline when no
    /// actor runs (a stored online state without an actor is not online).
    pub(crate) fn effective_state(&self, info: &AgentInfo) -> AgentState {
        match self.agent_rt(info.id).filter(|rt| rt.handle.is_alive()) {
            Some(rt) => rt.handle.info().state,
            None if info.state.lifecycle().is_online() => AgentState::Stopped,
            None => info.state.clone(),
        }
    }

    /// Resolve an [`AgentRef`]: by id, or by `@name` (handle) in a category.
    pub(crate) fn resolve_agent(&self, agent: &AgentRef) -> RpcResult<AgentInfo> {
        match agent {
            AgentRef::Id { id } => self.agent_info(*id),
            AgentRef::Name { category, name } => {
                let cat = self.category(*category)?;
                let token = name.trim().trim_start_matches('@');
                let hits: Vec<AgentInfo> = self.list_agents(Some(*category))?.into_iter().filter(|a| mention::matches(&a.spec.name, token)).collect();
                match hits.len() {
                    1 => Ok(hits.into_iter().next().expect("one")),
                    0 => Err(RpcError::not_found(format!("no agent named @{} in {}", mention::handle(token), cat.name))),
                    n => Err(RpcError::bad_request(format!(
                        "{n} agents in {} are called @{}; pick one by id ({})",
                        cat.name,
                        mention::handle(token),
                        hits.iter().map(|a| format!("ag_{}", a.id)).collect::<Vec<_>>().join(", ")
                    ))),
                }
            }
        }
    }

    /// One `/agent status` row.
    pub(crate) fn status_entry(&self, info: &AgentInfo) -> AgentStatusEntry {
        let rt = self.agent_rt(info.id).filter(|rt| rt.handle.is_alive());
        let mut agent = match &rt {
            Some(rt) => rt.handle.info(),
            None => info.clone(),
        };
        agent.state = self.effective_state(&agent);
        let lifecycle = agent.state.lifecycle();
        AgentStatusEntry {
            current_task: rt.as_ref().filter(|_| lifecycle == Lifecycle::Busy).and_then(|rt| rt.handle.current_task()),
            last_active_ms: self.activity.last_active(&agent),
            resident: rt.as_ref().is_some_and(|rt| rt.handle.is_resident()),
            builtin: is_builtin(&agent),
            lifecycle,
            agent,
        }
    }

    /// `/agent status`: busy first, then online, error, offline; by name within.
    pub(crate) fn agent_status(&self, category: Option<CategoryId>) -> RpcResult<Vec<AgentStatusEntry>> {
        let mut out: Vec<AgentStatusEntry> = self.list_agents(category)?.iter().map(|a| self.status_entry(a)).collect();
        out.sort_by(|a, b| {
            (a.lifecycle, !a.builtin, mention::handle(&a.agent.spec.name)).cmp(&(b.lifecycle, !b.builtin, mention::handle(&b.agent.spec.name)))
        });
        Ok(out)
    }

    /// Online agents that count against the cap (not built-in), excluding `except`.
    fn counted_online(&self, except: Option<AgentId>) -> Vec<AgentInfo> {
        let rts: Vec<_> = self.agents.read().values().cloned().collect();
        rts.iter()
            .filter(|rt| rt.handle.is_alive() && Some(rt.handle.id()) != except)
            .map(|rt| rt.handle.info())
            .filter(|i| i.state.lifecycle().is_online() && !is_builtin(i))
            .collect()
    }

    /// Make room for one more online agent (`incoming`, if it already exists):
    /// turn off the least recently active idle agents beyond the cap. Busy
    /// agents are never evicted: if they alone fill the cap, nothing changes
    /// and the reason is returned. Call with `self.lifecycle` held.
    pub(crate) async fn make_room(self: &Arc<Self>, incoming: Option<AgentId>) -> Result<Vec<AgentId>, String> {
        let cap = self.max_online();
        self.evict_beyond(cap.saturating_sub(1), incoming).await
    }

    /// Turn off least recently active idle agents until at most `keep` are
    /// online (busy ones count but are never evicted). Errs, evicting
    /// nothing, when the busy agents alone are more than `keep`.
    async fn evict_beyond(self: &Arc<Self>, keep: usize, except: Option<AgentId>) -> Result<Vec<AgentId>, String> {
        let online = self.counted_online(except);
        let Some(excess) = online.len().checked_sub(keep).filter(|n| *n > 0) else { return Ok(Vec::new()) };
        let mut idle: Vec<&AgentInfo> = online.iter().filter(|i| i.state.lifecycle() == Lifecycle::OnlineIdle).collect();
        if idle.len() < excess {
            let cap = self.max_online();
            return Err(format!(
                "{} agents are online and {} of them are busy (limit {cap}): turn one off with /agent off, or raise {MAX_ONLINE_SETTING}",
                online.len(),
                online.len() - idle.len()
            ));
        }
        idle.sort_by_key(|i| self.activity.last_active(i));
        let cap = self.max_online();
        let mut evicted = Vec::new();
        for info in idle.into_iter().take(excess) {
            // It may have started a turn since: never evict a busy agent.
            if self.agent_rt(info.id).is_some_and(|rt| rt.handle.info().state.lifecycle() == Lifecycle::Busy) {
                continue;
            }
            let notice = format!(
                "{} was turned off to stay within the limit of {cap} online agents (it was the least recently active). Its work and history stay; bring it back with `/agent on {}`.",
                info.spec.name,
                at(info)
            );
            if let Err(e) = self.turn_off(info.id, Some(notice)).await {
                tracing::warn!("evict agent {:?}: {e}", info.id);
                continue;
            }
            tracing::info!("agent {} ({:?}) evicted (online cap {cap})", info.spec.name, info.id);
            evicted.push(info.id);
        }
        Ok(evicted)
    }

    /// Take an agent offline: stop its actor (record, working copy and branch
    /// stay), release its per-task dirs, post `notice` in its room.
    pub(crate) async fn turn_off(self: &Arc<Self>, id: AgentId, notice: Option<String>) -> RpcResult<()> {
        let info = self.agent_info(id)?;
        self.stop_agent(id).await?;
        self.release_task_dirs(&AgentCtx::from_info(&info)).await;
        if let Some(text) = notice {
            self.publish(Event::MessageCreated(text_message(info.category, info.room, Author::System, &text)));
        }
        Ok(())
    }

    /// The per-task build dir and sandbox `$TMPDIR` of an agent (at the end of
    /// a task and when it goes offline; recreated on first use). Its working
    /// copy and branch stay.
    pub(crate) async fn release_task_dirs(&self, ctx: &AgentCtx) {
        let dirs = [self.cfg.target_dir(ctx.category, ctx.agent), crate::env::sandbox_tmp(&self.cfg, ctx)];
        let _ = blocking(move || {
            for d in dirs {
                match std::fs::remove_dir_all(&d) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => tracing::warn!("release {}: {e}", d.display()),
                }
            }
            Ok(())
        })
        .await;
    }

    /// `AgentOn`: bring an agent online (start it if offline, restart it if in
    /// error), within the online cap; then deliver `deliver` to it.
    pub(crate) async fn agent_on(self: &Arc<Self>, agent: &AgentRef, deliver: Option<MessageId>) -> RpcResult<AgentSwitch> {
        let _guard = self.lifecycle.lock().await;
        let info = self.resolve_agent(agent)?;
        let message = match deliver {
            Some(id) => {
                let m = self.live_message(id).map(Ok).unwrap_or_else(|| self.store.get_message(id)?.ok_or_else(|| RpcError::not_found(format!("message {id}"))))?;
                if m.category != info.category {
                    return Err(RpcError::bad_request("that message is in another project"));
                }
                Some(m)
            }
            None => None,
        };
        let state = self.effective_state(&info);
        if state.lifecycle().is_online() {
            if let Some(m) = &message {
                self.deliver(info.id, m);
            }
            return Ok(AgentSwitch { status: self.status_entry(&info), outcome: SwitchOutcome::Unchanged });
        }
        if self.backend(&info.spec.provider).is_none() {
            let error = format!("provider {} is not available", info.spec.provider);
            self.fail(&info, &error);
            return Err(RpcError::new(ErrorCode::Unavailable, format!("{} can't come online: {error}", info.spec.name)));
        }
        let evicted = if is_builtin(&info) {
            Vec::new()
        } else {
            match self.make_room(Some(info.id)).await {
                Ok(e) => e,
                Err(reason) => return Ok(AgentSwitch { status: self.status_entry(&info), outcome: SwitchOutcome::Refused { reason } }),
            }
        };
        // An agent in error may still have its actor: retry from a fresh one.
        let old = self.agents.write().remove(&info.id);
        if let Some(rt) = old {
            stop_rt(&rt).await;
        }
        let mut stored = self.store.get_agent(info.id)?.ok_or_else(|| RpcError::not_found(format!("agent {}", info.id)))?;
        // Keep the live counters the stopped actor had.
        stored.input_tokens = stored.input_tokens.max(info.input_tokens);
        stored.output_tokens = stored.output_tokens.max(info.output_tokens);
        if let Err(error) = self.restore_one(stored.clone()).await {
            self.fail(&stored, &error);
            return Err(RpcError::new(ErrorCode::Unavailable, format!("{} can't come online: {error}", stored.spec.name)));
        }
        self.activity.touch(&self.store, info.id);
        if let Some(m) = &message {
            self.deliver(info.id, m);
        }
        let info = self.agent_info(info.id)?;
        Ok(AgentSwitch { status: self.status_entry(&info), outcome: SwitchOutcome::Done { evicted } })
    }

    /// `AgentOff`: take an agent offline (see the module docs).
    pub(crate) async fn agent_off(self: &Arc<Self>, agent: &AgentRef, confirm_busy: bool) -> RpcResult<AgentSwitch> {
        let _guard = self.lifecycle.lock().await;
        let info = self.resolve_agent(agent)?;
        if is_builtin(&info) {
            let reason = format!("{} can't be turned off: it coordinates this project", at(&info));
            return Ok(AgentSwitch { status: self.status_entry(&info), outcome: SwitchOutcome::Refused { reason } });
        }
        let entry = self.status_entry(&info);
        match entry.lifecycle {
            Lifecycle::Offline => return Ok(AgentSwitch { status: entry, outcome: SwitchOutcome::Unchanged }),
            Lifecycle::Busy if !confirm_busy => {
                let doing = entry.current_task.as_deref().map(|t| format!(" on \"{t}\"")).unwrap_or_default();
                let reason = format!(
                    "{} is busy{doing}. Turning it off cancels that work (anything already committed stays). Confirm to turn it off anyway.",
                    info.spec.name
                );
                return Ok(AgentSwitch { status: entry, outcome: SwitchOutcome::NeedsConfirm { reason } });
            }
            _ => {}
        }
        self.turn_off(info.id, None).await?;
        let info = self.agent_info(info.id)?;
        Ok(AgentSwitch { status: self.status_entry(&info), outcome: SwitchOutcome::Done { evicted: Vec::new() } })
    }

    /// The online cap changed: evict idle agents beyond it. Busy agents stay
    /// (they count, so fewer idle ones remain).
    pub(crate) async fn apply_online_cap(self: &Arc<Self>) {
        let _guard = self.lifecycle.lock().await;
        let busy = self.counted_online(None).iter().filter(|i| i.state.lifecycle() == Lifecycle::Busy).count();
        if let Err(reason) = self.evict_beyond(self.max_online().max(busy), None).await {
            tracing::warn!("online cap: {reason}");
        }
    }

    /// Record an error state (bringing the agent online failed).
    fn fail(&self, info: &AgentInfo, error: &str) {
        match self.store.update_agent(info.id, |a| a.state = AgentState::Failed { error: error.to_string() }) {
            Ok(a) => self.publish(Event::AgentUpserted(a)),
            Err(e) => tracing::warn!("update agent {:?}: {e}", info.id),
        }
    }

    /// Hand a posted message to an online agent: the text with its mention
    /// tokens taken out, from the message's author.
    fn deliver(&self, id: AgentId, m: &Message) {
        let Some(rt) = self.agent_rt(id) else { return };
        let text = m.text();
        let body = mention::parse(&text).body;
        let text = if body.trim().is_empty() { text } else { body };
        rt.handle.send(AgentCommand::UserMessage { text, author: m.author, message: Some(m.id) });
    }

    /// A message reached a room whose agents are not online: say how to bring
    /// them back (nothing is dropped; the message stays in the room).
    pub(crate) fn notify_not_online(&self, category: CategoryId, room: Room) {
        let agents = match self.store.agents_in_room(room) {
            Ok(a) => a,
            Err(e) => {
                tracing::debug!("agents in room: {e}");
                return;
            }
        };
        for a in agents {
            let text = match self.effective_state(&a) {
                AgentState::Failed { error } => {
                    format!("{} stopped on an error ({error}). Retry with `/agent on {}`.", a.spec.name, at(&a))
                }
                s if s.lifecycle() == Lifecycle::Offline => {
                    format!("{} is offline and did not get this message. Bring it online with `/agent on {}`.", a.spec.name, at(&a))
                }
                _ => continue,
            };
            self.publish(Event::MessageCreated(text_message(category, room, Author::System, &text)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_is_matched_by_handle() {
        assert!(is_builtin_name("chordinator") && is_builtin_name("Chordinator"));
        assert!(!is_builtin_name("chordinator-2") && !is_builtin_name("planner"));
    }
}
