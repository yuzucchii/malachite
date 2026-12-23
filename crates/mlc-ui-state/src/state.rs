//! [`StoreState`]: the gpui-free view-model and event reducer behind
//! [`crate::AppStore`]. Everything here is plain data so it can be unit tested.

use crate::prefs::UiPrefs;
use crate::source::ConnectionState;
use mlc_protocol::subzero::{
    BudgetUsage, DaemonInfo, EnforceAction, LifetimeKind, ProcInfo, ProcKey, ProcOwner, ProcState, ReleaseInfo, SzEvent,
    UiBuild, UiBuildStatus,
};
use mlc_protocol::build::caps;
use mlc_protocol::timeline::{self, Segment};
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
/// Most messages asked for when a room is loaded again (reconnect, lag), so what was scrolled to stays.
const MAX_RELOAD: u32 = 500;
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

/// Messages of one room (lazily loaded), in the order of [`Message::place`]: the newest *posted* last. What is drawn, and
/// where a running turn stands, is [`StoreState::segments`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoomHistory {
    pub messages: Vec<Message>,
    pub load: LoadState,
    /// Where the loaded history begins (`mlc_protocol::RoomPage::floor`), for `timeline::project` and as the cursor of the
    /// next older page. Turns that began before it are in `messages` when they reach into it. 0: the room is loaded from
    /// its beginning, or by an mlcd without `live-turn.v1`.
    pub floor: u64,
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
    /// The [`StoreState::revision`] of the last change that can give other [`StoreState::segments`]: a message came, went,
    /// moved, was cut or finished, a part was added. Text that only grows moves `revision` but not this.
    pub layout: u64,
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
    Cut { keep: usize, cut: Cut },
    /// `Event::MessageDeleted`: the in-flight snapshot may still contain it.
    Removed,
}

impl RoomHistory {
    /// Whether `id` may be inaccurate until it is refetched (see [`Followup::RefetchMessage`]).
    pub fn is_stale(&self, id: MessageId) -> bool { self.stale.contains(&id) }

    fn upsert(&mut self, mut msg: Message) {
        if let Some(i) = self.messages.iter().rposition(|m| m.id == msg.id) {
            let known = &mut self.messages[i];
            msg.place.merge(&known.place);
            if msg.place.seq == known.place.seq {
                *known = msg;
                return;
            }
            // Its place in the room is known now (an answer was faster than the event).
            self.messages.remove(i);
        }
        self.messages.insert(timeline::slot(&self.messages, &msg), msg);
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
fn strip_reasoning(m: &mut Message) -> bool { m.status != MessageStatus::Streaming && m.drop_reasoning() }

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

/// Management requests a daemon may not implement yet (see [`StoreState::can`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ManageAction {
    RenameThread,
    DeleteThread,
    DeleteMessage,
    ClearRoom,
    UpdateAgent,
    RemoveAgent,
    ForkRoom,
    ListFiles,
    ReadFile,
    Outline,
    /// Came one protocol change after the ten above.
    SetChannelIcon,
}

impl ManageAction {
    /// Every action. The first ten requests came in one protocol change, so an
    /// mlcd that lacks one lacks them all (and `SetChannelIcon`, which came
    /// later). An mlcd with the ten can still lack `SetChannelIcon`: that one
    /// is learned when the first attempt is refused.
    pub const ALL: [ManageAction; 11] = [
        ManageAction::RenameThread,
        ManageAction::DeleteThread,
        ManageAction::DeleteMessage,
        ManageAction::ClearRoom,
        ManageAction::UpdateAgent,
        ManageAction::RemoveAgent,
        ManageAction::ForkRoom,
        ManageAction::ListFiles,
        ManageAction::ReadFile,
        ManageAction::Outline,
        ManageAction::SetChannelIcon,
    ];

    /// The action a request performs, if it is one of these.
    pub fn of(request: &Request) -> Option<ManageAction> {
        Some(match request {
            Request::RenameThread { .. } => ManageAction::RenameThread,
            Request::DeleteThread { .. } => ManageAction::DeleteThread,
            Request::DeleteMessage { .. } => ManageAction::DeleteMessage,
            Request::ClearRoom { .. } => ManageAction::ClearRoom,
            Request::UpdateAgent { .. } => ManageAction::UpdateAgent,
            Request::RemoveAgent { .. } => ManageAction::RemoveAgent,
            Request::ForkRoom { .. } => ManageAction::ForkRoom,
            Request::ListFiles { .. } => ManageAction::ListFiles,
            Request::ReadFile { .. } => ManageAction::ReadFile,
            Request::Outline { .. } => ManageAction::Outline,
            Request::SetChannelIcon { .. } => ManageAction::SetChannelIcon,
            _ => return None,
        })
    }
}

/// Whether `error` only says that there was no connection to mlcd (`mlc_client::ClientError` and `daemon.rs`).
fn is_connection_error(error: &str) -> bool {
    ["connection closed", "connection lost", "connection to mlcd lost", "not connected to mlcd", "cannot connect to mlcd"].iter().any(|m| error.contains(m))
}

/// Plain view-model state. All mutation goes through methods so the reducer
/// logic is testable without gpui.
#[derive(Clone, Debug, Default)]
pub struct StoreState {
    /// Leave out mlcd's echo provider (`custom:mock`): it is for tests, and nobody can work with it.
    pub(crate) hide_mock: bool,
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
    /// Merges that wait, per category, oldest first. Agents and the terminal settle them (`mlc merge`): the app only
    /// names the command in the room they concern.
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
    /// UI preferences (change them through the `AppStore` setters); part of
    /// the navigation metadata.
    pub prefs: UiPrefs,
    /// What the connected mlcd said it is (its `Hello` answer); `None` for an mlcd that predates the handshake
    /// or before the first connection. Set by the store on every (re)connect
    /// ([`StoreState::learn_daemon_build`]); see `compat.rs`.
    pub daemon_build: Option<BuildInfo>,
    /// The identity of this app when the app set one ([`StoreState::set_self_build`]); see [`StoreState::self_build`].
    pub(crate) self_build: Option<BuildInfo>,
    /// The update service's status (`Event::UpdateChanged` and the `update_*` actions); see `updates.rs`.
    pub update: UpdateStatus,
    /// How many `UpdateChanged` events were applied (see `updates.rs`).
    pub(crate) update_events: u64,
    /// Providers, their keys and the catalog (see `providers.rs`).
    pub providers: crate::providers::ProvidersState,
    /// Workflows: phases of focused agents (see `workflows.rs`).
    pub workflows: crate::workflows::WorkflowsState,
    /// The owner's Pragma settings (see `pragma.rs`).
    pub pragma: crate::pragma::PragmaState,
    /// Disk space of the data folder, once a page asked for it (see `storage.rs`).
    pub storage: crate::storage::StorageState,
    /// Skills shelves and plan / question / grant cards (see `skills.rs`).
    pub skills: crate::skills::SkillsState,
    /// Usage meters, caps and the pause setting (see `usage.rs`); holds and spend ride on the agents' `meta`.
    pub usage: crate::usage::UsageState,
    /// Every project's image feed and the owner's verdicts (see `media_feed.rs`).
    pub(crate) media: crate::media_feed::MediaFeed,
    /// Goals, nudges and watches, and what they did (see `autonomy.rs`, docs/specs/autonomy.md §3.7).
    pub autonomy: crate::autonomy::AutonomyState,
    /// Requests the source answered as not implemented (see [`Self::can`]); only consulted for an mlcd that
    /// sent no `BuildInfo`.
    unsupported: HashSet<ManageAction>,
    /// Bumped on every transition into `Connected`: a capability probe answer
    /// from an older connection is ignored.
    connection_epoch: u64,
    /// Index of each category in `categories`.
    category_slots: HashMap<CategoryId, usize>,
    /// Category and index in `channels[category]` of each channel.
    channel_slots: HashMap<ChannelId, (CategoryId, usize)>,
    /// Names of removed agents, so their messages keep an author name.
    former_authors: HashMap<AgentId, (CategoryId, String)>,
}

impl StoreState {
    pub fn new() -> Self { Self::default() }

    pub(crate) fn touch(&mut self) { self.revision = self.revision.wrapping_add(1); }

    /// A navigation-metadata change (see [`StoreState::meta_revision`]).
    pub(crate) fn touch_meta(&mut self) {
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

    /// Like [`Self::touch_room`] for a change of what is drawn where (see [`RoomHistory::layout`]).
    fn touch_layout(&mut self, room: Room) {
        self.touch_room(room);
        let rev = self.revision;
        if let Some(h) = self.rooms.get_mut(&room) {
            h.layout = rev;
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
        if became {
            // The daemon may have been upgraded meanwhile: ask again.
            self.unsupported.clear();
            self.connection_epoch = self.connection_epoch.wrapping_add(1);
            // What failed because the connection was down is over: the bar must not stay red beside a green dot.
            if self.last_error.as_deref().is_some_and(is_connection_error) {
                self.last_error = None;
            }
        }
        became
    }

    // ───────────────────────────── capabilities ─────────────────────────────

    /// Whether the source implements `action`. An mlcd that reported its
    /// [`BuildInfo`] is believed: the action is available iff it provides the
    /// capability ([`ManageAction::capability`]). For an mlcd that sent none this is
    /// true until the store's probe on connect finds an mlcd older than the
    /// management requests (then all of them turn false), or until a request of
    /// that kind is answered "not available yet" / "unsupported request".
    /// Reset on reconnect. Menus use it to disable the entry.
    pub fn can(&self, action: ManageAction) -> bool {
        match &self.daemon_build {
            Some(build) => build.provides(action.capability()),
            None => !self.unsupported.contains(&action),
        }
    }

    /// Whether the connected mlcd keeps running turns below newer messages (`live-turn.v1`): history then comes as
    /// `Request::RoomPage`.
    pub fn live_turns(&self) -> bool { self.daemon_build.as_ref().is_some_and(|b| b.provides(caps::LIVE_TURN_V1)) }

    /// Record that the source does not implement `action`. Returns whether that is news.
    pub(crate) fn mark_unsupported(&mut self, action: ManageAction) -> bool {
        let new = self.unsupported.insert(action);
        if new {
            self.touch_meta();
        }
        new
    }

    /// Record that the source implements none of the [`ManageAction`]s, with
    /// one revision bump. Returns whether that is news.
    pub(crate) fn mark_all_unsupported(&mut self) -> bool {
        let before = self.unsupported.len();
        self.unsupported.extend(ManageAction::ALL);
        let new = self.unsupported.len() != before;
        if new {
            self.touch_meta();
        }
        new
    }

    /// Which connection this is: changes on every transition into `Connected`.
    pub(crate) fn connection_epoch(&self) -> u64 { self.connection_epoch }

    // ───────────────────────────── preferences ─────────────────────────────

    /// Change the UI preferences; bumps the metadata revision when they changed.
    pub fn update_prefs(&mut self, f: impl FnOnce(&mut UiPrefs)) -> bool {
        let before = self.prefs.clone();
        f(&mut self.prefs);
        let changed = self.prefs != before;
        if changed {
            self.touch_meta();
        }
        changed
    }

    /// Forget the per-agent preferences of a removed agent.
    pub(crate) fn prefs_forget_agent(&mut self, id: AgentId) -> bool { self.update_prefs(|p| p.forget_agent(id)) }

    /// The account `agent` runs on (see [`UiPrefs::account_for`]).
    pub fn account_for(&self, agent: &AgentInfo) -> Option<&crate::prefs::ModelAccount> { self.prefs.account_for(agent) }

    // ───────────────────────────── bulk loads ─────────────────────────────

    pub fn set_categories(&mut self, mut cats: Vec<Category>) {
        cats.sort_by_key(|c| (c.position, c.created_ms));
        let previous = std::mem::replace(&mut self.categories, cats);
        self.index_categories();
        // Drop data of categories that no longer exist.
        let gone: HashSet<CategoryId> =
            previous.iter().map(|c| c.id).chain(self.channels.keys().copied()).filter(|id| !self.category_slots.contains_key(id)).collect();
        for id in gone {
            self.remove_category_data(id);
        }
        if self.selected_category.is_none_or(|c| !self.category_slots.contains_key(&c)) {
            self.selected_category = self.categories.first().map(|c| c.id);
        }
        self.touch_meta();
    }

    /// Replace the channels of `category`. A channel listed here that another
    /// category still holds moved: it is unlinked there, its rooms are kept.
    pub fn set_channels(&mut self, category: CategoryId, mut chans: Vec<Channel>) {
        sort_channels(&mut chans);
        let mut keep = HashSet::with_capacity(chans.len());
        chans.retain(|ch| ch.category == category && keep.insert(ch.id));
        if let Some(old) = self.channels.remove(&category) {
            for ch in old {
                self.channel_slots.remove(&ch.id);
                if !keep.contains(&ch.id) {
                    self.drop_channel_rooms(ch.id);
                }
            }
        }
        for ch in &chans {
            // A destination snapshot can precede the source snapshot of a move.
            self.detach_channel(ch.id, Some(category));
        }
        self.channels.insert(category, chans);
        self.index_channels(category);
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

    /// Whether `provider` is the echo provider and is left out.
    pub(crate) fn hides(&self, provider: &ProviderId) -> bool { self.hide_mock && matches!(provider, ProviderId::Custom(name) if name == "mock") }

    pub fn set_auth(&mut self, mut auth: Vec<AuthStatus>) {
        auth.retain(|a| !self.hides(&a.provider));
        if self.auth != auth {
            self.auth = auth;
            self.touch_meta();
        }
    }

    pub fn set_models(&mut self, mut models: Vec<ModelInfo>) {
        models.retain(|m| !self.hides(&m.provider));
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

    fn index_categories(&mut self) {
        self.category_slots.clear();
        self.category_slots.extend(self.categories.iter().enumerate().map(|(i, c)| (c.id, i)));
    }

    fn index_channels(&mut self, category: CategoryId) {
        let Some(list) = self.channels.get(&category) else { return };
        for (i, ch) in list.iter().enumerate() {
            self.channel_slots.insert(ch.id, (category, i));
        }
    }

    /// The (category, index) of a channel, verified against the lists (they
    /// are public fields, so a slot is trusted only when it still matches).
    fn channel_slot(&self, id: ChannelId) -> Option<(CategoryId, usize)> {
        if let Some(&(category, i)) = self.channel_slots.get(&id)
            && self.channels.get(&category).and_then(|l| l.get(i)).is_some_and(|c| c.id == id)
        {
            return Some((category, i));
        }
        self.channels.iter().find_map(|(category, list)| list.iter().position(|c| c.id == id).map(|i| (*category, i)))
    }

    /// Unlink a channel from its category's ordered list without dropping its
    /// rooms (a move). The selection follows the room to `destination`.
    fn detach_channel(&mut self, id: ChannelId, destination: Option<CategoryId>) {
        let slot = self.channel_slot(id);
        self.channel_slots.remove(&id);
        let Some((category, i)) = slot else { return };
        if destination.is_some() && self.selected_room.is_some_and(|room| room.channel == id) {
            self.selected_category = destination;
        }
        if let Some(list) = self.channels.get_mut(&category) {
            list.remove(i);
            self.index_channels(category);
        }
    }

    /// Index of a category in `categories`, verified like [`Self::channel_slot`].
    fn category_slot(&self, id: CategoryId) -> Option<usize> {
        match self.category_slots.get(&id) {
            Some(&i) if self.categories.get(i).is_some_and(|c| c.id == id) => Some(i),
            _ => self.categories.iter().position(|c| c.id == id),
        }
    }

    pub fn upsert_category(&mut self, cat: Category) {
        match self.category_slot(cat.id) {
            Some(i) => self.categories[i] = cat,
            None => {
                if self.selected_category.is_none() {
                    self.selected_category = Some(cat.id);
                }
                self.channels.entry(cat.id).or_default();
                self.categories.push(cat);
            }
        }
        self.categories.sort_by_key(|c| (c.position, c.created_ms));
        self.index_categories();
        self.touch_meta();
    }

    /// Insert or replace a channel; a channel whose category changed moves
    /// (its rooms, history and selection are kept).
    pub fn upsert_channel(&mut self, ch: Channel) {
        let category = ch.category;
        let slot = match self.channel_slot(ch.id) {
            Some((old, i)) if old == category => Some(i),
            Some(_) => {
                self.detach_channel(ch.id, Some(category));
                None
            }
            None => None,
        };
        let list = self.channels.entry(category).or_default();
        match slot {
            Some(i) => list[i] = ch,
            None => list.push(ch),
        }
        sort_channels(list);
        self.index_channels(category);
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
            self.touch_layout(room);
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
        self.former_authors.retain(|_, (category, _)| *category != id);
        if let Some(chans) = self.channels.remove(&id) {
            for c in chans {
                self.channel_slots.remove(&c.id);
                self.drop_channel_rooms(c.id);
            }
        }
        if let Some(i) = self.category_slot(id) {
            self.categories.remove(i);
            self.index_categories();
        }
        self.agents.retain(|_, a| a.category != id);
        self.permissions.retain(|_, p| p.category != id);
        self.commits.remove(&id);
        self.merges.remove(&id);
        self.index_stats.remove(&id);
        // Rooms of channels that moved to another category stay.
        let channel_slots = &self.channel_slots;
        self.rooms.retain(|room, h| channel_slots.contains_key(&room.channel) || h.messages.first().is_none_or(|m| m.category != id));
        if self.selected_category == Some(id) {
            self.selected_category = self.categories.first().map(|c| c.id);
        }
    }

    fn remove_channel_data(&mut self, id: ChannelId) {
        self.detach_channel(id, None);
        self.drop_channel_rooms(id);
    }

    /// Everything of a channel but its entry in the channel lists.
    fn drop_channel_rooms(&mut self, id: ChannelId) {
        self.threads.remove(&id);
        self.rooms.retain(|r, _| r.channel != id);
        self.room_meta.retain(|r, _| r.channel != id);
        self.unread.retain(|r, _| r.channel != id);
        self.drop_agents_where(|a| a.room.channel == id);
        if self.selected_room.is_some_and(|r| r.channel == id) {
            self.selected_room = None;
        }
    }

    /// Drop the agents matching `gone` (their room went away with them) and
    /// their pending permissions. Returns whether any was dropped.
    fn drop_agents_where(&mut self, gone: impl Fn(&AgentInfo) -> bool) -> bool {
        let ids: Vec<AgentId> = self.agents.values().filter(|a| gone(a)).map(|a| a.id).collect();
        for id in &ids {
            self.agents.remove(id);
        }
        if !ids.is_empty() {
            self.permissions.retain(|_, p| !ids.contains(&p.agent));
        }
        !ids.is_empty()
    }

    /// Every message of `room` is gone (`Event::RoomCleared`): its history
    /// becomes an empty loaded page (an in-flight first page or older page is
    /// dropped when it lands), the unread count and the preview go; the last
    /// activity time stays.
    pub(crate) fn clear_room(&mut self, room: Room) {
        let mut meta = self.unread.remove(&room).is_some();
        if let Some(m) = self.room_meta.get_mut(&room) {
            meta |= m.preview.take().is_some();
        }
        if let Some(h) = self.rooms.get_mut(&room) {
            *h = RoomHistory { load: LoadState::Loaded, ..Default::default() };
            self.touch_layout(room);
        }
        if meta {
            self.touch_meta();
        }
    }

    /// A forum post is gone (`Event::ThreadDeleted`): its entry, history,
    /// metadata, unread count and agents are dropped and it is deselected.
    /// Returns whether it was the selected room.
    pub(crate) fn remove_post(&mut self, room: Room) -> bool {
        let Some(thread) = room.thread else { return false };
        let mut changed = false;
        if let Some(list) = self.threads.get_mut(&room.channel) {
            let n = list.len();
            list.retain(|t| t.id != thread);
            changed |= list.len() != n;
        }
        changed |= self.rooms.remove(&room).is_some();
        changed |= self.room_meta.remove(&room).is_some();
        changed |= self.unread.remove(&room).is_some();
        changed |= self.drop_agents_where(|a| a.room == room);
        let selected = self.selected_room == Some(room);
        if selected {
            self.selected_room = None;
            changed = true;
        }
        if changed {
            self.touch_meta();
        }
        selected
    }

    /// One message is gone (`Event::MessageDeleted`). It also leaves the
    /// unread count when it was one of the unread replies, and the preview
    /// is recomputed when the loaded history held it (an evicted room keeps
    /// its preview until the room is loaded again).
    pub(crate) fn remove_message(&mut self, room: Room, id: MessageId) {
        let Some(h) = self.rooms.get_mut(&room) else { return };
        let mut meta = false;
        if let Some(count) = self.unread.get_mut(&room)
            && h.messages.iter().rev().filter(|m| m.author != Author::Human).take(*count as usize).any(|m| m.id == id)
        {
            *count -= 1;
            if *count == 0 {
                self.unread.remove(&room);
            }
            meta = true;
        }
        let n = h.messages.len();
        h.messages.retain(|m| m.id != id);
        let held = h.messages.len() != n;
        let mut changed = held | h.stale.remove(&id);
        let pending = h.pending.len();
        h.pending.retain(|(mid, _)| *mid != id);
        changed |= h.pending.len() != pending;
        if h.load == LoadState::Loading && h.pending.len() < MAX_PENDING_PER_ROOM {
            // The page in flight may still contain it.
            h.pending.push((id, PendingOp::Removed));
        }
        if held {
            let preview = h.messages.iter().rev().find_map(preview_of);
            let m = self.room_meta.entry(room).or_default();
            if m.preview != preview {
                m.preview = preview;
                meta = true;
            }
        }
        if changed {
            self.touch_layout(room);
        }
        if meta {
            self.touch_meta();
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
        let has_more = page.len() as u32 >= limit && limit > 0;
        self.land_newest(room, page, has_more, 0)
    }

    /// [`Self::finish_history_load`] for a `RoomPage`: the turns that reach into it (running ones above all) are kept too.
    pub fn finish_page_load(&mut self, room: Room, page: RoomPage) -> Vec<MessageId> {
        let (has_more, floor) = (page.has_more, page.floor());
        self.land_newest(room, page.into_messages(), has_more, floor)
    }

    fn land_newest(&mut self, room: Room, page: Vec<Message>, has_more: bool, floor: u64) -> Vec<MessageId> {
        let h = self.rooms.entry(room).or_default();
        let live = std::mem::take(&mut h.messages);
        (h.has_more, h.floor) = (has_more, floor);
        let last = page.last().map(|m| (m.place.seq, m.created_ms));
        let newer = |m: &Message| match last {
            None => true,
            Some((seq, ms)) if seq == 0 || m.place.seq == 0 => m.created_ms >= ms,
            Some((seq, _)) => m.place.seq > seq,
        };
        h.messages = page;
        for mut m in live {
            match h.find_mut(m.id) {
                Some(existing) => {
                    if prefer_live(&m, existing) {
                        std::mem::swap(existing, &mut m);
                    }
                    // A cut may have reached only one of the two copies.
                    if existing.status == m.status {
                        existing.place.merge(&m.place);
                    }
                }
                // Arrived after the snapshot: keep. Older ones outside the page are dropped
                // (the server is authoritative; older pages load on demand).
                None if newer(&m) => h.upsert(m),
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
        self.touch_layout(room);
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
            let news = h.find_mut(m.id).is_some_and(|local| {
                m.place.merge(&local.place);
                *local != m
            });
            if news {
                h.upsert(m);
                changed = true;
            }
        }
        if changed {
            self.touch_layout(room);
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
    pub fn begin_load_older(&mut self, room: Room) -> Option<MessageId> { self.begin_older(room, |h| h.messages.first().map(|m| m.id)) }

    /// [`Self::begin_load_older`] for `Request::RoomPage`: the cursor is the floor. `None` too when the room was not
    /// loaded by pages.
    pub fn begin_load_older_page(&mut self, room: Room) -> Option<u64> { self.begin_older(room, |h| (h.floor > 0).then_some(h.floor)) }

    fn begin_older<T>(&mut self, room: Room, cursor: impl FnOnce(&RoomHistory) -> Option<T>) -> Option<T> {
        let h = self.rooms.get_mut(&room)?;
        if h.load != LoadState::Loaded || !h.has_more || h.loading_older {
            return None;
        }
        let cursor = cursor(h)?;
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
        self.touch_layout(room);
        n
    }

    /// The page before `floor` ([`Self::begin_load_older_page`]) came. Turns that began in it may be loaded already (they
    /// reached into a newer page): each message is kept once. Returns how many new messages were added.
    pub fn finish_load_older_page(&mut self, room: Room, floor: u64, page: RoomPage) -> usize {
        let Some(h) = self.rooms.get_mut(&room) else { return 0 };
        if h.floor != floor {
            // The room was loaded again meanwhile: another request covers it.
            return 0;
        }
        h.loading_older = false;
        (h.has_more, h.floor) = (page.has_more, page.floor());
        let mut added = 0;
        for mut m in page.into_messages() {
            if h.messages.iter().any(|x| x.id == m.id) {
                continue;
            }
            strip_reasoning(&mut m);
            if m.status == MessageStatus::Streaming {
                h.stale.insert(m.id);
            }
            h.messages.insert(timeline::slot(&h.messages, &m), m);
            added += 1;
        }
        self.touch_layout(room);
        added
    }

    /// How many messages to ask for when `room` is loaded (again): as many as it shows and a page more, so a reconnect
    /// does not take away what was scrolled to.
    pub(crate) fn reload_limit(&self, room: Room) -> u32 {
        let n = self.messages(room).len() as u32;
        if n > HISTORY_PAGE { (n + HISTORY_PAGE).min(MAX_RELOAD) } else { HISTORY_PAGE }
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
        // Images of every room, shown or not (`media_feed.rs`).
        if self.media.observe(ev) {
            self.touch();
        }
        match ev {
            Event::CategoryUpserted(c) => self.upsert_category(c.clone()),
            Event::CategoryDeleted { id } => {
                self.remove_category_data(*id);
                self.touch_meta();
            }
            Event::ChannelUpserted(c) => self.upsert_channel(c.clone()),
            Event::ChannelDeleted { id, category } => {
                // A late deletion from a previous owner must not remove a moved channel.
                if self.channel_slot(*id).is_none_or(|(owner, _)| owner == *category) {
                    self.remove_channel_data(*id);
                    self.touch_meta();
                }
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
                    let parts = m.parts.len();
                    m.apply(delta);
                    // Growing text moves nothing, except where a cut still waits for a break in it.
                    let moves = m.parts.len() != parts
                        || match delta {
                            PartDelta::Text { index, .. } => m.place.cuts.iter().any(|c| c.part == *index),
                            PartDelta::Reasoning { .. } => false,
                            PartDelta::Push { .. } | PartDelta::Replace { .. } => true,
                        };
                    if moves {
                        self.touch_layout(*room);
                    } else {
                        self.touch_room(*room);
                    }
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
                    self.touch_layout(*room);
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
            Event::MessageCut { id, room, keep, cut, .. } => {
                let Some(h) = self.rooms.get_mut(room) else { return Followup::None };
                if let Some(m) = h.find_mut(*id) {
                    // A turn only ever moves down: a cut the page already had is no news.
                    if cut.at > m.place.last() {
                        let missed = *keep > m.place.cuts.len();
                        m.place.apply_cut(*keep, cut);
                        if missed {
                            h.stale.insert(*id);
                        }
                        self.touch_layout(*room);
                    }
                } else if h.load == LoadState::Loading && h.pending.len() < MAX_PENDING_PER_ROOM {
                    h.pending.push((*id, PendingOp::Cut { keep: *keep, cut: cut.clone() }));
                }
            }
            Event::AgentUpserted(a) => self.upsert_agent(a.clone()),
            Event::AgentRemoved { id, .. } => {
                let mut changed = false;
                if let Some(a) = self.agents.remove(id) {
                    // Its messages stay: keep a name for them.
                    self.former_authors.insert(*id, (a.category, a.spec.name));
                    changed = true;
                }
                let n = self.permissions.len();
                self.permissions.retain(|_, p| p.agent != *id);
                changed |= self.permissions.len() != n;
                changed |= self.prefs_forget_agent(*id);
                changed |= self.forget_agent_skills(*id);
                if changed {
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
            Event::AuthChanged(s) if self.hides(&s.provider) => {}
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
            Event::StorageChanged(status) => {
                self.storage.events = self.storage.events.wrapping_add(1);
                self.set_storage(status.clone());
            }
            // Who shows it asks for it (`AppStore::handle_source_events`).
            Event::SettingChanged { .. } => {}
            Event::UpdateChanged(status) => {
                self.update_events = self.update_events.wrapping_add(1);
                self.set_update(status.clone());
            }
            Event::ProviderChanged(p) => {
                self.upsert_provider(p.clone());
            }
            Event::CatalogChanged(c) => {
                self.set_catalog(c.clone());
            }
            Event::WorkflowChanged(w) => {
                self.upsert_workflow(w.clone());
            }

            // ── merges that wait ──
            Event::MergePending { category, merge } | Event::MergeResolved { category, merge, .. } => {
                self.upsert_merge(*category, merge.clone())
            }
            Event::MergeFinished { category, merge, .. } => self.remove_merge(*category, merge),
            // ── room management ──
            Event::ThreadDeleted { id, forum, .. } => {
                self.remove_post(Room::thread(*forum, *id));
            }
            Event::MessageDeleted { id, room, .. } => self.remove_message(*room, *id),
            Event::RoomCleared { room, .. } => self.clear_room(*room),
            Event::SkillsChanged { agent, skills, .. } => {
                self.set_shelf(*agent, skills.clone());
            }
            Event::DecisionChanged(d) => {
                self.upsert_decision(d.clone());
            }
            Event::UsageChanged(report) => {
                self.apply_usage_report(report.clone());
            }
            // Watches (docs/specs/autonomy.md §2.2; `autonomy.rs`).
            Event::WatchChanged(w) => {
                self.apply_watch(w.clone());
            }
            Event::WatchRemoved { id, .. } => {
                self.remove_watch(*id);
            }
            Event::WatchFired { id, what, .. } => self.note_watch_fired(*id, what, now_ms()),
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

    // ───────────────────────────── merges that wait ─────────────────────────────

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

    /// Waiting merges that concern a room: those involving the branch of the room's agent.
    pub fn merges_for_room(&self, room: Room) -> Vec<&PendingMerge> {
        let Some(agent) = self.agent_in_room(room) else { return Vec::new() };
        self.merges_of(agent.category).iter().filter(|m| m.involves(&agent.branch)).collect()
    }

    // ───────────────────────────── queries ─────────────────────────────

    pub fn category(&self, id: CategoryId) -> Option<&Category> { self.categories.get(self.category_slot(id)?) }

    pub fn channels_of(&self, category: CategoryId) -> &[Channel] { self.channels.get(&category).map(Vec::as_slice).unwrap_or(&[]) }

    pub fn channel(&self, id: ChannelId) -> Option<&Channel> {
        let (category, i) = self.channel_slot(id)?;
        self.channels.get(&category)?.get(i)
    }

    pub fn threads_of(&self, forum: ChannelId) -> &[ForumThread] { self.threads.get(&forum).map(Vec::as_slice).unwrap_or(&[]) }

    pub fn thread(&self, forum: ChannelId, id: ThreadId) -> Option<&ForumThread> { self.threads_of(forum).iter().find(|t| t.id == id) }

    pub fn history(&self, room: Room) -> Option<&RoomHistory> { self.rooms.get(&room) }

    pub fn messages(&self, room: Room) -> &[Message] { self.rooms.get(&room).map(|h| h.messages.as_slice()).unwrap_or(&[]) }

    /// The loaded part of `room` as it is drawn, top to bottom: finished turns where they were, running ones below them
    /// (`timeline::project`). Indices point into [`Self::messages`]. The result only changes when [`RoomHistory::layout`]
    /// does, so views keep it and compare that.
    pub fn segments(&self, room: Room) -> Vec<Segment> { self.rooms.get(&room).map(|h| timeline::project(&h.messages, h.floor)).unwrap_or_default() }

    pub fn message(&self, room: Room, id: MessageId) -> Option<&Message> { self.messages(room).iter().rev().find(|m| m.id == id) }

    pub fn category_of_room(&self, room: Room) -> Option<CategoryId> { self.channel_slot(room.channel).map(|(category, _)| category) }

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

    /// Something in a room waits for the owner: a permission its agents
    /// asked for, or a card (attention highlight). A merge never does.
    pub fn room_needs_attention(&self, room: Room) -> bool {
        self.permissions.values().any(|p| self.agents.get(&p.agent).is_some_and(|a| a.room == room))
            || self.skills_have_pending_in(room)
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

    /// The name of a removed agent (its messages stay), if it was seen.
    pub fn former_author(&self, id: AgentId) -> Option<&str> { self.former_authors.get(&id).map(|(_, name)| name.as_str()) }

    /// Display name for a message author (removed agents keep their name).
    pub fn author_name(&self, author: Author) -> String {
        match author {
            Author::Human => "You".into(),
            Author::System => "System".into(),
            Author::Agent(id) => self
                .agents
                .get(&id)
                .map(|a| a.spec.name.clone())
                .or_else(|| self.former_authors.get(&id).map(|(_, name)| name.clone()))
                .unwrap_or_else(|| "agent".into()),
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
        let mut by_msg: HashMap<MessageId, (Vec<PartDelta>, Option<MessageStatus>, Vec<(usize, Cut)>)> = HashMap::new();
        for (id, op) in pending {
            let e = by_msg.entry(id).or_insert_with(|| {
                order.push(id);
                Default::default()
            });
            match op {
                PendingOp::Delta(d) => e.0.push(d),
                PendingOp::Finished(st) => e.1 = Some(st),
                PendingOp::Cut { keep, cut } => e.2.push((keep, cut)),
                PendingOp::Removed => self.messages.retain(|m| m.id != id),
            }
        }
        let mut refetch = Vec::new();
        for id in order {
            let (deltas, finished, cuts) = by_msg.remove(&id).unwrap_or_default();
            // Outside the page (older): the message loads on demand with its final content.
            let Some(m) = self.find_mut(id) else { continue };
            // Finished before the snapshot: it already holds every delta.
            if m.status != MessageStatus::Streaming {
                continue;
            }
            for (keep, cut) in cuts {
                if cut.at > m.place.last() {
                    m.place.apply_cut(keep, &cut);
                }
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
    /// Installed releases, newest first (`updates.rs`).
    pub releases: Vec<ReleaseInfo>,
    /// The last release rollback (`SzEvent::ReleaseRolledBack`), shown until dismissed.
    pub release_rollback: Option<crate::updates::ReleaseRollbackNotice>,
    /// The last time a custom UI gave way to the shipped one (`SzEvent::UiFellBack`), shown until dismissed.
    pub ui_fallback: Option<crate::updates::UiFallbackNotice>,
    /// Daemons known to run from a replaced binary, learned from `SzEvent::DaemonStale` (the daemon list's own
    /// `stale` flag is the other source).
    pub stale_daemons: BTreeMap<String, crate::updates::StaleNotice>,
    /// Bumped on every change of this slice (finer than `StoreState::revision`).
    pub revision: u64,
}

impl SubzeroState {
    pub(crate) fn bump(&mut self) -> bool {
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
        // The list carries each daemon's `stale` flag: it supersedes what events said before.
        let cleared = !self.stale_daemons.is_empty();
        self.stale_daemons.clear();
        if self.daemons == daemons {
            return if cleared { self.bump() } else { false };
        }
        self.daemons = daemons;
        self.bump()
    }

    pub fn upsert_daemon(&mut self, d: DaemonInfo) -> bool {
        // A fresh report of this daemon (a restart clears `stale`) supersedes an earlier stale notice.
        let cleared = self.stale_daemons.remove(&d.name).is_some();
        let changed = self.upsert_daemon_info(d);
        if cleared && !changed { self.bump() } else { changed }
    }

    fn upsert_daemon_info(&mut self, d: DaemonInfo) -> bool {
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
            // Releases (docs/specs/updates.md §7, §10.2): `updates.rs`.
            SzEvent::UiFellBack { from, to, reason } => self.ui_fell_back(from, to, reason),
            SzEvent::ReleaseChanged(r) => self.upsert_release(r.clone()),
            SzEvent::ReleaseRolledBack { from, to, reason } => self.release_rolled_back(from, to, reason),
            SzEvent::DaemonStale { name, running_since_ms, binary_mtime_ms } => self.daemon_stale(name, *running_since_ms, *binary_mtime_ms),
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

#[cfg(test)]
mod index_tests {
    use super::*;

    fn project(position: u32) -> Category {
        Category { id: CategoryId::new(), name: format!("Project {position}"), root: Default::default(), position, created_ms: 1 }
    }

    fn channel(category: CategoryId, position: u32) -> Channel {
        Channel { id: ChannelId::new(), category, name: format!("channel-{position}"), kind: ChannelKind::Text, topic: None, position, created_ms: 1, icon: None, icon_color: None }
    }

    fn check_indices(s: &StoreState) {
        assert_eq!(s.category_slots.len(), s.categories.len());
        assert_eq!(s.channel_slots.len(), s.channels.values().map(Vec::len).sum::<usize>());
        for category in &s.categories {
            assert_eq!(s.category_slots.get(&category.id).map(|&i| &s.categories[i]), Some(category));
            assert_eq!(s.category(category.id), Some(category));
            for ch in s.channels_of(category.id) {
                assert_eq!(s.channel_slots.get(&ch.id).map(|&(c, _)| c), Some(category.id));
                assert_eq!(s.channel(ch.id), Some(ch));
                assert_eq!(s.category_of_room(Room::channel(ch.id)), Some(category.id));
            }
        }
    }

    #[test]
    fn events_reindex_sorted_lists_and_preserve_a_moved_room() {
        let mut state = StoreState::new();
        let mut a = project(0);
        let b = project(1);
        state.set_categories(vec![a.clone(), b.clone()]);
        let mut moved = channel(a.id, 2);
        let sibling = channel(a.id, 1);
        state.set_channels(a.id, vec![moved.clone(), sibling.clone()]);
        a.position = 3;
        state.apply(&Event::CategoryUpserted(a.clone()));
        moved.position = 0;
        state.apply(&Event::ChannelUpserted(moved.clone()));
        assert_eq!(state.channels_of(a.id)[0], moved);
        check_indices(&state);

        let room = Room::channel(moved.id);
        state.select_room(Some(room));
        state.begin_history_load(room);
        moved.category = b.id;
        state.apply(&Event::ChannelUpserted(moved.clone()));
        state.apply(&Event::ChannelDeleted { id: moved.id, category: a.id });
        state.apply(&Event::CategoryDeleted { id: a.id });
        assert!(state.channel(sibling.id).is_none());
        assert!(state.category(a.id).is_none());
        assert_eq!(state.selected_category, Some(b.id));
        assert!(state.history(room).is_some());
        check_indices(&state);
        state.apply(&Event::ChannelDeleted { id: moved.id, category: b.id });
        assert!(state.channel(moved.id).is_none());
        assert!(state.history(room).is_none());
        assert!(state.selected_room.is_none());
        check_indices(&state);
    }

    #[test]
    fn refresh_replaces_moved_channels_and_purges_missing_projects_at_scale() {
        let mut state = StoreState::new();
        let projects: Vec<_> = (0..300).map(project).collect();
        state.set_categories(projects.clone());
        for cat in &projects {
            state.set_channels(cat.id, (0..6).rev().map(|pos| channel(cat.id, pos)).collect());
        }
        check_indices(&state);
        let source = projects[0].id;
        let destination = projects[299].id;
        let mut moved = state.channels_of(source)[2].clone();
        let removed = state.channels_of(destination)[1].id;
        moved.category = destination;
        state.set_channels(destination, vec![moved.clone(), channel(destination, 0)]);
        assert_eq!(state.channels_of(source).len(), 5);
        assert!(state.channel(removed).is_none());
        check_indices(&state);
        state.set_categories(vec![projects[299].clone()]);
        assert!(state.category(source).is_none());
        assert_eq!(state.channel(moved.id), Some(&moved));
        assert_eq!(state.channel_slots.len(), 2);
        check_indices(&state);
    }

    #[test]
    fn lookups_survive_direct_edits_of_the_public_lists() {
        let mut state = StoreState::new();
        let a = project(0);
        state.set_categories(vec![a.clone()]);
        let x = channel(a.id, 0);
        state.set_channels(a.id, vec![x.clone()]);
        // The lists are public: a slot that no longer matches is not trusted.
        let b = project(1);
        state.categories.insert(0, b.clone());
        let y = channel(b.id, 0);
        state.channels.entry(a.id).or_default().insert(0, y.clone());
        assert_eq!(state.category(a.id), Some(&a));
        assert_eq!(state.category(b.id), Some(&b));
        assert_eq!(state.channel(x.id), Some(&x));
        assert_eq!(state.channel(y.id), Some(&y));
    }
}
