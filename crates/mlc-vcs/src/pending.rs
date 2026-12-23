//! Pending merges (`docs/VCS_FINGERPRINT_PLAN.md` §5, milestone F1).
//!
//! A merge the engine (`crate::merge`) cannot finish on its own is **not**
//! committed to its target branch. It is stored as a record under
//! `<repo>/merges/<id>.merge` and waits for decisions:
//!
//! * per conflicted file, the **candidates**: what ours, theirs and the file's
//!   common ancestor have (a file version, nothing, or a folder), each with
//!   the change that introduced it (who, why, when);
//! * per file, an optional **resolution**: the pick (a candidate, or combined
//!   contents written as a new version with both sides as parents), who chose
//!   it and why. Resolving again replaces the pick ("choose another").
//!
//! [`Repo::finish_merge`] lands the merge once every file is resolved: it
//! writes the merge changeset and moves the target with compare-and-swap. If
//! the target moved on meanwhile, the finished merge is merged into it (which
//! may itself wait for decisions). [`Repo::abort_merge`] drops the record.
//! No conflict markers are ever written: unresolved files keep ours in the
//! record's tree until someone decides.
//!
//! Records are written atomically (durably when the repository fsyncs) and
//! survive restarts. They are GC roots (see `gc::roots`): the two sides and
//! the base, the record's tree, versions and contents written by
//! resolutions, and the finished changeset while it is landing.
//!
//! The merge changeset's header (parents, author, branch, message, time) is
//! fixed when the record is created, so versions written by premerge and by
//! resolutions name the changeset that eventually lands
//! ([`crate::FileVersion::change`]).

use crate::error::{Result, VcsError};
use crate::filelog::VersionCtx;
use crate::fsutil;
use crate::id::{ObjectId, ObjectKind};
use crate::lines;
use crate::merge::{Conflict, MergeContent, MergeResult};
use crate::object::{EntryKind, author_from_str};
use crate::repo::{ChangeHeader, MergeOutcome, Repo};
use crate::store::WriteSession;
use crate::tree_ops::{self, FileMeta};
use mlc_protocol::merge::{ConflictParts, PartPick};
use mlc_protocol::{Author, ChangesetId, ChangesetInfo, FileChange};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::path::PathBuf;

pub(crate) const MERGES_DIR: &str = "merges";
const EXT: &str = "merge";
const FORMAT: u32 = 1;
/// How far back [`Repo::last_touch`] looks for the change behind a candidate.
const TOUCH_WALK_LIMIT: usize = 10_000;

/// Where a candidate of a conflicted file comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MergeSide {
    /// The target branch (the side merged into).
    Ours,
    /// The side being merged in.
    Theirs,
    /// The file's common ancestor (per-file history).
    Ancestor,
}

/// What a resolution chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergePick {
    /// One of the candidates.
    Side(MergeSide),
    /// New contents combining both sides (a new version, both as parents).
    Combined,
}

/// A decision for a conflicted file ([`Repo::resolve_merge_file`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeChoice {
    Side(MergeSide),
    Contents(Vec<u8>),
}

/// One candidate version of a conflicted file.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeCandidate {
    pub side: MergeSide,
    pub content: MergeContent,
    /// The change that introduced it (or, for a deletion or a folder, the
    /// last change to the path on that side). `None` if it is not found,
    /// e.g. a file last written before per-file history was kept.
    pub change: Option<ChangesetInfo>,
}

/// The chosen resolution of a conflicted file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeResolution {
    pub pick: MergePick,
    /// What the file becomes (`Missing`: removed; `Folder`: the folder stays).
    pub result: MergeContent,
    pub by: Author,
    pub why: String,
    pub time_ms: u64,
}

/// A question about a conflicted file, left by an agent for a person. Agents
/// settle merges themselves now: nothing writes one any more, records that
/// have one stay readable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeQuestion {
    pub by: Author,
    pub text: String,
    pub time_ms: u64,
}

/// Which version of a conflicted file to read ([`Repo::merge_file_contents`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeVersion {
    /// A candidate.
    Side(MergeSide),
    /// What the file's decision chose (combined contents included).
    Decided,
}

/// A conflicted file of a pending merge.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeFile {
    pub path: String,
    /// Ours, theirs and (if the histories share one) the ancestor.
    pub candidates: Vec<MergeCandidate>,
    pub resolution: Option<MergeResolution>,
    /// The question an older record holds about it.
    pub question: Option<MergeQuestion>,
}

impl MergeFile {
    pub fn candidate(&self, side: MergeSide) -> Option<&MergeCandidate> {
        self.candidates.iter().find(|c| c.side == side)
    }

    pub fn is_resolved(&self) -> bool {
        self.resolution.is_some()
    }
}

/// A merge waiting for decisions (not on its target branch yet).
#[derive(Clone, Debug, PartialEq)]
pub struct PendingMerge {
    pub id: String,
    /// The target branch.
    pub into: String,
    /// The branch merged in, when the merge was asked for by branch
    /// ([`Repo::merge_as`]); `None` for a change merged by id (e.g. a working
    /// copy's commit that raced its branch).
    pub from: Option<String>,
    /// The target's head when the merge was made.
    pub ours: ChangesetId,
    /// The change merged in.
    pub theirs: ChangesetId,
    pub author: Author,
    pub message: String,
    pub created_ms: u64,
    /// The conflicted files (resolved or not), sorted by path.
    pub files: Vec<MergeFile>,
    /// Files both sides changed that the line merge combined on its own.
    pub premerged: Vec<String>,
    /// Somebody has chosen something in it: a file, one conflict of a file,
    /// or that a file is left to the agent.
    pub chosen: bool,
}

impl PendingMerge {
    /// Does it bring branch `from` into `into`?
    pub fn brings(&self, from: &str, into: &str) -> bool {
        self.into == into && self.from.as_deref() == Some(from)
    }

    /// Paths still waiting for a decision.
    pub fn unresolved(&self) -> Vec<String> {
        self.files.iter().filter(|f| !f.is_resolved()).map(|f| f.path.clone()).collect()
    }
}

// ───────────────────────────── the record ─────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RecCandidate {
    side: MergeSide,
    content: MergeContent,
    change: Option<ChangesetId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RecResolution {
    pick: MergePick,
    result: MergeContent,
    /// `result`'s version (and contents) were written by this resolution:
    /// nothing else keeps them.
    fresh: bool,
    by: String,
    why: String,
    time_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RecQuestion {
    by: String,
    text: String,
    time_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RecFile {
    path: String,
    candidates: Vec<RecCandidate>,
    resolution: Option<RecResolution>,
    #[serde(default)]
    question: Option<RecQuestion>,
    /// The ancestor candidate is one of several that disagree ([`Conflict::ambiguous_ancestor`]).
    #[serde(default)]
    ambiguous_ancestor: bool,
    #[serde(default)]
    draft: Option<RecDraft>,
}

/// What a person chose in a file conflict by conflict: kept while it waits, and beside the decision it became.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RecDraft {
    /// One place per conflict.
    picks: Vec<Option<PartPick>>,
    /// The agent that settles the merge gets the file.
    to_agent: bool,
}

impl RecFile {
    fn content(&self, side: MergeSide) -> MergeContent {
        self.candidates.iter().find(|c| c.side == side).map(|c| c.content).unwrap_or(MergeContent::Missing)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Record {
    format: u32,
    id: String,
    into: String,
    /// The branch merged in, if known (F2; absent in older records).
    #[serde(default)]
    from: Option<String>,
    ours: ChangesetId,
    theirs: ChangesetId,
    base: ChangesetId,
    author: String,
    message: String,
    time_ms: u64,
    /// The merged tree, unresolved files holding ours (a clash: the folder).
    tree: ObjectId,
    files: Vec<RecFile>,
    premerged: Vec<String>,
    /// The finished merge changeset while [`Repo::finish_merge`] lands it.
    #[serde(default)]
    landing: Option<ChangesetId>,
}

impl Record {
    fn header(&self) -> ChangeHeader {
        ChangeHeader {
            parents: vec![self.ours, self.theirs],
            author: self.author.clone(),
            branch: self.into.clone(),
            message: self.message.clone(),
            time_ms: self.time_ms,
        }
    }

    fn unresolved(&self) -> Vec<String> {
        self.files.iter().filter(|f| f.resolution.is_none()).map(|f| f.path.clone()).collect()
    }

    /// The same decisions as the merge the other way round sees them.
    fn turned(&self) -> Record {
        let turn = |s: MergeSide| match s {
            MergeSide::Ours => MergeSide::Theirs,
            MergeSide::Theirs => MergeSide::Ours,
            MergeSide::Ancestor => MergeSide::Ancestor,
        };
        let mut rec = self.clone();
        for f in &mut rec.files {
            for c in &mut f.candidates {
                c.side = turn(c.side);
            }
            if let Some(r) = &mut f.resolution
                && let MergePick::Side(s) = r.pick
            {
                r.pick = MergePick::Side(turn(s));
            }
            // Half a file is no decision, and "target" and "incoming" have changed places.
            f.draft = None;
        }
        rec
    }

    fn outcome(&self, head: ChangesetId) -> MergeOutcome {
        MergeOutcome {
            head,
            conflicts: self.unresolved(),
            fast_forward: false,
            up_to_date: false,
            pending: Some(self.id.clone()),
            replaced: vec![],
            premerged: vec![],
        }
    }

    /// GC roots held by this record (see the module docs).
    fn roots(&self) -> Vec<(ObjectId, ObjectKind)> {
        let mut out = vec![
            (self.ours.into(), ObjectKind::Changeset),
            (self.theirs.into(), ObjectKind::Changeset),
            (self.base.into(), ObjectKind::Changeset),
            (self.tree, ObjectKind::Tree),
        ];
        if let Some(m) = self.landing {
            out.push((m.into(), ObjectKind::Changeset));
        }
        for f in &self.files {
            if let Some(r) = &f.resolution
                && r.fresh
                && let MergeContent::File(m) = r.result
            {
                out.push((m.hash, ObjectKind::Blob));
                if let Some(v) = m.version {
                    out.push((v, ObjectKind::FileVersion));
                }
            }
        }
        out.retain(|(id, _)| !id.is_null());
        out
    }
}

/// GC roots held by a stored record (`None` if `bytes` is not one; porcelain
/// ignores such a file too).
pub(crate) fn record_roots(bytes: &[u8]) -> Option<Vec<(ObjectId, ObjectKind)>> {
    decode(bytes).map(|r| r.roots())
}

fn decode(bytes: &[u8]) -> Option<Record> {
    rmp_serde::from_slice::<Record>(bytes).ok().filter(|r| r.format == FORMAT)
}

/// Ids are 16 lowercase hex digits (anything else names no record).
fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn no_such_merge(id: &str) -> VcsError {
    VcsError::NotFound(format!("merge {id}"))
}

// ───────────────────────────── Repo API ─────────────────────────────

impl Repo {
    fn merges_dir(&self) -> PathBuf {
        self.dir().join(MERGES_DIR)
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.merges_dir().join(format!("{id}.{EXT}"))
    }

    /// Write `rec` (call under the write ticket that stored what it newly
    /// references). Its roots are logged in the GC barrier, like a published
    /// head, before and after the write: a cycle that read the records before
    /// this one existed was already active when it is logged afterwards, so
    /// its finalize keeps them even once the ticket is gone.
    fn persist_record(&self, rec: &Record) -> Result<()> {
        let roots = rec.roots();
        let hooks = self.inner.store.gc_hooks();
        for (id, _) in &roots {
            hooks.log_root(*id);
        }
        let data = rmp_serde::to_vec_named(rec).map_err(|e| VcsError::Other(e.to_string()))?;
        let path = self.record_path(&rec.id);
        if self.options().fsync {
            fsutil::atomic_write_durable(&path, &data)?;
        } else {
            fsutil::atomic_write(&path, &data)?;
        }
        for (id, _) in &roots {
            hooks.log_root(*id);
        }
        Ok(())
    }

    fn remove_record(&self, id: &str) -> Result<()> {
        let path = self.record_path(id);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(VcsError::Io { path, source: e }),
        }
    }

    /// Read a record; `None` if there is none, or if it already landed (a
    /// finish interrupted between moving the target and removing the record:
    /// the record is removed now).
    fn load_record(&self, id: &str) -> Result<Option<Record>> {
        if !valid_id(id) {
            return Ok(None);
        }
        let path = self.record_path(id);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(VcsError::Io { path, source: e }),
        };
        let Some(rec) = decode(&bytes) else {
            tracing::warn!("ignoring unreadable pending merge {}", path.display());
            return Ok(None);
        };
        // Its target was deleted (a deletion abandons the merges into the
        // branch; this heals one interrupted before it did).
        if !self.has_branch(&rec.into) {
            tracing::debug!("dropping merge {id}: {} no longer exists", rec.into);
            self.remove_record(id)?;
            return Ok(None);
        }
        if let Some(m) = rec.landing
            && let Some(head) = self.inner.refs.head(&rec.into)
            && self.is_ancestor(&m, &head).unwrap_or(false)
        {
            self.remove_record(id)?;
            return Ok(None);
        }
        Ok(Some(rec))
    }

    /// Ids of the stored records (by file name).
    fn record_ids(&self) -> Result<Vec<String>> {
        let dir = self.merges_dir();
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(VcsError::Io { path: dir, source: e }),
        };
        let mut ids: Vec<String> = Vec::new();
        for ent in rd {
            let ent = ent.map_err(|e| VcsError::Io { path: dir.clone(), source: e })?;
            let p = ent.path();
            if p.extension().is_some_and(|x| x == EXT)
                && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                && valid_id(stem)
            {
                ids.push(stem.to_string());
            }
        }
        Ok(ids)
    }

    fn records(&self) -> Result<Vec<Record>> {
        let ids = self.record_ids()?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(r) = self.load_record(&id)? {
                out.push(r);
            }
        }
        out.sort_by(|a, b| a.time_ms.cmp(&b.time_ms).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    /// The pending merge of `src` into `into`, if there is one (`skip`
    /// excluded).
    pub(crate) fn find_pending(&self, into: &str, src: &ChangesetId, skip: Option<&str>) -> Result<Option<MergeOutcome>> {
        let head = self.head(into)?;
        Ok(self
            .records()?
            .into_iter()
            .find(|r| r.into == into && r.theirs == *src && Some(r.id.as_str()) != skip)
            .map(|r| r.outcome(head)))
    }

    /// The pending merges a merge of `from` into `into` replaces: `replacing`
    /// first, then the waiting merges of the same branch into the same
    /// target (`from` named), newest first.
    fn replaced_records(&self, into: &str, from: Option<&str>, replacing: Option<&str>) -> Result<Vec<Record>> {
        let mut out: Vec<Record> = self
            .records()?
            .into_iter()
            .filter(|r| {
                r.into == into && (Some(r.id.as_str()) == replacing || (from.is_some() && r.from.as_deref() == from))
            })
            .collect();
        out.sort_by_key(|r| (Some(r.id.as_str()) != replacing, std::cmp::Reverse(r.time_ms)));
        Ok(out)
    }

    /// A merge of `from` into `into` landed (or had nothing to do): the
    /// merges it replaces no longer wait. Returns their ids.
    pub(crate) fn drop_replaced(&self, into: &str, from: Option<&str>, replacing: Option<&str>) -> Result<Vec<String>> {
        if from.is_none() && replacing.is_none() {
            return Ok(vec![]);
        }
        // Look without the lock first: usually there is nothing to drop.
        if self.replaced_records(into, from, replacing)?.is_empty() {
            return Ok(vec![]);
        }
        let _g = self.inner.merges.lock();
        let old = self.replaced_records(into, from, replacing)?;
        for r in &old {
            self.remove_record(&r.id)?;
        }
        Ok(old.into_iter().map(|r| r.id).collect())
    }

    /// Abandon every merge waiting to land on `branch` (it was deleted).
    /// Reads only each record's target (cheap with many waiting merges).
    pub(crate) fn drop_merges_into(&self, branch: &str) -> Result<()> {
        #[derive(Deserialize)]
        struct Target {
            into: String,
        }
        let into_branch = |id: &str| {
            std::fs::read(self.record_path(id))
                .ok()
                .and_then(|b| rmp_serde::from_slice::<Target>(&b).ok())
                .is_some_and(|t| t.into == branch)
        };
        // Look without the lock; remove under it (a decision taken meanwhile
        // must not write the record back).
        let found: Vec<String> = self.record_ids()?.into_iter().filter(|id| into_branch(id)).collect();
        if found.is_empty() {
            return Ok(());
        }
        let _g = self.inner.merges.lock();
        for id in found {
            tracing::debug!("dropping merge {id}: {branch} was deleted");
            self.remove_record(&id)?;
        }
        Ok(())
    }

    /// The pending merge into `into` that holds change `cs`: its incoming
    /// change is `cs` or descends from it (a commit that raced its branch,
    /// or the merge that replaced that one's).
    pub(crate) fn pending_merge_holding(&self, into: &str, cs: &ChangesetId) -> Result<Option<String>> {
        for r in self.records()? {
            if r.into == into && self.is_ancestor(cs, &r.theirs)? {
                return Ok(Some(r.id));
            }
        }
        Ok(None)
    }

    /// Is merge `id` still waiting for decisions (or for its finish)?
    pub(crate) fn merge_is_pending(&self, id: &str) -> bool {
        matches!(self.load_record(id), Ok(Some(_)))
    }

    /// Store a merge the engine left unresolved (called by
    /// [`Repo::merge_changeset`], its objects already written and synced,
    /// under its write ticket). If the same merge is already pending (a
    /// concurrent identical request), that one is returned instead. The
    /// merges it replaces (`Repo::merge_into`) are removed; their decisions
    /// (and questions) on files whose candidates are unchanged are kept.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_pending(
        &self,
        ours: ChangesetId,
        theirs: ChangesetId,
        base: ChangesetId,
        from: Option<&str>,
        header: &ChangeHeader,
        res: MergeResult,
        replacing: Option<&str>,
    ) -> Result<MergeOutcome> {
        // Candidates and the changes behind them (history walks: outside the lock).
        let files: Vec<RecFile> = res
            .unresolved
            .iter()
            .map(|c| RecFile {
                path: c.path.clone(),
                candidates: self.candidates(c, ours, theirs, base),
                resolution: None,
                question: None,
                ambiguous_ancestor: c.ambiguous_ancestor,
                draft: None,
            })
            .collect();
        let key = header.key();
        let rec = Record {
            format: FORMAT,
            id: key.to_hex()[..16].to_string(),
            into: header.branch.clone(),
            from: from.map(str::to_string),
            ours,
            theirs,
            base,
            author: header.author.clone(),
            message: header.message.clone(),
            time_ms: header.time_ms,
            tree: res.tree,
            files,
            premerged: res.premerged,
            landing: None,
        };
        let mut rec = rec;
        self.test_point("merge:record");
        let _g = self.inner.merges.lock();
        if let Some(existing) = self.find_pending(&rec.into, &theirs, replacing)? {
            return Ok(existing);
        }
        let old: Vec<Record> =
            self.replaced_records(&rec.into, from, replacing)?.into_iter().filter(|r| r.id != rec.id).collect();
        if !old.is_empty() {
            self.keep_decisions(&mut rec, &old)?;
        }
        self.persist_record(&rec)?;
        for r in &old {
            self.remove_record(&r.id)?;
        }
        tracing::debug!("merge {} into {} waits for {} decision(s)", theirs.short(), rec.into, rec.unresolved().len());
        let mut out = rec.outcome(ours);
        out.replaced = old.into_iter().map(|r| r.id).collect();
        Ok(out)
    }

    /// Carry decisions and questions from the merges `rec` replaces (best
    /// first) to its files whose candidates did not change: the same
    /// contents on our side and on theirs (and, for a pick of the ancestor,
    /// the same ancestor). A kept decision is written again for `rec` (its
    /// version names `rec`'s merge), with its author, why and time.
    fn keep_decisions(&self, rec: &mut Record, old: &[Record]) -> Result<()> {
        let store = &self.inner.store;
        let mut vx = VersionCtx::new(rec.header().key(), [], HashMap::new());
        let mut w = store.writer();
        for k in (0..rec.files.len()).filter(|k| rec.files[*k].resolution.is_none()).collect::<Vec<_>>() {
            let prev = old
                .iter()
                .filter_map(|r| r.files.iter().find(|f| f.path == rec.files[k].path))
                .find(|f| same_candidates(f, &rec.files[k]) && (f.resolution.is_some() || f.question.is_some() || f.draft.is_some()));
            let Some(prev) = prev else { continue };
            rec.files[k].question = prev.question.clone();
            // The conflicts are the same ones only over the same ancestor.
            if prev.ambiguous_ancestor == rec.files[k].ambiguous_ancestor
                && same_content(&prev.content(MergeSide::Ancestor), &rec.files[k].content(MergeSide::Ancestor))
            {
                rec.files[k].draft = prev.draft.clone();
            }
            let Some(r) = &prev.resolution else { continue };
            let choice = match (r.pick, r.result) {
                (MergePick::Side(MergeSide::Ancestor), _)
                    if !same_content(&prev.content(MergeSide::Ancestor), &rec.files[k].content(MergeSide::Ancestor)) =>
                {
                    continue;
                }
                (MergePick::Side(side), _) => MergeChoice::Side(side),
                (MergePick::Combined, MergeContent::File(m)) => {
                    MergeChoice::Contents(store.get_kind(&m.hash, ObjectKind::Blob)?)
                }
                (MergePick::Combined, _) => continue,
            };
            let (pick, result, fresh) = self.decide(&rec.files[k], choice, &mut vx, &mut w)?;
            rec.files[k].resolution =
                Some(RecResolution { pick, result, fresh, by: r.by.clone(), why: r.why.clone(), time_ms: r.time_ms });
        }
        if self.options().fsync {
            w.sync()?;
        }
        Ok(())
    }

    fn candidates(&self, c: &Conflict, ours: ChangesetId, theirs: ChangesetId, base: ChangesetId) -> Vec<RecCandidate> {
        let mut out = vec![
            RecCandidate { side: MergeSide::Ours, content: c.ours, change: self.introducing_change(ours, &c.path, &c.ours) },
            RecCandidate {
                side: MergeSide::Theirs,
                content: c.theirs,
                change: self.introducing_change(theirs, &c.path, &c.theirs),
            },
        ];
        if let Some(a) = c.ancestor {
            let content = MergeContent::File(a);
            let from = if base == ChangesetId::NULL { ours } else { base };
            let change = self.introducing_change(ours, "", &content).or_else(|| self.last_touch(from, &c.path));
            out.push(RecCandidate { side: MergeSide::Ancestor, content, change });
        }
        out
    }

    /// The change behind a candidate, searched in the history of `from`: the
    /// changeset that introduced its version, else the last change to `path`
    /// (empty `path`: no fallback). Best effort: `None` when not found.
    fn introducing_change(&self, from: ChangesetId, path: &str, content: &MergeContent) -> Option<ChangesetId> {
        if let MergeContent::File(FileMeta { version: Some(v), .. }) = content {
            match self.file_version_change(&from, v) {
                Ok(Some(cs)) => return Some(cs),
                Ok(None) => {}
                Err(e) => tracing::debug!("no change found for a merge candidate: {e}"),
            }
        }
        if path.is_empty() { None } else { self.last_touch(from, path) }
    }

    /// The newest changeset in the history of `from` whose entry at `path`
    /// differs from every parent's (it set what `from` has there).
    fn last_touch(&self, from: ChangesetId, path: &str) -> Option<ChangesetId> {
        let store = &self.inner.store;
        let entry = |cs: &ChangesetId| -> Result<Option<crate::object::TreeEntry>> {
            tree_ops::lookup(store, &self.tree_of(cs)?, path)
        };
        let walk = || -> Result<Option<ChangesetId>> {
            let mut heap = BinaryHeap::new();
            let mut seen = HashSet::new();
            if from == ChangesetId::NULL {
                return Ok(None);
            }
            heap.push((self.load_changeset(&from)?.generation, from));
            seen.insert(from);
            let mut steps = 0;
            while let Some((_, id)) = heap.pop() {
                steps += 1;
                if steps > TOUCH_WALK_LIMIT {
                    return Ok(None);
                }
                let cs = self.load_changeset(&id)?;
                let here = entry(&id)?;
                let mut differs = true;
                for p in &cs.parents {
                    if entry(p)? == here {
                        differs = false;
                    }
                }
                if differs {
                    // A root changeset sets the path only if it has it.
                    if cs.parents.is_empty() && here.is_none() {
                        continue;
                    }
                    return Ok(Some(id));
                }
                for p in &cs.parents {
                    if seen.insert(*p) {
                        heap.push((self.load_changeset(p)?.generation, *p));
                    }
                }
            }
            Ok(None)
        };
        walk().unwrap_or_else(|e| {
            tracing::debug!("no change found for {path}: {e}");
            None
        })
    }

    fn present(&self, rec: &Record) -> PendingMerge {
        let info = |cs: &Option<ChangesetId>| cs.and_then(|id| self.changeset(&id).ok());
        PendingMerge {
            id: rec.id.clone(),
            into: rec.into.clone(),
            from: rec.from.clone(),
            ours: rec.ours,
            theirs: rec.theirs,
            author: author_from_str(&rec.author),
            message: rec.message.clone(),
            created_ms: rec.time_ms,
            files: rec
                .files
                .iter()
                .map(|f| MergeFile {
                    path: f.path.clone(),
                    candidates: f
                        .candidates
                        .iter()
                        .map(|c| MergeCandidate { side: c.side, content: c.content, change: info(&c.change) })
                        .collect(),
                    resolution: f.resolution.as_ref().map(|r| MergeResolution {
                        pick: r.pick,
                        result: r.result,
                        by: author_from_str(&r.by),
                        why: r.why.clone(),
                        time_ms: r.time_ms,
                    }),
                    question: f.question.as_ref().map(|q| MergeQuestion {
                        by: author_from_str(&q.by),
                        text: q.text.clone(),
                        time_ms: q.time_ms,
                    }),
                })
                .collect(),
            premerged: rec.premerged.clone(),
            chosen: rec.files.iter().any(|f| {
                let drafted = f.draft.as_ref().is_some_and(|d| d.to_agent || d.picks.iter().any(Option::is_some));
                f.resolution.is_some() || drafted
            }),
        }
    }

    /// Every merge waiting for decisions, oldest first.
    pub fn pending_merges(&self) -> Result<Vec<PendingMerge>> {
        Ok(self.records()?.iter().map(|r| self.present(r)).collect())
    }

    /// One pending merge (`NotFound` if there is no such merge, or it has
    /// landed or been abandoned).
    pub fn pending_merge(&self, id: &str) -> Result<PendingMerge> {
        let rec = self.load_record(id)?.ok_or_else(|| no_such_merge(id))?;
        Ok(self.present(&rec))
    }

    /// Decide a conflicted file of pending merge `id`: pick a candidate, or
    /// give combined contents (a new version with both sides as parents).
    /// Records who chose and why. Deciding again replaces the earlier pick.
    /// The chosen version is written now, introduced by the merge changeset
    /// that lands later; a pick of a side both sides changed is a new version
    /// with both as parents (Mercurial's rule), a pick of the only file there
    /// is keeps its version.
    pub fn resolve_merge_file(
        &self,
        id: &str,
        path: &str,
        choice: MergeChoice,
        by: Author,
        why: &str,
    ) -> Result<PendingMerge> {
        let path = fsutil::normalize_rel_path(path)?;
        let _busy = self.porcelain_op();
        // Objects written here are published by the record (GC root).
        let _ticket = self.inner.store.write_ticket();
        let _g = self.inner.merges.lock();
        let mut rec = self.load_record(id)?.ok_or_else(|| no_such_merge(id))?;
        let k = rec
            .files
            .iter()
            .position(|f| f.path == path)
            .ok_or_else(|| VcsError::NotFound(format!("{path} among the files of merge {id}")))?;
        let mut vx = VersionCtx::new(rec.header().key(), [], HashMap::new());
        let mut w = self.inner.store.writer();
        let (pick, result, fresh) = self.decide(&rec.files[k], choice, &mut vx, &mut w)?;
        if self.options().fsync {
            w.sync()?;
        }
        drop(w);
        rec.files[k].draft = None;
        rec.files[k].resolution = Some(RecResolution {
            pick,
            result,
            fresh,
            by: crate::object::author_to_string(&by),
            why: why.trim().to_string(),
            time_ms: mlc_protocol::now_ms(),
        });
        // A finish interrupted before it landed built its changeset from the
        // old picks: build it again.
        rec.landing = None;
        self.persist_record(&rec)?;
        Ok(self.present(&rec))
    }

    /// What deciding `file` with `choice` makes it (writes the version and
    /// contents a decision needs): `(pick, result, fresh)`, `fresh` when
    /// nothing but the decision keeps the result's version and contents.
    fn decide(
        &self,
        file: &RecFile,
        choice: MergeChoice,
        vx: &mut VersionCtx,
        w: &mut WriteSession<'_>,
    ) -> Result<(MergePick, MergeContent, bool)> {
        let path = file.path.as_str();
        let (o, t) = (file.content(MergeSide::Ours), file.content(MergeSide::Theirs));
        Ok(match choice {
            MergeChoice::Side(side) => {
                let c = file
                    .candidates
                    .iter()
                    .find(|c| c.side == side)
                    .ok_or_else(|| VcsError::NotFound(format!("{} version of {path}", side_word(side))))?;
                match c.content {
                    MergeContent::File(f) => {
                        let version = self.decided_version(vx, w, path, &o, &t, f.hash)?;
                        let fresh = version.is_some() && version != f.version && !same_version(&o, &t, version);
                        (MergePick::Side(side), MergeContent::File(FileMeta { version, ..f }), fresh)
                    }
                    other => (MergePick::Side(side), other, false),
                }
            }
            MergeChoice::Contents(bytes) => {
                let hash = w.put(ObjectKind::Blob, &bytes)?;
                let exec = o.file().or(t.file()).is_some_and(|f| f.exec);
                let version = self.decided_version(vx, w, path, &o, &t, hash)?;
                let m = FileMeta { kind: EntryKind::File, hash, exec, version };
                (MergePick::Combined, MergeContent::File(m), true)
            }
        })
    }

    /// The version a decided file with contents `fp` gets: derived from the
    /// sides' files like any merge result ([`VersionCtx::merge_version`]).
    fn decided_version(
        &self,
        vx: &mut VersionCtx,
        w: &mut WriteSession<'_>,
        path: &str,
        o: &MergeContent,
        t: &MergeContent,
        fp: ObjectId,
    ) -> Result<Option<ObjectId>> {
        let store = &self.inner.store;
        match (o.file(), t.file()) {
            (Some(a), Some(b)) => vx.merge_version(store, w, path, a, b, fp),
            (Some(x), None) | (None, Some(x)) => vx.merge_version(store, w, path, x, x, fp),
            (None, None) => Ok(None),
        }
    }

    /// Land pending merge `id`: every file must be decided
    /// ([`VcsError::Unresolved`] otherwise). Writes the merge changeset
    /// (parents: the target's head when the merge was made, then the change
    /// merged in) and moves the target with compare-and-swap. If the target
    /// moved on since, the finished merge is merged into its new head, which
    /// may itself wait for decisions (a new pending merge, reported in the
    /// outcome, which lists `id` in [`MergeOutcome::replaced`]). If the target
    /// was moved back or elsewhere (undo, reset), the change merged in is
    /// merged again into what the target is now, keeping the decisions on
    /// files whose versions did not change: it lands if nothing is left to
    /// decide, else it waits as a new pending merge. The record is removed
    /// once the result is on the target or in that new merge.
    ///
    /// No decision can change the merge while it is being finished: one
    /// asked for meanwhile waits, then finds the merge gone (`NotFound`).
    pub fn finish_merge(&self, id: &str) -> Result<MergeOutcome> {
        let _busy = self.porcelain_op();
        let _ticket = self.inner.store.write_ticket();
        // Held to the end, also while merging into a moved target (re-entrant:
        // that merge may open the pending merge replacing this one).
        let _g = self.inner.merges.lock();
        let mut rec = self.load_record(id)?.ok_or_else(|| no_such_merge(id))?;
        let open = rec.unresolved();
        if !open.is_empty() {
            return Err(VcsError::Unresolved(open));
        }
        let mut m = None;
        loop {
            let head = self.head(&rec.into)?;
            if head != rec.ours && !self.is_ancestor(&rec.ours, &head)? {
                return self.redo_merge(&rec).map(|out| finish_outcome(id, out));
            }
            let m = match m {
                Some(m) => m,
                None => {
                    let built = match rec.landing {
                        Some(l) if self.inner.store.contains(&l.into()) => l,
                        _ => {
                            let l = self.build_merge(&rec)?;
                            rec.landing = Some(l);
                            self.persist_record(&rec)?;
                            l
                        }
                    };
                    m = Some(built);
                    built
                }
            };
            if self.is_ancestor(&m, &head)? {
                self.remove_record(id)?;
                let out = MergeOutcome { head, conflicts: vec![], fast_forward: false, up_to_date: true, pending: None, replaced: vec![], premerged: vec![] };
                return Ok(out);
            }
            if head == rec.ours {
                match self.inner.refs.cas(&rec.into, rec.ours, m, "merge", &rec.message) {
                    Ok(()) => {
                        self.remove_record(id)?;
                        return Ok(MergeOutcome {
                            head: m,
                            conflicts: vec![],
                            fast_forward: false,
                            up_to_date: false,
                            pending: None,
                            replaced: vec![],
                            premerged: rec.premerged,
                        });
                    }
                    Err(VcsError::Stale { .. }) => continue,
                    Err(e) => return Err(e),
                }
            }
            // The target moved on: merge the finished merge into it. The
            // record (a GC root of `m`) stays until that is published.
            let message = format!("merge concurrent changes into {}", rec.into);
            let author = author_from_str(&rec.author);
            let out = self.merge_into(&m, rec.from.as_deref(), &rec.into, author, &message, Some(id))?;
            self.remove_record(id)?;
            return Ok(finish_outcome(id, out));
        }
    }

    /// The target of `rec` no longer descends from the head the decisions
    /// were taken against (undo, reset): merging the finished merge would
    /// bring back what was undone, since it descends from that head. Merge
    /// the change merged in again, into the target as it is now; decisions
    /// on files whose versions did not change are kept (`keep_decisions`),
    /// and if none is left to take, the new merge lands at once.
    fn redo_merge(&self, rec: &Record) -> Result<MergeOutcome> {
        let author = author_from_str(&rec.author);
        let out = self.merge_into(&rec.theirs, rec.from.as_deref(), &rec.into, author, &rec.message, Some(&rec.id))?;
        self.remove_record(&rec.id)?;
        match &out.pending {
            Some(next) if out.conflicts.is_empty() => {
                let mut done = self.finish_merge(next)?;
                let mut replaced = out.replaced;
                replaced.extend(done.replaced);
                done.replaced = replaced;
                Ok(done)
            }
            _ => Ok(out),
        }
    }

    /// The merge changeset of a fully decided record (written, not published).
    fn build_merge(&self, rec: &Record) -> Result<ChangesetId> {
        let mut changes: BTreeMap<String, Option<FileMeta>> = BTreeMap::new();
        let mut files: Vec<&String> = Vec::new();
        for f in &rec.files {
            match f.resolution.as_ref().map(|r| r.result) {
                Some(MergeContent::File(m)) => {
                    changes.insert(f.path.clone(), Some(m));
                    files.push(&f.path);
                }
                Some(MergeContent::Missing) => {
                    changes.insert(f.path.clone(), None);
                }
                // The folder is already in the tree.
                Some(MergeContent::Folder) | None => {}
            }
        }
        // A path decided as a file replaces whatever was decided below it.
        for p in files {
            let prefix = format!("{p}/");
            changes.retain(|k, _| !k.starts_with(&prefix));
        }
        let store = &self.inner.store;
        let mut w = store.writer();
        let tree = tree_ops::apply_changes(store, &mut w, &rec.tree, &changes, None)?;
        let (id, _) = self.write_changeset(&mut w, rec.header(), tree, vec![])?;
        if self.options().fsync {
            w.sync()?;
        }
        Ok(id)
    }

    /// Abandon pending merge `id`: nothing lands; the target is untouched.
    /// (Versions written by its decisions become unreferenced.)
    pub fn abort_merge(&self, id: &str) -> Result<()> {
        let _g = self.inner.merges.lock();
        if self.load_record(id)?.is_none() {
            return Err(no_such_merge(id));
        }
        self.remove_record(id)
    }

    /// Take back the decision on `path` of pending merge `id` ("undo a
    /// pick"): the file waits again. Versions written by that decision
    /// become unreferenced. Choices kept by [`Repo::pick_merge_parts`] go
    /// too. No-op if there is neither.
    pub fn clear_merge_decision(&self, id: &str, path: &str) -> Result<PendingMerge> {
        let path = fsutil::normalize_rel_path(path)?;
        let _g = self.inner.merges.lock();
        let mut rec = self.load_record(id)?.ok_or_else(|| no_such_merge(id))?;
        let k = file_index(&rec, id, &path)?;
        let (decided, drafted) = (rec.files[k].resolution.take().is_some(), rec.files[k].draft.take().is_some());
        if decided || drafted {
            rec.landing = None;
            self.persist_record(&rec)?;
        }
        Ok(self.present(&rec))
    }

    /// Choose in a conflicted file conflict by conflict, one place in `picks`
    /// per conflict of [`Repo::merge_file_parts`]. With a pick at every place
    /// the file is decided; until then it waits, and what was chosen is kept.
    pub fn pick_merge_parts(&self, id: &str, path: &str, picks: Vec<Option<PartPick>>, by: Author, why: &str) -> Result<PendingMerge> {
        let _g = self.inner.merges.lock();
        let parts = self.merge_file_parts(id, path)?;
        parts.takes(picks.len()).map_err(VcsError::Other)?;
        if let Some(all) = picks.iter().cloned().collect::<Option<Vec<_>>>() {
            let text = parts.assemble(&all).map_err(VcsError::Other)?;
            self.resolve_merge_file(id, path, MergeChoice::Contents(text.into_bytes()), by, why)?;
            return self.set_draft(id, path, RecDraft { picks, to_agent: false }, true);
        }
        self.set_draft(id, path, RecDraft { picks, to_agent: false }, false)
    }

    /// The person leaves this file of pending merge `id` to the agent that
    /// settles the merge ([`ConflictParts::to_agent`]): it waits.
    pub fn leave_merge_file(&self, id: &str, path: &str) -> Result<PendingMerge> {
        self.set_draft(id, path, RecDraft { picks: vec![], to_agent: true }, false)
    }

    fn set_draft(&self, id: &str, path: &str, draft: RecDraft, decided: bool) -> Result<PendingMerge> {
        let path = fsutil::normalize_rel_path(path)?;
        let _g = self.inner.merges.lock();
        let mut rec = self.load_record(id)?.ok_or_else(|| no_such_merge(id))?;
        let k = file_index(&rec, id, &path)?;
        rec.files[k].draft = Some(draft);
        if !decided {
            rec.files[k].resolution = None;
            rec.landing = None;
        }
        self.persist_record(&rec)?;
        Ok(self.present(&rec))
    }

    /// What pending merge `id` changes on its target in the files both sides
    /// changed: those decided so far and those combined line by line. (What
    /// only one side changed is not listed.)
    pub fn merge_result(&self, id: &str) -> Result<Vec<FileChange>> {
        let rec = self.load_record(id)?.ok_or_else(|| no_such_merge(id))?;
        let store = &self.inner.store;
        let ours = self.tree_of(&rec.ours)?;
        let at = |tree: &ObjectId, path: &str| -> Result<Option<FileMeta>> {
            Ok(tree_ops::lookup(store, tree, path)?.filter(|e| e.kind != EntryKind::Dir).map(|e| FileMeta::of_entry(&e)))
        };
        let mut changes = Vec::new();
        for f in &rec.files {
            if let Some(r) = &f.resolution {
                changes.push((f.path.clone(), f.content(MergeSide::Ours).file().copied(), r.result.file().copied()));
            }
        }
        for p in &rec.premerged {
            changes.push((p.clone(), at(&ours, p)?, at(&rec.tree, p)?));
        }
        changes.retain(|(_, a, b)| match (a, b) {
            (Some(a), Some(b)) => !a.same_content(b),
            (a, b) => a.is_some() != b.is_some(),
        });
        changes.sort_by(|a, b| a.0.cmp(&b.0));
        self.file_changes(changes)
    }

    /// A conflicted file of pending merge `id`, conflict by conflict: what the
    /// line merge settled, and the stretches both sides changed. For a file that
    /// can only be decided as a whole, [`ConflictParts::whole`] says why. With
    /// what was chosen so far ([`Repo::pick_merge_parts`]).
    pub fn merge_file_parts(&self, id: &str, path: &str) -> Result<ConflictParts> {
        let path = fsutil::normalize_rel_path(path)?;
        let rec = self.load_record(id)?.ok_or_else(|| no_such_merge(id))?;
        let f = &rec.files[file_index(&rec, id, &path)?];
        let ancestor = f.content(MergeSide::Ancestor).file().copied().filter(|_| !f.ambiguous_ancestor);
        let mut p = self.parts_between(&f.path, f.content(MergeSide::Ours), f.content(MergeSide::Theirs), ancestor)?;
        p.to_agent = f.draft.as_ref().is_some_and(|d| d.to_agent);
        if p.whole.is_none() {
            p.picks = f.draft.as_ref().map(|d| d.picks.clone()).filter(|v| v.len() == p.conflicts()).unwrap_or_else(|| vec![None; p.conflicts()]);
        }
        Ok(p)
    }

    /// The parts of a file `ours` and `theirs` both changed since `ancestor`,
    /// with nothing chosen.
    pub(crate) fn parts_between(&self, path: &str, ours: MergeContent, theirs: MergeContent, ancestor: Option<FileMeta>) -> Result<ConflictParts> {
        let path = path.to_string();
        let whole = |why: &str| ConflictParts { path: path.clone(), parts: vec![], whole: Some(why.to_string()), picks: vec![], to_agent: false };
        let (o, t) = match (ours, theirs) {
            (MergeContent::File(o), MergeContent::File(t)) => (o, t),
            (MergeContent::Missing, _) => return Ok(whole("the target has no such file")),
            (_, MergeContent::Missing) => return Ok(whole("the incoming side has no such file")),
            _ => return Ok(whole("it is a folder on one side and a file on the other")),
        };
        if o.kind != EntryKind::File || t.kind != EntryKind::File {
            return Ok(whole("it is a link on one side"));
        }
        let store = &self.inner.store;
        let read = |m: &FileMeta| store.get_kind(&m.hash, ObjectKind::Blob);
        let (ob, tb) = (read(&o)?, read(&t)?);
        let (Some(ours), Some(theirs)) = (lines::mergeable(&ob), lines::mergeable(&tb)) else {
            return Ok(whole(if ob.len().max(tb.len()) > crate::MAX_DIFF_INPUT { "it is too large to compare by lines" } else { "it is a binary file" }));
        };
        let base = match ancestor {
            Some(a) if a.kind == EntryKind::File => Some(read(&a)?),
            _ => None,
        };
        let parts = match base.as_deref().and_then(lines::mergeable) {
            Some(base) => lines::merge3(base, ours, theirs),
            None => lines::merge2(ours, theirs),
        };
        Ok(ConflictParts { path, parts, whole: None, picks: vec![], to_agent: false })
    }

    /// Turn pending merge `id` around: instead of its branch waiting to land
    /// on the target, the target is merged into the branch, where whoever
    /// works on it can settle the files and try the result. Decisions already
    /// taken are kept (each side keeps meaning the same contents); if none is
    /// left to take, the turned merge lands on the branch at once.
    ///
    /// `keep`: merge `id` goes on waiting as it is, for whoever began it.
    /// Otherwise it is gone afterwards ([`MergeOutcome::replaced`] names it).
    pub fn turn_merge(&self, id: &str, author: Author, keep: bool) -> Result<MergeOutcome> {
        let _busy = self.porcelain_op();
        let _ticket = self.inner.store.write_ticket();
        let _g = self.inner.merges.lock();
        let rec = self.load_record(id)?.ok_or_else(|| no_such_merge(id))?;
        let Some(branch) = rec.from.clone() else {
            return Err(VcsError::Other("this merge brings in a single change, not a branch".into()));
        };
        let target = self.head(&rec.into)?;
        let message = format!("merge {} into {branch}", rec.into);
        let mut out = self.merge_into(&target, Some(&rec.into), &branch, author, &message, None)?;
        if let Some(next) = out.pending.clone() {
            let mut turned = self.load_record(&next)?.ok_or_else(|| no_such_merge(&next))?;
            self.keep_decisions(&mut turned, &[rec.turned()])?;
            self.persist_record(&turned)?;
            out.conflicts = turned.unresolved();
            if out.conflicts.is_empty() {
                let replaced = std::mem::take(&mut out.replaced);
                out = self.finish_merge(&next)?;
                out.replaced.extend(replaced);
            }
        }
        if !keep {
            self.remove_record(id)?;
            out.replaced.insert(0, id.to_string());
        }
        Ok(out)
    }

    /// The contents of one version of a conflicted file of pending merge
    /// `id` ("pull code"): `None` when that version is no file (a deletion,
    /// a folder) or, for [`MergeVersion::Decided`], when nothing is decided.
    pub fn merge_file_contents(&self, id: &str, path: &str, which: MergeVersion) -> Result<Option<Vec<u8>>> {
        let path = fsutil::normalize_rel_path(path)?;
        let rec = self.load_record(id)?.ok_or_else(|| no_such_merge(id))?;
        let k = file_index(&rec, id, &path)?;
        let f = &rec.files[k];
        let content = match which {
            MergeVersion::Side(side) => match f.candidates.iter().find(|c| c.side == side) {
                Some(c) => c.content,
                None => return Err(VcsError::NotFound(format!("{} version of {path}", side_word(side)))),
            },
            MergeVersion::Decided => match &f.resolution {
                Some(r) => r.result,
                None => return Ok(None),
            },
        };
        match content {
            MergeContent::File(m) => Ok(Some(self.inner.store.get_kind(&m.hash, ObjectKind::Blob)?)),
            MergeContent::Missing | MergeContent::Folder => Ok(None),
        }
    }
}

/// A finish's outcome: `id` is listed as replaced only when the result
/// waits in a new pending merge (it landed otherwise).
fn finish_outcome(id: &str, mut out: MergeOutcome) -> MergeOutcome {
    out.replaced.retain(|r| r != id);
    if out.pending.is_some() {
        out.replaced.insert(0, id.to_string());
    }
    out
}

/// The same contents (and kind) on both sides: a decision taken for one
/// applies to the other.
fn same_candidates(a: &RecFile, b: &RecFile) -> bool {
    [MergeSide::Ours, MergeSide::Theirs].into_iter().all(|s| same_content(&a.content(s), &b.content(s)))
}

fn same_content(a: &MergeContent, b: &MergeContent) -> bool {
    match (a, b) {
        (MergeContent::File(x), MergeContent::File(y)) => x.same_content(y),
        (MergeContent::Missing, MergeContent::Missing) | (MergeContent::Folder, MergeContent::Folder) => true,
        _ => false,
    }
}

fn file_index(rec: &Record, id: &str, path: &str) -> Result<usize> {
    rec.files
        .iter()
        .position(|f| f.path == path)
        .ok_or_else(|| VcsError::NotFound(format!("{path} among the files of merge {id}")))
}

fn side_word(side: MergeSide) -> &'static str {
    match side {
        MergeSide::Ours => "our",
        MergeSide::Theirs => "their",
        MergeSide::Ancestor => "the common",
    }
}

/// `v` is the version of one of the sides' files.
fn same_version(o: &MergeContent, t: &MergeContent, v: Option<ObjectId>) -> bool {
    o.file().is_some_and(|f| f.version == v) || t.file().is_some_and(|f| f.version == v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::GcOptions;
    use crate::repo::RepoOptions;
    use std::sync::{Arc, mpsc};

    #[test]
    fn ids_are_validated_before_touching_the_disk() {
        assert!(valid_id("0123456789abcdef"));
        for bad in ["", "0123456789ABCDEF", "../../etc/passwd", "0123456789abcde", "0123456789abcdeg"] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn records_round_trip_and_name_their_roots() {
        let fm = |n: u8, v: Option<u8>| FileMeta {
            kind: EntryKind::File,
            hash: ObjectId([n; 32]),
            exec: false,
            version: v.map(|v| ObjectId([v; 32])),
        };
        let rec = Record {
            format: FORMAT,
            id: "0123456789abcdef".into(),
            into: "main".into(),
            from: Some("agent/x".into()),
            ours: ChangesetId([1; 32]),
            theirs: ChangesetId([2; 32]),
            base: ChangesetId::NULL,
            author: "human".into(),
            message: "m".into(),
            time_ms: 5,
            tree: ObjectId([3; 32]),
            files: vec![RecFile {
                path: "a".into(),
                candidates: vec![
                    RecCandidate { side: MergeSide::Ours, content: MergeContent::File(fm(4, Some(5))), change: None },
                    RecCandidate { side: MergeSide::Theirs, content: MergeContent::Missing, change: None },
                ],
                resolution: Some(RecResolution {
                    pick: MergePick::Combined,
                    result: MergeContent::File(fm(6, Some(7))),
                    fresh: true,
                    by: "human".into(),
                    why: "both".into(),
                    time_ms: 9,
                }),
                question: None,
                ambiguous_ancestor: false,
                draft: None,
            }],
            premerged: vec![],
            landing: Some(ChangesetId([8; 32])),
        };
        let bytes = rmp_serde::to_vec_named(&rec).unwrap();
        let roots = record_roots(&bytes).unwrap();
        let ids: Vec<u8> = roots.iter().map(|(id, _)| id.0[0]).collect();
        assert_eq!(ids, [1, 2, 3, 8, 6, 7], "no NULL base; fresh result contents and version");
        assert!(record_roots(b"\xc1").is_none());
        let mut old = rec.clone();
        old.format = 99;
        assert!(record_roots(&rmp_serde::to_vec_named(&old).unwrap()).is_none(), "unknown formats are not read");
    }

    /// Records from when an agent could leave a question for a person: the question is still shown, and keeps nobody
    /// from deciding.
    #[test]
    fn a_question_in_an_older_record_stays_readable() {
        let d = tempfile::tempdir().unwrap();
        let repo = Repo::open_with(d.path(), RepoOptions { fsync: false, ..Default::default() }).unwrap();
        let put = |b: &str, f: &str| {
            repo.commit_files(b, &[("f".to_string(), Some(f.as_bytes().to_vec()))], Author::Human, "c").unwrap()
        };
        repo.create_empty_branch("main", None).unwrap();
        put("main", "f\n");
        repo.create_branch("A", "main", None).unwrap();
        put("A", "fa\n");
        put("main", "fm\n");
        let id = repo.merge("A", "main").unwrap().pending.unwrap();
        let mut rec = repo.load_record(&id).unwrap().unwrap();
        rec.files[0].question = Some(RecQuestion { by: "human".into(), text: "which one?".into(), time_ms: 7 });
        repo.persist_record(&rec).unwrap();
        let q = repo.pending_merge(&id).unwrap().files[0].question.clone().unwrap();
        assert_eq!((q.text.as_str(), q.time_ms), ("which one?", 7));
        repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Human, "").unwrap();
        assert!(!repo.finish_merge(&id).unwrap().is_pending());
    }

    /// A merge whose record is written after a GC cycle collected its roots,
    /// and whose write ticket is gone by the time that cycle finalizes, keeps
    /// what only the record references (its draft tree, written two sweeps
    /// earlier): the record's roots are logged in the barrier like a head.
    #[test]
    fn a_record_written_during_a_cycle_keeps_its_draft() {
        let d = tempfile::tempdir().unwrap();
        let open = |dir: &std::path::Path| Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap();
        let repo = open(d.path());
        let put = |repo: &Repo, b: &str, f: &str| {
            repo.commit_files(b, &[("f".to_string(), Some(f.as_bytes().to_vec()))], Author::Human, "c").unwrap()
        };
        repo.create_empty_branch("main", None).unwrap();
        put(&repo, "main", "f\n");
        repo.create_branch("A", "main", None).unwrap();
        repo.create_branch("B", "main", None).unwrap();
        put(&repo, "A", "fa\n");
        put(&repo, "B", "fb\n");
        // Something that merges cleanly too, so the draft is a tree of its own.
        repo.commit_files("B", &[("g".to_string(), Some(b"g\n".to_vec()))], Author::Human, "g").unwrap();
        let (reached_tx, reached_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = parking_lot::Mutex::new(go_rx);
        *repo.inner.test_hook.lock() = Some(Arc::new(move |at: &str| {
            if at == "merge:record" {
                reached_tx.send(()).unwrap();
                go_rx.lock().recv().unwrap();
            }
        }));
        let r = repo.clone();
        let merging = std::thread::spawn(move || r.merge("B", "A").unwrap());
        reached_rx.recv().unwrap();
        // Two sweeps while the merge holds its draft, unpublished.
        let sweep = || GcOptions { yield_to_porcelain: false, ..GcOptions::sweep() };
        for _ in 0..2 {
            assert!(!repo.gc(&sweep()).unwrap().abandoned);
        }
        // A third one collects its roots before the record exists and
        // finalizes after the merge is done.
        let merging = parking_lot::Mutex::new(Some(merging));
        let done: Arc<parking_lot::Mutex<Option<MergeOutcome>>> = Default::default();
        let d2 = done.clone();
        let opts = GcOptions {
            before_finalize: Some(Arc::new(move || {
                go_tx.send(()).unwrap();
                *d2.lock() = Some(merging.lock().take().unwrap().join().unwrap());
            })),
            ..sweep()
        };
        assert!(!repo.gc(&opts).unwrap().abandoned);
        *repo.inner.test_hook.lock() = None;
        let id = done.lock().take().unwrap().pending.expect("the merge waits");
        let rec = repo.load_record(&id).unwrap().unwrap();
        assert!(repo.store().contains(&rec.tree), "the draft tree of a waiting merge was collected");
        let f = repo.fsck().unwrap();
        assert!(f.missing.is_empty(), "{f:?}");
        repo.resolve_merge_file(&id, "f", MergeChoice::Side(MergeSide::Theirs), Author::Human, "").unwrap();
        assert!(!repo.finish_merge(&id).unwrap().is_pending());
    }
}
