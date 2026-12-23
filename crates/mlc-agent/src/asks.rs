//! What a chat agent was asked and what became of it (docs/specs/skills.md section 11). A file goes to the model with
//! the request it came with and is a note after that turn ([`crate::compaction::stub_old_media`]). Some things need more
//! than that, and are decided here for every way a turn can end or be cut, live and after a restart:
//!
//! * A request that was not finished (paused by a limit, a dropped connection, stopped, failed, cut by a restart)
//!   brings its own files again when it goes on ([`Asks::files_again`], [`Asks::chain`]).
//! * A request that a hold refused before the model saw it waits behind the one the hold stopped, and both are done
//!   when it ends ([`Asks::set_back`]). A model that only makes images does them one after the other, each with an
//!   answer (a message) of its own ([`Asks::go_on`]): whoever asked gets what was made for it, and one that fails takes
//!   no other with it.
//! * A request that nobody waits for any more (its message was deleted, or whoever asked was told that it is not done)
//!   is not gone on with ([`Asks::forget_gone`]).
//! * A model that only makes images gets the picture that a request without one is about ([`Asks::pictures_for`]).
//!
//! The list is stored through `AgentEnv::save_requests` when a turn begins and ends, so it survives a crash; without a
//! stored one it is read from the room ([`Asks::from_room`]). The messages that wait behind a running turn are stored
//! while they wait ([`waiting`]): a stop writes them into the list, and after a crash they are read from there, so that
//! the agent goes on with them too.

use crate::actor::{Core, UserInput};
use crate::env::AgentCtx;
use mlc_protocol::media::{input_kind, InputKind};
use mlc_protocol::tuning::version_in;
use mlc_protocol::usage::is_continue_notice;
use mlc_protocol::{mention, Attachment, Author, Message, MessageId, MessageStatus, Part};
use serde::{Deserialize, Serialize};

/// Requests remembered, besides those that wait; older ones are long answered.
const KEEP: usize = 40;

pub(crate) fn is_image(a: &Attachment) -> bool { input_kind(&a.mime, &a.name) == InputKind::Image }

/// A picture the agent sent, and the message it is in.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Made {
    reply: MessageId,
    file: Attachment,
}

/// One request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Ask {
    message: Option<MessageId>,
    author: Author,
    /// Its words as the turn had them; empty once it is finished.
    pub text: String,
    pub files: Vec<Attachment>,
    made: Vec<Made>,
    /// Version `k` of `n` of a request to an image agent.
    version: Option<(u8, u8)>,
    /// A turn took it.
    started: bool,
    /// The agent was stopped before a turn took it, or a hold refused that turn, and it was not finished since.
    dropped: bool,
    /// It is `dropped` for a hold: it goes on with what the hold cut, or not at all ([`Asks::hold_over`]).
    #[serde(default)]
    held: bool,
    /// The agent goes on with it: now, or right after the ones before it. A crash between two of them shows here alone.
    #[serde(default)]
    going: bool,
    done: bool,
    /// The model would not have it.
    #[serde(default)]
    refused: bool,
    /// Its turn ran in this process: what is not a file for the model itself is still in the conversation.
    #[serde(skip)]
    live: bool,
}

impl Ask {
    fn new(message: Option<MessageId>, author: Author, text: String, files: Vec<Attachment>) -> Ask {
        let version = version_in(&text);
        Ask { message, author, text, files, made: vec![], version, started: false, dropped: false, held: false, going: false, done: false, refused: false, live: false }
    }
    /// An input that no turn has taken. None for a "go on" of the system: it asks for nothing itself.
    pub fn untaken(input: &UserInput, ctx: &AgentCtx) -> Option<Ask> {
        if input.author == Author::System && is_continue_notice(&input.text) {
            return None;
        }
        let mut a = Ask::new(input.message, input.author, input.turn_text(ctx.agent, ctx.room), input.attachments.clone());
        a.dropped = true;
        Some(a)
    }
    pub fn has_picture(&self) -> bool { self.files.iter().any(is_image) }
    fn finish(&mut self) {
        self.done = true;
        (self.dropped, self.going) = (false, false);
        self.text.clear();
        // Kept while no picture was made of it: it is still the one being worked on.
        if self.made.is_empty() { self.files.retain(is_image) } else { self.files.clear() }
    }
}

/// Where the pictures of [`Asks::pictures_for`] come from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Source {
    /// The model made them: the newest answer in the room, or (`mine`) the newest one for the agent that asks.
    Made { mine: bool },
    /// The person's own reference, of which no picture was made yet.
    Reference,
}

/// Pictures a request is about, in order, each with its number and how many there were.
#[derive(Debug)]
pub(crate) struct Pictures {
    pub source: Source,
    pub files: Vec<(Attachment, usize, usize)>,
}

/// The requests, oldest first.
#[derive(Debug, Default)]
pub(crate) struct Asks {
    pub list: Vec<Ask>,
    /// Those the running turn is for. A model that only makes images is asked for the first one; the others follow.
    pub now: Vec<usize>,
    /// Those that were cut together with `now` and have had their answer.
    through: Vec<usize>,
    /// The model only makes images: a request that has its picture is finished, however the turn ended.
    pub images_only: bool,
    /// The model has tools: it can open a file again itself.
    pub reopens: bool,
}

impl Asks {
    fn finished(&self, i: usize) -> bool { self.list[i].done || (self.images_only && !self.list[i].made.is_empty()) }

    /// The request before `i` by the same author.
    fn previous(&self, i: usize) -> Option<usize> { (0..i).rev().find(|&j| self.list[j].author == self.list[i].author) }

    fn push(&mut self, a: Ask) -> usize {
        // Handed over again: it is one request.
        self.list.retain(|b| b.message.is_none() || b.message != a.message || !b.made.is_empty());
        let mut old = (self.list.iter().filter(|a| !a.dropped).count() + 1).saturating_sub(KEEP);
        self.list.retain(|a| {
            let keep = a.dropped || old == 0;
            old -= usize::from(!keep);
            keep
        });
        self.list.push(a);
        self.list.len() - 1
    }

    /// A turn begins on `input`, whose words are `text`. `true`: the system tells the agent to go on with what was cut.
    pub fn begin(&mut self, input: &UserInput, text: String) -> bool {
        let goes_on = input.author == Author::System && is_continue_notice(&input.text);
        self.through.clear();
        if goes_on {
            self.now = self.cut_short();
        } else {
            self.list.iter_mut().for_each(|a| a.going = false);
            let mut a = Ask::new(input.message, input.author, text, input.attachments.clone());
            (a.live, a.started) = (true, true);
            self.now = vec![self.push(a)];
        }
        for &i in &self.now {
            let a = &mut self.list[i];
            a.going = goes_on;
            // It waits until it is finished: the turn may be cut again before it comes to it.
            a.dropped |= !a.started;
        }
        self.go_on();
        goes_on
    }

    /// A model that only makes images begins with the first of [`Asks::now`].
    pub fn go_on(&mut self) {
        if let Some(&i) = self.now.first().filter(|_| self.images_only) {
            self.list[i].started = true;
        }
    }

    /// The message of the request the running turn answers, when it is one alone.
    pub fn answering(&self) -> Option<MessageId> { self.now.first().filter(|_| self.images_only).and_then(|&i| self.list[i].message) }

    /// What the agent goes on with, oldest first: what it was going on with when it was cut, else the last request a
    /// turn took, when it was not finished; and those that waited when the agent was stopped.
    fn cut_short(&self) -> Vec<usize> {
        let going = |i: usize| self.list[i].going && !self.finished(i);
        let last = if (0..self.list.len()).any(going) { None } else { self.list.iter().rposition(|a| a.started).filter(|&i| !self.finished(i)) };
        let mut now: Vec<usize> = (0..self.list.len()).filter(|&i| Some(i) == last || going(i) || (self.list[i].dropped && !self.finished(i))).collect();
        if now.is_empty() {
            // Read from the room: nothing says that a turn took the last one.
            now.extend(self.list.len().checked_sub(1).filter(|&i| !self.list[i].started && !self.finished(i)));
        }
        now
    }

    /// A hold ended the turn before the model was asked: its request waits behind the one the hold cut, as if no turn
    /// had taken it.
    pub fn set_back(&mut self) {
        for i in std::mem::take(&mut self.now) {
            let a = &mut self.list[i];
            (a.started, a.dropped, a.held) = (false, true, true);
        }
    }

    /// A new request reached the model, so no hold is left. What one had set back was not gone on with (the owner ended
    /// the hold without it): it stays unfinished like a request that was stopped, for its author to come back to.
    pub fn hold_over(&mut self) {
        for a in self.list.iter_mut().filter(|a| a.held && !a.done) {
            (a.started, a.dropped, a.held) = (true, false, false);
        }
    }

    /// The turn was cut in these requests (a hold, a stop): what else waited goes on with them, or not at all.
    pub fn cut(&mut self) {
        for i in std::mem::take(&mut self.now).into_iter().chain(std::mem::take(&mut self.through)) {
            let a = &mut self.list[i];
            (a.held, a.going) = (a.dropped, false);
        }
    }

    /// The turn of request `i` failed: whoever asked says whether it is tried again.
    pub fn failed(&mut self, i: usize) {
        let a = &mut self.list[i];
        (a.started, a.dropped, a.held, a.going) = (true, false, false, false);
    }

    /// An input no turn took: the agent is being stopped.
    pub fn dropped(&mut self, input: &UserInput, ctx: &AgentCtx) {
        if let Some(a) = Ask::untaken(input, ctx) {
            self.push(a);
        }
    }

    /// What waited when mlcd was gone without a stop. One a turn has taken since it was written down is known already,
    /// and one that is handed over again gets a turn of its own (`own_turn`).
    fn crashed_with(&mut self, waiting: Vec<Ask>, own_turn: &[MessageId]) {
        for a in waiting {
            let taken = |b: &Ask| b.message == a.message && (b.started || b.dropped || b.done);
            if a.message.is_some_and(|m| !own_turn.contains(&m)) && !self.list.iter().any(taken) {
                self.push(a);
            }
        }
    }

    /// Request `i` and, before it, the unfinished ones it goes on with (oldest first): its author's own, and for a
    /// person also the one right before it, whoever asked (they see the room). Not those it was cut together with: each
    /// of them has its own answer.
    pub fn chain(&self, i: usize) -> Vec<usize> {
        let author = self.list[i].author;
        let mut out = vec![i];
        if author == Author::System {
            return out;
        }
        for j in (0..i).rev() {
            let own = self.list[j].author == author;
            let next = author == Author::Human && out.last() == Some(&(j + 1));
            // One that is only known from the room may never have reached the agent.
            if (!own && !next) || !(self.list[j].started || self.list[j].dropped) || self.now.contains(&j) || self.through.contains(&j) {
                continue;
            }
            if self.finished(j) {
                if own { break } else { continue }
            }
            out.push(j);
        }
        out.reverse();
        out
    }

    /// The files of earlier turns that go with this one again, newest request first. `goes_on`: the running requests
    /// are unfinished ones, so theirs too. `native`: the model reads this file itself. `known`: these words are still
    /// in the conversation (then so is the text of the files the model does not read itself).
    pub fn files_again(&self, goes_on: bool, native: impl Fn(&Attachment) -> bool, known: impl Fn(&str) -> bool) -> Vec<Attachment> {
        let mut out: Vec<Attachment> = vec![];
        for &i in &self.now {
            for j in self.chain(i).into_iter().rev().filter(|&j| j != i || goes_on) {
                let a = &self.list[j];
                let there = a.live && known(&a.text);
                for f in a.files.iter().filter(|f| native(f) || !there) {
                    if !out.iter().any(|o| o.id == f.id) {
                        out.push(f.clone());
                    }
                }
            }
        }
        out
    }

    /// The words of the requests that [`Asks::files_again`] brings the files of, oldest first, where the conversation
    /// does not have them any more.
    pub fn words_again(&self, goes_on: bool, known: impl Fn(&str) -> bool) -> Vec<&str> {
        let mut out: Vec<&str> = vec![];
        for &i in &self.now {
            for j in self.chain(i).into_iter().filter(|&j| j != i || goes_on) {
                let text = self.list[j].text.trim();
                if !text.is_empty() && !out.contains(&text) && !known(text) {
                    out.push(text);
                }
            }
        }
        out
    }

    /// Something of request `j` is not in the conversation: its words, or a file (`native` and `known` as in
    /// [`Asks::files_again`]).
    pub fn lost(&self, j: usize, native: impl Fn(&Attachment) -> bool, known: impl Fn(&str) -> bool) -> bool {
        let a = &self.list[j];
        let there = known(&a.text);
        (!there && !a.text.trim().is_empty()) || a.files.iter().any(|f| native(f) || !(a.live && there))
    }

    /// The pictures request `i`, which brings none, is about: all of the newest answer that has one, or the author's
    /// own last reference when that is newer.
    pub fn pictures_for(&self, i: usize) -> Option<Pictures> {
        // The versions of one request all start from the same picture.
        let mut end = i;
        while let Some(j) = self.version_before(end) {
            end = j;
        }
        let author = self.list[i].author;
        let own = |j: usize| self.list[j].author == author;
        let made = |j: usize| !self.list[j].made.is_empty();
        // A person means the newest picture in the room; an agent knows the ones it was given.
        let mine = matches!(author, Author::Agent(_)) && (0..end).any(|j| own(j) && made(j));
        for j in (0..end).rev() {
            if made(j) && (own(j) || !mine) {
                return Some(Pictures { source: Source::Made { mine: mine && self.newest_made(end) != Some(j) }, files: self.answer(j) });
            }
            if own(j) && self.list[j].has_picture() {
                let files: Vec<Attachment> = self.list[j].files.iter().filter(|f| is_image(f)).cloned().collect();
                let n = files.len();
                return Some(Pictures { source: Source::Reference, files: files.into_iter().enumerate().map(|(k, f)| (f, k + 1, n)).collect() });
            }
        }
        None
    }

    fn newest_made(&self, end: usize) -> Option<usize> { (0..end).rev().find(|&j| !self.list[j].made.is_empty()) }

    /// The version before `i` of the same request.
    fn version_before(&self, i: usize) -> Option<usize> {
        let (k, n) = self.list[i].version?;
        self.previous(i).filter(|&j| k > 1 && self.list[j].version == Some((k - 1, n)))
    }

    /// The pictures of the answer to `j`, with those of the versions before it.
    fn answer(&self, j: usize) -> Vec<(Attachment, usize, usize)> {
        let mut all = vec![j];
        while let Some(p) = self.version_before(all[0]) {
            all.insert(0, p);
        }
        let one_each = all.iter().all(|&a| self.list[a].made.len() <= 1);
        if let (true, Some((_, n))) = (one_each, self.list[j].version) {
            return all.iter().flat_map(|&a| self.list[a].made.iter().map(move |m| (a, m))).map(|(a, m)| (m.file.clone(), self.list[a].version.map_or(1, |v| v.0 as usize), n as usize)).collect();
        }
        let files: Vec<&Made> = all.iter().flat_map(|&a| &self.list[a].made).collect();
        files.iter().enumerate().map(|(k, m)| (m.file.clone(), k + 1, files.len())).collect()
    }

    /// The turn is through with request `i`: the pictures of its answer, and whether it is finished. What it went on
    /// with, and what its author asked before, is over too.
    pub fn end(&mut self, i: usize, reply: MessageId, pictures: Vec<Attachment>, done: bool) {
        self.now.retain(|&n| n != i);
        let mut over = if done { self.chain(i) } else { vec![] };
        self.through.push(i);
        self.list[i].going = false;
        self.list[i].made.extend(pictures.into_iter().map(|file| Made { reply, file }));
        if done {
            over.extend((0..i).filter(|&j| self.list[j].author == self.list[i].author && !self.now.contains(&j)));
        }
        for j in over {
            self.list[j].finish();
        }
    }

    /// The model refused request `i` itself (not for a limit or an account). Its words may be why, but so may a file
    /// that went along again, and that must not make every later message fail: a model that can open a file itself
    /// gets no file again after this, another one not after the second refusal in a row.
    pub fn refused(&mut self, i: usize) {
        self.list[i].refused = true;
        if self.reopens || i.checked_sub(1).is_some_and(|j| self.list[j].refused) {
            for a in &mut self.list[..=i] {
                a.files.clear();
                a.made.clear();
            }
        }
    }

    /// Forget the requests and pictures whose message the owner deleted, and the requests that were taken back. An
    /// answered request stays, for the pictures made of it, but without its own files.
    pub async fn forget_gone(&mut self, core: &Core, ctx: &AgentCtx) {
        let mut at = vec![None; self.list.len()];
        for (i, mut a) in std::mem::take(&mut self.list).into_iter().enumerate() {
            if let Some(m) = a.message.filter(|_| !a.done || !a.files.is_empty()) {
                let deleted = core.env.message_deleted(ctx, m).await;
                if !a.done && (deleted || (a.made.is_empty() && core.env.request_withdrawn(ctx, m).await)) {
                    continue;
                }
                if deleted {
                    a.files.clear();
                }
            }
            for m in std::mem::take(&mut a.made) {
                if !core.env.message_deleted(ctx, m.reply).await {
                    a.made.push(m);
                }
            }
            at[i] = Some(self.list.len());
            self.list.push(a);
        }
        for these in [&mut self.now, &mut self.through] {
            *these = these.iter().filter_map(|&i| at[i]).collect();
        }
    }

    pub fn stored(&self) -> String { serde_json::to_string(&self.list).unwrap_or_default() }

    /// What the messages of a room say, for a conversation from before the list was stored. An answer is for the
    /// oldest request that came since the last answer, else for the newest one that has none.
    fn from_room(msgs: &[&Message], ctx: &AgentCtx, notices: &[MessageId]) -> Asks {
        let mut s = Asks::default();
        let mut since = 0;
        for m in msgs {
            let files: Vec<Attachment> = files_of(&m.parts).cloned().collect();
            if m.author != Author::Agent(ctx.agent) {
                let text = m.text();
                let theirs = match m.author {
                    Author::System if !notices.contains(&m.id) => continue,
                    Author::System if is_continue_notice(&text) => {
                        s.now = s.cut_short();
                        continue;
                    }
                    Author::System => format!("[System notice]\n{text}"),
                    // Written here to somebody else.
                    _ if !mention::parse(&text).names().is_empty() && !mention::parse(&text).names().iter().any(|n| mention::matches(&ctx.name, n)) => continue,
                    Author::Human => text,
                    Author::Agent(id) => format!("[Message from agent {id}]\n{text}"),
                };
                s.push(Ask::new(Some(m.id), m.author, theirs, files));
                continue;
            }
            let done = m.status == MessageStatus::Complete && !crate::limits::cut_off(&m.text());
            let open = |j: &usize| !s.list[*j].started;
            let i = match s.now.last().copied() {
                Some(i) => Some(i),
                None => (since.min(s.list.len())..s.list.len()).find(open).or_else(|| (0..s.list.len()).rev().find(open)),
            };
            let pictures: Vec<Attachment> = files.into_iter().filter(is_image).collect();
            let i = match i {
                Some(i) => i,
                // An answer to something further back.
                None if !pictures.is_empty() => s.push(Ask::new(None, Author::System, String::new(), vec![])),
                None => continue,
            };
            for n in std::mem::take(&mut s.now).into_iter().chain([i]) {
                s.list[n].started = true;
                if done && n != i {
                    s.list[n].finish();
                }
            }
            s.end(i, m.id, pictures, done);
            s.through.clear();
            since = s.list.len();
        }
        s.now.clear();
        s
    }
}

/// `stored` (what `AgentEnv::save_requests` was given) without the requests `withdrawn`: is there something an agent
/// that makes media would go on with, if it were told to? One that cannot be read may hold anything.
pub fn has_unfinished(stored: &str, withdrawn: &[MessageId]) -> bool {
    let Ok(mut list) = serde_json::from_str::<Vec<Ask>>(stored) else { return true };
    list.retain(|a| a.message.is_none_or(|m| !withdrawn.contains(&m)));
    !Asks { list, images_only: true, ..Default::default() }.cut_short().is_empty()
}

/// The process that wrote `stored` ended while the agent went on with requests that were cut together, perhaps between
/// the answer to one and the beginning of the next.
pub fn was_going_on(stored: &str) -> bool {
    serde_json::from_str::<Vec<Ask>>(stored).is_ok_and(|list| list.iter().any(|a| a.going && !a.done && a.made.is_empty()))
}

pub(crate) fn files_of(parts: &[Part]) -> impl Iterator<Item = &Attachment> {
    parts.iter().flat_map(Part::files)
}

/// The requests as they were stored, else as `room` tells them (the messages the conversation is built from).
/// `waiting`: what the process before left waiting ([`waiting`]). `own_turn`: messages that get a turn of their own.
pub(crate) async fn load(core: &Core, ctx: &AgentCtx, room: &[Message], waiting: Option<String>, own_turn: &[MessageId]) -> Asks {
    let read = |what: &str, stored: String| match serde_json::from_str::<Vec<Ask>>(&stored) {
        Ok(list) => Some(list),
        Err(e) => {
            tracing::warn!("agent {}: {what} could not be read: {e}", ctx.agent);
            None
        }
    };
    let mut asks = match core.env.load_requests(ctx).await.and_then(|s| read("what it was asked", s)) {
        Some(list) => Asks { list, ..Default::default() },
        None => {
            let msgs: Vec<&Message> = room.iter().filter(|m| !own_turn.contains(&m.id)).collect();
            Asks::from_room(&msgs, ctx, &core.env.notices_taken(ctx).await)
        }
    };
    if let Some(waiting) = waiting.and_then(|s| read("what waited for it", s)) {
        asks.crashed_with(waiting, own_turn);
    }
    asks
}

/// The inputs that wait, as they are stored: the one of the running turn too, which may not have written down yet that
/// it took it.
pub(crate) fn waiting<'a>(running: Option<&'a Ask>, queue: impl Iterator<Item = &'a UserInput>, ctx: &AgentCtx) -> Option<String> {
    let behind: Vec<Ask> = queue.filter_map(|i| Ask::untaken(i, ctx)).filter(|a| a.message.is_some()).collect();
    if behind.is_empty() {
        return None;
    }
    let all: Vec<&Ask> = running.filter(|a| a.message.is_some()).into_iter().chain(&behind).collect();
    serde_json::to_string(&all).ok()
}
