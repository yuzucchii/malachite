//! Messages and history paging.

use crate::Store;
use crate::categories::touch_thread_on;
use crate::codec::{self, sql_u64};
use crate::error::{Result, StoreError};
use mlc_protocol::{Message, MessageId, MessageStatus, Room};
use rusqlite::{Connection, OptionalExtension, Row, params};

const MSG_COLS: &str = "id, category, channel, thread, author, created_ms, status_json, parts";

fn message_row(r: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: codec::id(r, 0)?,
        category: codec::id(r, 1)?,
        room: Room { channel: codec::id(r, 2)?, thread: codec::opt_id(r, 3)? },
        author: codec::json(r, 4)?,
        created_ms: codec::millis(r, 5)?,
        status: codec::json(r, 6)?,
        parts: codec::json(r, 7)?,
        place: Default::default(),
    })
}

pub(crate) fn status_tag(s: &MessageStatus) -> &'static str {
    match s {
        MessageStatus::Streaming => "streaming",
        MessageStatus::Complete => "complete",
        MessageStatus::Failed { .. } => "failed",
        MessageStatus::Cancelled => "cancelled",
    }
}

fn get_message_on(c: &Connection, id: MessageId) -> Result<Option<Message>> {
    Ok(c.prepare_cached(&format!("SELECT {MSG_COLS} FROM messages WHERE id = ?1"))?
        .query_row([id.to_string()], message_row)
        .optional()?)
}

fn write_message(c: &Connection, m: &Message, upsert: bool) -> Result<()> {
    let sql = if upsert {
        "INSERT INTO messages (id, category, channel, thread, author, created_ms, status, status_json, parts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET category = excluded.category, channel = excluded.channel,
             thread = excluded.thread, author = excluded.author, created_ms = excluded.created_ms,
             status = excluded.status, status_json = excluded.status_json, parts = excluded.parts"
    } else {
        "INSERT INTO messages (id, category, channel, thread, author, created_ms, status, status_json, parts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
    };
    c.prepare_cached(sql)?.execute(params![
        m.id.to_string(),
        m.category.to_string(),
        m.room.channel.to_string(),
        m.room.thread.map(|t| t.to_string()),
        serde_json::to_string(&m.author)?,
        sql_u64(m.created_ms),
        status_tag(&m.status),
        serde_json::to_string(&m.status)?,
        serde_json::to_string(&m.parts)?,
    ])?;
    if let Some(th) = m.room.thread {
        touch_thread_on(c, th, m.created_ms)?;
    }
    Ok(())
}

impl Store {
    /// Insert a new message. Its category, channel (and thread) must exist.
    /// Bumps the thread's `updated_ms` when posted in a thread.
    pub fn insert_message(&self, m: &Message) -> Result<()> { self.write(|c| write_message(c, m, false)) }

    /// Insert or update a message in place (keeps its position in history).
    /// Used for streaming checkpoints and on finish.
    pub fn upsert_message(&self, m: &Message) -> Result<()> { self.write(|c| write_message(c, m, true)) }

    /// Upsert many messages in one transaction (e.g. a throttled checkpoint
    /// of all streaming messages). Order of `msgs` is the insertion order.
    pub fn upsert_messages(&self, msgs: &[Message]) -> Result<()> {
        self.write(|c| {
            for m in msgs {
                write_message(c, m, true)?;
            }
            Ok(())
        })
    }

    /// Insert many new messages in one transaction, in order (all or none:
    /// an id that already exists fails the whole batch). Thread `updated_ms`
    /// is bumped as for [`Store::insert_message`].
    pub fn insert_messages(&self, msgs: &[Message]) -> Result<()> {
        self.write(|c| {
            for m in msgs {
                write_message(c, m, false)?;
            }
            Ok(())
        })
    }

    pub fn get_message(&self, id: MessageId) -> Result<Option<Message>> { self.read(|c| get_message_on(c, id)) }

    /// A room's messages **oldest first**, up to and including `through`
    /// (the whole room when `None`), and the creation time of the message
    /// that follows `through` (`None` when it is the last one, or for the
    /// whole room). `NotFound` if `through` is not a message of `room`.
    pub fn messages_through(&self, room: Room, through: Option<MessageId>) -> Result<(Vec<Message>, Option<u64>)> {
        let channel = room.channel.to_string();
        let thread = room.thread.map(|t| t.to_string());
        self.read(|c| {
            let tx = c.unchecked_transaction()?; // one snapshot for the cut and the rows
            let cut: i64 = match through {
                None => i64::MAX,
                Some(id) => tx
                    .prepare_cached("SELECT seq FROM messages WHERE id = ?1 AND channel = ?2 AND thread IS ?3")?
                    .query_row(params![id.to_string(), channel, thread], |r| r.get(0))
                    .optional()?
                    .ok_or_else(|| StoreError::not_found(format!("message {id} in this room")))?,
            };
            let rows = tx
                .prepare_cached(&format!("SELECT {MSG_COLS} FROM messages WHERE channel = ?1 AND thread IS ?2 AND seq <= ?3 ORDER BY seq"))?
                .query_map(params![channel, thread, cut], message_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let next: Option<i64> = if through.is_none() {
                None
            } else {
                tx.prepare_cached("SELECT created_ms FROM messages WHERE channel = ?1 AND thread IS ?2 AND seq > ?3 ORDER BY seq LIMIT 1")?
                    .query_row(params![channel, thread, cut], |r| r.get(0))
                    .optional()?
            };
            tx.commit()?;
            Ok((rows, next.map(|ms| ms.max(0) as u64)))
        })
    }

    /// Read-modify-write a message atomically. `f` may not change the id.
    pub fn update_message(&self, id: MessageId, f: impl FnOnce(&mut Message)) -> Result<Message> {
        self.write(|c| {
            let mut m = get_message_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("message {id}")))?;
            f(&mut m);
            m.id = id;
            write_message(c, &m, true)?;
            Ok(m)
        })
    }

    /// One page of a room's history, **newest-last**.
    ///
    /// Returns up to `limit` messages that come strictly before `before`
    /// (exclusive cursor) in insertion order; `None` = the latest messages.
    /// To page backwards, pass the id of the first (oldest) message of the
    /// previous page. If `before` is not a message of this room (e.g. it was
    /// deleted), messages whose id (ULID, i.e. time) sorts before it are returned.
    pub fn history(&self, room: Room, before: Option<MessageId>, limit: u32) -> Result<Vec<Message>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let channel = room.channel.to_string();
        let thread = room.thread.map(|t| t.to_string());
        self.read(|c| {
            let tx = c.unchecked_transaction()?; // one consistent snapshot for cursor + page
            let exact: Option<i64> = match before {
                None => None,
                Some(b) => tx
                    .prepare_cached("SELECT seq FROM messages WHERE id = ?1 AND channel = ?2 AND thread IS ?3")?
                    .query_row(params![b.to_string(), channel, thread], |r| r.get(0))
                    .optional()?,
            };
            let mut rows = match (before, exact) {
                (None, _) | (Some(_), Some(_)) => {
                    let cursor = exact.unwrap_or(i64::MAX);
                    tx.prepare_cached(&format!(
                        "SELECT {MSG_COLS} FROM messages
                         WHERE channel = ?1 AND thread IS ?2 AND seq < ?3
                         ORDER BY seq DESC LIMIT ?4"
                    ))?
                    .query_map(params![channel, thread, cursor, limit as i64], message_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                }
                (Some(b), None) => tx
                    .prepare_cached(&format!(
                        "SELECT {MSG_COLS} FROM messages
                         WHERE channel = ?1 AND thread IS ?2 AND id < ?3
                         ORDER BY seq DESC LIMIT ?4"
                    ))?
                    .query_map(params![channel, thread, b.to_string(), limit as i64], message_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            };
            tx.commit()?;
            rows.reverse();
            Ok(rows)
        })
    }

    /// Number of messages in a room.
    pub fn message_count(&self, room: Room) -> Result<u64> {
        self.read(|c| {
            let n: i64 = c
                .prepare_cached("SELECT count(*) FROM messages WHERE channel = ?1 AND thread IS ?2")?
                .query_row(params![room.channel.to_string(), room.thread.map(|t| t.to_string())], |r| r.get(0))?;
            Ok(n.max(0) as u64)
        })
    }

    pub fn delete_message(&self, id: MessageId) -> Result<bool> {
        self.write(|c| Ok(c.prepare_cached("DELETE FROM messages WHERE id = ?1")?.execute([id.to_string()])? > 0))
    }

    /// Delete every message of one room (a text channel, or one forum thread;
    /// a channel's threads are other rooms and keep theirs). The room itself
    /// stays, and so does a thread's `updated_ms`. Returns how many were deleted.
    pub fn delete_room_messages(&self, room: Room) -> Result<u64> {
        self.write(|c| {
            let n = c
                .prepare_cached("DELETE FROM messages WHERE channel = ?1 AND thread IS ?2")?
                .execute(params![room.channel.to_string(), room.thread.map(|t| t.to_string())])?;
            Ok(n as u64)
        })
    }

    /// All messages still marked `Streaming` (oldest first).
    pub fn streaming_messages(&self) -> Result<Vec<Message>> {
        self.read(|c| {
            let mut st =
                c.prepare_cached(&format!("SELECT {MSG_COLS} FROM messages WHERE status = 'streaming' ORDER BY seq"))?;
            let rows = st.query_map([], message_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Set every `Streaming` message to `status` (e.g. `Failed` after a daemon
    /// restart) and return the updated messages, oldest first.
    pub fn finish_streaming_messages(&self, status: &MessageStatus) -> Result<Vec<Message>> {
        let tag = status_tag(status);
        let json = serde_json::to_string(status)?;
        self.write(|c| {
            let mut st =
                c.prepare_cached(&format!("SELECT {MSG_COLS} FROM messages WHERE status = 'streaming' ORDER BY seq"))?;
            let mut rows = st.query_map([], message_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            drop(st);
            c.prepare_cached("UPDATE messages SET status = ?1, status_json = ?2 WHERE status = 'streaming'")?
                .execute(params![tag, json])?;
            for m in &mut rows {
                m.status = status.clone();
            }
            Ok(rows)
        })
    }
}
