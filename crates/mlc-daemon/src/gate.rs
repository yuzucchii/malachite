//! The permission gate: the one choke point every permission request passes (docs/specs/skills.md section 7).
//!
//! It applies to ALL agents and BOTH routes (the chat loop's `AgentEnv::request_permission` and the Claude Code
//! `AuthorizeTool` bridge), because both end in [`Core::request_permission`]:
//!
//! * a request that is already waiting on a card (the same agent, signature and subject: the exact command, or the tool with
//!   its input) **joins** it: no second card, no second event, every waiter gets the one answer. Another command of the same
//!   signature gets a card of its own: a yes counts for what was shown. A yes for longer than once ("always") answers the
//!   other cards of that agent and signature too;
//! * a signature the owner denied is **remembered** (30 minutes, or until the owner speaks to the agent, brings it
//!   online again, allows the same signature, or it is removed) and answered at once, with no card;
//! * the third repeat of the same held or denied request **stops the turn**: a system message says the agent is
//!   waiting for the owner and the actor is cancelled;
//! * a card whose last waiter is gone (turn cancelled, MCP call aborted) is denied as `cancelled:` and never
//!   remembered, so an expired request cannot poison the next try.
//!
//! * a request still waiting after `approvals.detach_after` (2 minutes) **detaches**: the tool call answers `HELD:`
//!   and the card stays open; when the owner answers later the agent is told (the whole call plus a one-use ticket for
//!   that same call within the hour, or the denial) (docs/specs/autonomy.md §5.4);
//! * every new card carries its recommended option and, when a timeout is set, its deadline (`crate::approvals`).
//!
//! The memo and the counters live in memory only: a restart denies every pending permission anyway and every
//! agent turn starts again from nothing.

use crate::core::{Core, RpcResult};
use mlc_agent::PermissionPeek;
use mlc_protocol::decision::timeout_text;
use mlc_protocol::skills::hold;
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::oneshot;

type Key = (AgentId, String);

/// One request: its key and exactly what is asked (the subject, as text).
#[derive(Clone, PartialEq, Eq, Hash)]
struct Ask {
    key: Key,
    exact: String,
}

impl Ask {
    fn new(agent: AgentId, signature: &str, subject: &PermissionSubject) -> Self {
        Self { key: (agent, signature.to_string()), exact: serde_json::to_string(subject).unwrap_or_else(|_| format!("{subject:?}")) }
    }
}

struct Pending {
    id: PermissionId,
    waiters: Vec<(u64, oneshot::Sender<PermissionResolution>)>,
    next_waiter: u64,
    /// A waiter detached (autonomy.md §5.4): the card stays open with no waiter, and its answer is delivered to the
    /// agent as a message.
    held: bool,
}

/// How long the one-use ticket of a held call the owner allowed later stays valid (autonomy.md §5.4).
pub(crate) const TICKET_TTL_MS: u64 = 60 * 60 * 1000;

struct DenyMemo {
    reason: Option<String>,
    at_ms: Millis,
}

#[derive(Default)]
struct Inner {
    pending: HashMap<Ask, Pending>,
    by_id: HashMap<PermissionId, Ask>,
    denied: HashMap<Key, DenyMemo>,
    repeats: HashMap<Key, u32>,
    /// Keys whose turn was already stopped (once per key until it resolves).
    stopped: HashSet<Key>,
    /// One-use tickets: a held call the owner allowed later passes once, without asking, until the expiry.
    tickets: HashMap<Ask, Millis>,
}

#[derive(Default)]
pub(crate) struct Gate {
    inner: Mutex<Inner>,
}

/// What a request found at the gate.
pub(crate) enum Entry {
    /// The owner denied this signature earlier: answer at once.
    Memo(Option<String>),
    /// Already waiting on a card: wait for its answer.
    Join { id: PermissionId, waiter: u64, rx: oneshot::Receiver<PermissionResolution> },
    /// First request: the caller persists and announces the card, then waits.
    Create { waiter: u64, rx: oneshot::Receiver<PermissionResolution> },
    /// The owner allowed this held call after it detached: it passes once, no card.
    Ticket,
}

/// What [`Gate::resolve_ex`] found.
pub(crate) struct Settled {
    /// A waiter had detached: nobody waits for the answer, the agent must be told.
    pub held: bool,
}

pub(crate) struct Entered {
    pub entry: Entry,
    /// The retry limit was just reached: end the agent's turn.
    pub stop: bool,
}

impl Inner {
    fn fresh_memo(&mut self, key: &Key, now: Millis) -> Option<Option<String>> {
        let expired = now.saturating_sub(self.denied.get(key)?.at_ms) >= hold::DENY_MEMO_TTL_MS;
        if expired {
            self.denied.remove(key);
            self.repeats.remove(key);
            self.stopped.remove(key);
            return None;
        }
        self.denied.get(key).map(|m| m.reason.clone())
    }

    /// Count one more repeat of `key`; true exactly once when the limit is reached.
    fn repeat(&mut self, key: &Key) -> bool {
        let n = self.repeats.entry(key.clone()).or_insert(0);
        *n += 1;
        *n >= hold::STOP_AFTER_REPEATS && self.stopped.insert(key.clone())
    }
}

impl Gate {
    /// A request arrives. `new_id` is the id of the card to create when none is waiting.
    pub fn enter(&self, agent: AgentId, signature: &str, subject: &PermissionSubject, new_id: PermissionId) -> Entered {
        let ask = Ask::new(agent, signature, subject);
        let key = ask.key.clone();
        let now = now_ms();
        let mut g = self.inner.lock();
        if let Some(until) = g.tickets.remove(&ask)
            && now < until
        {
            return Entered { entry: Entry::Ticket, stop: false };
        }
        if let Some(reason) = g.fresh_memo(&key, now) {
            let stop = g.repeat(&key);
            return Entered { entry: Entry::Memo(reason), stop };
        }
        let (tx, rx) = oneshot::channel();
        if g.pending.contains_key(&ask) {
            let stop = g.repeat(&key);
            let p = g.pending.get_mut(&ask).expect("checked");
            let waiter = p.next_waiter;
            p.next_waiter += 1;
            p.waiters.push((waiter, tx));
            return Entered { entry: Entry::Join { id: p.id, waiter, rx }, stop };
        }
        // An agent that was told HELD and tries it in other words is still asking for the same thing.
        let held = g.pending.iter().any(|(a, p)| a.key == key && p.held);
        let stop = held && g.repeat(&key);
        g.pending.insert(ask.clone(), Pending { id: new_id, waiters: vec![(0, tx)], next_waiter: 1, held: false });
        g.by_id.insert(new_id, ask);
        Entered { entry: Entry::Create { waiter: 0, rx }, stop }
    }

    /// Before a card is pushed into a message: denied (counted as a repeat) or already pending, else fresh.
    pub fn peek(&self, agent: AgentId, signature: &str, subject: &PermissionSubject) -> (PermissionPeek, bool) {
        let ask = Ask::new(agent, signature, subject);
        let mut g = self.inner.lock();
        if let Some(reason) = g.fresh_memo(&ask.key, now_ms()) {
            let stop = g.repeat(&ask.key);
            return (PermissionPeek::Denied(reason), stop);
        }
        match g.pending.get(&ask) {
            Some(p) => (PermissionPeek::Pending(p.id), false),
            None => (PermissionPeek::Fresh, false),
        }
    }

    /// A card was answered. Every waiter gets the resolution. `memo`: an owner's denial is remembered (the owner,
    /// not the system, said it). Returns whether the gate knew the card.
    #[cfg(test)]
    pub fn resolve(&self, id: PermissionId, resolution: &PermissionResolution, memo: bool) -> bool { self.resolve_ex(id, resolution, memo).is_some() }

    /// [`Gate::resolve`], saying whether the card was held (a waiter detached). An allowed held card leaves a one-use
    /// ticket for the same agent and the same call.
    pub fn resolve_ex(&self, id: PermissionId, resolution: &PermissionResolution, memo: bool) -> Option<Settled> {
        let mut g = self.inner.lock();
        let ask = g.by_id.remove(&id)?;
        let (waiters, held) = g.pending.remove(&ask).map(|p| (p.waiters, p.held)).unwrap_or_default();
        let key = ask.key.clone();
        g.repeats.remove(&key);
        g.stopped.remove(&key);
        match resolution {
            PermissionResolution::Allowed { .. } => {
                g.denied.remove(&key);
                if held {
                    g.tickets.insert(ask, now_ms() + TICKET_TTL_MS);
                }
            }
            PermissionResolution::Denied { reason } if memo && hold::is_owner_denial(reason.as_deref()) => {
                g.denied.insert(key, DenyMemo { reason: reason.clone(), at_ms: now_ms() });
            }
            _ => {}
        }
        drop(g);
        for (_, tx) in waiters {
            let _ = tx.send(resolution.clone());
        }
        Some(Settled { held })
    }

    /// The other cards that wait for the same agent and signature.
    pub fn alike(&self, agent: AgentId, signature: &str) -> Vec<PermissionId> {
        let g = self.inner.lock();
        g.pending.iter().filter(|(a, _)| a.key.0 == agent && a.key.1 == signature).map(|(_, p)| p.id).collect()
    }

    /// A waiter stopped waiting after `approvals.detach_after`: the card stays open with no waiter (held).
    pub fn detach(&self, id: PermissionId, waiter: u64) {
        let mut g = self.inner.lock();
        let Some(ask) = g.by_id.get(&id).cloned() else { return };
        if let Some(p) = g.pending.get_mut(&ask) {
            p.waiters.retain(|(w, _)| *w != waiter);
            p.held = true;
        }
    }

    /// Forget a card without an answer (cancelled, expired, restart): never a memo.
    pub fn expire(&self, id: PermissionId) {
        let mut g = self.inner.lock();
        if let Some(ask) = g.by_id.remove(&id) {
            g.pending.remove(&ask);
            g.repeats.remove(&ask.key);
            g.stopped.remove(&ask.key);
        }
    }

    /// One waiter stopped waiting. True when it was the last: the caller denies the card as cancelled.
    pub fn leave(&self, id: PermissionId, waiter: u64) -> bool {
        let mut g = self.inner.lock();
        let Some(ask) = g.by_id.get(&id).cloned() else { return false };
        let empty = match g.pending.get_mut(&ask) {
            Some(p) => {
                p.waiters.retain(|(w, _)| *w != waiter);
                // A held card stays open for the owner with nobody waiting.
                p.waiters.is_empty() && !p.held
            }
            None => false,
        };
        if empty {
            g.pending.remove(&ask);
            g.by_id.remove(&id);
            g.repeats.remove(&ask.key);
            g.stopped.remove(&ask.key);
        }
        empty
    }

    /// The owner spoke to the agent, brought it online, or it is gone: its denials are forgotten.
    pub fn clear_agent(&self, agent: AgentId) {
        let mut g = self.inner.lock();
        g.denied.retain(|k, _| k.0 != agent);
        g.repeats.retain(|k, _| k.0 != agent);
        g.stopped.retain(|k| k.0 != agent);
    }

    /// Shutdown: drop every sender, waiters read "the daemon is shutting down".
    pub fn clear_all(&self) { *self.inner.lock() = Inner::default(); }

    #[cfg(test)]
    pub fn counts(&self) -> (usize, usize) {
        let g = self.inner.lock();
        (g.pending.len(), g.denied.len())
    }
}

/// The signature as shown to people and agents: one line, at most 80 characters.
pub(crate) fn shown(signature: &str) -> String { signature.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect() }

/// The `HELD:` answer of a detached call: "HELD: waiting for the owner to approve `cargo publish` (card #1a2b3c4d). …".
/// The card by the end of its id: ids of one hour begin alike.
fn timeout_text_held(signature: &str, id: PermissionId) -> String {
    let card = id.to_string().to_lowercase();
    timeout_text::held(&shown(signature), &format!("#{}", &card[card.len().saturating_sub(8)..]))
}

/// Is this denial reason the `HELD:` answer of a detached call (not a denial)?
pub(crate) fn is_held(reason: Option<&str>) -> bool { reason.is_some_and(|r| r.trim_start().starts_with(hold::HELD_PREFIX)) }

/// Armed while a request waits: if the future is dropped (the turn was cancelled, the MCP call aborted) the waiter
/// leaves, and the last one out denies the card as `cancelled:`.
struct WaiterGuard {
    core: Arc<Core>,
    id: PermissionId,
    waiter: u64,
    armed: bool,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if self.armed && self.core.gate.leave(self.id, self.waiter) {
            self.core.expire_permission(self.id, "cancelled: the agent's turn ended before an answer");
        }
    }
}

impl Core {
    /// Persist + announce a permission request and wait for the human, with dedupe, deny memo and the retry stop.
    pub async fn request_permission(self: &Arc<Self>, req: PermissionRequest) -> PermissionResolution { self.request_permission_ex(req).await.0 }

    /// [`Core::request_permission`], also saying whether the answer came from the deny memo (instantly, no card):
    /// the Claude Code route words that one with `hold::denied_message`.
    ///
    /// A call still waiting after `approvals.detach_after` answers `Denied` with a reason starting `HELD:` (see
    /// [`is_held`]); the card stays open and its answer reaches the agent as a message (autonomy.md §5.4).
    pub async fn request_permission_ex(self: &Arc<Self>, mut req: PermissionRequest) -> (PermissionResolution, bool) {
        let Entered { entry, stop } = self.gate.enter(req.agent, &req.signature, &req.subject, req.id);
        if stop {
            self.stop_turn(req.agent);
        }
        let (id, waiter, rx) = match entry {
            Entry::Memo(reason) => return (PermissionResolution::Denied { reason }, true),
            Entry::Ticket => return (PermissionResolution::Allowed { scope: PermissionScope::Once }, false),
            Entry::Join { id, waiter, rx } => (id, waiter, rx),
            Entry::Create { waiter, rx } => {
                crate::approvals::prepare_permission(self, &mut req);
                if let Err(e) = self.store.upsert_permission(&req) {
                    tracing::warn!("persist permission request: {e}");
                }
                self.publish(Event::PermissionRequested(req.clone()));
                (req.id, waiter, rx)
            }
        };
        let mut guard = WaiterGuard { core: self.clone(), id, waiter, armed: true };
        let shutdown = || PermissionResolution::Denied { reason: Some("the daemon is shutting down".into()) };
        let res = match crate::approvals::detach_after(self) {
            None => rx.await.unwrap_or_else(|_| shutdown()),
            Some(after) => match tokio::time::timeout(after, rx).await {
                Ok(r) => r.unwrap_or_else(|_| shutdown()),
                Err(_) => {
                    // Still waiting: the agent carries on, the card stays open (autonomy.md §5.4).
                    self.gate.detach(id, waiter);
                    guard.armed = false;
                    return (PermissionResolution::Denied { reason: Some(timeout_text_held(&req.signature, id)) }, false);
                }
            },
        };
        guard.armed = false;
        (res, false)
    }

    /// Resolve a permission (a person's answer). Records approvals for the scope; an owner's denial is remembered.
    pub fn resolve_permission(&self, id: PermissionId, resolution: PermissionResolution) -> RpcResult<PermissionRequest> {
        self.resolve_permission_as(id, resolution, true)
    }

    /// Resolve without a person: the work was cancelled, cleared or removed. Never remembered as a denial.
    pub(crate) fn resolve_permission_quiet(&self, id: PermissionId, resolution: PermissionResolution) -> RpcResult<PermissionRequest> {
        self.resolve_permission_as(id, resolution, false)
    }

    fn resolve_permission_as(&self, id: PermissionId, resolution: PermissionResolution, memo: bool) -> RpcResult<PermissionRequest> {
        let done = self.settle_permission(id, resolution.clone(), memo, None)?;
        // "Always" is an answer for the signature: the agent's other cards of that signature are answered too.
        if let PermissionResolution::Allowed { scope } = &resolution
            && *scope != PermissionScope::Once
        {
            for other in self.gate.alike(done.agent, &done.signature) {
                if let Err(e) = self.settle_permission(other, resolution.clone(), memo, None) {
                    tracing::debug!("answer a card alike: {e}");
                }
            }
        }
        Ok(done)
    }

    /// The timeout took the recommended option (autonomy.md §5.3): marked `decided_by_timeout`, never remembered as a
    /// denial. `preface`: "The owner didn't answer within 30 minutes, so the harness chose: **Allow once**."
    pub(crate) fn resolve_permission_by_timeout(&self, id: PermissionId, resolution: PermissionResolution, preface: &str) -> RpcResult<PermissionRequest> {
        self.settle_permission(id, resolution, false, Some(preface))
    }

    fn settle_permission(&self, id: PermissionId, resolution: PermissionResolution, memo: bool, by_timeout: Option<&str>) -> RpcResult<PermissionRequest> {
        let p = self.store.get_permission(id)?.ok_or_else(|| RpcError::not_found(format!("permission {id}")))?;
        if p.resolution != PermissionResolution::Pending {
            return Err(RpcError::new(ErrorCode::Conflict, "permission request is already resolved"));
        }
        if let PermissionResolution::Allowed { scope } = &resolution {
            self.record_approval(*scope, p.agent, p.category, &p.signature);
        }
        let mut updated = p;
        updated.resolution = resolution.clone();
        updated.decided_by_timeout = by_timeout.is_some();
        self.store.upsert_permission(&updated)?;
        self.publish(Event::PermissionResolved(updated.clone()));
        if let Some(Settled { held: true }) = self.gate.resolve_ex(id, &resolution, memo) {
            self.tell_held_outcome(&updated, by_timeout);
        }
        Ok(updated)
    }

    /// A held call was answered: nobody waits for it any more, so the agent is told in a message (autonomy.md §5.4).
    fn tell_held_outcome(&self, p: &PermissionRequest, preface: Option<&str>) {
        let Ok(info) = self.agent_info(p.agent) else { return };
        let what = shown(&p.signature);
        let for_agent = match (&p.resolution, &p.subject) {
            (PermissionResolution::Allowed { .. }, PermissionSubject::Command { command, .. }) => Some(timeout_text::allowed_call(&format!("```\n{command}\n```"))),
            (PermissionResolution::Allowed { .. }, _) => Some(timeout_text::allowed_call(&format!("`{what}`"))),
            _ => None,
        };
        let text = match &p.resolution {
            PermissionResolution::Allowed { .. } => timeout_text::allowed_later(&what),
            PermissionResolution::Denied { reason } if preface.is_some() => reason.clone().unwrap_or_default(),
            PermissionResolution::Denied { reason } => hold::denied_message(&format!("`{what}`"), reason.as_deref()),
            PermissionResolution::Pending => return,
        };
        let with_preface = |text: String| match preface {
            Some(pre) if !text.starts_with(pre) => format!("{pre} {text}"),
            _ => text,
        };
        let text = with_preface(text);
        crate::plans::tell_agent(self, &info, &text, &for_agent.map_or_else(|| text.clone(), with_preface));
    }

    /// Mark a pending request as denied without a human (cancel / expiry). Never remembered.
    pub(crate) fn expire_permission(&self, id: PermissionId, reason: &str) {
        self.gate.expire(id);
        match self.store.get_permission(id) {
            Ok(Some(p)) if p.resolution == PermissionResolution::Pending => {
                match self.store.resolve_permission(id, PermissionResolution::Denied { reason: Some(reason.to_string()) }) {
                    Ok(updated) => self.publish(Event::PermissionResolved(updated)),
                    Err(e) => tracing::warn!("expire permission {id:?}: {e}"),
                }
            }
            _ => {}
        }
    }

    /// `AgentEnv::peek_permission`: denied (remembered) or already pending, without raising a card.
    pub(crate) fn peek_permission(&self, agent: AgentId, signature: &str, subject: &PermissionSubject) -> PermissionPeek {
        let (peek, stop) = self.gate.peek(agent, signature, subject);
        if stop {
            self.stop_turn(agent);
        }
        peek
    }

    /// The agent kept asking for the same held or denied thing: say so in its room and end its turn.
    pub(crate) fn stop_turn(&self, agent: AgentId) {
        if let Ok(info) = self.agent_info(agent) {
            self.publish(Event::MessageCreated(crate::agents::text_message(info.category, info.room, Author::System, hold::WAITING_NOTICE)));
        }
        if let Some(rt) = self.agent_rt(agent) {
            rt.handle.cancel();
        }
    }

    /// Forget what the owner denied for `agent` (the owner spoke to it, brought it online, or it was removed).
    pub(crate) fn clear_denials(&self, agent: AgentId) { self.gate.clear_agent(agent); }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(command: &str) -> PermissionSubject { PermissionSubject::Command { command: command.into(), cwd: "/w".into() } }

    fn gate_enter(g: &Gate, a: AgentId, sig: &str) -> (Entered, PermissionId) { enter_line(g, a, sig, sig) }

    fn enter_line(g: &Gate, a: AgentId, sig: &str, command: &str) -> (Entered, PermissionId) {
        let id = PermissionId::new();
        (g.enter(a, sig, &line(command), id), id)
    }

    /// A yes counts for what the card shows: another command of the same signature does not wait on it.
    #[test]
    fn another_command_of_the_same_signature_has_its_own_card() {
        let g = Gate::default();
        let a = AgentId::new();
        let (first, id) = enter_line(&g, a, "cargo publish", "cargo publish");
        let Entry::Create { waiter, .. } = first.entry else { panic!() };
        let (second, id2) = enter_line(&g, a, "cargo publish", "cargo publish --registry elsewhere");
        let Entry::Create { rx: mut rx2, .. } = second.entry else { panic!("joined a card that shows another command") };
        assert!(matches!(g.peek(a, "cargo publish", &line("cargo publish --dry-run")).0, PermissionPeek::Fresh));
        assert_eq!(g.alike(a, "cargo publish").len(), 2);
        // Held and allowed later: once, and only that command.
        g.detach(id, waiter);
        assert!(g.resolve(id, &PermissionResolution::Allowed { scope: PermissionScope::Once }, true));
        assert!(rx2.try_recv().is_err(), "the other one still waits");
        let (third, _) = enter_line(&g, a, "cargo publish", "cargo publish --token x");
        assert!(matches!(third.entry, Entry::Create { .. }), "the ticket is for the command that was shown");
        assert!(matches!(enter_line(&g, a, "cargo publish", "cargo publish").0.entry, Entry::Ticket));
        assert!(g.resolve(id2, &PermissionResolution::Denied { reason: None }, true));
        assert!(matches!(enter_line(&g, a, "cargo publish", "cargo publish -v").0.entry, Entry::Memo(None)), "a no counts for all of them");
    }

    /// Told HELD, an agent that tries the thing again in other words is stopped as before.
    #[test]
    fn other_words_for_a_held_request_count_as_repeats() {
        let g = Gate::default();
        let a = AgentId::new();
        let (first, id) = enter_line(&g, a, "s", "s 0");
        let Entry::Create { waiter, .. } = first.entry else { panic!() };
        assert!(!enter_line(&g, a, "s", "s 1").0.stop, "asked at the same time: no repeat");
        g.detach(id, waiter);
        let stops: Vec<bool> = (2..6).map(|n| enter_line(&g, a, "s", &format!("s {n}")).0.stop).collect();
        assert_eq!(stops, [false, false, true, false]);
    }

    #[test]
    fn identical_requests_share_one_card() {
        let g = Gate::default();
        let a = AgentId::new();
        let (first, id) = gate_enter(&g, a, "cargo publish");
        assert!(matches!(first.entry, Entry::Create { .. }) && !first.stop);
        let (second, _) = gate_enter(&g, a, "cargo publish");
        assert!(matches!(&second.entry, Entry::Join { id: j, .. } if *j == id));
        let (other_agent, _) = gate_enter(&g, AgentId::new(), "cargo publish");
        assert!(matches!(other_agent.entry, Entry::Create { .. }), "another agent has its own card");
        let (other_sig, _) = gate_enter(&g, a, "cargo yank");
        assert!(matches!(other_sig.entry, Entry::Create { .. }));
        assert_eq!(g.counts().0, 3);
    }

    #[test]
    fn an_owner_denial_is_remembered_and_answered_at_once() {
        let g = Gate::default();
        let a = AgentId::new();
        let (first, id) = gate_enter(&g, a, "x");
        let Entry::Create { mut rx, .. } = first.entry else { panic!() };
        let (second, _) = gate_enter(&g, a, "x");
        let Entry::Join { rx: mut rx2, .. } = second.entry else { panic!() };
        assert!(g.resolve(id, &PermissionResolution::Denied { reason: Some("no".into()) }, true));
        assert!(matches!(rx.try_recv(), Ok(PermissionResolution::Denied { .. })));
        assert!(matches!(rx2.try_recv(), Ok(PermissionResolution::Denied { .. })), "every waiter is answered");
        let (third, _) = gate_enter(&g, a, "x");
        assert!(matches!(third.entry, Entry::Memo(Some(ref r)) if r == "no"), "no card the second time");
        assert_eq!(g.counts(), (0, 1));
        assert!(matches!(g.peek(a, "x", &line("x")).0, PermissionPeek::Denied(Some(_))));
        g.clear_agent(a);
        let (again, _) = gate_enter(&g, a, "x");
        assert!(matches!(again.entry, Entry::Create { .. }), "the memo is cleared when the owner speaks");
    }

    #[test]
    fn cancelled_and_expired_denials_are_never_remembered() {
        let g = Gate::default();
        let a = AgentId::new();
        for reason in ["cancelled: the agent's turn ended before an answer", "expired: the daemon restarted"] {
            let (e, id) = gate_enter(&g, a, "y");
            assert!(matches!(e.entry, Entry::Create { .. }));
            g.resolve(id, &PermissionResolution::Denied { reason: Some(reason.into()) }, true);
            assert_eq!(g.counts().1, 0, "{reason}");
        }
        // a system denial (cleared conversation) is not the owner's either
        let (_, id) = gate_enter(&g, a, "y");
        g.resolve(id, &PermissionResolution::Denied { reason: Some("the conversation was cleared".into()) }, false);
        assert_eq!(g.counts().1, 0);
    }

    #[test]
    fn allowing_clears_the_memo_and_the_counter() {
        let g = Gate::default();
        let a = AgentId::new();
        let (_, id) = gate_enter(&g, a, "z");
        g.resolve(id, &PermissionResolution::Denied { reason: None }, true);
        assert!(matches!(gate_enter(&g, a, "z").0.entry, Entry::Memo(None)));
        g.clear_agent(a);
        let (_, id2) = gate_enter(&g, a, "z");
        g.resolve(id2, &PermissionResolution::Allowed { scope: PermissionScope::Once }, true);
        assert_eq!(g.counts(), (0, 0));
    }

    #[test]
    fn the_third_repeat_stops_the_turn_once() {
        let g = Gate::default();
        let a = AgentId::new();
        let (_, id) = gate_enter(&g, a, "w");
        g.resolve(id, &PermissionResolution::Denied { reason: None }, true);
        let stops: Vec<bool> = (0..5).map(|_| gate_enter(&g, a, "w").0.stop).collect();
        assert_eq!(stops, [false, false, true, false, false], "stop at STOP_AFTER_REPEATS, once");
        // peek counts denied repeats too
        let b = AgentId::new();
        let (_, idb) = gate_enter(&g, b, "w");
        g.resolve(idb, &PermissionResolution::Denied { reason: None }, true);
        let peeks: Vec<bool> = (0..4).map(|_| g.peek(b, "w", &line("w")).1).collect();
        assert_eq!(peeks, [false, false, true, false]);
    }

    #[test]
    fn joiners_while_pending_also_count() {
        let g = Gate::default();
        let a = AgentId::new();
        let _first = gate_enter(&g, a, "p");
        let stops: Vec<bool> = (0..4).map(|_| gate_enter(&g, a, "p").0.stop).collect();
        assert_eq!(stops, [false, false, true, false]);
    }

    #[test]
    fn the_last_waiter_leaving_cancels_the_card() {
        let g = Gate::default();
        let a = AgentId::new();
        let (first, id) = gate_enter(&g, a, "q");
        let Entry::Create { waiter: w0, .. } = first.entry else { panic!() };
        let (second, _) = gate_enter(&g, a, "q");
        let Entry::Join { waiter: w1, .. } = second.entry else { panic!() };
        assert!(!g.leave(id, w0), "a joiner still waits: the card stays");
        assert_eq!(g.counts().0, 1);
        assert!(g.leave(id, w1), "the last one out cancels it");
        assert_eq!(g.counts(), (0, 0));
        assert!(matches!(gate_enter(&g, a, "q").0.entry, Entry::Create { .. }));
    }

    #[test]
    fn the_memo_expires_after_its_ttl() {
        let g = Gate::default();
        let a = AgentId::new();
        let (_, id) = gate_enter(&g, a, "t");
        g.resolve(id, &PermissionResolution::Denied { reason: None }, true);
        g.inner.lock().denied.get_mut(&(a, "t".to_string())).unwrap().at_ms = now_ms() - hold::DENY_MEMO_TTL_MS - 1;
        assert!(matches!(gate_enter(&g, a, "t").0.entry, Entry::Create { .. }));
    }
}
