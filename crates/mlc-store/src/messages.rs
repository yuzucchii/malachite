//! Messages and history paging.

use crate::Store;
use crate::categories::touch_thread_on;
use crate::codec::{self, sql_u64};
use crate::error::{Result, StoreError};
use mlc_protocol::{Cut, Message, MessageId, MessageStatus, Part, Place, Pos, Room, RoomPage};
use rusqlite::{Connection, OptionalExtension, Params, Row, params};
use std::collections::{BTreeMap, HashMap};

const MSG_COLS: &str = "id, category, channel, thread, author, created_ms, status_json, parts, seq,
    (SELECT cuts FROM message_cuts WHERE message_cuts.seq = messages.seq)";

fn message_row(r: &Row<'_>) -> rusqlite::Result<Message> {
    // Cuts only arrange a turn: ones that cannot be read must not hide the message.
    let cuts = r.get::<_, Option<String>>(9)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    Ok(Message {
        id: codec::id(r, 0)?,
        category: codec::id(r, 1)?,
        room: Room { channel: codec::id(r, 2)?, thread: codec::opt_id(r, 3)? },
        author: codec::json(r, 4)?,
        created_ms: codec::millis(r, 5)?,
        status: codec::json(r, 6)?,
        parts: codec::json(r, 7)?,
        place: Place { seq: r.get::<_, i64>(8)?.max(0) as u64, cuts },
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

/// The messages `rest` selects (what follows `SELECT … FROM messages`), those that still stream with the parts saved
/// since. Two statements: `c` must be in a transaction.
fn messages_on(c: &Connection, rest: &str, params: impl Params) -> Result<Vec<Message>> {
    let mut rows = c
        .prepare_cached(&format!("SELECT {MSG_COLS} FROM messages {rest}"))?
        .query_map(params, message_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for m in rows.iter_mut().filter(|m| m.status == MessageStatus::Streaming) {
        let mut st = c.prepare_cached("SELECT idx, part FROM message_parts WHERE seq = ?1 ORDER BY idx")?;
        for saved in st.query_map([sql_u64(m.place.seq)], |r| Ok((r.get::<_, i64>(0)?, codec::json::<Part>(r, 1)?)))? {
            let (idx, part) = saved?;
            match m.parts.get_mut(idx.max(0) as usize) {
                Some(slot) => *slot = part,
                None => m.parts.push(part),
            }
        }
    }
    Ok(rows)
}

fn get_message_on(c: &Connection, id: MessageId) -> Result<Option<Message>> {
    Ok(messages_on(c, "WHERE id = ?1", [id.to_string()])?.pop())
}

/// Write the row and the cuts of its turn. Returns its `seq`, the place it stands at.
fn write_message(c: &Connection, m: &Message, upsert: bool) -> Result<u64> {
    let seq = write_row(c, m, upsert)?;
    // Never cleared: a turn only moves down, so a copy without cuts does not know of them.
    if !m.place.cuts.is_empty() {
        write_cuts(c, seq, m.room, &m.place.cuts)?;
    }
    Ok(seq)
}

fn write_cuts(c: &Connection, seq: u64, room: Room, cuts: &[Cut]) -> Result<()> {
    let reach = cuts.last().map_or(seq, |c| c.at.seq);
    c.prepare_cached(
        "INSERT INTO message_cuts (seq, channel, thread, reach, cuts) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(seq) DO UPDATE SET channel = excluded.channel, thread = excluded.thread, reach = excluded.reach, cuts = excluded.cuts",
    )?
    .execute(params![sql_u64(seq), room.channel.to_string(), room.thread.map(|t| t.to_string()), sql_u64(reach), serde_json::to_string(cuts)?])?;
    Ok(())
}

/// The cuts of messages copied from another room (`Message::place` = their place there), moved to the same spots between
/// the copies, which stand at `seqs`. A cut behind a message that was not copied goes behind the last copy before it.
fn moved_cuts(msgs: &[Message], seqs: &[u64]) -> Vec<Vec<Cut>> {
    let copies: BTreeMap<u64, u64> = msgs.iter().zip(seqs).map(|(m, seq)| (m.place.seq, *seq)).collect();
    let mut cuts: Vec<Vec<Cut>> = msgs.iter().map(|m| m.place.cuts.clone()).collect();
    let mut order: Vec<(Pos, usize, usize)> =
        cuts.iter().enumerate().flat_map(|(i, v)| v.iter().enumerate().map(move |(k, c)| (c.at, i, k))).collect();
    order.sort_unstable();
    let mut behind: HashMap<u64, u32> = HashMap::new();
    for (at, i, k) in order {
        let seq = copies.range(..=at.seq).next_back().map_or(seqs[i], |(_, s)| *s).max(seqs[i]);
        let n = behind.entry(seq).or_default();
        *n += 1;
        cuts[i][k].at = Pos { seq, n: *n };
    }
    cuts
}

fn write_row(c: &Connection, m: &Message, upsert: bool) -> Result<u64> {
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
    let inserted = c.last_insert_rowid();
    if let Some(th) = m.room.thread {
        touch_thread_on(c, th, m.created_ms)?;
    }
    let seq: i64 = if upsert {
        let seq = c.prepare_cached("SELECT seq FROM messages WHERE id = ?1")?.query_row([m.id.to_string()], |r| r.get(0))?;
        c.prepare_cached("DELETE FROM message_parts WHERE seq = ?1")?.execute([seq])?;
        seq
    } else {
        inserted
    };
    Ok(seq.max(0) as u64)
}

impl Store {
    /// Insert a new message. Its category, channel (and thread) must exist.
    /// Bumps the thread's `updated_ms` when posted in a thread. Returns its `seq` ([`Place::seq`]).
    pub fn insert_message(&self, m: &Message) -> Result<u64> { self.write(|c| write_message(c, m, false)) }

    /// [`Store::insert_message`], and in the same transaction the running turns that make way for it: `moved` gets the
    /// new message's `seq` and gives the turns that changed, which are saved and handed back.
    pub fn insert_message_moving(&self, m: &Message, moved: impl FnOnce(u64) -> Vec<Message>) -> Result<(u64, Vec<Message>)> {
        self.write(|c| {
            let seq = write_message(c, m, false)?;
            let turns = moved(seq);
            for t in &turns {
                write_message(c, t, true)?;
            }
            Ok((seq, turns))
        })
    }

    /// Insert or update a message in place (keeps its position in history).
    /// Used for streaming checkpoints and on finish.
    pub fn upsert_message(&self, m: &Message) -> Result<()> { self.write(|c| write_message(c, m, true).map(|_| ())) }

    /// Save the parts of streaming messages that changed (their place in the message, and what stands there now), all or
    /// none. Reads give the message with them. [`Store::upsert_message`] writes a turn from its beginning each time,
    /// which for one of hundreds of calls is megabytes per call. `NotFound` if one is not there or does not stream.
    pub fn save_parts(&self, msgs: &[(MessageId, Vec<(usize, &Part)>)]) -> Result<()> {
        self.write(|c| {
            for (id, parts) in msgs {
                let seq: i64 = c
                    .prepare_cached("SELECT seq FROM messages WHERE id = ?1 AND status = 'streaming'")?
                    .query_row([id.to_string()], |r| r.get(0))
                    .optional()?
                    .ok_or_else(|| StoreError::not_found(format!("running message {id}")))?;
                let mut st = c.prepare_cached(
                    "INSERT INTO message_parts (seq, idx, part) VALUES (?1, ?2, ?3)
                     ON CONFLICT(seq, idx) DO UPDATE SET part = excluded.part",
                )?;
                for (idx, part) in parts {
                    st.execute(params![seq, sql_u64(*idx as u64), serde_json::to_string(part)?])?;
                }
            }
            Ok(())
        })
    }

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
    ///
    /// For copies of another room: a message's `place` is read as its place there, and its cuts are moved to the same
    /// spots between the copies. Returns the new places, in the order of `msgs`.
    pub fn insert_messages(&self, msgs: &[Message]) -> Result<Vec<Place>> {
        self.write(|c| {
            let seqs = msgs.iter().map(|m| write_row(c, m, false)).collect::<Result<Vec<u64>>>()?;
            let places: Vec<Place> = moved_cuts(msgs, &seqs).into_iter().zip(&seqs).map(|(cuts, seq)| Place { seq: *seq, cuts }).collect();
            for (m, p) in msgs.iter().zip(&places) {
                if !p.cuts.is_empty() {
                    write_cuts(c, p.seq, m.room, &p.cuts)?;
                }
            }
            Ok(places)
        })
    }

    pub fn get_message(&self, id: MessageId) -> Result<Option<Message>> {
        self.read(|c| get_message_on(&*c.unchecked_transaction()?, id))
    }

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
            let rows = messages_on(&tx, "WHERE channel = ?1 AND thread IS ?2 AND seq <= ?3 ORDER BY seq", params![channel, thread, cut])?;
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
                    messages_on(
                        &tx,
                        "WHERE channel = ?1 AND thread IS ?2 AND seq < ?3 ORDER BY seq DESC LIMIT ?4",
                        params![channel, thread, cursor, limit as i64],
                    )?
                }
                (Some(b), None) => messages_on(
                    &tx,
                    "WHERE channel = ?1 AND thread IS ?2 AND id < ?3 ORDER BY seq DESC LIMIT ?4",
                    params![channel, thread, b.to_string(), limit as i64],
                )?,
            };
            tx.commit()?;
            rows.reverse();
            Ok(rows)
        })
    }

    /// A page of a room with the turns that reach into it: what [`RoomPage::of`] gives for the whole room in memory.
    /// `before` = the [`RoomPage::floor`] of the page after it (exclusive), `None` = the newest page.
    pub fn room_page(&self, room: Room, before: Option<u64>, limit: u32) -> Result<RoomPage> {
        if limit == 0 {
            return Ok(RoomPage::default());
        }
        let channel = room.channel.to_string();
        let thread = room.thread.map(|t| t.to_string());
        self.read(|c| {
            let tx = c.unchecked_transaction()?; // one snapshot for the page and what reaches into it
            let mut messages = messages_on(
                &tx,
                "WHERE channel = ?1 AND thread IS ?2 AND seq < ?3 ORDER BY seq DESC LIMIT ?4",
                params![channel, thread, before.map_or(i64::MAX, sql_u64), limit as i64 + 1],
            )?;
            let has_more = messages.len() > limit as usize;
            messages.truncate(limit as usize);
            messages.reverse();
            let Some(first) = messages.first().map(|m| m.place.seq).filter(|_| has_more) else {
                return Ok(RoomPage { messages, reaching_in: Vec::new(), has_more });
            };
            // A turn whose newest segment is above the page has none in it; the others are looked at one by one.
            let running = if before.is_none() {
                "UNION SELECT seq FROM messages WHERE status = 'streaming' AND channel = ?1 AND thread IS ?2 AND seq < ?3"
            } else {
                ""
            };
            let mut reaching_in = messages_on(
                &tx,
                &format!(
                    "WHERE seq IN (
                         SELECT seq FROM message_cuts WHERE channel = ?1 AND thread IS ?2 AND reach >= ?3 AND seq < ?3 {running}
                     ) ORDER BY seq"
                ),
                params![channel, thread, sql_u64(first)],
            )?;
            reaching_in.retain(|m| {
                m.place.cuts.iter().any(|c| c.at.seq >= first && before.is_none_or(|b| c.at.seq < b))
                    || before.is_none() && m.status == MessageStatus::Streaming
            });
            Ok(RoomPage { messages, reaching_in, has_more })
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
        self.read(|c| messages_on(&*c.unchecked_transaction()?, "WHERE status = 'streaming' ORDER BY seq", []))
    }

    /// Set every `Streaming` message to `status` (e.g. `Failed` after a daemon
    /// restart) and return the updated messages, oldest first.
    pub fn finish_streaming_messages(&self, status: &MessageStatus) -> Result<Vec<Message>> {
        let tag = status_tag(status);
        let json = serde_json::to_string(status)?;
        self.write(|c| {
            let mut rows = messages_on(c, "WHERE status = 'streaming' ORDER BY seq", [])?;
            c.prepare_cached("UPDATE messages SET status = ?1, status_json = ?2 WHERE status = 'streaming'")?
                .execute(params![tag, json])?;
            for m in &mut rows {
                // What was saved by parts goes into the message.
                c.prepare_cached("UPDATE messages SET parts = ?2 WHERE seq = ?1 AND seq IN (SELECT seq FROM message_parts)")?
                    .execute(params![sql_u64(m.place.seq), serde_json::to_string(&m.parts)?])?;
                m.status = status.clone();
            }
            // Nothing streams any more. A build without the table can have ended a message and left its parts.
            c.execute("DELETE FROM message_parts", [])?;
            Ok(rows)
        })
    }
}
