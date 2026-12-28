//! Exchanging history with another repository.
//!
//! What travels is a pack: [`MAGIC`], the number of objects (u64 LE), then the
//! objects as the store keeps them. Sending hands out the records of the mapped
//! segments; receiving waits for the whole pack, then checks and stores one
//! object after the other. A changeset comes after all that it needs, so wherever
//! that stops, none is left behind without its files.

use crate::MAIN_BRANCH;
use crate::error::{Result, VcsError};
use crate::id::{IdBuildHasher, ObjectId, ObjectKind};
use crate::filelog::read_version;
use crate::object::{EntryKind, TreeEntry};
use crate::repo::Repo;
use crate::store::{HEADER, MAX_OBJECT, ObjectStore};
use crate::tree_ops::{MAX_PATH, read_tree, tree_cost};
use bytes::Bytes;
use futures::{Stream, StreamExt, stream};
use memmap2::Mmap;
use mlc_protocol::ChangesetId;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::Entry;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::io;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

/// Content type of a pack.
pub const PACK_TYPE: &str = "application/x-malachite-pack";
const MAGIC: &[u8; 8] = b"MLCPACK1";
/// Small objects travel together in chunks of about this size.
const CHUNK: usize = 64 << 10;
/// A sender that is silent for this long is given up.
const IDLE: Duration = Duration::from_secs(60);
/// Packs stored at the same time. Each may have a file of [`MAX_OBJECT`] in memory.
static STORING: Semaphore = Semaphore::const_new(8);
/// Branches that one push may move. The answer lists the history once for each.
const MAX_UPDATES: usize = 20;
/// Where `RepoOptions::max_unpacked` is set, a pack may unpack to that and this many times its size.
const MAX_RATIO: u64 = 50;

/// Move a branch from one changeset to another. [`ChangesetId::NULL`] as `old`
/// creates it, as `new` deletes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefUpdate {
    pub branch: String,
    pub old: ChangesetId,
    pub new: ChangesetId,
    /// Allow dropping changesets the branch has now.
    #[serde(default)]
    pub force: bool,
}

impl RefUpdate {
    /// Is the branch still where this update expects it?
    pub(crate) fn check(&self, head: Option<ChangesetId>) -> Result<()> {
        let found = head.unwrap_or(ChangesetId::NULL);
        if found == self.old {
            return Ok(());
        }
        Err(VcsError::Stale { branch: self.branch.clone(), expected: self.old.short(), found: found.short() })
    }
}

/// What a [`RefUpdate`] would do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inspected {
    pub branch: String,
    /// Nothing the branch has now would be dropped.
    pub fast_forward: bool,
    /// Changesets it brings to the branch, newest first. Other branches may have
    /// them already; for a new branch only what `main` has is left out.
    pub changesets: Vec<ChangesetId>,
}

impl Repo {
    /// Changesets reachable from `want` but not from `have`, newest first. Ids
    /// in `have` that are not known here are ignored.
    pub fn range(&self, want: &[ChangesetId], have: &[ChangesetId]) -> Result<Vec<ChangesetId>> {
        let mut heap = BinaryHeap::new();
        // Every changeset met so far, and whether it is reachable from `have`.
        let mut met: HashMap<ChangesetId, bool> = HashMap::new();
        let mut wanted = 0; // how many in `heap` are not
        let have = have.iter().filter(|id| self.load_changeset(id).is_ok());
        for (id, had) in have.map(|id| (id, true)).chain(want.iter().map(|id| (id, false))) {
            if *id != ChangesetId::NULL && !met.contains_key(id) {
                heap.push((self.generation(id)?, *id));
                met.insert(*id, had);
                wanted += usize::from(!had);
            }
        }
        let mut out = Vec::new();
        while wanted > 0 {
            let Some((generation, id)) = heap.pop() else { break };
            let had = met[&id];
            if !had {
                wanted -= 1;
                out.push(id);
            }
            let cs = self.load_changeset(&id)?;
            let parents = cs.parents.iter().map(|p| Ok((self.generation(p)?, *p))).collect::<Result<Vec<_>>>()?;
            // Generations decide the order here and in every other walk over
            // history: a child comes before its parents. A wrong one is a lie.
            if generation.checked_sub(1) != Some(parents.iter().map(|p| p.0).max().unwrap_or(0)) {
                return Err(VcsError::Invalid(format!("changeset {} has a wrong generation", id.short())));
            }
            for parent in parents {
                match met.entry(parent.1) {
                    Entry::Vacant(e) => {
                        e.insert(had);
                        heap.push(parent);
                        wanted += usize::from(!had);
                    }
                    Entry::Occupied(mut e) if had && !*e.get() => {
                        e.insert(true);
                        wanted -= 1;
                    }
                    Entry::Occupied(_) => {}
                }
            }
        }
        Ok(out)
    }

    /// Everything `changesets` (from [`Repo::range`]) add to what their parents
    /// have, each changeset after all that it needs. Fails if something is
    /// missing or unsafe, so this is also how received history is checked.
    pub fn objects(&self, changesets: &[ChangesetId]) -> Result<Vec<ObjectId>> {
        let mut new = NewObjects {
            store: self.store(),
            replaced: 32 << 20,
            parents: VecDeque::new(),
            search: 64 << 20,
            seen: HashSet::default(),
            longest: HashMap::default(),
            todo: Vec::new(),
            out: Vec::new(),
        };
        for id in changesets.iter().rev() {
            let cs = self.load_changeset(id)?;
            let parents = cs.parents.iter().map(|p| self.tree_of(p)).collect::<Result<Vec<_>>>()?;
            new.parents.extend(&parents);
            new.add_dir(cs.tree, parents, 0)?;
            while let Some((dir, old, path_len)) = new.todo.pop() {
                new.look_into(dir, &old, path_len)?;
            }
            new.add((*id).into(), ObjectKind::Changeset)?;
        }
        Ok(new.out)
    }

    /// `objects` as bytes for [`Repo::receive_pack`]. Needs a Tokio runtime.
    pub fn send_pack(&self, objects: Vec<ObjectId>) -> impl Stream<Item = io::Result<Bytes>> + Send + use<> {
        let mut start = MAGIC.to_vec();
        start.extend((objects.len() as u64).to_le_bytes());
        let pack = Pack { repo: self.clone(), objects: objects.into_iter(), buf: start, big: None };
        // Pulled chunk by chunk, so a slow receiver costs neither a thread nor memory.
        stream::unfold(pack, |mut pack| async {
            let (chunk, pack) = spawn_blocking(move || (pack.next_chunk().transpose(), pack)).await.ok()?;
            Some((chunk?.map_err(io::Error::other), pack))
        })
    }

    /// Store the objects of a pack. Each is checked: size, hash, encoding and
    /// safe file names. No branch moves. Returns how many objects came.
    pub async fn receive_pack<S>(&self, mut chunks: S) -> Result<u64>
    where
        S: Stream<Item = io::Result<Bytes>> + Unpin,
    {
        // To disk first, so a slow sender costs neither a thread nor memory. The
        // file has no name: it is gone with its last handle, also after a crash.
        let repo = self.clone();
        let file = blocking(move || Ok(tempfile::tempfile_in(repo.store().dir())?)).await?;
        let mut file = tokio::fs::File::from_std(file);
        file.set_max_buf_size(CHUNK);
        let mut file = BufWriter::new(file);
        while let Some(chunk) = timeout(IDLE, chunks.next()).await.map_err(|e| broken(e.into()))? {
            file.write_all(&chunk.map_err(broken)?).await?;
        }
        file.flush().await?;
        let file = file.into_inner().into_std().await;
        // First a place in this repository: whoever waits for that holds up nobody else.
        let place = self.store().uploads.clone().acquire_owned().await;
        let (repo, places) = (self.clone(), (place, STORING.acquire().await));
        blocking(move || {
            let _places = places; // until the work is done, even if the sender is gone
            // SAFETY: nobody else has this file.
            repo.read_pack(&unsafe { Mmap::map(&file) }?)
        })
        .await
    }

    fn read_pack(&self, mut pack: &[u8]) -> Result<u64> {
        let _busy = self.porcelain_op();
        let cut = || broken(io::ErrorKind::UnexpectedEof.into());
        let (mut unpacked, limit) = (0, self.options().max_unpacked.saturating_add(MAX_RATIO * pack.len() as u64));
        let (magic, count) = pack.split_off(..16).ok_or_else(cut)?.split_at(8);
        if magic != MAGIC {
            return Err(VcsError::Invalid("not a Malachite transfer".into()));
        }
        let count = u64::from_le_bytes(count.try_into().unwrap());
        let mut w = self.store().writer();
        for _ in 0..count {
            let header = pack.get(..HEADER).ok_or_else(cut)?;
            let len = u32::from_le_bytes(header[32..36].try_into().unwrap()) as usize;
            if len > MAX_OBJECT {
                return Err(VcsError::TooLarge(format!("an object of {} MiB", len >> 20)));
            }
            unpacked += w.put_record(pack.split_off(..HEADER + len).ok_or_else(cut)?)?;
            if unpacked > limit {
                return Err(VcsError::TooLarge(format!("a transfer that unpacks to more than {} GiB", limit >> 30)));
            }
        }
        if !pack.is_empty() {
            return Err(VcsError::Invalid("the transfer goes on after its end".into()));
        }
        self.sync()?;
        self.store().checkpoint_if_due();
        Ok(count)
    }

    /// What `updates` would do. Fails if a branch is not at its `old` any more,
    /// or if part of the new history is missing ([`VcsError::Incomplete`]).
    pub fn inspect(&self, updates: &[RefUpdate]) -> Result<Vec<Inspected>> {
        if updates.len() > MAX_UPDATES {
            return Err(VcsError::TooLarge(format!("more than {MAX_UPDATES} branches in one push")));
        }
        let heads: Vec<ChangesetId> = self.branches().into_iter().map(|b| b.head).collect();
        let main = self.head(MAIN_BRANCH).unwrap_or(ChangesetId::NULL);
        let new: Vec<ChangesetId> = updates.iter().map(|u| u.new).collect();
        let check = || {
            updates.iter().try_for_each(|u| u.check(self.head(&u.branch).ok()))?;
            // What some branch has was checked when it got there.
            self.objects(&self.range(&new, &heads)?)
        };
        let inspect = |u: &RefUpdate| {
            let fast_forward = self.is_ancestor(&u.old, &u.new)?;
            let base = if u.old == ChangesetId::NULL { main } else { u.old };
            Ok(Inspected { branch: u.branch.clone(), fast_forward, changesets: self.range(&[u.new], &[base])? })
        };
        check().and_then(|_| updates.iter().map(inspect).collect()).map_err(|e| match e {
            VcsError::NotFound(what) => VcsError::Incomplete(format!("{what} is missing")),
            VcsError::NoLongerAvailable(id) => VcsError::Incomplete(format!("changeset {id} is missing")),
            VcsError::Corrupt(what) => VcsError::Invalid(what),
            e => e,
        })
    }

    /// Apply `updates`, all of them or none, and say what they did. A branch only
    /// ever moves to history that is complete, safe and on disk.
    pub fn push(&self, updates: &[RefUpdate]) -> Result<Vec<Inspected>> {
        let _busy = self.porcelain_op();
        let _ticket = self.inner.store.write_ticket(); // what was uploaded stays until a branch has it
        let inspected = self.inspect(updates)?;
        for (u, i) in updates.iter().zip(&inspected) {
            if !i.fast_forward && !u.force && u.new != ChangesetId::NULL {
                return Err(VcsError::NotFastForward(u.branch.clone()));
            }
        }
        self.sync()?;
        self.inner.refs.update(updates)?;
        Ok(inspected)
    }
}

struct NewObjects<'a> {
    store: &'a ObjectStore,
    /// Bytes that may still be read of directories that new ones replace: the
    /// same one again and again, if it was in many places.
    replaced: u64,
    /// Directories of the parents that nobody has searched yet for what has only
    /// moved, and bytes that may still be read of them.
    parents: VecDeque<ObjectId>,
    search: u64,
    /// What is new, and what the parents are known to have.
    seen: HashSet<ObjectId, IdBuildHasher>,
    /// Length of the longest path in a directory, for those that came up again.
    longest: HashMap<ObjectId, usize, IdBuildHasher>,
    /// New directories to look into, what was in their place in the parents, and
    /// the length of their path. In memory is only the one we are looking into.
    todo: Vec<(ObjectId, Vec<ObjectId>, usize)>,
    out: Vec<ObjectId>,
}

impl NewObjects<'_> {
    fn add_dir(&mut self, id: ObjectId, old: Vec<ObjectId>, path_len: usize) -> Result<()> {
        if id.is_null() || old.contains(&id) {
            return Ok(());
        }
        if self.seen.insert(id) {
            self.todo.push((id, old, path_len));
            return Ok(());
        }
        // Its paths are checked where it came up first. This may be further down.
        check_path(path_len + self.longest_path(&id, path_len)?)
    }

    /// Add an object after all that it needs.
    fn add(&mut self, id: ObjectId, kind: ObjectKind) -> Result<()> {
        if !self.store.has(&id, kind) {
            return Err(VcsError::NotFound(format!("a {kind:?}").to_lowercase()));
        }
        self.out.push(id);
        Ok(())
    }

    fn add_content(&mut self, id: ObjectId) -> Result<()> {
        // Even if it was seen: that may have been a directory.
        if !self.store.has(&id, ObjectKind::Blob) {
            return Err(VcsError::NotFound("the content of a file".into()));
        }
        if self.seen.insert(id) {
            self.out.push(id);
        }
        Ok(())
    }

    /// Add the version of a file and all that it comes from, except for what the
    /// parents have in its place (`old`).
    fn add_version(&mut self, id: ObjectId, content: &ObjectId, old: &[ObjectId]) -> Result<()> {
        if read_version(self.store, &id)?.fingerprint != *content {
            return Err(VcsError::Invalid("the version of a file is one of another file".into()));
        }
        let mut todo = vec![id];
        while let Some(id) = todo.last().copied() {
            if old.contains(&id) || self.seen.contains(&id) {
                todo.pop();
                continue;
            }
            let version = read_version(self.store, &id)?;
            let known = todo.len();
            todo.extend(version.parents.iter().filter(|p| !old.contains(p) && !self.seen.contains(p)));
            if todo.len() == known {
                self.add_content(version.fingerprint)?;
                self.add(id, ObjectKind::FileVersion)?;
                self.seen.insert(id);
            }
        }
        Ok(())
    }

    /// Add what directory `id` has and none of those in `old`.
    fn look_into(&mut self, id: ObjectId, old: &[ObjectId], path_len: usize) -> Result<()> {
        self.add(id, ObjectKind::Tree)?;
        // An edit leaves a directory about as big as it was, so a history of
        // edits can always pay, however long it is and however big they are.
        self.replaced += 4 * tree_cost(self.store, &id)?;
        let mut before = Vec::new();
        for o in old {
            // If it can't, all of `id` counts as new. More is sent than necessary
            // then, but nobody waits for ever, and what was accepted once is never
            // refused.
            if let Some(left) = self.replaced.checked_sub(tree_cost(self.store, o)?) {
                self.replaced = left;
                before.push(read_tree(self.store, o)?);
            }
        }
        for e in read_tree(self.store, &id)?.entries {
            let path_len = path_len + e.name.len() + 1;
            check_path(path_len)?;
            if e.kind == EntryKind::Symlink && !is_target(self.store, &e.hash)? {
                return Err(VcsError::Invalid(format!("the symlink {} points to nothing a disk could store", e.name)));
            }
            let is_dir = |kind| kind == EntryKind::Dir;
            let old = before.iter().filter_map(|t| t.get(&e.name)).filter(|o| is_dir(o.kind) == is_dir(e.kind));
            let old: Vec<&TreeEntry> = old.collect();
            if old.is_empty() {
                self.search_parents()?;
            }
            if is_dir(e.kind) {
                self.add_dir(e.hash, old.iter().map(|o| o.hash).collect(), path_len)?;
            } else if !old.iter().any(|o| (o.hash, o.version) == (e.hash, e.version)) {
                if !old.iter().any(|o| o.hash == e.hash) {
                    self.add_content(e.hash)?;
                }
                if let Some(version) = e.version {
                    self.add_version(version, &e.hash, &old.iter().filter_map(|o| o.version).collect::<Vec<_>>())?;
                }
            }
        }
        Ok(())
    }

    /// Something is where nothing was. It may only have moved, so find out what the
    /// parents have in other places, those at the top first: they hold the most.
    fn search_parents(&mut self) -> Result<()> {
        while let Some(dir) = self.parents.pop_front() {
            if !self.seen.insert(dir) {
                continue;
            }
            let Some(left) = self.search.checked_sub(tree_cost(self.store, &dir)?) else { continue };
            self.search = left;
            for e in read_tree(self.store, &dir)?.entries {
                if e.kind == EntryKind::Dir {
                    self.parents.push_back(e.hash);
                } else {
                    self.seen.insert(e.hash);
                    self.seen.extend(e.version);
                }
            }
        }
        Ok(())
    }

    /// `path_len` is the length of its own path. It ends the search if nobody
    /// has looked into `id` yet and it goes down for ever.
    fn longest_path(&mut self, id: &ObjectId, path_len: usize) -> Result<usize> {
        if let Some(len) = self.longest.get(id) {
            return Ok(*len);
        }
        check_path(path_len)?;
        let mut longest = 0;
        let mut dirs: HashMap<ObjectId, usize, IdBuildHasher> = HashMap::default();
        for e in read_tree(self.store, id)?.entries {
            longest = longest.max(e.name.len() + 1);
            if e.kind == EntryKind::Dir {
                let name = dirs.entry(e.hash).or_default();
                *name = e.name.len().max(*name);
            }
        }
        for (dir, name) in dirs {
            longest = longest.max(name + 1 + self.longest_path(&dir, path_len + name + 1)?);
        }
        self.longest.insert(*id, longest);
        Ok(longest)
    }
}

fn check_path(len: usize) -> Result<()> {
    if len > MAX_PATH { Err(VcsError::Invalid(format!("a path of more than {MAX_PATH} bytes"))) } else { Ok(()) }
}

/// Can a symlink point to what blob `id` holds? If not, no checkout would succeed.
fn is_target(store: &ObjectStore, id: &ObjectId) -> Result<bool> {
    Ok((1..MAX_PATH as u64).contains(&store.body_len(id)?) && !store.get_kind(id, ObjectKind::Blob)?.contains(&0))
}

/// A pack on its way out.
struct Pack {
    repo: Repo,
    objects: std::vec::IntoIter<ObjectId>,
    buf: Vec<u8>,
    /// A record that travels on its own, straight from the mapped segment.
    big: Option<Bytes>,
}

impl Pack {
    fn next_chunk(&mut self) -> Result<Option<Bytes>> {
        if let Some(record) = self.big.take() {
            return Ok(Some(record));
        }
        let mut buf = std::mem::take(&mut self.buf);
        while buf.len() < CHUNK
            && let Some(id) = self.objects.next()
        {
            let record = self.repo.store().record(&id)?;
            if record.len() >= CHUNK {
                self.big = Some(record);
                break;
            }
            buf.extend_from_slice(&record);
        }
        Ok(if buf.is_empty() { self.big.take() } else { Some(buf.into()) })
    }
}

fn broken(e: io::Error) -> VcsError {
    VcsError::Invalid(format!("the transfer broke off ({e})"))
}

/// Disk and CPU work, off the async threads.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    spawn_blocking(work).await.map_err(|e| VcsError::Other(format!("receiving failed: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Receive a pack of `records`.
    fn upload(repo: &Repo, records: &[Vec<u8>]) -> impl Future<Output = Result<u64>> + use<> {
        let (repo, count) = (repo.clone(), (records.len() as u64).to_le_bytes());
        let pack = [&MAGIC[..], &count, &records.concat()].concat();
        async move { repo.receive_pack(stream::iter([Ok(pack.into())])).await }
    }

    #[tokio::test]
    async fn uploads_to_one_repository_do_not_hold_up_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let [busy, other] = ["busy", "other"].map(|name| Repo::init_or_open(tmp.path().join(name)).unwrap());
        // As if two were being stored.
        let places = busy.store().uploads.try_acquire_many(2).unwrap();
        let waiting: Vec<_> = (0..20).map(|_| tokio::spawn(upload(&busy, &[]))).collect();
        for _ in 0..100 {
            timeout(Duration::from_secs(20), upload(&other, &[])).await.expect("waits for the busy one").unwrap();
        }
        assert!(waiting.iter().all(|w| !w.is_finished()), "more than two at the same time");
        drop(places);
        for w in waiting {
            w.await.unwrap().unwrap();
        }
    }

    /// Or anybody could send, hang up and send again to have any number stored at once.
    #[tokio::test]
    async fn an_upload_keeps_its_place_when_the_sender_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = Repo::init_or_open(tmp.path()).unwrap();
        // Takes a while to unpack.
        let big = vec![0; MAX_OBJECT];
        let (id, frame) = (ObjectId::compute(ObjectKind::Blob, &big), zstd::bulk::compress(&big, 1).unwrap());
        let record = [&id.0[..], &(frame.len() as u32 + 4).to_le_bytes(), &[0x11], &(MAX_OBJECT as u32).to_le_bytes(), &frame].concat();
        let sender = tokio::spawn(upload(&repo, &[record]));
        let places = &repo.store().uploads;
        while places.available_permits() == 2 {
            assert!(!sender.is_finished(), "it was stored without a place");
            tokio::task::yield_now().await;
        }
        sender.abort();
        while places.available_permits() < 2 {
            tokio::task::yield_now().await;
        }
        assert!(repo.store().contains(&id), "the place was free before the work was done");
    }
}
