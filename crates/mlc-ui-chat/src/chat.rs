//! [`ChatWidget`]: the virtualized transcript or the trajectory, plus the composer, for
//! one room, in a centered prose column. The agent's status and the Chat / Trajectory
//! toggle live in the tab strip ([`Widget::toolbar`], `chat/toolbar.rs`).
//!
//! * `chat/transcript.rs`: message rows (prompt bubbles, agent turns, tool frames,
//!   attachments, copy buttons);
//! * `chat/trajectory.rs` (+ `trajectory/index.rs`): the activity view (filters, folding
//!   per turn, inspect a message);
//! * `chat/composer.rs`: commands, mentions, notices, pending attachments (C4);
//! * `chat/attachments.rs`: attachment rendering and saving (C5).
//!
//! # Layout
//!
//! The widget is a container query (`mlc_ui_kit::layout::responsive`): [`ChatWidget::page`] builds everything for the size
//! layout gives the pane in the frame being drawn. That size alone picks the densities ([`COMPACT_WIDTH`],
//! [`COMPACT_HEIGHT`]) and what each part of the column keeps in a short pane (`chat/budget.rs`); a popup is built once the
//! box it hangs from is laid out (`chat/composer/hang.rs`). Nothing is measured in one frame and applied in the next, so no
//! frame is drawn for one size with the layout of another. `chat/layout_tests.rs` sweeps all of it.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, AnyView, App, AppContext as _, Bounds, Context, Div, Entity, FocusHandle, Focusable, FollowMode, IntoElement,
    ListAlignment, ListOffset, ListState, Pixels, Render, SharedString, Size, Stateful, Subscription, Window, div, list, prelude::*, px,
};
use mlc_protocol::*;
use mlc_ui_kit::layout::{column, responsive};
use mlc_ui_kit::{
    Button, Chip, DotStatus, EffortFire, InputEvent, Label, ListScrollExt as _, MarkdownDoc, ScrollExt, StatusDot, TextArea, TextInput, Tooltip, icons,
};
use mlc_ui_state::{AppStore, LoadState, RoomInterest, StoreState};
use mlc_ui_theme::{ActiveTheme, keys};
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};

use crate::merge::{self, FileKey, ShownCode};
use crate::model::{self, PartRow, Row, RowKind, ToolStatus, TrajectoryEntry, TrajectoryKind};
use crate::parts::{self, part_id};

// Attachment rows and saving (C5).
mod attachments;
// What each part of the column keeps in a pane that is too short for all of them.
mod budget;
// Cards for plans, questions and skill grants above the composer (package U2, docs/specs/skills.md section 14).
mod decisions;
// The full-window image viewer (package U1).
mod lightbox;
// Rich file previews: audio bar, video poster, PDF, markdown, CSV, JSON, archives (package U1).
mod media;
// Agentic composer: `/` commands, `@` autocomplete, mention notices, attachments (C4).
mod composer;
#[cfg(test)]
mod fire_tests;
#[cfg(test)]
mod layout_tests;
#[cfg(test)]
mod scroll_tests;
#[cfg(test)]
mod select_tests;
// Selecting text across rows.
mod select;
// Status and the Chat / Trajectory toggle, shown in the dock's tab strip.
mod toolbar;
// The activity view of the Trajectory tab.
mod trajectory;
// Message rows.
mod transcript;
// The running workflow of an agent on Pragma, above the composer (docs/specs/pragma.md section 8).
mod workflow_card;
pub use attachments::{
    ActionNote, AttachmentRender, AUDIO_SELECTOR, FileState, IMAGE_SELECTOR, RICH_SELECTOR, SaveState, TEXT_SELECTOR, TEXT_TOGGLE_SELECTOR,
    VIDEO_SELECTOR, download_selector,
};
pub use lightbox::{LIGHTBOX_IMAGE_SELECTOR, LIGHTBOX_SELECTOR};
pub use media::{MediaBackend, MediaMeta, MediaProbe, MetaState, RichBody, install_media_backend, media_backend};
pub use composer::{
    AttachmentState, CommandOutcome, CommandStatus, LocalSource, MAX_MENTION_SUGGESTIONS, Notice, PASTE_INLINE_MAX, PendingAttachment, PromptChoice,
    RoomRef, SkillSuggestion, Suggestions, THUMBNAIL_SELECTOR,
};
pub use decisions::{
    CardUi, PLAN_GOAL_SELECTOR, REJECT_CONFIRM_SELECTOR, FORM_SEND_SELECTOR, GRANT_CONFIRM_SELECTOR, GRANT_NETWORK_SELECTOR, option_selector, FORM_SKIP_SELECTOR, GRANT_LOAD_SELECTOR, GRANT_REJECT_SELECTOR, PENDING_CARDS_SELECTOR, PENDING_CARDS_SHOWN, REVIEW_CLOSE_SELECTOR, REVIEW_PANEL_SELECTOR, review_selector,
    PLAN_APPROVE_SELECTOR, PLAN_EDIT_SELECTOR, PLAN_REJECT_SELECTOR,
};
pub use decisions::logic::{
    FormDraft, GrantDraft, PermissionGroup, PlanDraft, badge_label, dedupe_permissions, grantable_tool, is_pending_twin, pending_badge, remembered_denial,
    typed_matches,
};
pub use workflow_card::{WORKFLOW_CANCEL_SELECTOR, WORKFLOW_CARD_SELECTOR, WORKFLOW_STOP_SELECTOR, WORKFLOW_WORKS_FOR_SELECTOR};
pub use toolbar::{AUTONOMY_CARD_SELECTOR, AUTONOMY_PAUSE_SELECTOR, GOAL_CHIP_SELECTOR, NUDGE_CHIP_SELECTOR, ROOM_INFO_SELECTOR};

/// Debug selector of the "Jump to latest" pill.
pub const JUMP_SELECTOR: &str = "chat-jump-to-latest";
/// Debug selector prefix of the transcript's rows: `"{ROW_SELECTOR}-{index}"`, for the rows in view (tests only).
pub const ROW_SELECTOR: &str = "chat-row";
/// Debug selector of the "Follow the selection" button of a deleted pinned room.
pub const UNPIN_SELECTOR: &str = "chat-unpin";

/// Below this width the chat uses its compact layout (narrow gutters, short labels).
const COMPACT_WIDTH: f32 = 530.;
/// Below this height the composer area tightens its padding.
const COMPACT_HEIGHT: f32 = 410.;
/// The transcript's end counts as in view up to this far below its lower edge.
const END_SLACK: f32 = 24.;
/// Loose permission requests take at most this share of the pane, merges at most this many pixels; both scroll.
const LOOSE_SHARE: f32 = 0.28;
const MERGES_MAX: f32 = 420.;
/// What waits for the owner keeps this much in a short pane: a bar, or the head of a card.
const WAITING_BAR: f32 = 40.;
const WAITING_CARD: f32 = 84.;

/// Which tab of the chat widget is visible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChatTab {
    #[default]
    Chat,
    Trajectory,
}

/// Chat view of one room. Follows `AppStore::selected_room` unless created
/// with a pinned room (`{"room": Room}` state or [`ChatWidget::for_room`]); a
/// pinned room that is deleted unpins the widget. A pin restored from saved
/// state whose room the loaded store doesn't list shows "This conversation
/// was deleted" (composer disabled) until the user follows the selection.
///
/// It holds a [`RoomInterest`] for the room it shows, so the room's history
/// stays in the store exactly as long as the widget exists (the dock drops
/// hidden widgets and recreates them from [`Widget::save_state`]).
pub struct ChatWidget {
    store: Entity<AppStore>,
    pinned: Option<Room>,
    /// The pinned room was seen in the store: its disappearing later means it
    /// was deleted (then the widget unpins), not that it is still loading.
    pin_seen: bool,
    /// The pin came from saved state (`new`), not from [`Self::for_room`].
    pin_restored: bool,
    /// The restored pin was never seen and the loaded store doesn't list it.
    pin_deleted: bool,
    room: Option<Room>,
    /// Keeps `room`'s history loaded while this widget lives.
    interest: Option<RoomInterest>,
    tab: ChatTab,
    /// The room as it is drawn, running turns going on below what others said meanwhile (`StoreState::segments`), and the
    /// `RoomHistory::layout` it was made from: what a turn writes at its end leaves it as it is.
    segments: (Option<u64>, Vec<timeline::Segment>),
    rows: Vec<Row>,
    trajectory: Vec<TrajectoryEntry>,
    list: ListState,
    traj_list: ListState,
    /// `RoomHistory::revision` the rows were built from (`None` = not built).
    synced_room_rev: Option<Option<u64>>,
    /// `StoreState::meta_revision` last rendered (title, agent, permissions).
    synced_meta: Option<u64>,
    /// Markdown per text part or piece of one ([`model::slice_ix`]), validated by the text's (length, hash).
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
    /// Plan, question and skill-grant cards: what is typed into them, answers in flight (`chat/decisions.rs`).
    cards: decisions::CardUi,
    /// The card of the running workflow: what is folded, its clock, a cancel in flight (`chat/workflow_card.rs`).
    workflow: workflow_card::WorkflowUi,
    composer: Entity<TextInput>,
    /// Suggestions, command answers, mention notices, pending attachments.
    assist: composer::Assist,
    /// Drafts per room, model picker, prompt library, delivery routes.
    compose: composer::Compose,
    /// Fetched attachment files and saves in progress.
    attachments: attachments::AttachmentUi,
    /// Rows of the Trajectory tab (filter, folded turns).
    activity: trajectory::Activity,
    /// The agent's Performance block, shown above the Trajectory steps (created when that tab first draws).
    performance: Option<(AgentId, Entity<crate::inspector::PerformancePanel>)>,
    /// Rendered by the dock in the tab strip ([`Widget::toolbar`]).
    toolbar: Entity<toolbar::ChatToolbar>,
    /// The flames of the effort slider, drawn by the dock over this widget ([`Widget::overlay`]); `None` outside of a dock,
    /// where they burn inside the slider ([`Self::docked`]).
    fire: Option<Entity<EffortFire>>,
    /// The pane is narrower than [`COMPACT_WIDTH`]. Like the next one it is the pane of the frame being drawn:
    /// [`Self::page`] sets both before anything is built from them.
    compact_header: bool,
    /// The pane is shorter than [`COMPACT_HEIGHT`].
    compact_height: bool,
    /// The transcript's end is in view (following the tail or scrolled to it). `false` shows "Jump to latest" and takes
    /// the next steps away. Updated after layout, only on change (see [`away_from_end`]).
    following_tail: bool,
    error: Option<String>,
    placeholder: String,
    /// How often the widget was built (the counters of `perf` are shared by the tests of a binary).
    #[cfg(test)]
    pages: usize,
    _subscriptions: Vec<Subscription>,
}

impl ChatWidget {
    /// Build from saved state: `{"room": Room}` pins the widget to a room
    /// (absent / `null` follows the store's selected room); `"tab":
    /// "trajectory"`, `"draft"` (unsent composer text) with `"draft_room"`
    /// (the room it was typed for), `"drafts"` (other rooms' unsent text,
    /// `[[room, text], …]`) and `"routes"` (delivery routes, `[[room,
    /// {"mode", "targets"}], …]`) are restored too.
    pub fn new(state: Value, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pinned = crate::parse_room(&state);
        let mut this = Self::build(pinned, pinned.is_some(), window, cx);
        // After `build`'s first `sync`. The tab applies to the room found
        // there, or to the first room selected later (only a move from one
        // room to another resets the tab).
        if state.get("tab").and_then(Value::as_str) == Some("trajectory") {
            this.tab = ChatTab::Trajectory;
        }
        this.restore_composer(&state, cx);
        this
    }

    /// A chat widget pinned to `room`.
    pub fn for_room(room: Room, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(Some(room), false, window, cx)
    }

    fn build(pinned: Option<Room>, pin_restored: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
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
                this.submit_composer(text.clone(), cx);
            }
            InputEvent::Changed => this.composer_changed(cx),
        }));
        let compose = composer::Compose::new(window, cx, &mut subs);
        // Decoded attachment images and chip thumbnails belong to this widget.
        subs.push(cx.on_release(|this, cx| {
            this.attachments.clear(cx);
            this.release_attachment_chips(cx);
        }));

        let list = ListState::new(0, ListAlignment::Bottom, px(600.));
        list.set_follow_mode(FollowMode::Tail);
        let weak = cx.entity().downgrade();
        // GPUI re-renders the chat on every scroll event itself; "Jump to
        // latest" is re-derived after layout (see `Render`), not here.
        list.set_scroll_handler(move |ev, _window, cx| {
            if ev.visible_range.start == 0 {
                let _ = weak.update(cx, |this, cx| this.load_older(cx));
            }
        });
        let traj_list = ListState::new(0, ListAlignment::Top, px(400.));

        // The toolbar follows the chat (agent state, tab, step count) without
        // observing the store itself.
        let owner = cx.entity();
        let toolbar = cx.new(|cx| toolbar::ChatToolbar::new(&owner, cx));

        let mut this = Self {
            store,
            pinned,
            pin_seen: false,
            pin_restored,
            pin_deleted: false,
            room: None,
            interest: None,
            tab: ChatTab::Chat,
            segments: Default::default(),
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
            cards: Default::default(),
            workflow: Default::default(),
            composer,
            assist: Default::default(),
            compose,
            attachments: Default::default(),
            activity: Default::default(),
            performance: None,
            toolbar,
            fire: None,
            compact_header: false,
            compact_height: false,
            following_tail: true,
            error: None,
            placeholder: String::new(),
            #[cfg(test)]
            pages: 0,
            _subscriptions: subs,
        };
        this.sync(cx);
        this.init_assist(cx);
        this
    }

    /// For a host that draws [`Widget::overlay`]: the flames of the effort slider burn there, so that this widget is not
    /// built again for each of their frames.
    pub fn docked(mut self, window: &mut Window, cx: &mut Context<Self>) -> Self {
        self.fire = Some(cx.new(|cx| EffortFire::layer(composer::PANEL_PRIORITY + 1, window, cx)));
        self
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
        self.pin_seen = false;
        self.pin_restored = false;
        self.pin_deleted = false;
        if self.sync(cx) {
            cx.notify();
        }
    }

    pub fn composer(&self) -> &Entity<TextInput> { &self.composer }

    /// The channel's topic (channels only) and "{agent} on branch {branch}"
    /// for the room's agent, as the toolbar's room info shows them.
    pub fn room_info(&self, cx: &App) -> (Option<String>, Option<String>) { toolbar::room_info(self, cx) }

    /// The room this widget is pinned to, if any.
    pub fn pinned_room(&self) -> Option<Room> { self.pinned }

    /// The pin restored from saved state names a room the store doesn't list
    /// (deleted while the widget was away): nothing is shown or sent.
    pub fn pin_deleted(&self) -> bool { self.pin_deleted }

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
            if let Some(pin) = self.pinned {
                if pinned_room_exists(s, pin) {
                    self.pin_seen = true;
                    self.pin_deleted = false;
                } else if self.pin_seen {
                    // The pinned channel or post was deleted: follow the selection again.
                    self.pinned = None;
                    self.pin_seen = false;
                } else if self.pin_restored && pinned_room_absent(s, pin) {
                    self.pin_deleted = true;
                }
            }
            if self.pin_deleted { None } else { self.pinned.or(s.selected_room) }
        };
        self.sync_connection(cx);
        let room_changed = room != self.room;
        if room_changed {
            let old = self.room;
            self.room = room;
            self.switch_draft(old, room, cx);
            // Another room opens on Chat. The first room (after a restart
            // nothing is selected yet) keeps a tab restored by `new`.
            if old.is_some() {
                self.tab = ChatTab::Chat;
            }
            self.following_tail = true;
            self.md_cache.clear();
            self.open_parts.clear();
            self.streaming_reasoning.clear();
            self.resolving.clear();
            self.merge_ui = merge::MergeUi::default();
            self.cards.clear();
            self.attachments.clear(cx);
            let category = room.and_then(|r| self.store.read(cx).category_of_room(r));
            let gone = self.assist.room_changed(category);
            composer::release_chips(gone, cx);
            self.error = None;
            self.synced_room_rev = None;
            // Watch the new room first, then release the old one (evicted
            // unless something else shows it).
            let interest = room.map(|r| self.store.update(cx, |s, cx| s.watch_room(r, cx)));
            self.interest = interest;
        }
        // Nothing to write to without a room (also before the first room).
        let disabled = room.is_none();
        if self.composer.read(cx).is_disabled() != disabled {
            self.composer.update(cx, |c, cx| c.set_disabled(disabled, cx));
        }
        let (meta, room_rev) = {
            let s = self.store.read(cx);
            (s.meta_revision, room.and_then(|r| s.history(r)).map(|h| h.revision))
        };
        let meta_changed = self.synced_meta != Some(meta);
        self.synced_meta = Some(meta);
        if meta_changed {
            self.retain_live_targets(cx);
        }
        if meta_changed || room_changed {
            self.refresh_placeholder(cx);
        }
        let queue_changed = self.sync_queue(cx);
        if meta_changed && !room_changed {
            // The empty transcript shows the channel's topic.
            if let Some(ix) = self.rows.iter().position(|r| matches!(r.kind, RowKind::Empty)) {
                self.list.remeasure_items(ix..ix + 1);
            }
        }
        if meta_changed {
            // Drop resolutions that the store already reflects.
            let s = self.store.read(cx);
            self.resolving.retain(|id| s.permissions.contains_key(id));
            let live: HashSet<String> = room.map(|r| s.merges_for_room(r).into_iter().map(|m| m.id.clone()).collect()).unwrap_or_default();
            self.merge_ui.retain(&live);
            self.sync_cards(cx);
        }
        if !room_changed && self.synced_room_rev == Some(room_rev) {
            return meta_changed || queue_changed;
        }
        self.synced_room_rev = Some(room_rev);

        let s = self.store.read(cx);
        let (new_rows, trajectory) = match room {
            Some(r) => {
                let msgs = s.messages(r);
                self.reindex_finished_parts(msgs);
                let history = s.history(r);
                let top = history.filter(|h| h.load == LoadState::Loaded && !msgs.is_empty()).map(|h| (h.has_more, h.loading_older));
                crate::perf::ROW_REBUILDS.bump();
                crate::perf::MESSAGES_SCANNED.add(msgs.len() as u64);
                let layout = history.map(|h| h.layout);
                if room_changed || self.segments.0 != layout {
                    self.segments = (layout, s.segments(r));
                }
                (model::segment_rows(msgs, &self.segments.1, top), model::extract_trajectory(msgs, &self.segments.1))
            }
            None => {
                self.segments = Default::default();
                (Vec::new(), Vec::new())
            }
        };

        if room_changed {
            self.list.reset(new_rows.len());
            self.list.set_follow_mode(FollowMode::Tail);
            self.activity = Default::default();
            self.activity.rebuild(&trajectory, &self.traj_list, true);
        } else {
            let edits = model::row_splices(&self.rows, &new_rows);
            let top = self.list.logical_scroll_top();
            let keep_in_view = edits.first().and_then(|(range, count)| model::prepend_anchor(&self.rows, range, *count, top.item_ix));
            for (range, count) in edits.iter().rev() {
                self.list.splice(range.clone(), *count);
            }
            if let Some(ix) = keep_in_view {
                self.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
            }
            for i in model::changed_after(&self.rows, &new_rows, &edits) {
                self.list.remeasure_items(i..i + 1);
            }
            // Only when the steps changed (a streaming text delta leaves them as they are).
            if trajectory != self.trajectory {
                self.activity.rebuild(&trajectory, &self.traj_list, false);
            }
        }
        // Forget markdown of messages that are gone.
        if self.md_cache.len() > 4 * new_rows.len() + 64 {
            let live: HashSet<(MessageId, usize)> =
                new_rows.iter().filter_map(|r| if let model::RowKey::Part(m, ..) = r.key { Some((m, model::slice_ix(r.slice.as_ref()?))) } else { None }).collect();
            self.md_cache.retain(|k, _| live.contains(k));
        }
        self.rows = new_rows;
        self.trajectory = trajectory;
        true
    }
    /// The store drops a message's reasoning parts when it finishes, which
    /// shifts the indices of the parts after them: carry the expanded state
    /// of those parts over, and the rows they are (they keep their heights
    /// and the reader's place).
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
            for row in &mut self.rows {
                if let model::RowKey::Part(m, ix, _) = &mut row.key
                    && *m == id
                {
                    // The dropped ones are no part of it any more.
                    let shift = removed.iter().filter(|&&r| r < *ix).count();
                    *ix = if removed.contains(ix) { usize::MAX - *ix } else { *ix - shift };
                }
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

    /// The message that stands last in `room`: the newest one, or a turn that went on below it.
    fn latest_message<'a>(&self, room: Room, cx: &'a App) -> Option<&'a Message> {
        let msgs = self.store.read(cx).messages(room);
        let drawn = self.rows.last().filter(|_| self.room == Some(room)).and_then(|r| match r.kind {
            RowKind::Header { msg_ix, .. } | RowKind::Part { msg_ix, .. } | RowKind::Status { msg_ix, .. } => msgs.get(msg_ix),
            RowKind::Top { .. } | RowKind::Empty => None,
        });
        drawn.or(msgs.last())
    }

    fn agent(&self, cx: &App) -> Option<AgentInfo> {
        let r = self.room?;
        self.store.read(cx).agent_in_room(r).cloned()
    }

    fn is_busy(&self, cx: &App) -> bool {
        let Some(r) = self.room else { return false };
        let s = self.store.read(cx);
        // A running turn stands at the end, however many messages came after it began.
        matches!(self.rows.last().map(|r| &r.kind), Some(RowKind::Status { status: model::StatusRow::Streaming, .. }))
            || s.messages(r).iter().rev().take(8).any(|m| m.status == MessageStatus::Streaming)
            || s.agent_in_room(r).is_some_and(|a| matches!(a.state, AgentState::Thinking | AgentState::RunningTool { .. }))
    }

    /// Send `text` to the room as the human. Returns whether it was accepted
    /// (non-empty, a room is shown and the data source is connected); failures
    /// surface in the error banner. The composer is not touched.
    pub fn send_message(&mut self, text: String, cx: &mut Context<Self>) -> bool { self.send_text(text, false, cx) }

    /// Send the composer's content (Send button / Enter). The composer is
    /// cleared right away; if the send fails its text is put back so nothing
    /// typed is ever lost (into that room's draft when the widget moved on).
    /// Nothing is sent (and the text stays) while the data source is not
    /// connected. When the room's delivery queue is engaged (a non-Serial
    /// route, a paused or non-empty queue) the message is queued instead; a
    /// message to a busy agent is posted (mlcd queues its delivery).
    pub fn send_from_composer(&mut self, cx: &mut Context<Self>) -> bool {
        let text = self.composer.read(cx).text().to_string();
        self.submit_composer(text, cx)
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
        if let Some(ix) = self.rows.iter().position(|r| matches!(r.key, model::RowKey::Part(m, p, _) if (m, p) == key)) {
            // Expanding a row is user-driven: keep the viewport where it is.
            // A bottom-aligned list may hold an implicit end anchor: anchor on
            // the opened row so it grows downwards and its toggle stays in reach.
            let top = self.list.logical_scroll_top();
            self.list.pause_following_tail();
            self.list.remeasure_items(ix..ix + 1);
            if open && top.item_ix >= ix {
                self.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
            }
        }
        cx.notify();
    }

    /// Show `msg` (its part `part`, else its first row) in the Chat tab,
    /// expanding the part.
    fn reveal_part(&mut self, msg: MessageId, part: Option<usize>, cx: &mut Context<Self>) {
        // Grouped messages can lack a header; human headers are spacing only.
        let ix = self.rows.iter().position(|r| match (r.key, part) {
            (model::RowKey::Part(m, p, _), Some(want)) => m == msg && p == want,
            (model::RowKey::Header(m, _), None) | (model::RowKey::Part(m, ..), None) | (model::RowKey::Status(m), None) => m == msg,
            _ => false,
        });
        self.tab = ChatTab::Chat;
        if let Some(ix) = ix {
            if let Some(p) = part {
                self.open_parts.insert((msg, p));
                self.list.remeasure_items(ix..ix + 1);
            }
            self.list.pause_following_tail();
            self.list.scroll_to_reveal_item(ix);
        }
        cx.notify();
    }

    // ───────────────────────────── rendering ─────────────────────────────

    fn mode_icon(mode: PermissionMode) -> &'static str { if mode == PermissionMode::ReadOnly { icons::LOCK } else { icons::SPARK } }

    /// The permission mode of the room's agent: with its name, or (in a narrow pane) its icon alone.
    fn mode_chip(&self, agent: &AgentInfo, id: &'static str, named: bool, cx: &Context<Self>) -> AnyElement {
        let mode = agent.spec.permission_mode;
        let icon = Self::mode_icon(mode);
        let chip = if named { Chip::new(model::mode_label(mode)).icon(icon) } else { Chip::new(icon) };
        let mut chip = chip
            .id(id)
            .icon_end(icons::CHEVRON_DOWN)
            .tooltip(format!("Permission mode: {} (click to cycle)", model::mode_label(mode)))
            .on_click(cx.listener(|this, _, _, cx| this.cycle_permission_mode(cx)));
        if let Some(col) = parts::mode_color(mode, cx) {
            chip = chip.color(col);
        }
        chip.into_any_element()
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

    /// What a permission card says besides the request: repeats folded into it, and whether its agent is paused on it.
    pub(super) fn permission_note(&self, request: &PermissionRequest, repeats: usize, cx: &App) -> parts::PermissionNote {
        let holding = self
            .store
            .read(cx)
            .agents
            .get(&request.agent)
            .is_some_and(|a| matches!(&a.state, AgentState::AwaitingPermission { request: r } if *r == request.id));
        parts::PermissionNote { repeats, holding }
    }

    /// Cards for [`Self::loose_permissions`], in a scrolling panel of at most `max_height`, so that a burst of requests
    /// leaves the transcript its place.
    fn render_loose_permissions(&self, column_width: Pixels, max_height: Pixels, cx: &mut Context<Self>) -> Option<AnyElement> {
        let loose = self.loose_permissions(cx);
        if loose.is_empty() {
            return None;
        }
        let entity = cx.entity().downgrade();
        let mut col = div()
            .debug_selector(|| "chat-loose".into())
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.))
            .w_full()
            .min_w_0()
            .max_w(column_width)
            .min_h_0()
            .max_h(max_height)
            .scroll_y("pending-permissions")
            .pt(px(4.));
        for group in dedupe_permissions(loose) {
            let request = group.request;
            let id = request.id;
            let weak = entity.clone();
            let resolving = self.resolving.contains(&id);
            let note = self.permission_note(&request, group.repeats, cx);
            let on_wait = self.wait_handler(mlc_protocol::decision::PromptRef::Permission(id), cx);
            col = col.child(parts::permission_card(
                &request,
                &note,
                resolving,
                true,
                Rc::new(move |allow, scope, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.resolve_permission(id, allow, scope, cx));
                }),
                on_wait,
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
        let mut col = div()
            .debug_selector(|| "chat-merges".into())
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.))
            .max_h(px(MERGES_MAX))
            .scroll_y("chat-merge-cards");
        for c in &cards {
            col = col.child(merge::render(c, &self.merge_ui, &actions, cx));
        }
        Some(col.into_any_element())
    }

    /// Body without a room: a first-run hint when there is no project yet.
    fn render_no_room(&self, cx: &App) -> AnyElement {
        let s = self.store.read(cx);
        let first_run = s.connection.is_connected() && s.categories.is_empty();
        let t = cx.theme();
        let words = div()
            .child(
                div()
                    .font_family(icons::FONT)
                    .text_color(t.colors.text_muted)
                    .text_size(px(28.))
                    .child(if first_run { icons::ADD_FOLDER } else { icons::CHAT }),
            )
            .child(Label::new(if first_run { "Add your first project" } else { "Choose a conversation" }).bold().size(t.metrics.text_lg))
            .child(
                Label::muted(if first_run {
                    format!("Press {} to choose a folder, then open a channel.", keys::label("secondary-shift-n"))
                } else {
                    "Open a channel or post from Projects.".to_string()
                })
                .small(),
            );
        centered(words, "chat-no-room")
    }

    /// The body for a restored pin whose room was deleted.
    fn render_deleted(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let words = div()
            .child(div().font_family(icons::FONT).text_color(t.colors.text_muted).text_size(px(28.)).child(icons::TRASH))
            .child(Label::new("This conversation was deleted").bold().size(t.metrics.text_lg))
            .child(Label::muted("Its channel or post is gone. This tab was pinned to it.").small())
            .child(
                div().pt(px(8.)).child(
                    div().debug_selector(|| UNPIN_SELECTOR.into()).child(
                        Button::new(UNPIN_SELECTOR, "Follow the selection")
                            .tooltip("Show the conversation selected in Projects")
                            .on_click(cx.listener(|this, _, _, cx| this.set_pinned_room(None, cx))),
                    ),
                ),
            );
        centered(words, "chat-deleted")
    }

    /// The "Jump to latest" pill over the bottom of the transcript.
    fn render_jump_to_latest(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let hover = c.hover;
        div()
            .absolute()
            .bottom(px(8.))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                div()
                    .id("scroll-end")
                    .debug_selector(|| JUMP_SELECTOR.into())
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(28.))
                    .px(px(12.))
                    .rounded_full()
                    .border_1()
                    .border_color(c.border_strong)
                    .bg(c.elevated)
                    .shadow_sm()
                    .cursor_pointer()
                    // A press on it is not one on the text behind it.
                    .block_mouse_except_scroll()
                    .hover(move |d| d.bg(hover))
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text)
                    .tooltip(Tooltip::text("Go to the latest message"))
                    .child(div().font_family(icons::FONT).text_size(px(13.)).child(icons::CHEVRON_DOWN))
                    .child("Jump to latest")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.list.set_follow_mode(FollowMode::Tail);
                        this.following_tail = true;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}

/// `words` in the middle of the transcript's place; in a pane that is too low for them they scroll.
fn centered(words: Div, id: &'static str) -> AnyElement {
    let words = words.flex().flex_col().min_h_full().items_center().justify_center().gap(px(6.)).px(px(18.)).text_center();
    div().flex_1().min_h_0().scroll_y(id).child(words.debug_selector(move || id.into())).into_any_element()
}

/// Whether the transcript's end is out of view: not following the tail and
/// the last row's bottom is below the viewport (or the row was not laid out
/// since it arrived). Read after layout.
///
/// `offered` is the height of what is on screen only while the end is in view (the next steps): it took that much from the
/// transcript, and the answer must be the one there would be without it. Else the two chase each other: the end is out of
/// view, the steps go, the transcript is higher, the end is in view, the steps are back, and so on in every frame.
fn away_from_end(list: &ListState, offered: Pixels) -> bool {
    let n = list.item_count();
    if n == 0 || list.is_following_tail() || list.is_scrolled_to_end() == Some(true) {
        return false;
    }
    let viewport = list.viewport_bounds();
    match list.bounds_for_item(n - 1) {
        Some(last) => last.bottom() > viewport.bottom() + offered + px(END_SLACK),
        None => list.logical_scroll_top().item_ix < n - 1,
    }
}

/// Whether the store lists `pin`'s channel (and, for a post, the post).
fn pinned_room_exists(s: &StoreState, pin: Room) -> bool {
    s.channel(pin.channel).is_some() && pin.thread.is_none_or(|t| s.thread(pin.channel, t).is_some())
}

/// Whether the store is connected and holds the channel list of every
/// project, so a channel it doesn't list is gone (not loading). A failed list
/// leaves it `false`.
pub(crate) fn lists_loaded(s: &StoreState) -> bool {
    s.connection.is_connected() && !s.categories.is_empty() && s.categories.iter().all(|c| s.channels.contains_key(&c.id))
}

/// Whether the store authoritatively doesn't list `pin`: a post whose
/// forum's post list is loaded without it, or a channel no loaded project
/// lists.
fn pinned_room_absent(s: &StoreState, pin: Room) -> bool {
    match (pin.thread, s.channel(pin.channel)) {
        (Some(thread), Some(_)) => s.connection.is_connected() && s.threads.contains_key(&pin.channel) && s.thread(pin.channel, thread).is_none(),
        (_, Some(_)) => false,
        (_, None) => lists_loaded(s),
    }
}

impl ChatWidget {
    /// What waits for the owner between the transcript and the box (merges, cards, loose permission requests) and the
    /// running workflow under it, with the least height that says so (see `budget::Shown`).
    fn render_waiting(&mut self, column_width: Pixels, pane_height: Pixels, cx: &mut Context<Self>) -> Option<(Div, f32)> {
        let loose_max = pane_height * LOOSE_SHARE;
        let merges = self.render_merges(cx).map(|m| div().flex_none().w_full().max_w(column_width).child(m));
        let cards = self.render_pending_cards(column_width, cx);
        let loose = self.render_loose_permissions(column_width, loose_max, cx);
        let floor = match (merges.is_some(), loose.is_some(), cards.is_some()) {
            (true, ..) => WAITING_CARD,
            (_, true, _) => WAITING_CARD.min(f32::from(loose_max)),
            (.., true) => WAITING_BAR,
            _ => 0.,
        };
        let (workflow, workflow_floor) = self.render_workflow(column_width, pane_height, cx).unzip();
        let floor = floor.max(workflow_floor.unwrap_or(0.));
        (floor > 0.).then(|| (column().w_full().items_center().children(merges).children(cards).children(loose).children(workflow), floor))
    }

    /// The whole widget for a pane of `size`, the size this frame draws it in.
    ///
    /// The column under the title: the transcript, which takes what the rest leaves, then what waits for the owner, what
    /// was said about the last message, and the box. In a pane that is too short for all of it they give way, and scroll, in
    /// the order and down to the floors of `chat/budget.rs`, which always fit the pane: the box stays in it.
    fn page(&mut self, size: Size<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        #[cfg(test)]
        {
            self.pages += 1;
        }
        (self.compact_header, self.compact_height) = (size.width < px(COMPACT_WIDTH), size.height < px(COMPACT_HEIGHT));
        if let Some(fire) = &self.fire {
            fire.update(cx, |fire, _| fire.clear());
        }
        let t = cx.theme();
        let bg = t.colors.background;
        let text = t.colors.text;
        let column_width = t.metrics.prose_measure();
        let pane_radius = t.metrics.radius_lg;
        let gutter = px(if self.compact_header { 16. } else { 28. });
        let agent = self.agent(cx);
        let busy = self.is_busy(cx);
        let transcript = self.room.is_some() && self.tab == ChatTab::Chat;
        let body: AnyElement = if self.pin_deleted {
            self.render_deleted(cx)
        } else if self.room.is_none() {
            self.render_no_room(cx)
        } else {
            match self.tab {
                ChatTab::Chat => {
                    let rows = list(self.list.clone(), cx.processor(|this, ix, window, cx| this.render_row(ix, window, cx)))
                        .guard_scroll(&self.list, "chat-transcript")
                        .flex_1()
                        .w_full();
                    self.selectable_transcript(rows, cx).into_any_element()
                }
                ChatTab::Trajectory => {
                    let chat = cx.entity();
                    responsive(move |size, _, cx| chat.update(cx, |this, cx| this.activity_view(size.height, cx))).flex_1().into_any_element()
                }
            }
        };
        let jump = (transcript && !self.following_tail).then(|| self.render_jump_to_latest(cx));
        let waiting = self.render_waiting(column_width, size.height, cx);
        let place = composer::Pane {
            width: (size.width - gutter * 2.).max(px(0.)).min(column_width),
            height: size.height,
            waiting: waiting.as_ref().map_or(0., |(_, floor)| *floor),
        };
        let composer::Composer { notes, card, floors, offered } = self.render_composer(agent.as_ref(), busy, place, window, cx);
        // The image viewer (U1): a window-wide overlay while open.
        let lightbox = self.render_lightbox(window, cx);
        // The review panel of a waiting plan, question or skill grant: a window-sized overlay while open.
        let review = self.render_review(window, cx);

        // Whether the transcript's end is in view is known only once it is laid out: "Jump to latest" and the next steps
        // follow in the next frame. Nothing else waits for a measurement.
        let following = self.following_tail;
        let list_state = self.list.clone();
        let weak = cx.entity().downgrade();
        div()
            .on_children_prepainted(move |_: Vec<Bounds<Pixels>>, w, cx| {
                let at_end = !transcript || !away_from_end(&list_state, offered);
                if at_end != following {
                    let weak = weak.clone();
                    w.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.following_tail = at_end;
                            cx.notify();
                        });
                    });
                }
            })
            .id("chat-content")
            .debug_selector(|| "chat-root".into())
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            // The pane's corners (the dock rounds panes by `radius_lg`).
            .rounded_b(pane_radius)
            .bg(bg)
            .text_color(text)
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, window, cx| {
                if this.review_open().is_some() && ev.keystroke.key == "escape" && ev.keystroke.modifiers == gpui::Modifiers::default() {
                    this.close_review(cx);
                    cx.stop_propagation();
                    return;
                }
                // Composer overlays (suggestions) and input methods get first refusal.
                if this.tab == ChatTab::Trajectory
                    && ev.keystroke.key == "escape"
                    && ev.keystroke.modifiers == gpui::Modifiers::default()
                    && this.composer.read(cx).buffer().marked_range().is_none()
                {
                    this.set_tab(ChatTab::Chat, cx);
                    window.focus(&this.composer.focus_handle(cx), cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                column()
                    .px(gutter)
                    .flex_1()
                    .items_center()
                    .child(
                        div()
                            .debug_selector(|| "chat-transcript".into())
                            .relative()
                            .flex_1()
                            .min_h(px(floors.transcript))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .w_full()
                            .max_w(column_width)
                            .child(body)
                            .children(jump),
                    )
                    .children(waiting.map(|(parts, _)| {
                        div()
                            .debug_selector(|| "chat-waiting".into())
                            .flex_shrink(budget::GIVES_WAY)
                            .min_h(px(floors.waiting))
                            .w_full()
                            .scroll_y("chat-waiting")
                            .child(parts.flex_none())
                    }))
                    .children(notes)
                    .child(card),
            )
            .children(lightbox)
            .children(review)
    }
}

impl Render for ChatWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::perf::CHAT_RENDERS.bump();
        // Cheap no-op when nothing changed; covers renders before the first observe.
        self.sync(cx);
        if self.list.is_following_tail() {
            // Following again (e.g. after a send) means the end is in view.
            self.following_tail = true;
        }
        if self.tab == ChatTab::Trajectory {
            match self.agent(cx).map(|a| a.id) {
                Some(id) if self.performance.as_ref().is_none_or(|(shown, _)| *shown != id) => {
                    self.performance = Some((id, cx.new(|cx| crate::inspector::PerformancePanel::new(id, cx))));
                }
                None => self.performance = None,
                _ => {}
            }
        }
        let chat = cx.entity();
        responsive(move |size, window, cx| chat.update(cx, |this, cx| this.page(size, window, cx)))
    }
}

impl Focusable for ChatWidget {
    fn focus_handle(&self, cx: &App) -> FocusHandle { self.composer.focus_handle(cx) }
}

impl Widget for ChatWidget {
    fn kind(&self) -> SharedString { crate::CHAT_KIND.into() }

    fn toolbar(&self) -> Option<AnyView> { Some(self.toolbar.clone().into()) }

    fn overlay(&self) -> Option<AnyView> { self.fire.clone().map(Into::into) }

    /// The post's title for forum posts, else the room title ("#general").
    fn title(&self, cx: &App) -> SharedString {
        let s = self.store.read(cx);
        match self.room {
            Some(r) => match r.thread.and_then(|id| s.thread(r.channel, id)) {
                Some(thread) => thread.title.clone().into(),
                None => s.room_title(r).into(),
            },
            None if self.pin_deleted => "Deleted conversation".into(),
            None => "Chat".into(),
        }
    }

    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(if self.pinned.is_some() { icons::PIN } else { icons::CHAT }.into()) }

    /// Everything needed to recreate the widget after the dock dropped it:
    /// the pinned room, the Trajectory tab, unsent drafts (`"draft"` with its
    /// `"draft_room"`, and `"drafts"`) and the delivery routes (`"routes"`).
    /// `null` for a fresh widget following the selection.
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
            // The room the text belongs to: a widget rebuilt on another room
            // (or on none yet, after a restart) files it under this one.
            if let Some(room) = self.room {
                state.insert("draft_room".into(), json!(room));
            }
        }
        if let Some(drafts) = self.saved_drafts() {
            state.insert("drafts".into(), drafts);
        }
        if let Some(routes) = self.saved_routes() {
            state.insert("routes".into(), routes);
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
    model::segment_rows(msgs, &state.segments(room), top)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{TestAppContext, VisualTestContext, point, size};
    use mlc_ui_state::{MockOptions, MockSource};
    use mlc_ui_workspace::WidgetRegistry;

    use super::*;

    fn setup(cx: &mut TestAppContext) -> Entity<AppStore> { setup_with_source(cx).0 }

    fn setup_with_source(cx: &mut TestAppContext) -> (Entity<AppStore>, MockSource) {
        // SAFETY: every test of this binary sets the same value; the mock source never writes there.
        unsafe { std::env::set_var("MLC_HOME", std::env::temp_dir().join("mlc-ui-chat-unit-home")) };
        let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        let store = cx.update(|cx| {
            mlc_ui_theme::init(cx);
            mlc_ui_kit::init(cx);
            mlc_ui_workspace::init(cx);
            let store = AppStore::init(Arc::new(src.clone()), cx);
            crate::register(cx);
            store
        });
        pump(cx, &store, |s| !s.categories.is_empty() && !s.agents.is_empty());
        (store, src)
    }

    fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
        for _ in 0..500 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| done(s)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("condition not reached");
    }

    fn draw(cx: &mut VisualTestContext, view: &Entity<ChatWidget>, w: f32, h: f32) {
        let view = view.clone();
        cx.draw(point(px(0.), px(0.)), size(px(w), px(h)), move |_, _| AnyView::from(view).into_any_element());
        cx.run_until_parked();
    }

    fn text_rooms(store: &Entity<AppStore>, cx: &mut TestAppContext) -> (Room, Room) {
        store.read_with(cx, |s, _| {
            let cat = s.categories[0].id;
            let mut rooms = s.channels_of(cat).iter().filter(|c| c.kind == ChannelKind::Text).map(|c| Room::channel(c.id));
            (rooms.next().unwrap(), rooms.next().unwrap())
        })
    }

    #[gpui::test]
    fn registers_dock_traits_icons_and_a_toolbar(cx: &mut TestAppContext) {
        let store = setup(cx);
        cx.update(|cx| {
            let reg = cx.global::<WidgetRegistry>();
            let chat = reg.traits(crate::CHAT_KIND);
            assert_eq!(chat.min_size, Some((352., 320.)));
            assert!(!chat.tool);
            assert!(reg.traits(crate::DIFF_KIND).tool && reg.traits(crate::SYMBOLS_KIND).tool);
            assert_eq!(reg.icon(crate::CHAT_KIND).as_deref(), Some(icons::CHAT));
        });
        let (room, _) = text_rooms(&store, cx);
        let (pinned, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
        pinned.read_with(vcx, |c, cx| {
            assert!(c.toolbar().is_some());
            assert_eq!(c.icon(cx).as_deref(), Some(icons::PIN));
        });
        let (following, vcx) = cx.add_window_view(|window, cx| ChatWidget::new(Value::Null, window, cx));
        following.read_with(vcx, |c, cx| assert_eq!(c.icon(cx).as_deref(), Some(icons::CHAT)));
    }

    /// A pin restored before its room is listed survives; a pinned room that
    /// is deleted later makes the widget follow the selection again.
    #[gpui::test]
    fn deleted_pinned_room_follows_the_selection(cx: &mut TestAppContext) {
        let store = setup(cx);
        let (a, b) = text_rooms(&store, cx);
        store.update(cx, |s, cx| s.select_room(Some(b), cx));
        let unknown = Room::channel(ChannelId::new());
        let (ghost, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(unknown, window, cx));
        vcx.run_until_parked();
        ghost.read_with(vcx, |c, _| assert_eq!(c.room(), Some(unknown)));

        let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(a, window, cx));
        pump(vcx, &store, |s| s.history(a).is_some_and(|h| h.load == LoadState::Loaded));
        chat.read_with(vcx, |c, _| assert_eq!(c.room(), Some(a)));
        store.update(vcx, |s, cx| s.delete_channel(a.channel, cx)).detach();
        pump(vcx, &store, |s| s.channel(a.channel).is_none());
        chat.read_with(vcx, |c, cx| {
            assert_eq!(c.room(), Some(b));
            assert_eq!(c.save_state(cx), Value::Null, "no longer pinned");
            assert_eq!(c.icon(cx).as_deref(), Some(icons::CHAT));
        });
        ghost.read_with(vcx, |c, _| assert_eq!(c.room(), Some(unknown)));
    }

    #[gpui::test]
    fn pane_size_picks_the_compact_modes(cx: &mut TestAppContext) {
        let store = setup(cx);
        let (room, _) = text_rooms(&store, cx);
        let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
        pump(vcx, &store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));
        // The window redraws itself when parked: size it like the pane.
        for (w, h, compact) in [(900., 700., (false, false)), (400., 300., (true, true)), (400., 700., (true, false))] {
            vcx.simulate_resize(size(px(w), px(h)));
            draw(vcx, &chat, w, h);
            chat.read_with(vcx, |c, _| assert_eq!((c.compact_header, c.compact_height), compact, "{w}×{h}"));
        }
    }

    /// The Trajectory view renders, Esc in it returns to the transcript, and
    /// the activity index follows the room's trajectory.
    #[gpui::test]
    fn trajectory_view_renders_and_escape_returns(cx: &mut TestAppContext) {
        let store = setup(cx);
        let room = store.read_with(cx, |s, _| {
            let cat = s.categories[0].id;
            Room::channel(s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id)
        });
        let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
        pump(vcx, &store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));
        chat.read_with(vcx, |c, _| {
            let steps = c.trajectory().iter().filter(|e| !matches!(e.kind, TrajectoryKind::Prompt { .. })).count();
            assert_eq!(c.activity.step_count(), steps);
        });
        chat.update(vcx, |c, cx| c.set_tab(ChatTab::Trajectory, cx));
        draw(vcx, &chat, 900., 700.);
        let focus = chat.read_with(vcx, |c, cx| c.composer.focus_handle(cx));
        vcx.update(|window, cx| window.focus(&focus, cx));
        vcx.simulate_keystrokes("escape");
        chat.read_with(vcx, |c, _| assert_eq!(c.tab(), ChatTab::Chat));
        draw(vcx, &chat, 900., 700.);
    }

    /// Scrolling up away from the end shows "Jump to latest"; clicking it
    /// follows the tail again and hides it.
    #[gpui::test]
    fn jump_to_latest_appears_away_from_the_end(cx: &mut TestAppContext) {
        let (store, src) = setup_with_source(cx);
        let (room, _) = text_rooms(&store, cx);
        let category = store.read_with(cx, |s, _| s.categories[0].id);
        let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
        pump(vcx, &store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));
        let before = store.read_with(vcx, |s, _| s.messages(room).len());
        for i in 0..30 {
            src.emit(Event::MessageCreated(Message {
                id: MessageId::new(),
                category,
                room,
                author: Author::Human,
                created_ms: now_ms(),
                parts: vec![Part::Text { text: format!("message {i}\n\nwith a second paragraph") }],
                status: MessageStatus::Complete,
                place: Default::default(),
            }));
        }
        pump(vcx, &store, |s| s.messages(room).len() >= before + 30);
        let (w, h) = (700., 420.);
        vcx.simulate_resize(size(px(w), px(h)));
        draw(vcx, &chat, w, h);
        assert!(chat.read_with(vcx, |c, _| c.following_tail));
        assert!(vcx.debug_bounds(JUMP_SELECTOR).is_none());
        assert!(chat.read_with(vcx, |c, _| c.list.is_following_tail()));
        vcx.simulate_event(gpui::ScrollEvent {
            position: point(px(w / 2.), px(60.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(2000.))),
            ..Default::default()
        });
        draw(vcx, &chat, w, h);
        draw(vcx, &chat, w, h);
        assert!(!chat.read_with(vcx, |c, _| c.following_tail));
        let pill = vcx.debug_bounds(JUMP_SELECTOR).expect("pill shown");
        vcx.simulate_click(pill.center(), gpui::Modifiers::default());
        assert!(chat.read_with(vcx, |c, _| c.following_tail && c.list.is_following_tail()));
        draw(vcx, &chat, w, h);
        assert!(vcx.debug_bounds(JUMP_SELECTOR).is_none());
    }

    /// The toolbar re-renders when what it shows changes, not on every
    /// notification of the chat (streaming, scrolling).
    #[gpui::test]
    fn toolbar_notifies_only_on_shown_changes(cx: &mut TestAppContext) {
        let store = setup(cx);
        let (room, _) = text_rooms(&store, cx);
        let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
        pump(vcx, &store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));
        let toolbar = chat.read_with(vcx, |c, _| c.toolbar.clone());
        // Settle the first key.
        chat.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        let count = Rc::new(std::cell::Cell::new(0));
        let seen = count.clone();
        let _watch = vcx.update(|_, cx| cx.observe(&toolbar, move |_, _| seen.set(seen.get() + 1)));
        chat.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        assert_eq!(count.get(), 0);
        chat.update(vcx, |c, cx| c.set_tab(ChatTab::Trajectory, cx));
        vcx.run_until_parked();
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn status_labels() {
        assert_eq!(toolbar::status_label(&AgentState::Thinking, true), "Working");
        assert_eq!(toolbar::status_label(&AgentState::Finished { summary: String::new() }, false), "Finished");
        assert_eq!(toolbar::status_label(&AgentState::Stopped, false), "Offline");
        assert_eq!(toolbar::agent_status(&AgentState::Finished { summary: String::new() }).1, "Finished");
    }
}
