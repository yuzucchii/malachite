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
//! * The hold bar (docs/specs/usage.md §5): while the room's agent waits on a usage hold and no turn runs, the busy
//!   line's place above the box says why ("Waiting for Claude's 5-hour limit · resumes at 2:00 pm (in 1 h 12 m)")
//!   with Resume now / Cancel, or Raise cap… / Cancel at a dollar cap (a small editor under the words). Its words
//!   are redrawn when they change (a countdown's minute), not every frame.
//! * The attach hint (docs/specs/capabilities.md §1): an image, PDF, document or audio file the recipient's model
//!   cannot open itself gets one line above the box saying who will ("The image will be described by Gemini 3.5
//!   Flash, the vision helper") or the fix. The agent's capabilities are asked once per agent, model and
//!   capability revision ([`AppStore::resolve_for_agent`]).
//!
//! * The effort slider in the control row, or the chip that opens it, and the question before an agent goes to Pragma
//!   (`composer/effort.rs`).
//!
//! Keyboard: while suggestions are shown, up / down move, enter or tab
//! accept and escape hides them (captured before the text area sees them).
//! ⌘⇧M opens the model picker, ⌘/ the prompt library, ⌘⇧D the delivery
//! panel and ⌘1…⌘9 apply a favorite model.
//!
//! [`StoreState::mention_candidates`]: mlc_ui_state::StoreState::mention_candidates

mod assist;
// The effort slider and the question before Pragma.
mod effort;
#[cfg(test)]
mod effort_tests;
// Popups that hang from the box or from a button in it.
mod hang;
mod picker;
mod queue;
// `/skill:command` completion (package U2, docs/specs/skills.md section 9).
mod skills;
pub use skills::SkillSuggestion;
mod suggestions;
mod edit;
pub(in crate::chat) use edit::is_last;
pub use edit::{EDITING_CANCEL_SELECTOR, EDITING_SELECTOR};

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    Anchor, AnchoredPositionMode, AnyElement, App, Bounds, ClipboardEntry, Context, CursorStyle, Div, ElementId, Entity, ExternalPaths,
    Focusable, FontWeight, ImageSource, IntoElement, KeyDownEvent, Modifiers, MouseDownEvent, ObjectFit, PathPromptOptions, Pixels, Point, RenderImage,
    Role, ScrollHandle, SharedString, Stateful, Subscription, Task, Window, anchored, black, deferred, div, img, point, prelude::*, px,
    transparent_black, white,
};
use mlc_protocol::attachment::{self as att, Attachment, AttachmentKind, AttachmentSource};
use mlc_protocol::capability::{Capability, HarnessServices, Resolution, ResolvedCapabilities, fixes};
use mlc_protocol::media::{InputKind, input_kind};
use mlc_protocol::usage::{CapScope, HoldReason, format_usd, parse_usd};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::slash::{self, SlashCommand, SlashError};
use mlc_protocol::*;
use mlc_ui_kit::input::{Down, Paste, Submit, Up};
use mlc_ui_kit::layout::{column, row};
use mlc_ui_kit::{Button, ButtonSize, DotStatus, IconButton, InputEvent, Label, LabelColor, ScrollExt, StatusDot, TextInput, Tooltip, icons, icons as ic};
use mlc_ui_state::agentic::{
    self as agentic, CommandReply, ComposerToken, MentionCandidate, PostNotice, SlashSuggestion, complete_mention, composer_token,
    error_text, post_notices, slash_suggestions,
};
use mlc_ui_state::{AgentCapabilities, AppStore, Delivery, QueueMode, QueueSnapshot, StoreState, Surface, show_menu};
use mlc_ui_theme::{ActiveTheme, keys};
use serde_json::{Value, json};

use super::budget::{self, Floors};
use super::{ChatTab, ChatWidget};
use crate::parts::{self, HoldAction, HoldBar, HoldOffer, text_width};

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

/// The composer hint, shown when no popover is open: as many of its parts as are not wider than `room` together.
fn hint(room: Pixels, width: impl Fn(&str) -> Pixels) -> String {
    let parts = ["/ for commands", "@ to mention"];
    (0..=parts.len()).rev().map(|n| parts[..n].join(" · ")).find(|text| text.is_empty() || width(text) <= room).unwrap_or_default()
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
    /// The message whose text is in the box to be changed.
    editing: Option<edit::Editing>,
    picker: Option<picker::Picker>,
    popover: assist::Popover,
    effort: effort::EffortUi,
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
    /// The hold bar: answers on their way, the Raise cap… editor and the clock that redraws its words.
    hold: HoldUi,
    /// What the recipient's model does with attached images, PDFs and audio.
    attach_caps: AttachCaps,
    /// When the room's card deadlines or nudge chip change their words next, and the timer that redraws then.
    deadline_wake: Cell<Option<Millis>>,
    deadline_timer: RefCell<Option<Task<()>>>,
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
        // Usage and capabilities move revisions the chat's own sync does not follow (a window's label, a cap, the
        // helpers, spawning): redraw when something shown depends on them.
        if let Some(store) = AppStore::try_global(cx) {
            subs.push(cx.observe(&store, |this: &mut ChatWidget, store, cx| {
                let s = store.read(cx);
                let agent = this.room.and_then(|r| s.agent_in_room(r)).map(|a| a.id);
                let held = agent.is_some_and(|a| s.is_held(a));
                let seen = (s.usage.revision, s.capability_revision());
                let was_held = std::mem::replace(&mut this.compose.hold.held, held);
                if this.compose.hold.seen == Some(seen) && was_held == held {
                    return;
                }
                this.compose.hold.seen = Some(seen);
                let spawning = s.spawn_on();
                let turned = std::mem::replace(&mut this.compose.effort.spawn_on, spawning) != spawning;
                // The editor goes with the hold it was opened for.
                if this.compose.hold.editor.as_ref().is_some_and(|e| !s.is_held(e.agent)) {
                    this.compose.hold.editor = None;
                }
                if held || was_held || turned || !this.assist.attachments.is_empty() {
                    cx.notify();
                }
            }));
        }
        let cap_input = cx.new(|cx| TextInput::single_line(cx).field("New dollar cap").placeholder("10.00"));
        subs.push(cx.subscribe(&cap_input, |this: &mut ChatWidget, _, ev: &InputEvent, cx| match ev {
            InputEvent::Submit(_) => this.save_cap(cx),
            InputEvent::Changed => {
                if let Some(e) = this.compose.hold.editor.as_mut().filter(|e| e.error.is_some()) {
                    e.error = None;
                    cx.notify();
                }
            }
        }));
        Self {
            drafts: HashMap::new(),
            search,
            editing: None,
            picker: None,
            popover: Default::default(),
            effort: effort::EffortUi::new(cx),
            routes: HashMap::new(),
            anchor: Default::default(),
            list_scroll: ScrollHandle::new(),
            queue: Default::default(),
            queued_files: HashMap::new(),
            connected: false,
            hold: HoldUi {
                pending: None,
                editor: None,
                cap_input,
                wake: Cell::new(None),
                timer: RefCell::new(None),
                seen: None,
                held: false,
                status_asked: Cell::new(None),
            },
            attach_caps: AttachCaps::default(),
            deadline_wake: Cell::new(None),
            deadline_timer: RefCell::new(None),
        }
    }

    /// The delivery route of `room` (Serial by default).
    fn route(&self, room: Room) -> queue::Route { self.routes.get(&room).cloned().unwrap_or_default() }
}

// ───────────────────────────── hold bar ─────────────────────────────

/// The hold bar's state beyond what the store says.
pub(super) struct HoldUi {
    /// Resume now or Cancel pressed for this agent and not answered yet.
    pending: Option<(AgentId, HoldAction)>,
    /// The Raise cap… editor.
    editor: Option<CapEditor>,
    /// Its field.
    cap_input: Entity<TextInput>,
    /// When the words shown change next (a countdown's minute, a reset, midnight) and the timer that redraws then.
    wake: Cell<Option<Millis>>,
    timer: RefCell<Option<Task<()>>>,
    /// The store's usage and capability revisions last looked at, and whether the room's agent was held then.
    seen: Option<(u64, u64)>,
    held: bool,
    /// The hold (agent, since) the usage status was asked for: caps are read with it, once per hold.
    status_asked: Cell<Option<(AgentId, Millis)>>,
}

/// The Raise cap… editor of a hold bar.
#[derive(Clone, Debug, PartialEq)]
struct CapEditor {
    agent: AgentId,
    /// The cap that stopped it: its own (or the default, which its own then replaces), or its swarm's.
    scope: CapScope,
    /// What the cap stands at (`None`: not read yet) and what was spent against it.
    cap: Option<u64>,
    spent: u64,
    error: Option<String>,
    saving: bool,
}

/// The redraws of the hold's words: at least this far apart, and at most this far (a Mac that slept wakes its
/// timers late; the words are then right again within this).
const HOLD_REDRAW_MIN_MS: u64 = 250;
const HOLD_REDRAW_MAX_MS: u64 = 5 * 60_000;

/// Debug selectors of the Raise cap… editor (tests only).
pub const CAP_EDITOR_SELECTOR: &str = "chat-cap-editor";
pub const CAP_SAVE_SELECTOR: &str = "chat-cap-save";
/// Debug selector of the attach hint (tests only).
pub const ATTACH_HINT_SELECTOR: &str = "chat-attach-hint";

/// The dollar cap that holds `agent` now: its own (or the default) when its spend reached it, else its swarm's
/// when the tree's spend did. `(scope, cap, spent)`.
fn cap_reached(s: &StoreState, agent: AgentId) -> Option<(CapScope, u64, u64)> {
    let spent = s.spend_of(agent).micro_usd;
    if let Some(cap) = s.cap_of(agent)
        && spent >= cap
    {
        return Some((CapScope::Agent(agent), cap, spent));
    }
    let root = s.swarm_root(agent);
    let cap = s.usage.status.caps.swarms.get(&root).copied()?;
    let spent = s.swarm_spend(root).micro_usd;
    (spent >= cap).then_some((CapScope::Swarm(root), cap, spent))
}

/// A new cap to offer: twice the old one, and at least a dollar above what was spent, in whole dollars.
fn suggested_cap(cap: Option<u64>, spent: u64) -> u64 {
    const DOLLAR: u64 = 1_000_000;
    let want = cap.unwrap_or(0).saturating_mul(2).max(spent.saturating_add(DOLLAR)).max(5 * DOLLAR);
    want.div_ceil(DOLLAR).saturating_mul(DOLLAR)
}

/// Dollars as typed into the field: "10.00", "1,250.00".
fn usd_field(micro: u64) -> String {
    let text = format_usd(micro);
    text.strip_prefix('$').map(str::to_string).unwrap_or(text)
}

// ───────────────────────────── attach hint ─────────────────────────────

/// Capabilities of agents, asked of mlcd once per agent, model and capability revision.
#[derive(Default)]
pub(super) struct AttachCaps {
    known: HashMap<AgentId, (CapsKey, Option<AgentCapabilities>)>,
    /// Asked and not answered yet (drawing does not ask twice).
    asking: RefCell<HashSet<(AgentId, CapsKey)>>,
}

/// What an agent's capabilities were resolved for: its provider and model, and the store's capability revision.
type CapsKey = (ProviderId, String, u64);

/// Agents remembered at most; past it the cache starts over.
const ATTACH_CAPS_MAX: usize = 64;

/// What the line above the composer says about attached files.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct AttachHint {
    pub text: String,
    /// Some file cannot be opened by anyone.
    pub unavailable: bool,
    /// The Settings page that closes the gap ("Models"), when one does.
    pub page: Option<String>,
}

/// The kinds of attached file a model may not open itself, with how many of each, in the order the hint names them.
/// A chip still uploading is judged by its name; a failed one is not sent.
fn attach_kinds(chips: &[PendingAttachment]) -> Vec<(InputKind, usize)> {
    let mut out: Vec<(InputKind, usize)> = Vec::new();
    for chip in chips {
        let kind = match &chip.state {
            AttachmentState::Ready(a) => input_kind(&a.mime, &a.name),
            AttachmentState::Uploading => input_kind("", &chip.name),
            AttachmentState::Failed(_) => continue,
        };
        if !matches!(kind, InputKind::Image | InputKind::Pdf | InputKind::Office | InputKind::Audio) {
            continue;
        }
        match out.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, n)) => *n += 1,
            None => out.push((kind, 1)),
        }
    }
    let rank = |k: &InputKind| match k {
        InputKind::Image => 0,
        InputKind::Pdf => 1,
        InputKind::Office => 2,
        _ => 3,
    };
    out.sort_by_key(|(k, _)| rank(k));
    out
}

/// How a kind of file reaches the model.
#[derive(Clone, Debug, PartialEq)]
enum FileWay {
    Native,
    /// A helper model describes or transcribes it (`via`: "Gemini 3.5 Flash (Google Vertex) (vision helper)").
    Helper(Option<String>),
    /// Malachite extracts its text.
    Extract,
    /// Nobody can open it; the fix when there is one.
    Cannot(Option<String>),
}

fn helper_via(h: &mlc_protocol::capability::HelperModel, role: &str) -> String {
    let name = if h.label.trim().is_empty() { h.model.as_str() } else { h.label.trim() };
    format!("{name} ({role})")
}

/// How `kind` reaches a model with `caps` (the agent's turn does the same, mlc-agent `perceive.rs`): a model that
/// cannot call tools still gets a helper's description or the extracted text; office documents are never native,
/// their text is extracted when PDF text is on.
fn file_way(kind: InputKind, caps: &ResolvedCapabilities, services: Option<&HarnessServices>) -> FileWay {
    let cap = match kind {
        InputKind::Image => Capability::ImageIn,
        InputKind::Pdf | InputKind::Office => Capability::FileIn,
        InputKind::Audio => Capability::AudioIn,
        _ => return FileWay::Native,
    };
    let fallback = || match kind {
        InputKind::Image => match services.map(|s| s.vision_helper.as_ref()) {
            Some(Some(h)) => FileWay::Helper(Some(helper_via(h, "vision helper"))),
            Some(None) => FileWay::Cannot(Some(fixes::VISION_HELPER.into())),
            None => FileWay::Helper(None),
        },
        InputKind::Audio => match services.map(|s| s.audio_helper.as_ref()) {
            Some(Some(h)) => FileWay::Helper(Some(helper_via(h, "audio helper"))),
            Some(None) => FileWay::Cannot(Some(fixes::AUDIO_HELPER.into())),
            None => FileWay::Helper(None),
        },
        _ if services.is_none_or(|s| s.file_text) => FileWay::Extract,
        _ => FileWay::Cannot(Some(fixes::FILE_TEXT.into())),
    };
    match caps.get(cap).map(|i| &i.resolution) {
        Some(Resolution::Native { .. }) if kind == InputKind::Office => fallback(),
        Some(Resolution::Native { .. }) => FileWay::Native,
        Some(Resolution::Malachite { .. }) if matches!(kind, InputKind::Pdf | InputKind::Office) => FileWay::Extract,
        Some(Resolution::Malachite { via, .. }) => FileWay::Helper(via.clone()),
        Some(Resolution::Unavailable { fix }) if fix.as_deref() != Some(fixes::NO_TOOLS) => FileWay::Cannot(fix.clone()),
        _ => fallback(),
    }
}

/// "Gemini 3.5 Flash (Google Vertex), the vision helper" from "Gemini 3.5 Flash (Google Vertex) (vision helper)".
fn helper_words(via: Option<&str>, role: &str) -> String {
    let Some(via) = via.map(str::trim).filter(|v| !v.is_empty()) else { return format!("the {role}") };
    match via.strip_suffix(&format!("({role})")).map(str::trim) {
        Some(name) if !name.is_empty() => format!("{name}, the {role}"),
        _ => via.to_string(),
    }
}

/// The Settings page a fix names: the words after "Settings → " ("Models").
fn settings_page(fix: &str) -> Option<String> {
    let (_, rest) = fix.split_once("Settings →")?;
    let page = rest.split(['.', ',', ';', ':', '(', '\n']).next().unwrap_or_default().trim();
    (!page.is_empty()).then(|| page.to_string())
}

/// The line above the composer for attached files of `kinds` going to a model with `caps`; `None` when the model
/// opens all of them itself.
fn attach_hint(kinds: &[(InputKind, usize)], caps: &ResolvedCapabilities, services: Option<&HarnessServices>) -> Option<AttachHint> {
    let mut said = Vec::new();
    let mut unavailable = false;
    let mut page = None;
    for &(kind, n) in kinds {
        let many = n > 1;
        let phrase = match (kind, file_way(kind, caps, services)) {
            (_, FileWay::Native) => continue,
            (InputKind::Image, FileWay::Helper(via)) => {
                format!("{} will be described by {}", if many { "The images" } else { "The image" }, helper_words(via.as_deref(), "vision helper"))
            }
            (InputKind::Audio, FileWay::Helper(via)) => {
                format!("{} will be transcribed by {}", if many { "The audio files" } else { "The audio" }, helper_words(via.as_deref(), "audio helper"))
            }
            (InputKind::Pdf, FileWay::Helper(_) | FileWay::Extract) => format!("Text will be extracted from the {}", if many { "PDFs" } else { "PDF" }),
            (_, FileWay::Helper(_) | FileWay::Extract) => format!("Text will be extracted from the {}", if many { "documents" } else { "document" }),
            (kind, FileWay::Cannot(fix)) => {
                unavailable = true;
                let what = match kind {
                    InputKind::Image => "see images",
                    InputKind::Pdf => "read PDFs",
                    InputKind::Audio => "open audio",
                    _ => "read documents",
                };
                if page.is_none() {
                    page = fix.as_deref().and_then(settings_page);
                }
                match fix.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
                    Some(f) => {
                        let mut f = f.trim_end_matches('.').to_string();
                        if let Some(first) = f.get_mut(0..1) {
                            first.make_ascii_lowercase();
                        }
                        format!("This agent cannot {what}: {f}")
                    }
                    None => format!("This agent cannot {what}"),
                }
            }
        };
        if !said.contains(&phrase) {
            said.push(phrase);
        }
    }
    (!said.is_empty()).then(|| AttachHint { text: said.join(" · "), unavailable, page })
}

/// The attach hint on an older mlcd (no capabilities requests): the UI's estimate knows no helpers, and the Settings
/// that would add them are off there.
const ATTACH_ESTIMATED: &str = "This model may not open these files itself: update mlcd to see how they reach it";

/// [`attach_hint`] for the answer about an agent. An estimate (`estimated`, or the store's) names no helper and no
/// fix: only that the model may not open some files itself.
fn agent_attach_hint(kinds: &[(InputKind, usize)], caps: &AgentCapabilities, services: Option<&HarnessServices>, estimated: bool) -> Option<AttachHint> {
    if caps.estimated || estimated {
        let all_native = kinds.iter().all(|&(kind, _)| matches!(file_way(kind, caps, services), FileWay::Native));
        return (!all_native).then(|| AttachHint { text: ATTACH_ESTIMATED.into(), unavailable: false, page: None });
    }
    attach_hint(kinds, caps, services)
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

// ───────────────────────────── measures ─────────────────────────────

/// Where the page puts the composer ([`ChatWidget::render_composer`]).
pub(super) struct Pane {
    /// The width of the box.
    pub width: Pixels,
    /// The height of the pane.
    pub height: Pixels,
    /// The least height of what waits for the owner above the composer (`budget::Shown::waiting`).
    pub waiting: f32,
}

/// The composer as two parts of the page's column, with the floors of all of them.
pub(super) struct Composer {
    /// What was said about the last message, above the box.
    pub notes: Option<AnyElement>,
    /// The box, the space around it, and the popups that hang from it.
    pub card: AnyElement,
    pub floors: Floors,
    /// The height of the next steps when they are drawn (see `away_from_end`).
    pub offered: Pixels,
}

/// The heights the box is made of: roomy, or tight in a short pane (`COMPACT_HEIGHT`).
struct Measures {
    /// Between the box and what is above it, and under the box.
    above: f32,
    below: f32,
    /// In the box: over the text, the text itself at least, over the controls, under them.
    top: f32,
    field: f32,
    controls: f32,
    bottom: f32,
}

/// The control row: as high as the round send button. The width of the two buttons at its start.
const CONTROL_ROW: f32 = 34.;
const ATTACH_BUTTON: f32 = 33.;
const PROMPT_BUTTON: f32 = 32.;
/// Under the files in the box.
const FILES_GAP: f32 = 10.;
/// The next steps above the box: their height and the space under them.
const STEPS_ROW: f32 = 29.;
const STEPS_GAP: f32 = 10.;

impl Measures {
    /// `line` is the height of a line of the text: the box never has room for less than one.
    fn of(short: bool, line: f32) -> Self {
        let m = if short {
            Self { above: 4., below: 8., top: 8., field: 24., controls: 4., bottom: 8. }
        } else {
            Self { above: 12., below: 20., top: 14., field: 42., controls: 8., bottom: 12. }
        };
        Self { field: m.field.max(line), ..m }
    }

    /// What the box needs, with the space around it and its border, for one line of text and the controls.
    fn least(&self) -> f32 { self.above + 1. + self.top + self.field + self.controls + CONTROL_ROW + self.bottom + 1. + self.below }
}

/// The permission mode chip: its width with the icon alone, and what the mode's name adds to it.
fn mode_widths(mode: PermissionMode, size: Pixels, w: &Window) -> (Pixels, Pixels) {
    let width = |text: &str| text_width(text, size, FontWeight::MEDIUM, w);
    // The kit's chip: a border, 8 px at both ends, 4 px between its parts.
    let icon = px(2. + 16. + 4.) + width(ChatWidget::mode_icon(mode)) + width(icons::CHEVRON_DOWN);
    (icon, px(4.) + width(crate::model::mode_label(mode)))
}

/// Which of the optional parts of the control row fit in `room`, what the row has left when everything else in it has the
/// width it needs: first the name of the permission mode (else its icon alone), then the token count.
fn optional_controls(room: Pixels, mode: Pixels, tokens: Pixels) -> (bool, bool) {
    let name = mode <= room;
    (name, name && tokens <= room - mode)
}

// ───────────────────────────── card building blocks ─────────────────────────────

/// Before the hint in the control row.
const HINT_INSET: f32 = 4.;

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
    let (hover, ink, border) = (c.hover, c.text, c.focus);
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

/// The panels of the composer's popovers are drawn with this priority, above their dim.
pub(super) const PANEL_PRIORITY: usize = 8;

/// A popover drawn above everything, hanging from `origin` by `corner`, with
/// the frost below it (down to `frost_bottom`, so the composer stays sharp).
///
/// What the frost dims is out of reach while the popover is open ([`mlc_ui_theme::backdrop`]). The wheel beside the panel does not scroll the transcript, and
/// the press that closes the panel (its `on_mouse_down_out`, which goes by where the press is and not by what it hits)
/// presses nothing. The composer below `frost_bottom` stays in use.
fn popover(origin: Point<Pixels>, corner: Anchor, frost_bottom: Option<Pixels>, panel: impl IntoElement) -> AnyElement {
    let at = anchored().position_mode(AnchoredPositionMode::Window).position(origin);
    div()
        .absolute()
        .child(mlc_ui_theme::backdrop(7, frost_bottom))
        .child(deferred(at.anchor(corner).snap_to_window_with_margin(px(10.)).child(panel)).priority(PANEL_PRIORITY))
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
        self.compose.effort.close();
        if old == new {
            return;
        }
        self.cancel_edit(cx);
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
        if self.assist.dismissed || self.room.is_none() || self.compose.picker.is_some() || self.compose.popover.panel.is_some() || self.compose.effort.is_open() {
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
            let queued = self.enqueue_composer(room, text, cx);
            if queued && let Some(editing) = self.take_edit(cx) {
                self.replace_message(editing, None, cx);
            }
            return queued;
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
        let editing = if from_composer { self.take_edit(cx) } else { None };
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
                        if let Some(editing) = editing {
                            this.replace_message(editing, Some(posted.message.id), cx);
                        }
                        if here {
                            this.note_route(&posted);
                            this.assist.notices = post_notices(&posted).into_iter().map(|n| Notice { notice: n, busy: false, error: None }).collect()
                        }
                    }
                    Err(e) => {
                        this.error = Some(format!("Send failed: {}", error_text(&e)));
                        if from_composer && here {
                            match editing {
                                Some(editing) => this.resume_edit(editing, &text, cx),
                                None => this.restore_unsent(&text, cx),
                            }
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
        // A command takes nothing's place.
        self.take_edit(cx);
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

    // ───────────────────────────── hold bar ─────────────────────────────

    /// The hold bar of the room's agent as drawn at `now`: while it waits on a usage hold and no turn runs (the busy
    /// line has the place then), with an mlcd that keeps usage (usage.v1).
    fn hold_view(&self, agent: Option<&AgentInfo>, busy: bool, now: Millis, cx: &App) -> Option<HoldBar> {
        let agent = agent?;
        if busy {
            return None;
        }
        let s = self.store.read(cx);
        let hold = s.hold_of(agent.id)?;
        let text = s.hold_text(agent.id, now)?;
        // At a dollar cap: Raise cap… until the cap is known to be raised (Resume now then goes on).
        let raised = hold.reason == HoldReason::SpendCap && s.usage.loaded && cap_reached(s, agent.id).is_none();
        let offer = if hold.reason == HoldReason::SpendCap && !raised { HoldOffer::RaiseCap } else { HoldOffer::Resume };
        let pending = self.compose.hold.pending.filter(|(a, _)| *a == agent.id).map(|(_, p)| p);
        let editing = self.compose.hold.editor.as_ref().is_some_and(|e| e.agent == agent.id) && offer == HoldOffer::RaiseCap;
        Some(HoldBar { text, reason: hold.reason, offer, queued: hold.queued.len(), pending, editing, compact: self.compact_header, short: self.compact_height })
    }

    /// What the hold bar above the composer says now (`None`: no bar).
    pub fn hold_bar_text(&self, cx: &App) -> Option<String> {
        let agent = self.agent(cx);
        self.hold_view(agent.as_ref(), self.is_busy(cx), now_ms(), cx).map(|b| b.text)
    }

    /// Resume now: the room's agent goes on (mlcd holds it again when the limit still holds).
    pub fn resume_hold(&mut self, cx: &mut Context<Self>) { self.hold_action(HoldAction::Resume, cx) }

    /// Cancel: the room's agent stops waiting and does not go on by itself; messages it had queued stay posted.
    pub fn cancel_hold(&mut self, cx: &mut Context<Self>) { self.hold_action(HoldAction::Cancel, cx) }

    fn hold_action(&mut self, action: HoldAction, cx: &mut Context<Self>) {
        let Some(agent) = self.agent(cx) else { return };
        let id = agent.id;
        if self.compose.hold.pending.is_some_and(|(a, _)| a == id) {
            return;
        }
        self.compose.hold.pending = Some((id, action));
        if action == HoldAction::Cancel && self.compose.hold.editor.as_ref().is_some_and(|e| e.agent == id) {
            self.compose.hold.editor = None;
        }
        // A refusal is toasted by the store; the bar stays as mlcd says.
        let task = self.store.update(cx, |s, cx| match action {
            HoldAction::Resume => s.resume_hold(Some(id), None, cx),
            HoldAction::Cancel => s.cancel_hold(Some(id), None, cx),
        });
        cx.spawn(async move |this, cx| {
            let _ = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.compose.hold.pending == Some((id, action)) {
                    this.compose.hold.pending = None;
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Raise cap…: open the editor under the hold bar with a suggested cap, selected for typing over.
    pub fn open_cap_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(agent) = self.agent(cx) else { return };
        let (scope, cap, spent) = {
            let s = self.store.read(cx);
            if s.hold_of(agent.id).is_none_or(|h| h.reason != HoldReason::SpendCap) {
                return;
            }
            match cap_reached(s, agent.id) {
                Some((scope, cap, spent)) => (scope, Some(cap), spent),
                None => (CapScope::Agent(agent.id), s.cap_of(agent.id), s.spend_of(agent.id).micro_usd),
            }
        };
        self.compose.hold.editor = Some(CapEditor { agent: agent.id, scope, cap, spent, error: None, saving: false });
        let input = self.compose.hold.cap_input.clone();
        input.update(cx, |i, cx| {
            i.set_text(usd_field(suggested_cap(cap, spent)), cx);
            i.select_all_text(cx);
            i.focus(window, cx);
        });
        cx.notify();
    }

    /// The Raise cap… editor's field.
    pub fn cap_input(&self) -> Entity<TextInput> { self.compose.hold.cap_input.clone() }

    /// What the Raise cap… editor refused (`None`: nothing, or the editor is closed).
    pub fn cap_error(&self) -> Option<String> { self.compose.hold.editor.as_ref().and_then(|e| e.error.clone()) }

    /// Close the Raise cap… editor without changing anything.
    pub fn close_cap_editor(&mut self, cx: &mut Context<Self>) {
        if self.compose.hold.editor.take().is_some() {
            cx.notify();
        }
    }

    /// Save the cap typed into the editor, then let the agent go on. A cap that is not above what was spent, or
    /// is not an amount, is refused next to the field.
    pub fn save_cap(&mut self, cx: &mut Context<Self>) {
        let text = self.compose.hold.cap_input.read(cx).text().to_string();
        let Some(e) = self.compose.hold.editor.as_mut().filter(|e| !e.saving) else { return };
        let Some(value) = parse_usd(&text) else {
            e.error = Some("Type an amount in dollars, like 10 or 12.50.".into());
            cx.notify();
            return;
        };
        if value <= e.spent {
            e.error = Some(format!("Pick more than the {} already spent.", format_usd(e.spent)));
            cx.notify();
            return;
        }
        e.saving = true;
        e.error = None;
        let (agent, scope) = (e.agent, e.scope);
        let task = self.store.update(cx, |s, cx| s.set_spend_cap(scope, Some(value), cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        if this.compose.hold.editor.as_ref().is_some_and(|e| e.agent == agent) {
                            this.compose.hold.editor = None;
                        }
                        // Raising does not resume by itself; the owner asked for both.
                        if this.agent(cx).is_some_and(|a| a.id == agent) {
                            this.resume_hold(cx);
                        } else {
                            let task = this.store.update(cx, |s, cx| s.resume_hold(Some(agent), None, cx));
                            task.detach();
                        }
                    }
                    Err(err) => {
                        if let Some(e) = this.compose.hold.editor.as_mut().filter(|e| e.agent == agent) {
                            e.saving = false;
                            e.error = Some(err);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Redraw when the hold's words change next (a countdown's minute, a reset, midnight): one timer, replaced when
    /// that time moves, dropped when nothing waits. Also reads the caps once per hold when mlcd was not asked yet.
    fn keep_hold_fresh(&self, agent: Option<&AgentInfo>, now: Millis, cx: &mut Context<Self>) {
        let hold = &self.compose.hold;
        let (next, ask_status) = {
            let s = self.store.read(cx);
            let held = agent.and_then(|a| s.hold_of(a.id).map(|h| (a.id, h.since_ms)));
            let ask = held.filter(|h| s.can_usage() && !s.usage.loaded && hold.status_asked.get() != Some(*h));
            (held.and_then(|_| s.next_usage_change(now)), ask)
        };
        if let Some(h) = ask_status {
            hold.status_asked.set(Some(h));
            let store = self.store.clone();
            cx.spawn(async move |_, cx| {
                let task = store.update(cx, |s, cx| s.refresh_usage_status(cx));
                let _ = task.await;
            })
            .detach();
        }
        let Some(next) = next else {
            if hold.wake.take().is_some() {
                hold.timer.borrow_mut().take();
            }
            return;
        };
        if hold.wake.get() == Some(next) {
            return;
        }
        hold.wake.set(Some(next));
        let delay = next.saturating_sub(now).clamp(HOLD_REDRAW_MIN_MS, HOLD_REDRAW_MAX_MS);
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(delay)).await;
            let _ = this.update(cx, |this, cx| {
                this.compose.hold.wake.set(None);
                cx.notify();
            });
        });
        *hold.timer.borrow_mut() = Some(task);
    }

    /// Redraw when a card's countdown ("27 min", then "59 s", then "now") or the nudge chip's "next in" changes its words
    /// (docs/specs/autonomy.md §5.5): one timer for the room, at the soonest change.
    fn keep_deadlines_fresh(&self, agent: Option<&AgentInfo>, now: Millis, cx: &mut Context<Self>) {
        let nudge = agent.and_then(|a| {
            let s = self.store.read(cx);
            s.nudge_of(a.id).and_then(|w| w.next_ms).and_then(|n| mlc_ui_state::redraw_in(n.saturating_sub(now)))
        });
        let delay = [self.next_deadline_redraw(now, cx), nudge].into_iter().flatten().min();
        let Some(delay) = delay else {
            if self.compose.deadline_wake.take().is_some() {
                self.compose.deadline_timer.borrow_mut().take();
            }
            return;
        };
        let at = now + delay.max(250);
        if self.compose.deadline_wake.get().is_some_and(|w| w <= at) {
            return;
        }
        self.compose.deadline_wake.set(Some(at));
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(delay.max(250))).await;
            let _ = this.update(cx, |this, cx| {
                this.compose.deadline_wake.set(None);
                cx.notify();
            });
        });
        *self.compose.deadline_timer.borrow_mut() = Some(task);
    }

    /// The hold bar with its handlers and, while open, the Raise cap… editor.
    fn render_hold_bar(&self, bar: &HoldBar, cx: &mut Context<Self>) -> AnyElement {
        let on_primary: parts::ClickHandler = match bar.offer {
            HoldOffer::Resume => Rc::new(cx.listener(|this, _, _, cx| this.resume_hold(cx))),
            HoldOffer::RaiseCap => Rc::new(cx.listener(|this, _, w, cx| this.open_cap_editor(w, cx))),
        };
        let on_cancel: parts::ClickHandler = Rc::new(cx.listener(|this, _, _, cx| this.cancel_hold(cx)));
        let editor = bar.editing.then(|| self.render_cap_editor(cx)).flatten();
        parts::hold_bar(bar, editor, on_primary, on_cancel, cx)
    }

    fn render_cap_editor(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let e = self.compose.hold.editor.as_ref()?;
        let t = cx.theme();
        let c = &t.colors;
        let whose = match e.scope {
            CapScope::Swarm(_) => "its swarm's cap",
            _ => "its cap",
        };
        let now = match e.cap {
            Some(cap) => format!("Spent {} against {whose} of {}.", format_usd(e.spent), format_usd(cap)),
            None => format!("Spent {}.", format_usd(e.spent)),
        };
        let saving = e.saving;
        Some(
            column()
                .id(CAP_EDITOR_SELECTOR)
                .debug_selector(|| CAP_EDITOR_SELECTOR.into())
                .role(Role::Group)
                .aria_label("Raise the dollar cap")
                .gap(px(4.))
                .pl(px(24.))
                .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                    if ev.keystroke.key == "escape" && ev.keystroke.modifiers == Modifiers::default() {
                        this.close_cap_editor(cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    row()
                        .flex_wrap()
                        .gap(px(6.))
                        .child(Label::muted("New cap").small())
                        .child(Label::muted("$").small())
                        .child(div().debug_selector(|| "chat-cap-field".into()).w(px(110.)).flex_none().child(self.compose.hold.cap_input.clone()))
                        .child(
                            div().flex_none().debug_selector(|| CAP_SAVE_SELECTOR.into()).child(
                                Button::primary("chat-cap-save", if saving { "Saving…" } else { "Raise and resume" })
                                    .size(ButtonSize::Sm)
                                    .disabled(saving)
                                    .on_click(cx.listener(|this, _, _, cx| this.save_cap(cx))),
                            ),
                        )
                        .child(
                            div().debug_selector(|| "chat-cap-close".into()).flex_none().child(
                                IconButton::new("chat-cap-close", icons::CLOSE)
                                    .tooltip(format!("Keep the cap as it is · {}", keys::label("escape")))
                                    .on_click(cx.listener(|this, _, _, cx| this.close_cap_editor(cx))),
                            ),
                        ),
                )
                .child(match &e.error {
                    Some(err) => Label::new(err.clone()).color(LabelColor::Danger).small().selectable("chat-cap-error").into_any_element(),
                    None => div().text_color(c.text_faint).text_size(t.metrics.text_xs).child(now).into_any_element(),
                })
                .into_any_element(),
        )
    }

    // ───────────────────────────── attach hint ─────────────────────────────

    /// The line above the composer about attached files the recipient's model cannot open itself. Asks mlcd for the
    /// agent's capabilities the first time they are needed (per agent, model and capability revision) and shows
    /// the last answer meanwhile.
    fn attach_hint_view(&self, cx: &mut Context<Self>) -> Option<AttachHint> {
        let kinds = attach_kinds(&self.assist.attachments);
        if kinds.is_empty() {
            return None;
        }
        let (id, key) = {
            let agent = self.delivery_agent(cx)?;
            let s = self.store.read(cx);
            (agent.id, (agent.spec.provider.clone(), agent.spec.model.clone(), s.capability_revision()))
        };
        let known = self.compose.attach_caps.known.get(&id);
        if known.is_none_or(|(k, _)| *k != key) && self.compose.attach_caps.asking.borrow_mut().insert((id, key.clone())) {
            let key = key.clone();
            cx.spawn(async move |this, cx| {
                let Ok(task) = this.update(cx, |this, cx| this.store.update(cx, |s, cx| s.resolve_for_agent(id, cx))) else { return };
                let caps = task.await;
                let _ = this.update(cx, |this, cx| {
                    let a = &mut this.compose.attach_caps;
                    a.asking.get_mut().remove(&(id, key.clone()));
                    if a.known.len() >= ATTACH_CAPS_MAX && !a.known.contains_key(&id) {
                        a.known.clear();
                    }
                    a.known.insert(id, (key, caps));
                    cx.notify();
                });
            })
            .detach();
        }
        // Meanwhile the last answer for the same model stands (only a setting moved); another model's would mislead.
        let caps = known.filter(|(k, _)| k.0 == key.0 && k.1 == key.1).and_then(|(_, caps)| caps.as_ref())?;
        let s = self.store.read(cx);
        agent_attach_hint(&kinds, caps, s.harness_services(), s.capabilities_estimated())
    }

    /// What the attach hint says now (`None`: no hint, or the agent's capabilities are not known yet).
    pub fn attachment_hint(&self, cx: &App) -> Option<String> {
        let kinds = attach_kinds(&self.assist.attachments);
        let agent = self.delivery_agent(cx)?;
        let (key, caps) = self.compose.attach_caps.known.get(&agent.id)?;
        let s = self.store.read(cx);
        if key.0 != agent.spec.provider || key.1 != agent.spec.model {
            return None;
        }
        agent_attach_hint(&kinds, caps.as_ref()?, s.harness_services(), s.capabilities_estimated()).map(|h| h.text)
    }

    fn render_attach_hint(&self, hint: AttachHint, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let text = SharedString::from(hint.text);
        row()
            .id(ATTACH_HINT_SELECTOR)
            .debug_selector(|| ATTACH_HINT_SELECTOR.into())
            .role(Role::Status)
            .aria_label(text.clone())
            .w_full()
            .min_w_0()
            .gap(px(6.))
            .mb(px(6.))
            .px(px(10.))
            .child(icon(if hint.unavailable { ic::WARNING } else { ic::INFO }).text_size(px(15.)).text_color(if hint.unavailable { c.warning } else { c.text_faint }))
            .child(
                div()
                    .id("chat-attach-hint-text")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .tooltip(Tooltip::text(text.clone()))
                    .child(text),
            )
            .when_some(hint.page, |d, page| {
                let tip = format!("Open Settings → {page}");
                d.child(
                    Button::ghost("chat-attach-hint-settings", "Open Settings")
                        .size(ButtonSize::Xs)
                        .icon(icons::GEAR)
                        .tooltip(tip)
                        // The page the fix names ("Models"): the app matches it to its tabs.
                        .on_click(move |ev, w, cx| show_menu(Surface::Settings(page.clone().into()), ev.position(), w, cx)),
                )
            })
            .into_any_element()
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
                    "escape" => this.dismiss_suggestions(cx) || this.close_popover(cx) || this.cancel_edit(cx),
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
        } else if self.compose.effort.is_open() {
            self.compose.effort.close();
        } else {
            return false;
        }
        cx.notify();
        true
    }

    // ───────────────────────────── rendering ─────────────────────────────

    /// The composer for the place the page gives it in this frame, in two parts: what was said about the last message
    /// (hold bar, error, command answers and notices, the next-step strip and queue summary, the attach hint), and the card
    /// (suggestions, chips, text, controls) with its popovers.
    ///
    /// In a short pane the first part gives way and scrolls, then the chips and the text in the card do; the controls keep
    /// their row (`chat/budget.rs`).
    pub(super) fn render_composer(&self, agent: Option<&AgentInfo>, busy: bool, pane: Pane, window: &Window, cx: &mut Context<Self>) -> Composer {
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
        // The hold bar takes the busy line's place: never both (`busy` hides it).
        let now = now_ms();
        self.keep_hold_fresh(agent, now, cx);
        self.keep_deadlines_fresh(agent, now, cx);
        let hold = self.hold_view(agent, busy, now, cx).map(|bar| self.render_hold_bar(&bar, cx));
        let attach_hint = self.attach_hint_view(cx).map(|h| self.render_attach_hint(h, cx));
        let cards = self.render_assist_cards(cx);
        let attachments = self.render_attachments(cx);
        let suggestions = self.render_suggestions(cx);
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
        let open = self.compose.picker.is_some() || self.compose.popover.panel.is_some() || self.compose.effort.is_open() || suggestions.is_some();
        let show_tips = !open;
        let compact = self.compact_header;
        let short = self.compact_height;
        // The line height of the text area (`mlc_ui_kit::TextInput`).
        let m = Measures::of(short, f32::from((t.metrics.text_base * 1.45).round()));
        let tokens = agent.map(|a| a.input_tokens + a.output_tokens).filter(|n| *n > 0 && !compact);
        let tokens = tokens.map(|n| format!("{} tokens", crate::model::compact_count(n)));
        let route = self.room.map(|r| self.compose.route(r)).unwrap_or_default();
        let delivery = self.delivery_agent(cx);
        let next = self.inline_suggestions(cx);

        let side = px(if compact { 8. } else { 14. });
        let gap = px(if compact { 2. } else { 5. });
        let effort = delivery.as_ref().and_then(|a| self.effort_view(a, cx)).map(|view| {
            let widths = view.widths(window, cx);
            (view, widths)
        });
        // The effort is named once: on the model button only when it has no control of its own.
        let model = delivery.as_ref().map(|a| self.model_trigger(a, effort.is_none(), show_tips, window, cx));
        // What the model's name wants beyond its first letters.
        let model_more = model.as_ref().map_or(px(0.), |(_, _, more)| *more);
        let model_least = match &model {
            Some((_, least, _)) => *least,
            // The recipients: an icon and the start of a word.
            None if has_room && route.mode != QueueMode::Serial => px(80.),
            None => px(0.),
        };
        // What the row has left when everything that always shows has the width it needs.
        let (named, with_tokens, offline_whole, model_floor, effort_form, hint) = {
            let (xs, sm) = (t.metrics.text_xs, t.metrics.text_sm);
            let mode = agent.map(|a| mode_widths(a.spec.permission_mode, xs, window));
            let offline = if connected { px(0.) } else { text_width("Not connected", sm, FontWeight::NORMAL, window) + gap };
            let inset = px(if compact || !has_room { 0. } else { HINT_INSET });
            let always = px(ATTACH_BUTTON + PROMPT_BUTTON + CONTROL_ROW) + mode.map_or(px(0.), |(icon, _)| icon + gap) + model_least + offline + inset + gap * 4.;
            let tokens = tokens.as_ref().map_or(px(0.), |text| text_width(text, sm, FontWeight::NORMAL, window) + gap);
            let mode = mode.map_or(px(0.), |(_, name)| name);
            let mut room = pane.width - side * 2. - px(2.) - always;
            // The effort: the slider before the mode's name and the token count, which go first; else the chip with the
            // level's name, else its icon, else nothing (the picker has the levels too): it goes before "Not connected" is
            // cut and before the model button is narrower than it has to be.
            let mut form = None;
            if let Some((_, e)) = &effort {
                let left = room - e.icon - gap;
                if e.slider - e.icon <= left {
                    form = Some(effort::EffortForm::Slider);
                    // The rest of the model's name comes before them too.
                    room = left - (e.slider - e.icon) - model_more;
                } else if e.word <= left {
                    form = Some(effort::EffortForm::Word);
                    room = left - e.word;
                } else if left >= px(0.) {
                    form = Some(effort::EffortForm::Icon);
                }
            }
            let offline_whole = form.is_some() || room >= px(0.);
            // Without room for all of that "Not connected" is cut, not the model button.
            let model_floor = if form.is_some() || room + offline >= px(0.) { model_least } else { px(0.) };
            // Neither of the two while the level has no name.
            let level_named = matches!(form, Some(effort::EffortForm::Slider | effort::EffortForm::Word));
            let (named, with_tokens) = if effort.is_none() || level_named { optional_controls(room, mode, tokens) } else { (false, false) };
            // The hint has what is left once the model's name is whole.
            for (taken, wide) in [(named, mode), (with_tokens, tokens), (form != Some(effort::EffortForm::Slider), model_more)] {
                room -= if taken { wide } else { px(0.) };
            }
            let hint = hint(room, |text| text_width(text, sm, FontWeight::NORMAL, window));
            (named, with_tokens, offline_whole, model_floor, form, hint)
        };
        let mode_chip = agent.map(|a| self.mode_chip(a, "chat-mode-chip-composer", named, cx));

        let trigger = self.compose.popover.trigger.clone();
        let mut controls = row()
            .debug_selector(|| "chat-controls".into())
            .flex_none()
            .w_full()
            .gap(gap)
            .mt(px(m.controls))
            .child(
                control("chat-attach", "Attach files", cx)
                    .w(px(ATTACH_BUTTON))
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
            .children(mode_chip.map(|chip| div().flex_none().debug_selector(|| "chat-mode".into()).child(chip)))
            .child(
                space()
                    .overflow_hidden()
                    .when(show_tips && !compact && has_room, |d| d.pl(px(HINT_INSET)).child(Label::faint(hint).small().truncate())),
            )
            .children(tokens.filter(|_| with_tokens).map(|text| div().flex_none().debug_selector(|| "chat-tokens".into()).child(Label::faint(text).small())))
            .when(!connected, |d| {
                let label = div().debug_selector(|| "chat-offline".into()).min_w_0().child(Label::new("Not connected").color(LabelColor::Danger).small().truncate());
                d.child(label.when(offline_whole, |d| d.flex_none()))
            });
        match (&effort, effort_form) {
            (Some((view, widths)), Some(form)) => controls = controls.child(self.effort_control(view, form, widths, show_tips, cx)),
            // Its popover hangs from the box then.
            _ => self.compose.effort.anchor.set(None),
        }
        if let Some((button, ..)) = model {
            let anchor = self.compose.anchor.clone();
            controls = controls.child(
                div()
                    .flex()
                    .min_w(model_floor)
                    .flex_shrink_1()
                    .on_children_prepainted(move |bounds, _, _| anchor.set(bounds.first().copied()))
                    .child(button),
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
                    .overflow_hidden()
                    .justify_start()
                    .child(icon(ic::AGENT))
                    .child(div().min_w_0().truncate().child(label))
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_popover(assist::Panel::Queue, w, cx))),
            );
        } else if has_room {
            controls = controls.child(
                control("add-agent", "New agent", cx)
                    .child(icon(ic::PLUS))
                    .when(!compact, |d| d.child("New agent"))
                    .on_click(|ev, w, cx| show_menu(Surface::Create, ev.position(), w, cx)),
            );
        }
        controls = controls.child(self.send_button(stop, enqueue, disabled, show_tips, connected, cx));

        let error = self.error.clone().map(|e| {
            row()
                .debug_selector(|| "chat-error".into())
                .gap(px(8.))
                .mb(px(6.))
                .pl(px(10.))
                .pr(px(2.))
                .py(px(2.))
                .bg(c.danger.opacity(0.08))
                .rounded(t.metrics.radius)
                .text_color(c.danger)
                .child(icon(ic::ERROR))
                .child(div().flex_1().min_w_0().child(Label::new(e).color(LabelColor::Danger).small().selectable("chat-error")))
                .child(IconButton::new("chat-error-dismiss", icons::CLOSE).tooltip("Dismiss error").on_click(cx.listener(|this, _, _, cx| {
                    this.error = None;
                    cx.notify();
                })))
                .into_any_element()
        });
        let offers = !next.is_empty() && !short && assist::library(cx).show_next;
        let offered = px(if offers { STEPS_ROW + STEPS_GAP } else { 0. });
        let strip = self.assist_strip(if offers { next } else { Vec::new() }, cx);
        let editing = self.render_editing(cx);
        let said: Vec<AnyElement> = [hold, error, cards, strip, attach_hint, editing].into_iter().flatten().collect();

        let shown = budget::Shown { waiting: pane.waiting, notes: !said.is_empty(), files: attachments.is_some().then_some(FILES_GAP) };
        let floors = Floors::of(f32::from(pane.height), m.least(), shown);
        let notes = shown.notes.then(|| {
            div()
                .debug_selector(|| "chat-notes".into())
                .flex_shrink(budget::GIVES_WAY)
                .min_h(px(floors.notes))
                .mt(px(m.above))
                .w_full()
                .max_w(pane.width)
                .scroll_y("chat-notes")
                .child(column().w_full().children(said))
                .into_any_element()
        });

        let origin = self.compose.popover.origin.clone();
        let shell = input_box
            .debug_selector(|| "chat-box".into())
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .min_h_0()
            .pt(px(m.top))
            .px(side)
            .pb(px(m.bottom))
            .rounded(t.metrics.radius_lg)
            .border_1()
            .border_color(if focused { c.focus.opacity(0.7) } else { c.border_strong })
            .bg(c.surface)
            .children(suggestions)
            .children(attachments.map(|chips| {
                div()
                    .debug_selector(|| "chat-files".into())
                    .flex_shrink(budget::GIVES_WAY)
                    .min_h(px(floors.files))
                    .mx(px(6.))
                    .mb(px(FILES_GAP))
                    .scroll_y("chat-files")
                    .child(chips)
            }))
            // A flex row: the text area is as high as this is, and scrolls when that is less than its text.
            .child(div().debug_selector(|| "chat-field".into()).flex().flex_shrink(1.).min_h(px(m.field)).px(px(7.)).child(self.composer.clone()))
            .child(controls);
        // The space above the box belongs to what is above it, when something is.
        let above = if shown.notes { 0. } else { m.above };
        // The floors of the other parts leave it what it needs.
        let card = column()
            .debug_selector(|| "chat-composer".into())
            .flex_shrink(1.)
            .relative()
            .w_full()
            .max_w(pane.width)
            .pt(px(above))
            .pb(px(m.below))
            .child(
                column()
                    .w_full()
                    .on_children_prepainted(move |bounds, _, _| {
                        if let Some(b) = bounds.first() {
                            origin.set(Some(b.origin - point(px(0.), px(8.))));
                        }
                    })
                    .child(shell),
            )
            .children(self.render_popups(cx))
            .into_any_element();
        Composer { notes, card, floors, offered }
    }

    /// The popovers over the window: the prompt library and the delivery panel, which hang from the card, and the model
    /// picker and the effort's popover, which hang from their buttons. Built once the card and the buttons have their places
    /// in this frame.
    fn render_popups(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.compose.picker.is_none() && self.compose.popover.panel.is_none() && !self.compose.effort.is_open() {
            return None;
        }
        let chat = cx.entity();
        let popups = hang::once_laid_out(move |window, cx| {
            chat.update(cx, |this, cx| {
                this.assist_panel(window, cx).or_else(|| this.effort_panel(window, cx)).or_else(|| {
                    let agent = this.delivery_agent(cx).cloned()?;
                    this.picker_view(&agent, window, cx)
                })
            })
        });
        Some(popups.into_any_element())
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
            .debug_selector(|| "chat-send".into())
            .flex_none()
            .justify_center()
            .role(Role::Button)
            .aria_label(name)
            .aria_disabled(!active)
            .when(show_tips, |d| match meta {
                Some(meta) => d.tooltip(Tooltip::with_meta(tip, meta)),
                None => d.tooltip(Tooltip::text(tip)),
            })
            .size(px(CONTROL_ROW))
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
                ic::SEND
            })
            .text_size(px(18.)))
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

    /// Suggestions: a panel that stands on the composer card (in the composer box's
    /// element tree, so its keys stay captured), over the transcript.
    ///
    /// Here the shade behind it is only paint, unlike under a `popover`: the list comes up by itself while the person
    /// types, so the transcript beside it stays in use (to look up the name being typed), and a click there puts the
    /// list away.
    fn render_suggestions(&self, cx: &Context<Self>) -> Option<hang::StandingOn> {
        self.suggestions(cx)?;
        let reduced = cx.try_global::<mlc_ui_theme::ReduceEffects>().is_some_and(|r| r.0);
        let chat = cx.entity();
        Some(hang::standing_on(px(8.), black().opacity(if reduced { 0.40 } else { 0.15 }), move |room, _, cx| {
            chat.update(cx, |this, cx| this.suggestion_panel(room, cx)).unwrap_or_else(|| div().into_any_element())
        }))
    }

    /// The list of suggestions, no larger than `room`. In a low pane the list goes first: its footer is drawn only where
    /// three items are in view beside it, its title where two are.
    fn suggestion_panel(&self, room: gpui::Size<Pixels>, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = self.suggestions(cx)?;
        let (with_title, with_footer) = (room.height >= px(112.), room.height >= px(214.));
        let selected = self.selected_suggestion(cx);
        let t = cx.theme();
        let c = &t.colors;
        let mut list = column()
            .debug_selector(|| "chat-suggestions-list".into())
            .max_h(px(240.))
            .scroll_y("chat-suggestions")
            .track_scroll(&self.compose.list_scroll)
            .mx(px(7.))
            .when(!with_title, |d| d.mt(px(6.)))
            .when(!with_footer, |d| d.mb(px(6.)))
            .gap(px(2.));
        let line = |ix: usize| {
            row()
                .debug_selector(move || format!("chat-suggestion-{ix}"))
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
        let glyph = |g: &'static str, ix: usize| icon(g).text_color(if ix == selected { c.text } else { c.text_muted });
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
                            .child(Label::new(item.help.usage).mono().small().truncate())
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
        let panel = column()
            .debug_selector(|| "chat-suggestions-panel".into())
            .occlude()
            .w(px(458.).min(room.width))
            .max_h(room.height)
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
            .children(with_title.then_some(head))
            .child(list)
            .children(with_footer.then_some(footer));
        Some(panel.into_any_element())
    }

    /// Pending attachment chips, inside the composer box.
    pub(super) fn render_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.assist.attachments.is_empty() {
            return None;
        }
        let t = cx.theme();
        let c = &t.colors;
        let mut row = div().flex().flex_wrap().gap(px(6.));
        for (ix, a) in self.assist.attachments.iter().enumerate() {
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
                    .debug_selector(move || format!("chat-file-{ix}"))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    // As wide as the card lets it be: its name and its detail give way.
                    .min_w_0()
                    .max_w(px(420.))
                    .h(px(budget::FILES))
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
            let mut body = card().id("chat-command").debug_selector(|| "chat-command".into()).child(head);
            body = match &cmd.status {
                CommandStatus::Running => body.child(Label::faint(if assist::is_compact_command(&cmd.line) { "Summarizing earlier turns…" } else { "Running…" }).small()),
                CommandStatus::Failed(e) => body.child(Label::new(e.clone()).color(LabelColor::Danger).small().selectable("error")),
                CommandStatus::Done(CommandReply::Info { title, lines }) => {
                    body.child(Label::new(title.clone()).small().bold()).children(lines.iter().map(|l| Label::muted(l.clone()).small()))
                }
                CommandStatus::Done(CommandReply::Refused { reason }) => body.child(Label::new(reason.clone()).color(LabelColor::Warning).small()),
                CommandStatus::Done(CommandReply::NeedsConfirm { name, reason, .. }) => body.child(Label::new(reason.clone()).color(LabelColor::Warning).small()).child(
                    row()
                        .flex_wrap()
                        .gap(px(6.))
                        .child(div().debug_selector(|| "chat-confirm-off".into()).flex_none().child(
                            Button::danger("chat-confirm-off", SharedString::from(format!("Turn {name} off anyway"))).size(ButtonSize::Sm).on_click(
                                cx.listener(|this, _, _, cx| this.confirm_agent_off(cx)),
                            ),
                        ))
                        .child(div().debug_selector(|| "chat-confirm-cancel".into()).flex_none().child(
                            Button::ghost("chat-confirm-cancel", "Cancel").size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| this.dismiss_command(cx))),
                        )),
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
                PostNotice::Unknown { error, .. } => line.child(div().flex_1().min_w_0().child(Label::new(error.clone()).color(LabelColor::Danger).small().selectable(("chat-notice-unknown", ix)))),
                PostNotice::NotRouted { reason } => line.child(div().flex_1().min_w_0().child(Label::new(reason.clone()).color(LabelColor::Warning).small())),
            };
            let line = line.child(IconButton::new(("chat-notice-dismiss", ix), icons::CLOSE).on_click(cx.listener(move |this, _, _, cx| this.dismiss_notice(ix, cx))));
            col = col.child(
                card()
                    .id(("chat-notice", ix))
                    .debug_selector(move || format!("chat-notice-{ix}"))
                    .child(line)
                    .when_some(n.error.clone(), |d, e| d.child(Label::new(e).color(LabelColor::Danger).small().selectable(("chat-notice-error", ix)))),
            );
        }
        Some(col.into_any_element())
    }
}

#[cfg(test)]
mod measure_tests {
    /// A cut hint ("⏎ to send · ⇧…") says nothing.
    #[test]
    fn the_hint_shows_whole_parts() {
        let width = |text: &str| gpui::px(text.chars().count() as f32);
        let shown = |room: f32| super::hint(gpui::px(room), width);
        let all = shown(1000.);
        assert!(all.ends_with("/ for commands · @ to mention"), "{all}");
        for room in 0..90 {
            let text = shown(room as f32);
            assert!(text.is_empty() || text.chars().count() <= room && all.starts_with(&text) && !text.ends_with('·'), "{room}: {text}");
            assert!(text == all || all[text.len()..].starts_with(" · ") || text.is_empty(), "{room}: {text} is cut");
        }
        assert_eq!(shown(8.), "");
    }

    use super::*;

    #[test]
    fn the_mode_keeps_its_name_longer_than_the_tokens_their_count() {
        let fits = |room: f32| optional_controls(px(room), px(100.), px(80.));
        assert_eq!(fits(180.), (true, true));
        assert_eq!(fits(179.), (true, false));
        assert_eq!(fits(100.), (true, false));
        // Without the name there is room for the count. It does not come back for that.
        assert_eq!(fits(99.), (false, false));
        assert_eq!(fits(-40.), (false, false));
    }

    #[test]
    fn the_box_always_has_a_line_of_text() {
        assert_eq!(Measures::of(true, 20.).least(), 92.);
        assert_eq!(Measures::of(false, 20.).least(), 144.);
        assert_eq!(Measures::of(true, 26.).field, 26.);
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

#[cfg(test)]
mod hold_and_hint_tests {
    use super::*;
    use mlc_protocol::capability::{FILE_TEXT_VIA, HelperModel, ResolvedCap};

    fn caps(items: &[(Capability, Resolution)]) -> ResolvedCapabilities {
        ResolvedCapabilities { items: items.iter().map(|(cap, resolution)| ResolvedCap { cap: *cap, resolution: resolution.clone(), source: None, assumed: false }).collect() }
    }

    fn native() -> Resolution { Resolution::Native { via: None } }

    fn gemini(role: &str) -> Resolution {
        Resolution::Malachite { tool: "perceive".into(), via: Some(format!("Gemini 3.5 Flash (Google Vertex) ({role})")) }
    }

    fn services(vision: bool, audio: bool, file_text: bool) -> HarnessServices {
        let helper = HelperModel::new(ProviderId::Custom("vertex".into()), "gemini-3.5-flash").with_label("Gemini 3.5 Flash (Google Vertex)");
        HarnessServices { vision_helper: vision.then(|| helper.clone()), audio_helper: audio.then_some(helper), file_text, ..Default::default() }
    }

    #[test]
    fn an_older_mlcd_gets_no_fix_it_cannot_make() {
        let text_only = caps(&[(Capability::ImageIn, Resolution::Unavailable { fix: Some(fixes::VISION_HELPER.into()) }), (Capability::FileIn, native())]);
        let estimate = AgentCapabilities { caps: text_only.clone(), estimated: true };
        // Not "choose a vision helper in Settings → Models": that page cannot set one on an older mlcd.
        let h = agent_attach_hint(&[(InputKind::Image, 1)], &estimate, None, false).unwrap();
        assert_eq!((h.text.as_str(), h.unavailable, h.page), (ATTACH_ESTIMATED, false, None));
        // What the model opens itself needs no hint, estimate or not.
        assert_eq!(agent_attach_hint(&[(InputKind::Pdf, 1)], &estimate, None, false), None);
        // The store's estimate counts too; mlcd's own answer keeps its fix.
        let answered = AgentCapabilities { caps: text_only, estimated: false };
        assert_eq!(agent_attach_hint(&[(InputKind::Image, 1)], &answered, None, true).map(|h| h.text).as_deref(), Some(ATTACH_ESTIMATED));
        let h = agent_attach_hint(&[(InputKind::Image, 1)], &answered, None, false).unwrap();
        assert!(h.unavailable && h.page.as_deref() == Some("Models"), "{h:?}");
    }

    #[test]
    fn a_text_only_model_hears_who_opens_each_kind() {
        let c = caps(&[(Capability::ImageIn, gemini("vision helper")), (Capability::FileIn, Resolution::Malachite { tool: "perceive".into(), via: Some(FILE_TEXT_VIA.into()) }), (Capability::AudioIn, gemini("audio helper"))]);
        let s = services(true, true, true);
        let hint = |kinds: &[(InputKind, usize)]| attach_hint(kinds, &c, Some(&s)).map(|h| h.text);
        assert_eq!(hint(&[(InputKind::Image, 1)]).as_deref(), Some("The image will be described by Gemini 3.5 Flash (Google Vertex), the vision helper"));
        assert_eq!(hint(&[(InputKind::Image, 3)]).as_deref(), Some("The images will be described by Gemini 3.5 Flash (Google Vertex), the vision helper"));
        assert_eq!(hint(&[(InputKind::Pdf, 1)]).as_deref(), Some("Text will be extracted from the PDF"));
        assert_eq!(hint(&[(InputKind::Pdf, 2), (InputKind::Office, 1)]).as_deref(), Some("Text will be extracted from the PDFs · Text will be extracted from the document"));
        assert_eq!(hint(&[(InputKind::Audio, 2)]).as_deref(), Some("The audio files will be transcribed by Gemini 3.5 Flash (Google Vertex), the audio helper"));
        assert_eq!(hint(&[]), None);
    }

    #[test]
    fn a_model_that_opens_files_itself_gets_no_hint_but_documents_are_never_native() {
        let c = caps(&[(Capability::ImageIn, native()), (Capability::FileIn, native()), (Capability::AudioIn, native())]);
        let s = services(true, true, true);
        assert_eq!(attach_hint(&[(InputKind::Image, 1), (InputKind::Pdf, 1), (InputKind::Audio, 1)], &c, Some(&s)), None);
        // Word and Pages files reach every model as extracted text, or not at all.
        assert_eq!(attach_hint(&[(InputKind::Office, 1)], &c, Some(&s)).map(|h| h.text).as_deref(), Some("Text will be extracted from the document"));
        let off = services(true, true, false);
        let h = attach_hint(&[(InputKind::Office, 1)], &c, Some(&off)).unwrap();
        assert_eq!(h.text, "This agent cannot read documents: turn on PDF text in Settings → Models");
        assert!(h.unavailable);
        assert_eq!(h.page.as_deref(), Some("Models"));
    }

    #[test]
    fn nobody_to_open_it_says_the_fix() {
        let c = caps(&[
            (Capability::ImageIn, Resolution::Unavailable { fix: Some(fixes::VISION_HELPER.into()) }),
            (Capability::FileIn, Resolution::Unavailable { fix: Some(fixes::FILE_TEXT.into()) }),
            (Capability::AudioIn, Resolution::Unavailable { fix: Some(fixes::AUDIO_HELPER.into()) }),
        ]);
        let h = attach_hint(&[(InputKind::Audio, 1)], &c, None).unwrap();
        assert_eq!(h.text, "This agent cannot open audio: choose an audio helper in Settings → Models");
        assert!(h.unavailable);
        assert_eq!(h.page.as_deref(), Some("Models"));
        let h = attach_hint(&[(InputKind::Image, 1), (InputKind::Pdf, 1)], &c, None).unwrap();
        assert_eq!(h.text, "This agent cannot see images: choose a vision helper in Settings → Models · This agent cannot read PDFs: turn on PDF text in Settings → Models");
        // No fix at all: just what it cannot do.
        let c = caps(&[(Capability::ImageIn, Resolution::Unavailable { fix: None })]);
        let h = attach_hint(&[(InputKind::Image, 1)], &c, None).unwrap();
        assert_eq!((h.text.as_str(), h.page), ("This agent cannot see images", None));
    }

    #[test]
    fn a_model_without_tools_still_gets_the_helpers_work() {
        // "This model cannot use tools" is about the tools: the turn still hands it a helper's description.
        let c = caps(&[
            (Capability::ImageIn, Resolution::Unavailable { fix: Some(fixes::NO_TOOLS.into()) }),
            (Capability::FileIn, Resolution::Unavailable { fix: Some(fixes::NO_TOOLS.into()) }),
            (Capability::AudioIn, Resolution::Unavailable { fix: Some(fixes::NO_TOOLS.into()) }),
        ]);
        let s = services(true, false, true);
        let h = attach_hint(&[(InputKind::Image, 1), (InputKind::Pdf, 1), (InputKind::Audio, 1)], &c, Some(&s)).unwrap();
        assert_eq!(
            h.text,
            "The image will be described by Gemini 3.5 Flash (Google Vertex), the vision helper · Text will be extracted from the PDF · This agent cannot open audio: choose an audio helper in Settings → Models"
        );
        // Services unknown (an older mlcd): a helper is assumed, not promised by name.
        let h = attach_hint(&[(InputKind::Image, 1)], &c, None).unwrap();
        assert_eq!(h.text, "The image will be described by the vision helper");
    }

    #[test]
    fn helper_names_read_as_people_say_them() {
        assert_eq!(helper_words(Some("Gemini 3.5 Flash (Google Vertex) (vision helper)"), "vision helper"), "Gemini 3.5 Flash (Google Vertex), the vision helper");
        assert_eq!(helper_words(Some("whisper-1"), "audio helper"), "whisper-1");
        assert_eq!(helper_words(None, "audio helper"), "the audio helper");
        assert_eq!(helper_words(Some("  "), "audio helper"), "the audio helper");
        let bare = HelperModel::new(ProviderId::OpenAi, "gpt-5-mini");
        assert_eq!(helper_via(&bare, "vision helper"), "gpt-5-mini (vision helper)");
        assert_eq!(settings_page("Choose a vision helper in Settings → Models"), Some("Models".into()));
        assert_eq!(settings_page("Add a key in Settings → Providers."), Some("Providers".into()));
        assert_eq!(settings_page("This model cannot use tools"), None);
    }

    #[test]
    fn attached_files_are_counted_by_kind_in_a_fixed_order() {
        let chip = |name: &str, state: AttachmentState| PendingAttachment { key: 0, name: name.into(), size: Some(1), state, local: None, thumbnail: None };
        let chips = vec![
            chip("memo.m4a", AttachmentState::Uploading),
            chip("notes.txt", AttachmentState::Uploading),
            chip("b.png", AttachmentState::Uploading),
            chip("spec.pdf", AttachmentState::Uploading),
            chip("gone.png", AttachmentState::Failed("too big".into())),
            chip("a.jpg", AttachmentState::Uploading),
            chip("plan.docx", AttachmentState::Uploading),
        ];
        assert_eq!(attach_kinds(&chips), [(InputKind::Image, 2), (InputKind::Pdf, 1), (InputKind::Office, 1), (InputKind::Audio, 1)]);
    }

    #[test]
    fn a_raised_cap_is_suggested_in_whole_dollars_above_the_spend() {
        const D: u64 = 1_000_000;
        assert_eq!(suggested_cap(Some(5 * D), 5_030_000), 10 * D);
        assert_eq!(suggested_cap(Some(4 * D), 4_620_000), 8 * D);
        // Spent far past a small cap (a turn that ran over): a dollar above the spend.
        assert_eq!(suggested_cap(Some(D), 9_400_000), 11 * D);
        assert_eq!(suggested_cap(None, 0), 5 * D);
        assert_eq!(usd_field(12_500_000), "12.50");
        assert_eq!(usd_field(1_250 * D), "1,250.00");
        assert_eq!(parse_usd(&usd_field(1_250 * D)), Some(1_250 * D), "what the field shows reads back");
    }
}
