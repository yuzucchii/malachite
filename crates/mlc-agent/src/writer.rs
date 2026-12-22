//! Streaming assistant message builder + cancellation token.

use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::{Author, Event, Message, MessageId, MessageStatus, Part, PartDelta};
use std::sync::Arc;
use tokio::sync::watch;

/// Builds one `Streaming` assistant message and mirrors every change as an
/// [`Event`]. Keeps a local copy so delta indices are always consistent.
pub(crate) struct MessageWriter {
    env: Arc<dyn AgentEnv>,
    pub msg: Message,
    finished: bool,
}

impl MessageWriter {
    pub fn create(env: Arc<dyn AgentEnv>, ctx: &AgentCtx) -> Self {
        let msg = Message {
            id: MessageId::new(),
            category: ctx.category,
            room: ctx.room,
            author: Author::Agent(ctx.agent),
            created_ms: mlc_protocol::now_ms(),
            parts: vec![],
            status: MessageStatus::Streaming,
            place: Default::default(),
        };
        env.emit(Event::MessageCreated(msg.clone()));
        Self { env, msg, finished: false }
    }

    pub fn id(&self) -> MessageId { self.msg.id }

    fn delta(&mut self, delta: PartDelta) {
        self.msg.apply(&delta);
        self.env.emit(Event::MessageDelta { id: self.msg.id, category: self.msg.category, room: self.msg.room, delta });
    }

    pub fn text(&mut self, text: &str) {
        if text.is_empty() { return; }
        let index = match self.msg.parts.last() {
            Some(Part::Text { .. }) => self.msg.parts.len() - 1,
            _ => self.msg.parts.len(),
        };
        self.delta(PartDelta::Text { index, text: text.to_string() });
    }

    pub fn reasoning(&mut self, text: &str) {
        if text.is_empty() { return; }
        let index = match self.msg.parts.last() {
            Some(Part::Reasoning { .. }) => self.msg.parts.len() - 1,
            _ => self.msg.parts.len(),
        };
        self.delta(PartDelta::Reasoning { index, text: text.to_string() });
    }

    /// Push a complete part; returns its index.
    pub fn push(&mut self, part: Part) -> usize {
        let idx = self.msg.parts.len();
        self.delta(PartDelta::Push { part });
        idx
    }

    pub fn replace(&mut self, index: usize, part: Part) { self.delta(PartDelta::Replace { index, part }); }

    fn drop_reasoning(&mut self) {
        let reasoning: Vec<usize> =
            self.msg.parts.iter().enumerate().filter(|(_, p)| matches!(p, Part::Reasoning { .. })).map(|(i, _)| i).collect();
        for index in reasoning {
            self.replace(index, Part::Text { text: String::new() });
        }
    }

    /// Finish the message. Reasoning is streamed to the UI but never kept:
    /// every `Part::Reasoning` is first replaced by an empty text part (the
    /// protocol has no "remove part" delta; empty text renders as nothing
    /// and keeps the indices of later parts stable), so neither the daemon's
    /// persisted copy nor any client keeps it past the end of the turn.
    pub fn finish(&mut self, status: MessageStatus) {
        if self.finished { return; }
        self.finished = true;
        self.drop_reasoning();
        self.msg.status = status.clone();
        self.env.emit(Event::MessageFinished { id: self.msg.id, category: self.msg.category, room: self.msg.room, status });
    }
}

impl Drop for MessageWriter {
    fn drop(&mut self) {
        // Never leave a message stuck in `Streaming`.
        if !self.finished {
            self.finish(MessageStatus::Cancelled);
        }
    }
}

/// Cheap cloneable cancellation token.
#[derive(Clone)]
pub(crate) struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
    rx: watch::Receiver<bool>,
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self { tx: Arc::new(tx), rx }
    }
    pub fn cancel(&self) { let _ = self.tx.send(true); }
    pub fn is_cancelled(&self) -> bool { *self.rx.borrow() }
    pub async fn cancelled(&self) {
        let mut rx = self.rx.clone();
        let _ = rx.wait_for(|v| *v).await;
    }
}
