//! `#live-turn` of `malachite --mock`: Atlas works on one long turn while Quill and Bolt talk in the same room, so the
//! turn is seen to go on below each new message (docs/specs/live-turn.md). The script runs when the room is first shown
//! and again after every message posted there; the stop button cancels it. No thread runs otherwise.

use super::{Halt, MockInner, Turn};
use mlc_protocol::*;
use serde_json::json;
use std::cell::Cell;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};

#[derive(Default)]
pub(super) struct MockLive {
    script: Option<Script>,
    /// It ran since the start.
    seen: bool,
    /// The turn running now and its cancel flag.
    pub(super) running: Option<(MessageId, Arc<AtomicBool>)>,
}

#[derive(Clone, Copy)]
struct Script {
    category: CategoryId,
    room: Room,
    atlas: AgentId,
    quill: AgentId,
    bolt: AgentId,
}

impl Script {
    fn message(&self, author: Author, created_ms: Millis, text: &str, status: MessageStatus) -> Message {
        let parts = if text.is_empty() { Vec::new() } else { vec![Part::Text { text: text.into() }] };
        Message { id: MessageId::new(), category: self.category, room: self.room, author, created_ms, parts, status, place: Default::default() }
    }
}

/// Add the room to the showcase.
pub(super) fn seed(inner: &Arc<MockInner>) {
    let mut guard = inner.db.lock();
    let db = &mut *guard;
    let Some(category) = db.categories.iter().find(|c| c.name == "malachite").map(|c| c.id) else { return };
    let agent = |name: &str| db.agents.iter().find(|a| a.category == category && a.spec.name == name).map(|a| a.id);
    let (Some(atlas), Some(quill), Some(bolt)) = (agent("Atlas"), agent("Quill"), agent("Bolt")) else { return };
    let channel = inner.add_channel(db, category, "live-turn", ChannelKind::Text, Some("One agent works while two others talk".into()));
    let s = Script { category, room: Room::channel(channel.id), atlas, quill, bolt };
    let now = now_ms();
    db.push_message(s.message(Author::Human, now.saturating_sub(180_000), "Atlas, find out why the cold start takes four seconds. Quill, Bolt: talk it through here.", MessageStatus::Complete));
    db.push_message(s.message(Author::Agent(quill), now.saturating_sub(150_000), "On it. I'll look at the parser side.", MessageStatus::Complete));
    db.live.script = Some(s);
}

impl MockInner {
    /// The room is shown: the script runs the first time.
    pub(super) fn live_turn_viewed(&self, this: &Arc<MockInner>, db: &mut super::Db, room: Room) {
        if !db.live.seen {
            self.live_turn_posted(this, db, room);
        }
    }

    /// Something was posted in `room`: the script runs unless it already does.
    pub(super) fn live_turn_posted(&self, this: &Arc<MockInner>, db: &mut super::Db, room: Room) {
        let Some(s) = db.live.script.filter(|s| s.room == room) else { return };
        if db.live.running.is_some() || !db.channels.iter().any(|c| c.id == room.channel) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let msg = s.message(Author::Agent(s.atlas), now_ms(), "", MessageStatus::Streaming);
        let id = msg.id;
        let (weak, flag) = (Arc::downgrade(this), cancel.clone());
        if let Err(e) = std::thread::Builder::new().name("mock-live-turn".into()).spawn(move || run(&weak, s, msg, flag)) {
            tracing::warn!("mock: cannot start the live turn: {e}");
            return;
        }
        db.live.seen = true;
        db.live.running = Some((id, cancel));
    }
}

fn run(weak: &Weak<MockInner>, s: Script, msg: Message, cancel: Arc<AtomicBool>) {
    let Some(inner) = weak.upgrade() else { return };
    let (id, delay) = (msg.id, inner.opts.word_delay);
    inner.insert_message(&mut inner.db.lock(), msg);
    drop(inner);
    let turn = Turn { weak, agent: s.atlas, category: s.category, room: s.room, msg: id, cancel, delay, permission: Cell::new(None) };
    let status = match body(&turn, &s) {
        Ok(()) => MessageStatus::Complete,
        Err(Halt::Cancelled) => MessageStatus::Cancelled,
        Err(Halt::Gone) => MessageStatus::Failed { error: "agent went away".into() },
    };
    let Some(inner) = weak.upgrade() else { return };
    let mut db = inner.db.lock();
    inner.end_turn(&mut db, s.room, id, status);
    db.live.running = None;
}

/// `agent` posts `text` while the turn runs.
fn say(t: &Turn<'_>, s: &Script, agent: AgentId, text: &str) -> Result<(), Halt> {
    let inner = t.live()?;
    inner.insert_message(&mut inner.db.lock(), s.message(Author::Agent(agent), now_ms(), text, MessageStatus::Complete));
    Ok(())
}

/// Stream `text`; each of `says` lands after that many of its words, often in the middle of a sentence.
fn write(t: &Turn<'_>, s: &Script, text: &str, says: &[(usize, AgentId, &str)]) -> Result<(), Halt> {
    let index = t.parts_len()?;
    for (n, word) in text.split_inclusive(' ').enumerate() {
        t.delta(PartDelta::Text { index, text: word.into() })?;
        t.sleep(t.delay * 2)?;
        for (_, agent, line) in says.iter().filter(|(at, ..)| *at == n + 1) {
            say(t, s, *agent, line)?;
        }
    }
    Ok(())
}

fn body(t: &Turn<'_>, s: &Script) -> Result<(), Halt> {
    let (quill, bolt) = (s.quill, s.bolt);
    let wait = |words: u32| t.sleep(t.delay * words);
    t.stream("The start has three phases: opening the store, indexing, connecting the agents. I should measure each one before I change anything.", true)?;
    write(
        t,
        s,
        "I'll measure the three phases of the start one by one. First the store: it opens the database, runs the migrations and reads the \
         settings.\n\nThen the index, which walks every file of the project before the window appears. That is where I expect most of the time \
         to go.",
        &[(22, quill, "The parser is not it: a cold parse of the whole workspace takes 180 ms."), (40, bolt, "Good to know. Then I'd bet on the index.")],
    )?;

    let call = |id: &str, name: &str, input| t.push(Part::ToolCall { call_id: id.into(), name: name.into(), input });
    let result = |id: &str, output: &str| t.push(Part::ToolResult { call_id: id.into(), output: output.into(), is_error: false });
    call("live_1", "grep", json!({ "pattern": "fn open", "path": "crates/mlc-store" }))?;
    wait(20)?;
    result("live_1", "crates/mlc-store/src/lib.rs:88: pub fn open(path: &Path) -> Result<Store>")?;
    call("live_2", "bash", json!({ "command": "cargo run --example cold_start -- --trace" }))?;
    wait(45)?;
    say(t, s, quill, "Bolt, does the socket wait for the index?")?;
    wait(55)?;
    say(t, s, bolt, "It does. `serve` is only called after `index.ready()`.")?;
    wait(50)?;
    result("live_2", "store     212 ms\nindex    3480 ms\nconnect   140 ms")?;

    write(
        t,
        s,
        "Measured: the store takes 212 ms, connecting 140 ms and the index 3.5 seconds.\n\nThe window waits for the index although it needs \
         nothing from it. I'll move the indexing behind the first frame, so the window opens at once and the search fills in when it is ready.",
        &[(18, quill, "3.5 seconds! That matches what the owner sees."), (34, bolt, "I'll make the socket answer before the index is there.")],
    )?;
    call("live_3", "edit_file", json!({ "path": "crates/mlc-daemon/src/main.rs", "old": "index.ready().await?;\nserve(socket).await", "new": "tokio::spawn(index.build());\nserve(socket).await" }))?;
    wait(20)?;
    result("live_3", "ok: 1 replacement")?;
    write(t, s, "Done. The cold start is down from 3.8 to 0.4 seconds.\n\n- The window no longer waits for the index.\n- Searches say so while it is still being built.", &[])?;
    t.push(Part::Usage { input_tokens: 8_412, output_tokens: 655, cached_tokens: 6_100 })?;
    Ok(())
}
