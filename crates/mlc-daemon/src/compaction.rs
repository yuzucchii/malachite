//! Compaction, server side (docs/specs/providers.md §9).
//!
//! * `SummarizeAgent` ([`compact_now`]): the agent's actor has no "summarize" command and its mailbox is frozen, so
//!   the request is a one-shot flag in the settings table (`agent.<id>.summarize_next`) that the next turn's
//!   effective compaction policy takes with [`take_summarize_next`] and treats as "compact before this request",
//!   plus a short system notice that starts that turn when the agent is idle.
//! * The rolling summary of an agent is kept in the settings table (`agent.<id>.summary`, [`StoredSummary`]); the
//!   messages themselves are never touched.
//! * The `claude` CLI compacts by itself; its threshold follows the policy through the session's environment.

use crate::core::{Core, RpcResult};
use anyhow::{Result, bail};
use mlc_agent::{AgentCommand, AgentCtx};
use mlc_llm::Backend;
use mlc_protocol::tuning::settings::agent_summary;
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

/// A stored summary may take this much room as JSON. It is a few thousand tokens at most (the engine writes it to a
/// budget); anything bigger is a bug or a hand edit and would bloat every request of the agent.
pub(crate) const MAX_SUMMARY_BYTES: usize = 64 * 1024;

/// One-shot request to summarize before the agent's next model call (`true` while pending).
pub(crate) fn summarize_next_key(agent: AgentId) -> String { format!("agent.{agent}.summarize_next") }

/// The system notice that starts the turn in which the summary is made. It tells the agent only what it needs: the
/// notice is part of its conversation.
const NOTICE: &str = "The earlier conversation is being summarized now, at a person's request. Nothing else changed: carry on with what you were doing, or reply with one short line if nothing is pending.";

/// Package N3's effective policy calls this once per turn: was a summary asked for since the last one? The request is
/// consumed (a second call answers false), so one `SummarizeAgent` summarizes once. The delete decides who got it
/// when two turns race.
pub(crate) fn take_summarize_next(core: &Core, agent: AgentId) -> bool {
    let key = summarize_next_key(agent);
    match core.store.get_setting(&key) {
        Ok(Some(serde_json::Value::Bool(true))) => match core.store.delete_setting(&key) {
            Ok(deleted) => deleted,
            Err(e) => {
                tracing::warn!("consume the summary request of agent {agent:?}: {e}");
                false
            }
        },
        Ok(Some(_)) => {
            // Not ours (a hand edit): drop it so it cannot linger.
            let _ = core.store.delete_setting(&key);
            false
        }
        Ok(None) => false,
        Err(e) => {
            tracing::warn!("read the summary request of agent {agent:?}: {e}");
            false
        }
    }
}

pub(crate) async fn compact_now(core: &Arc<Core>, agent: AgentId) -> RpcResult<Response> {
    let info = core.store.get_agent(agent)?.ok_or_else(|| RpcError::not_found("agent"))?;
    // The claude CLI runs its own loop: there is no prompt of ours to summarize, and it compacts at its own threshold.
    if info.spec.provider == ProviderId::ClaudeCode || matches!(core.backend(&info.spec.provider), Some(Backend::Agent(_))) {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!("{} runs on Claude Code, which compacts its own conversation (type /compact in its session); Malachite has no summary to make for it", info.spec.name),
        ));
    }
    crate::quiesce::refuse_if_quiesced(core)?;
    let rt = core
        .agent_rt(agent)
        .filter(|rt| rt.handle.is_alive())
        .ok_or_else(|| RpcError::new(ErrorCode::Conflict, format!("{} is offline: bring it online first", info.spec.name)))?;

    core.store.set_setting(&summarize_next_key(agent), &serde_json::Value::Bool(true))?;

    // Busy, or something already waits in its mailbox: the next turn takes the request by itself. Only an idle agent
    // needs a turn started for it, and not one whose workflow has it wait.
    let idle = matches!(rt.handle.info().state, AgentState::Idle) && !rt.handle.has_pending_input() && !crate::workflow::stands(core, agent);
    if idle {
        let msg = crate::agents::text_message(info.category, info.room, Author::System, NOTICE);
        core.publish(Event::MessageCreated(msg.clone()));
        if !rt.handle.send(AgentCommand::UserMessage { text: NOTICE.to_string(), author: Author::System, message: Some(msg.id) }) {
            // The actor ended between the check and the send: nothing will take the request.
            if let Err(e) = core.store.delete_setting(&summarize_next_key(agent)) {
                tracing::debug!("withdraw the summary request of agent {agent:?}: {e}");
            }
            return Err(RpcError::new(ErrorCode::Conflict, format!("{} just went offline", info.spec.name)));
        }
    }
    Ok(Response::Ok)
}

/// Agents whose corrupt summary was already logged: a restart loop must not fill the log.
fn warned() -> &'static Mutex<HashSet<AgentId>> {
    static WARNED: OnceLock<Mutex<HashSet<AgentId>>> = OnceLock::new();
    WARNED.get_or_init(Default::default)
}

pub(crate) async fn load_summary(core: &Arc<Core>, ctx: &AgentCtx) -> Result<Option<StoredSummary>> {
    let Some(value) = core.store.get_setting(&agent_summary(&ctx.agent))? else { return Ok(None) };
    // A summary that does not parse, or is bigger than a save would have allowed, is not trusted: the agent starts
    // from its messages instead, and the next compaction writes a good one over it.
    let parsed = serde_json::from_value::<StoredSummary>(value).map_err(|e| e.to_string()).and_then(|s| {
        if s.text.len() > MAX_SUMMARY_BYTES { Err(format!("{} bytes of text", s.text.len())) } else { Ok(s) }
    });
    match parsed {
        Ok(s) => Ok(Some(s)),
        Err(why) => {
            if warned().lock().insert(ctx.agent) {
                tracing::warn!("the stored summary of agent {:?} is unusable ({why}); starting from its messages", ctx.agent);
            }
            Ok(None)
        }
    }
}

pub(crate) async fn save_summary(core: &Arc<Core>, ctx: &AgentCtx, s: StoredSummary) -> Result<()> {
    let value = serde_json::to_value(&s)?;
    let size = serde_json::to_vec(&value)?.len();
    if size > MAX_SUMMARY_BYTES {
        bail!("the summary of agent {:?} is {size} bytes, over the {MAX_SUMMARY_BYTES} byte limit; not stored", ctx.agent);
    }
    core.store.set_setting(&agent_summary(&ctx.agent), &value)?;
    // A good one is stored: a later corruption is news again.
    warned().lock().remove(&ctx.agent);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DaemonConfig;
    use std::time::Duration;

    async fn core_in(dir: &std::path::Path) -> Arc<Core> {
        let store = mlc_store::Store::open(dir.join("t.db")).unwrap();
        let auth = mlc_auth::AuthManager::new(vec![], Arc::new(mlc_auth::MemoryTokenStore::new()));
        let mut cfg = DaemonConfig::with_data_dir(dir.join("data"));
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        cfg.sandbox = false;
        let backends = crate::backends::build_backends(&cfg, &auth, &[]);
        Arc::new(Core::new(cfg, store, mlc_policy::Policy::new(), auth, backends))
    }

    fn spec(name: &str, provider: ProviderId) -> AgentSpec {
        AgentSpec {
            name: name.into(),
            provider,
            model: "echo".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        }
    }

    async fn category(core: &Arc<Core>, dir: &std::path::Path) -> Category {
        let root = dir.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        crate::ops::create_category(core, "p", root).await.unwrap()
    }

    fn ctx_of(info: &AgentInfo) -> AgentCtx { AgentCtx::from_info(info) }

    fn summary(text: &str) -> StoredSummary {
        StoredSummary { upto: Some(MessageId::new()), text: text.into(), tokens: 12, replaced_tokens: 900, created_ms: 5, generation: 2 }
    }

    #[tokio::test]
    async fn summary_round_trips_and_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path()).await;
        let cat = category(&core, dir.path()).await;
        let info = core.spawn_agent(cat.id, spec("alpha", ProviderId::Custom("mock".into())), AgentPlacement::NewChannel, None).await.unwrap();
        let ctx = ctx_of(&info);

        assert_eq!(load_summary(&core, &ctx).await.unwrap(), None);
        let s = summary("the work so far");
        save_summary(&core, &ctx, s.clone()).await.unwrap();
        assert_eq!(load_summary(&core, &ctx).await.unwrap(), Some(s.clone()));

        // Too big: refused, and the earlier summary stays.
        let big = summary(&"x".repeat(MAX_SUMMARY_BYTES));
        let err = save_summary(&core, &ctx, big).await.unwrap_err().to_string();
        assert!(err.contains("limit"), "{err}");
        assert_eq!(load_summary(&core, &ctx).await.unwrap(), Some(s));

        // Just under the cap is fine (the JSON around the text counts).
        let fits = summary(&"y".repeat(MAX_SUMMARY_BYTES - 512));
        save_summary(&core, &ctx, fits.clone()).await.unwrap();
        assert_eq!(load_summary(&core, &ctx).await.unwrap(), Some(fits));
    }

    #[tokio::test]
    async fn corrupt_or_oversized_values_load_as_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path()).await;
        let cat = category(&core, dir.path()).await;
        let info = core.spawn_agent(cat.id, spec("beta", ProviderId::Custom("mock".into())), AgentPlacement::NewChannel, None).await.unwrap();
        let ctx = ctx_of(&info);
        let key = agent_summary(&ctx.agent);

        for bad in [
            serde_json::json!("just a string"),
            serde_json::json!({"text": 4}),
            serde_json::json!({"upto": null, "text": "t", "tokens": -1, "replaced_tokens": 0, "created_ms": 0, "generation": 1}),
            serde_json::json!({"upto": null, "text": "z".repeat(MAX_SUMMARY_BYTES + 1), "tokens": 1, "replaced_tokens": 0, "created_ms": 0, "generation": 1}),
        ] {
            core.store.set_setting(&key, &bad).unwrap();
            assert_eq!(load_summary(&core, &ctx).await.unwrap(), None, "{bad}");
        }
        // A good save replaces the corrupt value.
        save_summary(&core, &ctx, summary("fresh")).await.unwrap();
        assert_eq!(load_summary(&core, &ctx).await.unwrap().map(|s| s.text), Some("fresh".to_string()));
    }

    #[tokio::test]
    async fn the_request_flag_is_set_once_and_consumed_once() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path()).await;
        let agent = AgentId::new();
        assert!(!take_summarize_next(&core, agent));
        core.store.set_setting(&summarize_next_key(agent), &serde_json::Value::Bool(true)).unwrap();
        assert!(take_summarize_next(&core, agent));
        assert!(!take_summarize_next(&core, agent), "one request summarizes once");
        // Anything but `true` is dropped and means no.
        core.store.set_setting(&summarize_next_key(agent), &serde_json::json!("yes")).unwrap();
        assert!(!take_summarize_next(&core, agent));
        assert_eq!(core.store.get_setting(&summarize_next_key(agent)).unwrap(), None);
    }

    #[tokio::test]
    async fn unknown_external_and_offline_agents_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path()).await;
        let cat = category(&core, dir.path()).await;

        let e = compact_now(&core, AgentId::new()).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);

        // An external Claude Code agent: its record is enough, it is refused before anything else.
        let cc = core.spawn_agent(cat.id, spec("claudia", ProviderId::ClaudeCode), AgentPlacement::NewChannel, None).await.unwrap();
        let e = compact_now(&core, cc.id).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(e.message.contains("compacts its own"), "{}", e.message);
        assert_eq!(core.store.get_setting(&summarize_next_key(cc.id)).unwrap(), None, "nothing was requested");

        // A chat-loop agent that is not running.
        let mock = core.spawn_agent(cat.id, spec("gamma", ProviderId::Custom("mock".into())), AgentPlacement::NewChannel, None).await.unwrap();
        core.stop_agent(mock.id).await.unwrap();
        let e = compact_now(&core, mock.id).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(e.message.contains("offline"), "{}", e.message);
        assert_eq!(core.store.get_setting(&summarize_next_key(mock.id)).unwrap(), None);
    }

    #[tokio::test]
    async fn an_idle_agent_is_woken_with_a_notice() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path()).await;
        let cat = category(&core, dir.path()).await;
        let info = core.spawn_agent(cat.id, spec("delta", ProviderId::Custom("mock".into())), AgentPlacement::NewChannel, None).await.unwrap();
        let rt = core.agent_rt(info.id).unwrap();
        let before = rt.handle.turn();

        assert_eq!(compact_now(&core, info.id).await.unwrap(), Response::Ok);

        // The notice is in the room and started a turn. The flag itself may already be taken by that turn's policy.
        let mut turned = false;
        for _ in 0..100 {
            if rt.handle.turn() > before {
                turned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(turned, "the agent took a turn");
        let msgs = core.store.history(info.room, None, 20).unwrap();
        assert!(msgs.iter().any(|m| m.author == Author::System && m.text().contains("being summarized")));
        core.stop_agent(info.id).await.unwrap();
    }
}
