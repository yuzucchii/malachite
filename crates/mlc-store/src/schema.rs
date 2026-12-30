//! Schema + migrations, versioned through `PRAGMA user_version`.
//!
//! Each entry of [`MIGRATIONS`] moves the schema from version `i` to `i + 1`.
//! Never edit a shipped migration; append a new one.

use crate::error::{Result, StoreError};
use rusqlite::{Connection, TransactionBehavior};

const V1: &str = r#"
CREATE TABLE categories (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL,
    root        TEXT NOT NULL,
    position    INTEGER NOT NULL,
    created_ms  INTEGER NOT NULL
);

CREATE TABLE channels (
    id          TEXT PRIMARY KEY NOT NULL,
    category    TEXT NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL,
    topic       TEXT,
    position    INTEGER NOT NULL,
    created_ms  INTEGER NOT NULL
);
CREATE INDEX channels_by_category ON channels(category, position);

CREATE TABLE threads (
    id          TEXT PRIMARY KEY NOT NULL,
    channel     TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    category    TEXT NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
    title       TEXT NOT NULL,
    tags        TEXT NOT NULL,
    created_ms  INTEGER NOT NULL,
    updated_ms  INTEGER NOT NULL
);
CREATE INDEX threads_by_channel ON threads(channel, updated_ms);
CREATE INDEX threads_by_category ON threads(category);

-- `seq` gives a stable insertion order (ULIDs created in the same
-- millisecond are not monotonic); history pages on (channel, thread, seq).
CREATE TABLE messages (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    category    TEXT NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
    channel     TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    thread      TEXT REFERENCES threads(id) ON DELETE CASCADE,
    author      TEXT NOT NULL,
    created_ms  INTEGER NOT NULL,
    status      TEXT NOT NULL,
    status_json TEXT NOT NULL,
    parts       TEXT NOT NULL
);
CREATE INDEX messages_by_room ON messages(channel, thread, seq);
CREATE INDEX messages_by_category ON messages(category);
CREATE INDEX messages_by_thread ON messages(thread) WHERE thread IS NOT NULL;
CREATE INDEX messages_streaming ON messages(status) WHERE status = 'streaming';

CREATE TABLE agents (
    id              TEXT PRIMARY KEY NOT NULL,
    category        TEXT NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
    channel         TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    thread          TEXT REFERENCES threads(id) ON DELETE CASCADE,
    created_ms      INTEGER NOT NULL,
    info            TEXT NOT NULL,
    backend_session TEXT
);
CREATE INDEX agents_by_category ON agents(category, created_ms);
CREATE INDEX agents_by_room ON agents(channel, thread);

CREATE TABLE approvals (
    id          INTEGER PRIMARY KEY,
    scope       TEXT NOT NULL,
    category    TEXT REFERENCES categories(id) ON DELETE CASCADE,
    agent       TEXT,
    signature   TEXT NOT NULL,
    created_ms  INTEGER NOT NULL
);
CREATE UNIQUE INDEX approvals_key
    ON approvals(scope, ifnull(category, ''), ifnull(agent, ''), signature);
CREATE INDEX approvals_by_category ON approvals(category);

CREATE TABLE permissions (
    id          TEXT PRIMARY KEY NOT NULL,
    category    TEXT NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
    agent       TEXT NOT NULL,
    pending     INTEGER NOT NULL,
    created_ms  INTEGER NOT NULL,
    request     TEXT NOT NULL
);
CREATE INDEX permissions_by_category ON permissions(category, created_ms);
CREATE INDEX permissions_by_agent ON permissions(agent);
CREATE INDEX permissions_pending ON permissions(pending) WHERE pending = 1;

CREATE TABLE settings (
    key         TEXT PRIMARY KEY NOT NULL,
    value       TEXT NOT NULL
);

-- Removing an agent (directly or through a channel/category cascade) drops
-- its permission requests and agent-scoped approvals.
CREATE TRIGGER agents_cleanup AFTER DELETE ON agents BEGIN
    DELETE FROM permissions WHERE agent = old.id;
    DELETE FROM approvals WHERE agent = old.id;
END;
"#;

// ── memory (docs/specs/memory-retrieval.md) ──
// Records are per category (`category` NULL = the global tier). Pins and edges
// keep their insertion order (`pos`). Edges only point at records that
// already exist and records are never re-linked, so the graph stays acyclic.
const V2_MEMORY: &str = r#"
CREATE TABLE memory_records (
    id           TEXT PRIMARY KEY NOT NULL,
    category     TEXT REFERENCES categories(id) ON DELETE CASCADE,
    tier         TEXT NOT NULL,
    kind         TEXT NOT NULL,
    title        TEXT NOT NULL,
    body         TEXT NOT NULL,
    tags         TEXT NOT NULL,
    author       TEXT NOT NULL,
    session      TEXT,
    created_ms   INTEGER NOT NULL,
    changeset    TEXT,
    needs_review INTEGER NOT NULL
);
CREATE INDEX memory_by_category ON memory_records(category, tier, created_ms);
CREATE INDEX memory_global ON memory_records(tier, created_ms) WHERE category IS NULL;
CREATE INDEX memory_needs_review ON memory_records(needs_review) WHERE needs_review = 1;

CREATE TABLE memory_pins (
    record   TEXT NOT NULL REFERENCES memory_records(id) ON DELETE CASCADE,
    pos      INTEGER NOT NULL,
    path     TEXT NOT NULL,
    version  TEXT NOT NULL,
    PRIMARY KEY (record, path)
);
CREATE INDEX memory_pins_by_path ON memory_pins(path);

CREATE TABLE memory_edges (
    src   TEXT NOT NULL REFERENCES memory_records(id) ON DELETE CASCADE,
    dst   TEXT NOT NULL REFERENCES memory_records(id) ON DELETE CASCADE,
    kind  TEXT NOT NULL,
    pos   INTEGER NOT NULL,
    PRIMARY KEY (src, dst, kind)
);
CREATE INDEX memory_edges_by_dst ON memory_edges(dst);

-- Room messages a record points at (the unindexed tier is only this). No
-- foreign key to `messages`: a pruned message leaves a dangling id, shown as gone.
CREATE TABLE memory_messages (
    record   TEXT NOT NULL REFERENCES memory_records(id) ON DELETE CASCADE,
    pos      INTEGER NOT NULL,
    message  TEXT NOT NULL,
    PRIMARY KEY (record, message)
);
"#;

// ── persistent agents (docs/specs/agentic-ui.md, Part 1) ──
// When an agent last started or ended a turn: the LRU order of the online cap
// (`agents.max_online`), kept across restarts. 0 = never (falls back to created_ms).
const V3_AGENT_ACTIVITY: &str = r#"
ALTER TABLE agents ADD COLUMN last_active_ms INTEGER NOT NULL DEFAULT 0;
"#;

// ── channel icons ──
// A text channel may show another icon than `#` and give it a color: names from
// `mlc_protocol::appearance` (checked by the daemon, not here). NULL = the default.
const V4_CHANNEL_ICONS: &str = r#"
ALTER TABLE channels ADD COLUMN icon TEXT;
ALTER TABLE channels ADD COLUMN icon_color TEXT;
"#;

// ── cuts (docs/specs/live-turn.md) ──
// Where running turns were interrupted (`Message::place`): one row per turn that was cut, `reach` = the `seq` its newest
// segment stands behind. A side table made on open and NOT a schema version: a build without it opens the same file,
// ignores the table (its rows go with their messages) and shows each turn where it began, so an update can be undone.
const SIDE_TABLES: &str = r#"
CREATE TABLE IF NOT EXISTS message_cuts (
    seq      INTEGER PRIMARY KEY NOT NULL REFERENCES messages(seq) ON DELETE CASCADE,
    channel  TEXT NOT NULL,
    thread   TEXT,
    reach    INTEGER NOT NULL,
    cuts     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS message_cuts_by_room ON message_cuts(channel, thread, reach, seq);
-- Parts of messages that still stream, written since `messages.parts` was (Store::save_parts): `idx` = the place of the
-- part in the message. The next write of the whole message takes them in, also the one after a crash. A build without
-- the table shows such a message as it was last written whole.
CREATE TABLE IF NOT EXISTS message_parts (
    seq      INTEGER NOT NULL REFERENCES messages(seq) ON DELETE CASCADE,
    idx      INTEGER NOT NULL,
    part     TEXT NOT NULL,
    PRIMARY KEY (seq, idx)
);
"#;

/// Ordered list of migrations; `MIGRATIONS[i]` upgrades version `i` → `i + 1`.
pub(crate) const MIGRATIONS: &[&str] = &[V1, V2_MEMORY, V3_AGENT_ACTIVITY, V4_CHANNEL_ICONS];

/// Schema version this build writes.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

pub(crate) fn user_version(conn: &Connection) -> Result<u32> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as u32)
}

/// Bring `conn`'s database up to [`SCHEMA_VERSION`]. Each step runs in its own
/// IMMEDIATE transaction, so concurrent openers never apply a step twice.
pub(crate) fn migrate(conn: &mut Connection) -> Result<()> {
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let v = user_version(&tx)?;
        if v > SCHEMA_VERSION {
            return Err(StoreError::SchemaTooNew { found: v, supported: SCHEMA_VERSION });
        }
        if v == SCHEMA_VERSION {
            tx.execute_batch(SIDE_TABLES)?;
            tx.commit()?;
            return Ok(());
        }
        tracing::info!(from = v, to = v + 1, "migrating store schema");
        tx.execute_batch(MIGRATIONS[v as usize])?;
        tx.pragma_update(None, "user_version", (v + 1) as i64)?;
        tx.commit()?;
    }
}
