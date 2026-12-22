//! The image feed of each project: every image attachment seen in any of its rooms, loaded or not, newest first, with
//! the owner's verdicts (the gallery's model; docs/specs: live view P2).
//!
//! * Built from events for every room ([`MediaFeed::observe`], called first thing in [`StoreState::apply`], so rooms
//!   nobody displays count too): `MessageCreated`, `MessageDelta` pushes of image attachments (the image shows up
//!   while its message still streams), `MessageDeleted`, `RoomCleared`, `ThreadDeleted`, `ChannelDeleted`,
//!   `CategoryDeleted`. Older images come from [`AppStore::load_media`] (a few history pages per room, bounded).
//! * One item per attachment id: the copy in a media child's room and the one the daemon relays into its parent's
//!   room are the same stored file, so they are one item with two [`MediaCopy`]s.
//! * Caption: a `Prompt: …` line of any copy's message (the relay carries one), else that message's text, at most
//!   [`MAX_CAPTION_CHARS`] characters.
//! * At most [`MAX_MEDIA_PER_CATEGORY`] items per project (the oldest go); [`StoreState::media_revision`] moves on
//!   every change.
//! * Verdicts ([`AppStore::send_verdict`]) are kept for the session. A reject goes at once, as a Serial outbox message
//!   with the image attached and the note, to the agent that owns the work ([`StoreState::media_owner`]); approvals
//!   collect and go with that agent's next reject, or with [`AppStore::send_approvals`].

use crate::queue::{QueueMode, defuse_mentions};
use crate::state::{HISTORY_PAGE, StoreState};
use crate::store::AppStore;
use gpui::{Context, Task};
use mlc_protocol::attachment::{Attachment, AttachmentId, AttachmentKind};
use mlc_protocol::*;
use std::collections::{HashMap, HashSet, VecDeque};

/// Items kept per project (the oldest go first).
pub const MAX_MEDIA_PER_CATEGORY: usize = 500;
/// Longest caption kept, in characters.
pub const MAX_CAPTION_CHARS: usize = 500;
/// History pages [`AppStore::load_media`] reads per room.
pub const MEDIA_BACKFILL_PAGES: usize = 3;
/// Rooms [`AppStore::load_media`] reads, the most recently active first.
pub const MEDIA_BACKFILL_ROOMS: usize = 48;
/// Streaming messages whose text is followed for captions.
const MAX_LIVE_MESSAGES: usize = 256;
/// Text kept per streaming message.
const MAX_LIVE_TEXT: usize = 8 * 1024;
/// Characters of a caption quoted in an approvals list.
const LIST_CAPTION_CHARS: usize = 120;

/// One place an image was seen.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaCopy {
    pub room: Room,
    pub message: MessageId,
    /// Who posted the message; `None` when its creation was not seen.
    pub author: Option<Author>,
    pub created_ms: Millis,
}

/// What the owner said about an image (this session only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Approved,
    Rejected { note: Option<String> },
}

/// One image of a project's feed.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaItem {
    pub attachment: Attachment,
    pub category: CategoryId,
    /// Oldest first; the first is where the image was made or posted.
    pub copies: Vec<MediaCopy>,
    /// The prompt (from a `Prompt: …` line) or the message text; may be empty.
    pub caption: String,
    /// `caption` came from a `Prompt: …` line.
    pub caption_is_prompt: bool,
    /// When the oldest copy was posted.
    pub created_ms: Millis,
    /// Arrival order in this session (larger is later).
    pub seq: u64,
    /// Arrived through events (not a history backfill): counts as new until seen.
    pub live: bool,
    pub verdict: Option<Verdict>,
    /// The message the caption was taken from (it may still be growing).
    caption_from: Option<MessageId>,
}

impl MediaItem {
    pub fn id(&self) -> &AttachmentId { &self.attachment.id }
    /// Where the image was made or first posted.
    pub fn room(&self) -> Room { self.copies[0].room }
    pub fn author(&self) -> Option<&Author> { self.copies[0].author.as_ref() }
    /// Whether a copy of the image is in `room`.
    pub fn seen_in(&self, room: Room) -> bool { self.copies.iter().any(|c| c.room == room) }
}

/// A message to send for verdicts ([`StoreState::media_verdict`]): to `agent` (the owner), in `room` (its room).
#[derive(Clone, Debug, PartialEq)]
pub struct VerdictPost {
    pub agent: AgentId,
    pub room: Room,
    pub text: String,
    pub attachments: Vec<AttachmentId>,
}

#[derive(Clone, Debug)]
struct LiveMsg {
    author: Author,
    created_ms: Millis,
    text: String,
}

/// The per-project image feeds (see the module docs). Lives in [`StoreState`].
#[derive(Clone, Debug, Default)]
pub struct MediaFeed {
    /// Newest first.
    items: HashMap<CategoryId, Vec<MediaItem>>,
    /// Streaming messages: their author, time and text so far.
    live: HashMap<MessageId, LiveMsg>,
    live_order: VecDeque<MessageId>,
    /// Approvals not sent yet, per project: (owning agent, image), in the order given.
    approvals: HashMap<CategoryId, Vec<(AgentId, AttachmentId)>>,
    /// The largest `seq` the owner has seen, per project.
    seen: HashMap<CategoryId, u64>,
    /// Projects whose backfill is running.
    pub(crate) loading: HashSet<CategoryId>,
    next_seq: u64,
    revision: u64,
}

/// `(caption, is_prompt)` of a message text: its `Prompt: …` line when it has one, else the text itself.
pub fn caption_of(text: &str) -> (String, bool) {
    let clip = |s: &str| -> String {
        let s = s.trim();
        if s.chars().count() <= MAX_CAPTION_CHARS { s.to_string() } else { format!("{}…", s.chars().take(MAX_CAPTION_CHARS - 1).collect::<String>().trim_end()) }
    };
    for line in text.lines() {
        let l = line.trim_start();
        // `get` instead of slicing: byte 7 can fall inside a multi-byte character ("Here — …").
        if l.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("prompt:")) {
            return (clip(&l[7..]), true);
        }
    }
    (clip(text), false)
}

fn clip_chars(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n - 1).collect::<String>().trim_end()) }
}

fn handle_of(id: &AttachmentId) -> String { format!("attachment:{id:?}") }

impl MediaFeed {
    /// Moves on every change of the feed or a verdict.
    pub fn revision(&self) -> u64 { self.revision }

    fn touch(&mut self) { self.revision = self.revision.wrapping_add(1); }

    /// The items of `category`, newest first.
    pub fn items(&self, category: CategoryId) -> &[MediaItem] { self.items.get(&category).map(Vec::as_slice).unwrap_or(&[]) }

    pub fn item(&self, category: CategoryId, id: &AttachmentId) -> Option<&MediaItem> { self.items(category).iter().find(|i| &i.attachment.id == id) }

    /// Live items the owner has not seen yet ([`Self::mark_seen`]).
    pub fn new_count(&self, category: CategoryId) -> usize {
        let seen = self.seen.get(&category).copied().unwrap_or(0);
        self.items(category).iter().filter(|i| i.live && i.seq > seen).count()
    }

    /// Everything in `category` so far has been seen. Returns whether that changed anything.
    pub fn mark_seen(&mut self, category: CategoryId) -> bool {
        let top = self.items(category).iter().map(|i| i.seq).max().unwrap_or(0);
        let seen = self.seen.entry(category).or_default();
        if top > *seen {
            *seen = top;
            self.touch();
            return true;
        }
        false
    }

    /// Approvals of `category` waiting to be sent.
    pub fn approvals_waiting(&self, category: CategoryId) -> usize { self.approvals.get(&category).map_or(0, Vec::len) }

    /// Whether the approval of image `id` of `category` waits to be sent.
    pub fn approval_waiting(&self, category: CategoryId, id: &AttachmentId) -> bool {
        self.approvals.get(&category).is_some_and(|w| w.iter().any(|(_, a)| a == id))
    }

    /// Apply a pushed event. Returns whether the feed changed.
    pub fn observe(&mut self, ev: &Event) -> bool {
        match ev {
            Event::MessageCreated(m) => {
                if m.status == MessageStatus::Streaming {
                    self.follow(m);
                }
                self.ingest(m, true)
            }
            Event::MessageDelta { id, category, room, delta } => match delta {
                PartDelta::Text { text, .. } => {
                    let Some(l) = self.live.get_mut(id) else { return false };
                    if l.text.len() < MAX_LIVE_TEXT {
                        l.text.push_str(text);
                    }
                    // Only messages with an image have a caption to follow; skip the clone for every other delta.
                    if !self.items.get(category).is_some_and(|list| list.iter().any(|i| i.copies.iter().any(|c| c.message == *id))) {
                        return false;
                    }
                    let text = self.live.get(id).map(|l| l.text.clone()).unwrap_or_default();
                    self.recaption(*category, *id, &text)
                }
                PartDelta::Push { part } | PartDelta::Replace { part, .. } => {
                    let Part::Attachment { attachment } = part else { return false };
                    let (author, created_ms, text) = match self.live.get(id) {
                        Some(l) => (Some(l.author), l.created_ms, l.text.clone()),
                        None => (None, now_ms(), String::new()),
                    };
                    self.add(*category, attachment, MediaCopy { room: *room, message: *id, author, created_ms }, &text, true)
                }
                PartDelta::Reasoning { .. } => false,
            },
            Event::MessageFinished { id, status, .. } => {
                if *status != MessageStatus::Streaming && self.live.remove(id).is_some() {
                    self.live_order.retain(|m| m != id);
                }
                false
            }
            Event::MessageDeleted { id, category, room } => {
                self.live.remove(id);
                self.drop_copies(*category, |c| c.room == *room && c.message == *id)
            }
            Event::RoomCleared { category, room } => self.drop_copies(*category, |c| c.room == *room),
            Event::ThreadDeleted { id, forum, category } => {
                let room = Room::thread(*forum, *id);
                self.drop_copies(*category, |c| c.room == room)
            }
            Event::ChannelDeleted { id, category } => self.drop_copies(*category, |c| c.room.channel == *id),
            Event::CategoryDeleted { id } => {
                let changed = self.items.remove(id).is_some() | self.approvals.remove(id).is_some();
                self.seen.remove(id);
                if changed {
                    self.touch();
                }
                changed
            }
            _ => false,
        }
    }

    /// Index the image attachments of a whole message (an event or a history page). Returns whether anything changed.
    pub fn ingest(&mut self, m: &Message, live: bool) -> bool {
        let text = m.text();
        let mut changed = false;
        for p in &m.parts {
            if let Part::Attachment { attachment } = p {
                changed |= self.add(m.category, attachment, MediaCopy { room: m.room, message: m.id, author: Some(m.author), created_ms: m.created_ms }, &text, live);
            }
        }
        changed
    }

    fn follow(&mut self, m: &Message) {
        if self.live.contains_key(&m.id) {
            return;
        }
        while self.live_order.len() >= MAX_LIVE_MESSAGES {
            match self.live_order.pop_front() {
                Some(old) => {
                    self.live.remove(&old);
                }
                None => break,
            }
        }
        self.live.insert(m.id, LiveMsg { author: m.author, created_ms: m.created_ms, text: m.text() });
        self.live_order.push_back(m.id);
    }

    fn add(&mut self, category: CategoryId, attachment: &Attachment, copy: MediaCopy, text: &str, live: bool) -> bool {
        if attachment.kind != AttachmentKind::Image {
            return false;
        }
        let (caption, is_prompt) = caption_of(text);
        let list = self.items.entry(category).or_default();
        if let Some(item) = list.iter_mut().find(|i| i.attachment.id == attachment.id) {
            let mut changed = false;
            match item.copies.iter_mut().find(|c| c.room == copy.room && c.message == copy.message) {
                Some(c) => {
                    if c.author.is_none() && copy.author.is_some() {
                        c.author = copy.author;
                        changed = true;
                    }
                }
                None => {
                    let pos = item.copies.iter().position(|c| c.created_ms > copy.created_ms).unwrap_or(item.copies.len());
                    item.copies.insert(pos, copy.clone());
                    changed = true;
                }
            }
            changed |= better_caption(item, copy.message, caption, is_prompt);
            let resort = copy.created_ms < item.created_ms;
            if resort {
                item.created_ms = copy.created_ms;
                list.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then(b.seq.cmp(&a.seq)));
            }
            if changed || resort {
                self.touch();
            }
            return changed || resort;
        }
        self.next_seq += 1;
        let created_ms = copy.created_ms;
        let item = MediaItem {
            attachment: attachment.clone(),
            category,
            caption_from: Some(copy.message),
            copies: vec![copy],
            caption,
            caption_is_prompt: is_prompt,
            created_ms,
            seq: self.next_seq,
            live,
            verdict: None,
        };
        let pos = list.iter().position(|i| i.created_ms <= created_ms).unwrap_or(list.len());
        if pos >= MAX_MEDIA_PER_CATEGORY {
            return false;
        }
        list.insert(pos, item);
        list.truncate(MAX_MEDIA_PER_CATEGORY);
        self.touch();
        true
    }

    /// The text of streaming message `message` grew: captions taken from it follow.
    fn recaption(&mut self, category: CategoryId, message: MessageId, text: &str) -> bool {
        let Some(list) = self.items.get_mut(&category) else { return false };
        let (caption, is_prompt) = caption_of(text);
        let mut changed = false;
        for item in list.iter_mut().filter(|i| i.copies.iter().any(|c| c.message == message)) {
            changed |= better_caption(item, message, caption.clone(), is_prompt);
        }
        if changed {
            self.touch();
        }
        changed
    }

    fn drop_copies(&mut self, category: CategoryId, gone: impl Fn(&MediaCopy) -> bool) -> bool {
        let Some(list) = self.items.get_mut(&category) else { return false };
        let mut changed = false;
        for item in list.iter_mut() {
            let n = item.copies.len();
            item.copies.retain(|c| !gone(c));
            changed |= item.copies.len() != n;
        }
        let gone_ids: Vec<AttachmentId> = list.iter().filter(|i| i.copies.is_empty()).map(|i| i.attachment.id.clone()).collect();
        list.retain(|i| !i.copies.is_empty());
        if !gone_ids.is_empty()
            && let Some(a) = self.approvals.get_mut(&category)
        {
            a.retain(|(_, id)| !gone_ids.contains(id));
        }
        if changed {
            self.touch();
        }
        changed
    }
}

/// Take `caption` for `item` when it is better: a prompt over plain text, a growing text of the message the caption
/// came from, anything over nothing.
fn better_caption(item: &mut MediaItem, message: MessageId, caption: String, is_prompt: bool) -> bool {
    if caption.is_empty() || caption == item.caption {
        return false;
    }
    let take = (is_prompt && !item.caption_is_prompt)
        || (is_prompt == item.caption_is_prompt && (item.caption.is_empty() || item.caption_from == Some(message)))
        || (!item.caption_is_prompt && item.caption.is_empty());
    if take {
        item.caption = caption;
        item.caption_is_prompt = is_prompt;
        item.caption_from = Some(message);
    }
    take
}

// ───────────────────────────── on the store state ─────────────────────────────

impl StoreState {
    /// The images of `category`, newest first.
    pub fn media_items(&self, category: CategoryId) -> &[MediaItem] { self.media.items(category) }

    pub fn media_item(&self, category: CategoryId, id: &AttachmentId) -> Option<&MediaItem> { self.media.item(category, id) }

    /// Moves on every change of any image feed or verdict (views of the feed compare it).
    pub fn media_revision(&self) -> u64 { self.media.revision() }

    /// Images that arrived live in `category` and were not seen yet (the gallery's "N new").
    pub fn media_new_count(&self, category: CategoryId) -> usize { self.media.new_count(category) }

    /// Approvals of `category` that wait to be sent.
    pub fn media_approvals_waiting(&self, category: CategoryId) -> usize { self.media.approvals_waiting(category) }

    /// Whether the approval of image `id` of `category` waits to be sent (it goes with its owner's next reject).
    pub fn media_approval_waiting(&self, category: CategoryId, id: &AttachmentId) -> bool { self.media.approval_waiting(category, id) }

    /// Whether `a` is a spawned child on a model that makes media instead of driving tools (an image child).
    pub fn is_media_child(&self, a: &AgentInfo) -> bool {
        if a.meta.parent.is_none() {
            return false;
        }
        match self.models.iter().find(|m| m.provider == a.spec.provider && m.id == a.spec.model) {
            Some(m) => m.caps.tools != Some(true) && m.caps.output_modalities.iter().any(|k| !k.eq_ignore_ascii_case("text")),
            None => {
                let l = a.spec.model.to_ascii_lowercase();
                ["-image", "nano-banana", "imagen", "gpt-image", "dall-e"].iter().any(|k| l.contains(k))
            }
        }
    }

    /// The agent a verdict on `item` goes to: the agent of the room the image was relayed into (an image child's
    /// parent), else the parent of the image child that made it, else the agent of the room it was posted in.
    pub fn media_owner(&self, item: &MediaItem) -> Option<&AgentInfo> {
        let agents: Vec<&AgentInfo> = item.copies.iter().filter_map(|c| self.agent_in_room(c.room)).collect();
        // A relayed copy: its room's agent is the parent of another copy's agent.
        if let Some(parent) = agents.iter().find(|p| agents.iter().any(|c| c.meta.parent == Some(p.id))) {
            return Some(parent);
        }
        if let Some(parent) = agents.iter().filter(|a| self.is_media_child(a)).find_map(|a| a.meta.parent.and_then(|p| self.agents.get(&p))) {
            return Some(parent);
        }
        agents.first().copied()
    }

    /// Record a verdict on image `id` of `category` and say what to send now: a reject goes at once (with the
    /// owner's waiting approvals), an approval waits ([`Self::media_flush_approvals`]).
    pub fn media_verdict(&mut self, category: CategoryId, id: &AttachmentId, verdict: Verdict) -> Result<Vec<VerdictPost>, String> {
        let Some(item) = self.media.item(category, id) else { return Err("That image is no longer in the gallery.".into()) };
        let Some(owner) = self.media_owner(item) else { return Err("No agent owns this image, so there is nobody to tell.".into()) };
        let (owner_id, owner_room) = (owner.id, owner.room);
        let item = item.clone();
        let approvals = self.media.approvals.entry(category).or_default();
        approvals.retain(|(_, a)| a != id);
        let posts = match &verdict {
            Verdict::Approved => {
                approvals.push((owner_id, id.clone()));
                Vec::new()
            }
            Verdict::Rejected { note } => {
                let mine: Vec<AttachmentId> = approvals.iter().filter(|(a, _)| *a == owner_id).map(|(_, i)| i.clone()).collect();
                approvals.retain(|(a, _)| *a != owner_id);
                let mut text = format!("Rejected: {} ({}), attached.", item.attachment.name, handle_of(id));
                if item.caption_is_prompt && !item.caption.is_empty() {
                    text.push_str(&format!("\nPrompt: {}", item.caption));
                }
                match note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                    Some(n) => text.push_str(&format!("\nNote: {n}")),
                    None => text.push_str("\nNo note."),
                }
                if !mine.is_empty() {
                    text.push_str("\n\n");
                    text.push_str(&self.approvals_text(category, &mine));
                }
                vec![VerdictPost { agent: owner_id, room: owner_room, text: defuse_mentions(&text), attachments: vec![id.clone()] }]
            }
        };
        if let Some(list) = self.media.items.get_mut(&category)
            && let Some(i) = list.iter_mut().find(|i| &i.attachment.id == id)
        {
            i.verdict = Some(verdict);
        }
        self.media.touch();
        self.touch();
        Ok(posts)
    }

    /// Every waiting approval of `category`, as one message per owning agent. Approvals of an agent that is gone
    /// stay waiting (they are not reported as sent).
    pub fn media_flush_approvals(&mut self, category: CategoryId) -> Vec<VerdictPost> {
        let Some(waiting) = self.media.approvals.remove(&category).filter(|w| !w.is_empty()) else { return Vec::new() };
        let mut owners: Vec<AgentId> = Vec::new();
        for (a, _) in &waiting {
            if !owners.contains(a) {
                owners.push(*a);
            }
        }
        let mut posts = Vec::new();
        let mut kept = Vec::new();
        for owner in owners {
            let mine = waiting.iter().filter(|(a, _)| *a == owner);
            let Some(room) = self.agents.get(&owner).map(|a| a.room) else {
                kept.extend(mine.cloned());
                continue;
            };
            let ids: Vec<AttachmentId> = mine.map(|(_, i)| i.clone()).collect();
            posts.push(VerdictPost { agent: owner, room, text: defuse_mentions(&self.approvals_text(category, &ids)), attachments: Vec::new() });
        }
        if !kept.is_empty() {
            self.media.approvals.insert(category, kept);
        }
        self.media.touch();
        self.touch();
        posts
    }

    fn approvals_text(&self, category: CategoryId, ids: &[AttachmentId]) -> String {
        let mut out = if ids.len() == 1 { "Approved 1 image:".to_string() } else { format!("Approved {} images:", ids.len()) };
        for id in ids {
            let (name, caption) = match self.media.item(category, id) {
                Some(i) => (i.attachment.name.as_str(), clip_chars(&i.caption, LIST_CAPTION_CHARS)),
                None => ("image", String::new()),
            };
            out.push_str(&format!("\n- {name} ({})", handle_of(id)));
            if !caption.is_empty() {
                out.push_str(&format!(": {caption}"));
            }
        }
        out
    }

    /// The rooms of `category` a backfill reads: text channels and forum posts, the most recently active first,
    /// at most [`MEDIA_BACKFILL_ROOMS`].
    pub(crate) fn media_rooms(&self, category: CategoryId) -> Vec<Room> {
        let mut rooms = Vec::new();
        for ch in self.channels_of(category) {
            match ch.kind {
                ChannelKind::Text => rooms.push(Room::channel(ch.id)),
                ChannelKind::Forum => rooms.extend(self.threads_of(ch.id).iter().map(|t| Room::thread(ch.id, t.id))),
            }
        }
        rooms.sort_by_key(|r| std::cmp::Reverse(self.room_last_activity(*r).unwrap_or(0)));
        rooms.truncate(MEDIA_BACKFILL_ROOMS);
        rooms
    }

    /// Index a history page (older images; not "new").
    pub(crate) fn media_ingest_page(&mut self, messages: &[Message]) -> bool {
        let mut changed = false;
        for m in messages {
            changed |= self.media.ingest(m, false);
        }
        if changed {
            self.touch();
        }
        changed
    }

    /// The owner has seen every image of `category` so far.
    pub fn mark_media_seen(&mut self, category: CategoryId) -> bool {
        let changed = self.media.mark_seen(category);
        if changed {
            self.touch();
        }
        changed
    }
}

// ───────────────────────────── actions ─────────────────────────────

impl AppStore {
    /// Fill the image feed of `category` from history: up to [`MEDIA_BACKFILL_PAGES`] pages of each of its
    /// [`MEDIA_BACKFILL_ROOMS`] most recently active rooms. Images already known are not repeated. A second call while
    /// one runs does nothing.
    pub fn load_media(&mut self, category: CategoryId, cx: &mut Context<Self>) -> Task<()> {
        if !self.state.media.loading.insert(category) {
            return Task::ready(());
        }
        let rooms = self.state.media_rooms(category);
        let source = self.source.clone();
        cx.spawn(async move |this, cx| {
            for room in rooms {
                let mut before = None;
                for _ in 0..MEDIA_BACKFILL_PAGES {
                    let page = match source.call(Request::History { room, before, limit: HISTORY_PAGE }).await {
                        Ok(Response::Messages(m)) => m,
                        _ => break,
                    };
                    let full = page.len() as u32 >= HISTORY_PAGE;
                    before = page.first().map(|m| m.id);
                    let alive = this
                        .update(cx, |s, cx| {
                            if s.state.media_ingest_page(&page) {
                                cx.notify();
                            }
                        })
                        .is_ok();
                    if !alive {
                        return;
                    }
                    if !full || before.is_none() {
                        break;
                    }
                }
            }
            let _ = this.update(cx, |s, _| {
                s.state.media.loading.remove(&category);
            });
        })
    }

    /// The owner's verdict on image `id` of `category`. A reject goes at once to the owning agent (see
    /// [`StoreState::media_owner`]) through the outbox, with the image attached, the note and that agent's waiting
    /// approvals; an approval waits for the next reject or [`Self::send_approvals`]. Errors are for the view to show.
    pub fn send_verdict(&mut self, category: CategoryId, id: &AttachmentId, verdict: Verdict, cx: &mut Context<Self>) -> Result<(), String> {
        let posts = self.state.media_verdict(category, id, verdict)?;
        cx.notify();
        self.post_verdicts(posts, cx)
    }

    /// Send every waiting approval of `category` now (one message per owning agent).
    pub fn send_approvals(&mut self, category: CategoryId, cx: &mut Context<Self>) -> Result<(), String> {
        let posts = self.state.media_flush_approvals(category);
        cx.notify();
        self.post_verdicts(posts, cx)
    }

    /// The owner looked at the gallery of `category`: nothing in it is new any more.
    pub fn mark_media_seen(&mut self, category: CategoryId, cx: &mut Context<Self>) {
        if self.state.mark_media_seen(category) {
            cx.notify();
        }
    }

    fn post_verdicts(&mut self, posts: Vec<VerdictPost>, cx: &mut Context<Self>) -> Result<(), String> {
        let mut first_err = None;
        for p in posts {
            // Addressed to the chosen owner: Serial would go to whichever agent the room picks.
            if let Err(e) = self.enqueue(p.room, p.text, p.attachments, QueueMode::ByAgent, vec![p.agent], cx) {
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn att(name: &str, n: u8) -> Attachment {
        Attachment { id: AttachmentId::parse(&format!("{n:02x}").repeat(32)).unwrap(), name: name.into(), size: 10, mime: "image/png".into(), kind: AttachmentKind::Image, language: None }
    }

    fn msg(category: CategoryId, room: Room, author: Author, at: Millis, parts: Vec<Part>, status: MessageStatus) -> Message {
        Message { id: MessageId::new(), category, room, author, created_ms: at, parts, status, place: Default::default() }
    }

    fn setup() -> (CategoryId, Room, Room) {
        let c = CategoryId::new();
        (c, Room::channel(ChannelId::new()), Room::channel(ChannelId::new()))
    }

    #[test]
    fn deltas_of_rooms_nobody_shows_are_indexed_with_the_text_before() {
        let (c, room, _) = setup();
        let mut f = MediaFeed::default();
        let m = msg(c, room, Author::System, 10, vec![], MessageStatus::Streaming);
        assert!(!f.observe(&Event::MessageCreated(m.clone())));
        f.observe(&Event::MessageDelta { id: m.id, category: c, room, delta: PartDelta::Text { index: 0, text: "A fox".into() } });
        assert!(f.observe(&Event::MessageDelta { id: m.id, category: c, room, delta: PartDelta::Push { part: Part::Attachment { attachment: att("a.png", 1) } } }));
        let items = f.items(c);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].caption, "A fox");
        assert_eq!(items[0].author(), Some(&Author::System));
        assert_eq!(items[0].created_ms, 10);
        assert_eq!(f.new_count(c), 1);
        // The text keeps growing: the caption follows.
        f.observe(&Event::MessageDelta { id: m.id, category: c, room, delta: PartDelta::Text { index: 0, text: " in snow".into() } });
        assert_eq!(f.items(c)[0].caption, "A fox in snow");
        // Not images: ignored.
        let mut pdf = att("r.pdf", 2);
        pdf.kind = AttachmentKind::Pdf;
        assert!(!f.observe(&Event::MessageDelta { id: m.id, category: c, room, delta: PartDelta::Push { part: Part::Attachment { attachment: pdf } } }));
        assert!(f.mark_seen(c));
        assert_eq!(f.new_count(c), 0);
    }

    #[test]
    fn the_relayed_copy_is_the_same_item_and_brings_the_prompt() {
        let (c, child, parent) = setup();
        let mut f = MediaFeed::default();
        let a = att("image-1.png", 3);
        f.observe(&Event::MessageCreated(msg(c, child, Author::System, 10, vec![Part::Text { text: "Here.".into() }, Part::Attachment { attachment: a.clone() }], MessageStatus::Complete)));
        let relay = "@kitsune your helper @nb finished: Here.\nPrompt: a red fox, flat light background\ngenerated/nb/001.png";
        f.observe(&Event::MessageCreated(msg(c, parent, Author::System, 20, vec![Part::Text { text: relay.into() }, Part::Attachment { attachment: a.clone() }], MessageStatus::Complete)));
        let items = f.items(c);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].copies.len(), 2);
        assert_eq!(items[0].room(), child);
        assert!(items[0].seen_in(parent));
        assert_eq!(items[0].caption, "a red fox, flat light background");
        assert!(items[0].caption_is_prompt);
    }

    #[test]
    fn deletes_and_clears_remove_copies_then_items() {
        let (c, child, parent) = setup();
        let mut f = MediaFeed::default();
        let a = att("a.png", 4);
        let m1 = msg(c, child, Author::System, 10, vec![Part::Attachment { attachment: a.clone() }], MessageStatus::Complete);
        let m2 = msg(c, parent, Author::System, 20, vec![Part::Attachment { attachment: a.clone() }], MessageStatus::Complete);
        f.observe(&Event::MessageCreated(m1.clone()));
        f.observe(&Event::MessageCreated(m2.clone()));
        assert!(f.observe(&Event::MessageDeleted { id: m1.id, category: c, room: child }));
        assert_eq!(f.items(c)[0].copies.len(), 1);
        assert!(f.observe(&Event::RoomCleared { category: c, room: parent }));
        assert!(f.items(c).is_empty());
        f.observe(&Event::MessageCreated(m1));
        assert!(f.observe(&Event::ChannelDeleted { id: child.channel, category: c }));
        assert!(f.items(c).is_empty());
        f.observe(&Event::MessageCreated(m2));
        assert!(f.observe(&Event::CategoryDeleted { id: c }));
        assert!(f.items(c).is_empty());
    }

    #[test]
    fn the_cap_holds_and_the_newest_stay_first() {
        let (c, room, _) = setup();
        let mut f = MediaFeed::default();
        for i in 0..(MAX_MEDIA_PER_CATEGORY + 20) {
            let mut a = att("x.png", 0);
            a.id = AttachmentId::parse(&format!("{i:064x}")).unwrap();
            f.observe(&Event::MessageCreated(msg(c, room, Author::System, 1000 + i as u64, vec![Part::Attachment { attachment: a }], MessageStatus::Complete)));
        }
        let items = f.items(c);
        assert_eq!(items.len(), MAX_MEDIA_PER_CATEGORY);
        assert_eq!(items[0].created_ms, 1000 + (MAX_MEDIA_PER_CATEGORY + 19) as u64);
        assert!(items.windows(2).all(|w| w[0].created_ms >= w[1].created_ms));
        // An old backfilled image below the cap is not kept.
        let old = msg(c, room, Author::System, 1, vec![Part::Attachment { attachment: att("old.png", 0xee) }], MessageStatus::Complete);
        assert!(!f.ingest(&old, false));
    }

    #[test]
    fn captions_prefer_a_prompt_line_and_are_clipped() {
        assert_eq!(caption_of("hi\n  prompt: draw a cat\nmore"), ("draw a cat".into(), true));
        let (c, p) = caption_of(&"y".repeat(900));
        assert!(!p);
        assert_eq!(c.chars().count(), MAX_CAPTION_CHARS);
    }

    #[test]
    fn captions_of_multi_byte_text_do_not_panic() {
        assert_eq!(caption_of("Here — the fox"), ("Here — the fox".into(), false));
        assert_eq!(caption_of("Voilà la photo"), ("Voilà la photo".into(), false));
        assert_eq!(caption_of("狐の画像です、どうぞ"), ("狐の画像です、どうぞ".into(), false));
        assert_eq!(caption_of("ありがとう\nPrompt: 狐"), ("狐".into(), true));
    }

    #[test]
    fn a_streaming_reply_in_a_project_with_images_does_not_panic() {
        let (c, room, _) = setup();
        let mut f = MediaFeed::default();
        let img = msg(c, room, Author::System, 5, vec![Part::Attachment { attachment: att("a.png", 1) }], MessageStatus::Complete);
        assert!(f.observe(&Event::MessageCreated(img)));
        let m = msg(c, room, Author::System, 10, vec![], MessageStatus::Streaming);
        f.observe(&Event::MessageCreated(m.clone()));
        assert!(!f.observe(&Event::MessageDelta { id: m.id, category: c, room, delta: PartDelta::Text { index: 0, text: "Here — the fox".into() } }));
    }
}
