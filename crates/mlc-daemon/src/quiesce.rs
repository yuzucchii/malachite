//! Quiesce / resume before a restart (docs/specs/updates.md §7.3).
//!
//! Before sub-zero swaps the binaries and restarts mlcd it asks mlcd to *quiesce*: stop taking new work and
//! let the running turns finish, so that the restart cuts as little as possible.
//!
//! * **What is refused** (`ErrorCode::Unavailable`, [`REFUSAL`]): everything that would start new work, at the
//!   points where it starts: human `SendMessage`/`PostMessage` (`Core::post_human`), a spawn with an initial
//!   prompt, every hand-over to an agent's mailbox (`Core::send_delivery`: mentions, the routing rule,
//!   "Bring online", scheduled runs for an agent, the Chordinator's hand-offs), an agent forwarding a message
//!   to another agent (the message is posted and shown, the forwarding is held and done at `Resume`), and
//!   posting a fired schedule run (it stays in sub-zero's outbox and the next mlcd
//!   delivers it: at-least-once, nothing is lost).
//! * **What never is**: reads (`History`, `List*`, …), `Hello`, `Subscribe`, `Shutdown`, `CancelMessage`,
//!   `Quiesce` itself and `Resume`. They are not gated at all: only the places above look at the flag.
//! * **How long**: the flag stays set until the process exits or `Resume`. A new daemon starts un-quiesced
//!   (the flag lives in `Core`, never on disk), so a restart is the way out.
//! * **Not guaranteed**: a turn that is already running may still queue what its agent does next (a tool call
//!   that posts to another room is refused, but an input that was in the agent's mailbox before the flag was
//!   set still runs). `busy_agents` counts those too, so the caller sees them at the deadline.

use crate::core::{Core, RpcResult};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The sentence a refused request carries (the update flow shows it as is).
pub(crate) const REFUSAL: &str = "mlcd is restarting for an update";

/// The longest a quiesce waits, whatever the caller asked for.
const MAX_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// How often the wait looks at the agents again. Turn ends are events on the bus, but a poll is enough here:
/// the wait is measured in minutes, and 100 ms never shows.
const POLL: Duration = Duration::from_millis(100);

/// Quiesce state of one daemon (a field of `Core`).
#[derive(Default)]
pub(crate) struct State {
    /// Set by `quiesce`, cleared by `resume`; read at every place new work starts.
    on: AtomicBool,
    /// Agent hand-offs posted while quiesced, in order; forwarded at `resume`, dropped with the process.
    held: parking_lot::Mutex<Vec<Held>>,
}

/// One agent message whose forwarding to the room's other agents waits for `Resume`.
struct Held {
    from: AgentId,
    room: Room,
    text: String,
    message: MessageId,
}

/// Bound on the held hand-offs (a quiesce lasts minutes; an agent cannot post thousands in that time).
const MAX_HELD: usize = 256;

/// How many agents have a turn running or about to run (an input waiting in the mailbox is a turn that is
/// about to start).
pub(crate) fn busy_agents(core: &Core) -> u32 {
    let rts: Vec<_> = core.agents.read().values().cloned().collect();
    let busy = rts
        .iter()
        .filter(|rt| rt.handle.is_alive())
        .filter(|rt| rt.handle.info().state.lifecycle() == Lifecycle::Busy || rt.handle.has_pending_input())
        .count();
    u32::try_from(busy).unwrap_or(u32::MAX)
}

/// `Request::Quiesce`: stop accepting new work, wait for busy agents up to `deadline_ms` (at most 30 minutes).
pub(crate) async fn quiesce(core: &Arc<Core>, deadline_ms: u64) -> RpcResult<Response> {
    let started = Instant::now();
    // Refuse first, then look: an agent that is idle now cannot be handed work between the look and the answer.
    core.quiesce.on.store(true, Ordering::SeqCst);
    tracing::info!(deadline_ms, "quiescing: new work is refused until the restart");
    let deadline = Duration::from_millis(deadline_ms).min(MAX_DEADLINE);
    let mut busy = busy_agents(core);
    while busy > 0 && started.elapsed() < deadline && core.quiesce.on.load(Ordering::SeqCst) && !core.is_shutting_down() {
        let left = deadline.saturating_sub(started.elapsed());
        tokio::time::sleep(POLL.min(left)).await;
        busy = busy_agents(core);
    }
    let waited_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::info!(busy, waited_ms, "quiesce answered");
    Ok(Response::Quiesced { busy_agents: busy, waited_ms })
}

/// `Request::Resume`.
pub(crate) fn resume(core: &Arc<Core>) {
    if core.quiesce.on.swap(false, Ordering::SeqCst) {
        tracing::info!("resumed: new work is accepted again");
        // Hand-offs that agents posted while new work was refused: deliver them now, in the order they were posted.
        let held = std::mem::take(&mut *core.quiesce.held.lock());
        for h in held {
            core.forward_agent_message(h.from, h.room, &h.text, h.message);
        }
        // Requests to image agents whose next version was due meanwhile.
        crate::spawn::resume_quiesced(core);
        // Messages that came meanwhile.
        crate::usage::resume_quiesced(core);
        // Runs that fired while new work was refused are still in sub-zero's outbox: post them now.
        crate::subzero::drain_schedules(core);
    }
}

/// Is new work being refused? Checked by the send and delivery paths.
pub(crate) fn is_quiesced(core: &Core) -> bool {
    core.quiesce.on.load(Ordering::SeqCst)
}

/// While quiesced: remember that `from`'s message `message` (already posted) still has to be forwarded to the
/// room's other agents, and say `true` (the caller does not forward it now). Not quiesced: `false`.
pub(crate) fn hold_forward(core: &Core, from: AgentId, room: Room, text: &str, message: MessageId) -> bool {
    if !is_quiesced(core) {
        return false;
    }
    let mut held = core.quiesce.held.lock();
    // Looked at again under the lock: `resume` clears the flag first and then drains the queue under this same
    // lock, so an entry is either seen by that drain or never added.
    if !is_quiesced(core) {
        return false;
    }
    if held.len() >= MAX_HELD {
        tracing::warn!("too many agent hand-offs held during the quiesce; the oldest is dropped (it stays in the room)");
        held.remove(0);
    }
    held.push(Held { from, room, text: text.to_string(), message });
    true
}

/// The error every refused request gets.
pub(crate) fn refusal() -> RpcError {
    RpcError::new(ErrorCode::Unavailable, REFUSAL)
}

/// `Err(refusal())` while quiesced: the one line a request path needs before it starts new work.
pub(crate) fn refuse_if_quiesced(core: &Core) -> RpcResult<()> {
    if is_quiesced(core) { Err(refusal()) } else { Ok(()) }
}
