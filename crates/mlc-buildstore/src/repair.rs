//! An index the disk damaged. What can still be read of it goes into a new one, so that only the packs that need what is
//! gone are lost ([`Store::lost`](crate::Store::lost) names them).

use crate::store::{distinct, read_entries};
use crate::{Error, Result, at};
use rusqlite::types::{Type, Value};
use rusqlite::{Connection, ErrorCode, params, params_from_iter};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// The damaged index while a new one is made. Until it is gone that begins anew.
const DAMAGED: &str = "damaged.db";
const PARTS: [&str; 3] = ["-wal", "-shm", ""];

/// The tables, and what is in their columns; the first is the key.
const TABLES: [(&str, &str, &str); 4] = [
    ("segment", "id, len", "ii"),
    ("frame", "id, segment, off, len, raw, live, level", "iiiiiii"),
    ("piece", "id, hash, frame, off, len, refs", "ibiiii"),
    ("pack", "id, folder, owner, project, language, state, boot, entries, files, len, takes, freed, left_out, added, packed_ms, used_ms, again", "ittttitbiiiiiiiii"),
];

/// The index in `dir`; `connect` opens one, or makes an empty one.
pub(crate) fn open(dir: &Path, connect: &dyn Fn(&Path) -> Result<Connection>) -> Result<Connection> {
    let (index, damaged) = (dir.join("index.db"), dir.join(DAMAGED));
    if !damaged.exists() {
        match connect(&index).and_then(whole) {
            Err(Error::Index(e)) if matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)) => {
                tracing::warn!("build store: the index is damaged, what can be read of it is kept: {e}");
                // The index itself is the last: from then on it counts as put aside.
                for part in PARTS {
                    let (from, to) = (dir.join(format!("index.db{part}")), dir.join(format!("{DAMAGED}{part}")));
                    if from.exists() {
                        std::fs::rename(&from, &to).map_err(at(&from))?;
                    }
                }
            }
            r => return r,
        }
    }
    remove(dir, "index.db")?;
    let mut new = connect(&index)?;
    rescue(&damaged, &mut new)?;
    remove(dir, DAMAGED)?;
    Ok(new)
}

fn remove(dir: &Path, name: &str) -> Result<()> {
    for part in PARTS {
        let p = dir.join(format!("{name}{part}"));
        match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(at(&p)(e)),
            _ => {}
        }
    }
    Ok(())
}

fn whole(db: Connection) -> Result<Connection> {
    let said: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if said == "ok" { Ok(db) } else { Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT), Some(said)).into()) }
}

fn rescue(damaged: &Path, new: &mut Connection) -> Result<()> {
    let tx = new.transaction()?;
    if let Ok(old) = Connection::open(damaged) {
        for (table, columns, types) in TABLES {
            copy(&old, &tx, table, columns, types)?;
        }
    }
    tx.execute_batch("DELETE FROM frame WHERE segment NOT IN (SELECT id FROM segment); DELETE FROM piece WHERE frame NOT IN (SELECT id FROM frame)")?;
    // Only a pack with all its pieces is one, and the pieces are counted again.
    let there: HashSet<u64> = tx.prepare("SELECT id FROM piece")?.query_map([], |r| crate::store::get(r, 0))?.collect::<rusqlite::Result<_>>()?;
    let packs: Vec<i64> = tx.prepare("SELECT id FROM pack")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut refs: HashMap<u64, i64> = HashMap::new();
    for id in packs {
        let entries: Vec<u8> = tx.query_row("SELECT entries FROM pack WHERE id = ?1", [id], |r| r.get(0))?;
        match read_entries(&entries).map(|e| distinct(&e)) {
            Ok(ids) if ids.iter().all(|i| there.contains(i)) => ids.into_iter().for_each(|i| *refs.entry(i).or_default() += 1),
            _ => {
                tx.execute("DELETE FROM pack WHERE id = ?1", [id])?;
            }
        }
    }
    tx.execute("UPDATE piece SET refs = 0", [])?;
    {
        let mut q = tx.prepare("UPDATE piece SET refs = ?2 WHERE id = ?1")?;
        for (id, n) in refs {
            q.execute(params![id as i64, n])?;
        }
    }
    tx.execute_batch(
        "DELETE FROM piece WHERE refs = 0;
         UPDATE frame SET live = (SELECT coalesce(sum(piece.len), 0) FROM piece WHERE piece.frame = frame.id);
         DELETE FROM frame WHERE live = 0;
         DELETE FROM segment WHERE id NOT IN (SELECT segment FROM frame)",
    )?;
    Ok(tx.commit()?)
}

/// Copy the rows that can be read, in the order of their keys. Behind one that cannot, the next that can is looked for
/// further and further on.
fn copy(old: &Connection, new: &Connection, table: &str, columns: &str, types: &str) -> Result<()> {
    let holes = vec!["?"; types.len()].join(", ");
    let mut put = new.prepare(&format!("INSERT OR IGNORE INTO {table} ({columns}) VALUES ({holes})"))?;
    let (mut last, mut leap) = (0i64, 0i64);
    while leap < 1 << 40 {
        // Not even its place in the file is known: there is nothing to read.
        let Ok(mut q) = old.prepare(&format!("SELECT {columns} FROM {table} NOT INDEXED WHERE id > ?1 ORDER BY id")) else { return Ok(()) };
        let mut rows = q.query([last.saturating_add(leap)])?;
        let before = last;
        loop {
            match rows.next() {
                Ok(None) => return Ok(()),
                Err(_) => break,
                Ok(Some(r)) => {
                    let row: Vec<Value> = (0..types.len()).map(|i| r.get(i)).collect::<rusqlite::Result<_>>()?;
                    let right = row.iter().zip(types.chars()).all(|(v, t)| {
                        v.data_type()
                            == match t {
                                'i' => Type::Integer,
                                't' => Type::Text,
                                _ => Type::Blob,
                            }
                    });
                    if let Some(Value::Integer(id)) = row.first() {
                        last = *id;
                    }
                    if right {
                        put.execute(params_from_iter(row))?;
                    }
                }
            }
        }
        leap = if last > before { 1 } else { (leap * 2).max(1) };
    }
    Ok(())
}
