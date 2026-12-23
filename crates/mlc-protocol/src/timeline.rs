//! The order of a room, and running turns that stay its newest entry (docs/specs/live-turn.md).
//!
//! A turn is **one** message with one id. While it runs, other messages land in the same room. What the turn had shown
//! by then stays where it is; what it does next is drawn below the newcomer. The message records this as [`Cut`]s; it is
//! never split. Everything here is pure and shared by mlcd, the app, the CLI, the agents' `read_channel` and the mock:
//!
//! * [`Pos`] / [`Place`] / [`Cut`]: where a message stands in its room and where it was interrupted. Only the daemon (or
//!   the mock) writes them; they travel on [`Message::place`] and as `Event::MessageCut`.
//! * [`sink`], [`sink_below`]: what the daemon does to the running turns when a message lands or another turn ends.
//! * [`project`]: messages → [`Segment`]s in the order they are drawn. The only place that decides what is shown where.
//! * [`RoomPage`]: a page of history together with the turns that reach into it.
//! * [`settle`]: where a text in progress may be divided.
//!
//! Invariants (tested in `tests/timeline.rs`): every part, and every byte of a text, is drawn exactly once; what was shown
//! stays in the order it was shown in (only work that is still open goes on to the next segment); the result depends on the
//! messages alone, never on the order in which they or their cuts arrived; running turns stand below everything that is
//! finished and never change places.

mod settle;

pub use settle::{settle, settle_all};

use crate::Millis;
use crate::ids::{DecisionId, MessageId};
use crate::model::{Author, Message, MessageStatus, Part, PermissionResolution};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

// ───────────────────────────── where things stand ─────────────────────────────

/// A position in a room. Messages stand at `(seq, 0)`, where `seq` is the store's insertion order; the later segments of a
/// turn stand behind the message `seq` at `(seq, 1)`, `(seq, 2)`, … No clock is involved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Pos {
    pub seq: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub n: u32,
}

fn is_zero(n: &u32) -> bool { *n == 0 }

/// A turn was interrupted: it goes on at `at`. What it had shown by then stays in the segment before.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    pub at: Pos,
    /// When (shown beside the segment; never used for order).
    pub ms: Millis,
    /// Parts before this one stay, except `open`; parts after it go on below.
    pub part: usize,
    /// Bytes of the text `parts[part]` that were written. It is divided at [`settle`]`(text, offset)`; 0: all of it goes on.
    #[serde(default, skip_serializing_if = "is_start")]
    pub offset: usize,
    /// Parts before `part` that were still open (a running tool, a question without an answer): they go on too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<usize>,
}

fn is_start(n: &usize) -> bool { *n == 0 }

/// Where a message stands in its room, and where its turn was cut. Set by the store when the message is inserted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// The store's insertion order (starts at 1, never reused). 0: unknown, i.e. never stored, or from an older mlcd.
    #[serde(default)]
    pub seq: u64,
    /// Oldest first; `at` ascends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cuts: Vec<Cut>,
}

impl Place {
    pub fn is_unset(&self) -> bool { self.seq == 0 && self.cuts.is_empty() }

    /// Where the turn's newest segment stands.
    pub fn last(&self) -> Pos { self.cuts.last().map_or(Pos { seq: self.seq, n: 0 }, |c| c.at) }

    /// Take what `other` (another copy of the same message) knows better: a turn only ever moves down.
    pub fn merge(&mut self, other: &Place) {
        if self.seq == 0 {
            self.seq = other.seq;
        }
        if other.last() > self.last() {
            self.cuts.clone_from(&other.cuts);
        }
    }

    /// `Event::MessageCut`: the first `keep` cuts stay, `cut` follows them (it is new, or replaces the last one).
    pub fn apply_cut(&mut self, keep: usize, cut: &Cut) {
        self.cuts.truncate(keep);
        self.cuts.push(cut.clone());
    }
}

/// A turn moved down (`Event::MessageCut` without its room): see [`Place::apply_cut`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moved {
    pub id: MessageId,
    pub keep: usize,
    pub cut: Cut,
}

/// The index at which `m` belongs in `messages` (which are in order). By `seq`; a message without one (an older mlcd, or an
/// answer that was faster than its event) goes by its time, as clients always did.
pub fn slot(messages: &[Message], m: &Message) -> usize {
    let after = |x: &Message| match (x.place.seq, m.place.seq) {
        (_, 0) => x.created_ms <= m.created_ms,
        (0, _) => false,
        (x, m) => x < m,
    };
    messages.iter().rposition(after).map_or(0, |i| i + 1)
}

// ───────────────────────────── what a part shows ─────────────────────────────

/// Call id → index of its `ToolResult`, for one message.
fn results(parts: &[Part]) -> HashMap<&str, usize> {
    parts.iter().enumerate().filter_map(|(i, p)| if let Part::ToolResult { call_id, .. } = p { Some((call_id.as_str(), i)) } else { None }).collect()
}

/// What the parts of one message draw.
struct Looks<'a> {
    parts: &'a [Part],
    calls: HashSet<&'a str>,
}

impl<'a> Looks<'a> {
    fn of(parts: &'a [Part]) -> Self {
        let calls = parts.iter().filter_map(|p| if let Part::ToolCall { call_id, .. } = p { Some(call_id.as_str()) } else { None }).collect();
        Self { parts, calls }
    }

    /// Whether it draws anything once it is history. (A result is drawn with its call.)
    fn shows(&self, s: &Slice) -> bool {
        match &self.parts[s.part] {
            Part::Text { text } => !s.text(text).trim().is_empty(),
            Part::Reasoning { text } => !text.trim().is_empty(),
            Part::ToolResult { call_id, .. } => !self.calls.contains(call_id.as_str()),
            _ => true,
        }
    }

    /// Whether it is worth a block of its own. Thinking is dropped when the turn ends; context chips and the token count
    /// only accompany something.
    fn matters(&self, s: &Slice) -> bool {
        !matches!(self.parts[s.part], Part::Reasoning { .. } | Part::ContextInjected { .. } | Part::Usage { .. }) && self.shows(s)
    }
}

// ───────────────────────────── cutting ─────────────────────────────

/// What Claude Code puts before the names of the tools Malachite serves it.
const OWN_TOOLS: &str = "mcp__malachite__";

/// The call of a Malachite tool that posted a message ([`sink_below`]).
#[derive(Clone, Copy, Debug)]
pub struct Call<'a> {
    /// Without Claude Code's prefix.
    pub name: &'a str,
    pub input: &'a serde_json::Value,
}

/// Which of the `open` parts of a turn is the call that posted a message of the same agent. Without `call`, the first one
/// that can: the calls of one answer run one after the other.
fn poster(parts: &[Part], open: &[usize], call: Option<Call>) -> Option<usize> {
    let calls = || {
        open.iter().enumerate().filter_map(|(i, &p)| match &parts[p] {
            Part::ToolCall { name, input, .. } => Some((i, name.as_str(), input)),
            _ => None,
        })
    };
    let Some(call) = call else {
        return calls().find(|(_, name, _)| name.starts_with(OWN_TOOLS) || *name == "post_message").map(|(i, ..)| i);
    };
    let named = |name: &str| name.strip_prefix(OWN_TOOLS).unwrap_or(name) == call.name;
    calls().find(|(_, name, input)| named(name) && *input == call.input).or_else(|| calls().find(|(_, name, _)| named(name))).map(|(i, ..)| i)
}

impl Message {
    /// Where the turn's newest segment stands (the message itself when it was never cut).
    pub fn live_pos(&self) -> Pos { self.place.last() }

    /// The turn goes on at `at`: record what it had shown until now, or, when that is nothing new, only move the newest
    /// segment. `pending`: whether a card still waits for its answer. `own_post`: the newcomer is by this very agent, so the
    /// tool call that posted it is as good as done and stays with the text above it.
    ///
    /// `at` must be below [`Message::live_pos`]. Use [`sink`], which finds it and keeps running turns in order.
    pub fn interrupt(&mut self, at: Pos, ms: Millis, own_post: bool, pending: &dyn Fn(DecisionId) -> bool) -> Moved {
        self.interrupt_for(at, ms, own_post.then_some(None), pending)
    }

    /// [`Message::interrupt`] with the call that posted the newcomer, where it is known.
    fn interrupt_for(&mut self, at: Pos, ms: Millis, own_post: Option<Option<Call>>, pending: &dyn Fn(DecisionId) -> bool) -> Moved {
        let parts = &self.parts;
        let (part, offset) = match parts.last() {
            Some(Part::Text { text }) if !text.trim().is_empty() => (parts.len() - 1, text.len()),
            Some(Part::Text { .. } | Part::Reasoning { .. }) => (parts.len() - 1, 0),
            _ => (parts.len(), 0),
        };
        let answered = results(parts);
        let is_open = |p: usize| match &parts[p] {
            Part::ToolCall { call_id, .. } => !answered.contains_key(call_id.as_str()),
            Part::Permission { request } => request.resolution == PermissionResolution::Pending,
            Part::Decision { decision, .. } => pending(*decision),
            _ => false,
        };
        let live = split(self).pop().unwrap_or_default();
        let shown = || live.iter().filter(|s| s.part < part || offset > 0);
        let mut open: Vec<usize> = shown().map(|s| s.part).filter(|&p| is_open(p)).collect();
        if let Some(call) = own_post
            && let Some(i) = poster(parts, &open, call)
        {
            open.remove(i);
        }
        let looks = Looks::of(parts);
        let new = shown().any(|s| !open.contains(&s.part) && looks.matters(s));
        if new {
            self.place.cuts.push(Cut { at, ms, part, offset, open });
        } else if let Some(last) = self.place.cuts.last_mut() {
            (last.at, last.ms) = (at, ms);
        } else {
            // Nothing worth keeping above: the whole turn stands below from now on.
            self.place.cuts.push(Cut { at, ms, part: 0, offset: 0, open: Vec::new() });
        }
        let keep = self.place.cuts.len() - 1;
        Moved { id: self.id, keep, cut: self.place.cuts[keep].clone() }
    }

    /// Keep only some parts; the cuts follow.
    pub fn retain_parts(&mut self, mut keep: impl FnMut(&Part) -> bool) {
        let kept: Vec<bool> = self.parts.iter().map(&mut keep).collect();
        if kept.iter().all(|k| *k) {
            return;
        }
        let mut now = Vec::with_capacity(kept.len() + 1); // old index → new index
        let mut n = 0;
        for k in &kept {
            now.push(n);
            n += usize::from(*k);
        }
        let index = |p: usize| now.get(p).copied().unwrap_or(n + (p - kept.len().min(p)));
        for c in &mut self.place.cuts {
            if kept.get(c.part) == Some(&false) {
                c.offset = 0;
            }
            c.part = index(c.part);
            c.open.retain(|&p| kept.get(p).copied().unwrap_or(true));
            c.open.iter_mut().for_each(|p| *p = index(*p));
        }
        let mut kept = kept.into_iter();
        self.parts.retain(|_| kept.next().unwrap_or(true));
    }

    /// Reasoning is never kept past the end of a turn. Returns whether there was any.
    pub fn drop_reasoning(&mut self) -> bool {
        let any = self.parts.iter().any(|p| matches!(p, Part::Reasoning { .. }));
        if any {
            self.retain_parts(|p| !matches!(p, Part::Reasoning { .. }));
        }
        any
    }
}

/// Move every running turn that stands above `below` under it, in the order they stand. The daemon calls it
///
/// * when a message was inserted: `below` = its [`Message::live_pos`], `by` = its author, and
/// * when a turn ended: `below` = the ended message's `live_pos`, `by` = `None`,
///
/// with the messages of that room that are still streaming (`below`'s own message left out). So running turns always stand
/// below everything that is finished, and never change places among themselves. Returns what changed, also the turns that
/// only moved to stay behind others: persist those messages, then publish an `Event::MessageCut` each.
pub fn sink(running: &mut [&mut Message], below: Pos, by: Option<Author>, ms: Millis, pending: &dyn Fn(DecisionId) -> bool) -> Vec<Moved> {
    sink_below(running, below, by, None, ms, pending)
}

/// [`sink`] for a message that was posted by a tool call of its author: that call, and no other, stays above it.
pub fn sink_below(running: &mut [&mut Message], below: Pos, by: Option<Author>, call: Option<Call>, ms: Millis, pending: &dyn Fn(DecisionId) -> bool) -> Vec<Moved> {
    let mut n = running.iter().map(|m| m.live_pos()).filter(|p| p.seq == below.seq).map(|p| p.n).fold(below.n, u32::max);
    let mut turns: Vec<&mut Message> = running.iter_mut().map(|m| &mut **m).collect();
    turns.sort_by_key(|m| m.live_pos());
    let above = turns.partition_point(|m| m.live_pos() < below);
    let mut moved = Vec::with_capacity(turns.len());
    if above == 0 {
        return moved;
    }
    for (i, m) in turns.into_iter().enumerate() {
        if i < above {
            n += 1;
            let own = (by == Some(m.author)).then_some(call);
            moved.push(m.interrupt_for(Pos { seq: below.seq, n }, ms, own, pending));
        } else if m.live_pos().seq == below.seq
            && let Some(last) = m.place.cuts.last_mut()
        {
            // It stands below already, but would now be above the ones that just came down: it keeps its place after
            // them. Nothing came between, so its newest segment moves as it is.
            n += 1;
            last.at.n = n;
            let keep = m.place.cuts.len() - 1;
            moved.push(Moved { id: m.id, keep, cut: m.place.cuts[keep].clone() });
        }
    }
    moved
}

// ───────────────────────────── drawing ─────────────────────────────

/// A part, or a stretch of a text part, as one segment draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Slice {
    pub part: usize,
    /// Byte range of a text part. `end: None`: to its end, however much is still written.
    pub start: usize,
    pub end: Option<usize>,
    /// Which piece of the part this is (0 for a part in one piece): `(part, piece)` identifies it for good.
    pub piece: u32,
}

impl Slice {
    pub fn whole(part: usize) -> Self { Self { part, start: 0, end: None, piece: 0 } }

    /// This slice of its part's text.
    pub fn text<'a>(&self, text: &'a str) -> &'a str {
        let end = self.end.unwrap_or(text.len()).min(text.len());
        text.get(self.start.min(end)..end).unwrap_or(text)
    }
}

/// A block of the transcript: consecutive work of one turn. A message that was never cut is one segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    /// Index into the messages given to [`project`].
    pub msg: usize,
    /// How many segments of this message are drawn before it in the whole room. 0: the turn begins here. Above 0 it
    /// continues, also when the beginning is not loaded. Never changes, so `(message id, n)` identifies the segment.
    pub n: u32,
    pub pos: Pos,
    /// When it began: the message's time, or the time of the cut.
    pub ms: Millis,
    /// The turn's newest segment: its state (the busy line, failed, cancelled) is drawn here and nowhere else.
    pub last: bool,
    slices: Slices,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Slices {
    /// All parts, that many.
    All(usize),
    Some(Vec<Slice>),
}

impl Segment {
    /// The parts drawn here, top to bottom. (In a turn that was cut that need not be their order in the message.)
    pub fn slices(&self) -> impl Iterator<Item = Slice> + '_ {
        let (all, some) = match &self.slices {
            Slices::All(n) => (0..*n, &[][..]),
            Slices::Some(v) => (0..0, v.as_slice()),
        };
        all.map(Slice::whole).chain(some.iter().copied())
    }

    /// Whether the turn goes on here from a segment above.
    pub fn continued(&self) -> bool { self.n > 0 }

    /// Whether the turn is running and this is where.
    pub fn live(&self, messages: &[Message]) -> bool { self.last && messages[self.msg].status == MessageStatus::Streaming }

    /// The segment as a message of its own, for views that print text (the CLI, `read_channel`): only its parts, its time,
    /// and the turn's state if it is the last one (else complete). Same id: it is still that message.
    pub fn excerpt(&self, messages: &[Message]) -> Message {
        let m = &messages[self.msg];
        let part = |s: Slice| match &m.parts[s.part] {
            Part::Text { text } => Part::Text { text: s.text(text).trim_end().to_string() },
            p => p.clone(),
        };
        Message {
            id: m.id,
            category: m.category,
            room: m.room,
            author: m.author,
            created_ms: self.ms,
            parts: self.slices().map(part).collect(),
            status: if self.last { m.status.clone() } else { MessageStatus::Complete },
            place: Place { seq: m.place.seq, cuts: Vec::new() },
        }
    }
}

/// The parts of `m` divided at its cuts: `cuts.len() + 1` lists, each part (and each byte of a text) in exactly one.
/// Works for any cuts, also ones that point at parts which have not arrived.
fn split(m: &Message) -> Vec<Vec<Slice>> {
    let cuts = &m.place.cuts;
    let parts = &m.parts;
    if cuts.is_empty() {
        return vec![(0..parts.len()).map(Slice::whole).collect()];
    }
    // Where each cut divides the parts: (part, byte). (p + 1, 0) when the text of p has not come to a break yet.
    let mut edges: Vec<(usize, usize)> = Vec::with_capacity(cuts.len());
    let mut k = 0;
    while k < cuts.len() {
        let p = cuts[k].part;
        let same = cuts[k..].iter().take_while(|c| c.part == p).count();
        let group = &cuts[k..k + same];
        k += same;
        match parts.get(p) {
            Some(Part::Text { text }) => {
                let mut reached: Vec<usize> = group.iter().map(|c| c.offset).collect();
                for i in 1..reached.len() {
                    reached[i] = reached[i].max(reached[i - 1]);
                }
                edges.extend(settle_all(text, &reached).into_iter().map(|b| b.map_or((p + 1, 0), |b| (p, b))));
            }
            _ => edges.extend(group.iter().map(|c| (p + usize::from(c.offset > 0), 0))),
        }
    }
    for i in 1..edges.len() {
        edges[i] = edges[i].max(edges[i - 1]);
    }
    // The segment each part is in: by the edges, then open parts go on with every cut they were open at.
    let mut home = vec![0usize; parts.len()];
    let mut at = 0;
    for (p, home) in home.iter_mut().enumerate() {
        while at < edges.len() && edges[at] <= (p, 0) {
            at += 1;
        }
        *home = at;
    }
    let divided = |p: usize| edges.iter().any(|&(q, b)| q == p && b > 0);
    for (k, c) in cuts.iter().enumerate() {
        for &p in &c.open {
            if home.get(p) == Some(&k) && !divided(p) {
                home[p] = k + 1;
            }
        }
    }
    // A result is drawn with its call, so it lives where the call does, right behind it (it draws nothing itself: between
    // two pieces of a text it would keep them apart).
    let answered = results(parts);
    let mut with: Vec<usize> = (0..parts.len()).collect();
    for (p, part) in parts.iter().enumerate() {
        if let Part::ToolCall { call_id, .. } = part
            && let Some(&r) = answered.get(call_id.as_str())
        {
            (home[r], with[r]) = (home[p], p);
        }
    }
    let mut out = vec![Vec::new(); cuts.len() + 1];
    for (p, &h) in home.iter().enumerate() {
        let (mut seg, mut start, mut piece) = (h, 0, 0);
        for &(_, b) in edges.iter().filter(|&&(q, b)| q == p && b > 0) {
            if b > start {
                out[seg].push(Slice { part: p, start, end: Some(b), piece });
                (start, piece) = (b, piece + 1);
            }
            seg += 1;
        }
        out[seg].push(Slice { part: p, start, end: None, piece });
    }
    out.iter_mut().for_each(|slices| slices.sort_by_key(|s| (with[s.part], s.part)));
    out
}

/// The segments of a room, top to bottom.
///
/// `messages`: what is loaded, in order (see [`slot`]), the turns that reach in from earlier included. `floor`:
/// [`RoomPage::floor`] of the oldest page loaded; what stands before it is not drawn, because messages around it are
/// missing (0: the room is loaded from its beginning).
///
/// Without cuts this is one segment per message in the order given: what clients always drew.
pub fn project(messages: &[Message], floor: u64) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::with_capacity(messages.len() + 8);
    let mut cut = false;
    let mut seen = 0;
    for (msg, m) in messages.iter().enumerate() {
        // A message whose place is not known yet (its event is on the way) is the newest one: right above the running turns.
        let base = Pos { seq: if m.place.seq == 0 { seen } else { m.place.seq }, n: 0 };
        seen = seen.max(base.seq);
        if m.place.cuts.is_empty() {
            if m.place.seq == 0 || base.seq >= floor {
                out.push(Segment { msg, n: 0, pos: base, ms: m.created_ms, last: true, slices: Slices::All(m.parts.len()) });
            }
            continue;
        }
        cut = true;
        let looks = Looks::of(&m.parts);
        let mut segments = split(m);
        let newest = segments.pop().unwrap_or_default();
        let place = |k: usize| if k == 0 { (base, m.created_ms) } else { (m.place.cuts[k - 1].at, m.place.cuts[k - 1].ms) };
        let segment = |n: usize, k: usize, last: bool, slices: Vec<Slice>| {
            let (pos, ms) = place(k);
            Segment { msg, n: n as u32, pos, ms, last, slices: Slices::Some(slices) }
        };
        let mut drawn: Vec<Segment> = Vec::with_capacity(segments.len() + 1);
        for (k, slices) in segments.into_iter().enumerate() {
            if slices.iter().any(|s| looks.shows(s)) {
                drawn.push(segment(drawn.len(), k, false, slices));
            }
        }
        // The newest one always shows a running or broken turn. A turn that ended well with nothing more to say leaves no
        // empty block: what is left (the token count) goes with what it said last.
        let quiet = m.status == MessageStatus::Complete && !newest.iter().any(|s| looks.matters(s));
        match drawn.last_mut() {
            Some(end) if quiet => {
                end.last = true;
                if let Slices::Some(v) = &mut end.slices {
                    join(v, newest);
                }
            }
            _ if !quiet || newest.iter().any(|s| looks.shows(s)) => drawn.push(segment(drawn.len(), m.place.cuts.len(), true, newest)),
            _ => {}
        }
        out.extend(drawn.into_iter().filter(|s| s.pos.seq >= floor));
    }
    if !cut {
        return out;
    }
    out.sort_by_key(|s| s.pos);
    // Nothing is left between two segments of a turn (the message was deleted, or an empty turn went on below): one block.
    let mut joined: Vec<Segment> = Vec::with_capacity(out.len());
    for s in out {
        match joined.last_mut() {
            Some(prev) if prev.msg == s.msg => {
                prev.last = s.last;
                if let (Slices::Some(a), Slices::Some(b)) = (&mut prev.slices, s.slices) {
                    join(a, b);
                }
            }
            _ => joined.push(s),
        }
    }
    joined
}

/// `b` follows `a` directly, as it was shown: work that had moved down to `b` stays below what `a` ends with, also when its
/// part is an earlier one. A divided text is whole again where its pieces meet.
fn join(a: &mut Vec<Slice>, b: Vec<Slice>) {
    a.extend(b);
    a.dedup_by(|next, prev| {
        let one = prev.part == next.part && prev.end == Some(next.start);
        if one {
            prev.end = next.end;
        }
        one
    });
}

// ───────────────────────────── paging ─────────────────────────────

/// A page of a room (`Request::RoomPage`): `messages` as `Request::History` gives them, and the turns that began before
/// the page but have a segment in it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoomPage {
    /// Oldest first.
    pub messages: Vec<Message>,
    /// Turns that began earlier and stand in this page too; on the newest page also every turn still running. Whole
    /// messages, oldest first. A client keeps them with the others (once each); [`project`] draws only what is in range.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reaching_in: Vec<Message>,
    /// There are older messages.
    pub has_more: bool,
}

impl RoomPage {
    /// The first position this page covers: the `floor` for [`project`] once it is loaded, and the `before` of the page
    /// before it. 0: the page begins with the room.
    pub fn floor(&self) -> u64 { if self.has_more { self.messages.first().map_or(0, |m| m.place.seq) } else { 0 } }

    /// The page as clients keep it: everything in order.
    pub fn into_messages(self) -> Vec<Message> {
        let mut all = self.reaching_in;
        all.extend(self.messages);
        all
    }

    /// The page of a room held in memory (the mock, and the model the store's query is tested against). `all` in order.
    pub fn of(all: &[Message], before: Option<u64>, limit: usize) -> RoomPage {
        let end = before.map_or(all.len(), |b| all.partition_point(|m| m.place.seq < b));
        let start = end.saturating_sub(limit);
        let Some(first) = all[start..end].first().map(|m| m.place.seq) else { return RoomPage::default() };
        let within = |m: &Message| m.place.cuts.iter().any(|c| c.at.seq >= first && before.is_none_or(|b| c.at.seq < b));
        let running = |m: &Message| before.is_none() && m.status == MessageStatus::Streaming;
        RoomPage {
            messages: all[start..end].to_vec(),
            reaching_in: all[..start].iter().filter(|m| within(m) || running(m)).cloned().collect(),
            has_more: start > 0,
        }
    }
}
