//! Persistent approvals and permission requests.

use crate::Store;
use crate::codec::{self, enum_tag, sql_u64};
use crate::error::{Result, StoreError};
use mlc_protocol::{
    AgentId, CategoryId, Millis, PermissionId, PermissionRequest, PermissionResolution, PermissionScope,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

/// A remembered "allow always" decision, keyed on
/// `(scope, category, agent, signature)`.
///
/// Conventions (not enforced): `Global` → `category = None, agent = None`;
/// `Category` → `category = Some`; `Agent` → `agent = Some` (and usually the
/// agent's category). Agent-scoped approvals are deleted with their agent.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Approval {
    pub scope: PermissionScope,
    pub category: Option<CategoryId>,
    pub agent: Option<AgentId>,
    /// Normalized command signature, e.g. `cargo test`.
    pub signature: String,
    pub created_ms: Millis,
}

fn approval_row(r: &Row<'_>) -> rusqlite::Result<Approval> {
    Ok(Approval {
        scope: codec::enum_from_tag(r, 0)?,
        category: codec::opt_id(r, 1)?,
        agent: codec::opt_id(r, 2)?,
        signature: r.get(3)?,
        created_ms: codec::millis(r, 4)?,
    })
}

const APPROVAL_COLS: &str = "scope, category, agent, signature, created_ms";

fn get_permission_on(c: &Connection, id: PermissionId) -> Result<Option<PermissionRequest>> {
    Ok(c.prepare_cached("SELECT request FROM permissions WHERE id = ?1")?
        .query_row([id.to_string()], |r| codec::json(r, 0))
        .optional()?)
}

fn write_permission(c: &Connection, p: &PermissionRequest) -> Result<()> {
    c.prepare_cached(
        "INSERT INTO permissions (id, category, agent, pending, created_ms, request) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET category = excluded.category, agent = excluded.agent,
             pending = excluded.pending, created_ms = excluded.created_ms, request = excluded.request",
    )?
    .execute(params![
        p.id.to_string(),
        p.category.to_string(),
        p.agent.to_string(),
        matches!(p.resolution, PermissionResolution::Pending),
        sql_u64(p.created_ms),
        serde_json::to_string(p)?,
    ])?;
    Ok(())
}

impl Store {
    // ───────────────────────────── approvals ──────────────────────────────

    /// Remember an approval. Returns `true` if it was new, `false` if an
    /// approval with the same key already existed (left unchanged).
    /// A `Some(category)` must exist.
    pub fn add_approval(&self, a: &Approval) -> Result<bool> {
        let scope = enum_tag(&a.scope)?;
        self.write(|c| {
            let n = c
                .prepare_cached(
                    "INSERT OR IGNORE INTO approvals (scope, category, agent, signature, created_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?
                .execute(params![
                    scope,
                    a.category.map(|x| x.to_string()),
                    a.agent.map(|x| x.to_string()),
                    a.signature,
                    sql_u64(a.created_ms),
                ])?;
            Ok(n > 0)
        })
    }

    /// Every stored approval, oldest first.
    pub fn list_approvals(&self) -> Result<Vec<Approval>> {
        self.read(|c| {
            let rows = c
                .prepare_cached(&format!("SELECT {APPROVAL_COLS} FROM approvals ORDER BY created_ms, id"))?
                .query_map([], approval_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Approvals relevant to one category: those with `category = Some(category)`
    /// plus those with no category (global), oldest first.
    pub fn list_approvals_for(&self, category: CategoryId) -> Result<Vec<Approval>> {
        self.read(|c| {
            let rows = c
                .prepare_cached(&format!(
                    "SELECT {APPROVAL_COLS} FROM approvals WHERE category = ?1 OR category IS NULL
                     ORDER BY created_ms, id"
                ))?
                .query_map([category.to_string()], approval_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Remove the approval with the same `(scope, category, agent, signature)`
    /// key as `a` (`created_ms` is ignored). Returns `false` if none matched.
    pub fn remove_approval(&self, a: &Approval) -> Result<bool> {
        let scope = enum_tag(&a.scope)?;
        self.write(|c| {
            let n = c
                .prepare_cached(
                    "DELETE FROM approvals WHERE scope = ?1 AND category IS ?2 AND agent IS ?3 AND signature = ?4",
                )?
                .execute(params![
                    scope,
                    a.category.map(|x| x.to_string()),
                    a.agent.map(|x| x.to_string()),
                    a.signature
                ])?;
            Ok(n > 0)
        })
    }

    // ───────────────────────────── permission requests ────────────────────

    /// Insert or update a permission request (its category must exist).
    pub fn upsert_permission(&self, p: &PermissionRequest) -> Result<()> { self.write(|c| write_permission(c, p)) }

    pub fn get_permission(&self, id: PermissionId) -> Result<Option<PermissionRequest>> {
        self.read(|c| get_permission_on(c, id))
    }

    /// All permission requests (any resolution) of a category, or of every
    /// category with `None`, oldest first.
    pub fn list_permissions(&self, category: Option<CategoryId>) -> Result<Vec<PermissionRequest>> {
        self.query_permissions(category, false)
    }

    /// Only `Pending` permission requests, oldest first.
    pub fn list_pending_permissions(&self, category: Option<CategoryId>) -> Result<Vec<PermissionRequest>> {
        self.query_permissions(category, true)
    }

    fn query_permissions(&self, category: Option<CategoryId>, pending_only: bool) -> Result<Vec<PermissionRequest>> {
        let pending = if pending_only { " AND pending = 1" } else { "" };
        self.read(|c| {
            let rows = match category {
                Some(cat) => c
                    .prepare_cached(&format!(
                        "SELECT request FROM permissions WHERE category = ?1{pending} ORDER BY created_ms, id"
                    ))?
                    .query_map([cat.to_string()], |r| codec::json(r, 0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                None => c
                    .prepare_cached(&format!(
                        "SELECT request FROM permissions WHERE 1 = 1{pending} ORDER BY created_ms, id"
                    ))?
                    .query_map([], |r| codec::json(r, 0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            };
            Ok(rows)
        })
    }

    /// Set a request's resolution and return the updated request.
    pub fn resolve_permission(&self, id: PermissionId, resolution: PermissionResolution) -> Result<PermissionRequest> {
        self.write(|c| {
            let mut p = get_permission_on(c, id)?.ok_or_else(|| StoreError::not_found(format!("permission {id}")))?;
            p.resolution = resolution;
            write_permission(c, &p)?;
            Ok(p)
        })
    }

    pub fn delete_permission(&self, id: PermissionId) -> Result<bool> {
        self.write(|c| Ok(c.prepare_cached("DELETE FROM permissions WHERE id = ?1")?.execute([id.to_string()])? > 0))
    }
}
