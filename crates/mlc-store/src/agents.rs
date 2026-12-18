//! Agents (`AgentInfo` as JSON + an opaque `backend_session` + `last_active_ms`).

use crate::Store;
use crate::codec::{self, sql_u64};
use crate::error::{Result, StoreError};
use mlc_protocol::{AgentId, AgentInfo, CategoryId, Millis, Room};
use std::collections::HashMap;
use rusqlite::{Connection, OptionalExtension, params};

fn get_agent_on(c: &Connection, id: AgentId) -> Result<Option<AgentInfo>> {
    Ok(c.prepare_cached("SELECT info FROM agents WHERE id = ?1")?
        .query_row([id.to_string()], |r| codec::json(r, 0))
        .optional()?)
}

/// Writes every column except `backend_session` and `last_active_ms` (left
/// untouched on update).
fn write_agent(c: &Connection, a: &AgentInfo, upsert: bool) -> Result<()> {
    let sql = if upsert {
        "INSERT INTO agents (id, category, channel, thread, created_ms, info) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET category = excluded.category, channel = excluded.channel,
             thread = excluded.thread, created_ms = excluded.created_ms, info = excluded.info"
    } else {
        "INSERT INTO agents (id, category, channel, thread, created_ms, info) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
    };
    c.prepare_cached(sql)?.execute(params![
        a.id.to_string(),
        a.category.to_string(),
        a.room.channel.to_string(),
        a.room.thread.map(|t| t.to_string()),
        sql_u64(a.created_ms),
        serde_json::to_string(a)?,
    ])?;
    Ok(())
}

impl Store {
    /// Insert a new agent. Its category and room (channel/thread) must exist.
    pub fn insert_agent(&self, a: &AgentInfo) -> Result<()> { self.write(|c| write_agent(c, a, false)) }

    /// Insert or update an agent in place. Never touches `backend_session`.
    pub fn upsert_agent(&self, a: &AgentInfo) -> Result<()> { self.write(|c| write_agent(c, a, true)) }

    /// Overwrite an existing agent (every column but `backend_session` and
    /// `last_active_ms`). Never inserts: returns `false`, changing nothing,
    /// when the agent does not exist (e.g. it was deleted meanwhile).
    pub fn replace_agent(&self, a: &AgentInfo) -> Result<bool> {
        self.write(|c| {
            let n = c
                .prepare_cached(
                    "UPDATE agents SET category = ?2, channel = ?3, thread = ?4, created_ms = ?5, info = ?6 WHERE id = ?1",
                )?
                .execute(params![
                    a.id.to_string(),
                    a.category.to_string(),
                    a.room.channel.to_string(),
                    a.room.thread.map(|t| t.to_string()),
                    sql_u64(a.created_ms),
                    serde_json::to_string(a)?,
                ])?;
            Ok(n > 0)
        })
    }

    pub fn get_agent(&self, id: AgentId) -> Result<Option<AgentInfo>> { self.read(|c| get_agent_on(c, id)) }

    /// Agents of one category (or all with `None`), oldest first.
    pub fn list_agents(&self, category: Option<CategoryId>) -> Result<Vec<AgentInfo>> {
        self.read(|c| {
            let rows = match category {
                Some(cat) => c
                    .prepare_cached("SELECT info FROM agents WHERE category = ?1 ORDER BY created_ms, id")?
                    .query_map([cat.to_string()], |r| codec::json(r, 0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                None => c
                    .prepare_cached("SELECT info FROM agents ORDER BY created_ms, id")?
                    .query_map([], |r| codec::json(r, 0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            };
            Ok(rows)
        })
    }

    /// Agents living exactly in `room`, oldest first.
    pub fn agents_in_room(&self, room: Room) -> Result<Vec<AgentInfo>> {
        self.read(|c| {
            let rows = c
                .prepare_cached("SELECT info FROM agents WHERE channel = ?1 AND thread IS ?2 ORDER BY created_ms, id")?
                .query_map(params![room.channel.to_string(), room.thread.map(|t| t.to_string())], |r| {
                    codec::json(r, 0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Read-modify-write an agent atomically (state, mode, token counters…).
    /// `f` may not change the id. Returns the updated agent.
    pub fn update_agent(&self, id: AgentId, f: impl FnOnce(&mut AgentInfo)) -> Result<AgentInfo> {
        self.write(|c| {
            let mut a = get_agent_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("agent {id}")))?;
            f(&mut a);
            a.id = id;
            write_agent(c, &a, true)?;
            Ok(a)
        })
    }

    /// Delete an agent; also drops its permission requests and agent-scoped
    /// approvals. Returns `false` if it did not exist.
    pub fn delete_agent(&self, id: AgentId) -> Result<bool> {
        self.write(|c| Ok(c.prepare_cached("DELETE FROM agents WHERE id = ?1")?.execute([id.to_string()])? > 0))
    }

    /// Store the backend's resumable session id (e.g. Claude Code `session_id`).
    /// `None` clears it. Fails with `NotFound` if the agent does not exist.
    pub fn set_backend_session(&self, id: AgentId, session: Option<&str>) -> Result<()> {
        self.write(|c| {
            let n = c
                .prepare_cached("UPDATE agents SET backend_session = ?2 WHERE id = ?1")?
                .execute(params![id.to_string(), session])?;
            if n == 0 {
                return Err(StoreError::not_found(format!("agent {id}")));
            }
            Ok(())
        })
    }

    /// Record when the agent last started or ended a turn (the LRU order of
    /// the online cap). Fails with `NotFound` if the agent does not exist.
    pub fn set_agent_active(&self, id: AgentId, ms: Millis) -> Result<()> {
        self.write(|c| {
            let n = c
                .prepare_cached("UPDATE agents SET last_active_ms = ?2 WHERE id = ?1")?
                .execute(params![id.to_string(), sql_u64(ms)])?;
            if n == 0 {
                return Err(StoreError::not_found(format!("agent {id}")));
            }
            Ok(())
        })
    }

    /// Last activity of every agent: `last_active_ms`, or `created_ms` for an
    /// agent that never had a turn.
    pub fn agents_last_active(&self) -> Result<HashMap<AgentId, Millis>> {
        self.read(|c| {
            let rows = c
                .prepare_cached("SELECT id, MAX(last_active_ms, created_ms) FROM agents")?
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows.into_iter().filter_map(|(id, ms)| Some((id.parse().ok()?, ms.max(0) as Millis))).collect())
        })
    }

    /// The stored backend session id; `None` if unset or the agent is unknown.
    pub fn backend_session(&self, id: AgentId) -> Result<Option<String>> {
        self.read(|c| {
            Ok(c.prepare_cached("SELECT backend_session FROM agents WHERE id = ?1")?
                .query_row([id.to_string()], |r| r.get::<_, Option<String>>(0))
                .optional()?
                .flatten())
        })
    }
}
