//! Limits that are reset early (docs/specs/usage.md §4): the provider gives a window back before the time it named.
//!
//! * **Reading**: every windows meter of an account that waits is compared with what the hold waits for ([`judge`]).
//!   The hold ends when that window has room again. A reading from just before the limit ("97 %, same reset") frees
//!   nobody, and neither does room in another window; when the awaited window has room but another one is at its limit,
//!   the account waits for that one instead.
//! * **Asking** ([`look`]): held agents send nothing, so nothing would tell. Every [`LOOK_EVERY_MS`] one tiny request
//!   goes to a subscription that waits. While the limit stands the provider refuses it, which costs nothing; the first
//!   one it serves ends the wait, so at most a few words are paid for once per limit. The numbers come with it the way
//!   they come with every turn. A provider that says for nothing what is used ([`super::ask`]) is read too.

use super::{Inner, Key, holds, inner, is_subscription, now, pause_settings};
use crate::core::Core;
use futures::StreamExt;
use mlc_llm::{AgentEvent, AgentSessionConfig, Backend, ChatEvent, ChatRequest, Turn};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::usage::{HoldReason, LimitStatus, MAX_AUTO_REHOLDS, MeterSource, UsageHold, UsageMeter, UsageWindow};
use mlc_protocol::*;
use std::sync::Arc;
use std::time::Duration;

/// An account that waits is asked this often.
const LOOK_EVERY_MS: u64 = 15 * 60_000;
/// A pause near a limit still lets requests through, so each look costs a few words: less often.
const LOOK_PAUSED_MS: u64 = 60 * 60_000;
/// The owner's refresh asks at once, but not more often than this.
const LOOK_AGAIN_MS: u64 = 2 * 60_000;
/// No look this close to the reset: the timer resumes it anyway.
const NEARLY_DUE_MS: u64 = 5 * 60_000;
/// One look may take this long.
const LOOK_TIMEOUT: Duration = Duration::from_secs(90);
/// A window whose reset moved by more than this is a new period (providers round their resets).
const NEW_PERIOD_MS: u64 = 15 * 60_000;
/// Without a new period, the figure must be this far below the line: 97 % is a reading from before the limit.
const CLEAR_BY_PCT: f32 = 10.0;

/// What is sent: as few words as possible both ways.
const LOOK_PROMPT: &str = "Reply with the single word ok. Use no tools.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Nothing says that the wait is over.
    Keep,
    Free,
    /// The awaited window has room, but this one is at its limit.
    WaitFor { window: String, until: Option<u64> },
}

/// What a reading (`fresh`: the windows it names; `book`: the newest figure of every window, `fresh` included) means for
/// `hold`. `pause_at`: the percentage a pause near the limit begins at. `served`: a request sent after the hold began
/// was answered.
pub(super) fn judge(hold: &UsageHold, fresh: &[UsageWindow], book: &[UsageWindow], pause_at: Option<u8>, served: bool, now: u64) -> Verdict {
    // Held again and again right after a reset: the provider's figures were wrong, and it waits for the owner.
    if hold.rehold_count >= MAX_AUTO_REHOLDS || !holds::is_account_hold(hold) {
        return Verdict::Keep;
    }
    let paused = hold.reason == HoldReason::PauseOnWarning;
    let line = if paused { pause_at.map_or(90.0, f32::from) } else { 100.0 };
    let has_room = |w: &UsageWindow| {
        if w.status == LimitStatus::Rejected || (paused && (w.status == LimitStatus::Warning || w.used_pct.is_some_and(|p| p >= line))) {
            return false;
        }
        let new_period = matches!((w.resets_at_ms, hold.until_ms), (Some(r), Some(u)) if r > u.saturating_add(NEW_PERIOD_MS));
        (new_period && w.status != LimitStatus::Unknown) || w.used_pct.is_some_and(|p| p <= line - CLEAR_BY_PCT)
    };
    let room = match hold.window.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        Some(name) => fresh.iter().find(|w| w.label.trim() == name).is_some_and(has_room),
        None => !fresh.is_empty() && fresh.iter().all(has_room),
    };
    if !room && (paused || !served) {
        return Verdict::Keep;
    }
    // Served: whatever an older reading said about another window, requests go through.
    let considered = if served { fresh } else { book };
    let other = considered
        .iter()
        .filter(|w| w.status == LimitStatus::Rejected && w.resets_at_ms.is_none_or(|t| t > now))
        .max_by_key(|w| w.resets_at_ms.unwrap_or(u64::MAX));
    match other {
        Some(w) => Verdict::WaitFor { window: w.label.clone(), until: w.resets_at_ms },
        None => Verdict::Free,
    }
}

/// The account's hold: its own, or (its record is gone) the one an agent still carries.
fn hold_of(g: &Inner, key: &Key) -> Option<UsageHold> {
    g.accounts.get(key).or_else(|| g.agents.values().find(|h| holds::is_account_hold(h) && h.provider == key.0 && h.account == key.1)).cloned()
}

/// A windows meter of `key` came (already in the book). `served_since`: the request it came with was sent then and was
/// answered. Ends the account's wait when it says so, or changes what it waits for.
pub(super) fn read(core: &Arc<Core>, key: &Key, fresh: &[UsageWindow], served_since: Option<u64>) {
    let (_, pause_at) = pause_settings(core);
    let now = now(core);
    let (hold, verdict) = {
        let g = inner(core);
        let Some(hold) = hold_of(&g, key) else { return };
        let book = g.book.get(key).map(|r| r.meter.windows().to_vec()).unwrap_or_default();
        let served = served_since.is_some_and(|t| t > hold.since_ms);
        let v = judge(&hold, fresh, &book, pause_at, served, now);
        (hold, v)
    };
    match verdict {
        Verdict::Keep => {}
        Verdict::WaitFor { window, until } => holds::wait_for(core, key, window, until),
        // Nothing may start now: the hold stays as it is, and is looked at again after the restart.
        Verdict::Free if core.is_shutting_down() || crate::quiesce::is_quiesced(core) => {}
        Verdict::Free => {
            tracing::info!(provider = %key.0, account = %key.1, window = ?hold.window, "usage: the limit was reset early, its agents continue");
            let agents = holds::end_account(core, key, false);
            holds::spawn_resumes(core, agents, holds::Ended::Early { until: hold.until_ms });
        }
    }
}

/// The subscriptions to ask now. `asked`: the owner refreshes the numbers.
fn due(core: &Core, provider: Option<&ProviderId>, asked: bool) -> Vec<Key> {
    let now = now(core);
    let mut g = inner(core);
    let mut keys: Vec<Key> = g.accounts.keys().cloned().collect();
    keys.extend(g.agents.values().filter(|h| holds::is_account_hold(h)).map(|h| (h.provider.clone(), h.account.clone())));
    keys.sort_by_key(|(p, a)| (p.to_string(), a.clone()));
    keys.dedup();
    keys.retain(|key| {
        let Some(h) = hold_of(&g, key).filter(|_| is_subscription(&key.0) && provider.is_none_or(|p| *p == key.0)) else { return false };
        if h.rehold_count >= MAX_AUTO_REHOLDS || h.until_ms.is_some_and(|t| t <= now.saturating_add(NEARLY_DUE_MS)) || g.looking.contains(key) {
            return false;
        }
        let every = match (asked, h.reason) {
            (true, _) => LOOK_AGAIN_MS,
            (false, HoldReason::PauseOnWarning) => LOOK_PAUSED_MS,
            _ => LOOK_EVERY_MS,
        };
        // After a restart of mlcd nothing is remembered: a hold older than the interval is looked at soon.
        match g.looked.get(key) {
            Some(last) => now >= last.saturating_add(every),
            None => asked || now >= h.since_ms.saturating_add(every),
        }
    });
    for k in &keys {
        g.looked.insert(k.clone(), now);
        g.looking.insert(k.clone());
    }
    keys
}

/// Ask the subscriptions that wait, in the background (see the module docs).
pub(super) fn look(core: &Arc<Core>, provider: Option<&ProviderId>, asked: bool) {
    if core.is_shutting_down() || crate::quiesce::is_quiesced(core) {
        return;
    }
    for key in due(core, provider, asked) {
        let core = core.clone();
        tokio::spawn(async move {
            let since = now(&core);
            let mut shutdown = core.shutdown_tx.subscribe();
            let answer = tokio::select! {
                a = tokio::time::timeout(LOOK_TIMEOUT, ask(&core, &key)) => a.unwrap_or_else(|_| Err("no answer in time".into())),
                _ = shutdown.wait_for(|v| *v) => Err("mlcd stops".into()),
            };
            inner(&core).looking.remove(&key);
            match answer {
                Ok(a) => {
                    super::book_windows(&core, &key, a.windows.clone(), MeterSource::Stream);
                    read(&core, &key, &a.windows, a.served.then_some(since));
                    super::check_pause(&core, &key).await;
                }
                Err(e) => tracing::debug!(provider = %key.0, "usage: a waiting account could not be asked: {e}"),
            }
        });
    }
}

#[derive(Default)]
struct Answer {
    windows: Vec<UsageWindow>,
    served: bool,
}

impl Answer {
    fn meter(&mut self, m: UsageMeter) {
        if let UsageMeter::Windows { windows } = m
            && !windows.is_empty()
        {
            self.windows = windows;
        }
    }
}

/// Send one tiny request to the account of `key`, as one of its agents would.
async fn ask(core: &Arc<Core>, key: &Key) -> Result<Answer, String> {
    let (window, carriers) = {
        let g = inner(core);
        let ids: Vec<AgentId> = g.agents.iter().filter(|(_, h)| holds::is_account_hold(h) && h.provider == key.0 && h.account == key.1).map(|(a, _)| *a).collect();
        (hold_of(&g, key).and_then(|h| h.window), ids)
    };
    let agents: Vec<AgentInfo> = carriers.into_iter().filter_map(|a| core.agent_info(a).ok()).filter(|a| a.spec.provider == key.0).collect();
    // Nobody who waits is on: nobody is helped by an answer.
    let agent = agents.iter().find(|a| !matches!(a.state.lifecycle(), Lifecycle::Offline)).ok_or("no agent on it is online")?;
    let mut out = Answer::default();
    match core.backend(&key.0).ok_or("the provider is not set up")? {
        Backend::Agent(b) => {
            // The plain windows count every model, so the smallest is asked; a window of one model needs that model.
            let plain = window.as_deref().is_some_and(|w| matches!(w, "5-hour" | "weekly"));
            let model = if key.0 == ProviderId::ClaudeCode && plain { "haiku".to_string() } else { agent.spec.model.clone() };
            let cwd = core.cfg.data_dir.join("usage-look");
            tokio::fs::create_dir_all(&cwd).await.map_err(|e| e.to_string())?;
            let cfg = AgentSessionConfig {
                model,
                cwd,
                system_prompt_append: String::new(),
                resume_session: None,
                agent_id: agent.id.to_string(),
                daemon_socket: core.cfg.socket.clone(),
                mlc_binary: core.cfg.resolved_mlc_binary(),
                reasoning_effort: None,
                env: Vec::new(),
                extra_write_paths: Vec::new(),
                disallowed_tools: mlc_agent::prompt::COORDINATOR_DISALLOWED_CLAUDE_TOOLS.iter().map(|t| t.to_string()).collect(),
                tuning: Default::default(),
                extra_read_dirs: Vec::new(),
                project_dirs: vec![],
            };
            let session = b.start(cfg).await.map_err(|e| e.to_string())?;
            let turn = async {
                let mut events = session.send(LOOK_PROMPT.into()).await?;
                while let Some(ev) = events.next().await {
                    match ev? {
                        AgentEvent::Meter(m) => out.meter(m),
                        AgentEvent::TurnDone { error } => {
                            out.served = error.is_none();
                            break;
                        }
                        _ => {}
                    }
                }
                Ok::<_, mlc_llm::LlmError>(())
            };
            // A refusal is an answer too; the session ends in every case (dropped at the timeout, it ends its process).
            let failed = turn.await.err();
            let _ = session.shutdown().await;
            if let Some(e) = failed.filter(|_| out.windows.is_empty()) {
                return Err(e.to_string());
            }
        }
        Backend::Chat(b) => {
            let req = ChatRequest {
                model: agent.spec.model.clone(),
                system: LOOK_PROMPT.into(),
                turns: vec![Turn::user("ok?")],
                tools: Vec::new(),
                reasoning_effort: None,
                max_output_tokens: None,
                session_key: None,
                extras: Default::default(),
            };
            let mut events = b.stream(req).await.map_err(|e| e.to_string())?;
            // The windows come first; the first word shows that it is served, and dropping the stream ends it.
            while let Some(ev) = events.next().await {
                match ev.map_err(|e| e.to_string())? {
                    ChatEvent::Meter(m) => out.meter(m),
                    _ => {
                        out.served = true;
                        break;
                    }
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: u64 = 3_600_000;
    const NOW: u64 = 1_797_501_600_000;
    const SAT: u64 = NOW + 96 * H;

    fn w(id: &str, status: LimitStatus, pct: f32, resets: u64) -> UsageWindow {
        UsageWindow { used_pct: Some(pct), resets_at_ms: Some(resets), ..UsageWindow::new(id, status) }
    }

    fn weekly() -> UsageHold {
        let mut h = UsageHold::new(ProviderId::ClaudeCode, mlc_protocol::usage::SUBSCRIPTION, HoldReason::LimitReached, NOW - H);
        h.until_ms = Some(SAT);
        h.window = Some("weekly".into());
        h
    }

    fn plain(h: &UsageHold, windows: &[UsageWindow]) -> Verdict { judge(h, windows, windows, None, false, NOW) }

    use LimitStatus::{Allowed, Rejected, Warning};

    #[test]
    fn only_room_in_the_awaited_window_ends_the_wait() {
        let h = weekly();
        assert_eq!(plain(&h, &[w("five_hour", Allowed, 3.0, NOW + H), w("seven_day", Allowed, 0.0, SAT)]), Verdict::Free, "the same reset day, empty again");
        assert_eq!(plain(&h, &[w("seven_day", Warning, 95.0, SAT + 24 * H)]), Verdict::Free, "a new period");
        // Room in the other window, or a reading that does not name the awaited one.
        assert_eq!(plain(&h, &[w("five_hour", Allowed, 0.0, NOW + 5 * H), w("seven_day", Rejected, 100.0, SAT)]), Verdict::Keep);
        assert_eq!(plain(&h, &[w("five_hour", Allowed, 0.0, NOW + 5 * H)]), Verdict::Keep);
        // From just before the limit.
        assert_eq!(plain(&h, &[w("seven_day", Warning, 99.0, SAT)]), Verdict::Keep);
        assert_eq!(plain(&h, &[w("seven_day", Allowed, 97.0, SAT + 1_000)]), Verdict::Keep);
        let mut bare = w("seven_day", Allowed, 0.0, SAT);
        bare.used_pct = None;
        assert_eq!(plain(&h, &[bare]), Verdict::Keep, "no figure and the same reset says nothing");
    }

    #[test]
    fn another_window_at_its_limit_is_waited_for_instead() {
        let h = weekly();
        let fresh = [w("seven_day", Allowed, 0.0, SAT)];
        let book = [w("five_hour", Rejected, 100.0, NOW + 2 * H), fresh[0].clone()];
        assert_eq!(judge(&h, &fresh, &book, None, false, NOW), Verdict::WaitFor { window: "5-hour".into(), until: Some(NOW + 2 * H) });
        // Its reset passed meanwhile, or a request was served since.
        assert_eq!(judge(&h, &fresh, &book, None, false, NOW + 3 * H), Verdict::Free);
        assert_eq!(judge(&h, &fresh, &book, None, true, NOW), Verdict::Free);
    }

    #[test]
    fn a_served_request_ends_a_limit_but_not_a_pause_and_never_an_owners_wait() {
        let mut h = weekly();
        assert_eq!(judge(&h, &[], &[], None, true, NOW), Verdict::Free);
        assert_eq!(judge(&h, &[w("seven_day", Warning, 100.0, SAT)], &[], None, true, NOW), Verdict::Free, "extra usage carries on");
        h.rehold_count = MAX_AUTO_REHOLDS;
        assert_eq!(judge(&h, &[w("seven_day", Allowed, 0.0, SAT)], &[], None, true, NOW), Verdict::Keep);
        let mut p = weekly();
        p.reason = HoldReason::PauseOnWarning;
        assert_eq!(judge(&p, &[w("seven_day", Allowed, 62.0, SAT)], &[], Some(60), true, NOW), Verdict::Keep);
        assert_eq!(judge(&p, &[w("seven_day", Allowed, 55.0, SAT)], &[], Some(60), true, NOW), Verdict::Keep);
        assert_eq!(judge(&p, &[w("seven_day", Allowed, 2.0, SAT)], &[], Some(60), false, NOW), Verdict::Free);
        assert_eq!(judge(&p, &[w("seven_day", Allowed, 2.0, SAT)], &[], None, false, NOW), Verdict::Free);
    }

    #[test]
    fn a_wait_without_a_named_window_needs_room_in_all() {
        let mut h = weekly();
        h.window = None;
        assert_eq!(plain(&h, &[w("primary", Allowed, 5.0, NOW + H), w("secondary", Warning, 96.0, SAT)]), Verdict::Keep);
        assert_eq!(plain(&h, &[w("primary", Allowed, 5.0, NOW + H), w("secondary", Allowed, 0.0, SAT)]), Verdict::Free);
        h.until_ms = None;
        assert_eq!(plain(&h, &[w("primary", Allowed, 5.0, NOW + H)]), Verdict::Free);
        assert_eq!(plain(&h, &[]), Verdict::Keep);
    }
}
