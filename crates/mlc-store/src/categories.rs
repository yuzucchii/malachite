//! Categories, channels and forum threads.

use crate::Store;
use crate::codec::{self, enum_tag, sql_u64};
use crate::error::{Result, StoreError};
use mlc_protocol::{Category, CategoryId, Channel, ChannelId, ForumThread, Millis, ThreadId};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::path::PathBuf;

const CAT_COLS: &str = "id, name, root, position, created_ms";
const CH_COLS: &str = "id, category, name, kind, topic, position, created_ms, icon, icon_color";
const TH_COLS: &str = "id, channel, category, title, tags, created_ms, updated_ms";

fn category_row(r: &Row<'_>) -> rusqlite::Result<Category> {
    Ok(Category {
        id: codec::id(r, 0)?,
        name: r.get(1)?,
        root: PathBuf::from(r.get::<_, String>(2)?),
        position: codec::u32_col(r, 3)?,
        created_ms: codec::millis(r, 4)?,
    })
}

fn channel_row(r: &Row<'_>) -> rusqlite::Result<Channel> {
    Ok(Channel {
        id: codec::id(r, 0)?,
        category: codec::id(r, 1)?,
        name: r.get(2)?,
        kind: codec::enum_from_tag(r, 3)?,
        topic: r.get(4)?,
        position: codec::u32_col(r, 5)?,
        created_ms: codec::millis(r, 6)?,
        icon: r.get(7)?,
        icon_color: r.get(8)?,
    })
}

fn thread_row(r: &Row<'_>) -> rusqlite::Result<ForumThread> {
    Ok(ForumThread {
        id: codec::id(r, 0)?,
        channel: codec::id(r, 1)?,
        category: codec::id(r, 2)?,
        title: r.get(3)?,
        tags: codec::json(r, 4)?,
        created_ms: codec::millis(r, 5)?,
        updated_ms: codec::millis(r, 6)?,
    })
}

fn get_category_on(c: &Connection, id: CategoryId) -> Result<Option<Category>> {
    Ok(c.prepare_cached(&format!("SELECT {CAT_COLS} FROM categories WHERE id = ?1"))?
        .query_row([id.to_string()], category_row)
        .optional()?)
}

fn get_channel_on(c: &Connection, id: ChannelId) -> Result<Option<Channel>> {
    Ok(c.prepare_cached(&format!("SELECT {CH_COLS} FROM channels WHERE id = ?1"))?
        .query_row([id.to_string()], channel_row)
        .optional()?)
}

fn get_thread_on(c: &Connection, id: ThreadId) -> Result<Option<ForumThread>> {
    Ok(c.prepare_cached(&format!("SELECT {TH_COLS} FROM threads WHERE id = ?1"))?
        .query_row([id.to_string()], thread_row)
        .optional()?)
}

fn write_category(c: &Connection, cat: &Category, upsert: bool) -> Result<()> {
    let sql = if upsert {
        "INSERT INTO categories (id, name, root, position, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, root = excluded.root,
             position = excluded.position, created_ms = excluded.created_ms"
    } else {
        "INSERT INTO categories (id, name, root, position, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)"
    };
    c.prepare_cached(sql)?.execute(params![
        cat.id.to_string(),
        cat.name,
        cat.root.to_string_lossy(),
        cat.position as i64,
        sql_u64(cat.created_ms),
    ])?;
    Ok(())
}

fn write_channel(c: &Connection, ch: &Channel, upsert: bool) -> Result<()> {
    let sql = if upsert {
        "INSERT INTO channels (id, category, name, kind, topic, position, created_ms, icon, icon_color)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET category = excluded.category, name = excluded.name,
             kind = excluded.kind, topic = excluded.topic, position = excluded.position,
             created_ms = excluded.created_ms, icon = excluded.icon, icon_color = excluded.icon_color"
    } else {
        "INSERT INTO channels (id, category, name, kind, topic, position, created_ms, icon, icon_color)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
    };
    c.prepare_cached(sql)?.execute(params![
        ch.id.to_string(),
        ch.category.to_string(),
        ch.name,
        enum_tag(&ch.kind)?,
        ch.topic,
        ch.position as i64,
        sql_u64(ch.created_ms),
        ch.icon,
        ch.icon_color,
    ])?;
    Ok(())
}

fn write_thread(c: &Connection, th: &ForumThread, upsert: bool) -> Result<()> {
    let sql = if upsert {
        "INSERT INTO threads (id, channel, category, title, tags, created_ms, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET channel = excluded.channel, category = excluded.category,
             title = excluded.title, tags = excluded.tags, created_ms = excluded.created_ms,
             updated_ms = excluded.updated_ms"
    } else {
        "INSERT INTO threads (id, channel, category, title, tags, created_ms, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
    };
    c.prepare_cached(sql)?.execute(params![
        th.id.to_string(),
        th.channel.to_string(),
        th.category.to_string(),
        th.title,
        serde_json::to_string(&th.tags)?,
        sql_u64(th.created_ms),
        sql_u64(th.updated_ms),
    ])?;
    Ok(())
}

/// Bump a thread's `updated_ms` (never moves it backwards).
pub(crate) fn touch_thread_on(c: &Connection, id: ThreadId, ms: Millis) -> Result<bool> {
    let n = c
        .prepare_cached("UPDATE threads SET updated_ms = max(updated_ms, ?2) WHERE id = ?1")?
        .execute(params![id.to_string(), sql_u64(ms)])?;
    Ok(n > 0)
}

impl Store {
    // ───────────────────────────── categories ─────────────────────────────

    /// Insert a new category. Fails with [`StoreError::Constraint`] if the id exists.
    pub fn insert_category(&self, cat: &Category) -> Result<()> { self.write(|c| write_category(c, cat, false)) }

    /// Insert or update (in place, no cascade) a category.
    pub fn upsert_category(&self, cat: &Category) -> Result<()> { self.write(|c| write_category(c, cat, true)) }

    pub fn get_category(&self, id: CategoryId) -> Result<Option<Category>> { self.read(|c| get_category_on(c, id)) }

    /// All categories ordered by `position`, then creation time.
    pub fn list_categories(&self) -> Result<Vec<Category>> {
        self.read(|c| {
            let mut st =
                c.prepare_cached(&format!("SELECT {CAT_COLS} FROM categories ORDER BY position, created_ms, id"))?;
            let rows = st.query_map([], category_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Rename a category and return the updated value.
    pub fn rename_category(&self, id: CategoryId, name: &str) -> Result<Category> {
        self.write(|c| {
            let n = c.prepare_cached("UPDATE categories SET name = ?2 WHERE id = ?1")?.execute(params![id.to_string(), name])?;
            if n == 0 {
                return Err(StoreError::not_found(format!("category {id}")));
            }
            get_category_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("category {id}")))
        })
    }

    /// Delete a category and (by cascade) its channels, threads, messages,
    /// agents, permission requests and category-scoped approvals.
    /// Returns `false` if it did not exist.
    pub fn delete_category(&self, id: CategoryId) -> Result<bool> {
        self.write(|c| Ok(c.prepare_cached("DELETE FROM categories WHERE id = ?1")?.execute([id.to_string()])? > 0))
    }

    /// `max(position) + 1` over all categories (0 when empty).
    pub fn next_category_position(&self) -> Result<u32> {
        self.read(|c| {
            let v: Option<i64> = c.query_row("SELECT max(position) FROM categories", [], |r| r.get(0))?;
            Ok(v.map(|p| (p + 1).clamp(0, u32::MAX as i64) as u32).unwrap_or(0))
        })
    }

    // ───────────────────────────── channels ───────────────────────────────

    /// Insert a new channel. Its category must exist.
    pub fn insert_channel(&self, ch: &Channel) -> Result<()> { self.write(|c| write_channel(c, ch, false)) }

    /// Insert or update (in place) a channel.
    pub fn upsert_channel(&self, ch: &Channel) -> Result<()> { self.write(|c| write_channel(c, ch, true)) }

    pub fn get_channel(&self, id: ChannelId) -> Result<Option<Channel>> { self.read(|c| get_channel_on(c, id)) }

    /// Channels of a category ordered by `position`, then creation time.
    pub fn list_channels(&self, category: CategoryId) -> Result<Vec<Channel>> {
        self.read(|c| {
            let mut st = c.prepare_cached(&format!(
                "SELECT {CH_COLS} FROM channels WHERE category = ?1 ORDER BY position, created_ms, id"
            ))?;
            let rows = st.query_map([category.to_string()], channel_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn rename_channel(&self, id: ChannelId, name: &str) -> Result<Channel> {
        self.write(|c| {
            let n = c.prepare_cached("UPDATE channels SET name = ?2 WHERE id = ?1")?.execute(params![id.to_string(), name])?;
            if n == 0 {
                return Err(StoreError::not_found(format!("channel {id}")));
            }
            get_channel_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("channel {id}")))
        })
    }

    pub fn set_channel_topic(&self, id: ChannelId, topic: Option<&str>) -> Result<Channel> {
        self.write(|c| {
            let n =
                c.prepare_cached("UPDATE channels SET topic = ?2 WHERE id = ?1")?.execute(params![id.to_string(), topic])?;
            if n == 0 {
                return Err(StoreError::not_found(format!("channel {id}")));
            }
            get_channel_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("channel {id}")))
        })
    }

    /// Change a channel's icon and/or its color and return the updated channel: `None` keeps a part,
    /// `Some(None)` is its default (the `#`, no color), `Some(Some(name))` sets it. The read and the
    /// write are one transaction, so two changes of different parts never undo each other. Names are
    /// stored as given: the daemon checks them against `mlc_protocol::appearance` first.
    pub fn set_channel_icon(&self, id: ChannelId, icon: Option<Option<&str>>, color: Option<Option<&str>>) -> Result<Channel> {
        self.write(|c| {
            let current = get_channel_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("channel {id}")))?;
            let icon = icon.unwrap_or(current.icon.as_deref());
            let color = color.unwrap_or(current.icon_color.as_deref());
            c.prepare_cached("UPDATE channels SET icon = ?2, icon_color = ?3 WHERE id = ?1")?
                .execute(params![id.to_string(), icon, color])?;
            get_channel_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("channel {id}")))
        })
    }

    /// Delete a channel and (by cascade) its threads, messages and the agents
    /// whose room is in it. Returns `false` if it did not exist.
    pub fn delete_channel(&self, id: ChannelId) -> Result<bool> {
        self.write(|c| Ok(c.prepare_cached("DELETE FROM channels WHERE id = ?1")?.execute([id.to_string()])? > 0))
    }

    /// `max(position) + 1` over the category's channels (0 when empty).
    pub fn next_channel_position(&self, category: CategoryId) -> Result<u32> {
        self.read(|c| {
            let v: Option<i64> =
                c.query_row("SELECT max(position) FROM channels WHERE category = ?1", [category.to_string()], |r| {
                    r.get(0)
                })?;
            Ok(v.map(|p| (p + 1).clamp(0, u32::MAX as i64) as u32).unwrap_or(0))
        })
    }

    // ───────────────────────────── threads ────────────────────────────────

    /// Insert a new forum thread. Its channel and category must exist.
    pub fn insert_thread(&self, th: &ForumThread) -> Result<()> { self.write(|c| write_thread(c, th, false)) }

    /// Insert or update (in place) a forum thread.
    pub fn upsert_thread(&self, th: &ForumThread) -> Result<()> { self.write(|c| write_thread(c, th, true)) }

    pub fn get_thread(&self, id: ThreadId) -> Result<Option<ForumThread>> { self.read(|c| get_thread_on(c, id)) }

    /// Threads of a forum channel, most recently active first.
    pub fn list_threads(&self, forum: ChannelId) -> Result<Vec<ForumThread>> {
        self.read(|c| {
            let mut st = c.prepare_cached(&format!(
                "SELECT {TH_COLS} FROM threads WHERE channel = ?1 ORDER BY updated_ms DESC, created_ms DESC, id DESC"
            ))?;
            let rows = st.query_map([forum.to_string()], thread_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// All threads of a category (any forum), most recently active first.
    pub fn list_category_threads(&self, category: CategoryId) -> Result<Vec<ForumThread>> {
        self.read(|c| {
            let mut st = c.prepare_cached(&format!(
                "SELECT {TH_COLS} FROM threads WHERE category = ?1 ORDER BY updated_ms DESC, created_ms DESC, id DESC"
            ))?;
            let rows = st.query_map([category.to_string()], thread_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn rename_thread(&self, id: ThreadId, title: &str) -> Result<ForumThread> {
        self.write(|c| {
            let n = c.prepare_cached("UPDATE threads SET title = ?2 WHERE id = ?1")?.execute(params![id.to_string(), title])?;
            if n == 0 {
                return Err(StoreError::not_found(format!("thread {id}")));
            }
            get_thread_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("thread {id}")))
        })
    }

    /// Set `updated_ms = max(updated_ms, ms)` and return the thread.
    /// (Inserting a message into a thread does this automatically.)
    pub fn touch_thread(&self, id: ThreadId, ms: Millis) -> Result<ForumThread> {
        self.write(|c| {
            if !touch_thread_on(c, id, ms)? {
                return Err(StoreError::not_found(format!("thread {id}")));
            }
            get_thread_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("thread {id}")))
        })
    }

    /// Delete a thread and (by cascade) its messages and agents.
    pub fn delete_thread(&self, id: ThreadId) -> Result<bool> {
        self.write(|c| Ok(c.prepare_cached("DELETE FROM threads WHERE id = ?1")?.execute([id.to_string()])? > 0))
    }
}
