//! [`ChatWidget`]: header, virtualized timeline / trajectory and composer for one room.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, FocusHandle, Focusable, FollowMode, IntoElement, ListAlignment,
    ListOffset, ListState, Render, SharedString, Subscription, Window, div, list, prelude::*, px,
};
use mlc_protocol::*;
use mlc_ui_kit::{
    Button, ButtonSize, Chip, IconButton, InputEvent, Label, LabelColor, MarkdownDoc, StatusDot, DotStatus, Tabs, TextArea, TextInput,
    icons,
};
use mlc_ui_state::{AppStore, LoadState, RoomInterest, StoreState};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};

use crate::merge::{self, FileKey, ShownCode};
use crate::model::{self, PartRow, Row, RowKind, ToolStatus, TrajectoryEntry, TrajectoryKind};
use crate::parts::{self, part_id};

// Agentic composer: `/` commands, `@` autocomplete, mention notices, attachments (C4).
mod composer;
// Attachment rows and saving (C5).
mod attachments;
pub use attachments::{AttachmentRender, FileState, IMAGE_SELECTOR, SaveState, TEXT_SELECTOR, TEXT_TOGGLE_SELECTOR, download_selector};
pub use composer::{AttachmentState, CommandOutcome, CommandStatus, MAX_MENTION_SUGGESTIONS, Notice, PASTE_INLINE_MAX, PendingAttachment, Suggestions};

/// Which tab of the chat widget is visible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChatTab {
    #[default]
    Chat,
    Trajectory,
}

/// Chat view of one room. Follows `AppStore::selected_room` unless created
/// with a pinned room (`{"room": Room}` state or [`ChatWidget::for_room`]).
///
/// It holds a [`RoomInterest`] for the room it shows, so the room's history
/// stays in the store exactly as long as the widget exists (the dock drops
/// hidden widgets and recreates them from [`Widget::save_state`]).
pub struct ChatWidget {
    store: Entity<AppStore>,
    pinned: Option<Room>,
    room: Option<Room>,
    /// Keeps `room`'s history loaded while this widget lives.
    interest: Option<RoomInterest>,
    tab: ChatTab,
    rows: Vec<Row>,
    trajectory: Vec<TrajectoryEntry>,
    list: ListState,
    traj_list: ListState,
    /// `RoomHistory::revision` the rows were built from (`None` = not built).
    synced_room_rev: Option<Option<u64>>,
    /// `StoreState::meta_revision` last rendered (header, agent, permissions).
    synced_meta: Option<u64>,
    /// Markdown per text part, validated by the text's (length, hash).
    md_cache: HashMap<(MessageId, usize), (TextKey, Arc<MarkdownDoc>)>,
    /// Parts whose collapsible (reasoning / tool) is expanded.
    open_parts: HashSet<(MessageId, usize)>,
    /// Reasoning part indices of streaming messages: the store drops them
    /// when the message finishes, so `open_parts` is re-indexed then.
    streaming_reasoning: HashMap<MessageId, Vec<usize>>,
    /// Permission requests with a resolution in flight.
    resolving: HashSet<PermissionId>,
    /// Merge cards: open "choose another" lists, shown code, requests in flight.
    merge_ui: merge::MergeUi,
    composer: Entity<TextInput>,
    /// Suggestions, command answers, mention notices, pending attachments.
    assist: composer::Assist,
    /// Fetched attachment files and saves in progress.
    attachments: attachments::AttachmentUi,
    error: Option<String>,
    placeholder: String,
    _subscriptions: Vec<Subscription>,
}

impl ChatWidget {
    /// Build from saved state: `{"room": Room}` pins the widget to a room
    /// (absent / `null` follows the store's selected room); `"tab":
    /// "trajectory"` and `"draft"` (unsent composer text) are restored too.
    pub fn new(state: Value, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::build(crate::parse_room(&state), window, cx);
        if state.get("tab").and_then(Value::as_str) == Some("trajectory") {
            this.tab = ChatTab::Trajectory;
        }
        if let Some(draft) = state.get("draft").and_then(Value::as_str).filter(|d| !d.is_empty()) {
            let draft = draft.to_string();
            this.composer.update(cx, |c, cx| {
                c.set_text(draft, cx);
                c.move_cursor_to_end(cx);
            });
        }
        this
    }

    /// A chat widget pinned to `room`.
    pub fn for_room(room: Room, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(Some(room), window, cx)
    }

    fn build(pinned: Option<Room>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let composer = cx.new(|cx| TextArea::multi_line(cx).placeholder("Message…").rows(1, 10));
        let mut subs = Vec::new();
        // Re-render only when what this widget shows changed: its room's
        // history or the navigation metadata (title, agent, permissions,
        // connection). Other rooms' streams and sub-zero updates are skipped.
        subs.push(cx.observe(&store, |this, _, cx| {
            if this.sync(cx) {
                cx.notify();
            }
        }));
        subs.push(cx.subscribe(&composer, |this, _input, ev: &InputEvent, cx| match ev {
            InputEvent::Submit(text) => {
                this.send_text(text.clone(), true, cx);
            }
            InputEvent::Changed => this.composer_changed(cx),
        }));
        // Decoded attachment images belong to this widget.
        subs.push(cx.on_release(|this, cx| this.attachments.clear(cx)));

        let list = ListState::new(0, ListAlignment::Bottom, px(600.));
        list.set_follow_mode(FollowMode::Tail);
        let weak = cx.entity().downgrade();
        list.set_scroll_handler(move |ev, _window, cx| {
            if ev.visible_range.start == 0 {
                let _ = weak.update(cx, |this, cx| this.load_older(cx));
            }
        });
        let traj_list = ListState::new(0, ListAlignment::Top, px(400.));

        let mut this = Self {
            store,
            pinned,
            room: None,
            interest: None,
            tab: ChatTab::Chat,
            rows: Vec::new(),
            trajectory: Vec::new(),
            list,
            traj_list,
            synced_room_rev: None,
            synced_meta: None,
            md_cache: HashMap::new(),
            open_parts: HashSet::new(),
            streaming_reasoning: HashMap::new(),
            resolving: HashSet::new(),
            merge_ui: merge::MergeUi::default(),
            composer,
            assist: Default::default(),
            attachments: Default::default(),
            error: None,
            placeholder: String::new(),
            _subscriptions: subs,
        };
        this.sync(cx);
        this.init_assist(cx);
        this
    }

    /// The room currently shown.
    pub fn room(&self) -> Option<Room> { self.room }

    pub fn tab(&self) -> ChatTab { self.tab }

    pub fn set_tab(&mut self, tab: ChatTab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            cx.notify();
        }
    }

    /// Pin to a room (`None` = follow the selected room again).
    pub fn set_pinned_room(&mut self, room: Option<Room>, cx: &mut Context<Self>) {
        self.pinned = room;
        if self.sync(cx) {
            cx.notify();
        }
    }

    pub fn composer(&self) -> &Entity<TextInput> { &self.composer }

    /// Current timeline rows (see [`model::build_rows`]).
    pub fn rows(&self) -> &[Row] { &self.rows }

    /// Current trajectory entries (see [`model::extract_trajectory`]).
    pub fn trajectory(&self) -> &[TrajectoryEntry] { &self.trajectory }

    /// Last action error shown above the composer.
    pub fn error(&self) -> Option<&str> { self.error.as_deref() }

    /// Whether the room's agent is producing a turn (shows the Stop button).
    pub fn is_streaming(&self, cx: &App) -> bool { self.is_busy(cx) }

    /// Pull the room's messages from the store and update rows / list state.
    /// Returns whether anything this widget renders changed (the caller
    /// notifies); a no-op when neither the room's history nor the
    /// navigation metadata changed.
    fn sync(&mut self, cx: &mut Context<Self>) -> bool {
        let room = {
            let s = self.store.read(cx);
            self.pinned.or(s.selected_room)
        };
        let room_changed = room != self.room;
        if room_changed {
            self.room = room;
            self.md_cache.clear();
            self.open_parts.clear();
            self.streaming_reasoning.clear();
            self.resolving.clear();
            self.merge_ui = merge::MergeUi::default();
            self.attachments.clear(cx);
            let category = room.and_then(|r| self.store.read(cx).category_of_room(r));
            self.assist.room_changed(category);
            self.error = None;
            self.synced_room_rev = None;
            let disabled = room.is_none();
            self.composer.update(cx, |c, cx| c.set_disabled(disabled, cx));
            // Watch the new room first, then release the old one (evicted
            // unless something else shows it).
            let interest = room.map(|r| self.store.update(cx, |s, cx| s.watch_room(r, cx)));
            self.interest = interest;
        }
        let (meta, room_rev) = {
            let s = self.store.read(cx);
            (s.meta_revision, room.and_then(|r| s.history(r)).map(|h| h.revision))
        };
        let meta_changed = self.synced_meta != Some(meta);
        self.synced_meta = Some(meta);
        if meta_changed {
            let placeholder = match room {
                Some(r) => format!("Message {}", self.store.read(cx).room_title(r)),
                None => "Select a channel to chat".to_string(),
            };
            if placeholder != self.placeholder {
                self.placeholder = placeholder.clone();
                self.composer.update(cx, |c, cx| c.set_placeholder(placeholder, cx));
            }
            // Drop resolutions that the store already reflects.
            let s = self.store.read(cx);
            self.resolving.retain(|id| s.permissions.contains_key(id));
            let live: HashSet<String> = room.map(|r| s.merges_for_room(r).into_iter().map(|m| m.id.clone()).collect()).unwrap_or_default();
            self.merge_ui.retain(&live);
        }
        if !room_changed && self.synced_room_rev == Some(room_rev) {
            return meta_changed;
        }
        self.synced_room_rev = Some(room_rev);

        let s = self.store.read(cx);
        let (new_rows, trajectory) = match room {
            Some(r) => {
                let msgs = s.messages(r);
                self.reindex_finished_parts(msgs);
                let top = s.history(r).filter(|h| h.load == LoadState::Loaded && !msgs.is_empty()).map(|h| (h.has_more, h.loading_older));
                (model::build_rows(msgs, top), model::extract_trajectory(msgs))
            }
            None => (Vec::new(), Vec::new()),
        };

        if room_changed {
            self.list.reset(new_rows.len());
            self.list.set_follow_mode(FollowMode::Tail);
            self.traj_list.reset(trajectory.len());
        } else {
            if let Some((range, count)) = model::row_splice(&self.rows, &new_rows) {
                let prefix = range.start;
                let top = self.list.logical_scroll_top();
                let keep_in_view = model::prepend_anchor(&self.rows, &range, count, top.item_ix);
                self.list.splice(range, count);
                if let Some(ix) = keep_in_view {
                    self.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
                }
                let changed: Vec<usize> = (0..prefix).filter(|&i| self.rows[i].version != new_rows[i].version).collect();
                for i in changed {
                    self.list.remeasure_items(i..i + 1);
                }
            } else {
                for i in model::changed_rows(&self.rows, &new_rows) {
                    self.list.remeasure_items(i..i + 1);
                }
            }
            if trajectory.len() != self.trajectory.len() || trajectory != self.trajectory {
                let keep = self.trajectory.iter().zip(&trajectory).take_while(|(a, b)| a == b).count();
                self.traj_list.splice(keep..self.trajectory.len(), trajectory.len() - keep);
            }
        }
        // Forget markdown of messages that are gone.
        if self.md_cache.len() > 4 * new_rows.len() + 64 {
            let live: HashSet<(MessageId, usize)> =
                new_rows.iter().filter_map(|r| if let model::RowKey::Part(m, p) = r.key { Some((m, p)) } else { None }).collect();
            self.md_cache.retain(|k, _| live.contains(k));
        }
        self.rows = new_rows;
        self.trajectory = trajectory;
        true
    }

    /// The store drops a message's reasoning parts when it finishes, which
    /// shifts the indices of the parts after them: carry the expanded state
    /// of those parts over.
    fn reindex_finished_parts(&mut self, msgs: &[Message]) {
        let mut streaming: HashMap<MessageId, Vec<usize>> = HashMap::new();
        for m in msgs.iter().filter(|m| m.status == MessageStatus::Streaming) {
            let ixs: Vec<usize> = m.parts.iter().enumerate().filter(|(_, p)| matches!(p, Part::Reasoning { .. })).map(|(i, _)| i).collect();
            if !ixs.is_empty() {
                streaming.insert(m.id, ixs);
            }
        }
        let before = std::mem::replace(&mut self.streaming_reasoning, streaming);
        for (id, removed) in before {
            if self.streaming_reasoning.contains_key(&id) {
                continue;
            }
            // Shift only when the parts were really removed. The daemon path
            // blanks them in place (empty text at the same index, indices
            // unchanged); the mock source removes them.
            let stripped = msgs.iter().rev().find(|m| m.id == id).is_some_and(|m| {
                let none_left = !m.parts.iter().any(|p| matches!(p, Part::Reasoning { .. }));
                let blanked = removed.iter().all(|&i| matches!(m.parts.get(i), Some(Part::Text { text }) if text.is_empty()));
                none_left && !blanked
            });
            if !stripped {
                continue;
            }
            let open: Vec<usize> = self.open_parts.iter().filter(|k| k.0 == id).map(|k| k.1).collect();
            self.open_parts.retain(|k| k.0 != id);
            for ix in open.into_iter().filter(|ix| !removed.contains(ix)) {
                let shift = removed.iter().filter(|&&r| r < ix).count();
                self.open_parts.insert((id, ix - shift));
            }
        }
    }

    fn markdown(&mut self, msg: MessageId, part: usize, text: &str) -> Arc<MarkdownDoc> {
        let key = text_key(text);
        if let Some((k, doc)) = self.md_cache.get(&(msg, part))
            && *k == key
        {
            return doc.clone();
        }
        let doc = Arc::new(MarkdownDoc::parse(text));
        self.md_cache.insert((msg, part), (key, doc.clone()));
        doc
    }

    fn agent(&self, cx: &App) -> Option<AgentInfo> {
        let r = self.room?;
        self.store.read(cx).agent_in_room(r).cloned()
    }

    fn is_busy(&self, cx: &App) -> bool {
        let Some(r) = self.room else { return false };
        let s = self.store.read(cx);
        s.messages(r).iter().rev().take(8).any(|m| m.status == MessageStatus::Streaming)
            || s.agent_in_room(r).is_some_and(|a| matches!(a.state, AgentState::Thinking | AgentState::RunningTool { .. }))
    }

    /// Send `text` to the room as the human. Returns whether it was accepted
    /// (non-empty, a room is shown and the data source is connected); failures
    /// surface in the error banner. The composer is not touched.
    pub fn send_message(&mut self, text: String, cx: &mut Context<Self>) -> bool { self.send_text(text, false, cx) }

    /// Send the composer's content (Send button / Enter). The composer is
    /// cleared right away; if the send fails its text is put back so nothing
    /// typed is ever lost. Nothing is sent (and the text stays) while the data
    /// source is not connected.
    pub fn send_from_composer(&mut self, cx: &mut Context<Self>) -> bool {
        let text = self.composer.read(cx).text().to_string();
        self.send_text(text, true, cx)
    }

    /// Put text of a failed send back into the composer (before anything typed since).
    fn restore_unsent(&mut self, text: &str, cx: &mut Context<Self>) {
        self.composer.update(cx, |c, cx| {
            let current = c.text().to_string();
            let restored = if current.trim().is_empty() { text.to_string() } else { format!("{text}\n{current}") };
            c.set_text(restored, cx);
            c.move_cursor_to_end(cx);
        });
    }

    /// Cancel the turn currently streaming in the room.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.room else { return };
        let task = self.store.update(cx, |s, cx| s.cancel_room(room, cx));
        self.report(task, "Stop failed", cx);
    }

    /// Fetch the previous history page (no-op when everything is loaded).
    pub fn load_older(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.room else { return };
        let can = self.store.read(cx).history(room).is_some_and(|h| h.load == LoadState::Loaded && h.has_more && !h.loading_older);
        if can {
            let task = self.store.update(cx, |s, cx| s.load_older(room, cx));
            task.detach();
        }
    }

    /// Cycle the room agent's permission mode ReadOnly → WorkspaceWrite → FullAuto.
    pub fn cycle_permission_mode(&mut self, cx: &mut Context<Self>) {
        let Some(agent) = self.agent(cx) else { return };
        let next = model::next_mode(agent.spec.permission_mode);
        let task = self.store.update(cx, |s, cx| s.set_permission_mode(agent.id, next, cx));
        self.report(task, "Could not change mode", cx);
    }

    /// Answer a permission card (Allow once = `true, Once`; Allow always = `true, Category`; Deny = `false, _`).
    pub fn resolve_permission(&mut self, request: PermissionId, allow: bool, scope: PermissionScope, cx: &mut Context<Self>) {
        if !self.resolving.insert(request) {
            return;
        }
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.resolve_permission(request, allow, scope, None, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.resolving.remove(&request);
                if let Err(e) = res {
                    this.error = Some(format!("Could not answer the permission request: {e}"));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn report<T: 'static>(&mut self, task: gpui::Task<Result<T, String>>, what: &'static str, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            if let Err(e) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(format!("{what}: {e}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn toggle_part(&mut self, key: (MessageId, usize), open: bool, cx: &mut Context<Self>) {
        if open {
            self.open_parts.insert(key);
        } else {
            self.open_parts.remove(&key);
        }
        if let Some(ix) = self.rows.iter().position(|r| r.key == model::RowKey::Part(key.0, key.1)) {
            // Expanding a row is user-driven: keep the viewport where it is.
            self.list.pause_following_tail();
            self.list.remeasure_items(ix..ix + 1);
        }
        cx.notify();
    }

    fn reveal_part(&mut self, msg: MessageId, part: Option<usize>, cx: &mut Context<Self>) {
        let ix = self.rows.iter().position(|r| match (r.key, part) {
            (model::RowKey::Part(m, p), Some(want)) => m == msg && p == want,
            (model::RowKey::Header(m), None) | (model::RowKey::Part(m, _), None) | (model::RowKey::Status(m), None) => m == msg,
            _ => false,
        });
        self.tab = ChatTab::Chat;
        if let Some(ix) = ix {
            if let Some(p) = part {
                self.open_parts.insert((msg, p));
                self.list.remeasure_items(ix..ix + 1);
            }
            self.list.scroll_to_reveal_item(ix);
        }
        cx.notify();
    }

    // ───────────────────────────── rendering ─────────────────────────────

    fn busy_label(state: Option<&AgentState>) -> String {
        match state {
            Some(AgentState::RunningTool { name }) => format!("Running {name}…"),
            Some(AgentState::AwaitingPermission { .. }) => "Waiting for permission…".into(),
            _ => "Thinking…".into(),
        }
    }

    fn render_row(&mut self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let (Some(row), Some(room)) = (self.rows.get(ix).cloned(), self.room) else { return div().into_any_element() };
        let entity = cx.entity().downgrade();
        match row.kind {
            RowKind::Top { has_more, loading } => {
                let title = self.store.read(cx).room_title(room);
                let weak = entity.clone();
                parts::top(has_more, loading, &title, Rc::new(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.load_older(cx));
                }), cx)
            }
            RowKind::Empty => {
                let s = self.store.read(cx);
                let h = s.history(room);
                let loading = h.is_none_or(|h| h.load != LoadState::Loaded);
                let error = h.and_then(|h| h.error.clone());
                parts::empty(loading && error.is_none(), error.as_deref(), cx)
            }
            RowKind::Header { author, created_ms, .. } => {
                let name = self.store.read(cx).author_name(author);
                parts::header(&name, author, created_ms, cx)
            }
            RowKind::Status { msg_ix, status } => {
                let s = self.store.read(cx);
                let Some(m) = s.messages(room).get(msg_ix) else { return div().into_any_element() };
                let label = Self::busy_label(match m.author {
                    Author::Agent(a) => s.agents.get(&a).map(|a| &a.state),
                    _ => None,
                });
                parts::status(part_id("status", m.id, 0), &status, &label, cx)
            }
            RowKind::Part { msg_ix, part_ix, row: part_row } => self.render_part(room, msg_ix, part_ix, part_row, entity, cx),
        }
    }

    fn render_part(
        &mut self,
        room: Room,
        msg_ix: usize,
        part_ix: usize,
        row: PartRow,
        entity: gpui::WeakEntity<Self>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = self.store.clone();
        let s = store.read(cx);
        let msgs = s.messages(room);
        let Some(m) = msgs.get(msg_ix) else { return div().into_any_element() };
        let Some(part) = m.parts.get(part_ix) else { return div().into_any_element() };
        let msg_id = m.id;
        let key = (msg_id, part_ix);
        let open = self.open_parts.contains(&key);
        let toggle = {
            let weak = entity.clone();
            Rc::new(move |v: &bool, _: &mut Window, cx: &mut App| {
                let v = *v;
                let _ = weak.update(cx, |this, cx| this.toggle_part(key, v, cx));
            })
        };
        match (part, row) {
            (Part::Text { text }, _) => {
                let text = text.clone();
                let raw = crate::attachment::message_raw_text(m);
                let doc = self.markdown(msg_id, part_ix, &text);
                parts::text(part_id("md", msg_id, part_ix), doc, Some((part_id("copy-msg", msg_id, part_ix), raw.into())), cx)
            }
            (Part::Reasoning { text }, PartRow::Reasoning { streaming }) => {
                parts::reasoning(part_id("reason", msg_id, part_ix), text, streaming, open, toggle, cx)
            }
            (Part::ToolCall { name, input, .. }, PartRow::ToolCall { result, running }) => {
                let result = result.and_then(|(rm, rp)| match msgs.get(rm).and_then(|m| m.parts.get(rp)) {
                    Some(Part::ToolResult { output, is_error, .. }) => Some((output.as_str(), *is_error)),
                    _ => None,
                });
                parts::tool_call(
                    parts::ToolView { id: part_id("tool", msg_id, part_ix), name, input, result, running, open },
                    toggle,
                    cx,
                )
            }
            (Part::ToolResult { output, is_error, .. }, _) => {
                parts::orphan_result(part_id("result", msg_id, part_ix), output, *is_error, open, toggle, cx)
            }
            (Part::ContextInjected { summary, tokens }, _) => parts::context(summary, *tokens, cx),
            (Part::Commit { changeset, summary, files_changed }, _) => parts::commit(*changeset, summary, *files_changed, cx),
            (Part::Permission { request }, _) => {
                // A pending part whose request the store no longer lists (and whose
                // turn is over) cannot be answered any more.
                let request = request.clone();
                let actionable = request.resolution != PermissionResolution::Pending
                    || s.permissions.contains_key(&request.id)
                    || self.resolving.contains(&request.id)
                    || m.status == MessageStatus::Streaming;
                let resolving = self.resolving.contains(&request.id);
                let id = request.id;
                let weak = entity.clone();
                parts::permission(
                    &request,
                    resolving,
                    actionable,
                    Rc::new(move |allow, scope, _, cx| {
                        let _ = weak.update(cx, |this, cx| this.resolve_permission(id, allow, scope, cx));
                    }),
                    cx,
                )
            }
            (Part::Usage { input_tokens, output_tokens, cached_tokens }, _) => {
                parts::usage(*input_tokens, *output_tokens, *cached_tokens, cx)
            }
            (Part::Attachment { attachment }, _) => {
                let attachment = attachment.clone();
                // A message of attachments only: its first one carries "Copy message".
                let first = m.parts.iter().position(|p| matches!(p, Part::Attachment { .. })) == Some(part_ix);
                let copy = first
                    .then(|| crate::attachment::attachment_only_copy_text(m))
                    .filter(|t| !t.is_empty())
                    .map(|t| (part_id("copy-msg", msg_id, part_ix), SharedString::from(t)));
                self.render_attachment(attachment, key, copy, cx)
            }
            _ => div().into_any_element(),
        }
    }

    fn render_trajectory_row(&mut self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(entry) = self.trajectory.get(ix).cloned() else { return div().into_any_element() };
        let t = cx.theme();
        let c = &t.colors;
        let (glyph, color, title, detail): (&str, gpui::Hsla, String, Option<String>) = match &entry.kind {
            TrajectoryKind::Prompt { text } => (icons::USER, c.accent, text.clone(), None),
            TrajectoryKind::Tool { name, summary, status, output_preview, .. } => {
                let color = match status {
                    ToolStatus::Running => c.accent,
                    ToolStatus::Ok => c.success,
                    ToolStatus::Error => c.danger,
                    ToolStatus::NoResult => c.text_faint,
                };
                (icons::TOOL, color, format!("{name}  {summary}"), output_preview.clone())
            }
            TrajectoryKind::Commit { changeset, summary, files_changed } => {
                (icons::COMMIT, c.accent, format!("{} {summary}", changeset.short()), Some(format!("{files_changed} file(s) changed")))
            }
            TrajectoryKind::Context { summary, tokens } => {
                (icons::CONTEXT, c.text_faint, format!("Context injected · {} tokens", model::compact_count(*tokens as u64)), Some(summary.clone()))
            }
            TrajectoryKind::Permission { subject, resolution } => {
                let (color, state) = match resolution {
                    PermissionResolution::Pending => (c.warning, "pending"),
                    PermissionResolution::Allowed { .. } => (c.success, "allowed"),
                    PermissionResolution::Denied { .. } => (c.danger, "denied"),
                };
                (icons::LOCK, color, format!("Permission {state}"), Some(subject.clone()))
            }
            TrajectoryKind::TurnEnded { failed } => match failed {
                Some(e) => (icons::ERROR, c.danger, "Turn failed".into(), Some(e.clone())),
                None => (icons::STOP, c.text_faint, "Turn cancelled".into(), None),
            },
        };
        let running = matches!(entry.kind, TrajectoryKind::Tool { status: ToolStatus::Running, .. });
        let is_prompt = matches!(entry.kind, TrajectoryKind::Prompt { .. });
        let mono = matches!(entry.kind, TrajectoryKind::Tool { .. } | TrajectoryKind::Commit { .. });
        let (msg, part) = (entry.msg_id, entry.part_ix);
        let line = c.border;
        let hover = c.hover;
        div()
            .id(ElementId::named_usize("traj", ix))
            .flex()
            .w_full()
            .min_w_0()
            .gap(px(10.))
            .px(px(parts::ROW_PX))
            .when(is_prompt && ix > 0, |d| d.mt(px(10.)))
            .cursor_pointer()
            .hover(move |st| st.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| this.reveal_part(msg, part, cx)))
            .child(div().flex_none().w(px(40.)).pt(px(5.)).text_size(t.metrics.text_xs).text_color(c.text_faint).child(model::clock_time(entry.created_ms)))
            .child(
                div()
                    .flex_none()
                    .w(px(18.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(div().pt(px(3.)).text_color(color).text_size(t.metrics.text_sm).child(glyph))
                    .child(div().flex_1().w(px(1.)).min_h(px(8.)).bg(line)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .py(px(4.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .min_w_0()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(t.metrics.text_sm)
                                    .text_color(if is_prompt { c.text } else { c.text_muted })
                                    .when(is_prompt, |d| d.font_weight(gpui::FontWeight::SEMIBOLD))
                                    .when(mono, |d| d.font_family(t.fonts.mono.clone()))
                                    .child(title),
                            )
                            .when(running, |d| d.child(mlc_ui_kit::Spinner::new(ElementId::named_usize("traj-spin", ix)))),
                    )
                    .when_some(detail.filter(|d| !d.is_empty()), |d, detail| {
                        d.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(t.metrics.text_xs)
                                .text_color(c.text_faint)
                                .when(mono, |d| d.font_family(t.fonts.mono.clone()))
                                .child(model::truncate_chars(model::first_line(&detail), 200)),
                        )
                    }),
            )
            .into_any_element()
    }

    fn mode_chip(&self, agent: &AgentInfo, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let mode = agent.spec.permission_mode;
        let mut chip = Chip::new(model::mode_label(mode))
            .id(id)
            .icon(if mode == PermissionMode::ReadOnly { icons::LOCK } else { icons::SPARK })
            .icon_end(icons::CHEVRON_DOWN)
            .tooltip(format!("Permission mode: {} (click to cycle)", model::mode_label(mode)))
            .on_click(cx.listener(|this, _, _, cx| this.cycle_permission_mode(cx)));
        if let Some(col) = parts::mode_color(mode, cx) {
            chip = chip.color(col);
        }
        chip.into_any_element()
    }

    fn render_header(&self, agent: Option<&AgentInfo>, busy: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let (title, topic) = match self.room {
            Some(r) => {
                let s = self.store.read(cx);
                let topic = if r.thread.is_none() { s.channel(r.channel).and_then(|ch| ch.topic.clone()) } else { None };
                (s.room_title(r), topic)
            }
            None => ("No channel selected".to_string(), None),
        };
        let tab_ix = match self.tab {
            ChatTab::Chat => 0,
            ChatTab::Trajectory => 1,
        };
        let steps = self.trajectory.iter().filter(|e| !matches!(e.kind, TrajectoryKind::Prompt { .. })).count();
        let weak = cx.entity().downgrade();
        let status = agent.map(|a| match &a.state {
            AgentState::Idle => DotStatus::Idle,
            AgentState::Thinking | AgentState::RunningTool { .. } => DotStatus::Busy,
            AgentState::AwaitingPermission { .. } => DotStatus::Waiting,
            AgentState::Stopped | AgentState::Finished { .. } => DotStatus::Offline,
            AgentState::Failed { .. } => DotStatus::Error,
        });
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(10.))
            .h(t.metrics.header_height)
            .px(px(parts::ROW_PX))
            .border_b_1()
            .border_color(c.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_w_0()
                    .child(Label::new(title).bold().size(t.metrics.text_lg).truncate())
                    .when_some(status, |d, st| d.child(StatusDot::new(st).pulse(busy)))
                    .when_some(topic.filter(|t| !t.is_empty()), |d, topic| d.child(Label::faint(topic).small().truncate())),
            )
            .child(div().flex_1())
            .child(
                div().h_full().flex_none().child(
                    Tabs::new("chat-tabs")
                        .item(mlc_ui_kit::TabItem::new("Chat"))
                        .item(mlc_ui_kit::TabItem::new("Trajectory").badge(if steps > 0 { steps.to_string() } else { String::new() }))
                        .selected(tab_ix)
                        .on_select(move |ix, _, cx| {
                            let tab = if *ix == 0 { ChatTab::Chat } else { ChatTab::Trajectory };
                            let _ = weak.update(cx, |this, cx| this.set_tab(tab, cx));
                        }),
                ),
            )
            .when_some(agent, |d, a| {
                d.child(
                    Chip::new(format!("{} · {}", a.spec.provider, a.spec.model))
                        .id("chat-model-chip")
                        .icon(icons::BRAIN)
                        .tooltip(format!("{} on branch {}", a.spec.name, a.branch)),
                )
                .child(self.mode_chip(a, "chat-mode-chip-header", cx))
            })
            .into_any_element()
    }

    /// Pending requests from agents living in this room that no message part
    /// shows (e.g. Claude Code tool asks raised through `AuthorizeTool`), oldest first.
    pub fn loose_permissions(&self, cx: &App) -> Vec<PermissionRequest> {
        let Some(room) = self.room else { return Vec::new() };
        let s = self.store.read(cx);
        let shown: HashSet<PermissionId> = s
            .messages(room)
            .iter()
            .flat_map(|m| m.parts.iter())
            .filter_map(|p| match p {
                Part::Permission { request } => Some(request.id),
                _ => None,
            })
            .collect();
        let mut out: Vec<PermissionRequest> = s
            .permissions
            .values()
            .filter(|p| p.resolution == PermissionResolution::Pending && !shown.contains(&p.id))
            .filter(|p| s.agents.get(&p.agent).is_some_and(|a| a.room == room))
            .cloned()
            .collect();
        out.sort_by_key(|p| (p.created_ms, p.id));
        out
    }

    fn render_loose_permissions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let loose = self.loose_permissions(cx);
        if loose.is_empty() {
            return None;
        }
        let entity = cx.entity().downgrade();
        let mut col = div().flex_none().flex().flex_col().gap(px(6.)).px(px(parts::ROW_PX)).pt(px(6.));
        for request in loose {
            let id = request.id;
            let weak = entity.clone();
            let resolving = self.resolving.contains(&id);
            col = col.child(parts::permission(
                &request,
                resolving,
                true,
                Rc::new(move |allow, scope, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.resolve_permission(id, allow, scope, cx));
                }),
                cx,
            ));
        }
        Some(col.into_any_element())
    }

    // ───────────────────────────── merges waiting for decisions ─────────────────────────────

    /// Merges waiting for decisions that concern this room's agent's branch, oldest first.
    pub fn merges(&self, cx: &App) -> Vec<PendingMerge> {
        let Some(room) = self.room else { return Vec::new() };
        self.store.read(cx).merges_for_room(room).into_iter().cloned().collect()
    }

    /// State of the merge cards (open lists, shown code, requests in flight).
    pub fn merge_ui(&self) -> &merge::MergeUi { &self.merge_ui }

    fn merge_category(&self, cx: &App) -> Option<CategoryId> { self.store.read(cx).category_of_room(self.room?) }

    /// Open or close the "Choose another" list of a decided file.
    pub fn toggle_choosing(&mut self, key: FileKey, cx: &mut Context<Self>) {
        if !self.merge_ui.choosing.remove(&key) {
            self.merge_ui.choosing.insert(key);
        }
        cx.notify();
    }

    /// Keep the version on `side` for a file (a person's decision; no why needed).
    pub fn choose_version(&mut self, key: FileKey, side: CandidateSide, cx: &mut Context<Self>) {
        let Some(category) = self.merge_category(cx) else { return };
        if !self.merge_ui.busy_files.insert(key.clone()) {
            return;
        }
        cx.notify();
        let (merge, path) = key.clone();
        let task = self.store.update(cx, |s, cx| s.resolve_file(category, merge, path, ConflictChoice::Side { side }, String::new(), cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.merge_ui.busy_files.remove(&key);
                match res {
                    Ok(_) => {
                        this.merge_ui.choosing.remove(&key);
                        // What was shown as "the chosen code" is stale now.
                        if this.merge_ui.shown.get(&key).is_some_and(|s| *s.which() == CandidateRef::Decided) {
                            this.merge_ui.shown.remove(&key);
                        }
                    }
                    Err(e) => this.error = Some(format!("Could not choose that version: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Show code": fetch one version of a file (only now), or hide it if shown.
    pub fn show_code(&mut self, key: FileKey, which: CandidateRef, cx: &mut Context<Self>) {
        if self.merge_ui.shown.get(&key).is_some_and(|s| *s.which() == which) {
            self.merge_ui.shown.remove(&key);
            cx.notify();
            return;
        }
        let Some(category) = self.merge_category(cx) else { return };
        self.merge_ui.shown.insert(key.clone(), ShownCode::Loading(which.clone()));
        cx.notify();
        let (merge, path) = key.clone();
        let task = self.store.update(cx, |s, cx| s.show_version(category, merge, path, which.clone(), cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                // Ignore answers for something no longer asked for.
                if this.merge_ui.shown.get(&key).is_some_and(|s| *s == ShownCode::Loading(which.clone())) {
                    let shown = match res {
                        Ok(v) => ShownCode::Ready(which, v),
                        Err(e) => ShownCode::Failed(which, e),
                    };
                    this.merge_ui.shown.insert(key, shown);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Land a merge whose files are all decided.
    pub fn finish_merge(&mut self, merge: String, cx: &mut Context<Self>) { self.merge_action(merge, true, cx) }

    /// Abandon a waiting merge.
    pub fn abandon_merge(&mut self, merge: String, cx: &mut Context<Self>) { self.merge_action(merge, false, cx) }

    fn merge_action(&mut self, merge: String, finish: bool, cx: &mut Context<Self>) {
        let Some(category) = self.merge_category(cx) else { return };
        if !self.merge_ui.busy_merges.insert(merge.clone()) {
            return;
        }
        cx.notify();
        let id = merge.clone();
        let (finishing, abandoning) = if finish {
            (Some(self.store.update(cx, |s, cx| s.finish_merge(category, merge, cx))), None)
        } else {
            (None, Some(self.store.update(cx, |s, cx| s.abort_merge(category, merge, cx))))
        };
        cx.spawn(async move |this, cx| {
            // `Some(files)`: the merge waits again for these files.
            let res: Result<Option<String>, String> = match (finishing, abandoning) {
                (Some(t), _) => t.await.map(|f| f.waiting.map(|_| f.conflicts.join(", "))),
                (_, Some(t)) => t.await.map(|_| None),
                (None, None) => Ok(None),
            };
            let _ = this.update(cx, |this, cx| {
                this.merge_ui.busy_merges.remove(&id);
                match res {
                    Ok(None) => {}
                    Ok(Some(files)) => this.error = Some(format!("The target changed meanwhile; the merge waits again for: {files}")),
                    Err(e) => this.error = Some(format!("Could not {} the merge: {e}", if finish { "finish" } else { "abandon" })),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_merges(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let merges = self.merges(cx);
        if merges.is_empty() {
            return None;
        }
        let weak = cx.entity().downgrade();
        let (w1, w2, w3, w4, w5) = (weak.clone(), weak.clone(), weak.clone(), weak.clone(), weak);
        let actions = merge::MergeActions {
            toggle_choosing: Rc::new(move |k, _, cx| {
                let _ = w1.update(cx, |this, cx| this.toggle_choosing(k, cx));
            }),
            choose: Rc::new(move |(k, side), _, cx| {
                let _ = w2.update(cx, |this, cx| this.choose_version(k, side, cx));
            }),
            show_code: Rc::new(move |(k, which), _, cx| {
                let _ = w3.update(cx, |this, cx| this.show_code(k, which, cx));
            }),
            finish: Rc::new(move |m, _, cx| {
                let _ = w4.update(cx, |this, cx| this.finish_merge(m, cx));
            }),
            abandon: Rc::new(move |m, _, cx| {
                let _ = w5.update(cx, |this, cx| this.abandon_merge(m, cx));
            }),
        };
        let s = self.store.read(cx);
        let names = |a: Author| s.author_name(a);
        let cards: Vec<merge::MergeCard> = merges.iter().map(|m| merge::card(m, &names)).collect();
        let mut col = div().id("chat-merge-cards").flex_none().flex().flex_col().gap(px(6.)).max_h(px(420.)).overflow_y_scroll();
        for c in &cards {
            col = col.child(merge::render(c, &self.merge_ui, &actions, cx));
        }
        Some(col.into_any_element())
    }

    fn render_composer(&self, agent: Option<&AgentInfo>, busy: bool, cx: &mut Context<Self>) -> AnyElement {
        let attaching = !self.pending_attachments().is_empty();
        let cards = self.render_assist_cards(cx);
        let suggestions = self.render_suggestions(cx);
        let attachments = self.render_attachments(cx);
        let attach = self.render_attach_button(cx);
        let input_box = self.composer_handlers(div().id("chat-composer-box"), cx);
        let t = cx.theme();
        let c = &t.colors;
        let has_room = self.room.is_some();
        let empty = self.composer.read(cx).text().trim().is_empty();
        let connected = self.store.read(cx).connection.is_connected();
        let tokens = agent.map(|a| a.input_tokens + a.output_tokens).unwrap_or(0);
        let input_box = input_box
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(10.))
            .rounded(t.metrics.radius_lg)
            .border_1()
            .border_color(c.border_strong)
            .bg(c.surface);
        div()
            .flex_none()
            .px(px(parts::ROW_PX))
            .pb(px(12.))
            .pt(px(6.))
            .when_some(self.error.clone(), |d, e| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .mb(px(6.))
                        .px(px(10.))
                        .py(px(4.))
                        .rounded(t.metrics.radius)
                        .bg(c.danger.opacity(0.1))
                        .child(div().flex_1().min_w_0().child(Label::new(e).color(LabelColor::Danger).small()))
                        .child(IconButton::new("chat-error-dismiss", icons::CLOSE).on_click(cx.listener(|this, _, _, cx| {
                            this.error = None;
                            cx.notify();
                        }))),
                )
            })
            .children(cards)
            .child(
                input_box
                    .children(suggestions)
                    .children(attachments)
                    .child(self.composer.clone())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(attach)
                            .when_some(agent, |d, a| d.child(self.mode_chip(a, "chat-mode-chip-composer", cx)))
                            .when(agent.is_none() && has_room, |d| d.child(Label::faint("No agent in this room").small()))
                            .when(tokens > 0, |d| d.child(Label::faint(format!("{} tokens", model::compact_count(tokens))).small()))
                            .child(div().flex_1())
                            .when(!connected, |d| d.child(Label::new("Not connected").color(LabelColor::Danger).small()))
                            .child(Label::faint("Enter to send · Shift+Enter for newline · / for commands · @ to mention").small())
                            .child(if busy {
                                Button::danger("chat-stop", "Stop")
                                    .size(ButtonSize::Sm)
                                    .icon(icons::STOP)
                                    .tooltip("Cancel the current turn")
                                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                                    .into_any_element()
                            } else {
                                Button::primary("chat-send", "Send")
                                    .size(ButtonSize::Sm)
                                    .icon(icons::SEND)
                                    .disabled(!has_room || (empty && !attaching) || !connected)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.send_from_composer(cx);
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
            .into_any_element()
    }
}

impl Render for ChatWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Cheap no-op when nothing changed; covers renders before the first observe.
        self.sync(cx);
        let t = cx.theme();
        let bg = t.colors.background;
        let text = t.colors.text;
        let agent = self.agent(cx);
        let busy = self.is_busy(cx);
        let header = self.render_header(agent.as_ref(), busy, cx);
        let body: AnyElement = if self.room.is_none() {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .child(Label::muted("No channel selected").size(cx.theme().metrics.text_lg))
                .child(Label::faint("Pick a channel or thread in the sidebar.").small())
                .into_any_element()
        } else {
            match self.tab {
                ChatTab::Chat => list(self.list.clone(), cx.processor(|this, ix, window, cx| this.render_row(ix, window, cx)))
                    .flex_1()
                    .w_full()
                    .into_any_element(),
                ChatTab::Trajectory if self.trajectory.is_empty() => div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Label::faint("No tool calls or commits yet.").small())
                    .into_any_element(),
                ChatTab::Trajectory => {
                    list(self.traj_list.clone(), cx.processor(|this, ix, window, cx| this.render_trajectory_row(ix, window, cx)))
                        .flex_1()
                        .w_full()
                        .py(px(8.))
                        .into_any_element()
                }
            }
        };
        let merges = self.render_merges(cx);
        let loose = self.render_loose_permissions(cx);
        let composer = self.render_composer(agent.as_ref(), busy, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .text_color(text)
            .child(header)
            .child(div().flex_1().min_h_0().flex().flex_col().child(body))
            .children(merges)
            .children(loose)
            .child(composer)
    }
}

impl Focusable for ChatWidget {
    fn focus_handle(&self, cx: &App) -> FocusHandle { self.composer.focus_handle(cx) }
}

impl Widget for ChatWidget {
    fn kind(&self) -> SharedString { crate::CHAT_KIND.into() }

    fn title(&self, cx: &App) -> SharedString {
        match self.room {
            Some(r) => self.store.read(cx).room_title(r).into(),
            None => "Chat".into(),
        }
    }

    fn icon(&self, _cx: &App) -> Option<SharedString> {
        Some(match self.room {
            Some(Room { thread: Some(_), .. }) => icons::THREAD.into(),
            _ => icons::HASH.into(),
        })
    }

    /// Everything needed to recreate the widget after the dock dropped it:
    /// the pinned room, the Trajectory tab and an unsent draft. `null` for a
    /// fresh widget following the selection.
    fn save_state(&self, cx: &App) -> Value {
        let mut state = serde_json::Map::new();
        if let Some(room) = self.pinned {
            state.insert("room".into(), json!(room));
        }
        if self.tab == ChatTab::Trajectory {
            state.insert("tab".into(), json!("trajectory"));
        }
        let draft = self.composer.read(cx).text();
        if !draft.trim().is_empty() {
            state.insert("draft".into(), json!(draft));
        }
        if state.is_empty() { Value::Null } else { Value::Object(state) }
    }

    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> { Some(self.composer.focus_handle(cx)) }
}

/// Cache key of a markdown source: (length, hash).
type TextKey = (usize, u64);

fn text_key(text: &str) -> TextKey {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    (text.len(), h.finish())
}

/// Exposed for integrators that render rows outside the widget (tests, previews).
pub fn rows_for(state: &StoreState, room: Room) -> Vec<Row> {
    let msgs = state.messages(room);
    let top = state.history(room).filter(|h| h.load == LoadState::Loaded && !msgs.is_empty()).map(|h| (h.has_more, h.loading_older));
    model::build_rows(msgs, top)
}
