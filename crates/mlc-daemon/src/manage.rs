//! Room and agent management (GUI port, `mlc_protocol::manage`): rename and
//! delete forum posts, delete one message, clear a conversation, edit and
//! remove agents. Every request here runs detached (a client that goes away
//! can't stop it halfway) and, where actors start or stop, under
//! `core.lifecycle`.
//!
//! * **RenameThread**: a trimmed, non-empty title → `ThreadUpserted`.
//! * **DeleteThread**: `DeleteChannel` for one post. Refused where the
//!   built-in `@chordinator` lives. The post's agents get their pending
//!   permissions denied and their actors stopped (sub-zero releases what their
//!   processes left); what their working copies still hold is committed to
//!   their branches, which stay; working copies and per-task dirs are removed
//!   and the records deleted (`AgentRemoved` each), then `ThreadDeleted`.
//!   Work that can't be committed is never deleted: the working copy is moved
//!   to `kept/<name>-<id>-<ms>` in the project's data dir, and a system notice
//!   in the project's default text channel (`#general`, else the first text
//!   channel) gives the error and the path.
//! * **DeleteMessage**: pending permission cards it holds are denied. A
//!   message still streaming has its turn cancelled first (and whatever that
//!   turn waits on denied) and is waited for (bounded), so `MessageFinished`
//!   comes before `MessageDeleted` and no late write brings it back. Agents'
//!   backend context is not rewritten (a chat-loop agent keeps the message in
//!   the conversation it holds; Claude Code keeps its session). The dispatch
//!   ledger keeps the message, so a turn still answering it can't hand it to
//!   an agent it already reached.
//! * **ClearRoom**: every message of the room goes. The agents living there
//!   get their pending permissions denied and their running actors stopped
//!   (the turn is cancelled, the backend process ends); their backend sessions
//!   are reset and the actors that ran start again, so the next turn starts
//!   from an empty conversation (chat loop: empty history; Claude Code: a new
//!   session). Then `RoomCleared`. Memory records written from it stay. An
//!   actor that doesn't stop in time (4 × `cfg.stop_timeout`) is not started
//!   again beside itself: the agent stays offline and a notice says so.
//! * **UpdateAgent**: name, provider, model, reasoning effort. Refused while
//!   the agent is busy (or has a message waiting). Names are unique per
//!   project by `mention::handle`, `@chordinator` can't be renamed and no
//!   other agent can take that name. A new provider must be available; an
//!   empty model (or a new provider without a model) means the provider's
//!   default. Pragma is refused where the agent cannot be on it, and a change
//!   that takes it away says so (docs/specs/pragma.md section 2). A running actor is restarted on the new spec (record, working
//!   copy, branch and history stay); a new provider also resets the backend
//!   session. `AgentUpserted`, plus a system notice in the agent's room. If
//!   the actor doesn't stop in time, nothing is changed (`Unavailable`; the
//!   agent is offline then).
//! * **RemoveAgent**: like an agent of a deleted post (above), for one agent;
//!   its room and its messages stay. `@chordinator` is refused. The actor is
//!   waited for (4 × `cfg.stop_timeout`, then removed anyway: its late state
//!   changes can't bring the record back). The notice about kept work goes to
//!   the agent's room.

use crate::agents::text_message;
use crate::core::{AgentRt, Core, RpcResult};
use crate::handlers::detached;
use crate::lifecycle::{is_builtin, is_builtin_name};
use crate::routing::at_name;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention;
use mlc_protocol::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

/// How long a cancelled turn may take to finish its message.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    let c = core.clone();
    detached(async move {
        Ok(match req {
            Request::RenameThread { id, title } => Response::Thread(rename_thread(&c, id, &title)?),
            Request::DeleteThread { id } => {
                delete_thread(&c, id).await?;
                Response::Ok
            }
            Request::DeleteMessage { id } => {
                delete_message(&c, id).await?;
                Response::Ok
            }
            Request::ClearRoom { room } => {
                clear_room(&c, room).await?;
                Response::Ok
            }
            Request::UpdateAgent { id, patch } => Response::Agent(update_agent(&c, id, patch).await?),
            Request::RemoveAgent { id } => {
                remove_agent(&c, id).await?;
                Response::Ok
            }
            other => return Err(RpcError::internal(format!("not a management request: {other:?}"))),
        })
    })
    .await
}

// ───────────────────────────── posts ─────────────────────────────

pub(crate) fn rename_thread(core: &Core, id: ThreadId, title: &str) -> RpcResult<ForumThread> {
    let title = title.trim();
    if title.is_empty() {
        return Err(RpcError::bad_request("thread title is empty"));
    }
    let th = core.store.rename_thread(id, title)?;
    core.publish(Event::ThreadUpserted(th.clone()));
    Ok(th)
}

pub(crate) async fn delete_thread(core: &Arc<Core>, id: ThreadId) -> RpcResult<()> {
    let th = core.store.get_thread(id)?.ok_or_else(|| RpcError::not_found(format!("thread {id}")))?;
    let room = Room::thread(th.channel, id);
    let _guard = core.lifecycle.lock().await;
    let agents = core.store.agents_in_room(room)?;
    // Never the case today (the coordinator has its own channel), but it is always present.
    if let Some(a) = agents.iter().find(|a| is_builtin(a)) {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!("\"{}\" can't be deleted: it is where {} lives, and every project keeps its coordinator", th.title, at_name(&a.spec.name)),
        ));
    }
    let ids: Vec<AgentId> = agents.iter().map(|a| a.id).collect();
    core.deny_pending_of(th.category, &ids, "the post was deleted");
    core.stop_agents_where(|a| a.room == room).await;
    let kept = futures::future::join_all(agents.iter().map(|a| core.discard_agent_files(a))).await;
    core.erase_room_messages(room)?;
    // Cascades: the post's agents (and their permission requests) go with it.
    core.store.delete_thread(id)?;
    for a in &agents {
        core.forget_agent(a.id);
        core.publish(Event::AgentRemoved { id: a.id, category: th.category });
    }
    core.publish(Event::ThreadDeleted { id, forum: th.channel, category: th.category });
    // Work that could not be saved was kept. The post is gone, so the notice
    // goes to the project's default text channel.
    for (a, k) in agents.iter().zip(kept) {
        let Some(k) = k else { continue };
        tell_project(core, th.category, &k.notice(&a.spec.name));
    }
    tracing::info!("deleted post \"{}\" ({id}) with {} agent(s)", th.title, agents.len());
    Ok(())
}

/// Say something as the system in the project's default text channel (the room it is about is gone).
pub(crate) fn tell_project(core: &Core, category: CategoryId, text: &str) {
    match default_text_room(core, category) {
        Some(r) => core.publish(Event::MessageCreated(text_message(category, r, Author::System, text))),
        None => tracing::warn!("no text channel in category {category} to say: {text}"),
    }
}

/// The project's default text channel: `#general`, else its first text channel.
fn default_text_room(core: &Core, category: CategoryId) -> Option<Room> {
    let channels = core.store.list_channels(category).ok()?;
    let text = || channels.iter().filter(|c| c.kind == ChannelKind::Text);
    text().find(|c| c.name == "general").or_else(|| text().next()).map(|c| Room::channel(c.id))
}

// ───────────────────────────── messages ─────────────────────────────

/// Pending permission requests shown in a message.
fn pending_cards(msg: &Message) -> Vec<PermissionId> {
    msg.parts
        .iter()
        .filter_map(|p| match p {
            Part::Permission { request } if request.resolution == PermissionResolution::Pending => Some(request.id),
            _ => None,
        })
        .collect()
}

/// Cancel the turns of `rts` and wait (at most [`SETTLE_TIMEOUT`]) until
/// none of `messages` is streaming any more (the store has their final form,
/// and later deltas or checkpoints have nothing to write).
async fn cancel_and_settle(core: &Core, rts: &[Arc<AgentRt>], messages: &[MessageId]) {
    // Subscribed before cancelling: the finish can't be missed.
    let mut rx = core.signals.subscribe();
    for rt in rts {
        rt.handle.cancel();
    }
    let settled = async {
        while messages.iter().any(|m| core.live_message(*m).is_some()) {
            match rx.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
        }
    };
    if tokio::time::timeout(SETTLE_TIMEOUT, settled).await.is_err() {
        tracing::warn!("{} cancelled message(s) still streaming after {SETTLE_TIMEOUT:?}; removing them anyway", messages.len());
    }
}

pub(crate) async fn delete_message(core: &Arc<Core>, id: MessageId) -> RpcResult<()> {
    let live = core.live_message(id);
    let streaming = live.is_some();
    let msg = match live {
        Some(m) => m,
        None => core.store.get_message(id)?.ok_or_else(|| RpcError::not_found(format!("message {id}")))?,
    };
    let reason = "the message was deleted";
    core.deny_permissions(&pending_cards(&msg), reason);
    // Only a message streaming now has a turn to cancel (a row left
    // `Streaming` by a crash has none).
    if streaming {
        let author = match msg.author {
            Author::Agent(a) => Some(a),
            _ => None,
        };
        // The turn writing it: the one streaming into it, else its author's
        // (unless that one streams into another message).
        let current = core.agents.read().values().find(|rt| rt.handle.current_message() == Some(id)).cloned();
        let author_rt = || author.and_then(|a| core.agent_rt(a)).filter(|rt| rt.handle.current_message().is_none());
        if let Some(rt) = current.or_else(author_rt) {
            // Whatever that turn waits on (Claude Code asks outside the message).
            core.deny_pending_of(msg.category, &[rt.handle.id()], reason);
            cancel_and_settle(core, &[rt], &[id]).await;
        }
    }
    core.erase_message(id)?;
    crate::spawn::request_deleted(core, id);
    // The dispatch ledger keeps the message: a turn still answering it must
    // not hand it to an agent it already reached (bounded, ids never return).
    core.publish(Event::MessageDeleted { id, category: msg.category, room: msg.room });
    Ok(())
}

pub(crate) async fn clear_room(core: &Arc<Core>, room: Room) -> RpcResult<()> {
    let category = core.room_category(room)?;
    let reason = "the conversation was cleared";
    let _guard = core.lifecycle.lock().await;
    let residents = core.store.agents_in_room(room)?;
    let mut ids: Vec<AgentId> = residents.iter().map(|a| a.id).collect();
    // Turns of agents living elsewhere that stream into this room are only
    // cancelled (not expected: agents answer in their own room).
    let residents_n = ids.len();
    let mut visitors: Vec<Arc<AgentRt>> = Vec::new();
    let mut visiting: Vec<MessageId> = Vec::new();
    for m in core.live_in_room(room) {
        let Author::Agent(a) = m.author else { continue };
        // (No actor: nothing to cancel; the erase drops the leftover.)
        if ids[..residents_n].contains(&a) || core.agent_rt(a).is_none() {
            continue;
        }
        visiting.push(m.id);
        if !ids.contains(&a)
            && let Some(rt) = core.agent_rt(a)
        {
            ids.push(a);
            visitors.push(rt);
        }
    }
    core.deny_pending_of(category, &ids, reason);
    // A load that was half done is not carried over a cleared conversation (docs/specs/skills.md section 4).
    crate::skills::conversation_cleared(core, &ids);
    if !visitors.is_empty() {
        cancel_and_settle(core, &visitors, &visiting).await;
    }
    let paused = futures::future::join_all(residents.iter().map(|a| core.pause_actor(a.id))).await;
    let n = core.erase_room_messages(room)?;
    for a in &residents {
        if let Err(e) = core.store.set_backend_session(a.id, None)
            && !e.is_not_found()
        {
            tracing::warn!("reset the backend session of agent {:?}: {e}", a.id);
        }
        // A forked copy's context describes the conversation that is gone.
        core.forget_fork_context(a.id);
        crate::resume::forget_requests(core, a.id);
        crate::usage::conversation_cleared(core, a.id);
        crate::spawn::conversation_cleared(core, a.id);
    }
    core.publish(Event::RoomCleared { category, room });
    for (a, p) in residents.iter().zip(paused) {
        let Some(last) = p.last else { continue };
        if !p.exited {
            // Never two actors at once: it stays offline until it is turned on again.
            tracing::warn!("agent {:?} did not stop in time; not restarting it after clearing its room", a.id);
            let text = format!(
                "{} did not stop in time, so it stays offline. Turn it on again once its last turn has ended.",
                at_name(&a.spec.name)
            );
            core.publish(Event::MessageCreated(text_message(category, room, Author::System, &text)));
            continue;
        }
        if let Err(e) = core.resume_actor(last.id, &last).await {
            tracing::warn!("agent {:?} after clearing its room: {}", last.id, e.message);
        }
    }
    tracing::info!("cleared {n} message(s) of room {room:?} in category {category}");
    Ok(())
}

// ───────────────────────────── agents ─────────────────────────────

/// A system notice that says what changed (`None` when nothing people see did).
fn change_notice(before: &AgentSpec, after: &AgentSpec) -> Option<String> {
    let mut out = Vec::new();
    if before.name != after.name {
        out.push(format!("This agent is now called {} (it was {}).", at_name(&after.name), at_name(&before.name)));
    }
    if before.provider != after.provider || before.model != after.model || before.reasoning_effort != after.reasoning_effort {
        let effort = match after.reasoning_effort.as_deref() {
            Some("none") => " with thinking off".to_string(),
            Some("on") => " with thinking on".to_string(),
            e if is_pragma(e) => " with Pragma on".to_string(),
            Some(e) => format!(" with {e} reasoning effort"),
            None => String::new(),
        };
        out.push(format!("It now uses {}/{}{effort}.", after.provider, after.model));
    }
    if before.provider != after.provider {
        out.push("Its backend session starts over with the new provider.".to_string());
    }
    out.extend(crate::tuning::tuning_notice(&before.tuning, &after.tuning));
    (!out.is_empty()).then(|| out.join(" "))
}

pub(crate) async fn update_agent(core: &Arc<Core>, id: AgentId, patch: AgentPatch) -> RpcResult<AgentInfo> {
    let _guard = core.lifecycle.lock().await;
    let info = core.agent_info(id)?;

    // ── what changes (validated before anything is touched) ──
    let name = match patch.name.as_deref().map(str::trim) {
        None => None,
        Some(n) if n == info.spec.name => None,
        Some("") => return Err(RpcError::bad_request("agent name is empty")),
        Some(n) => {
            if is_builtin(&info) {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    format!("{} can't be renamed: every project keeps its coordinator under that name", at_name(&info.spec.name)),
                ));
            }
            if is_builtin_name(n) {
                return Err(RpcError::bad_request("@chordinator is built in: every project has one already. Pick another name."));
            }
            let handle = mention::handle(n);
            if handle.is_empty() {
                return Err(RpcError::bad_request(format!("`{n}` can't be @-mentioned: use letters or digits in the name")));
            }
            // Only a new handle can clash (spelling changes of the same one are fine).
            if handle != mention::handle(&info.spec.name)
                && core.store.list_agents(Some(info.category))?.iter().any(|a| a.id != id && mention::handle(&a.spec.name) == handle)
            {
                return Err(RpcError::new(ErrorCode::Conflict, format!("another agent in this project is already called @{handle}")));
            }
            Some(n.to_string())
        }
    };
    let provider = patch.provider.filter(|p| *p != info.spec.provider);
    let target = provider.clone().unwrap_or_else(|| info.spec.provider.clone());
    let wanted_model = patch.model.as_deref().map(str::trim);
    // An empty model, or a new provider without one: the provider's default.
    let default_model = matches!(wanted_model, Some("")) || (wanted_model.is_none() && provider.is_some());
    let backend = if provider.is_some() || default_model {
        Some(core.backend(&target).ok_or_else(|| {
            let mut known: Vec<String> = core.backends.read().keys().map(|p| p.to_string()).collect();
            known.sort();
            RpcError::bad_request(format!("provider `{target}` is not available (available: {})", known.join(", ")))
        })?)
    } else {
        None
    };
    let model = match (wanted_model, &backend) {
        (Some(m), _) if !m.is_empty() => Some(m.to_string()),
        (_, Some(b)) if default_model => Some(core.default_model(&target, b).await),
        _ => None,
    }
    .filter(|m| *m != info.spec.model);
    let mut effort = patch.reasoning_effort.map(|e| e.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
    let tuning = patch.tuning.map(crate::tuning::sanitize_tuning).map(clean_tuning_soul).filter(|t| *t != info.spec.tuning);
    // The stored effort is always one the final model accepts: a new model re-clamps the old choice, a new choice is
    // clamped to the model. What is left of it is what really changes (never a reason to refuse the update).
    let asks_pragma = effort.as_ref().is_some_and(|e| is_pragma(e.as_deref()));
    let had_pragma = is_pragma(info.spec.reasoning_effort.as_deref());
    let mut known = None;
    if provider.is_some() || model.is_some() || effort.is_some() {
        let final_model = model.clone().unwrap_or_else(|| info.spec.model.clone());
        known = crate::tuning::model_info(core, &target, &final_model).await;
        let wanted = match &effort {
            Some(e) => e.clone(),
            None => info.spec.reasoning_effort.clone(),
        };
        effort = Some(crate::tuning::normalize_effort(known.as_ref(), wanted.as_deref())).filter(|e| *e != info.spec.reasoning_effort);
    }
    // Pragma (docs/specs/pragma.md §2): asked for where the agent cannot be on it, the update is refused; a change that
    // only takes it away from an agent that is on it goes through, and the notice says so.
    let mut pragma_off = None;
    if asks_pragma || (had_pragma && effort.is_none()) {
        let mut next = info.spec.clone();
        next.name = name.clone().unwrap_or(next.name);
        next.provider = target.clone();
        next.model = model.clone().unwrap_or(next.model);
        next.tuning = tuning.clone().unwrap_or(next.tuning);
        match crate::pragma::refusal(core, &next, &crate::tuning::load_meta(core, id), known.as_ref()) {
            // Spawning is off for everyone: a stored Pragma stays, and works again once it is on.
            None | Some(pragma::Block::SpawnOff) if had_pragma => {}
            None => {}
            Some(why) if asks_pragma => return Err(RpcError::bad_request(why.reason())),
            Some(why) => {
                effort = Some(None);
                pragma_off = Some(why.reason());
            }
        }
    }
    if name.is_none() && provider.is_none() && model.is_none() && effort.is_none() && tuning.is_none() {
        return Ok(info);
    }

    // ── never in the middle of a turn ──
    let rt = core.agent_rt(id).filter(|rt| rt.handle.is_alive());
    if core.effective_state(&info).lifecycle() == Lifecycle::Busy || rt.as_ref().is_some_and(|rt| rt.handle.has_pending_input()) {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!("{} is busy: change it once its turn is over, or cancel the turn first", info.spec.name),
        ));
    }

    // ── apply: stop a running actor, update the record, start it again ──
    let paused = core.pause_actor(id).await;
    if !paused.exited {
        // Its late state changes would write the old spec back, and a
        // restart would run beside it: nothing is changed.
        return Err(RpcError::new(
            ErrorCode::Unavailable,
            format!("{} did not stop in time, so it was not changed. It is offline now: try again once its last turn has ended.", info.spec.name),
        ));
    }
    let last = paused.last;
    let before = info.spec.clone();
    let updated = core.store.update_agent(id, |a| {
        if let Some(n) = &name {
            a.spec.name = n.clone();
        }
        if let Some(p) = &provider {
            a.spec.provider = p.clone();
        }
        if let Some(m) = &model {
            a.spec.model = m.clone();
        }
        if let Some(e) = &effort {
            a.spec.reasoning_effort = e.clone();
        }
        if let Some(t) = &tuning {
            a.spec.tuning = t.clone();
        }
        if let Some(l) = &last {
            a.input_tokens = a.input_tokens.max(l.input_tokens);
            a.output_tokens = a.output_tokens.max(l.output_tokens);
        }
    });
    let updated = match updated {
        Ok(u) => u,
        Err(e) => {
            // Unchanged: back as it was.
            if let Some(l) = &last
                && let Err(e) = core.resume_actor(id, l).await
            {
                tracing::warn!("agent {id:?} after a failed update: {}", e.message);
            }
            return Err(e.into());
        }
    };
    // Another provider can't resume this one's session.
    if provider.is_some()
        && let Err(e) = core.store.set_backend_session(id, None)
    {
        tracing::warn!("reset the backend session of agent {id:?}: {e}");
    }
    let notice = change_notice(&before, &updated.spec);
    let notice = match pragma_off {
        Some(why) => Some(format!("{} Pragma is off: {why}", notice.unwrap_or_default()).trim_start().to_string()),
        None => notice,
    };
    if let Some(text) = notice {
        core.publish(Event::MessageCreated(text_message(updated.category, updated.room, Author::System, &text)));
    }
    tracing::info!("agent {:?} changed: {:?} → {:?}", id, before, updated.spec);
    match last {
        // The new actor announces itself (`AgentUpserted`, idle).
        Some(last) => core.resume_actor(id, &last).await,
        None => {
            core.publish(Event::AgentUpserted(updated.clone()));
            Ok(updated)
        }
    }
}

pub(crate) async fn remove_agent(core: &Arc<Core>, id: AgentId) -> RpcResult<()> {
    let _guard = core.lifecycle.lock().await;
    let info = core.agent_info(id)?;
    if is_builtin(&info) {
        return Err(RpcError::new(ErrorCode::Conflict, format!("{} can't be removed: every project keeps its coordinator", at_name(&info.spec.name))));
    }
    core.deny_pending_of(info.category, &[id], "the agent was removed");
    if !core.pause_actor(id).await.exited {
        // Its late state changes can't bring the record back (`Core::publish`
        // only updates existing agents), so the removal goes on.
        tracing::warn!("agent {} ({id:?}) did not stop in time; removing it anyway", info.spec.name);
    }
    // Its final record (the stopped actor's).
    let info = core.store.get_agent(id)?.unwrap_or(info);
    let kept = core.discard_agent_files(&info).await;
    // Its permission requests and agent-scoped approvals go with it.
    core.store.delete_agent(id)?;
    core.forget_agent(id);
    core.publish(Event::AgentRemoved { id, category: info.category });
    // Its room stays: that is where the person hears that work was kept.
    if let Some(k) = kept {
        core.publish(Event::MessageCreated(text_message(info.category, info.room, Author::System, &k.notice(&info.spec.name))));
    }
    tracing::info!("removed agent {} ({id:?}); its branch {} stays", info.spec.name, info.branch);
    Ok(())
}

/// A stored soul is always clean (trimmed, no control characters, capped; empty becomes none). The same cleaning is
/// idempotent with `sanitize_tuning`, so it stays right once that one also does it.
fn clean_tuning_soul(mut t: mlc_protocol::tuning::AgentTuning) -> mlc_protocol::tuning::AgentTuning {
    t.soul = t.soul.as_deref().and_then(mlc_protocol::tuning::clean_soul);
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str) -> AgentSpec {
        AgentSpec {
            name: name.into(),
            provider: ProviderId::Custom("mock".into()),
            model: "mock".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        }
    }

    #[test]
    fn notices_say_what_changed() {
        let a = spec("Fix Flaky");
        assert_eq!(change_notice(&a, &a), None);
        let mut b = a.clone();
        b.name = "reviewer".into();
        assert_eq!(change_notice(&a, &b).as_deref(), Some("This agent is now called @reviewer (it was @fix-flaky)."));
        let mut c = a.clone();
        c.model = "big".into();
        c.reasoning_effort = Some("high".into());
        assert_eq!(change_notice(&a, &c).as_deref(), Some("It now uses custom:mock/big with high reasoning effort."));
        let mut d = a.clone();
        d.provider = ProviderId::OpenAi;
        d.model = "gpt".into();
        let text = change_notice(&a, &d).unwrap();
        assert!(text.contains("openai/gpt") && text.contains("session starts over"), "{text}");
        // A permission mode change is not this request's (SetPermissionMode).
        let mut e = a.clone();
        e.permission_mode = PermissionMode::ReadOnly;
        assert_eq!(change_notice(&a, &e), None);
    }
}
