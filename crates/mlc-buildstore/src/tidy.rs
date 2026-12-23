//! Winning back the space between pieces that are gone.

use crate::pack::{FRAME, Segments};
use crate::store::Store;
use crate::unpack::{Bad, Frame, Place, check};
use crate::{Error, Go, Result, Step, at};
use rusqlite::params;

/// Segments with less than this share of use are written again, …
const USED: f64 = 0.7;
/// … and short ones when there are as many of them.
const SHORT: (u64, usize) = (16 << 20, 16);
/// Free pages (of 4 KB) that are worth writing the index again.
const FREE_PAGES: i64 = 256;

impl Store {
    /// Write what is left of half-empty segments again, so that their space comes back. Returns the bytes won.
    /// Waits for a pack at work; who unpacks does not wait for this.
    pub fn tidy(&self, go: Go<'_>) -> Result<u64> {
        let writer = self.writer.lock();
        self.settle_with(&writer)?;
        // How much of each segment is in use, judged by how much of what its frames held still is.
        let all: Vec<(i64, u64, f64)> = {
            let db = self.db.lock();
            let mut q = db.prepare("SELECT s.id, s.len, sum(f.len * 1.0 * f.live / f.raw) FROM segment s JOIN frame f ON f.segment = s.id GROUP BY s.id")?;
            q.query_map([], |r| Ok((r.get(0)?, crate::store::get(r, 1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
        };
        let short: Vec<i64> = all.iter().filter(|(_, len, _)| *len < SHORT.0).map(|(id, ..)| *id).collect();
        let mut won = 0u64;
        let mut old: Vec<(i64, u64)> = all.iter().filter(|(_, len, used)| *used < *len as f64 * USED).map(|(id, len, _)| (*id, *len)).collect();
        if short.len() >= SHORT.1 {
            old.extend(all.iter().filter(|(id, ..)| short.contains(id) && !old.iter().any(|(o, _)| o == id)).map(|(id, len, _)| (*id, *len)).collect::<Vec<_>>());
        }
        // A few at a time: what is written twice meanwhile stays small.
        for some in old.chunks(SHORT.1) {
            let ids: Vec<i64> = some.iter().map(|(id, _)| *id).collect();
            let before: u64 = some.iter().map(|(_, len)| *len).sum();
            match self.rewrite(&ids, go) {
                Ok(Some(after)) => won += before.saturating_sub(after),
                Ok(None) => break,
                // Who needs the damaged piece finds out; these segments stay until the packs in them go.
                Err(e @ Error::Damaged { .. }) => tracing::warn!("build store: {e}"),
                Err(e) => return Err(e),
            }
        }
        let db = self.db.lock();
        let (pages, free): (i64, i64) = (db.query_row("PRAGMA page_count", [], |r| r.get(0))?, db.query_row("PRAGMA freelist_count", [], |r| r.get(0))?);
        if free > FREE_PAGES && free * 2 > pages {
            db.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE)")?;
        }
        Ok(won)
    }

    /// Do the packs, together with `beside` bytes of builds that are not packed, take more than `limit`? The space of what
    /// was just deleted comes back first: nobody loses another build for space that is already free.
    pub fn over(&self, limit: u64, beside: u64, go: Go<'_>) -> Result<bool> {
        let over = |s: &Self| -> Result<bool> {
            let t = s.totals()?;
            Ok(beside + if t.packs == 0 { 0 } else { t.disk } > limit)
        };
        if !over(self)? {
            return Ok(false);
        }
        self.tidy(go)?;
        over(self)
    }

    /// `None`: somebody reads just now; another time.
    fn rewrite(&self, old: &[i64], go: Go<'_>) -> Result<Option<u64>> {
        let mut segments = Segments::new(self)?;
        let mut moved: Vec<(Frame, i32)> = Vec::new();
        let (mut raw, mut pieces, mut at_level) = (Vec::new(), Vec::new(), 3);
        for segment in old {
            let frames: Vec<(i64, i32)> = {
                let db = self.db.lock();
                let mut q = db.prepare_cached("SELECT id, level FROM frame WHERE segment = ?1 ORDER BY level, off")?;
                q.query_map([segment], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
            };
            for (frame, level) in frames {
                if !go(Step::Working) {
                    return Err(Error::Stopped);
                }
                let ids: Vec<u64> = {
                    let db = self.db.lock();
                    let mut q = db.prepare_cached("SELECT id FROM piece WHERE frame = ?1 ORDER BY id")?;
                    q.query_map([frame], |r| crate::store::get(r, 0))?.collect::<rusqlite::Result<_>>()?
                };
                if level != at_level && !pieces.is_empty() {
                    moved.push((self.put(&mut segments, &mut raw, &mut pieces, at_level)?, at_level));
                }
                at_level = level;
                for f in self.frames_of(&ids)? {
                    let read = check(&self.segment(f.segment), &f, |i, bytes| {
                        pieces.push(Place { off: raw.len() as u32, ..f.pieces[i] });
                        raw.extend_from_slice(bytes);
                        Ok(())
                    });
                    match read {
                        Err(Bad::Failed(e)) => return Err(e),
                        Err(bad @ Bad::Rotten(_)) => return Err(self.bad(&self.dir, &f, bad)),
                        Ok(()) => {}
                    }
                }
                if raw.len() >= FRAME {
                    moved.push((self.put(&mut segments, &mut raw, &mut pieces, at_level)?, at_level));
                }
            }
        }
        if !pieces.is_empty() {
            moved.push((self.put(&mut segments, &mut raw, &mut pieces, at_level)?, at_level));
        }
        segments.close()?;
        for (f, _) in &moved {
            check(&self.segment(f.segment), f, |_, _| Ok(())).map_err(|bad| self.bad(&self.dir, f, bad))?;
        }
        let Some(_alone) = self.segments.try_write() else { return Ok(None) };
        {
            let mut db = self.db.lock();
            let tx = db.transaction()?;
            {
                for (id, len) in &segments.done {
                    tx.execute("INSERT INTO segment (id, len) VALUES (?1, ?2)", params![id, *len as i64])?;
                }
                let mut piece = tx.prepare("UPDATE piece SET frame = ?2, off = ?3 WHERE id = ?1")?;
                for (f, level) in &moved {
                    tx.execute(
                        "INSERT INTO frame (segment, off, len, raw, live, level) VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
                        params![f.segment, f.off as i64, f.len as i64, f.raw as i64, level],
                    )?;
                    let id = tx.last_insert_rowid();
                    for p in &f.pieces {
                        piece.execute(params![p.id as i64, id, p.off])?;
                    }
                }
                for id in old {
                    tx.execute("DELETE FROM frame WHERE segment = ?1", [id])?;
                    tx.execute("DELETE FROM segment WHERE id = ?1", [id])?;
                }
            }
            tx.commit()?;
        }
        let after = segments.done.iter().map(|(_, len)| len).sum();
        segments.keep();
        for id in old {
            let _ = std::fs::remove_file(self.segment(*id));
        }
        Ok(Some(after))
    }

    fn put(&self, segments: &mut Segments<'_>, raw: &mut Vec<u8>, pieces: &mut Vec<Place>, level: i32) -> Result<Frame> {
        let small = zstd::bulk::compress(raw, level).map_err(at(&self.dir))?;
        let (segment, off) = segments.write(&small)?;
        let f = Frame { segment, off, len: small.len() as u64, raw: raw.len() as u64, pieces: std::mem::take(pieces) };
        raw.clear();
        Ok(f)
    }
}
