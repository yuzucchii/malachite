//! [`AppStore`]: the GPUI entity every view reads from.
//!
//! It owns a [`StoreState`] (plain data + reducer, see `state.rs`), a
//! [`DataSource`] and a foreground task that drains the source's event channel
//! (batched, never blocking) and applies events. Actions send requests through
//! the source and return `Task<Result<T, String>>`; successful results are
//! also applied to the state immediately (events that follow are idempotent).

use crate::source::{ConnectionState, DataSource, SourceEvent};
use crate::state::{Followup, HISTORY_PAGE, REFRESH_PAGE, StoreState};
use futures::StreamExt;
use gpui::{App, AppContext, Context, Entity, EventEmitter, Global, Task};
use mlc_protocol::*;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;

/// Events emitted by [`AppStore`] (subscribe with `cx.subscribe`).
#[derive(Clone, Debug, PartialEq)]
pub enum StoreEvent {
    /// The selected room changed.
    SelectionChanged(Option<Room>),
    /// The data source connection changed.
    Connection(ConnectionState),
    /// An action or fetch failed (suitable for a toast).
    Error(String),
}

/// Global handle to the app's store (set by [`AppStore::init`]).
pub struct GlobalAppStore(pub Entity<AppStore>);
impl Global for GlobalAppStore {}

/// The UI view-model entity. Derefs to [`StoreState`] for reads:
/// `store.read(cx).categories`, `store.read(cx).room_title(room)`, …
pub struct AppStore {
    source: Arc<dyn DataSource>,
    state: StoreState,
    _events: Task<()>,
}

impl EventEmitter<StoreEvent> for AppStore {}

impl Deref for AppStore {
    type Target = StoreState;
    fn deref(&self) -> &StoreState { &self.state }
}

fn unexpected(r: Response) -> String { format!("unexpected response: {r:?}") }

/// `expect!(Response::X(v) => v)` builds a `Response -> Result<T, String>` mapper.
macro_rules! expect {
    ($pat:pat => $e:expr) => {
        |r: Response| match r {
            $pat => Ok($e),
            other => Err(unexpected(other)),
        }
    };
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
        // Start as `Connecting`: the first item of the event channel is the
        // current connection state, and the transition into `Connected` is what
        // triggers the initial fetch.
        let state = StoreState::default();
        AppStore { source, state, _events: events }
    }

    /// Read access to the plain state (also available through `Deref`).
    pub fn state(&self) -> &StoreState { &self.state }

    pub fn source(&self) -> &Arc<dyn DataSource> { &self.source }

    pub fn connection(&self) -> &ConnectionState { &self.state.connection }

    /// "mock" or "daemon".
    pub fn source_name(&self) -> &'static str { self.source.name() }

    fn handle_source_events(&mut self, batch: Vec<SourceEvent>, cx: &mut Context<Self>) {
        let mut refetch = false;
        let mut refresh: Vec<(Room, MessageId)> = Vec::new();
        for ev in batch {
            match ev {
                SourceEvent::Connection(state) => {
                    if self.state.set_connection(state.clone()) {
                        refetch = true;
                    }
                    cx.emit(StoreEvent::Connection(state));
                }
                SourceEvent::Event(ev) => match self.state.apply(&ev) {
                    Followup::None => {}
                    Followup::RefetchAll => refetch = true,
                    Followup::RefetchMessage { room, id } => {
                        if !refresh.contains(&(room, id)) {
                            refresh.push((room, id));
                        }
                    }
                },
            }
        }
        if refetch {
            self.refetch_all(cx);
        }
        for (room, id) in refresh {
            self.refetch_message(room, id, cx);
        }
        cx.notify();
    }

    fn report_error(&mut self, error: String, cx: &mut Context<Self>) {
        tracing::warn!("mlc-ui-state: {error}");
        self.state.last_error = Some(error.clone());
        cx.emit(StoreEvent::Error(error));
        cx.notify();
    }

    pub fn clear_error(&mut self, cx: &mut Context<Self>) {
        self.state.last_error = None;
        cx.notify();
    }

    /// Generic request helper: maps the response, applies `on_ok` to the
    /// store on success and records errors.
    fn request<T: 'static>(
        &self,
        req: Request,
        cx: &mut Context<Self>,
        map: impl FnOnce(Response) -> Result<T, String> + 'static,
        on_ok: impl FnOnce(&mut Self, &T, &mut Context<Self>) + 'static,
    ) -> Task<Result<T, String>> {
        let fut = self.source.call(req);
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(map);
            let _ = this.update(cx, |store, cx| match &res {
                Ok(v) => {
                    on_ok(store, v, cx);
                    cx.notify();
                }
                Err(e) => store.report_error(e.clone(), cx),
            });
            res
        })
    }

    /// Escape hatch: send any request; errors are reported like other actions.
    pub fn call(&self, req: Request, cx: &mut Context<Self>) -> Task<Result<Response, String>> {
        self.request(req, cx, Ok, |_, _, _| {})
    }

    // ───────────────────────────── (re)fetching ─────────────────────────────

    /// Refetch categories, channels, threads, agents, permissions, auth and
    /// models, then reload every room whose history had been requested.
    /// Called automatically on (re)connect and on `Event::Lagged`.
    pub fn refetch_all(&mut self, cx: &mut Context<Self>) {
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
            let (agents, perms, auth, models) = futures::join!(
                src.call(Request::ListAgents { category: None }),
                src.call(Request::ListPermissions { category: None }),
                src.call(Request::AuthStatus),
                src.call(Request::ListModels { provider: None }),
            );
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
                    if s.state.channel(r.channel).is_some() {
                        s.ensure_history(r, cx);
                    }
                }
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

    /// Select a room (or none), clear its unread count and lazily load its history.
    pub fn select_room(&mut self, room: Option<Room>, cx: &mut Context<Self>) {
        if self.state.selected_room == room {
            if let Some(r) = room {
                self.ensure_history(r, cx);
            }
            return;
        }
        self.state.select_room(room);
        if let Some(r) = room {
            self.ensure_history(r, cx);
        }
        cx.emit(StoreEvent::SelectionChanged(room));
        cx.notify();
    }

    pub fn select_category(&mut self, category: Option<CategoryId>, cx: &mut Context<Self>) {
        self.state.select_category(category);
        cx.notify();
    }

    /// Fetch the newest history page of `room` if it was never loaded. Views
    /// showing a room that is not the selection should call this once.
    pub fn ensure_history(&mut self, room: Room, cx: &mut Context<Self>) {
        if !self.state.begin_history_load(room) {
            return;
        }
        cx.notify();
        let fut = self.source.call(Request::History { room, before: None, limit: HISTORY_PAGE });
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(expect!(Response::Messages(m) => m));
            let _ = this.update(cx, |s, cx| {
                match res {
                    Ok(page) => {
                        for id in s.state.finish_history_load(room, page, HISTORY_PAGE) {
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

    /// Replace message `id` of `room` with the server's copy (used for
    /// streamed messages whose live content may have raced a history load).
    pub fn refetch_message(&mut self, room: Room, id: MessageId, cx: &mut Context<Self>) {
        let before = self.state.refetch_cursor(room, id);
        let fut = self.source.call(Request::History { room, before, limit: REFRESH_PAGE });
        cx.spawn(async move |this, cx| {
            match fut.await.and_then(expect!(Response::Messages(m) => m)) {
                Ok(page) => {
                    let _ = this.update(cx, |s, cx| {
                        s.state.apply_refreshed(room, page);
                        cx.notify();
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
        let Some(before) = self.state.begin_load_older(room) else { return Task::ready(Ok(0)) };
        cx.notify();
        let fut = self.source.call(Request::History { room, before: Some(before), limit: HISTORY_PAGE });
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(expect!(Response::Messages(m) => m));
            this.update(cx, |s, cx| {
                let out = match res {
                    Ok(page) => Ok(s.state.finish_load_older(room, page, HISTORY_PAGE)),
                    Err(e) => {
                        if let Some(h) = s.state.rooms.get_mut(&room) {
                            h.loading_older = false;
                            h.error = Some(e.clone());
                        }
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

    pub fn delete_channel(&mut self, id: ChannelId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let category = self.state.channel(id).map(|c| c.category).unwrap_or_else(CategoryId::nil);
        self.request(Request::DeleteChannel { id }, cx, expect!(Response::Ok => ()), move |s, _, cx| {
            let had_selection = s.state.selected_room.is_some();
            s.state.apply(&Event::ChannelDeleted { id, category });
            if had_selection && s.state.selected_room.is_none() {
                cx.emit(StoreEvent::SelectionChanged(None));
            }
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
            if let Some(a) = s.state.agents.get_mut(&id) {
                a.state = AgentState::Stopped;
            }
        })
    }

    pub fn set_permission_mode(&mut self, agent: AgentId, mode: PermissionMode, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.request(Request::SetPermissionMode { agent, mode }, cx, expect!(Response::Ok => ()), move |s, _, _| {
            if let Some(a) = s.state.agents.get_mut(&agent) {
                a.spec.permission_mode = mode;
            }
        })
    }

    /// Refetch agents (all categories).
    pub fn load_agents(&mut self, cx: &mut Context<Self>) -> Task<Result<Vec<AgentInfo>, String>> {
        self.request(Request::ListAgents { category: None }, cx, expect!(Response::Agents(a) => a), |s, a, _| s.state.set_agents(None, a.clone()))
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
            s.state.permissions.remove(&id);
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

    /// Merge `branch` into `into` (default "main"). Returns `(new head, conflicted paths)`.
    pub fn merge(&mut self, category: CategoryId, branch: String, into: Option<String>, cx: &mut Context<Self>) -> Task<Result<(ChangesetId, Vec<String>), String>> {
        self.request(Request::Merge { category, branch, into }, cx, expect!(Response::Merged { head, conflicts } => (head, conflicts)), |_, _, _| {})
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
        self.request(Request::SetSetting { key, value }, cx, |_| Ok(()), |_, _, _| {})
    }
}
