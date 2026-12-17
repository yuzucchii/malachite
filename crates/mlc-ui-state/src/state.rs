//! [`StoreState`]: the gpui-free view-model and event reducer behind
//! [`crate::AppStore`]. Everything here is plain data so it can be unit tested.

use crate::source::ConnectionState;
use mlc_protocol::subzero::{
    BudgetUsage, DaemonInfo, EnforceAction, LifetimeKind, ProcInfo, ProcKey, ProcOwner, ProcState, SzEvent, UiBuild,
    UiBuildStatus,
};
use mlc_protocol::*;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// Default history page size.
pub const HISTORY_PAGE: u32 = 50;
/// Max commits kept per category from `Event::Committed`.
const MAX_RECENT_COMMITS: usize = 200;
/// Max events buffered per room while its first page is loading.
const MAX_PENDING_PER_ROOM: usize = 4096;
/// Page size used to refetch a single (stale) message.
pub const REFRESH_PAGE: u32 = 8;
/// Max characters kept in a room's [`RoomMeta::preview`].
pub const PREVIEW_CHARS: usize = 160;

/// Load state of a room's history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LoadState {
    #[default]
    NotLoaded,
    Loading,
    Loaded,
}

/// Messages of one room (lazily loaded, newest last).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoomHistory {
    pub messages: Vec<Message>,
    pub load: LoadState,
    /// More (older) messages exist on the server.
    pub has_more: bool,
    /// An older page is being fetched.
    pub loading_older: bool,
    /// Last load error, if any.
    pub error: Option<String>,
    /// The [`StoreState::revision`] of the last change to this room's data.
    /// Unique across evictions (the global revision is monotonic), so a view
    /// can compare it to know whether to rebuild its rows.
    pub revision: u64,
    /// Streaming messages whose content may have missed or duplicated deltas
    /// (they came from a history snapshot that raced the live event stream).
    /// They are refetched from the server once they finish.
    stale: HashSet<MessageId>,
    /// Deltas / finishes for messages not known yet, received while the first
    /// page is `Loading`; replayed onto the snapshot by `finish_history_load`.
    pending: Vec<(MessageId, PendingOp)>,
}

/// A buffered stream event (see [`RoomHistory::pending`]).
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
enum PendingOp {
    Delta(PartDelta),
    Finished(MessageStatus),
}

impl RoomHistory {
    /// Whether `id` may be inaccurate until it is refetched (see [`Followup::RefetchMessage`]).
    pub fn is_stale(&self, id: MessageId) -> bool { self.stale.contains(&id) }

    fn upsert(&mut self, msg: Message) {
        match self.messages.iter_mut().rev().find(|m| m.id == msg.id) {
            Some(m) => *m = msg,
            None => {
                // Keep chronological order (events are almost always newest).
                let pos = self.messages.iter().rposition(|m| m.created_ms <= msg.created_ms).map_or(0, |p| p + 1);
                self.messages.insert(pos, msg);
            }
        }
    }

    fn find_mut(&mut self, id: MessageId) -> Option<&mut Message> { self.messages.iter_mut().rev().find(|m| m.id == id) }
}

/// Cheap per-room metadata that survives eviction of the room's history
/// (see [`StoreState::evict_room`]): last activity and a short preview of
/// the newest message with text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomMeta {
    /// `created_ms` of the newest message seen.
    pub last_ms: Millis,
    /// First characters of the newest message text seen (≤ [`PREVIEW_CHARS`]).
    pub preview: Option<String>,
}

/// Drop the reasoning of a finished message: reasoning is streamed to the UI
/// and never kept (decision 25). Streaming messages keep it so it can be
/// shown live; their deltas address parts by index.
fn strip_reasoning(m: &mut Message) -> bool {
    if m.status == MessageStatus::Streaming || !m.parts.iter().any(|p| matches!(p, Part::Reasoning { .. })) {
        return false;
    }
    m.parts.retain(|p| !matches!(p, Part::Reasoning { .. }));
    true
}

fn preview_of(m: &Message) -> Option<String> {
    let text = m.text();
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.chars().take(PREVIEW_CHARS).collect())
}

/// What the owner should do after applying an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Followup {
    None,
    /// State may be stale (`Event::Lagged`, reconnect): refetch everything.
    RefetchAll,
    /// A message whose streamed content may be inaccurate has finished: fetch
    /// the server's (authoritative) copy, see [`StoreState::refetch_cursor`] and
    /// [`StoreState::apply_refreshed`].
    RefetchMessage { room: Room, id: MessageId },
    /// A sub-zero event arrived while the slice was marked unavailable:
    /// refetch the sub-zero lists ([`crate::AppStore::refresh_subzero`]).
    RefetchSubzero,
}

/// Plain view-model state. All mutation goes through methods so the reducer
/// logic is testable without gpui.
#[derive(Clone, Debug, Default)]
pub struct StoreState {
    pub connection: ConnectionState,
    /// Sorted by (position, created).
    pub categories: Vec<Category>,
    /// Per category, sorted by (position, created).
    pub channels: HashMap<CategoryId, Vec<Channel>>,
    /// Per forum, most recently active first.
    pub threads: HashMap<ChannelId, Vec<ForumThread>>,
    /// Message history of the rooms something displays (see
    /// [`crate::AppStore::watch_room`]); other rooms are evicted.
    pub rooms: HashMap<Room, RoomHistory>,
    /// Last activity / preview of every room seen (kept when its history is evicted).
    pub room_meta: HashMap<Room, RoomMeta>,
    pub agents: HashMap<AgentId, AgentInfo>,
    /// Pending permission requests.
    pub permissions: HashMap<PermissionId, PermissionRequest>,
    pub auth: Vec<AuthStatus>,
    pub models: Vec<ModelInfo>,
    pub index_stats: HashMap<CategoryId, IndexStats>,
    /// Recent commits seen via events, newest first.
    pub commits: HashMap<CategoryId, Vec<ChangesetInfo>>,
    /// Unread message counts for rooms other than the selected one.
    pub unread: HashMap<Room, u32>,
    pub selected_room: Option<Room>,
    pub selected_category: Option<CategoryId>,
    /// Last error from an action, for a toast/status line.
    pub last_error: Option<String>,
    /// sub-zero slice: supervised processes, budget, daemons, UI builds.
    pub subzero: SubzeroState,
    /// Merges waiting for decisions, per category, oldest first
    /// (docs/VCS_FINGERPRINT_PLAN.md §6).
    pub merges: HashMap<CategoryId, Vec<PendingMerge>>,
    /// Bumped on every mutation; cheap change detection for views.
    pub revision: u64,
    /// The `revision` of the last change to the navigation metadata:
    /// connection, error, categories, channels, threads, agents, permissions,
    /// auth, models, unread counts, selection and [`RoomMeta`]. Message
    /// content (see [`RoomHistory::revision`]), commits, index stats and
    /// the sub-zero slice ([`SubzeroState::revision`]) do not
    /// bump it, so the sidebar & co. skip streaming deltas.
    pub meta_revision: u64,
}

impl StoreState {
    pub fn new() -> Self { Self::default() }

    fn touch(&mut self) { self.revision = self.revision.wrapping_add(1); }

    /// A navigation-metadata change (see [`StoreState::meta_revision`]).
    fn touch_meta(&mut self) {
        self.touch();
        self.meta_revision = self.revision;
    }

    /// A change of `room`'s history (see [`RoomHistory::revision`]).
    fn touch_room(&mut self, room: Room) {
        self.touch();
        let rev = self.revision;
        if let Some(h) = self.rooms.get_mut(&room) {
            h.revision = rev;
        }
    }

    // ───────────────────────────── connection ─────────────────────────────

    /// Returns true when this is a transition *into* `Connected` (caller refetches).
    pub fn set_connection(&mut self, state: ConnectionState) -> bool {
        let became = state.is_connected() && !self.connection.is_connected();
        if self.connection != state {
            self.connection = state;
            self.touch_meta();
        }
        became
    }

    // ───────────────────────────── bulk loads ─────────────────────────────

    pub fn set_categories(&mut self, mut cats: Vec<Category>) {
        cats.sort_by_key(|c| (c.position, c.created_ms));
        let ids: Vec<CategoryId> = cats.iter().map(|c| c.id).collect();
        self.categories = cats;
        // Drop data of categories that no longer exist.
        let gone: Vec<CategoryId> = self.channels.keys().filter(|c| !ids.contains(c)).copied().collect();
        for id in gone {
            self.remove_category_data(id);
        }
        if self.selected_category.is_none_or(|c| !ids.contains(&c)) {
            self.selected_category = ids.first().copied();
        }
        self.touch_meta();
    }

    pub fn set_channels(&mut self, category: CategoryId, mut chans: Vec<Channel>) {
        sort_channels(&mut chans);
        let keep: Vec<ChannelId> = chans.iter().map(|c| c.id).collect();
        if let Some(old) = self.channels.get(&category) {
            let removed: Vec<ChannelId> = old.iter().map(|c| c.id).filter(|id| !keep.contains(id)).collect();
            for id in removed {
                self.remove_channel_data(id);
            }
        }
        self.channels.insert(category, chans);
        self.touch_meta();
    }

    pub fn set_threads(&mut self, forum: ChannelId, mut threads: Vec<ForumThread>) {
        sort_threads(&mut threads);
        if self.threads.get(&forum) != Some(&threads) {
            self.threads.insert(forum, threads);
            self.touch_meta();
        }
    }

    /// Replace all agents (or only those of `category` when given).
    pub fn set_agents(&mut self, category: Option<CategoryId>, agents: Vec<AgentInfo>) {
        match category {
            Some(c) => self.agents.retain(|_, a| a.category != c),
            None => self.agents.clear(),
        }
        self.agents.extend(agents.into_iter().map(|a| (a.id, a)));
        self.touch_meta();
    }

    /// Replace pending permissions (or only those of `category` when given).
    pub fn set_permissions(&mut self, category: Option<CategoryId>, perms: Vec<PermissionRequest>) {
        match category {
            Some(c) => self.permissions.retain(|_, p| p.category != c),
            None => self.permissions.clear(),
        }
        self.permissions
            .extend(perms.into_iter().filter(|p| p.resolution == PermissionResolution::Pending).map(|p| (p.id, p)));
        self.touch_meta();
    }

    pub fn set_auth(&mut self, auth: Vec<AuthStatus>) {
        if self.auth != auth {
            self.auth = auth;
            self.touch_meta();
        }
    }

    pub fn set_models(&mut self, models: Vec<ModelInfo>) {
        if self.models != models {
            self.models = models;
            self.touch_meta();
        }
    }

    /// Set (or clear) the error shown in the status line.
    pub fn set_error(&mut self, error: Option<String>) -> bool {
        if self.last_error == error {
            return false;
        }
        self.last_error = error;
        self.touch_meta();
        true
    }

    pub fn set_index_stats(&mut self, category: CategoryId, stats: IndexStats) {
        if self.index_stats.get(&category) != Some(&stats) {
            self.index_stats.insert(category, stats);
            self.touch();
        }
    }

    // ───────────────────────────── upserts ─────────────────────────────

    pub fn upsert_category(&mut self, cat: Category) {
        match self.categories.iter_mut().find(|c| c.id == cat.id) {
            Some(c) => *c = cat,
            None => {
                if self.selected_category.is_none() {
                    self.selected_category = Some(cat.id);
                }
                self.channels.entry(cat.id).or_default();
                self.categories.push(cat);
            }
        }
        self.categories.sort_by_key(|c| (c.position, c.created_ms));
        self.touch_meta();
    }

    pub fn upsert_channel(&mut self, ch: Channel) {
        // A channel may move categories in theory; remove it everywhere first.
        for (cat, list) in self.channels.iter_mut() {
            if *cat != ch.category {
                list.retain(|c| c.id != ch.id);
            }
        }
        let list = self.channels.entry(ch.category).or_default();
        match list.iter_mut().find(|c| c.id == ch.id) {
            Some(c) => *c = ch,
            None => list.push(ch),
        }
        sort_channels(list);
        self.touch_meta();
    }

    pub fn upsert_thread(&mut self, t: ForumThread) {
        let list = self.threads.entry(t.channel).or_default();
        match list.iter_mut().find(|x| x.id == t.id) {
            Some(x) => *x = t,
            None => list.push(t),
        }
        sort_threads(list);
        self.touch_meta();
    }

    pub fn upsert_agent(&mut self, a: AgentInfo) {
        if self.agents.get(&a.id) != Some(&a) {
            self.agents.insert(a.id, a);
            self.touch_meta();
        }
    }

    /// Mutate one agent in place (no-op for unknown ids).
    pub fn update_agent(&mut self, id: AgentId, f: impl FnOnce(&mut AgentInfo)) {
        let Some(a) = self.agents.get_mut(&id) else { return };
        let before = a.clone();
        f(a);
        if *a != before {
            self.touch_meta();
        }
    }

    /// Forget a pending permission request (it was answered).
    pub fn remove_permission(&mut self, id: PermissionId) {
        if self.permissions.remove(&id).is_some() {
            self.touch_meta();
        }
    }

    /// Insert or replace a message (e.g. the response of `SendMessage`).
    /// Only the room's metadata is updated when its history is not loaded
    /// (nothing displays it; it is fetched when watched). A finished
    /// message's reasoning is dropped.
    pub fn upsert_message(&mut self, mut msg: Message) {
        let room = msg.room;
        let mut meta = false;
        if let Some(t) = room.thread {
            meta |= self.bump_thread(room.channel, t, msg.created_ms);
        }
        meta |= self.note_message(&msg);
        if let Some(h) = self.rooms.get_mut(&room)
            && h.load != LoadState::NotLoaded
        {
            strip_reasoning(&mut msg);
            h.upsert(msg);
            self.touch_room(room);
        }
        if meta {
            self.touch_meta();
        }
    }

    fn bump_thread(&mut self, forum: ChannelId, thread: ThreadId, at: Millis) -> bool {
        if let Some(list) = self.threads.get_mut(&forum)
            && let Some(t) = list.iter_mut().find(|t| t.id == thread)
            && at > t.updated_ms
        {
            t.updated_ms = at;
            sort_threads(list);
            return true;
        }
        false
    }

    /// Record `m` in its room's [`RoomMeta`] (newest wins). Returns whether it changed.
    fn note_message(&mut self, m: &Message) -> bool {
        let meta = self.room_meta.entry(m.room).or_default();
        if m.created_ms < meta.last_ms {
            return false;
        }
        let before = meta.clone();
        meta.last_ms = m.created_ms;
        if let Some(p) = preview_of(m) {
            meta.preview = Some(p);
        }
        *meta != before
    }

    /// Like [`Self::note_message`] for the newest message (with text) of a loaded page.
    fn note_page(&mut self, room: Room) -> bool {
        let Some(h) = self.rooms.get(&room) else { return false };
        let (Some(last), with_text) = (h.messages.last(), h.messages.iter().rev().find(|m| preview_of(m).is_some())) else { return false };
        let meta = self.room_meta.entry(room).or_default();
        let before = meta.clone();
        meta.last_ms = meta.last_ms.max(last.created_ms);
        if let Some(m) = with_text
            && m.created_ms >= before.last_ms
        {
            meta.preview = preview_of(m);
        }
        *meta != before
    }

    // ───────────────────────────── removals ─────────────────────────────

    fn remove_category_data(&mut self, id: CategoryId) {
        if let Some(chans) = self.channels.remove(&id) {
            for c in chans {
                self.remove_channel_data(c.id);
            }
        }
        self.categories.retain(|c| c.id != id);
        self.agents.retain(|_, a| a.category != id);
        self.permissions.retain(|_, p| p.category != id);
        self.commits.remove(&id);
        self.merges.remove(&id);
        self.index_stats.remove(&id);
        self.rooms.retain(|_, h| h.messages.first().is_none_or(|m| m.category != id));
        if self.selected_category == Some(id) {
            self.selected_category = self.categories.first().map(|c| c.id);
        }
    }

    fn remove_channel_data(&mut self, id: ChannelId) {
        for list in self.channels.values_mut() {
            list.retain(|c| c.id != id);
        }
        self.threads.remove(&id);
        self.rooms.retain(|r, _| r.channel != id);
        self.room_meta.retain(|r, _| r.channel != id);
        self.unread.retain(|r, _| r.channel != id);
        self.agents.retain(|_, a| a.room.channel != id);
        if self.selected_room.is_some_and(|r| r.channel == id) {
            self.selected_room = None;
        }
    }

    // ───────────────────────────── history ─────────────────────────────

    /// Mark a room's first page as loading. Returns false if it is already loading/loaded.
    pub fn begin_history_load(&mut self, room: Room) -> bool {
        let h = self.rooms.entry(room).or_default();
        if h.load != LoadState::NotLoaded {
            return false;
        }
        h.load = LoadState::Loading;
        h.error = None;
        h.pending.clear();
        self.touch_room(room);
        true
    }

    /// Merge the newest page. Messages that arrived via events while loading are kept
    /// (they are fresher than the server snapshot).
    ///
    /// The snapshot was taken at some point while events kept flowing on
    /// another path, so deltas of messages that were streaming at that point
    /// may be missing or duplicated. Deltas buffered while loading are replayed
    /// onto the snapshot (skipping those the snapshot evidently already
    /// contains), and every message still streaming is marked stale so it is
    /// refetched once it finishes. Returns messages to refetch right away
    /// (they finished while the page was in flight).
    pub fn finish_history_load(&mut self, room: Room, page: Vec<Message>, limit: u32) -> Vec<MessageId> {
        let h = self.rooms.entry(room).or_default();
        let live = std::mem::take(&mut h.messages);
        h.has_more = page.len() as u32 >= limit && limit > 0;
        let page_last = page.last().map(|m| m.created_ms);
        h.messages = page;
        for m in live {
            match h.find_mut(m.id) {
                Some(existing) => {
                    if prefer_live(&m, existing) {
                        *existing = m;
                    }
                }
                // Arrived after the snapshot: keep. Older ones outside the page are dropped
                // (the server is authoritative; older pages load on demand).
                None if page_last.is_none_or(|l| m.created_ms >= l) => h.upsert(m),
                None => {}
            }
        }
        let refetch = h.replay_pending();
        h.stale.retain(|id| refetch.contains(id));
        h.stale.extend(h.messages.iter().filter(|m| m.status == MessageStatus::Streaming).map(|m| m.id));
        for m in h.messages.iter_mut() {
            strip_reasoning(m);
        }
        h.load = LoadState::Loaded;
        h.error = None;
        self.touch_room(room);
        if self.note_page(room) {
            self.touch_meta();
        }
        refetch
    }

    /// The message to use as `before` cursor of `History { limit: REFRESH_PAGE }`
    /// so the page contains `id`: the next newer loaded message (`None` = newest page).
    pub fn refetch_cursor(&self, room: Room, id: MessageId) -> Option<MessageId> {
        let msgs = self.messages(room);
        let pos = msgs.iter().rposition(|m| m.id == id)?;
        msgs.get(pos + 1).map(|m| m.id)
    }

    /// Apply a refetched page: finished server copies replace local ones by id
    /// (the daemon persists the final message, so it is authoritative).
    pub fn apply_refreshed(&mut self, room: Room, page: Vec<Message>) {
        let Some(h) = self.rooms.get_mut(&room) else { return };
        let mut changed = false;
        for mut m in page {
            if m.status == MessageStatus::Streaming {
                continue;
            }
            strip_reasoning(&mut m);
            changed |= h.stale.remove(&m.id);
            if let Some(local) = h.find_mut(m.id)
                && *local != m
            {
                *local = m;
                changed = true;
            }
        }
        if changed {
            self.touch_room(room);
        }
    }

    pub fn fail_history_load(&mut self, room: Room, error: String) {
        let h = self.rooms.entry(room).or_default();
        h.load = LoadState::NotLoaded;
        h.loading_older = false;
        h.pending.clear();
        h.error = Some(error);
        self.touch_room(room);
    }

    /// An older-page fetch failed.
    pub fn fail_load_older(&mut self, room: Room, error: String) {
        let Some(h) = self.rooms.get_mut(&room) else { return };
        h.loading_older = false;
        h.error = Some(error);
        self.touch_room(room);
    }

    /// Drop the history of `room` (messages, buffered deltas, load state):
    /// nothing displays it any more. Its [`RoomMeta`] (preview, last
    /// activity) and unread count stay. Returns whether anything was dropped.
    pub fn evict_room(&mut self, room: Room) -> bool {
        let Some(h) = self.rooms.remove(&room) else { return false };
        if let Some(m) = h.messages.iter().rev().find(|m| preview_of(m).is_some()) {
            let meta = self.room_meta.entry(room).or_default();
            if m.created_ms >= meta.last_ms || meta.preview.is_none() {
                let p = preview_of(m);
                if meta.preview != p {
                    meta.preview = p;
                    meta.last_ms = meta.last_ms.max(m.created_ms);
                    self.touch_meta();
                }
            }
        }
        self.touch();
        true
    }

    /// Start loading the page before the oldest known message. Returns the cursor.
    pub fn begin_load_older(&mut self, room: Room) -> Option<MessageId> {
        let h = self.rooms.get_mut(&room)?;
        if h.load != LoadState::Loaded || !h.has_more || h.loading_older {
            return None;
        }
        let cursor = h.messages.first()?.id;
        h.loading_older = true;
        self.touch_room(room);
        Some(cursor)
    }

    /// Prepend an older page. Returns how many new messages were added.
    pub fn finish_load_older(&mut self, room: Room, page: Vec<Message>, limit: u32) -> usize {
        let Some(h) = self.rooms.get_mut(&room) else { return 0 };
        h.loading_older = false;
        h.has_more = page.len() as u32 >= limit && limit > 0;
        let mut fresh: Vec<Message> = page.into_iter().filter(|m| !h.messages.iter().any(|x| x.id == m.id)).collect();
        for m in fresh.iter_mut() {
            strip_reasoning(m);
        }
        let n = fresh.len();
        h.messages.splice(0..0, fresh);
        self.touch_room(room);
        n
    }

    /// Reset every requested room to `NotLoaded` and return them (for a refetch).
    pub fn invalidate_rooms(&mut self) -> Vec<Room> {
        let rooms: Vec<Room> = self.rooms.iter().filter(|(_, h)| h.load != LoadState::NotLoaded).map(|(r, _)| *r).collect();
        self.touch();
        let rev = self.revision;
        for h in self.rooms.values_mut() {
            h.load = LoadState::NotLoaded;
            h.loading_older = false;
            h.pending.clear();
            h.revision = rev;
        }
        rooms
    }

    // ───────────────────────────── selection ─────────────────────────────

    pub fn select_room(&mut self, room: Option<Room>) {
        self.selected_room = room;
        if let Some(r) = room {
            self.unread.remove(&r);
            if let Some(cat) = self.category_of_room(r) {
                self.selected_category = Some(cat);
            }
        }
        self.touch_meta();
    }

    pub fn select_category(&mut self, cat: Option<CategoryId>) {
        if self.selected_category != cat {
            self.selected_category = cat;
            self.touch_meta();
        }
    }

    // ───────────────────────────── events ─────────────────────────────

    /// Apply a pushed event.
    pub fn apply(&mut self, ev: &Event) -> Followup {
        match ev {
            Event::CategoryUpserted(c) => self.upsert_category(c.clone()),
            Event::CategoryDeleted { id } => {
                self.remove_category_data(*id);
                self.touch_meta();
            }
            Event::ChannelUpserted(c) => self.upsert_channel(c.clone()),
            Event::ChannelDeleted { id, .. } => {
                self.remove_channel_data(*id);
                self.touch_meta();
            }
            Event::ThreadUpserted(t) => self.upsert_thread(t.clone()),
            Event::MessageCreated(m) => {
                if self.selected_room != Some(m.room) && m.author != Author::Human {
                    *self.unread.entry(m.room).or_default() += 1;
                    self.touch_meta();
                }
                self.upsert_message(m.clone());
            }
            // Events of rooms whose history is not loaded only touch metadata
            // (above): nothing displays them, so nothing is kept.
            Event::MessageDelta { id, room, delta, .. } => {
                let Some(h) = self.rooms.get_mut(room) else { return Followup::None };
                if let Some(m) = h.find_mut(*id) {
                    m.apply(delta);
                    self.touch_room(*room);
                } else if h.load == LoadState::Loading && h.pending.len() < MAX_PENDING_PER_ROOM {
                    h.pending.push((*id, PendingOp::Delta(delta.clone())));
                }
            }
            Event::MessageFinished { id, room, status, .. } => {
                let Some(h) = self.rooms.get_mut(room) else { return Followup::None };
                if let Some(m) = h.find_mut(*id) {
                    m.status = status.clone();
                    // The turn is over: its reasoning is not kept.
                    strip_reasoning(m);
                    let m = m.clone();
                    let refetch = *status != MessageStatus::Streaming && h.stale.contains(id);
                    self.touch_room(*room);
                    if self.note_message(&m) {
                        self.touch_meta();
                    }
                    if refetch {
                        return Followup::RefetchMessage { room: *room, id: *id };
                    }
                } else if h.load == LoadState::Loading && h.pending.len() < MAX_PENDING_PER_ROOM {
                    h.pending.push((*id, PendingOp::Finished(status.clone())));
                }
            }
            Event::AgentUpserted(a) => self.upsert_agent(a.clone()),
            Event::AgentRemoved { id, .. } => {
                if self.agents.remove(id).is_some() {
                    self.touch_meta();
                }
            }
            Event::PermissionRequested(p) => {
                if p.resolution == PermissionResolution::Pending {
                    self.permissions.insert(p.id, p.clone());
                }
                self.patch_permission_part(p);
                self.touch_meta();
            }
            Event::PermissionResolved(p) => {
                self.permissions.remove(&p.id);
                self.patch_permission_part(p);
                self.touch_meta();
            }
            Event::Committed { category, changeset } => {
                let list = self.commits.entry(*category).or_default();
                if !list.iter().any(|c| c.id == changeset.id) {
                    list.insert(0, changeset.clone());
                    list.truncate(MAX_RECENT_COMMITS);
                    self.touch();
                }
            }
            Event::IndexUpdated { category, stats } => self.set_index_stats(*category, stats.clone()),
            Event::AuthChanged(s) => {
                match self.auth.iter_mut().find(|a| a.provider == s.provider) {
                    Some(a) => *a = s.clone(),
                    None => self.auth.push(s.clone()),
                }
                self.touch_meta();
            }
            Event::Subzero(ev) => {
                let mut followup = Followup::None;
                let mut changed = self.subzero.apply(ev);
                // Events only flow when sub-zero is reachable.
                if self.subzero.link != SubzeroLink::Connected {
                    if matches!(self.subzero.link, SubzeroLink::Unavailable(_)) {
                        followup = Followup::RefetchSubzero;
                    }
                    changed |= self.subzero.set_link(SubzeroLink::Connected);
                }
                if changed {
                    self.touch();
                }
                return followup;
            }
            Event::Lagged { .. } => return Followup::RefetchAll,

            // ── merges waiting for decisions ──
            Event::MergePending { category, merge } | Event::MergeResolved { category, merge, .. } => {
                self.upsert_merge(*category, merge.clone())
            }
            Event::MergeFinished { category, merge, .. } => self.remove_merge(*category, merge),
        }
        Followup::None
    }

    /// Update the `Part::Permission` card for this request in the agent's room, if loaded.
    fn patch_permission_part(&mut self, p: &PermissionRequest) {
        let Some(room) = self.agents.get(&p.agent).map(|a| a.room) else { return };
        let Some(h) = self.rooms.get_mut(&room) else { return };
        for m in h.messages.iter_mut().rev() {
            for part in m.parts.iter_mut() {
                if let Part::Permission { request } = part
                    && request.id == p.id
                {
                    *request = p.clone();
                    self.touch_room(room);
                    return;
                }
            }
        }
    }

    // ───────────────────────────── merges waiting for decisions ─────────────────────────────

    /// Replace the waiting merges of a category.
    pub fn set_merges(&mut self, category: CategoryId, mut merges: Vec<PendingMerge>) {
        merges.sort_by(|a, b| (a.created_ms, &a.id).cmp(&(b.created_ms, &b.id)));
        if self.merges.get(&category).map(Vec::as_slice).unwrap_or(&[]) != merges.as_slice() {
            if merges.is_empty() {
                self.merges.remove(&category);
            } else {
                self.merges.insert(category, merges);
            }
            self.touch_meta();
        }
    }

    /// Insert or replace one waiting merge (by id).
    pub fn upsert_merge(&mut self, category: CategoryId, merge: PendingMerge) {
        let list = self.merges.entry(category).or_default();
        match list.iter_mut().find(|m| m.id == merge.id) {
            Some(m) if *m == merge => return,
            Some(m) => *m = merge,
            None => {
                list.push(merge);
                list.sort_by(|a, b| (a.created_ms, &a.id).cmp(&(b.created_ms, &b.id)));
            }
        }
        self.touch_meta();
    }

    /// Forget a merge that landed or was abandoned.
    pub fn remove_merge(&mut self, category: CategoryId, id: &str) {
        let Some(list) = self.merges.get_mut(&category) else { return };
        let before = list.len();
        list.retain(|m| m.id != id);
        if list.len() != before {
            if list.is_empty() {
                self.merges.remove(&category);
            }
            self.touch_meta();
        }
    }

    /// Waiting merges of a category, oldest first.
    pub fn merges_of(&self, category: CategoryId) -> &[PendingMerge] { self.merges.get(&category).map(Vec::as_slice).unwrap_or(&[]) }

    /// One waiting merge by id.
    pub fn pending_merge(&self, category: CategoryId, id: &str) -> Option<&PendingMerge> { self.merges_of(category).iter().find(|m| m.id == id) }

    /// Waiting merges shown in a room: those involving the branch of the room's agent.
    pub fn merges_for_room(&self, room: Room) -> Vec<&PendingMerge> {
        let Some(agent) = self.agent_in_room(room) else { return Vec::new() };
        self.merges_of(agent.category).iter().filter(|m| m.involves(&agent.branch)).collect()
    }

    // ───────────────────────────── queries ─────────────────────────────

    pub fn category(&self, id: CategoryId) -> Option<&Category> { self.categories.iter().find(|c| c.id == id) }

    pub fn channels_of(&self, category: CategoryId) -> &[Channel] { self.channels.get(&category).map(Vec::as_slice).unwrap_or(&[]) }

    pub fn channel(&self, id: ChannelId) -> Option<&Channel> { self.channels.values().flatten().find(|c| c.id == id) }

    pub fn threads_of(&self, forum: ChannelId) -> &[ForumThread] { self.threads.get(&forum).map(Vec::as_slice).unwrap_or(&[]) }

    pub fn thread(&self, forum: ChannelId, id: ThreadId) -> Option<&ForumThread> { self.threads_of(forum).iter().find(|t| t.id == id) }

    pub fn history(&self, room: Room) -> Option<&RoomHistory> { self.rooms.get(&room) }

    pub fn messages(&self, room: Room) -> &[Message] { self.rooms.get(&room).map(|h| h.messages.as_slice()).unwrap_or(&[]) }

    pub fn message(&self, room: Room, id: MessageId) -> Option<&Message> { self.messages(room).iter().rev().find(|m| m.id == id) }

    pub fn category_of_room(&self, room: Room) -> Option<CategoryId> { self.channel(room.channel).map(|c| c.category) }

    /// Short text of the newest message of `room` (kept while its history is evicted).
    pub fn room_preview(&self, room: Room) -> Option<&str> { self.room_meta.get(&room)?.preview.as_deref() }

    /// `created_ms` of the newest message seen in `room`, if any.
    pub fn room_last_activity(&self, room: Room) -> Option<Millis> { self.room_meta.get(&room).map(|m| m.last_ms) }

    /// Agents sorted by creation time, optionally filtered by category.
    pub fn agents_sorted(&self, category: Option<CategoryId>) -> Vec<&AgentInfo> {
        let mut v: Vec<&AgentInfo> = self.agents.values().filter(|a| category.is_none_or(|c| a.category == c)).collect();
        v.sort_by_key(|a| (a.created_ms, a.id));
        v
    }

    /// The (non-stopped preferred) agent living in a room.
    pub fn agent_in_room(&self, room: Room) -> Option<&AgentInfo> {
        let mut best: Option<&AgentInfo> = None;
        for a in self.agents.values().filter(|a| a.room == room) {
            let better = match best {
                None => true,
                Some(b) => (b.state == AgentState::Stopped && a.state != AgentState::Stopped) || (b.state == a.state && a.created_ms > b.created_ms),
            };
            if better {
                best = Some(a);
            }
        }
        best
    }

    /// Pending permission requests, oldest first, optionally per category.
    pub fn pending_permissions(&self, category: Option<CategoryId>) -> Vec<&PermissionRequest> {
        let mut v: Vec<&PermissionRequest> = self.permissions.values().filter(|p| category.is_none_or(|c| p.category == c)).collect();
        v.sort_by_key(|p| (p.created_ms, p.id));
        v
    }

    /// Pending permissions raised by the agent(s) of a room, or a merge
    /// waiting on the room's agent's branch (attention highlight).
    pub fn room_needs_attention(&self, room: Room) -> bool {
        self.permissions.values().any(|p| self.agents.get(&p.agent).is_some_and(|a| a.room == room))
            || !self.merges_for_room(room).is_empty()
    }

    /// Display title: `#name`, `forum › title`.
    pub fn room_title(&self, room: Room) -> String {
        let Some(ch) = self.channel(room.channel) else { return "unknown room".into() };
        match room.thread {
            None => format!("#{}", ch.name),
            Some(t) => match self.thread(room.channel, t) {
                Some(t) => format!("{} › {}", ch.name, t.title),
                None => format!("{} › thread", ch.name),
            },
        }
    }

    /// Display name for a message author.
    pub fn author_name(&self, author: Author) -> String {
        match author {
            Author::Human => "You".into(),
            Author::System => "System".into(),
            Author::Agent(id) => self.agents.get(&id).map(|a| a.spec.name.clone()).unwrap_or_else(|| "agent".into()),
        }
    }

    pub fn auth_for(&self, provider: &ProviderId) -> Option<&AuthStatus> { self.auth.iter().find(|a| &a.provider == provider) }

    /// Display name of a process owner: agent names are resolved from `agents`.
    pub fn owner_name(&self, owner: &ProcOwner) -> String {
        match owner {
            ProcOwner::SubZero => "sub-zero".into(),
            ProcOwner::Daemon(n) => format!("daemon {n}"),
            ProcOwner::Ui => "Malachite UI".into(),
            ProcOwner::Agent(a) => self.agents.get(a).map(|a| a.spec.name.clone()).unwrap_or_else(|| format!("agent {}", short_id(&a.to_string()))),
            ProcOwner::Cli => "mlc CLI".into(),
            ProcOwner::Other(s) => s.clone(),
        }
    }

    /// Apply a mutation of the sub-zero slice; bumps the revision only when it changed.
    pub fn update_subzero(&mut self, f: impl FnOnce(&mut SubzeroState) -> bool) -> bool {
        let changed = f(&mut self.subzero);
        if changed {
            self.touch();
        }
        changed
    }

    /// All rooms of a category (text channels and forum threads), in sidebar order.
    pub fn rooms_of(&self, category: CategoryId) -> Vec<Room> {
        let mut out = Vec::new();
        for ch in self.channels_of(category) {
            match ch.kind {
                ChannelKind::Text => out.push(Room::channel(ch.id)),
                ChannelKind::Forum => out.extend(self.threads_of(ch.id).iter().map(|t| Room::thread(ch.id, t.id))),
            }
        }
        out
    }
}

impl RoomHistory {
    /// Replay buffered events onto the freshly merged page. Returns messages
    /// that finished while the page was in flight but whose content had to be
    /// reconciled heuristically (refetch them).
    fn replay_pending(&mut self) -> Vec<MessageId> {
        let pending = std::mem::take(&mut self.pending);
        let mut order: Vec<MessageId> = Vec::new();
        let mut by_msg: HashMap<MessageId, (Vec<PartDelta>, Option<MessageStatus>)> = HashMap::new();
        for (id, op) in pending {
            let e = by_msg.entry(id).or_insert_with(|| {
                order.push(id);
                (Vec::new(), None)
            });
            match op {
                PendingOp::Delta(d) => e.0.push(d),
                PendingOp::Finished(st) => e.1 = Some(st),
            }
        }
        let mut refetch = Vec::new();
        for id in order {
            let (deltas, finished) = by_msg.remove(&id).unwrap_or_default();
            // Outside the page (older): the message loads on demand with its final content.
            let Some(m) = self.find_mut(id) else { continue };
            // Finished before the snapshot: it already holds every delta.
            if m.status != MessageStatus::Streaming {
                continue;
            }
            let skip = included_prefix(m, &deltas);
            for d in &deltas[skip..] {
                m.apply(d);
            }
            if let Some(st) = finished {
                m.status = st;
                if m.status != MessageStatus::Streaming {
                    refetch.push(id);
                }
            }
        }
        refetch
    }
}

/// How many of `deltas` (received in order around the time `msg` was
/// snapshotted) the snapshot already contains: the longest prefix whose text
/// is a suffix of the corresponding parts. Exact sequencing needs a per-delta
/// sequence number in the protocol; this is a best effort and the message is
/// refetched once it finishes.
fn included_prefix(msg: &Message, deltas: &[PartDelta]) -> usize {
    // Very long buffers: assume the snapshot is newer than all of them.
    if deltas.len() > 2048 {
        return deltas.len();
    }
    'k: for k in (1..=deltas.len()).rev() {
        let mut tails: HashMap<(usize, bool), String> = HashMap::new();
        for d in &deltas[..k] {
            match d {
                PartDelta::Text { index, text } => tails.entry((*index, false)).or_default().push_str(text),
                PartDelta::Reasoning { index, text } => tails.entry((*index, true)).or_default().push_str(text),
                PartDelta::Push { part } => {
                    if !msg.parts.contains(part) {
                        continue 'k;
                    }
                }
                PartDelta::Replace { index, .. } => {
                    if *index >= msg.parts.len() {
                        continue 'k;
                    }
                }
            }
        }
        let all = tails.iter().all(|((index, reasoning), tail)| match (msg.parts.get(*index), reasoning) {
            (Some(Part::Text { text }), false) | (Some(Part::Reasoning { text }), true) => text.ends_with(tail.as_str()),
            _ => false,
        });
        if all {
            return k;
        }
    }
    0
}

/// Whether a locally event-applied copy of a message is fresher than the server's.
fn prefer_live(live: &Message, server: &Message) -> bool {
    fn progress(m: &Message) -> usize {
        m.parts
            .iter()
            .map(|p| match p {
                Part::Text { text } | Part::Reasoning { text } => text.len() + 1,
                _ => 1,
            })
            .sum()
    }
    server.status == MessageStatus::Streaming && (live.status != MessageStatus::Streaming || progress(live) > progress(server))
}

fn sort_channels(list: &mut [Channel]) {
    list.sort_by_key(|c| (c.position, c.created_ms));
}

fn sort_threads(list: &mut [ForumThread]) {
    list.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(b.created_ms.cmp(&a.created_ms)));
}

fn short_id(s: &str) -> &str { &s[s.len().saturating_sub(6)..] }

// ───────────────────────────── sub-zero slice ─────────────────────────────

/// Max enforcement notices kept.
const MAX_ENFORCEMENTS: usize = 64;

/// Whether the sub-zero slice is backed by a reachable sub-zero.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SubzeroLink {
    /// Not fetched yet (initial state, or a fetch is in flight).
    #[default]
    Unknown,
    Connected,
    /// The daemon answered `Unavailable` (or another error): the UI shows
    /// "sub-zero not connected" with the reason.
    Unavailable(String),
}

/// One graduated enforcement step, as reported by `SzEvent::Enforced`.
#[derive(Clone, Debug, PartialEq)]
pub struct EnforcementNotice {
    pub key: ProcKey,
    pub owner: ProcOwner,
    pub action: EnforceAction,
    pub reason: String,
    pub at_ms: Millis,
}

/// `SzEvent::UiRolledBack`, shown as a toast line until dismissed.
#[derive(Clone, Debug, PartialEq)]
pub struct RollbackNotice {
    pub from: String,
    pub to: String,
    pub reason: String,
    pub at_ms: Millis,
}

/// Why a process is in the "Needs you" list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttentionReason {
    /// Past its estimate × grace.
    Overdue,
    /// No predictable end (never auto-closed).
    Unbounded,
    /// sub-zero raised `NeedsAttention` for another reason.
    Flagged,
}

/// The sub-zero part of [`StoreState`]. Every mutator returns whether
/// anything actually changed (views memoize on that).
#[derive(Clone, Debug, Default)]
pub struct SubzeroState {
    pub link: SubzeroLink,
    /// Live supervised processes (exited ones are dropped).
    pub procs: BTreeMap<ProcKey, ProcInfo>,
    pub budget: Option<BudgetUsage>,
    /// Sorted by name.
    pub daemons: Vec<DaemonInfo>,
    /// Newest first.
    pub ui_builds: Vec<UiBuild>,
    /// Processes sub-zero raised `NeedsAttention` for.
    pub flagged: HashSet<ProcKey>,
    /// Processes the human acknowledged (no longer in the attention list).
    pub acknowledged: HashSet<ProcKey>,
    /// Candidate builds whose "Apply new UI" card was dismissed.
    pub dismissed_builds: HashSet<String>,
    /// Recent enforcement steps, newest last.
    pub enforcements: VecDeque<EnforcementNotice>,
    pub rollback: Option<RollbackNotice>,
    /// Bumped on every change of this slice (finer than `StoreState::revision`).
    pub revision: u64,
}

impl SubzeroState {
    fn bump(&mut self) -> bool {
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub fn is_connected(&self) -> bool { self.link == SubzeroLink::Connected }

    pub fn set_link(&mut self, link: SubzeroLink) -> bool {
        if self.link == link {
            return false;
        }
        self.link = link;
        self.bump()
    }

    /// Replace the process list (prunes flags of processes that are gone).
    pub fn set_procs(&mut self, procs: Vec<ProcInfo>) -> bool {
        let new: BTreeMap<ProcKey, ProcInfo> =
            procs.into_iter().filter(|p| !matches!(p.state, ProcState::Exited { .. })).map(|p| (p.key, p)).collect();
        let flagged_before = self.flagged.len();
        let acked_before = self.acknowledged.len();
        self.flagged.retain(|k| new.contains_key(k));
        self.acknowledged.retain(|k| new.contains_key(k));
        let pruned = self.flagged.len() != flagged_before || self.acknowledged.len() != acked_before;
        if new == self.procs {
            return if pruned { self.bump() } else { false };
        }
        self.procs = new;
        self.bump()
    }

    /// Insert or replace a process. A process in state `Exited` is removed.
    pub fn upsert_proc(&mut self, p: ProcInfo) -> bool {
        if matches!(p.state, ProcState::Exited { .. }) {
            return self.remove_proc(p.key);
        }
        if self.procs.get(&p.key) == Some(&p) {
            return false;
        }
        self.procs.insert(p.key, p);
        self.bump()
    }

    pub fn remove_proc(&mut self, key: ProcKey) -> bool {
        let a = self.flagged.remove(&key);
        let b = self.acknowledged.remove(&key);
        if self.procs.remove(&key).is_some() || a || b { self.bump() } else { false }
    }

    pub fn set_budget(&mut self, budget: Option<BudgetUsage>) -> bool {
        if self.budget == budget {
            return false;
        }
        self.budget = budget;
        self.bump()
    }

    pub fn set_daemons(&mut self, mut daemons: Vec<DaemonInfo>) -> bool {
        daemons.sort_by(|a, b| a.name.cmp(&b.name));
        if self.daemons == daemons {
            return false;
        }
        self.daemons = daemons;
        self.bump()
    }

    pub fn upsert_daemon(&mut self, d: DaemonInfo) -> bool {
        match self.daemons.iter_mut().find(|x| x.name == d.name) {
            Some(x) if *x == d => return false,
            Some(x) => *x = d,
            None => {
                self.daemons.push(d);
                self.daemons.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }
        self.bump()
    }

    pub fn set_ui_builds(&mut self, mut builds: Vec<UiBuild>) -> bool {
        sort_builds(&mut builds);
        if self.ui_builds == builds {
            return false;
        }
        self.ui_builds = builds;
        self.bump()
    }

    /// Insert or replace a build. Only one build is `current` / `previous`.
    pub fn upsert_ui_build(&mut self, b: UiBuild) -> bool {
        if self.ui_builds.contains(&b) {
            return false;
        }
        for x in self.ui_builds.iter_mut().filter(|x| x.id != b.id) {
            if b.current {
                x.current = false;
            }
            if b.previous {
                x.previous = false;
            }
        }
        match self.ui_builds.iter_mut().find(|x| x.id == b.id) {
            Some(x) => *x = b,
            None => self.ui_builds.push(b),
        }
        sort_builds(&mut self.ui_builds);
        self.bump()
    }

    /// Mark a process as needing the human (`SzEvent::NeedsAttention`).
    pub fn flag(&mut self, p: ProcInfo) -> bool {
        let key = p.key;
        let mut changed = self.upsert_proc(p);
        if self.procs.contains_key(&key) {
            changed |= self.flagged.insert(key);
            changed |= self.acknowledged.remove(&key);
        }
        if changed { self.bump() } else { false }
    }

    /// The human acknowledged `key` (or extended it): drop it from the attention list.
    pub fn acknowledge(&mut self, key: ProcKey) -> bool {
        let a = self.flagged.remove(&key);
        let b = self.procs.contains_key(&key) && self.acknowledged.insert(key);
        if a || b { self.bump() } else { false }
    }

    /// The deadline of `key` was pushed out: no longer flagged (an unbounded
    /// process that stays unbounded is still listed).
    pub fn clear_flag(&mut self, key: ProcKey) -> bool {
        if self.flagged.remove(&key) { self.bump() } else { false }
    }

    pub fn dismiss_build(&mut self, id: &str) -> bool {
        if self.dismissed_builds.insert(id.to_string()) { self.bump() } else { false }
    }

    pub fn clear_rollback(&mut self) -> bool {
        if self.rollback.take().is_some() { self.bump() } else { false }
    }

    /// Apply a sub-zero event. Returns whether anything changed.
    pub fn apply(&mut self, ev: &SzEvent) -> bool {
        match ev {
            SzEvent::ProcStarted(p) | SzEvent::ProcUpdated(p) => self.upsert_proc(p.clone()),
            SzEvent::ProcExited { key, .. } => self.remove_proc(*key),
            SzEvent::Enforced { key, owner, action, reason } => {
                self.enforcements.push_back(EnforcementNotice {
                    key: *key,
                    owner: owner.clone(),
                    action: action.clone(),
                    reason: reason.clone(),
                    at_ms: now_ms(),
                });
                while self.enforcements.len() > MAX_ENFORCEMENTS {
                    self.enforcements.pop_front();
                }
                if matches!(action, EnforceAction::Reaped) {
                    self.remove_proc(*key);
                }
                self.bump()
            }
            SzEvent::NeedsAttention(p) => self.flag(p.clone()),
            SzEvent::BudgetUpdated(b) => self.set_budget(Some(b.clone())),
            SzEvent::DaemonChanged(d) => self.upsert_daemon(d.clone()),
            SzEvent::UiBuildChanged(b) => self.upsert_ui_build(b.clone()),
            SzEvent::UiRolledBack { from, to, reason } => {
                self.rollback = Some(RollbackNotice { from: from.clone(), to: to.clone(), reason: reason.clone(), at_ms: now_ms() });
                for b in self.ui_builds.iter_mut() {
                    b.current = b.id == *to;
                    b.previous = false;
                }
                self.bump()
            }
            // C3: schedules are not in the slice yet.
            SzEvent::ScheduleChanged(_) | SzEvent::ScheduleRemoved { .. } | SzEvent::ScheduleFired(_) => false,
        }
    }

    // ── queries ──

    pub fn proc(&self, key: ProcKey) -> Option<&ProcInfo> { self.procs.get(&key) }

    /// Why `p` needs the human, if it does: overdue, unbounded or flagged
    /// by sub-zero, and not acknowledged.
    pub fn attention_reason(&self, p: &ProcInfo) -> Option<AttentionReason> {
        if self.acknowledged.contains(&p.key) || matches!(p.state, ProcState::Terminating | ProcState::Exited { .. }) {
            return None;
        }
        if p.state == ProcState::Overdue {
            Some(AttentionReason::Overdue)
        } else if p.lifetime == LifetimeKind::Unbounded {
            Some(AttentionReason::Unbounded)
        } else if self.flagged.contains(&p.key) {
            Some(AttentionReason::Flagged)
        } else {
            None
        }
    }

    pub fn needs_attention(&self, p: &ProcInfo) -> bool { self.attention_reason(p).is_some() }

    /// The "Needs you" list: overdue first, then oldest first.
    pub fn attention(&self) -> Vec<&ProcInfo> {
        let mut v: Vec<&ProcInfo> = self.procs.values().filter(|p| self.needs_attention(p)).collect();
        v.sort_by_key(|p| (p.state != ProcState::Overdue, p.started_ms, p.key));
        v
    }

    /// Processes grouped by owner: agents, daemons, UI, CLI, others, sub-zero;
    /// within a group oldest first.
    pub fn by_owner(&self) -> Vec<(ProcOwner, Vec<&ProcInfo>)> {
        let mut groups: Vec<(ProcOwner, Vec<&ProcInfo>)> = Vec::new();
        for p in self.procs.values() {
            match groups.iter_mut().find(|(o, _)| *o == p.owner) {
                Some((_, v)) => v.push(p),
                None => groups.push((p.owner.clone(), vec![p])),
            }
        }
        for (_, v) in groups.iter_mut() {
            v.sort_by_key(|p| (p.started_ms, p.key));
        }
        groups.sort_by(|(a, av), (b, bv)| {
            owner_rank(a).cmp(&owner_rank(b)).then(av[0].started_ms.cmp(&bv[0].started_ms)).then(a.tag().cmp(&b.tag()))
        });
        groups
    }

    pub fn daemon(&self, name: &str) -> Option<&DaemonInfo> { self.daemons.iter().find(|d| d.name == name) }

    pub fn current_build(&self) -> Option<&UiBuild> { self.ui_builds.iter().find(|b| b.current) }

    pub fn previous_build(&self) -> Option<&UiBuild> { self.ui_builds.iter().find(|b| b.previous) }

    /// The newest staged, never-run build that was not dismissed: the
    /// "Apply new UI" card shows it.
    pub fn candidate_build(&self) -> Option<&UiBuild> {
        self.ui_builds
            .iter()
            .find(|b| b.status == UiBuildStatus::Candidate && !b.current && !self.dismissed_builds.contains(&b.id))
    }

    /// Total CPU (cores) and memory (bytes) used: the budget's totals when
    /// known, else summed over the live processes.
    pub fn usage(&self) -> (f32, u64) {
        match &self.budget {
            Some(b) => (b.cpu_cores, b.mem_bytes),
            None => self.procs.values().fold((0.0, 0), |(c, m), p| (c + p.cpu_cores, m + p.mem_bytes)),
        }
    }
}

fn owner_rank(o: &ProcOwner) -> u8 {
    match o {
        ProcOwner::Agent(_) => 0,
        ProcOwner::Daemon(_) => 1,
        ProcOwner::Ui => 2,
        ProcOwner::Cli => 3,
        ProcOwner::Other(_) => 4,
        ProcOwner::SubZero => 5,
    }
}

fn sort_builds(list: &mut [UiBuild]) {
    list.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then(b.id.cmp(&a.id)));
}
