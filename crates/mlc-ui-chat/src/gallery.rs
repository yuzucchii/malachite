//! [`GalleryWidget`] (kind `"gallery"`): every image of a project, newest first, as it arrives, for the owner to
//! check and approve or reject (docs/specs: live view P3).
//!
//! * The images come from `mlc-ui-state`'s feed (`media_feed.rs`): every room of the project counts, shown or not, and
//!   a copy the daemon relays into a parent's room is the same image. Opening the gallery backfills older images
//!   from history ([`AppStore::load_media`]).
//! * The tab says how many images arrived since the owner last looked ("Gallery · 3 new"); clicking into the
//!   gallery counts as looking. Tiles that were new keep a dot until opened.
//! * The menu of the pane header has the filters (Pending / Approved / Rejected, and one agent) and, in the viewer, the size and
//!   the backdrop. The header says which filter is on.
//! * Clicking a tile (or Enter) opens the viewer in the pane: fit or 100%, a checkerboard, black or white
//!   backdrop (`B` cycles), a "Transparent" or "Opaque" badge from a scan of the alpha channel (done off the main
//!   thread when the image is decoded), the prompt, ← → to step, `A` approve, `R` reject with an optional note,
//!   Esc back to the grid. Open in room selects the room the image was made in (or the one it was relayed into).
//! * A reject goes at once to the agent that owns the work, with the image attached; approvals collect and go
//!   with the next reject or with "Send N approvals" ([`AppStore::send_verdict`], [`AppStore::send_approvals`]).
//!   Verdicts last for the session.
//! * Thumbnails are decoded in the background, at most [`TILE_MAX_SIDE`] px per side, only for drawn tiles; the
//!   least recently drawn go past [`THUMB_BUDGET`] bytes. The viewer decodes one full image at a time.
//!
//! What depends on the size of the pane (the columns of the grid, how the image fits, what gives way in a low pane) is
//! decided while the frame that has this size is laid out (`GalleryWidget::page`), never from the frame before.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable, IntoElement, KeyDownEvent, Pixels, Render, RenderImage,
    SharedString, Size, Subscription, UniformListScrollHandle, Window, div, prelude::*,
};
use mlc_protocol::attachment::{Attachment, AttachmentId};
use mlc_protocol::*;
use mlc_ui_kit::layout::responsive;
use mlc_ui_kit::{Backdrop, InputEvent, TextInput, icons};
use mlc_ui_state::{AppStore, MediaItem, StoreEvent, Verdict};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::{KindTraits, Widget, WidgetControls};
use serde_json::{Value, json};

mod controls;
#[cfg(test)]
mod layout_tests;
#[cfg(test)]
mod scroll_tests;
mod tiles;
mod viewer;

pub use tiles::{alpha_of, decode_bytes, shrink_bgra};

/// Widget kind.
pub const GALLERY_KIND: &str = "gallery";

/// Debug selectors (`VisualTestContext::debug_bounds`; no-ops in release builds).
/// A tile: `"{TILE_SELECTOR}-{index}"` (index in the filtered list, newest first).
pub const TILE_SELECTOR: &str = "gallery-tile";
pub const VIEWER_SELECTOR: &str = "gallery-viewer";
pub const VIEWER_IMAGE_SELECTOR: &str = "gallery-viewer-image";
/// The viewer's backdrop: `"{BACKDROP_SELECTOR}-checker"`, `-black` or `-white`.
pub const BACKDROP_SELECTOR: &str = "gallery-backdrop";
/// The viewer's alpha badge: `"{ALPHA_SELECTOR}-transparent"` or `-opaque` (absent until scanned).
pub const ALPHA_SELECTOR: &str = "gallery-alpha";
pub const APPROVE_SELECTOR: &str = "gallery-approve";
pub const REJECT_SELECTOR: &str = "gallery-reject";
pub const REJECT_SEND_SELECTOR: &str = "gallery-reject-send";
/// The button in the pane header ([`mlc_ui_workspace::WidgetControls`]).
pub const SEND_APPROVALS_SELECTOR: &str = "gallery-send-approvals";
pub const OPEN_ROOM_SELECTOR: &str = "gallery-open-room";
pub const NEXT_SELECTOR: &str = "gallery-next";
/// The prompt or message under the viewer's image, which scrolls when it is long.
pub const CAPTION_SELECTOR: &str = "gallery-caption-text";

/// A thumbnail keeps at most this many pixels per side.
pub const TILE_MAX_SIDE: u32 = 384;
/// Decoded thumbnails kept per gallery, in bytes; the least recently drawn go first.
pub const THUMB_BUDGET: usize = 48 << 20;
/// Side of a tile's picture (logical px).
pub const TILE: f32 = 152.;

/// Dock facts of the `"gallery"` kind.
pub(crate) fn kind_traits() -> KindTraits {
    KindTraits {
        min_size: Some((300., 280.)),
        keywords: "images pictures generated approve reject review media".into(),
        // The tab counts new images while hidden.
        keep_alive: true,
        ..Default::default()
    }
}

/// Which verdicts are listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatusFilter {
    #[default]
    All,
    /// No verdict yet.
    Pending,
    Approved,
    Rejected,
}

impl StatusFilter {
    pub const ALL: [StatusFilter; 4] = [StatusFilter::All, StatusFilter::Pending, StatusFilter::Approved, StatusFilter::Rejected];

    pub fn label(self) -> &'static str {
        match self {
            StatusFilter::All => "All",
            StatusFilter::Pending => "Pending",
            StatusFilter::Approved => "Approved",
            StatusFilter::Rejected => "Rejected",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            StatusFilter::All => "all",
            StatusFilter::Pending => "pending",
            StatusFilter::Approved => "approved",
            StatusFilter::Rejected => "rejected",
        }
    }

    pub fn parse(s: &str) -> Option<Self> { Self::ALL.into_iter().find(|f| f.as_str() == s) }

    pub fn keeps(self, verdict: Option<&Verdict>) -> bool {
        match self {
            StatusFilter::All => true,
            StatusFilter::Pending => verdict.is_none(),
            StatusFilter::Approved => matches!(verdict, Some(Verdict::Approved)),
            StatusFilter::Rejected => matches!(verdict, Some(Verdict::Rejected { .. })),
        }
    }
}

/// Whether an image has see-through pixels (scanned when it is decoded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alpha {
    Opaque,
    /// `percent` of the pixels (at least 1) are not fully opaque.
    Transparent { percent: u8 },
}

impl Alpha {
    pub fn word(self) -> &'static str {
        match self {
            Alpha::Opaque => "opaque",
            Alpha::Transparent { .. } => "transparent",
        }
    }

    /// What badges and captions say: "Transparent · N%" or "Opaque", the same everywhere.
    pub fn label(self) -> String {
        match self {
            Alpha::Opaque => "Opaque".into(),
            Alpha::Transparent { percent } => format!("Transparent · {percent}%"),
        }
    }
}

/// A tile's thumbnail.
#[derive(Clone, Debug, PartialEq)]
pub enum ThumbState {
    Loading,
    Ready {
        image: Arc<RenderImage>,
        /// The image's pixel size before it was shrunk.
        dims: (u32, u32),
        alpha: Alpha,
    },
    Failed(String),
}

/// The open viewer.
pub(crate) struct Viewer {
    pub(crate) id: AttachmentId,
    /// 100% (one image pixel per logical pixel) instead of fit.
    pub(crate) actual: bool,
    /// The full-size decode of the image shown.
    pub(crate) full: Option<(AttachmentId, Arc<RenderImage>)>,
    pub(crate) full_error: Option<String>,
    pub(crate) token: u64,
}

pub struct GalleryWidget {
    pub(crate) store: Entity<AppStore>,
    pinned: Option<CategoryId>,
    pub(crate) category: Option<CategoryId>,
    pub(crate) status: StatusFilter,
    /// Only this author's images.
    pub(crate) author: Option<Author>,
    /// Only the images of this agent's work: it posted a copy, or verdicts on the image go to it
    /// ([`mlc_ui_state::StoreState::media_owner`]), so an image child's pictures count for its parent.
    pub(crate) owner: Option<AgentId>,
    /// The filtered images, newest first.
    pub(crate) visible: Vec<AttachmentId>,
    /// Authors in the feed with their image counts (for the filter), most images first.
    pub(crate) authors: Vec<(Author, usize)>,
    /// Images per verdict filter (All, Pending, Approved, Rejected).
    pub(crate) counts: [usize; 4],
    pub(crate) thumbs: HashMap<AttachmentId, ThumbState>,
    /// Pixel size and alpha of images the viewer decoded whose thumbnail is gone.
    pub(crate) viewer_facts: HashMap<AttachmentId, ((u32, u32), Alpha)>,
    pub(crate) thumb_bytes: usize,
    pub(crate) budget: usize,
    /// Frame each thumbnail was last drawn in.
    pub(crate) drawn: HashMap<AttachmentId, u64>,
    pub(crate) frame: u64,
    /// The tile the keyboard is on (grid).
    pub(crate) cursor: Option<AttachmentId>,
    pub(crate) viewer: Option<Viewer>,
    pub(crate) backdrop: Backdrop,
    pub(crate) note: Entity<TextInput>,
    pub(crate) note_open: bool,
    pub(crate) error: Option<String>,
    /// Images that were new when the owner looked: they keep a dot until opened.
    pub(crate) fresh: HashSet<AttachmentId>,
    pub(crate) focus: FocusHandle,
    /// Columns of the grid in the pane of the last frame: the keys go by them.
    pub(crate) columns: usize,
    pub(crate) list: UniformListScrollHandle,
    synced: Option<(u64, u64)>,
    _subscriptions: Vec<Subscription>,
}

impl GalleryWidget {
    /// State: `{"category": "<id>", "backdrop": "black", "status": "pending"}` (all optional; no category follows
    /// the selected project).
    pub fn new(state: Value, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let note = cx.new(|cx| TextInput::single_line(cx).field("Reject note").placeholder("What is wrong (optional), then Enter"));
        let subs = vec![
            cx.observe(&store, |this, _, cx| this.sync(cx)),
            cx.subscribe_in(&note, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::Submit(text) = ev {
                    let text = text.clone();
                    this.reject_current(Some(text), window, cx);
                }
            }),
        ];
        let mut this = Self {
            store,
            pinned: crate::parse_category(&state),
            category: None,
            status: state.get("status").and_then(Value::as_str).and_then(StatusFilter::parse).unwrap_or_default(),
            author: None,
            owner: None,
            visible: Vec::new(),
            authors: Vec::new(),
            counts: [0; 4],
            thumbs: HashMap::new(),
            viewer_facts: HashMap::new(),
            thumb_bytes: 0,
            budget: THUMB_BUDGET,
            drawn: HashMap::new(),
            frame: 0,
            cursor: None,
            viewer: None,
            backdrop: state.get("backdrop").and_then(Value::as_str).and_then(Backdrop::parse).unwrap_or_default(),
            note,
            note_open: false,
            error: None,
            fresh: HashSet::new(),
            focus: cx.focus_handle(),
            columns: 1,
            list: UniformListScrollHandle::new(),
            synced: None,
            _subscriptions: subs,
        };
        this.sync(cx);
        this
    }

    // ───────────────────────────── what tests and the app read ─────────────────────────────

    /// The project shown.
    pub fn category(&self) -> Option<CategoryId> { self.category }

    /// The images listed now (after the filters), newest first.
    pub fn visible(&self) -> &[AttachmentId] { &self.visible }

    /// Images that arrived and were not looked at yet.
    pub fn new_count(&self, cx: &App) -> usize { self.category.map_or(0, |c| self.store.read(cx).media_new_count(c)) }

    /// The image open in the viewer.
    pub fn viewer_image(&self) -> Option<&AttachmentId> { self.viewer.as_ref().map(|v| &v.id) }

    /// Whether the viewer shows the image at 100%.
    pub fn viewer_actual_size(&self) -> bool { self.viewer.as_ref().is_some_and(|v| v.actual) }

    pub fn backdrop(&self) -> Backdrop { self.backdrop }

    pub fn status_filter(&self) -> StatusFilter { self.status }

    pub fn author_filter(&self) -> Option<Author> { self.author }

    /// The agent whose work is shown ([`Self::set_owner_filter`]).
    pub fn owner_filter(&self) -> Option<AgentId> { self.owner }

    /// The thumbnail of `id` (`None` = never asked).
    pub fn thumb(&self, id: &AttachmentId) -> Option<&ThumbState> { self.thumbs.get(id) }

    /// Bytes of the decoded thumbnails held.
    pub fn thumb_bytes(&self) -> usize { self.thumb_bytes }

    /// The last error of a verdict (shown above the grid).
    pub fn error(&self) -> Option<&str> { self.error.as_deref() }

    /// Whether the reject note is open.
    pub fn note_open(&self) -> bool { self.note_open }

    /// The reject note field.
    pub fn note_input(&self) -> &Entity<TextInput> { &self.note }

    /// Lower (or with 0 restore) the byte budget of decoded thumbnails; the least recently drawn go at once.
    pub fn set_thumbnail_budget(&mut self, bytes: usize, cx: &mut Context<Self>) {
        self.budget = if bytes == 0 { THUMB_BUDGET } else { bytes };
        self.evict(cx);
    }

    // ───────────────────────────── filters ─────────────────────────────

    pub fn set_status_filter(&mut self, status: StatusFilter, cx: &mut Context<Self>) {
        if self.status != status {
            self.status = status;
            self.rebuild(cx);
        }
    }

    /// Only `author`'s images (clears the owner filter).
    pub fn set_author_filter(&mut self, author: Option<Author>, cx: &mut Context<Self>) {
        if self.author != author || self.owner.is_some() {
            self.author = author;
            self.owner = None;
            self.rebuild(cx);
        }
    }

    /// Only the images of `agent`'s work: those it posted and those whose verdicts go to it (an image child's
    /// pictures relayed to it). Clears the author filter.
    pub fn set_owner_filter(&mut self, agent: Option<AgentId>, cx: &mut Context<Self>) {
        if self.owner != agent || self.author.is_some() {
            self.owner = agent;
            self.author = None;
            self.rebuild(cx);
        }
    }

    /// Clear every filter.
    pub(crate) fn show_all(&mut self, cx: &mut Context<Self>) {
        self.author = None;
        self.owner = None;
        self.status = StatusFilter::All;
        self.rebuild(cx);
    }

    pub fn set_backdrop(&mut self, backdrop: Backdrop, cx: &mut Context<Self>) {
        self.backdrop = backdrop;
        cx.notify();
    }

    // ───────────────────────────── store sync ─────────────────────────────

    fn sync(&mut self, cx: &mut Context<Self>) {
        let (cat, revs) = {
            let s = self.store.read(cx);
            (crate::effective_category(s, self.pinned), (s.media_revision(), s.meta_revision))
        };
        if cat != self.category {
            self.category = cat;
            self.clear_thumbs(cx);
            self.viewer_facts.clear();
            self.viewer = None;
            self.note_open = false;
            self.cursor = None;
            self.author = None;
            self.owner = None;
            self.error = None;
            self.fresh.clear();
            if let Some(c) = cat {
                self.store.update(cx, |s, cx| s.load_media(c, cx)).detach();
            }
            self.synced = None;
        }
        if self.synced != Some(revs) {
            self.synced = Some(revs);
            self.rebuild(cx);
        }
    }

    /// Recompute the filtered list, the author list and the counts.
    pub(crate) fn rebuild(&mut self, cx: &mut Context<Self>) {
        let Some(cat) = self.category else {
            self.visible.clear();
            self.authors.clear();
            self.counts = [0; 4];
            cx.notify();
            return;
        };
        let s = self.store.read(cx);
        let items = s.media_items(cat);
        let mut counts = [0; 4];
        let mut authors: Vec<(Author, usize)> = Vec::new();
        for i in items {
            for (n, f) in StatusFilter::ALL.iter().enumerate() {
                counts[n] += usize::from(f.keeps(i.verdict.as_ref()));
            }
            if let Some(a) = i.author() {
                match authors.iter_mut().find(|(x, _)| x == a) {
                    Some((_, n)) => *n += 1,
                    None => authors.push((*a, 1)),
                }
            }
        }
        authors.sort_by_key(|a| std::cmp::Reverse(a.1));
        let visible: Vec<AttachmentId> = items
            .iter()
            .filter(|i| {
                self.status.keeps(i.verdict.as_ref())
                    && self.author.is_none_or(|a| i.author() == Some(&a))
                    && self.owner.is_none_or(|o| i.copies.iter().any(|c| c.author == Some(Author::Agent(o))) || s.media_owner(i).is_some_and(|a| a.id == o))
            })
            .map(|i| i.id().clone())
            .collect();
        // Thumbnails of images that left the feed go.
        let known: HashSet<&AttachmentId> = items.iter().map(|i| i.id()).collect();
        let gone: Vec<AttachmentId> = self.thumbs.keys().filter(|id| !known.contains(id)).cloned().collect();
        self.visible = visible;
        self.authors = authors;
        self.counts = counts;
        for id in gone {
            self.drop_thumb(&id, cx);
        }
        if self.cursor.as_ref().is_some_and(|c| !self.visible.contains(c)) {
            self.cursor = None;
        }
        cx.notify();
    }

    /// The feed item of `id` in the project shown.
    pub(crate) fn item<'a>(&self, id: &AttachmentId, cx: &'a App) -> Option<&'a MediaItem> {
        self.store.read(cx).media_item(self.category?, id)
    }

    /// The owner looked: nothing is new any more (new tiles keep a dot until opened).
    pub fn mark_seen(&mut self, cx: &mut Context<Self>) {
        let Some(cat) = self.category else { return };
        let fresh: Vec<AttachmentId> = {
            let s = self.store.read(cx);
            if s.media_new_count(cat) == 0 {
                return;
            }
            let n = s.media_new_count(cat);
            s.media_items(cat).iter().filter(|i| i.live).take(n).map(|i| i.id().clone()).collect()
        };
        self.fresh.extend(fresh);
        self.store.update(cx, |s, cx| s.mark_media_seen(cat, cx));
    }

    // ───────────────────────────── verdicts ─────────────────────────────

    /// Approve image `id` (it waits to be sent with the next reject or "Send N approvals").
    pub fn approve(&mut self, id: &AttachmentId, cx: &mut Context<Self>) { self.verdict(id, Verdict::Approved, cx); }

    /// Reject image `id`, with an optional note: it goes to the owning agent at once.
    pub fn reject(&mut self, id: &AttachmentId, note: Option<String>, cx: &mut Context<Self>) {
        let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        self.verdict(id, Verdict::Rejected { note }, cx);
    }

    fn verdict(&mut self, id: &AttachmentId, verdict: Verdict, cx: &mut Context<Self>) {
        let Some(cat) = self.category else { return };
        // The viewer moves on to the next image (newest first), the way a review goes.
        let next = self.viewer.as_ref().filter(|v| &v.id == id).and_then(|_| self.neighbour(id));
        let res = self.store.update(cx, |s, cx| s.send_verdict(cat, id, verdict, cx));
        self.error = res.err();
        if self.error.is_none()
            && let Some(next) = next
        {
            self.show(next, cx);
        }
        cx.notify();
    }

    /// Send every waiting approval now.
    pub fn send_approvals(&mut self, cx: &mut Context<Self>) {
        let Some(cat) = self.category else { return };
        self.error = self.store.update(cx, |s, cx| s.send_approvals(cat, cx)).err();
        cx.notify();
    }

    /// Approvals waiting to be sent.
    pub fn approvals_waiting(&self, cx: &App) -> usize { self.category.map_or(0, |c| self.store.read(cx).media_approvals_waiting(c)) }

    /// Whether the approval of image `id` still waits to be sent.
    pub fn approval_waiting(&self, id: &AttachmentId, cx: &App) -> bool {
        self.category.is_some_and(|c| self.store.read(cx).media_approval_waiting(c, id))
    }

    /// Open the reject note for the image in the viewer (or the cursor's tile).
    pub fn start_reject(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.current().is_none() {
            return;
        }
        self.note_open = true;
        self.note.update(cx, |n, cx| n.set_text(String::new(), cx));
        window.focus(&self.note.focus_handle(cx), cx);
        cx.notify();
    }

    pub fn cancel_reject(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.note_open = false;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Reject the current image with `note` (from the note field).
    /// The keys go back to the gallery, so the review goes on (A, R, arrows) without a click.
    pub fn reject_current(&mut self, note: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.current() else { return };
        self.note_open = false;
        window.focus(&self.focus, cx);
        self.reject(&id, note, cx);
    }

    /// The image the verdict keys act on: the viewer's, else the cursor's.
    pub(crate) fn current(&self) -> Option<AttachmentId> { self.viewer.as_ref().map(|v| v.id.clone()).or_else(|| self.cursor.clone()) }

    /// The image after `id` in the list, else the one before.
    fn neighbour(&self, id: &AttachmentId) -> Option<AttachmentId> {
        let pos = self.visible.iter().position(|v| v == id)?;
        self.visible.get(pos + 1).or_else(|| pos.checked_sub(1).and_then(|p| self.visible.get(p))).cloned()
    }

    /// Select the room image `id` was made in (`relayed`: the last room it was relayed into).
    pub fn open_in_room(&mut self, id: &AttachmentId, relayed: bool, cx: &mut Context<Self>) {
        let Some(item) = self.item(id, cx) else { return };
        let room = if relayed { item.copies.last().map(|c| c.room) } else { Some(item.room()) };
        let Some(room) = room else { return };
        self.store.update(cx, |s, cx| {
            let already = s.selected_room == Some(room);
            s.select_room(Some(room), cx);
            if already {
                cx.emit(StoreEvent::SelectionChanged(Some(room)));
            }
        });
    }

    // ───────────────────────────── keys ─────────────────────────────

    fn keys(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if m.platform || m.control || m.alt || m.function {
            return;
        }
        let key = ev.keystroke.key.as_str();
        if self.note_open {
            // Typing goes to the note; only Esc is ours.
            if key == "escape" {
                self.cancel_reject(window, cx);
                cx.stop_propagation();
            }
            return;
        }
        let handled = if self.viewer.is_some() {
            match key {
                "escape" => {
                    self.close_viewer(cx);
                    true
                }
                "left" => self.step(-1, cx),
                "right" => self.step(1, cx),
                "0" => self.set_actual(false, cx),
                "1" => self.set_actual(true, cx),
                _ => false,
            }
        } else {
            match key {
                "left" => self.move_cursor(-1, cx),
                "right" => self.move_cursor(1, cx),
                "up" => self.move_cursor(-(self.columns as isize), cx),
                "down" => self.move_cursor(self.columns as isize, cx),
                "enter" | "space" => match self.cursor.clone() {
                    Some(id) => {
                        self.show(id, cx);
                        true
                    }
                    None => false,
                },
                _ => false,
            }
        };
        let handled = handled
            || match key {
                "a" if !m.shift => match self.current() {
                    Some(id) => {
                        self.approve(&id, cx);
                        true
                    }
                    None => false,
                },
                "r" if !m.shift && self.current().is_some() => {
                    self.start_reject(window, cx);
                    true
                }
                "b" if !m.shift => {
                    self.set_backdrop(self.backdrop.next(), cx);
                    true
                }
                _ => false,
            };
        if handled {
            cx.stop_propagation();
        }
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if self.visible.is_empty() {
            return false;
        }
        let pos = self.cursor.as_ref().and_then(|c| self.visible.iter().position(|v| v == c));
        let next = match pos {
            None => 0,
            Some(p) => p.saturating_add_signed(delta).min(self.visible.len() - 1),
        };
        self.cursor = Some(self.visible[next].clone());
        self.list.scroll_to_item(next / self.columns, gpui::ScrollStrategy::Nearest);
        cx.notify();
        true
    }

    // ───────────────────────────── drawing ─────────────────────────────

    /// The grid or the viewer in a pane of `size`, the size it has in the frame being drawn.
    fn page(&mut self, size: Size<Pixels>, cx: &mut Context<Self>) -> AnyElement {
        self.columns = columns_for(f32::from(size.width));
        if self.viewer.is_some() { self.render_viewer(size, cx) } else { self.render_grid(size, cx) }
    }
}

/// `n` items in rows of `cols`: the number of rows.
pub fn rows_for(n: usize, cols: usize) -> usize { n.div_ceil(cols.max(1)) }

/// Columns of tiles that fit in `width` logical px (at least 1).
pub fn columns_for(width: f32) -> usize {
    let step = TILE + tiles::TILE_GAP;
    (((width - 2. * tiles::GRID_PAD + tiles::TILE_GAP) / step).floor() as usize).max(1)
}

/// The image `delta` steps from `pos` among `len`, clamped.
pub fn step_index(pos: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    pos.saturating_add_signed(delta).min(len - 1)
}

impl Render for GalleryWidget {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame += 1;
        // Clicking into the gallery is looking at it.
        if self.focus.contains_focused(window, cx) && self.new_count(cx) > 0 {
            cx.defer_in(window, |this, _, cx| this.mark_seen(cx));
        }
        let view = cx.entity();
        let t = cx.theme();
        div()
            .debug_selector(|| "gallery-root".into())
            .id("gallery")
            .key_context("Gallery")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::keys))
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, window, cx| {
                if !this.note_open {
                    window.focus(&this.focus, cx);
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .font_family(t.fonts.ui.clone())
            .text_color(t.colors.text)
            .text_size(t.metrics.text_base)
            .child(responsive(move |size, _, cx| view.update(cx, |this, cx| this.page(size, cx))))
    }
}

impl Focusable for GalleryWidget {
    fn focus_handle(&self, _cx: &App) -> FocusHandle { self.focus.clone() }
}

impl Widget for GalleryWidget {
    fn kind(&self) -> SharedString { GALLERY_KIND.into() }

    /// "Gallery · 3 new" while images wait to be looked at, else "Gallery" (with the project when pinned).
    fn title(&self, cx: &App) -> SharedString {
        let new = self.new_count(cx);
        if new > 0 {
            return format!("Gallery · {new} new").into();
        }
        self.pinned
            .and_then(|id| self.store.read(cx).category(id))
            .map(|cat| format!("Gallery · {}", cat.name).into())
            .unwrap_or_else(|| "Gallery".into())
    }

    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::IMAGE.into()) }

    /// The pinned project, and the backdrop and verdict filter when not the defaults.
    fn save_state(&self, _cx: &App) -> Value {
        let mut v = json!({});
        if let Some(c) = self.pinned {
            v["category"] = json!(c.to_string());
        }
        if self.backdrop != Backdrop::default() {
            v["backdrop"] = json!(self.backdrop.as_str());
        }
        if self.status != StatusFilter::default() {
            v["status"] = json!(self.status.as_str());
        }
        if v.as_object().is_some_and(|o| o.is_empty()) { Value::Null } else { v }
    }

    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }

    fn controls(this: &Entity<Self>, cx: &App) -> WidgetControls { controls::of(this, cx) }
}

/// What a tile or the viewer says about an image's attachment: `name · 1024×1024 · 1.2 MB`.
pub(crate) fn describe(a: &Attachment, dims: Option<(u32, u32)>) -> String {
    let dims = dims.map(|(w, h)| format!(" · {w}×{h}")).unwrap_or_default();
    format!("{}{dims} · {}", crate::attachment::truncate_middle(&crate::attachment::display_name(a), 48), mlc_protocol::attachment::human_size(a.size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_keep_what_they_say() {
        let rej = Verdict::Rejected { note: None };
        assert!(StatusFilter::All.keeps(None) && StatusFilter::All.keeps(Some(&rej)));
        assert!(StatusFilter::Pending.keeps(None) && !StatusFilter::Pending.keeps(Some(&Verdict::Approved)));
        assert!(StatusFilter::Approved.keeps(Some(&Verdict::Approved)) && !StatusFilter::Approved.keeps(Some(&rej)));
        assert!(StatusFilter::Rejected.keeps(Some(&rej)) && !StatusFilter::Rejected.keeps(None));
        for f in StatusFilter::ALL {
            assert_eq!(StatusFilter::parse(f.as_str()), Some(f));
        }
    }

    #[test]
    fn grid_geometry() {
        assert_eq!(columns_for(0.), 1);
        assert_eq!(columns_for(10_000.), ((10_000. - 2. * tiles::GRID_PAD + tiles::TILE_GAP) / (TILE + tiles::TILE_GAP)) as usize);
        assert!(columns_for(800.) >= 4);
        assert_eq!(rows_for(0, 4), 0);
        assert_eq!(rows_for(5, 4), 2);
        assert_eq!(rows_for(5, 0), 5);
        assert_eq!(step_index(0, -1, 3), 0);
        assert_eq!(step_index(1, 5, 3), 2);
        assert_eq!(step_index(0, 1, 0), 0);
    }
}
