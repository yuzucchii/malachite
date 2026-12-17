//! Memory records with their pins and links (docs/specs/memory-retrieval.md).
//!
//! The store only keeps rows. Matching and ranking happen per query in
//! `mlc-memory` over what [`Store::memory_scope`] returns; nothing here builds
//! or persists any search structure.

use crate::Store;
use crate::codec::{self, sql_u64};
use crate::error::{Result, StoreError};
use mlc_protocol::{CategoryId, ChangesetId, MemoryId, MemoryPin, MemoryRecord, MemoryTier};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::HashMap;

const COLS: &str = "id, category, tier, kind, title, body, tags, author, session, created_ms, changeset, needs_review";

const DERIVED_FROM: &str = "derived_from";
const DEPENDS_ON: &str = "depends_on";

fn record_row(r: &Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let session: Option<String> = r.get(8)?;
    let changeset: Option<String> = r.get(10)?;
    Ok(MemoryRecord {
        id: codec::id(r, 0)?,
        category: codec::opt_id(r, 1)?,
        tier: codec::enum_from_tag(r, 2)?,
        kind: codec::enum_from_tag(r, 3)?,
        title: r.get(4)?,
        body: r.get(5)?,
        tags: codec::json(r, 6)?,
        author: codec::json(r, 7)?,
        session: session.map(|s| serde_json::from_str(&s).map_err(|e| codec::conv_err(8, e))).transpose()?,
        created_ms: codec::millis(r, 9)?,
        changeset: changeset
            .map(|s| ChangesetId::from_hex(&s).ok_or_else(|| codec::conv_err(10, format!("invalid change id `{s}`"))))
            .transpose()?,
        needs_review: r.get::<_, i64>(11)? != 0,
        pins: Vec::new(),
        derived_from: Vec::new(),
        depends_on: Vec::new(),
        messages: Vec::new(),
    })
}

/// Fill pins and links of `records` (all rows of the given `WHERE` over `memory_records r`).
fn attach(c: &Connection, records: &mut [MemoryRecord], filter: &str, args: &[&dyn rusqlite::ToSql]) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let at: HashMap<MemoryId, usize> = records.iter().enumerate().map(|(i, r)| (r.id, i)).collect();
    let sql = format!(
        "SELECT p.record, p.path, p.version FROM memory_pins p JOIN memory_records r ON r.id = p.record
         WHERE {filter} ORDER BY p.record, p.pos"
    );
    let mut st = c.prepare_cached(&sql)?;
    let mut rows = st.query(args)?;
    while let Some(row) = rows.next()? {
        let id: MemoryId = codec::id(row, 0)?;
        if let Some(&i) = at.get(&id) {
            records[i].pins.push(MemoryPin { path: row.get(1)?, version: row.get(2)? });
        }
    }
    let sql = format!(
        "SELECT e.src, e.dst, e.kind FROM memory_edges e JOIN memory_records r ON r.id = e.src
         WHERE {filter} ORDER BY e.src, e.pos"
    );
    let mut st = c.prepare_cached(&sql)?;
    let mut rows = st.query(args)?;
    while let Some(row) = rows.next()? {
        let src: MemoryId = codec::id(row, 0)?;
        let dst: MemoryId = codec::id(row, 1)?;
        let kind: String = row.get(2)?;
        if let Some(&i) = at.get(&src) {
            match kind.as_str() {
                DERIVED_FROM => records[i].derived_from.push(dst),
                DEPENDS_ON => records[i].depends_on.push(dst),
                _ => {}
            }
        }
    }
    let sql = format!(
        "SELECT m.record, m.message FROM memory_messages m JOIN memory_records r ON r.id = m.record
         WHERE {filter} ORDER BY m.record, m.pos"
    );
    let mut st = c.prepare_cached(&sql)?;
    let mut rows = st.query(args)?;
    while let Some(row) = rows.next()? {
        let id: MemoryId = codec::id(row, 0)?;
        if let Some(&i) = at.get(&id) {
            records[i].messages.push(codec::id(row, 1)?);
        }
    }
    Ok(())
}

fn get_memory_on(c: &Connection, id: MemoryId) -> Result<Option<MemoryRecord>> {
    let rec = c
        .prepare_cached(&format!("SELECT {COLS} FROM memory_records WHERE id = ?1"))?
        .query_row([id.to_string()], record_row)
        .optional()?;
    let Some(rec) = rec else { return Ok(None) };
    let mut recs = [rec];
    let id = id.to_string();
    attach(c, &mut recs, "r.id = ?1", &[&id])?;
    let [rec] = recs;
    Ok(Some(rec))
}

impl Store {
    /// Insert a new record with its pins and links. Linked records must exist
    /// (else [`StoreError::Constraint`]), and a record cannot link to itself.
    pub fn insert_memory(&self, m: &MemoryRecord) -> Result<()> {
        if m.derived_from.contains(&m.id) || m.depends_on.contains(&m.id) {
            return Err(StoreError::Constraint("a memory record cannot link to itself".into()));
        }
        self.write(|c| {
            c.prepare_cached(
                "INSERT INTO memory_records (id, category, tier, kind, title, body, tags, author, session, created_ms, changeset, needs_review)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?
            .execute(params![
                m.id.to_string(),
                m.category.map(|c| c.to_string()),
                codec::enum_tag(&m.tier)?,
                codec::enum_tag(&m.kind)?,
                m.title,
                m.body,
                serde_json::to_string(&m.tags)?,
                serde_json::to_string(&m.author)?,
                m.session.map(|s| serde_json::to_string(&s)).transpose()?,
                sql_u64(m.created_ms),
                m.changeset.map(|c| c.to_hex()),
                m.needs_review as i64,
            ])?;
            let mut pin = c.prepare_cached("INSERT INTO memory_pins (record, pos, path, version) VALUES (?1, ?2, ?3, ?4)")?;
            for (pos, p) in m.pins.iter().enumerate() {
                pin.execute(params![m.id.to_string(), pos as i64, p.path, p.version])?;
            }
            let mut edge = c.prepare_cached("INSERT OR IGNORE INTO memory_edges (src, dst, kind, pos) VALUES (?1, ?2, ?3, ?4)")?;
            let links = m.derived_from.iter().map(|d| (d, DERIVED_FROM)).chain(m.depends_on.iter().map(|d| (d, DEPENDS_ON)));
            for (pos, (dst, kind)) in links.enumerate() {
                edge.execute(params![m.id.to_string(), dst.to_string(), kind, pos as i64])?;
            }
            let mut msg = c.prepare_cached("INSERT OR IGNORE INTO memory_messages (record, pos, message) VALUES (?1, ?2, ?3)")?;
            for (pos, id) in m.messages.iter().enumerate() {
                msg.execute(params![m.id.to_string(), pos as i64, id.to_string()])?;
            }
            Ok(())
        })
    }

    pub fn get_memory(&self, id: MemoryId) -> Result<Option<MemoryRecord>> { self.read(|c| get_memory_on(c, id)) }

    /// Every record a search in `category` covers: the category's own plus the
    /// global tier (`category: None` = the global tier only), optionally of
    /// one tier, oldest first, with pins and links.
    pub fn memory_scope(&self, category: Option<CategoryId>, tier: Option<MemoryTier>) -> Result<Vec<MemoryRecord>> {
        let cat = category.map(|c| c.to_string());
        let tier = tier.map(|t| codec::enum_tag(&t)).transpose()?;
        let filter = "(r.category IS NULL OR r.category = ?1) AND (?2 IS NULL OR r.tier = ?2)";
        self.read(|c| {
            let mut recs = c
                .prepare_cached(&format!(
                    "SELECT {} FROM memory_records r WHERE {filter} ORDER BY r.created_ms, r.id",
                    COLS.split(", ").map(|col| format!("r.{col}")).collect::<Vec<_>>().join(", ")
                ))?
                .query_map(params![cat, tier], record_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            attach(c, &mut recs, filter, &[&cat, &tier])?;
            Ok(recs)
        })
    }

    /// Records awaiting review in `category` plus the global tier
    /// (`None` = the global tier only), oldest first, with pins and links.
    pub fn memory_needs_review(&self, category: Option<CategoryId>) -> Result<Vec<MemoryRecord>> {
        let cat = category.map(|c| c.to_string());
        let filter = "(r.category IS NULL OR r.category = ?1) AND r.needs_review = 1";
        self.read(|c| {
            let mut recs = c
                .prepare_cached(&format!(
                    "SELECT {} FROM memory_records r WHERE {filter} ORDER BY r.created_ms, r.id",
                    COLS.split(", ").map(|col| format!("r.{col}")).collect::<Vec<_>>().join(", ")
                ))?
                .query_map(params![cat], record_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            attach(c, &mut recs, filter, &[&cat])?;
            Ok(recs)
        })
    }

    /// Set or clear `needs_review`; returns the updated record.
    pub fn set_memory_needs_review(&self, id: MemoryId, needs_review: bool) -> Result<MemoryRecord> {
        self.write(|c| {
            let n = c
                .prepare_cached("UPDATE memory_records SET needs_review = ?2 WHERE id = ?1")?
                .execute(params![id.to_string(), needs_review as i64])?;
            if n == 0 {
                return Err(StoreError::not_found(format!("memory record {id}")));
            }
            get_memory_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("memory record {id}")))
        })
    }

    /// Delete a record (its pins and links go with it, also links pointing at it).
    pub fn delete_memory(&self, id: MemoryId) -> Result<bool> {
        self.write(|c| Ok(c.prepare_cached("DELETE FROM memory_records WHERE id = ?1")?.execute([id.to_string()])? > 0))
    }
}
