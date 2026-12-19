//! The composer (docs/specs/agentic-ui.md Parts 2, 3 and 5), drawn as a card:
//!
//! * `/` suggestions; a line starting with `/` is parsed with
//!   [`mlc_protocol::slash`] and sent as its request through
//!   [`AppStore::run_slash`]. The answer (or error) is shown above the
//!   composer; `/agent off` on a busy agent asks before sending
//!   `confirm_busy`.
//! * `@` autocomplete: online agents first, then offline ones; `@chordinator`
//!   is always offered ([`StoreState::mention_candidates`]).
//! * `#` references to the project's channels and posts, and `/` prompts
//!   (saved prompts, next steps for the last reply, templates) typed mid-line
//!   or as a line-start `/word` that names no command (`composer/assist.rs`).
//!   Commands and mentions come first.
//! * Mention outcomes of a posted message: an offline agent gets a one-click
//!   "Bring online" (`AgentOn` delivering that message); an unknown name an
//!   inline error. The message itself is kept either way.
//! * Attachments: the attach button (file picker), files dropped on the
//!   composer and pasted images / files. Each is stored by mlcd right away
//!   (`AddAttachment`) and shown as a chip; the next message carries the
//!   ready ones. Files over the size limit are refused before uploading.
//!   A ready image chip shows a thumbnail decoded here from the picked file
//!   or the pasted bytes (`attachments::decode_image`), released with the chip.
//! * Per-room drafts: what was typed in a room comes back when the widget
//!   shows it again (chips follow [`Assist::room_changed`]).
//! * The prompt library popover (`composer/assist.rs`), the model picker
//!   (`composer/picker.rs`) and the delivery queue (`composer/queue.rs`).
//!   Enter goes to the queue only when it is engaged ([`ChatWidget::queue_engaged`]);
//!   a busy room agent alone doesn't engage it (mlcd queues that delivery).
//!
//! Keyboard: while suggestions are shown, up / down move, enter or tab
//! accept and escape hides them (captured before the text area sees them).
//! ⌘⇧M opens the model picker, ⌘/ the prompt library, ⌘⇧D the delivery
//! panel and ⌘1…⌘9 apply a favorite model.
//!
//! [`StoreState::mention_candidates`]: mlc_ui_state::StoreState::mention_candidates

mod assist;
mod picker;
mod queue;
// `/skill:command` completion (package U2, docs/specs/skills.md section 9).
mod skills;
pub use skills::SkillSuggestion;
mod suggestions;

use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    Anchor, AnchoredPositionMode, AnyElement, App, Bounds, ClipboardEntry, Context, CursorStyle, Div, ElementId, Entity, ExternalPaths,
    Focusable, FontWeight, ImageSource, IntoElement, KeyDownEvent, Modifiers, MouseDownEvent, ObjectFit, PathPromptOptions, Pixels, Point, RenderImage,
    Role, ScrollHandle, SharedString, Stateful, Subscription, Window, anchored, black, deferred, div, img, point, prelude::*, px, transparent_black,
    white,
};
use mlc_protocol::attachment::{self as att, Attachment, AttachmentKind, AttachmentSource};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::slash::{self, SlashCommand, SlashError};
use mlc_protocol::*;
use mlc_ui_kit::input::{Down, Paste, Submit, Up};
use mlc_ui_kit::{Button, ButtonSize, DotStatus, IconButton, InputEvent, Label, LabelColor, StatusDot, TextInput, Tooltip, icons, icons as ic};
use mlc_ui_state::agentic::{
    self as agentic, CommandReply, ComposerToken, MentionCandidate, PostNotice, SlashSuggestion, complete_mention, composer_token,
    error_text, post_notices, slash_suggestions,
};
use mlc_ui_state::{AppStore, Delivery, QueueMode, QueueSnapshot, Surface, show_menu};
use mlc_ui_theme::{ActiveTheme, keys};
use serde_json::{Value, json};

use super::{ChatTab, ChatWidget};

/// Pasted content larger than this goes to mlcd as a temporary file rather
/// than inline bytes (requests are JSON frames; bytes inflate ~3.5×).
pub const PASTE_INLINE_MAX: usize = 8 << 20;
/// At most this many `@` suggestions are listed.
pub const MAX_MENTION_SUGGESTIONS: usize = 8;
/// Whether Enter while the room's agent is answering holds a plain message in
/// the client-side queue until the turn ends. Off: mlcd already queues a
/// delivery for a busy agent durably, while the client queue is session-only
/// (a message waiting there is lost on quit). The queue still engages for a
/// non-Serial route, a paused queue or one that holds messages.
const QUEUE_WHILE_BUSY: bool = false;

/// Shortcut specs (labels come from [`keys::label`]).
const PICKER_KEYS: &str = "secondary-shift-m";
const LIBRARY_KEYS: &str = "secondary-/";
const DELIVERY_KEYS: &str = "secondary-shift-d";

/// Debug selector of a chip's image thumbnail (tests only).
pub const THUMBNAIL_SELECTOR: &str = "chat-attachment-thumbnail";
/// Side of a chip's image thumbnail.
const THUMBNAIL_PX: f32 = 66.;

/// The composer hint, shown when there is room and no popover is open.
fn hint() -> String {
    format!("{} to send · {} for newline · / for commands · @ to mention", keys::label("enter"), keys::label("shift-enter"))
}

/// What the suggestion list above the composer shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Suggestions {
    /// `/` commands matching what is typed.
    Slash(Vec<SlashSuggestion>),
    /// Agents for the `@` token starting at byte `start`.
    Mention { start: usize, query: String, items: Vec<MentionCandidate> },
    /// Channels and posts of the project for the `#` token at `start..end`.
    Reference { start: usize, end: usize, query: String, items: Vec<RoomRef> },
    /// Saved prompts, next steps and templates for the `/` token at `start..end`
    /// (typed mid-line, or a line-start `/word` that names no command).
    Prompt { start: usize, end: usize, query: String, items: Vec<PromptChoice> },
    /// `/skill:command` of the room agent's loaded skills for the first token `start..end` (the query is what follows
    /// the slash). Built-in commands win while they match.
    SkillCommand { start: usize, end: usize, query: String, items: Vec<SkillSuggestion> },
}

impl Suggestions {
    pub fn len(&self) -> usize {
        match self {
            Suggestions::Slash(v) => v.len(),
            Suggestions::Mention { items, .. } => items.len(),
            Suggestions::Reference { items, .. } => items.len(),
            Suggestions::Prompt { items, .. } => items.len(),
            Suggestions::SkillCommand { items, .. } => items.len(),
        }
    }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
}

/// A conversation offered for a `#` token.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomRef {
    /// Channel name or post title.
    pub label: SharedString,
    /// Topic, "Channel", "Current channel", "Forum" or "#forum · Post".
    pub detail: SharedString,
    /// What goes into the composer: `#general`, `#ideas › Parser rewrite`.
    pub insert: String,
    pub glyph: &'static str,
    /// The color name of a text channel's icon, when a person chose one (`None` = the default tone).
    pub tint: Option<String>,
}

/// A prompt offered for a `/` token or in the prompt library.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptChoice {
    pub title: SharedString,
    /// The template's category ("Review", "Testing", …), "Next step" or "Saved".
    pub detail: SharedString,
    /// What goes into the composer.
    pub text: String,
    /// A prompt the person saved (it can be removed).
    pub saved: bool,
    pub glyph: &'static str,
}

/// A slash command typed in the composer and what came of it.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandOutcome {
    /// The line as typed.
    pub line: String,
    pub status: CommandStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CommandStatus {
    Running,
    Done(CommandReply),
    Failed(String),
}

/// A mention outcome shown under the composer after posting.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub notice: PostNotice,
    /// "Bring online" was clicked and the answer is pending.
    pub busy: bool,
    /// Why bringing the agent online failed.
    pub error: Option<String>,
}

/// A file or paste waiting to go out with the next message.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingAttachment {
    /// Stable key for removal while the upload runs.
    pub key: u64,
    pub name: String,
    pub size: Option<u64>,
    pub state: AttachmentState,
    /// Where the content is on this machine (the picked or dropped file, the
    /// pasted image's bytes), kept until the thumbnail is decoded from it.
    pub local: Option<LocalSource>,
    /// Thumbnail of a ready image, decoded here (never by GPUI's loader) from
    /// [`Self::local`]. Owned by the widget: released when the chip goes.
    pub thumbnail: Option<Arc<RenderImage>>,
}

/// The local content of a chip.
#[derive(Clone, Debug, PartialEq)]
pub enum LocalSource {
    Path(PathBuf),
    Bytes(Arc<[u8]>),
}

/// Release the thumbnails of chips that go (also from the sprite atlases).
pub(super) fn release_chips(chips: impl IntoIterator<Item = PendingAttachment>, cx: &mut App) {
    for chip in chips {
        if let Some(image) = chip.thumbnail {
            cx.drop_image(image, None);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum AttachmentState {
    Uploading,
    Ready(Attachment),
    Failed(String),
}

/// Composer state beyond its text.
#[derive(Default)]
pub(super) struct Assist {
    selected: usize,
    /// Escape hid the suggestions; typing shows them again.
    dismissed: bool,
    command: Option<CommandOutcome>,
    /// Bumped per command so a late answer doesn't overwrite a newer one.
    command_seq: u64,
    notices: Vec<Notice>,
    /// When the error line, the command answer and the notices were first seen as they are now, so they go by
    /// themselves ([`ChatWidget::sweep_assist`]); and whether the sweeper task runs.
    seen: Seen,
    sweeping: std::cell::Cell<bool>,
    attachments: Vec<PendingAttachment>,
    next_key: u64,
    /// `attachments.max_bytes` (fetched when the widget is built).
    max_bytes: Option<u64>,
    /// The project the chips were attached in (attachments belong to one).
    category: Option<CategoryId>,
}

/// How long things said above the composer stay when nobody answers them. They used to stay until dismissed or until
/// the next message, which left old errors and answers stuck to the box.
const ERROR_SHOWN: std::time::Duration = std::time::Duration::from_secs(12);
const ANSWER_SHOWN: std::time::Duration = std::time::Duration::from_secs(25);
const NOTICE_SHOWN: std::time::Duration = std::time::Duration::from_secs(25);
/// A command that never answered.
const RUNNING_SHOWN: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Seen {
    error: Option<(String, std::time::Instant)>,
    command: Option<(CommandOutcome, std::time::Instant)>,
    notices: Option<(Vec<Notice>, std::time::Instant)>,
}

/// How long `current` has been shown unchanged (`None` when nothing is shown); restarts when it changes.
fn shown_for<T: PartialEq + Clone>(slot: &mut Option<(T, std::time::Instant)>, current: Option<&T>, now: std::time::Instant) -> Option<std::time::Duration> {
    let current = current?;
    match slot {
        Some((seen, since)) if seen == current => Some(now.saturating_duration_since(*since)),
        _ => {
            *slot = Some((current.clone(), now));
            Some(std::time::Duration::ZERO)
        }
    }
}

impl Assist {
    /// The widget shows another room (of `category`): what was said about the
    /// last room goes (suggestion state, the command answer, mention notices,
    /// with any late answers ignored); chips stay only within the same project.
    /// Returns the chips that went (the caller releases their thumbnails).
    pub(super) fn room_changed(&mut self, category: Option<CategoryId>) -> Vec<PendingAttachment> {
        self.selected = 0;
        self.dismissed = false;
        self.command = None;
        self.command_seq += 1;
        self.notices.clear();
        if category != self.category {
            self.category = category;
            return std::mem::take(&mut self.attachments);
        }
        Vec::new()
    }
}

/// The room's queue as last drawn (see [`ChatWidget::sync_queue`]).
#[derive(Default)]
pub(super) struct QueueView {
    room: Option<Room>,
    revision: Option<u64>,
    snapshot: QueueSnapshot,
    latest: Option<Delivery>,
}

/// The composer's UI state beyond [`Assist`]: per-room drafts, the model
/// picker, the prompt library / delivery popover and delivery routes. Routes
/// and drafts live with the widget (both are kept in `save_state`); the
/// queue itself, favorites and saved prompts live in the store / settings.
pub(super) struct Compose {
    /// Unsent text of the rooms not shown (the shown room's is in the composer).
    drafts: HashMap<Room, String>,
    /// Search field of the model picker.
    search: Entity<TextInput>,
    picker: Option<picker::Picker>,
    popover: assist::Popover,
    /// Delivery route per room (Serial when absent).
    routes: HashMap<Room, queue::Route>,
    /// Bounds of the model trigger (the picker hangs from it).
    anchor: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Scroll position of the suggestion list.
    list_scroll: ScrollHandle,
    queue: QueueView,
    /// Attachments of messages queued from this widget, to put them back as
    /// chips when a queued message returns to the editor.
    queued_files: HashMap<AttachmentId, Attachment>,
    /// The store was connected at the last sync (a reconnect retries reading
    /// the prompt library).
    pub(super) connected: bool,
}

impl Compose {
    pub(super) fn new(window: &Window, cx: &mut Context<ChatWidget>, subs: &mut Vec<Subscription>) -> Self {
        let search = cx.new(|cx| TextInput::single_line(cx).field("Search models").bordered(false).placeholder("Search models…"));
        subs.push(cx.subscribe_in(&search, window, |this, _, ev: &InputEvent, w, cx| match ev {
            InputEvent::Submit(_) => this.submit_search(w, cx),
            InputEvent::Changed => {
                if let Some(p) = this.compose.picker.as_mut() {
                    p.cursor = 0;
                    p.scroll.scroll_to_item(0);
                    cx.notify();
                }
            }
        }));
        // Saved prompts and "show next steps" change only on a person's action.
        subs.push(cx.observe_global::<assist::Library>(|_, cx| cx.notify()));
        Self {
            drafts: HashMap::new(),
            search,
            picker: None,
            popover: Default::default(),
            routes: HashMap::new(),
            anchor: Default::default(),
            list_scroll: ScrollHandle::new(),
            queue: Default::default(),
            queued_files: HashMap::new(),
            connected: false,
        }
    }

    /// The delivery route of `room` (Serial by default).
    fn route(&self, room: Room) -> queue::Route { self.routes.get(&room).cloned().unwrap_or_default() }
}

fn squeeze(s: &str) -> String { s.trim_start().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ") }

fn dot(l: Lifecycle) -> DotStatus {
    match l {
        Lifecycle::OnlineIdle => DotStatus::Online,
        Lifecycle::Busy => DotStatus::Busy,
        Lifecycle::Error => DotStatus::Error,
        Lifecycle::Offline => DotStatus::Offline,
    }
}

fn lifecycle_word(l: Lifecycle) -> &'static str {
    match l {
        Lifecycle::OnlineIdle => "online",
        Lifecycle::Busy => "busy",
        Lifecycle::Error => "error",
        Lifecycle::Offline => "offline",
    }
}

/// `image/png` → `png`, `image/svg+xml` → `svg`, `image/jpeg` → `jpg`.
fn image_extension(mime: &str) -> &str {
    match mime.rsplit('/').next().unwrap_or("png") {
        "jpeg" => "jpg",
        "svg+xml" => "svg",
        other => other,
    }
}

fn kind_glyph(kind: Option<AttachmentKind>) -> &'static str {
    match kind {
        Some(AttachmentKind::Image) => icons::IMAGE,
        Some(AttachmentKind::Text) => icons::FILE,
        Some(AttachmentKind::Pdf | AttachmentKind::Html) => icons::DOCUMENT,
        _ => icons::FILE,
    }
}

/// The chip glyph by what the file is called: audio, video and archives get their own (the kind alone says
/// `Binary` for all of them).
fn chip_glyph(kind: Option<AttachmentKind>, name: &str) -> &'static str {
    use mlc_protocol::media::{MediaClass, classify};
    match classify("", name) {
        MediaClass::Audio => icons::AUDIO,
        MediaClass::Video => icons::VIDEO,
        MediaClass::Archive => icons::ARCHIVE,
        MediaClass::Document | MediaClass::Pdf => icons::DOCUMENT,
        _ => kind_glyph(kind),
    }
}

// ───────────────────────────── card building blocks ─────────────────────────────

fn row() -> Div { div().flex().items_center() }

fn column() -> Div { div().flex().flex_col() }

fn space() -> Div { div().flex_1().min_w_0() }

fn icon(s: &'static str) -> Div {
    row().flex_none().justify_center().font_family(icons::FONT).font_weight(FontWeight::NORMAL).line_height(px(22.)).text_size(px(17.)).child(s)
}

/// The provider's mark, `size` pixels square (the one shared drawing of `mlc_ui_kit::provider_mark`).
fn provider_icon(p: &ProviderId, size: f32, cx: &App) -> AnyElement {
    mlc_ui_kit::provider_mark::provider_mark(&p.mark_key(), &p.display_name(), px(size), cx)
}

/// A borderless, focusable button of the card. Its element id doubles as its
/// debug selector (`"queue-delete-0"` for `("queue-delete", 0)`; tests only).
fn control(id: impl Into<ElementId>, name: impl Into<SharedString>, cx: &App) -> Stateful<Div> {
    let c = &cx.theme().colors;
    let (hover, ink, border) = (c.hover, c.text, c.accent);
    let id = id.into();
    row()
        .debug_selector(|| id.to_string())
        .id(id)
        .flex_none()
        .role(Role::Button)
        .aria_label(name)
        .focusable()
        .tab_stop(true)
        .h(px(32.))
        .justify_center()
        .px(px(7.))
        .rounded(px(8.))
        .gap(px(6.))
        .cursor_pointer()
        .border_1()
        .border_color(transparent_black())
        .text_color(c.text_muted)
        .hover(move |s| s.bg(hover).text_color(ink))
        .focus_visible(move |s| s.border_color(border))
}

/// A popover drawn above everything, hanging from `origin` by `corner`, with
/// the frost below it (down to `frost_bottom`, so the composer stays sharp).
fn popover(origin: Point<Pixels>, corner: Anchor, frost_bottom: Option<Pixels>, panel: impl IntoElement) -> AnyElement {
    div()
        .absolute()
        .child(mlc_ui_theme::frost(7, frost_bottom))
        .child(
            deferred(
                anchored()
                    .position_mode(AnchoredPositionMode::Window)
                    .anchor(corner)
                    .position(origin)
                    .snap_to_window_with_margin(px(10.))
                    .child(panel),
            )
            .priority(8),
        )
        .into_any_element()
}

/// Only the secondary modifier (⌘ on macOS, ctrl elsewhere), with or without shift.
fn is_secondary_only(m: &Modifiers, cx: &App) -> bool {
    let other = if cx.platform_info().is_mac() { m.control } else { m.platform };
    m.secondary(cx) && !m.alt && !m.function && !other
}

impl ChatWidget {
    pub(super) fn init_assist(&mut self, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.attachment_max_bytes(cx));
        cx.spawn(async move |this, cx| {
            let max = task.await;
            let _ = this.update(cx, |this, _| this.assist.max_bytes = Some(max));
        })
        .detach();
        self.ensure_library(cx);
    }

    /// The composer's text changed: show suggestions again from the top.
    pub(super) fn composer_changed(&mut self, cx: &mut Context<Self>) {
        self.assist.selected = 0;
        self.assist.dismissed = false;
        self.compose.popover.reset_cursor();
        self.compose.list_scroll.scroll_to_item(0);
        cx.notify();
    }

    fn category(&self, cx: &App) -> Option<CategoryId> { self.store.read(cx).category_of_room(self.room?) }

    // ───────────────────────────── drafts ─────────────────────────────

    /// The widget moves from `old` to `new`: the composer's text becomes
    /// `old`'s draft and `new`'s draft comes back. Popovers close.
    pub(super) fn switch_draft(&mut self, old: Option<Room>, new: Option<Room>, cx: &mut Context<Self>) {
        self.compose.picker = None;
        self.compose.popover.close();
        if old == new {
            return;
        }
        let text = self.composer.read(cx).text().to_string();
        let next = match old {
            Some(old) => {
                if text.trim().is_empty() {
                    self.compose.drafts.remove(&old);
                } else {
                    self.compose.drafts.insert(old, text.clone());
                }
                new.and_then(|r| self.compose.drafts.remove(&r)).unwrap_or_default()
            }
            // Nothing to keep it under (saved state without its room): the
            // text stays in the composer, before `new`'s own draft, which
            // must not stay hidden (it would be overwritten by the next
            // switch and left out of `drafts`).
            None if !text.trim().is_empty() => match new.and_then(|r| self.compose.drafts.remove(&r)) {
                Some(draft) if !draft.trim().is_empty() => format!("{text}\n{draft}"),
                _ => return,
            },
            None => new.and_then(|r| self.compose.drafts.remove(&r)).unwrap_or_default(),
        };
        if text.is_empty() && next.is_empty() {
            return;
        }
        // `clear` also drops the undo history: undo never brings back another room's text.
        self.composer.update(cx, |c, cx| {
            c.clear(cx);
            if !next.is_empty() {
                c.set_text(next, cx);
                c.move_cursor_to_end(cx);
            }
        });
    }

    /// Text for `room` that can't go into the composer (a send from `room`
    /// failed after the widget moved on, or restored text typed for another
    /// room): it goes before that room's draft (`"{text}\n{draft}"`).
    fn stash_unsent(&mut self, room: Room, text: &str) {
        let draft = self.compose.drafts.entry(room).or_default();
        *draft = if draft.trim().is_empty() { text.to_string() } else { format!("{text}\n{draft}") };
    }

    /// Unsent text of the rooms the widget does not show, by room id.
    pub fn drafts(&self) -> Vec<(Room, String)> {
        let mut list: Vec<(Room, String)> =
            self.compose.drafts.iter().filter(|(r, t)| Some(**r) != self.room && !t.trim().is_empty()).map(|(r, t)| (*r, t.clone())).collect();
        list.sort_by_key(|(r, _)| (r.channel, r.thread));
        list
    }

    /// `"drafts"` of `save_state`: `[[room, text], …]`, `None` when there are none.
    pub(super) fn saved_drafts(&self) -> Option<Value> {
        let list = self.drafts();
        (!list.is_empty()).then(|| Value::Array(list.into_iter().map(|(r, t)| json!([r, t])).collect()))
    }

    /// `"routes"` of `save_state`: the delivery route of every room that has
    /// one (not Serial), `[[room, {"mode", "targets"}], …]`; `None` when none.
    pub(super) fn saved_routes(&self) -> Option<Value> {
        let mut list: Vec<(&Room, &queue::Route)> = self.compose.routes.iter().filter(|(_, r)| r.mode != QueueMode::Serial).collect();
        list.sort_by_key(|(r, _)| (r.channel, r.thread));
        (!list.is_empty()).then(|| Value::Array(list.into_iter().map(|(room, route)| json!([room, route.to_json()])).collect()))
    }

    /// Restore `"routes"`, `"drafts"` and then `"draft"` (the composer's
    /// text, filed under `"draft_room"` when that isn't the shown room) from
    /// saved state.
    pub(super) fn restore_composer(&mut self, state: &Value, cx: &mut Context<Self>) {
        for entry in state.get("routes").and_then(Value::as_array).into_iter().flatten() {
            if let Some([room, route]) = entry.as_array().map(Vec::as_slice)
                && let (Ok(room), Some(route)) = (serde_json::from_value::<Room>(room.clone()), queue::Route::from_json(route))
            {
                self.compose.routes.insert(room, route);
            }
        }
        if self.room.is_some_and(|r| self.compose.routes.contains_key(&r)) {
            self.refresh_placeholder(cx);
        }
        for entry in state.get("drafts").and_then(Value::as_array).into_iter().flatten() {
            if let Some([room, text]) = entry.as_array().map(Vec::as_slice)
                && let (Ok(room), Some(text)) = (serde_json::from_value::<Room>(room.clone()), text.as_str())
                && !text.trim().is_empty()
            {
                self.compose.drafts.insert(room, text.to_string());
            }
        }
        // The composer shows the shown room's draft. Saved text typed for
        // another room (`"draft_room"`: the selection moved while the widget
        // was away, or nothing is selected yet after a restart) waits in that
        // room's draft. Without `"draft_room"` (older state, or no room when
        // saved) the text goes into the composer, before the shown room's
        // draft.
        let mut draft = self.room.and_then(|r| self.compose.drafts.remove(&r));
        if let Some(text) = state.get("draft").and_then(Value::as_str).filter(|d| !d.trim().is_empty()) {
            match state.get("draft_room").and_then(|r| serde_json::from_value::<Room>(r.clone()).ok()) {
                Some(room) if Some(room) != self.room => self.stash_unsent(room, text),
                _ => {
                    draft = Some(match draft {
                        Some(own) if !own.trim().is_empty() => format!("{text}\n{own}"),
                        _ => text.to_string(),
                    })
                }
            }
        }
        if let Some(draft) = draft {
            self.composer.update(cx, |c, cx| {
                c.set_text(draft, cx);
                c.move_cursor_to_end(cx);
            });
        }
    }

    // ───────────────────────────── suggestions ─────────────────────────────

    /// What the suggestion list shows for the composer's text and caret
    /// (`None` when hidden). First match wins: an `@name` being typed, the
    /// line's `/` commands, then `#` references and `/` prompts.
    pub fn suggestions(&self, cx: &App) -> Option<Suggestions> {
        if self.assist.dismissed || self.room.is_none() || self.compose.picker.is_some() || self.compose.popover.panel.is_some() {
            return None;
        }
        let c = self.composer.read(cx);
        if c.buffer().marked_range().is_some() {
            return None;
        }
        let (text, cursor) = (c.text(), c.cursor_offset());
        match composer_token(text, cursor) {
            Some(ComposerToken::Mention { start, query }) => {
                let mut items = self.store.read(cx).mention_candidates(self.category(cx)?, &query);
                items.truncate(MAX_MENTION_SUGGESTIONS);
                let s = Suggestions::Mention { start, query, items };
                return (!s.is_empty()).then_some(s);
            }
            Some(ComposerToken::Slash) => {
                let items = assist::with_compact(text, slash_suggestions(text));
                if !items.is_empty() {
                    return Some(Suggestions::Slash(items));
                }
            }
            None => {}
        }
        if let Some(s) = self.skill_suggestions(text, cursor, cx) {
            return Some(s);
        }
        if !c.buffer().selection().is_empty() {
            return None;
        }
        self.token_suggestions(text, cursor, cx)
    }

    /// `/skill:command` of the room agent's loaded skills for a line-start `/` token that names no built-in command.
    fn skill_suggestions(&self, text: &str, cursor: usize, cx: &App) -> Option<Suggestions> {
        let (start, end, query) = skills::slash_token(text, cursor)?;
        let agent = self.agent(cx)?;
        let all = self.store.read(cx).skill_commands_for(agent.id);
        let items = skills::rank(&all, query);
        (!items.is_empty()).then(|| Suggestions::SkillCommand { start, end, query: query.to_string(), items })
    }

    /// Index of the highlighted suggestion.
    pub fn selected_suggestion(&self, cx: &App) -> usize {
        let n = self.suggestions(cx).map_or(0, |s| s.len());
        self.assist.selected.min(n.saturating_sub(1))
    }

    /// Move the highlight (wrapping). Returns `false` when no list is shown.
    pub fn move_suggestion(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(s) = self.suggestions(cx) else { return false };
        let n = s.len() as isize;
        let cur = self.selected_suggestion(cx) as isize;
        self.assist.selected = (cur + delta).rem_euclid(n) as usize;
        self.compose.list_scroll.scroll_to_item(self.assist.selected);
        cx.notify();
        true
    }

    /// Hide the list until the text changes. Returns whether one was shown.
    pub fn dismiss_suggestions(&mut self, cx: &mut Context<Self>) -> bool {
        if self.suggestions(cx).is_none() {
            return false;
        }
        self.assist.dismissed = true;
        cx.notify();
        true
    }

    /// Put suggestion `ix` (default: the highlighted one) into the composer.
    /// Returns `false` (so enter sends) when there is nothing to complete:
    /// no list, or the command / name / reference is already typed in full.
    pub fn accept_suggestion(&mut self, ix: Option<usize>, cx: &mut Context<Self>) -> bool {
        let Some(s) = self.suggestions(cx) else { return false };
        let ix = ix.unwrap_or_else(|| self.selected_suggestion(cx)).min(s.len() - 1);
        let (text, cursor) = {
            let c = self.composer.read(cx);
            (c.text().to_string(), c.cursor_offset())
        };
        let (new_text, new_cursor) = match &s {
            Suggestions::Slash(items) => {
                let item = items[ix];
                let takes_args = item.help.usage.len() > item.command.len();
                let typed = squeeze(&text);
                if typed.starts_with(&format!("{} ", item.command)) || (typed == item.command && !takes_args) {
                    return false;
                }
                let completion = if takes_args { format!("{} ", item.command) } else { item.command.to_string() };
                let len = completion.len();
                (completion, len)
            }
            // Typed in full: enter sends.
            Suggestions::Mention { query, items, .. } if query.to_lowercase() == items[ix].handle => return false,
            Suggestions::Mention { start, items, .. } => complete_mention(&text, *start, cursor, &items[ix].handle),
            Suggestions::Reference { start, end, items, .. } if text.get(*start..*end) == Some(items[ix].insert.as_str()) => return false,
            Suggestions::Reference { start, end, items, .. } => return self.insert_completion(*start..*end, &items[ix].insert, cx),
            Suggestions::Prompt { start, end, items, .. } => return self.insert_completion(*start..*end, &items[ix].text, cx),
            // Typed in full and no arguments to give: enter sends. Otherwise complete (with the space arguments need).
            Suggestions::SkillCommand { query, items, .. } if skills::typed_in_full(&items[ix].info, query) => return false,
            Suggestions::SkillCommand { start, end, items, .. } => return self.insert_completion(*start..*end, &skills::completion(&items[ix].info), cx),
        };
        self.composer.update(cx, |c, cx| {
            c.set_text(new_text, cx);
            c.set_cursor(new_cursor, cx);
        });
        self.assist.selected = 0;
        cx.notify();
        true
    }

    /// Replace `range` of the composer's text with `text`, spaced from its
    /// neighbours (`assist::completion_text`).
    fn insert_completion(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) -> bool {
        let done = self.composer.update(cx, |c, cx| match assist::completion_text(c.text(), range.clone(), text) {
            Some(replacement) => {
                c.replace_range(range, &replacement, cx);
                true
            }
            None => false,
        });
        self.assist.selected = 0;
        cx.notify();
        done
    }

    // ───────────────────────────── sending ─────────────────────────────

    /// Enter or the send button: the room's delivery queue when it is engaged
    /// ([`Self::queue_engaged`]), else [`Self::send_text`].
    pub(super) fn submit_composer(&mut self, text: String, cx: &mut Context<Self>) -> bool {
        let Some(room) = self.room else { return false };
        if self.queue_engaged(room, &text, cx) {
            return self.enqueue_composer(room, text, cx);
        }
        self.send_text(text, true, cx)
    }

    /// Whether `text` from the composer goes to the queue. Never a slash
    /// command, nor with chips that aren't ready (the send path reports
    /// those). Otherwise yes when the room's route isn't Serial or when its
    /// queue is paused or holds messages (order is kept). A busy room agent
    /// alone does not engage it ([`QUEUE_WHILE_BUSY`]): mlcd queues that delivery.
    pub(super) fn queue_engaged(&self, room: Room, text: &str, cx: &App) -> bool {
        let text = text.trim_end();
        if text.trim_start().starts_with('/') || self.assist.attachments.iter().any(|a| !matches!(a.state, AttachmentState::Ready(_))) {
            return false;
        }
        if text.trim().is_empty() && self.assist.attachments.is_empty() {
            return false;
        }
        if self.compose.route(room).mode != QueueMode::Serial {
            return true;
        }
        let s = self.store.read(cx);
        if s.is_queue_paused(room) || !s.queue(room).jobs.is_empty() {
            return true;
        }
        QUEUE_WHILE_BUSY && self.is_busy(cx) && mention::find(text).is_empty()
    }

    /// Add the composer's text and ready chips to the room's queue.
    fn enqueue_composer(&mut self, room: Room, text: String, cx: &mut Context<Self>) -> bool {
        let text = text.trim_end().to_string();
        if !self.store.read(cx).connection.is_connected() {
            self.error = Some("Not connected to mlcd: message not sent".into());
            cx.notify();
            return false;
        }
        let route = self.compose.route(room);
        let ready: Vec<Attachment> = self
            .assist
            .attachments
            .iter()
            .filter_map(|a| match &a.state {
                AttachmentState::Ready(a) => Some(a.clone()),
                _ => None,
            })
            .collect();
        let ids = ready.iter().map(|a| a.id.clone()).collect();
        let res = self.store.update(cx, |s, cx| s.enqueue(room, text, ids, route.mode, route.targets, cx));
        match res {
            Ok(()) => {
                for a in ready {
                    self.compose.queued_files.insert(a.id.clone(), a);
                }
                release_chips(std::mem::take(&mut self.assist.attachments), cx);
                self.error = None;
                self.assist.notices.clear();
                self.compose.popover.close();
                self.list.set_follow_mode(gpui::FollowMode::Tail);
                self.composer.update(cx, |c, cx| c.clear(cx));
            }
            Err(e) => self.error = Some(e),
        }
        cx.notify();
        self.error.is_none()
    }

    /// Send `text` (and, from the composer, the ready attachments). A
    /// composer line starting with `/` that names a command runs it instead.
    pub(super) fn send_text(&mut self, text: String, from_composer: bool, cx: &mut Context<Self>) -> bool {
        let Some(room) = self.room else { return false };
        let text = text.trim_end().to_string();
        let attaching = from_composer && !self.assist.attachments.is_empty();
        if text.trim().is_empty() && !attaching {
            return false;
        }
        if !self.store.read(cx).connection.is_connected() {
            // Fail fast instead of waiting for the source's reconnect timeout.
            self.error = Some("Not connected to mlcd: message not sent".into());
            cx.notify();
            return false;
        }
        if self.pin_deleted() {
            return false;
        }
        if from_composer && assist::is_compact_command(&text) {
            return self.compact_command(&text, cx);
        }
        if from_composer && let Some(parsed) = slash::parse(&text) {
            return self.run_command_line(text, parsed, cx);
        }
        if attaching {
            let waiting = |f: fn(&AttachmentState) -> bool| self.assist.attachments.iter().any(|a| f(&a.state));
            let problem = if waiting(|s| matches!(s, AttachmentState::Uploading)) {
                Some("Attachments are still uploading: message not sent")
            } else if waiting(|s| matches!(s, AttachmentState::Failed(_))) {
                Some("Remove the attachments that failed before sending")
            } else {
                None
            };
            if let Some(p) = problem {
                self.error = Some(p.into());
                cx.notify();
                return false;
            }
        }
        let sent = if from_composer { std::mem::take(&mut self.assist.attachments) } else { Vec::new() };
        let ids: Vec<AttachmentId> = sent
            .iter()
            .filter_map(|a| match &a.state {
                AttachmentState::Ready(a) => Some(a.id.clone()),
                _ => None,
            })
            .collect();
        self.error = None;
        self.assist.notices.clear();
        self.compose.popover.close();
        self.list.set_follow_mode(gpui::FollowMode::Tail);
        if from_composer {
            self.composer.update(cx, |c, cx| c.clear(cx));
        }
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.post_message(room, text.clone(), ids, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            // Outside the update: when the widget went meanwhile the update
            // doesn't run, and the chips' painted thumbnails are still released.
            let mut sent = Some(sent);
            let _ = this.update(cx, |this, cx| {
                let sent = sent.take().unwrap_or_default();
                // Answers about a room no longer shown stay there.
                let here = this.room == Some(room);
                match res {
                    Ok(posted) => {
                        release_chips(sent, cx);
                        if here {
                            this.assist.notices = post_notices(&posted).into_iter().map(|n| Notice { notice: n, busy: false, error: None }).collect()
                        }
                    }
                    Err(e) => {
                        this.error = Some(format!("Send failed: {}", error_text(&e)));
                        if from_composer && here {
                            this.restore_unsent(&text, cx);
                            let mut back = sent;
                            back.append(&mut this.assist.attachments);
                            this.assist.attachments = back;
                        } else {
                            release_chips(sent, cx);
                            if from_composer {
                                // The widget shows another room now: the text waits in
                                // that room's draft (chips can't follow it there).
                                this.stash_unsent(room, &text);
                            }
                        }
                    }
                }
                cx.notify();
            });
            if let Some(gone) = sent {
                cx.update(|cx| release_chips(gone, cx));
            }
        })
        .detach();
        true
    }

    fn run_command_line(&mut self, line: String, parsed: Result<SlashCommand, SlashError>, cx: &mut Context<Self>) -> bool {
        let command = match parsed {
            Ok(c) => c,
            Err(SlashError(e)) => {
                // Keep the line for fixing.
                self.assist.command = Some(CommandOutcome { line, status: CommandStatus::Failed(e) });
                cx.notify();
                return false;
            }
        };
        let Some(category) = self.category(cx) else { return false };
        self.error = None;
        self.composer.update(cx, |c, cx| c.clear(cx));
        let task = self.store.update(cx, |s, cx| s.run_slash(command, category, cx));
        self.track_command(line, true, task, cx);
        true
    }

    /// Take away what has been shown long enough: an error line, a command answer, mention notices. Answers that
    /// wait for a click (`Turn off anyway`) stay. Returns whether anything is still shown.
    fn sweep_assist(&mut self, cx: &mut Context<Self>) -> bool {
        let now = std::time::Instant::now();
        let mut seen = std::mem::take(&mut self.assist.seen);
        let mut changed = false;
        if shown_for(&mut seen.error, self.error.as_ref(), now).is_some_and(|a| a >= ERROR_SHOWN) {
            self.error = None;
            changed = true;
        }
        let command = self.assist.command.clone();
        if let Some(age) = shown_for(&mut seen.command, command.as_ref(), now) {
            let limit = match command.as_ref().map(|c| &c.status) {
                Some(CommandStatus::Running) => Some(RUNNING_SHOWN),
                Some(CommandStatus::Done(CommandReply::NeedsConfirm { .. })) => None,
                _ => Some(ANSWER_SHOWN),
            };
            if limit.is_some_and(|l| age >= l) {
                self.assist.command = None;
                // A late answer of the command that never answered is not shown.
                self.assist.command_seq += 1;
                changed = true;
            }
        }
        let notices = (!self.assist.notices.is_empty()).then(|| self.assist.notices.clone());
        if shown_for(&mut seen.notices, notices.as_ref(), now).is_some_and(|a| a >= NOTICE_SHOWN) {
            self.assist.notices.clear();
            changed = true;
        }
        self.assist.seen = seen;
        if changed {
            cx.notify();
        }
        let more = self.error.is_some() || self.assist.command.is_some() || !self.assist.notices.is_empty();
        if !more {
            self.assist.sweeping.set(false);
        }
        more
    }

    /// Show `task`'s answer as the current command outcome.
    fn track_command(&mut self, line: String, restore_on_error: bool, task: gpui::Task<Result<CommandReply, String>>, cx: &mut Context<Self>) {
        self.assist.command_seq += 1;
        let seq = self.assist.command_seq;
        self.assist.command = Some(CommandOutcome { line: line.clone(), status: CommandStatus::Running });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.assist.command_seq != seq {
                    return;
                }
                let status = match res {
                    Ok(r) => CommandStatus::Done(r),
                    Err(e) => {
                        if restore_on_error {
                            this.restore_unsent(&line, cx);
                        }
                        CommandStatus::Failed(error_text(&e).to_string())
                    }
                };
                this.assist.command = Some(CommandOutcome { line, status });
                cx.notify();
            });
        })
        .detach();
    }

    /// The last slash command and its answer.
    pub fn command_outcome(&self) -> Option<&CommandOutcome> { self.assist.command.as_ref() }

    pub fn dismiss_command(&mut self, cx: &mut Context<Self>) {
        self.assist.command = None;
        cx.notify();
    }

    /// Answer "Turn off anyway" to a `/agent off` that asked first.
    pub fn confirm_agent_off(&mut self, cx: &mut Context<Self>) {
        let Some(CommandOutcome { line, status: CommandStatus::Done(CommandReply::NeedsConfirm { agent, name, .. }) }) = self.assist.command.clone()
        else {
            return;
        };
        let task = self.store.update(cx, |s, cx| s.agent_off(agent, true, cx));
        let store = self.store.clone();
        let command = SlashCommand::AgentOff { name: name.trim_start_matches('@').to_string(), confirm: true };
        let described = cx.spawn(async move |_, cx| match task.await {
            Ok(sw) => store.read_with(cx, |s, _| agentic::describe_reply(s, &command, &Response::AgentSwitched(sw), now_ms())),
            Err(e) => Err(e),
        });
        self.track_command(line, false, described, cx);
    }

    // ───────────────────────────── mention notices ─────────────────────────────

    /// Mention outcomes of the last posted message that need attention.
    pub fn notices(&self) -> &[Notice] { &self.assist.notices }

    pub fn dismiss_notice(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.assist.notices.len() {
            self.assist.notices.remove(ix);
            cx.notify();
        }
    }

    /// "Bring online" on notice `ix`: `AgentOn` delivering the message that
    /// mentioned the agent. The notice goes away when it worked.
    pub fn bring_online(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(Notice { notice: PostNotice::BringOnline { agent, message, .. }, busy: false, .. }) = self.assist.notices.get(ix).cloned() else {
            return;
        };
        self.assist.notices[ix].busy = true;
        self.assist.notices[ix].error = None;
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.agent_on(AgentRef::Id { id: agent }, Some(message), cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                let pos = this.assist.notices.iter().position(|n| matches!(&n.notice, PostNotice::BringOnline { agent: a, .. } if *a == agent));
                if let Some(pos) = pos {
                    match res {
                        Ok(_) => {
                            this.assist.notices.remove(pos);
                        }
                        Err(e) => {
                            let n = &mut this.assist.notices[pos];
                            n.busy = false;
                            n.error = Some(error_text(&e).to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ───────────────────────────── attachments ─────────────────────────────

    /// Files and pastes waiting to go out with the next message.
    pub fn pending_attachments(&self) -> &[PendingAttachment] { &self.assist.attachments }

    /// Drop every chip, releasing the thumbnails (the widget goes).
    pub(super) fn release_attachment_chips(&mut self, cx: &mut App) {
        release_chips(std::mem::take(&mut self.assist.attachments), cx);
    }

    /// Remove a chip (its thumbnail is released).
    pub fn remove_attachment(&mut self, key: u64, cx: &mut Context<Self>) {
        if let Some(ix) = self.assist.attachments.iter().position(|a| a.key == key) {
            let chip = self.assist.attachments.remove(ix);
            release_chips([chip], cx);
        }
        cx.notify();
    }

    fn push_attachment(&mut self, name: String, size: Option<u64>, state: AttachmentState, local: Option<LocalSource>) -> u64 {
        self.assist.next_key += 1;
        let key = self.assist.next_key;
        self.assist.attachments.push(PendingAttachment { key, name, size, state, local, thumbnail: None });
        key
    }

    fn check_size(&self, name: &str, size: u64) -> Option<String> {
        self.assist.max_bytes.filter(|max| size > *max).map(|max| att::too_large(name, size, max))
    }

    /// Attach files (picker, drop, pasted file references).
    pub fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            let name = att::clean_name(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "file");
            let meta = std::fs::metadata(&path);
            let refused = match &meta {
                Ok(m) if m.is_dir() => Some(format!("{name} is a folder; attach files one by one")),
                Ok(m) => self.check_size(&name, m.len()),
                Err(e) => Some(format!("can't read {name}: {e}")),
            };
            let size = meta.ok().map(|m| m.len());
            if let Some(e) = refused {
                self.push_attachment(name, size, AttachmentState::Failed(e), None);
                continue;
            }
            let key = self.push_attachment(name, size, AttachmentState::Uploading, Some(LocalSource::Path(path.clone())));
            self.upload(key, AttachmentSource::Path { path }, None, cx);
        }
        cx.notify();
    }

    /// Attach pasted content as a file called `name`.
    pub fn attach_bytes(&mut self, name: String, data: Vec<u8>, cx: &mut Context<Self>) {
        let name = att::clean_name(&name, "pasted");
        let size = data.len() as u64;
        if let Some(e) = self.check_size(&name, size) {
            self.push_attachment(name, Some(size), AttachmentState::Failed(e), None);
            cx.notify();
            return;
        }
        // Images keep their bytes until the thumbnail is decoded.
        let image = att::describe(&name, &data[..data.len().min(512)]).1 == AttachmentKind::Image;
        let local = image.then(|| LocalSource::Bytes(Arc::from(data.as_slice())));
        let key = self.push_attachment(name.clone(), Some(size), AttachmentState::Uploading, local);
        if data.len() > PASTE_INLINE_MAX {
            // mlcd names a file by its file name, so the paste goes in a folder
            // of its own under its real name (`pasted.png`), removed afterwards.
            let dir = std::env::temp_dir().join(format!("malachite-paste-{}-{key}", std::process::id()));
            let tmp = dir.join(&name);
            match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&tmp, &data)) {
                Ok(()) => self.upload(key, AttachmentSource::Path { path: tmp }, Some(dir), cx),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    self.finish_upload(key, Err(format!("can't stage the paste: {e}")), cx)
                }
            }
        } else {
            self.upload(key, AttachmentSource::Bytes { name, data }, None, cx);
        }
        cx.notify();
    }

    /// Upload `source` for chip `key`; `cleanup` (a staging folder) is removed
    /// once mlcd answered.
    fn upload(&mut self, key: u64, source: AttachmentSource, cleanup: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(category) = self.category(cx) else {
            if let Some(dir) = cleanup {
                let _ = std::fs::remove_dir_all(dir);
            }
            self.finish_upload(key, Err("open a channel of a project to attach files".into()), cx);
            return;
        };
        self.assist.category = Some(category);
        let task = self.store.update(cx, |s, cx| s.add_attachment(category, source, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            if let Some(dir) = cleanup {
                let _ = std::fs::remove_dir_all(dir);
            }
            let _ = this.update(cx, |this, cx| {
                this.finish_upload(key, res, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn finish_upload(&mut self, key: u64, res: Result<Attachment, String>, cx: &mut Context<Self>) {
        let Some(p) = self.assist.attachments.iter_mut().find(|a| a.key == key) else { return };
        p.state = match res {
            Ok(a) => {
                p.size = Some(a.size);
                p.name = a.name.clone();
                AttachmentState::Ready(a)
            }
            Err(e) => AttachmentState::Failed(error_text(&e).to_string()),
        };
        let image = matches!(&p.state, AttachmentState::Ready(a) if crate::attachment::effective_kind(a) == AttachmentKind::Image);
        let decode = image && p.local.is_some();
        if !decode {
            p.local = None;
        }
        if decode {
            self.load_thumbnail(key, cx);
        }
    }

    /// Decode the thumbnail of chip `key` from its local content, off the
    /// main thread, with the transcript's bounds (`attachments::decode_image`:
    /// size-capped, an SVG is drawn from its own bytes only). It is dropped
    /// at once when the chip went meanwhile; a chip that can't be decoded
    /// keeps its file glyph.
    fn load_thumbnail(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(local) = self.assist.attachments.iter().find(|a| a.key == key).and_then(|a| a.local.clone()) else { return };
        let decoder = cx.image_decoder().clone();
        let svg = cx.svg_renderer();
        cx.spawn(async move |this, cx| {
            let decoded = cx
                .background_spawn(async move {
                    match &local {
                        LocalSource::Path(path) => super::attachments::decode_image(path, &*decoder, &svg),
                        LocalSource::Bytes(bytes) => super::attachments::decode_image_bytes(bytes, &*decoder, &svg),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let chip = this.assist.attachments.iter_mut().find(|a| a.key == key && a.thumbnail.is_none());
                match (decoded, chip) {
                    (Ok(image), Some(chip)) => {
                        chip.thumbnail = Some(image);
                        chip.local = None;
                        cx.notify();
                    }
                    (Ok(image), None) => cx.drop_image(image, None),
                    (Err(_), Some(chip)) => chip.local = None,
                    (Err(_), None) => {}
                }
            });
        })
        .detach();
    }

    /// Put stored attachments back as ready chips (a queued message returned
    /// to the editor). Returns how many this widget doesn't know.
    fn readd_attachments(&mut self, ids: &[AttachmentId], cx: &App) -> usize {
        let mut missing = 0;
        for id in ids {
            match self.compose.queued_files.get(id).cloned() {
                Some(a) if !self.assist.attachments.iter().any(|p| matches!(&p.state, AttachmentState::Ready(r) if r.id == *id)) => {
                    self.push_attachment(a.name.clone(), Some(a.size), AttachmentState::Ready(a), None);
                    self.assist.category = self.category(cx);
                }
                Some(_) => {}
                None => missing += 1,
            }
        }
        missing
    }

    /// Ask for files to attach (the platform's file picker).
    pub fn pick_files(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Attach".into()) });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |this, cx| this.attach_paths(paths, cx));
            }
        })
        .detach();
    }

    /// Paste images or file references from the clipboard as attachments.
    /// Returns `false` when the clipboard holds only text (the text area pastes it).
    pub fn paste_attachments(&mut self, cx: &mut Context<Self>) -> bool {
        if self.room.is_none() {
            return false;
        }
        let Some(item) = cx.read_from_clipboard() else { return false };
        let mut took = false;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(img) => {
                    self.attach_bytes(format!("pasted.{}", image_extension(img.format().mime_type())), img.bytes().to_vec(), cx);
                    took = true;
                }
                ClipboardEntry::ExternalPaths(p) if !p.paths().is_empty() => {
                    self.attach_paths(p.paths().to_vec(), cx);
                    took = true;
                }
                _ => {}
            }
        }
        took
    }

    // ───────────────────────────── keyboard ─────────────────────────────

    /// Wrap the composer box with the suggestion keys, the composer
    /// shortcuts, paste and drop handling.
    pub(super) fn composer_handlers(&self, el: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        let accent = cx.theme().colors.accent;
        el.capture_action(cx.listener(|this, _: &Up, w, cx| {
            if this.move_suggestion(-1, cx) || this.pick_completion(-1, w, cx) {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, _: &Down, w, cx| {
            if this.move_suggestion(1, cx) || this.pick_completion(1, w, cx) {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, _: &Submit, w, cx| {
            if this.accept_suggestion(None, cx) || this.pick_completion(0, w, cx) {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, _: &Paste, _, cx| {
            if this.paste_attachments(cx) {
                cx.stop_propagation();
            }
        }))
        .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, w, cx| {
            // Input methods first.
            if this.composer.read(cx).buffer().marked_range().is_some() {
                return;
            }
            let m = &ev.keystroke.modifiers;
            let key = ev.keystroke.key.as_str();
            let handled = if m.control || m.alt || m.platform || m.shift {
                this.composer_shortcut(key, m, w, cx)
            } else {
                match key {
                    "tab" => this.accept_suggestion(None, cx) || this.pick_completion(0, w, cx),
                    "escape" => this.dismiss_suggestions(cx) || this.close_popover(cx),
                    _ => false,
                }
            };
            if handled {
                cx.stop_propagation();
            }
        }))
        .drag_over::<ExternalPaths>(move |style, _, _, _| style.border_color(accent))
        .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| this.attach_paths(paths.paths().to_vec(), cx)))
    }

    /// ⌘⇧M model picker, ⌘/ prompt library, ⌘⇧D delivery, ⌘1…⌘9 favorite
    /// models (ctrl on other systems). Returns whether the key was used.
    fn composer_shortcut(&mut self, key: &str, m: &Modifiers, w: &mut Window, cx: &mut Context<Self>) -> bool {
        if !is_secondary_only(m, cx) || self.room.is_none() {
            return false;
        }
        match (key, m.shift) {
            ("m", true) => {
                if self.delivery_agent(cx).is_some() {
                    self.toggle_picker(None, w, cx);
                }
                true
            }
            ("/", false) => {
                self.toggle_popover(assist::Panel::Prompts, w, cx);
                true
            }
            ("d", true) => {
                self.toggle_popover(assist::Panel::Queue, w, cx);
                true
            }
            (k, false) => match k.parse::<usize>() {
                Ok(n @ 1..=9) => self.favorite(n - 1, cx),
                _ => false,
            },
            _ => false,
        }
    }

    /// Escape: close the open popover. Returns whether one was open.
    fn close_popover(&mut self, cx: &mut Context<Self>) -> bool {
        if self.compose.picker.is_some() {
            self.compose.picker = None;
        } else if self.compose.popover.panel.is_some() {
            self.compose.popover.close();
        } else {
            return false;
        }
        cx.notify();
        true
    }

    // ───────────────────────────── rendering ─────────────────────────────

    /// The composer: error, command answers and notices, the next-step strip
    /// and queue summary, the card (suggestions, chips, text, controls) and
    /// its popovers.
    pub(super) fn render_composer(&self, agent: Option<&AgentInfo>, busy: bool, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        // Something is said above the box: make sure it goes away by itself (one task, only while something shows).
        if (self.error.is_some() || self.assist.command.is_some() || !self.assist.notices.is_empty()) && !self.assist.sweeping.replace(true) {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                    match this.update(cx, |this, cx| this.sweep_assist(cx)) {
                        Ok(true) => {}
                        _ => break,
                    }
                }
            })
            .detach();
        }
        let mode_chip = agent.map(|a| self.mode_chip(a, "chat-mode-chip-composer", cx));
        let cards = self.render_assist_cards(cx);
        let attachments = self.render_attachments(cx);
        let suggestions = self.render_suggestions(window, cx);
        let input_box = self.composer_handlers(div().id("chat-composer-box"), cx);
        let cx: &Context<Self> = cx;
        let t = cx.theme();
        let c = &t.colors;
        let has_room = self.room.is_some();
        let text = self.composer.read(cx).text();
        let empty = text.trim().is_empty();
        let attaching = !self.assist.attachments.is_empty();
        let connected = self.store.read(cx).connection.is_connected();
        let disabled = !has_room || (empty && !attaching) || !connected;
        let enqueue = !disabled && self.room.is_some_and(|r| self.queue_engaged(r, text, cx));
        let stop = busy && empty && !attaching;
        let focused = self.composer.read(cx).is_focused(window);
        let open = self.compose.picker.is_some() || self.compose.popover.panel.is_some() || suggestions.is_some();
        let show_tips = !open;
        let compact = self.compact_header;
        let short = self.compact_height;
        let tokens = agent.map(|a| a.input_tokens + a.output_tokens).unwrap_or(0);
        let route = self.room.map(|r| self.compose.route(r)).unwrap_or_default();
        let delivery = self.delivery_agent(cx);
        let next = self.inline_suggestions(cx);

        let trigger = self.compose.popover.trigger.clone();
        let mut controls = row()
            .w_full()
            .min_w_0()
            .gap(px(if compact { 2. } else { 5. }))
            .mt(px(if short { 4. } else { 8. }))
            .child(
                control("chat-attach", "Attach files", cx)
                    .w(px(33.))
                    .child(icon(ic::ATTACH).text_size(px(19.)))
                    .when(show_tips, |d| d.tooltip(Tooltip::text("Attach files · drop or paste images")))
                    .when(!has_room, |d| d.opacity(0.5).cursor(CursorStyle::Arrow))
                    .when(has_room, |d| d.on_click(cx.listener(|this, _, _, cx| this.pick_files(cx)))),
            )
            .child(
                div()
                    .flex_none()
                    .on_children_prepainted(move |bounds, _, _| trigger.set(bounds.first().copied()))
                    .child(self.assist_button(show_tips, next.first(), cx)),
            )
            .children(mode_chip)
            .child(
                space()
                    .overflow_hidden()
                    .when(show_tips && !compact && has_room, |d| d.pl(px(4.)).child(Label::faint(hint()).small().truncate())),
            )
            .when(tokens > 0 && !compact, |d| d.child(Label::faint(format!("{} tokens", crate::model::compact_count(tokens))).small()))
            .when(!connected, |d| d.child(Label::new("Not connected").color(LabelColor::Danger).small()));
        if let Some(a) = &delivery {
            let anchor = self.compose.anchor.clone();
            controls = controls.child(
                div()
                    .flex()
                    .min_w_0()
                    .flex_shrink_1()
                    .on_children_prepainted(move |bounds, _, _| anchor.set(bounds.first().copied()))
                    .child(self.model_trigger(a, show_tips, cx)),
            );
        } else if has_room && route.mode != QueueMode::Serial {
            let label = match route.targets.len() {
                0 => "Choose agents".to_string(),
                1 => "Unavailable".to_string(),
                n => format!("{n} agents"),
            };
            controls = controls.child(
                control("recipients", "Choose recipients", cx)
                    .flex_shrink_1()
                    .min_w_0()
                    .child(icon(ic::AGENT))
                    .child(div().truncate().child(label))
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_popover(assist::Panel::Queue, w, cx))),
            );
        } else if has_room {
            controls = controls.child(Label::faint("No agent in this room").small().truncate()).child(
                control("add-agent", "New agent", cx)
                    .child(icon(ic::PLUS))
                    .when(!compact, |d| d.child("New agent"))
                    .on_click(|ev, w, cx| show_menu(Surface::Create, ev.position(), w, cx)),
            );
        }
        controls = controls.child(self.send_button(stop, enqueue, disabled, show_tips, connected, cx));

        let origin = self.compose.popover.origin.clone();
        let shell = input_box
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .pt(px(if short { 8. } else { 14. }))
            .px(px(if compact { 8. } else { 14. }))
            .pb(px(if short { 8. } else { 12. }))
            .rounded(t.metrics.radius_lg)
            .border_1()
            .border_color(if focused { c.accent.opacity(0.68) } else { c.border })
            .bg(c.surface)
            .children(suggestions)
            .children(attachments.map(|a| div().mx(px(6.)).mb(px(10.)).child(a)))
            .child(div().px(px(7.)).min_h(px(if short { 24. } else { 42. })).child(self.composer.clone()))
            .child(controls);
        column()
            .flex_none()
            .relative()
            .w_full()
            .min_w_0()
            .pt(px(if short { 4. } else { 12. }))
            .pb(px(if short { 8. } else { 20. }))
            .when_some(self.error.clone(), |d, e| {
                d.child(
                    row()
                        .gap(px(8.))
                        .mb(px(6.))
                        .pl(px(10.))
                        .pr(px(2.))
                        .py(px(2.))
                        .bg(c.danger.opacity(0.08))
                        .rounded(t.metrics.radius)
                        .text_color(c.danger)
                        .child(icon(ic::ERROR))
                        .child(div().flex_1().min_w_0().child(Label::new(e).color(LabelColor::Danger).small()))
                        .child(IconButton::new("chat-error-dismiss", icons::CLOSE).tooltip("Dismiss error").on_click(cx.listener(|this, _, _, cx| {
                            this.error = None;
                            cx.notify();
                        }))),
                )
            })
            .children(cards)
            .children(self.assist_strip(next, cx))
            .child(
                column()
                    .w_full()
                    .min_w_0()
                    .on_children_prepainted(move |bounds, _, _| {
                        if let Some(b) = bounds.first() {
                            origin.set(Some(b.origin - point(px(0.), px(8.))));
                        }
                    })
                    .child(shell),
            )
            .children(self.assist_panel(window, cx))
            .children(delivery.as_ref().and_then(|a| self.picker_view(a, window, cx)))
            .into_any_element()
    }

    /// The round send button: Stop while the room's agent answers and nothing
    /// is typed, "Add to queue" when the queue is engaged, else Send.
    fn send_button(&self, stop: bool, enqueue: bool, disabled: bool, show_tips: bool, connected: bool, cx: &Context<Self>) -> AnyElement {
        let c = &cx.theme().colors;
        let active = stop || !disabled;
        let hover_bg = if stop { c.border_strong } else { c.accent_hover };
        let enter = keys::label("enter");
        let (name, tip, meta) = if stop {
            ("Stop response", "Cancel the current turn", None)
        } else if enqueue {
            ("Add to queue", "Add to queue", Some(enter))
        } else if active {
            ("Send message", "Send", Some(enter))
        } else if !connected {
            ("Send unavailable", "Waiting for connection", None)
        } else {
            ("Send unavailable", "Write a message or attach a file", None)
        };
        row()
            .id(if stop { "chat-stop" } else { "chat-send" })
            .flex_none()
            .justify_center()
            .role(Role::Button)
            .aria_label(name)
            .aria_disabled(!active)
            .when(show_tips, |d| match meta {
                Some(meta) => d.tooltip(Tooltip::with_meta(tip, meta)),
                None => d.tooltip(Tooltip::text(tip)),
            })
            .size(px(34.))
            .border_1()
            .border_color(transparent_black())
            .rounded_full()
            .bg(if active && !stop { c.accent } else { c.elevated })
            .text_color(if stop {
                c.text
            } else if active {
                c.accent_text
            } else {
                c.text_faint
            })
            .child(icon(if stop {
                ic::STOP
            } else if enqueue {
                ic::PLUS
            } else {
                ic::REPLY
            })
            .text_size(px(19.)))
            .when(active, |d| {
                d.cursor_pointer()
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(|s| s.border_color(white()))
                    .hover(move |style| style.bg(hover_bg))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if stop {
                            this.stop(cx);
                        } else {
                            this.send_from_composer(cx);
                            w.focus(&this.composer.focus_handle(cx), cx);
                        }
                    }))
            })
            .when(!active, |d| d.cursor(CursorStyle::Arrow))
            .into_any_element()
    }

    /// Suggestions: a popover above the composer card (in the composer box's
    /// element tree, so its keys stay captured).
    pub(super) fn render_suggestions(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = self.suggestions(cx)?;
        let selected = self.selected_suggestion(cx);
        let t = cx.theme();
        let c = &t.colors;
        let mut list = column()
            .id("chat-suggestions")
            .max_h(px(240.))
            .overflow_y_scroll()
            .track_scroll(&self.compose.list_scroll)
            .mx(px(7.))
            .gap(px(2.));
        let line = |ix: usize| {
            row()
                .id(("chat-suggestion", ix))
                .flex_none()
                .min_w_0()
                .h(px(34.))
                .gap(px(9.))
                .px(px(10.))
                .rounded(px(10.))
                .cursor_pointer()
                .when(ix == selected, |d| d.bg(c.accent_subtle))
                .hover(|d| d.bg(c.hover))
        };
        let glyph = |g: &'static str, ix: usize| icon(g).text_color(if ix == selected { c.accent } else { c.text_muted });
        let (title, head_glyph) = match &s {
            Suggestions::Slash(_) => ("Commands", ic::TERMINAL),
            Suggestions::Mention { .. } => ("Mention an agent", ic::AGENT),
            Suggestions::Reference { .. } => ("Reference a conversation", ic::HASH),
            Suggestions::Prompt { .. } => ("Prompts", ic::SPARK),
            Suggestions::SkillCommand { .. } => ("Skill commands", ic::SPARK),
        };
        match &s {
            Suggestions::Slash(items) => {
                for (ix, item) in items.iter().enumerate() {
                    list = list.child(
                        line(ix)
                            .child(Label::new(item.help.usage).mono().small())
                            .child(div().flex_1().min_w_0().child(Label::faint(item.help.about).small().truncate()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.accept_suggestion(Some(ix), cx);
                            })),
                    );
                }
            }
            Suggestions::Mention { items, .. } => {
                for (ix, item) in items.iter().enumerate() {
                    let same = item.handle == item.name.to_lowercase();
                    let state = if item.builtin { format!("{} · built-in", lifecycle_word(item.lifecycle)) } else { lifecycle_word(item.lifecycle).to_string() };
                    list = list.child(
                        line(ix)
                            .child(StatusDot::new(dot(item.lifecycle)))
                            .child(Label::new(format!("@{}", item.handle)).small())
                            .when(!same, |d| d.child(Label::faint(item.name.clone()).small()))
                            .child(div().flex_1())
                            .child(Label::faint(state).small())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.accept_suggestion(Some(ix), cx);
                            })),
                    );
                }
            }
            Suggestions::Reference { items, .. } => {
                for (ix, item) in items.iter().enumerate() {
                    // A color the person gave the channel's icon wins over the selection tint.
                    let tint = t.channel_color(item.tint.as_deref());
                    list = list.child(
                        line(ix)
                            .child(match tint {
                                Some(color) => icon(item.glyph).text_color(color),
                                None => glyph(item.glyph, ix),
                            })
                            .child(div().flex_1().min_w_0().truncate().text_color(c.text).font_weight(FontWeight::MEDIUM).child(item.label.clone()))
                            .child(div().max_w(px(155.)).truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(item.detail.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.accept_suggestion(Some(ix), cx);
                            })),
                    );
                }
            }
            Suggestions::SkillCommand { items, .. } => {
                for (ix, item) in items.iter().enumerate() {
                    // Positions are in `skill:command`; the label has the slash in front.
                    let positions: Vec<usize> = item.positions.iter().map(|p| p + 1).collect();
                    list = list.child(
                        line(ix)
                            .child(glyph(ic::SPARK, ix))
                            .child(mlc_ui_kit::HighlightedLabel::new(format!("/{}", item.label()), positions))
                            .when_some(item.info.args_hint.clone().filter(|h| !h.trim().is_empty()), |d, h| d.child(Label::faint(h).mono().small()))
                            .child(div().flex_1().min_w_0().child(Label::faint(item.info.description.clone()).small().truncate()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.accept_suggestion(Some(ix), cx);
                            })),
                    );
                }
            }
            Suggestions::Prompt { items, .. } => {
                for (ix, item) in items.iter().enumerate() {
                    list = list.child(
                        line(ix)
                            .child(glyph(item.glyph, ix))
                            .child(div().flex_1().min_w_0().truncate().text_color(c.text).font_weight(FontWeight::MEDIUM).child(item.title.clone()))
                            .child(div().max_w(px(155.)).truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(item.detail.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.accept_suggestion(Some(ix), cx);
                            })),
                    );
                }
            }
        }
        let skill_commands = match &s {
            Suggestions::Slash(_) => self.agent(cx).map_or(0, |a| self.store.read(cx).skill_commands_for(a.id).len()),
            _ => 0,
        };
        let detail = match &s {
            Suggestions::Prompt { items, .. } => items.get(selected).map(|p| p.text.clone()),
            Suggestions::SkillCommand { items, .. } => items.get(selected).map(|s| match s.info.args_hint.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
                Some(h) => format!("{}  ·  {h}", s.info.description),
                None => s.info.description.clone(),
            }),
            // The built-in list does not show skill commands: say how to find them.
            Suggestions::Slash(_) if skill_commands > 0 => Some(format!("{skill_commands} skill commands: type / and a skill name, like /{}", self.agent(cx).and_then(|a| self.store.read(cx).skill_commands_for(a.id).first().map(|c| format!("{}:{}", c.skill, c.command))).unwrap_or_default())),
            _ => None,
        };
        let head = row()
            .flex_none()
            .h(px(40.))
            .px(px(14.))
            .gap(px(9.))
            .child(icon(head_glyph).text_color(c.accent))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title));
        let footer = column()
            .flex_none()
            .px(px(15.))
            .py(px(8.))
            .gap(px(4.))
            .mt(px(6.))
            .bg(c.background)
            .text_color(c.text_muted)
            .text_size(t.metrics.text_xs)
            .when_some(detail, |d, text| d.child(div().line_height(px(18.)).truncate().child(text)))
            .child(
                row()
                    .gap(px(6.))
                    .child(icon(ic::UP).text_size(px(13.)))
                    .child(icon(ic::DOWN).text_size(px(13.)))
                    .child("Navigate")
                    .child(space())
                    .child(format!("{} or {} to insert", keys::label("tab"), keys::label("enter")))
                    .child(space())
                    .child(format!("{} to close", keys::label("escape"))),
            );
        let viewport = window.viewport_size();
        let panel = column()
            .occlude()
            .w(px(458.).min(viewport.width - px(24.)))
            .rounded(px(18.))
            .bg(c.surface)
            .border_1()
            .border_color(c.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .text_size(t.metrics.text_sm)
            .text_color(c.text)
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.assist.dismissed = true;
                cx.notify();
            }))
            .child(head)
            .child(list)
            .child(footer);
        // Over the transcript, above the card: an absolute child of the composer
        // box (painted after the transcript), not a deferred overlay, so it is
        // drawn with the chat in one pass (a deferred element, `frost` included,
        // can't be drawn by `VisualTestContext::draw`: its arena is cleared
        // before the window's next frame prepaints it). The frost is the same
        // shade, painted first in the same container: from the window's top
        // left down to the card, clipped by the pane like the list.
        let frost = self.compose.popover.origin.get().map(|origin| {
            let reduced = cx.try_global::<mlc_ui_theme::ReduceEffects>().is_some_and(|r| r.0);
            let card_top = origin.y + px(8.);
            div()
                .absolute()
                .bottom_0()
                .left(-origin.x)
                .w(viewport.width)
                .h(card_top.max(px(0.)))
                .bg(black().opacity(if reduced { 0.40 } else { 0.15 }))
        });
        Some(div().absolute().bottom_full().left_0().pb(px(8.)).children(frost).child(panel).into_any_element())
    }

    /// Pending attachment chips, inside the composer box.
    pub(super) fn render_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.assist.attachments.is_empty() {
            return None;
        }
        let t = cx.theme();
        let c = &t.colors;
        let mut row = div().flex().flex_wrap().gap(px(6.));
        for a in &self.assist.attachments {
            let key = a.key;
            let (kind, detail, color) = match &a.state {
                AttachmentState::Uploading => (None, "uploading…".to_string(), LabelColor::Faint),
                AttachmentState::Ready(att) => (Some(att.kind), format!("{} · {}", att::human_size(att.size), att.mime), LabelColor::Faint),
                AttachmentState::Failed(e) => (None, e.clone(), LabelColor::Danger),
            };
            let failed = matches!(a.state, AttachmentState::Failed(_));
            if let Some(image) = a.thumbnail.clone() {
                row = row.child(thumbnail_chip(a, image, c, cx));
                continue;
            }
            row = row.child(
                div()
                    .id(("chat-attachment", key))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .max_w(px(420.))
                    .h(px(34.))
                    .pl(px(8.))
                    .pr(px(2.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(if failed { c.danger } else { c.border })
                    .bg(c.sidebar)
                    .child(icon(chip_glyph(kind, &a.name)).text_color(c.text_muted))
                    .child(Label::new(a.name.clone()).small().truncate())
                    .child(div().min_w_0().child(Label::new(detail).color(color).small().truncate()))
                    .child(IconButton::new(("chat-attachment-remove", key), icons::CLOSE).size(ButtonSize::Sm).tooltip(format!("Remove {}", a.name)).on_click(
                        cx.listener(move |this, _, _, cx| this.remove_attachment(key, cx)),
                    )),
            );
        }
        Some(row.into_any_element())
    }

}

/// A ready image chip: its 66 px thumbnail with the remove control over the
/// top right corner and the name in the tooltip.
fn thumbnail_chip(a: &PendingAttachment, image: Arc<RenderImage>, c: &mlc_ui_theme::Colors, cx: &Context<ChatWidget>) -> AnyElement {
        let key = a.key;
        let name: SharedString = a.name.clone().into();
        let fallback = name.clone();
        let file_color = c.text_muted;
        div()
            .id(("chat-attachment", key))
            .debug_selector(|| THUMBNAIL_SELECTOR.into())
            .relative()
            .flex_none()
            .size(px(THUMBNAIL_PX))
            .rounded(px(10.))
            .border_1()
            .border_color(c.border)
            .bg(c.sidebar)
            .overflow_hidden()
            .tooltip(Tooltip::text(name.clone()))
            .child(img(ImageSource::Render(image)).size_full().object_fit(ObjectFit::Cover).with_fallback(move || {
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(3.))
                    .child(icon(icons::FILE).size(px(22.)).text_color(file_color))
                    .child(div().max_w(px(62.)).px(px(3.)).text_xs().truncate().child(fallback.clone()))
                    .into_any_element()
            }))
            .child(
                div()
                    .id(("chat-attachment-remove", key))
                    .absolute()
                    .top(px(3.))
                    .right(px(3.))
                    .size(px(22.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .border_1()
                    .border_color(c.border_strong)
                    .bg(black().opacity(0.8))
                    .text_color(white())
                    .cursor(CursorStyle::PointingHand)
                    .role(Role::Button)
                    .aria_label(format!("Remove {name}"))
                    .tooltip(Tooltip::text(format!("Remove {name}")))
                    .child(icon(icons::CLOSE).size(px(13.)))
                    .on_click(cx.listener(move |this, _, _, cx| this.remove_attachment(key, cx))),
            )
            .into_any_element()
}

impl ChatWidget {
    /// Slash command answer and mention notices, above the composer box.
    pub(super) fn render_assist_cards(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.assist.command.is_none() && self.assist.notices.is_empty() {
            return None;
        }
        let t = cx.theme();
        let c = &t.colors;
        let card = || div().flex().flex_col().gap(px(4.)).mb(px(6.)).px(px(10.)).py(px(6.)).rounded(t.metrics.radius).border_1().border_color(c.border).bg(c.surface);
        let mut col = div().flex().flex_col();
        if let Some(cmd) = &self.assist.command {
            let head = div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_1().min_w_0().child(Label::faint(cmd.line.clone()).mono().small().truncate()))
                .child(IconButton::new("chat-command-dismiss", icons::CLOSE).on_click(cx.listener(|this, _, _, cx| this.dismiss_command(cx))));
            let mut body = card().id("chat-command").child(head);
            body = match &cmd.status {
                CommandStatus::Running => body.child(Label::faint(if assist::is_compact_command(&cmd.line) { "Summarizing earlier turns…" } else { "Running…" }).small()),
                CommandStatus::Failed(e) => body.child(Label::new(e.clone()).color(LabelColor::Danger).small()),
                CommandStatus::Done(CommandReply::Info { title, lines }) => {
                    body.child(Label::new(title.clone()).small().bold()).children(lines.iter().map(|l| Label::muted(l.clone()).small()))
                }
                CommandStatus::Done(CommandReply::Refused { reason }) => body.child(Label::new(reason.clone()).color(LabelColor::Warning).small()),
                CommandStatus::Done(CommandReply::NeedsConfirm { name, reason, .. }) => body.child(Label::new(reason.clone()).color(LabelColor::Warning).small()).child(
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(Button::danger("chat-confirm-off", SharedString::from(format!("Turn {name} off anyway"))).size(ButtonSize::Sm).on_click(
                            cx.listener(|this, _, _, cx| this.confirm_agent_off(cx)),
                        ))
                        .child(Button::ghost("chat-confirm-cancel", "Cancel").size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| this.dismiss_command(cx)))),
                ),
            };
            col = col.child(body);
        }
        for (ix, n) in self.assist.notices.iter().enumerate() {
            let line = div().flex().items_center().gap(px(6.));
            let line = match &n.notice {
                PostNotice::BringOnline { name, lifecycle, .. } => {
                    let why = if *lifecycle == Lifecycle::Error { "stopped on an error" } else { "offline" };
                    line.child(StatusDot::new(dot(*lifecycle)))
                        .child(div().flex_1().min_w_0().child(Label::new(format!("@{} is {why}: not delivered yet", mlc_protocol::mention::handle(name))).small()))
                        .child(
                            Button::primary(("chat-bring-online", ix), if n.busy { "Starting…" } else { "Bring online" })
                                .size(ButtonSize::Sm)
                                .disabled(n.busy)
                                .on_click(cx.listener(move |this, _, _, cx| this.bring_online(ix, cx))),
                        )
                }
                PostNotice::Unknown { error, .. } => line.child(div().flex_1().min_w_0().child(Label::new(error.clone()).color(LabelColor::Danger).small())),
                PostNotice::NotRouted { reason } => line.child(div().flex_1().min_w_0().child(Label::new(reason.clone()).color(LabelColor::Warning).small())),
            };
            let line = line.child(IconButton::new(("chat-notice-dismiss", ix), icons::CLOSE).on_click(cx.listener(move |this, _, _, cx| this.dismiss_notice(ix, cx))));
            col = col.child(
                card()
                    .id(("chat-notice", ix))
                    .child(line)
                    .when_some(n.error.clone(), |d, e| d.child(Label::new(e).color(LabelColor::Danger).small())),
            );
        }
        Some(col.into_any_element())
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_thing_is_timed_from_when_it_last_changed() {
        let t0 = Instant::now();
        let mut slot: Option<(String, Instant)> = None;
        assert_eq!(shown_for(&mut slot, None, t0), None);
        let a = "Send failed".to_string();
        assert_eq!(shown_for(&mut slot, Some(&a), t0), Some(Duration::ZERO));
        assert_eq!(shown_for(&mut slot, Some(&a), t0 + Duration::from_secs(13)), Some(Duration::from_secs(13)));
        // Another text starts the clock again; nothing shown forgets it.
        let b = "Another".to_string();
        assert_eq!(shown_for(&mut slot, Some(&b), t0 + Duration::from_secs(14)), Some(Duration::ZERO));
        assert_eq!(shown_for(&mut slot, None, t0 + Duration::from_secs(15)), None);
        assert!(slot.is_none() || slot.as_ref().is_some_and(|(s, _)| s == "Another"));
    }
}
