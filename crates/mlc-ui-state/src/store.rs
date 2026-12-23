//! [`AppStore`]: the GPUI entity every view reads from.
//!
//! It owns a [`StoreState`] (plain data + reducer, see `state.rs`), a
//! [`DataSource`] and a foreground task that drains the source's event channel
//! (batched, never blocking) and applies events. Actions send requests through
//! the source and return `Task<Result<T, String>>`; successful results are
//! also applied to the state immediately (events that follow are idempotent).

use crate::menu::Surface;
use crate::prefs::{FAVORITE_MODELS_SETTING, ModelAccount, PREFERRED_PROVIDER_SETTING};
use crate::source::{ConnectionState, DataSource, SourceEvent};
use crate::state::{Followup, HISTORY_PAGE, ManageAction, REFRESH_PAGE, StoreState, SubzeroLink};
use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{App, AppContext, Context, Entity, EventEmitter, Global, Task};
use mlc_protocol::subzero::{BudgetOverrides, DaemonInfo, ProcKey, SzRequest, SzResponse};
use mlc_protocol::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Deref;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// Watcher counts per room, shared by the store and its [`RoomInterest`]s.
struct InterestTable {
    counts: RefCell<HashMap<Room, usize>>,
    /// Rooms whose last watcher went away; the store evicts them.
    released: mpsc::UnboundedSender<Room>,
}

impl InterestTable {
    fn count(&self, room: Room) -> usize { self.counts.borrow().get(&room).copied().unwrap_or(0) }
}

/// "Something displays this room": keeps the room's history in the
/// [`AppStore`] while alive. Get one from [`AppStore::watch_room`] and keep
/// it in the view; dropping the last guard of a room drops the room's data
/// (messages, buffered deltas) right away, keeping only metadata (unread
/// count, last activity, preview). Watching it again refetches it.
///
/// The selected room ([`StoreState::selected_room`]) is always kept too.
pub struct RoomInterest {
    room: Room,
    table: Rc<InterestTable>,
}

impl RoomInterest {
    pub fn room(&self) -> Room { self.room }
}

impl std::fmt::Debug for RoomInterest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_tuple("RoomInterest").field(&self.room).finish() }
}

impl Drop for RoomInterest {
    fn drop(&mut self) {
        let mut counts = self.table.counts.borrow_mut();
        match counts.get_mut(&self.room) {
            Some(n) if *n > 1 => *n -= 1,
            Some(_) => {
                counts.remove(&self.room);
                // Closed only when the store is gone (then there is nothing to free).
                let _ = self.table.released.unbounded_send(self.room);
            }
            None => {}
        }
    }
}

/// Events emitted by [`AppStore`] (subscribe with `cx.subscribe`).
#[derive(Clone, Debug, PartialEq)]
pub enum StoreEvent {
    /// The selected room changed.
    SelectionChanged(Option<Room>),
    /// The data source connection changed.
    Connection(ConnectionState),
    /// An action or fetch failed (suitable for a toast).
    Error(String),
    /// The delivery queue changed ([`AppStore::queue_revision`] moved).
    QueueChanged,
    /// Somebody (the agents panel, a menu) asks for the Skills panel of this agent: the app shows it.
    ShowSkills(AgentId),
}

/// Global handle to the app's store (set by [`AppStore::init`]).
pub struct GlobalAppStore(pub Entity<AppStore>);
impl Global for GlobalAppStore {}

/// The UI view-model entity. Derefs to [`StoreState`] for reads:
/// `store.read(cx).categories`, `store.read(cx).room_title(room)`, …
pub struct AppStore {
    pub(crate) source: Arc<dyn DataSource>,
    pub(crate) state: StoreState,
    /// Session-only delivery queue (`queue.rs`).
    pub(crate) outbox: crate::queue::DeliveryQueue,
    /// What Malachite provides, the helper settings and resolved models (`capabilities.rs`).
    pub(crate) caps: crate::capabilities::CapsState,
    interest: Rc<InterestTable>,
    _events: Task<()>,
    _releases: Task<()>,
}

impl EventEmitter<StoreEvent> for AppStore {}

impl Deref for AppStore {
    type Target = StoreState;
    fn deref(&self) -> &StoreState { &self.state }
}

pub(crate) fn unexpected(r: Response) -> String { format!("unexpected response: {r:?}") }

fn sz_unexpected(r: SzResponse) -> String { format!("unexpected sub-zero response: {r:?}") }

/// Unwrap `Response::Subzero`.
fn sz_response(r: Response) -> Result<SzResponse, String> {
    match r {
        Response::Subzero(s) => Ok(s),
        other => Err(unexpected(other)),
    }
}

/// Apply whatever entity a sub-zero response carries to the slice.
fn apply_sz_response(state: &mut StoreState, r: &SzResponse) -> bool {
    state.update_subzero(|sz| match r {
        SzResponse::Proc(p) => sz.upsert_proc(p.clone()),
        SzResponse::Procs(v) => sz.set_procs(v.clone()),
        SzResponse::Budget(b) => sz.set_budget(Some(b.clone())),
        SzResponse::Daemon(d) => sz.upsert_daemon(d.clone()),
        SzResponse::Daemons(v) => sz.set_daemons(v.clone()),
        SzResponse::UiBuild(b) => sz.upsert_ui_build(b.clone()),
        SzResponse::UiBuilds(v) => sz.set_ui_builds(v.clone()),
        SzResponse::Release(r) => sz.upsert_release(r.clone()),
        SzResponse::Releases(v) => sz.set_releases(v.clone()),
        SzResponse::Ok | SzResponse::Hello { .. } | SzResponse::Status(_) => false,
        // C3: schedules are not in the slice yet.
        SzResponse::Schedule(_) | SzResponse::Schedules(_) | SzResponse::ScheduleRuns(_) => false,
    })
}

/// The answer to [`AppStore::finish_merge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishedMerge {
    /// The target's head afterwards (unchanged when the merge waits again).
    pub head: ChangesetId,
    /// Files waiting again, if the target moved meanwhile.
    pub conflicts: Vec<String>,
    /// The id under which the merge waits again.
    pub waiting: Option<String>,
}

/// `expect!(Response::X(v) => v)` builds a `Response -> Result<T, String>` mapper.
macro_rules! expect {
    ($pat:pat => $e:expr) => {
        |r: Response| match r {
            $pat => Ok($e),
            other => Err(unexpected(other)),
        }
    };
}

/// An answered history request: the messages alone, or (`live-turn.v1`) with the turns that reach into the page.
enum HistoryPage {
    Flat(Vec<Message>),
    Room(RoomPage),
}

impl HistoryPage {
    fn of(r: Response) -> Result<Self, String> {
        match r {
            Response::Messages(m) => Ok(HistoryPage::Flat(m)),
            Response::RoomPage(p) => Ok(HistoryPage::Room(p)),
            other => Err(unexpected(other)),
        }
    }

    fn into_messages(self) -> Vec<Message> {
        match self {
            HistoryPage::Flat(m) => m,
            HistoryPage::Room(p) => p.into_messages(),
        }
    }
}

impl AppStore {
    /// Create the store entity and register it as [`GlobalAppStore`].
    pub fn init(source: Arc<dyn DataSource>, cx: &mut App) -> Entity<AppStore> {
        let store = cx.new(|cx| AppStore::new(source, cx));
        cx.set_global(GlobalAppStore(store.clone()));
        store
    }

    /// The global store. Panics if [`AppStore::init`] was not called.
    pub fn global(cx: &App) -> Entity<AppStore> { cx.global::<GlobalAppStore>().0.clone() }

    pub fn try_global(cx: &App) -> Option<Entity<AppStore>> { cx.try_global::<GlobalAppStore>().map(|g| g.0.clone()) }

    pub fn new(source: Arc<dyn DataSource>, cx: &mut Context<Self>) -> Self {
        let mut rx = source.events();
        let events = cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut batch = vec![first];
                while batch.len() < 1024 {
                    match rx.try_recv() {
                        Ok(ev) => batch.push(ev),
                        Err(_) => break,
                    }
                }
                if this.update(cx, |store, cx| store.handle_source_events(batch, cx)).is_err() {
                    break;
                }
            }
        });
        // Rooms whose last `RoomInterest` was dropped: evict their data.
        let (released, mut released_rx) = mpsc::unbounded::<Room>();
        let releases = cx.spawn(async move |this, cx| {
            while let Some(first) = released_rx.next().await {
                let mut rooms = vec![first];
                while let Ok(r) = released_rx.try_recv() {
                    rooms.push(r);
                }
                if this.update(cx, |store, cx| store.evict_unwatched(rooms, cx)).is_err() {
                    break;
                }
            }
        });
        // Start as `Connecting`: the first item of the event channel is the
        // current connection state, and the transition into `Connected` is what
        // triggers the initial fetch.
        let state = StoreState::default();
        let interest = Rc::new(InterestTable { counts: RefCell::default(), released });
        AppStore { source, state, outbox: Default::default(), caps: Default::default(), interest, _events: events, _releases: releases }
    }

    /// Read access to the plain state (also available through `Deref`).
    pub fn state(&self) -> &StoreState { &self.state }

    pub fn source(&self) -> &Arc<dyn DataSource> { &self.source }

    pub fn connection(&self) -> &ConnectionState { &self.state.connection }

    /// "mock" or "daemon".
    pub fn source_name(&self) -> &'static str { self.source.name() }

    fn handle_source_events(&mut self, batch: Vec<SourceEvent>, cx: &mut Context<Self>) {
        let before = self.state.revision;
        let queue_before = self.outbox.revision();
        let selected = self.state.selected_room;
        let mut refetch = false;
        let mut refetch_subzero = false;
        let mut connected = false;
        let mut services_changed = false;
        let mut refresh: Vec<(Room, MessageId)> = Vec::new();
        for ev in batch {
            match ev {
                SourceEvent::Connection(state) => {
                    if self.state.set_connection(state.clone()) {
                        refetch = true;
                        connected = true;
                        // Judge the daemon that is there now (it may have been upgraded or downgraded).
                        self.state.learn_daemon_build(self.source.daemon_build());
                    }
                    cx.emit(StoreEvent::Connection(state));
                }
                SourceEvent::Event(ev) => {
                    match self.state.apply(&ev) {
                        Followup::None => {}
                        Followup::RefetchAll => refetch = true,
                        Followup::RefetchSubzero => refetch_subzero = true,
                        Followup::RefetchMessage { room, id } => {
                            if !refresh.contains(&(room, id)) {
                                refresh.push((room, id));
                            }
                        }
                    }
                    self.queue_observe(&ev, cx);
                    services_changed |= crate::capabilities::event_changes_services(&ev);
                }
            }
        }
        if refetch {
            self.refetch_all(cx);
        } else if refetch_subzero {
            self.refresh_subzero(cx).detach();
        }
        // A key, a sign-in or the catalog changed: what Malachite provides may have too (`refetch_all` asks anyway).
        if services_changed && !refetch {
            self.refresh_harness_services(cx);
        }
        // A new connection (the batch may also have lost it again: then the
        // next one probes).
        // An mlcd that reported its build is believed (`StoreState::can`); only one that did not is probed.
        if connected && self.state.connection.is_connected() && self.state.daemon_build.is_none() {
            self.probe_capabilities(cx);
        }
        for (room, id) in refresh {
            self.refetch_message(room, id, cx);
        }
        // The selected room was deleted (post, channel, project).
        if selected.is_some() && self.state.selected_room.is_none() {
            cx.emit(StoreEvent::SelectionChanged(None));
        }
        // Agents became free, permissions were answered, …: queued work may go.
        self.settle_queue(queue_before, cx);
        // Only notify on real change: views memoize on it.
        if self.state.revision != before {
            cx.notify();
        }
    }

    pub(crate) fn report_error(&mut self, error: String, cx: &mut Context<Self>) {
        tracing::warn!("mlc-ui-state: {error}");
        self.state.set_error(Some(error.clone()));
        cx.emit(StoreEvent::Error(error));
        cx.notify();
    }

    pub fn clear_error(&mut self, cx: &mut Context<Self>) {
        if self.state.set_error(None) {
            cx.notify();
        }
    }

    /// Generic request helper: maps the response, applies `on_ok` to the
    /// store on success and records errors.
    pub(crate) fn request<T: 'static>(
        &self,
        req: Request,
        cx: &mut Context<Self>,
        map: impl FnOnce(Response) -> Result<T, String> + 'static,
        on_ok: impl FnOnce(&mut Self, &T, &mut Context<Self>) + 'static,
    ) -> Task<Result<T, String>> {
        let action = ManageAction::of(&req);
        let fut = self.source.call(req);
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(map);
            let _ = this.update(cx, |store, cx| match &res {
                Ok(v) => {
                    let before = store.state.revision;
                    on_ok(store, v, cx);
                    // Only notify on real change: views memoize on it.
                    if store.state.revision != before {
                        cx.notify();
                    }
                }
                Err(e) => {
                    if let Some(action) = action.filter(|_| is_unsupported(e)) {
                        store.state.mark_unsupported(action);
                    }
                    store.report_error(e.clone(), cx)
                }
            });
            res
        })
    }

    /// Like [`Self::request`] for answers shown inline (file explorer): errors
    /// are only returned (an unsupported request still turns [`StoreState::can`] off).
    fn quiet_request<T: 'static>(&self, req: Request, cx: &mut Context<Self>, map: impl FnOnce(Response) -> Result<T, String> + 'static) -> Task<Result<T, String>> {
        let action = ManageAction::of(&req);
        let fut = self.source.call(req);
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(map);
            if let (Err(e), Some(action)) = (&res, action)
                && is_unsupported(e)
            {
                let _ = this.update(cx, |store, cx| {
                    if store.state.mark_unsupported(action) {
                        cx.notify();
                    }
                });
            }
            res
        })
    }

    /// Escape hatch: send any request; errors are reported like other actions.
    pub fn call(&self, req: Request, cx: &mut Context<Self>) -> Task<Result<Response, String>> {
        self.request(req, cx, Ok, |_, _, _| {})
    }

    /// Learn on connect whether the source knows the management requests, so
    /// menus hide Fork / Clear / Browse files / Rename before a first attempt
    /// fails. Sends [`capability_probe`] once; if the answer shows an mlcd that
    /// predates the request ([`predates_management`]), every [`ManageAction`]
    /// turns unsupported (one revision bump, one notify). Any other answer
    /// changes nothing, and until it comes the actions stay supported. An
    /// answer that arrives after a newer connection started is ignored. Never
    /// reported as an error.
    fn probe_capabilities(&self, cx: &mut Context<Self>) {
        let epoch = self.state.connection_epoch();
        let answer = self.source.call(capability_probe());
        cx.spawn(async move |this, cx| {
            let old = matches!(answer.await, Err(e) if predates_management(&e));
            let _ = this.update(cx, |store, cx| {
                if old && store.state.connection_epoch() == epoch && store.state.mark_all_unsupported() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // ───────────────────────────── (re)fetching ─────────────────────────────

    /// Refetch categories, channels, threads, agents, permissions, auth,
    /// models and usage, then reload every room whose history had been requested.
    /// Called automatically on (re)connect and on `Event::Lagged`.
    pub fn refetch_all(&mut self, cx: &mut Context<Self>) {
        self.refresh_subzero(cx).detach();
        if self.state.can_update() {
            self.update_status(cx).detach();
        }
        // Quiet: only an mlcd with usage.v1 is asked (for an older one what the store kept is cleared). After a lag
        // the `UsageChanged` events that were dropped are read again this way.
        self.refresh_usage_status(cx).detach();
        // Quiet too: goals, nudges and watches (an mlcd without watch.v1 is not asked).
        self.refresh_watches(cx).detach();
        // Pragma's settings and the running workflows (an mlcd without pragma.v1 is not asked).
        self.refresh_pragma_settings(cx).detach();
        self.refresh_workflows(cx).detach();
        // Disk space only when somebody looked at it before: asking makes mlcd count.
        if self.state.storage.status.is_some() {
            self.refresh_storage(false, cx).detach();
        }
        // Quiet: an mlcd without keys answers "unsupported" and `can_manage_keys` turns false.
        let providers = self.refresh_providers(self.state.providers.include_non_chat, cx);
        // Quiet too. An mlcd without `capabilities.v1` is not asked: its services are estimated from the keys, so
        // again once the providers are in.
        self.refresh_harness_services(cx);
        cx.spawn(async move |this, cx| {
            let _ = providers.await;
            let _ = this.update(cx, |s, cx| {
                if s.capabilities_estimated() {
                    s.refresh_harness_services(cx);
                }
            });
        })
        .detach();
        let rooms = self.state.invalidate_rooms();
        let src = self.source.clone();
        cx.spawn(async move |this, cx| {
            let cats = match src.call(Request::ListCategories).await.and_then(expect!(Response::Categories(c) => c)) {
                Ok(c) => c,
                Err(e) => {
                    let _ = this.update(cx, |s, cx| {
                        // Allow the rooms to be retried later.
                        for r in &rooms {
                            s.state.fail_history_load(*r, e.clone());
                        }
                        s.report_error(format!("refresh failed: {e}"), cx)
                    });
                    return;
                }
            };
            let chan_futs = cats.iter().map(|c| {
                let id = c.id;
                let f = src.call(Request::ListChannels { category: id });
                async move { (id, f.await) }
            });
            let chans: Vec<(CategoryId, Vec<Channel>)> = futures::future::join_all(chan_futs)
                .await
                .into_iter()
                .filter_map(|(id, r)| match r {
                    Ok(Response::Channels(c)) => Some((id, c)),
                    _ => None,
                })
                .collect();
            let forums: Vec<ChannelId> = chans.iter().flat_map(|(_, l)| l.iter().filter(|c| c.kind == ChannelKind::Forum).map(|c| c.id)).collect();
            let thread_futs = forums.into_iter().map(|forum| {
                let f = src.call(Request::ListThreads { forum });
                async move { (forum, f.await) }
            });
            let threads: Vec<(ChannelId, Vec<ForumThread>)> = futures::future::join_all(thread_futs)
                .await
                .into_iter()
                .filter_map(|(id, r)| match r {
                    Ok(Response::Threads(t)) => Some((id, t)),
                    _ => None,
                })
                .collect();
            let merge_futs = cats.iter().map(|c| {
                let id = c.id;
                let f = src.call(Request::PendingMerges { category: id });
                async move { (id, f.await) }
            });
            let (agents, perms, auth, models, merges, provider_pref, favorites_pref) = futures::join!(
                src.call(Request::ListAgents { category: None }),
                src.call(Request::ListPermissions { category: None }),
                src.call(Request::AuthStatus),
                src.call(Request::ListModels { provider: None }),
                futures::future::join_all(merge_futs),
                src.call(Request::GetSetting { key: PREFERRED_PROVIDER_SETTING.into() }),
                src.call(Request::GetSetting { key: FAVORITE_MODELS_SETTING.into() }),
            );
            let setting = |r: Result<Response, String>| match r {
                Ok(Response::Setting(v)) => v,
                _ => None,
            };
            let (provider_pref, favorites_pref) = (setting(provider_pref), setting(favorites_pref));
            let _ = this.update(cx, |s, cx| {
                s.state.set_categories(cats);
                for (cat, list) in chans {
                    s.state.set_channels(cat, list);
                }
                for (forum, list) in threads {
                    s.state.set_threads(forum, list);
                }
                if let Ok(Response::Agents(a)) = agents {
                    s.state.set_agents(None, a);
                }
                if let Ok(Response::Permissions(p)) = perms {
                    s.state.set_permissions(None, p);
                }
                if let Ok(Response::AuthStatus(a)) = auth {
                    s.state.set_auth(a);
                }
                if let Ok(Response::Models(m)) = models {
                    s.state.set_models(m);
                }
                for (cat, r) in merges {
                    if let Ok(Response::PendingMerges(v)) = r {
                        s.state.set_merges(cat, v);
                    }
                }
                s.state.update_prefs(|p| p.load_settings(provider_pref, favorites_pref));
                // Drop selection of rooms that vanished.
                if let Some(r) = s.state.selected_room {
                    let exists = s.state.channel(r.channel).is_some() && r.thread.is_none_or(|t| s.state.thread(r.channel, t).is_some());
                    if !exists {
                        s.state.select_room(None);
                        cx.emit(StoreEvent::SelectionChanged(None));
                    }
                }
                let mut to_load = rooms;
                to_load.extend(s.state.selected_room);
                for r in to_load {
                    let exists = s.state.channel(r.channel).is_some() && r.thread.is_none_or(|t| s.state.thread(r.channel, t).is_some());
                    if exists && s.is_room_kept(r) {
                        s.ensure_history(r, cx);
                    } else {
                        s.state.evict_room(r);
                    }
                }
                // Events may have been missed: check the queue's delivered steps.
                s.queue_resync(cx);
                // Shelves and cards (quiet: an older mlcd answers "unsupported" and the feature hides).
                s.refresh_decisions(cx).detach();
                s.refresh_all_shelves(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Refetch channels (and forum threads) of one category.
    pub fn refresh_category(&mut self, category: CategoryId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let src = self.source.clone();
        cx.spawn(async move |this, cx| {
            let chans = src.call(Request::ListChannels { category }).await.and_then(expect!(Response::Channels(c) => c))?;
            let forums: Vec<ChannelId> = chans.iter().filter(|c| c.kind == ChannelKind::Forum).map(|c| c.id).collect();
            let mut threads = Vec::new();
            for forum in forums {
                if let Ok(Response::Threads(t)) = src.call(Request::ListThreads { forum }).await {
                    threads.push((forum, t));
                }
            }
            this.update(cx, |s, cx| {
                s.state.set_channels(category, chans);
                for (f, t) in threads {
                    s.state.set_threads(f, t);
                }
                cx.notify();
            })
            .map_err(|e| e.to_string())
        })
    }

    // ───────────────────────────── selection & history ─────────────────────────────

    /// Select a room (or none), clear its unread count and lazily load its
    /// history. The selected room's history is kept like a watched room's;
    /// the previously selected one is evicted unless something watches it.
    pub fn select_room(&mut self, room: Option<Room>, cx: &mut Context<Self>) {
        if self.state.selected_room == room {
            if let Some(r) = room {
                self.ensure_history(r, cx);
            }
            return;
        }
        let previous = self.state.selected_room;
        self.state.select_room(room);
        if let Some(r) = previous
            && !self.is_room_kept(r)
        {
            self.state.evict_room(r);
        }
        if let Some(r) = room {
            self.ensure_history(r, cx);
        }
        cx.emit(StoreEvent::SelectionChanged(room));
        cx.notify();
    }

    /// Declare that a view displays `room`: its history is loaded (if
    /// needed) and kept until every returned [`RoomInterest`] is dropped.
    pub fn watch_room(&mut self, room: Room, cx: &mut Context<Self>) -> RoomInterest {
        *self.interest.counts.borrow_mut().entry(room).or_default() += 1;
        self.ensure_history(room, cx);
        RoomInterest { room, table: self.interest.clone() }
    }

    /// Number of live [`RoomInterest`]s of `room`.
    pub fn watchers(&self, room: Room) -> usize { self.interest.count(room) }

    /// Whether `room`'s history is kept: it is watched or selected.
    pub fn is_room_kept(&self, room: Room) -> bool { self.state.selected_room == Some(room) || self.interest.count(room) > 0 }

    /// Rooms whose history is kept (watched or selected).
    pub fn kept_rooms(&self) -> Vec<Room> {
        let mut v: Vec<Room> = self.interest.counts.borrow().keys().copied().collect();
        if let Some(r) = self.state.selected_room
            && !v.contains(&r)
        {
            v.push(r);
        }
        v
    }

    /// Evict released rooms nothing watches any more (see [`RoomInterest`]).
    fn evict_unwatched(&mut self, rooms: Vec<Room>, cx: &mut Context<Self>) {
        let before = self.state.revision;
        for r in rooms {
            if !self.is_room_kept(r) {
                self.state.evict_room(r);
            }
        }
        if self.state.revision != before {
            cx.notify();
        }
    }

    pub fn select_category(&mut self, category: Option<CategoryId>, cx: &mut Context<Self>) {
        self.state.select_category(category);
        cx.notify();
    }

    /// Fetch the newest history page of `room` if it was never loaded and
    /// is kept (watched or selected; see [`AppStore::watch_room`]); no-op
    /// otherwise.
    pub fn ensure_history(&mut self, room: Room, cx: &mut Context<Self>) {
        if !self.is_room_kept(room) || !self.state.begin_history_load(room) {
            return;
        }
        cx.notify();
        let fut = self.source.call(self.newest_page(room, self.state.reload_limit(room)));
        let epoch = self.state.connection_epoch();
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(HistoryPage::of);
            let _ = this.update(cx, |s, cx| {
                if !s.is_room_kept(room) {
                    // Released while loading: drop the placeholder and the page.
                    s.state.evict_room(room);
                    return;
                }
                if s.state.connection_epoch() != epoch {
                    // Asked before this connection was made: every room is loaded again for it (`refetch_all`).
                    return;
                }
                if s.state.history(room).is_none_or(|h| h.load != crate::state::LoadState::Loading) {
                    // Evicted and reloaded meanwhile: the newer load wins.
                    return;
                }
                match res {
                    Ok(page) => {
                        let refetch = match page {
                            HistoryPage::Flat(page) => s.state.finish_history_load(room, page, HISTORY_PAGE),
                            HistoryPage::Room(page) => s.state.finish_page_load(room, page),
                        };
                        for id in refetch {
                            s.refetch_message(room, id, cx);
                        }
                    }
                    Err(e) => s.state.fail_history_load(room, e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The request for the newest messages of `room`, running turns that began earlier included when the daemon can.
    fn newest_page(&self, room: Room, limit: u32) -> Request {
        if self.state.live_turns() { Request::RoomPage { room, before: None, limit } } else { Request::History { room, before: None, limit: HISTORY_PAGE } }
    }

    /// The newest messages of `room`, read from the server without touching the state (the queue checks replies with it).
    pub(crate) fn read_newest(&self, room: Room) -> impl Future<Output = Result<Vec<Message>, String>> + 'static {
        let page = self.source.call(self.newest_page(room, HISTORY_PAGE));
        async move { page.await.and_then(HistoryPage::of).map(HistoryPage::into_messages) }
    }

    /// Replace message `id` of `room` with the server's copy (used for
    /// streamed messages whose live content may have raced a history load).
    pub fn refetch_message(&mut self, room: Room, id: MessageId, cx: &mut Context<Self>) {
        let seq = self.state.message(room, id).map_or(0, |m| m.place.seq);
        let request = if self.state.live_turns() && seq > 0 {
            // Exactly this message, however far above the loaded page it began.
            Request::RoomPage { room, before: Some(seq + 1), limit: 1 }
        } else {
            Request::History { room, before: self.state.refetch_cursor(room, id), limit: REFRESH_PAGE }
        };
        let fut = self.source.call(request);
        cx.spawn(async move |this, cx| {
            match fut.await.and_then(HistoryPage::of).map(HistoryPage::into_messages) {
                Ok(page) => {
                    let _ = this.update(cx, |s, cx| {
                        let before = s.state.revision;
                        s.state.apply_refreshed(room, page);
                        if s.state.revision != before {
                            cx.notify();
                        }
                    });
                }
                Err(e) => tracing::debug!("mlc-ui-state: refetch message {id:?}: {e}"),
            }
        })
        .detach();
    }

    /// Load the page before the oldest loaded message. Resolves to the number of
    /// messages added (0 when nothing more / already loading).
    pub fn load_older(&mut self, room: Room, cx: &mut Context<Self>) -> Task<Result<usize, String>> {
        let floor = if self.state.live_turns() { self.state.begin_load_older_page(room) } else { None };
        let request = match floor {
            Some(floor) => Request::RoomPage { room, before: Some(floor), limit: HISTORY_PAGE },
            None => match self.state.begin_load_older(room) {
                Some(before) => Request::History { room, before: Some(before), limit: HISTORY_PAGE },
                None => return Task::ready(Ok(0)),
            },
        };
        cx.notify();
        let fut = self.source.call(request);
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(HistoryPage::of);
            this.update(cx, |s, cx| {
                if s.state.history(room).is_none_or(|h| !h.loading_older) {
                    // Cleared, evicted or reloaded meanwhile: the page is outdated.
                    return Ok(0);
                }
                let out = match res {
                    Ok(HistoryPage::Flat(page)) => Ok(s.state.finish_load_older(room, page, HISTORY_PAGE)),
                    Ok(HistoryPage::Room(page)) => Ok(s.state.finish_load_older_page(room, floor.unwrap_or_default(), page)),
                    Err(e) => {
                        s.state.fail_load_older(room, e.clone());
                        Err(e)
                    }
                };
                cx.notify();
                out
            })
            .map_err(|e| e.to_string())?
        })
    }

    // ───────────────────────────── messages ─────────────────────────────

    /// Post `text` as the human. If an agent lives in the room it will answer.
    /// (The room's history is loaded only if something watches it.)
    pub fn send_message(&mut self, room: Room, text: String, cx: &mut Context<Self>) -> Task<Result<Message, String>> {
        self.ensure_history(room, cx);
        self.request(Request::SendMessage { room, text }, cx, expect!(Response::Message(m) => m), |s, m, _| {
            s.state.upsert_message(m.clone())
        })
    }

    /// Cancel the agent turn producing message `id`.
    pub fn cancel_message(&mut self, id: MessageId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.request(Request::CancelMessage { id }, cx, expect!(Response::Ok => ()), |_, _, _| {})
    }

    /// Cancel whatever the agent in `room` is currently streaming (if anything).
    pub fn cancel_room(&mut self, room: Room, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let streaming = self.state.messages(room).iter().rev().find(|m| m.status == MessageStatus::Streaming).map(|m| m.id);
        match streaming {
            Some(id) => self.cancel_message(id, cx),
            None => Task::ready(Ok(())),
        }
    }

    // ───────────────────────────── categories ─────────────────────────────

    pub fn create_category(&mut self, name: String, root: PathBuf, cx: &mut Context<Self>) -> Task<Result<Category, String>> {
        self.request(Request::CreateCategory { name, root }, cx, expect!(Response::Category(c) => c), |s, c, cx| {
            s.state.upsert_category(c.clone());
            s.state.select_category(Some(c.id));
            s.refresh_category(c.id, cx).detach();
        })
    }

    pub fn rename_category(&mut self, id: CategoryId, name: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let t = self.request(Request::RenameCategory { id, name }, cx, |r| match r {
            Response::Category(c) => Ok(Some(c)),
            Response::Ok => Ok(None),
            other => Err(unexpected(other)),
        }, |s, c, _| {
            if let Some(c) = c {
                s.state.upsert_category(c.clone());
            }
        });
        cx.spawn(async move |_, _| t.await.map(|_| ()))
    }

    pub fn delete_category(&mut self, id: CategoryId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.request(Request::DeleteCategory { id }, cx, expect!(Response::Ok => ()), move |s, _, cx| {
            let had_selection = s.state.selected_room.is_some();
            s.state.apply(&Event::CategoryDeleted { id });
            if had_selection && s.state.selected_room.is_none() {
                cx.emit(StoreEvent::SelectionChanged(None));
            }
            s.queue_prune(cx);
        })
    }

    // ───────────────────────────── channels & threads ─────────────────────────────

    /// Create a text channel or forum. New text channels are selected.
    pub fn create_channel(
        &mut self,
        category: CategoryId,
        name: String,
        kind: ChannelKind,
        topic: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Channel, String>> {
        self.request(Request::CreateChannel { category, name, kind, topic }, cx, expect!(Response::Channel(c) => c), |s, c, cx| {
            s.state.upsert_channel(c.clone());
            if c.kind == ChannelKind::Text {
                s.select_room(Some(Room::channel(c.id)), cx);
            }
        })
    }

    pub fn rename_channel(&mut self, id: ChannelId, name: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let t = self.request(Request::RenameChannel { id, name }, cx, |r| match r {
            Response::Channel(c) => Ok(Some(c)),
            Response::Ok => Ok(None),
            other => Err(unexpected(other)),
        }, |s, c, _| {
            if let Some(c) = c {
                s.state.upsert_channel(c.clone());
            }
        });
        cx.spawn(async move |_, _| t.await.map(|_| ()))
    }

    /// Change the icon and/or the color of a text channel: `None` keeps a part, `Some(None)` is its
    /// default (the `#`, no color), `Some(Some(name))` sets it. Send only what the person changed, so a
    /// change made elsewhere to the other part isn't undone. Names come from
    /// `mlc_protocol::appearance`. Forums can't have one.
    pub fn set_channel_icon(
        &mut self,
        id: ChannelId,
        icon: Option<Option<String>>,
        color: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let t = self.request(Request::SetChannelIcon { id, icon, color }, cx, expect!(Response::Channel(c) => c), |s, c, _| {
            s.state.upsert_channel(c.clone())
        });
        cx.spawn(async move |_, _| t.await.map(|_| ()))
    }

    /// Whether the icon of channel `id` can be changed: it is a text channel (a forum keeps its own)
    /// and the source implements [`Request::SetChannelIcon`].
    pub fn can_set_channel_icon(&self, id: ChannelId) -> bool {
        self.state.can(ManageAction::SetChannelIcon) && self.state.channel(id).is_some_and(|c| c.kind == ChannelKind::Text)
    }

    pub fn delete_channel(&mut self, id: ChannelId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let category = self.state.channel(id).map(|c| c.category).unwrap_or_else(CategoryId::nil);
        self.request(Request::DeleteChannel { id }, cx, expect!(Response::Ok => ()), move |s, _, cx| {
            let had_selection = s.state.selected_room.is_some();
            s.state.apply(&Event::ChannelDeleted { id, category });
            if had_selection && s.state.selected_room.is_none() {
                cx.emit(StoreEvent::SelectionChanged(None));
            }
            s.queue_prune(cx);
        })
    }

    /// Fetch the posts of a forum (normally loaded by `refetch_all`).
    pub fn load_threads(&mut self, forum: ChannelId, cx: &mut Context<Self>) -> Task<Result<Vec<ForumThread>, String>> {
        self.request(Request::ListThreads { forum }, cx, expect!(Response::Threads(t) => t), move |s, t, _| {
            s.state.set_threads(forum, t.clone())
        })
    }

    /// Create a forum post; it is selected.
    pub fn create_thread(&mut self, forum: ChannelId, title: String, tags: Vec<String>, cx: &mut Context<Self>) -> Task<Result<ForumThread, String>> {
        self.request(Request::CreateThread { forum, title, tags }, cx, expect!(Response::Thread(t) => t), |s, t, cx| {
            s.state.upsert_thread(t.clone());
            s.select_room(Some(Room::thread(t.channel, t.id)), cx);
        })
    }

    // ───────────────────────────── agents ─────────────────────────────

    /// Spawn an agent; its room is selected once known.
    pub fn spawn_agent(
        &mut self,
        category: CategoryId,
        spec: AgentSpec,
        placement: AgentPlacement,
        initial_prompt: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<AgentInfo, String>> {
        self.request(Request::SpawnAgent { category, spec, placement, initial_prompt }, cx, expect!(Response::Agent(a) => a), |s, a, cx| {
            s.state.upsert_agent(a.clone());
            let room = a.room;
            let known = s.state.channel(room.channel).is_some() && room.thread.is_none_or(|t| s.state.thread(room.channel, t).is_some());
            if !known {
                // Response raced ahead of the Channel/Thread events: fetch them.
                s.refresh_category(a.category, cx).detach();
            }
            s.select_room(Some(room), cx);
        })
    }

    pub fn stop_agent(&mut self, id: AgentId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.request(Request::StopAgent { id }, cx, expect!(Response::Ok => ()), move |s, _, _| {
            s.state.update_agent(id, |a| a.state = AgentState::Stopped);
        })
    }

    pub fn set_permission_mode(&mut self, agent: AgentId, mode: PermissionMode, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.request(Request::SetPermissionMode { agent, mode }, cx, expect!(Response::Ok => ()), move |s, _, _| {
            s.state.update_agent(agent, |a| a.spec.permission_mode = mode);
        })
    }

    /// Refetch agents (all categories).
    pub fn load_agents(&mut self, cx: &mut Context<Self>) -> Task<Result<Vec<AgentInfo>, String>> {
        self.request(Request::ListAgents { category: None }, cx, expect!(Response::Agents(a) => a), |s, a, _| s.state.set_agents(None, a.clone()))
    }

    // ───────────────────────────── room & agent management ─────────────────────────────

    /// Rename what `target` names: a project, a channel or forum, a forum
    /// post or an agent. Other surfaces can't be renamed.
    pub fn rename(&mut self, target: &Surface, name: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        match target {
            Surface::Project(id) => self.rename_category(*id, name, cx),
            Surface::Forum(id) | Surface::Room(Room { channel: id, thread: None }) => self.rename_channel(*id, name, cx),
            Surface::Room(Room { thread: Some(t), .. }) => {
                let t = self.rename_thread(*t, name, cx);
                cx.spawn(async move |_, _| t.await.map(|_| ()))
            }
            Surface::Agent(id) => {
                let t = self.rename_agent(*id, name, cx);
                cx.spawn(async move |_, _| t.await.map(|_| ()))
            }
            other => Task::ready(Err(format!("can't rename {}", surface_noun(other)))),
        }
    }

    /// Delete what `target` names: a project, a channel or forum, a forum
    /// post, an agent or a message. Other surfaces can't be removed.
    pub fn remove(&mut self, target: &Surface, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        match target {
            Surface::Project(id) => self.delete_category(*id, cx),
            Surface::Forum(id) | Surface::Room(Room { channel: id, thread: None }) => self.delete_channel(*id, cx),
            Surface::Room(Room { thread: Some(t), .. }) => self.delete_thread(*t, cx),
            Surface::Agent(id) => self.remove_agent(*id, cx),
            Surface::Message(room, id) => self.delete_message(*room, *id, cx),
            other => Task::ready(Err(format!("can't remove {}", surface_noun(other)))),
        }
    }

    /// Whether [`Self::rename`] applies to `target` (and the source implements it).
    pub fn can_rename(&self, target: &Surface) -> bool {
        match target {
            Surface::Project(_) | Surface::Forum(_) | Surface::Room(Room { thread: None, .. }) => true,
            Surface::Room(Room { thread: Some(_), .. }) => self.state.can(ManageAction::RenameThread),
            Surface::Agent(id) => self.state.can(ManageAction::UpdateAgent) && self.state.agents.get(id).is_none_or(|a| !is_builtin(a)),
            _ => false,
        }
    }

    /// Whether [`Self::remove`] applies to `target` (and the source implements it).
    pub fn can_remove(&self, target: &Surface) -> bool {
        match target {
            Surface::Project(_) | Surface::Forum(_) | Surface::Room(Room { thread: None, .. }) => true,
            Surface::Room(Room { thread: Some(_), .. }) => self.state.can(ManageAction::DeleteThread),
            Surface::Agent(id) => self.state.can(ManageAction::RemoveAgent) && self.state.agents.get(id).is_none_or(|a| !is_builtin(a)),
            Surface::Message(..) => self.state.can(ManageAction::DeleteMessage),
            _ => false,
        }
    }

    /// Rename a forum post.
    pub fn rename_thread(&mut self, id: ThreadId, title: String, cx: &mut Context<Self>) -> Task<Result<ForumThread, String>> {
        self.request(Request::RenameThread { id, title }, cx, expect!(Response::Thread(t) => t), |s, t, _| s.state.upsert_thread(t.clone()))
    }

    /// Delete a forum post with its messages and agents; it is deselected
    /// (`StoreEvent::SelectionChanged(None)`) when it was selected.
    pub fn delete_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let forum = self.state.threads.iter().find_map(|(forum, list)| list.iter().any(|t| t.id == id).then_some(*forum));
        self.request(Request::DeleteThread { id }, cx, expect!(Response::Ok => ()), move |s, _, cx| {
            if let Some(forum) = forum
                && s.state.remove_post(Room::thread(forum, id))
            {
                cx.emit(StoreEvent::SelectionChanged(None));
            }
            s.queue_prune(cx);
        })
    }

    /// Delete one message of `room` (a streaming reply is cancelled first).
    pub fn delete_message(&mut self, room: Room, id: MessageId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.request(Request::DeleteMessage { id }, cx, expect!(Response::Ok => ()), move |s, _, cx| {
            s.state.remove_message(room, id);
            let category = s.state.category_of_room(room).unwrap_or_else(CategoryId::nil);
            s.queue_follow(&Event::MessageDeleted { id, category, room }, cx);
        })
    }

    /// Delete every message of `room`; its agents start over from an empty conversation.
    pub fn clear_room(&mut self, room: Room, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.request(Request::ClearRoom { room }, cx, expect!(Response::Ok => ()), move |s, _, cx| {
            s.state.clear_room(room);
            let category = s.state.category_of_room(room).unwrap_or_else(CategoryId::nil);
            s.queue_follow(&Event::RoomCleared { category, room }, cx);
        })
    }

    /// Change an agent's name, provider, model or reasoning effort (refused while it is busy).
    pub fn update_agent(&mut self, id: AgentId, patch: AgentPatch, cx: &mut Context<Self>) -> Task<Result<AgentInfo, String>> {
        self.request(Request::UpdateAgent { id, patch }, cx, expect!(Response::Agent(a) => a), |s, a, _| s.state.upsert_agent(a.clone()))
    }

    /// Rename an agent (`@chordinator` can't be renamed).
    pub fn rename_agent(&mut self, id: AgentId, name: String, cx: &mut Context<Self>) -> Task<Result<AgentInfo, String>> {
        self.update_agent(id, AgentPatch { name: Some(name), ..Default::default() }, cx)
    }

    /// Switch an agent's model: provider, model and reasoning effort (`None` clears it).
    pub fn configure_agent(
        &mut self,
        id: AgentId,
        provider: ProviderId,
        model: String,
        reasoning_effort: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<AgentInfo, String>> {
        self.update_agent(id, AgentPatch { name: None, provider: Some(provider), model: Some(model), reasoning_effort: Some(reasoning_effort), tuning: Default::default() }, cx)
    }

    /// Remove an agent (stopped, record and working copy deleted; its branch
    /// and messages stay, see [`StoreState::author_name`]).
    pub fn remove_agent(&mut self, id: AgentId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let category = self.state.agents.get(&id).map(|a| a.category).unwrap_or_else(CategoryId::nil);
        self.request(Request::RemoveAgent { id }, cx, expect!(Response::Ok => ()), move |s, _, cx| {
            let ev = Event::AgentRemoved { id, category };
            s.state.apply(&ev);
            s.queue_follow(&ev, cx);
        })
    }

    /// Copy the conversation of `room` (up to and including `through`) into
    /// `into` or a new sibling room, with copies of its agents when `agents`
    /// (only `only_agent` when given). The new room is selected.
    pub fn fork_room(
        &mut self,
        room: Room,
        through: Option<MessageId>,
        into: Option<Room>,
        agents: bool,
        only_agent: Option<AgentId>,
        cx: &mut Context<Self>,
    ) -> Task<Result<ForkResult, String>> {
        let category = self.state.category_of_room(into.unwrap_or(room));
        self.request(Request::ForkRoom { room, through, into, agents, only_agent }, cx, expect!(Response::Forked(f) => f), move |s, f, cx| {
            let r = f.room;
            let known = s.state.channel(r.channel).is_some() && r.thread.is_none_or(|t| s.state.thread(r.channel, t).is_some());
            let unknown_agent = f.agents.iter().any(|(_, copy)| !s.state.agents.contains_key(copy));
            if !known && let Some(category) = s.state.category_of_room(r).or(category) {
                // The answer raced ahead of the Channel/Thread events: fetch them.
                s.refresh_category(category, cx).detach();
            }
            if unknown_agent {
                s.load_agents(cx).detach();
            }
            s.select_room(Some(r), cx);
        })
    }

    // ───────────────────────────── project files (read-only) ─────────────────────────────

    /// Every file of the project on `branch` (`None` = main), sorted by path.
    /// Errors are returned, not raised as the store's error.
    pub fn list_files(&mut self, category: CategoryId, branch: Option<String>, cx: &mut Context<Self>) -> Task<Result<Vec<FileEntry>, String>> {
        self.quiet_request(Request::ListFiles { category, branch }, cx, expect!(Response::Files(f) => f))
    }

    /// One project file (text capped at `max_bytes`, default 1 MiB; binary
    /// files have no text). Errors are returned, not raised.
    pub fn read_file(
        &mut self,
        category: CategoryId,
        path: String,
        branch: Option<String>,
        max_bytes: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Task<Result<FileContents, String>> {
        self.quiet_request(Request::ReadFile { category, path, branch, max_bytes }, cx, expect!(Response::FileContents(f) => f))
    }

    /// Symbols defined in one file, in source order. Errors are returned, not raised.
    pub fn outline(&mut self, category: CategoryId, path: String, cx: &mut Context<Self>) -> Task<Result<Vec<SymbolHit>, String>> {
        self.quiet_request(Request::Outline { category, path }, cx, expect!(Response::Symbols(s) => s))
    }

    // ───────────────────────────── UI preferences ─────────────────────────────

    /// Provider preselected when spawning (persisted).
    pub fn set_preferred_provider(&mut self, provider: Option<ProviderId>, cx: &mut Context<Self>) {
        if self.state.update_prefs(|p| p.preferred_provider = provider.clone()) {
            self.persist_setting(PREFERRED_PROVIDER_SETTING, serde_json::to_value(&provider).unwrap_or_default(), cx);
            cx.notify();
        }
    }

    /// Replace the account list; assignments to accounts that are gone are dropped.
    pub fn set_model_accounts(&mut self, accounts: Vec<ModelAccount>, cx: &mut Context<Self>) {
        if self.state.update_prefs(|p| p.set_model_accounts(accounts)) {
            cx.notify();
        }
    }

    /// Run `agent` on account `account` (`None`: the provider's first account).
    pub fn assign_account(&mut self, agent: AgentId, account: Option<usize>, cx: &mut Context<Self>) {
        let changed = self.state.update_prefs(|p| match account {
            Some(id) => {
                p.agent_accounts.insert(agent, id);
            }
            None => {
                p.agent_accounts.remove(&agent);
            }
        });
        if changed {
            cx.notify();
        }
    }

    /// Mark `agent` as "fast" (model picker) or not.
    pub fn set_fast(&mut self, agent: AgentId, fast: bool, cx: &mut Context<Self>) {
        let changed = self.state.update_prefs(|p| {
            if fast {
                p.fast_agents.insert(agent);
            } else {
                p.fast_agents.remove(&agent);
            }
        });
        if changed {
            cx.notify();
        }
    }

    /// Add `model` to the favorites or remove it (persisted). Returns whether it is a favorite now.
    pub fn toggle_favorite_model(&mut self, model: &str, cx: &mut Context<Self>) -> bool {
        let mut now = false;
        self.state.update_prefs(|p| now = p.toggle_favorite(model));
        self.persist_setting(FAVORITE_MODELS_SETTING, serde_json::json!(self.state.prefs.favorite_models), cx);
        cx.notify();
        now
    }

    /// Store a preference setting in the background (failures are logged:
    /// the preference still applies to this session).
    fn persist_setting(&self, key: &str, value: serde_json::Value, cx: &mut Context<Self>) {
        let fut = self.source.call(Request::SetSetting { key: key.to_string(), value });
        let key = key.to_string();
        cx.background_spawn(async move {
            if let Err(e) = fut.await {
                tracing::warn!("mlc-ui-state: saving setting {key}: {e}");
            }
        })
        .detach();
    }

    // ───────────────────────────── permissions ─────────────────────────────

    /// Answer a permission card: Allow once (`allow, Once`), Allow always
    /// (`allow, Agent|Category|Global`) or Deny (`!allow`).
    pub fn resolve_permission(
        &mut self,
        id: PermissionId,
        allow: bool,
        scope: PermissionScope,
        reason: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        self.request(Request::ResolvePermission { id, allow, scope, reason }, cx, expect!(Response::Ok => ()), move |s, _, _| {
            s.state.remove_permission(id);
        })
    }

    pub fn check_command(&mut self, category: CategoryId, command: String, cx: &mut Context<Self>) -> Task<Result<PolicyDecision, String>> {
        self.request(Request::CheckCommand { category, command }, cx, expect!(Response::Decision(d) => d), |_, _, _| {})
    }

    // ───────────────────────────── code index ─────────────────────────────

    pub fn search_symbols(&mut self, category: CategoryId, query: String, limit: u32, cx: &mut Context<Self>) -> Task<Result<Vec<SymbolHit>, String>> {
        self.request(Request::SearchSymbols { category, query, limit }, cx, expect!(Response::Symbols(s) => s), |_, _, _| {})
    }

    pub fn grep(&mut self, category: CategoryId, pattern: String, limit: u32, cx: &mut Context<Self>) -> Task<Result<Vec<GrepHit>, String>> {
        self.request(Request::Grep { category, pattern, limit }, cx, expect!(Response::GrepHits(h) => h), |_, _, _| {})
    }

    /// Returns `(text, tokens)`.
    pub fn repo_map(&mut self, category: CategoryId, budget_tokens: u32, focus: Option<String>, cx: &mut Context<Self>) -> Task<Result<(String, u32), String>> {
        self.request(Request::RepoMap { category, budget_tokens, focus }, cx, expect!(Response::RepoMap { text, tokens } => (text, tokens)), |_, _, _| {})
    }

    pub fn index_stats(&mut self, category: CategoryId, cx: &mut Context<Self>) -> Task<Result<IndexStats, String>> {
        self.request(Request::IndexStats { category }, cx, expect!(Response::IndexStats(s) => s), move |s, st, _| {
            s.state.set_index_stats(category, st.clone())
        })
    }

    pub fn reindex(&mut self, category: CategoryId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.request(Request::Reindex { category }, cx, |_| Ok(()), |_, _, _| {})
    }

    // ───────────────────────────── VCS ─────────────────────────────

    pub fn branches(&mut self, category: CategoryId, cx: &mut Context<Self>) -> Task<Result<Vec<BranchInfo>, String>> {
        self.request(Request::Branches { category }, cx, expect!(Response::Branches(b) => b), |_, _, _| {})
    }

    /// Changesets newest first; `branch: None` = all branches / daemon default.
    pub fn log(&mut self, category: CategoryId, branch: Option<String>, limit: u32, cx: &mut Context<Self>) -> Task<Result<Vec<ChangesetInfo>, String>> {
        self.request(Request::Log { category, branch, limit }, cx, expect!(Response::Log(l) => l), |_, _, _| {})
    }

    pub fn diff(&mut self, category: CategoryId, changeset: ChangesetId, cx: &mut Context<Self>) -> Task<Result<Vec<FileChange>, String>> {
        self.request(Request::Diff { category, changeset }, cx, expect!(Response::Diff(d) => d), |_, _, _| {})
    }

    /// Like [`Self::diff`], but a change that is no longer available (released
    /// by automatic storage upkeep after its history window; chat does not keep
    /// changes alive) resolves to `Ok(None)` instead of an error banner.
    pub fn diff_if_available(
        &mut self,
        category: CategoryId,
        changeset: ChangesetId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<FileChange>>, String>> {
        let fut = self.source.call(Request::Diff { category, changeset });
        cx.spawn(async move |this, cx| {
            let res = match fut.await {
                Ok(Response::Diff(d)) => Ok(Some(d)),
                Ok(other) => Err(format!("unexpected response: {other:?}")),
                Err(e) if is_not_found(&e) => return Ok(None),
                Err(e) => Err(e),
            };
            if let Err(e) = &res {
                let _ = this.update(cx, |store, cx| store.report_error(e.clone(), cx));
            }
            res
        })
    }

    /// Merge `branch` into `into` (default "main"). Returns `(new head, conflicted paths)`.
    pub fn merge(&mut self, category: CategoryId, branch: String, into: Option<String>, cx: &mut Context<Self>) -> Task<Result<(ChangesetId, Vec<String>), String>> {
        self.request(Request::Merge { category, branch, into }, cx, expect!(Response::Merged { head, conflicts, .. } => (head, conflicts)), |_, _, _| {})
    }

    // ── merges waiting for decisions (docs/VCS_FINGERPRINT_PLAN.md §6) ──

    /// Refetch the waiting merges of a category (also kept fresh by events).
    pub fn pending_merges(&mut self, category: CategoryId, cx: &mut Context<Self>) -> Task<Result<Vec<PendingMerge>, String>> {
        self.request(Request::PendingMerges { category }, cx, expect!(Response::PendingMerges(v) => v), move |s, v, _| {
            s.state.set_merges(category, v.clone())
        })
    }

    /// Decide (or, with [`ConflictChoice::Undecided`], undecide) one file of a waiting merge.
    pub fn resolve_file(
        &mut self,
        category: CategoryId,
        merge: String,
        path: String,
        pick: ConflictChoice,
        why: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<PendingMerge, String>> {
        self.request(Request::ResolveFile { category, merge, path, pick, why }, cx, expect!(Response::PendingMerge(m) => m), move |s, m, _| {
            s.state.upsert_merge(category, m.clone())
        })
    }

    /// Contents of one version of a file in a waiting merge ("Show code";
    /// fetched on request only, never kept in the state).
    pub fn show_version(
        &mut self,
        category: CategoryId,
        merge: String,
        path: String,
        candidate: CandidateRef,
        cx: &mut Context<Self>,
    ) -> Task<Result<VersionContents, String>> {
        self.request(Request::ShowVersion { category, merge, path, candidate }, cx, expect!(Response::VersionContents(v) => v), |_, _, _| {})
    }

    /// Land a merge whose files are all decided. When the target moved
    /// meanwhile, the merge may wait again under a new id
    /// ([`FinishedMerge::waiting`]) for the files listed.
    pub fn finish_merge(&mut self, category: CategoryId, merge: String, cx: &mut Context<Self>) -> Task<Result<FinishedMerge, String>> {
        let id = merge.clone();
        self.request(
            Request::FinishMerge { category, merge },
            cx,
            expect!(Response::Merged { head, conflicts, merge } => FinishedMerge { head, conflicts, waiting: merge }),
            move |s, _, _| s.state.remove_merge(category, &id),
        )
    }

    /// Abandon a waiting merge; its target is left as it is.
    pub fn abort_merge(&mut self, category: CategoryId, merge: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let id = merge.clone();
        self.request(Request::AbortMerge { category, merge }, cx, expect!(Response::Ok => ()), move |s, _, _| s.state.remove_merge(category, &id))
    }

    /// Export `branch` (default "main") to the project's git repo. Resolves to the raw response.
    pub fn export_git(&mut self, category: CategoryId, branch: Option<String>, cx: &mut Context<Self>) -> Task<Result<Response, String>> {
        self.request(Request::ExportGit { category, branch }, cx, Ok, |_, _, _| {})
    }

    // ───────────────────────────── auth / models / settings ─────────────────────────────

    pub fn refresh_auth(&mut self, cx: &mut Context<Self>) -> Task<Result<Vec<AuthStatus>, String>> {
        self.request(Request::AuthStatus, cx, expect!(Response::AuthStatus(a) => a), |s, a, _| s.state.set_auth(a.clone()))
    }

    /// Start an OAuth login; resolves to the URL to open in the browser.
    /// Completion arrives as `Event::AuthChanged`.
    pub fn login(&mut self, provider: ProviderId, cx: &mut Context<Self>) -> Task<Result<String, String>> {
        self.request(Request::Login { provider }, cx, expect!(Response::AuthUrl { url } => url), |_, _, _| {})
    }

    pub fn logout(&mut self, provider: ProviderId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.request(Request::Logout { provider: provider.clone() }, cx, expect!(Response::Ok => ()), move |s, _, _| {
            s.state.apply(&Event::AuthChanged(AuthStatus { provider, state: AuthState::SignedOut }));
        })
    }

    /// List models (all providers when `None`; that list is also cached in the state).
    pub fn list_models(&mut self, provider: Option<ProviderId>, cx: &mut Context<Self>) -> Task<Result<Vec<ModelInfo>, String>> {
        let all = provider.is_none();
        self.request(Request::ListModels { provider }, cx, expect!(Response::Models(m) => m), move |s, m, _| {
            if all {
                s.state.set_models(m.clone());
            }
        })
    }

    pub fn get_setting(&mut self, key: String, cx: &mut Context<Self>) -> Task<Result<Option<serde_json::Value>, String>> {
        self.request(Request::GetSetting { key }, cx, expect!(Response::Setting(v) => v), |_, _, _| {})
    }

    pub fn set_setting(&mut self, key: String, value: serde_json::Value, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let written = (key.clone(), value.clone());
        self.request(Request::SetSetting { key, value }, cx, |_| Ok(()), move |s, _, cx| s.capabilities_setting_written(&written.0, &written.1, cx))
    }
    // ───────────────────────────── sub-zero ─────────────────────────────

    /// Refetch the sub-zero slice (processes, budget, daemons, UI builds).
    /// Called on (re)connect. When sub-zero is not reachable (the daemon
    /// answers `Unavailable`) the slice is marked
    /// [`SubzeroLink::Unavailable`] and the task resolves to that error; it
    /// is not reported as an action error.
    pub fn refresh_subzero(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let src = self.source.clone();
        let call = move |request: SzRequest| {
            let f = src.call(Request::Subzero { request });
            async move { f.await.and_then(sz_response) }
        };
        let (procs, budget, daemons, builds, releases) = (
            call(SzRequest::ListProcs { owner: None }),
            call(SzRequest::Budget),
            call(SzRequest::ListDaemons),
            call(SzRequest::ListUiBuilds),
            call(SzRequest::ListReleases),
        );
        cx.spawn(async move |this, cx| {
            let (procs, budget, daemons, builds, releases) = futures::join!(procs, budget, daemons, builds, releases);
            this.update(cx, |s, cx| {
                let before = s.state.revision;
                let out = match procs {
                    Ok(SzResponse::Procs(p)) => {
                        s.state.update_subzero(|sz| sz.set_link(SubzeroLink::Connected) | sz.set_procs(p));
                        if let Ok(SzResponse::Budget(b)) = budget {
                            s.state.update_subzero(|sz| sz.set_budget(Some(b)));
                        }
                        if let Ok(SzResponse::Daemons(d)) = daemons {
                            s.state.update_subzero(|sz| sz.set_daemons(d));
                        }
                        if let Ok(SzResponse::UiBuilds(b)) = builds {
                            s.state.update_subzero(|sz| sz.set_ui_builds(b));
                        }
                        // A sub-zero without releases answers an error: the list stays empty.
                        if let Ok(SzResponse::Releases(r)) = releases {
                            s.state.update_subzero(|sz| sz.set_releases(r));
                        }
                        Ok(())
                    }
                    Ok(other) => {
                        let e = sz_unexpected(other);
                        s.state.update_subzero(|sz| sz.set_link(SubzeroLink::Unavailable(e.clone())));
                        Err(e)
                    }
                    Err(e) => {
                        tracing::debug!("mlc-ui-state: sub-zero not available: {e}");
                        s.state.update_subzero(|sz| sz.set_link(SubzeroLink::Unavailable(e.clone())));
                        Err(e)
                    }
                };
                if s.state.revision != before {
                    cx.notify();
                }
                out
            })
            .map_err(|e| e.to_string())?
        })
    }

    /// Send a sub-zero request; applies the returned entity (if any) and
    /// then `on_ok`; notifies only when the state changed; reports errors.
    fn sz_request<T: 'static>(
        &self,
        request: SzRequest,
        cx: &mut Context<Self>,
        map: impl FnOnce(&SzResponse) -> Result<T, String> + 'static,
        on_ok: impl FnOnce(&mut StoreState, &T) -> bool + 'static,
    ) -> Task<Result<T, String>> {
        let fut = self.source.call(Request::Subzero { request });
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(sz_response);
            this.update(cx, |store, cx| match res {
                Ok(r) => {
                    let before = store.state.revision;
                    let out = map(&r);
                    if let Ok(v) = &out {
                        apply_sz_response(&mut store.state, &r);
                        on_ok(&mut store.state, v);
                    }
                    if store.state.revision != before {
                        cx.notify();
                    }
                    if let Err(e) = &out {
                        store.report_error(e.clone(), cx);
                    }
                    out
                }
                Err(e) => {
                    store.report_error(e.clone(), cx);
                    Err(e)
                }
            })
            .map_err(|e| e.to_string())?
        })
    }

    /// Graduated TERM → KILL of the process group of `key`.
    pub fn sz_kill(&mut self, key: ProcKey, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.sz_request(SzRequest::Kill { key }, cx, |_| Ok(()), |_, _| false)
    }

    /// Push the deadline of `key` out by `by` (e.g. "Extend 10m").
    pub fn sz_extend(&mut self, key: ProcKey, by: Duration, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let by_ms = Some(by.as_millis().min(u64::MAX as u128) as u64);
        self.sz_request(SzRequest::Extend { key, by_ms }, cx, |_| Ok(()), move |s, _| s.update_subzero(|sz| sz.clear_flag(key)))
    }

    /// Acknowledge an overdue / unbounded process so it stops being flagged.
    pub fn sz_ack(&mut self, key: ProcKey, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.sz_request(SzRequest::Extend { key, by_ms: None }, cx, |_| Ok(()), move |s, _| s.update_subzero(|sz| sz.acknowledge(key)))
    }

    /// Write `daemons/<name>.bash` running this process's argv (not enabled).
    /// Resolves to the new daemon when sub-zero returns it.
    pub fn sz_promote(&mut self, key: ProcKey, name: String, cx: &mut Context<Self>) -> Task<Result<Option<DaemonInfo>, String>> {
        self.sz_request(
            SzRequest::PromoteToDaemon { key, name },
            cx,
            |r| match r {
                SzResponse::Daemon(d) => Ok(Some(d.clone())),
                _ => Ok(None),
            },
            |_, _| false,
        )
    }

    /// Change the budget overrides (`subzero/config.toml`).
    pub fn sz_set_budget(&mut self, overrides: BudgetOverrides, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.sz_request(SzRequest::SetBudget { overrides }, cx, |_| Ok(()), |_, _| false)
    }

    pub fn daemon_enable(&mut self, name: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.sz_request(SzRequest::EnableDaemon { name }, cx, |_| Ok(()), |_, _| false)
    }

    pub fn daemon_disable(&mut self, name: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.sz_request(SzRequest::DisableDaemon { name }, cx, |_| Ok(()), |_, _| false)
    }

    pub fn daemon_restart(&mut self, name: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.sz_request(SzRequest::RestartDaemon { name }, cx, |_| Ok(()), |_, _| false)
    }

    /// Make UI build `id` current (sub-zero restarts the UI; 30 s probation).
    pub fn ui_apply(&mut self, id: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.sz_request(SzRequest::ApplyUiBuild { id }, cx, |_| Ok(()), |_, _| false)
    }

    /// Ask sub-zero to restart the UI (the compatibility banner's Relaunch): it re-runs the custom-versus-default
    /// policy for the release that runs now and records no acceptance of a build, unlike `ui_apply`, which pins
    /// the build it names.
    pub fn restart_ui(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.sz_request(SzRequest::RestartUi, cx, |_| Ok(()), |_, _| false)
    }

    /// Switch back to the previous UI build.
    pub fn ui_rollback(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.sz_request(SzRequest::RollbackUi, cx, |_| Ok(()), |_, _| false)
    }

    /// Hide the "Apply new UI" card for candidate `id` (local only).
    pub fn ui_dismiss(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.state.update_subzero(|sz| sz.dismiss_build(id)) {
            cx.notify();
        }
    }

    /// Hide the "UI rolled back" notice (local only).
    pub fn dismiss_rollback_notice(&mut self, cx: &mut Context<Self>) {
        if self.state.update_subzero(|sz| sz.clear_rollback()) {
            cx.notify();
        }
    }
}

/// An RPC error string (`"{code:?}: {message}"`) with code `NotFound`.
pub fn is_not_found(error: &str) -> bool {
    error.starts_with("NotFound:")
}

/// The source does not implement the request: a daemon stub ("not available
/// yet") or an mlcd older than the client ("unsupported request").
pub fn is_unsupported(error: &str) -> bool { error.contains("not available yet") || error.contains("unsupported request") }

/// The request [`AppStore::probe_capabilities`] sends: list the files of a
/// project that cannot exist (the nil id is never generated). Read-only: a
/// current mlcd or the mock answers `NotFound` and does nothing else.
fn capability_probe() -> Request { Request::ListFiles { category: CategoryId::nil(), branch: None } }

/// The answer to [`capability_probe`] comes from an mlcd without the
/// management requests: it could not even decode the request (mlcd's own
/// "unsupported request (…); this mlcd … is older than the client"). The first
/// ten requests came together, so that speaks for all of them (and for the
/// later `SetChannelIcon`, which such an mlcd lacks too). Any other
/// "unsupported" answer speaks only for its own request and is handled when a
/// real request gets it.
fn predates_management(error: &str) -> bool { is_unsupported(error) && error.contains("older than the client") }

/// The built-in coordinator (can't be renamed or removed).
pub(crate) fn is_builtin(agent: &AgentInfo) -> bool { mlc_protocol::mention::handle(&agent.spec.name) == mlc_protocol::lifecycle::CHORDINATOR }

/// "this project", "this message", … for error texts.
pub(crate) fn surface_noun(target: &Surface) -> &'static str {
    match target {
        Surface::Project(_) => "this project",
        Surface::Room(_) | Surface::Forum(_) => "this room",
        Surface::Agent(_) => "this agent",
        Surface::Message(..) => "this message",
        Surface::Symbol(..) => "a symbol",
        Surface::Change(_) => "a change",
        Surface::Code(..) | Surface::Editor => "code",
        Surface::Workspace | Surface::Create | Surface::Tab | Surface::Layout | Surface::Providers | Surface::Settings(_) => "this",
    }
}

#[cfg(test)]
mod not_found_tests {
    use super::is_not_found;
    use mlc_protocol::{ErrorCode, RpcError};

    #[test]
    fn recognizes_the_rpc_not_found_code() {
        assert!(is_not_found(&RpcError::new(ErrorCode::NotFound, "changeset abc").to_string()));
        assert!(!is_not_found(&RpcError::new(ErrorCode::Internal, "NotFound: nope").to_string()));
        assert!(!is_not_found("connection to mlcd lost"));
    }
}

#[cfg(test)]
mod probe_tests {
    use super::{capability_probe, predates_management};
    use crate::state::ManageAction;
    use mlc_protocol::RpcError;

    #[test]
    fn only_an_mlcd_that_cannot_decode_the_probe_predates_management() {
        // mlc-daemon/src/server.rs, for a request variant it does not know.
        let older = RpcError::bad_request("unsupported request (unknown variant `list_files`); this mlcd 0.1.0 is older than the client");
        assert!(predates_management(&older.to_string()));
        for other in ["BadRequest: unsupported request", "BadRequest: not available yet in this mlcd", "NotFound: category not found", "connection to mlcd lost"] {
            assert!(!predates_management(other), "{other}");
        }
    }

    #[test]
    fn the_probe_is_a_management_request() {
        assert_eq!(ManageAction::of(&capability_probe()), Some(ManageAction::ListFiles));
        assert_eq!(ManageAction::ALL.iter().collect::<std::collections::HashSet<_>>().len(), ManageAction::ALL.len());
    }
}
