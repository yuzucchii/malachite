//! Running turns stay the newest entry of their room (docs/specs/live-turn.md): the projection, first by example, then on
//! thousands of random rooms against the properties the spec promises.

use mlc_protocol::timeline::{Call, Segment, Slice, project, settle, sink_below, slot};
use mlc_protocol::*;
use std::collections::{HashMap, HashSet};

// ───────────────────────────── a daemon in miniature ─────────────────────────────

/// What mlcd does to a room, and what a client makes of the events.
struct Sim {
    category: CategoryId,
    room: Room,
    messages: Vec<Message>,
    seq: u64,
    clock: u64,
    pending: HashSet<DecisionId>,
    client: Vec<Message>,
    /// The tool call that posts what is posted now.
    call: Option<(String, serde_json::Value)>,
}

impl Sim {
    fn new() -> Self {
        Self {
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            messages: vec![],
            seq: 0,
            clock: 1_000,
            pending: HashSet::new(),
            client: vec![],
            call: None,
        }
    }

    /// Over the wire, as a client gets it.
    fn emit(&mut self, ev: Event) {
        let ev: Event = serde_json::from_str(&serde_json::to_string(&ev).unwrap()).unwrap();
        let find = |v: &mut Vec<Message>, id: MessageId| v.iter().position(|m| m.id == id).expect("a known message");
        match ev {
            Event::MessageCreated(m) => {
                let at = slot(&self.client, &m);
                self.client.insert(at, m);
            }
            Event::MessageDelta { id, delta, .. } => {
                let i = find(&mut self.client, id);
                self.client[i].apply(&delta);
            }
            Event::MessageCut { id, keep, cut, .. } => {
                let i = find(&mut self.client, id);
                self.client[i].place.apply_cut(keep, &cut);
            }
            Event::MessageFinished { id, status, .. } => {
                let i = find(&mut self.client, id);
                self.client[i].status = status;
                self.client[i].drop_reasoning();
            }
            Event::MessageDeleted { id, .. } => self.client.retain(|m| m.id != id),
            _ => {}
        }
    }

    fn sink(&mut self, below: &Message, by: Option<Author>) {
        let (id, pos) = (below.id, below.live_pos());
        let pending = self.pending.clone();
        let mut running: Vec<&mut Message> = self.messages.iter_mut().filter(|m| m.status == MessageStatus::Streaming && m.id != id).collect();
        let call = self.call.clone();
        let call = call.as_ref().map(|(name, input)| Call { name, input });
        for moved in sink_below(&mut running, pos, by, call, self.clock, &|d| pending.contains(&d)) {
            self.emit(Event::MessageCut { id: moved.id, category: self.category, room: self.room, keep: moved.keep, cut: moved.cut });
        }
    }

    fn post(&mut self, author: Author, parts: Vec<Part>, status: MessageStatus) -> MessageId {
        self.seq += 1;
        // Clocks run backwards now and then: they must not matter.
        self.clock = if self.seq.is_multiple_of(7) { self.clock - 500 } else { self.clock + 100 };
        let m = Message {
            id: MessageId::new(),
            category: self.category,
            room: self.room,
            author,
            created_ms: self.clock,
            parts,
            status,
            place: Place { seq: self.seq, cuts: vec![] },
        };
        self.messages.push(m.clone());
        self.sink(&m, Some(author));
        self.emit(Event::MessageCreated(m.clone()));
        m.id
    }

    fn say(&mut self, author: Author, text: &str) -> MessageId { self.post(author, vec![Part::Text { text: text.into() }], MessageStatus::Complete) }

    fn start(&mut self, agent: AgentId) -> MessageId { self.post(Author::Agent(agent), vec![], MessageStatus::Streaming) }

    fn ix(&self, id: MessageId) -> usize { self.messages.iter().position(|m| m.id == id).expect("a message") }

    fn get(&self, id: MessageId) -> &Message { &self.messages[self.ix(id)] }

    fn delta(&mut self, id: MessageId, delta: PartDelta) {
        let i = self.ix(id);
        self.messages[i].apply(&delta);
        self.emit(Event::MessageDelta { id, category: self.category, room: self.room, delta });
    }

    fn text(&mut self, id: MessageId, text: &str) {
        let parts = &self.get(id).parts;
        let index = parts.len() - usize::from(matches!(parts.last(), Some(Part::Text { .. })));
        self.delta(id, PartDelta::Text { index, text: text.into() });
    }

    fn think(&mut self, id: MessageId, text: &str) {
        let parts = &self.get(id).parts;
        let index = parts.len() - usize::from(matches!(parts.last(), Some(Part::Reasoning { .. })));
        self.delta(id, PartDelta::Reasoning { index, text: text.into() });
    }

    fn push(&mut self, id: MessageId, part: Part) { self.delta(id, PartDelta::Push { part }) }

    fn call(&mut self, id: MessageId, call_id: &str, name: &str) {
        self.push(id, Part::ToolCall { call_id: call_id.into(), name: name.into(), input: serde_json::json!({}) });
    }

    fn result(&mut self, id: MessageId, call_id: &str) {
        self.push(id, Part::ToolResult { call_id: call_id.into(), output: "ok".into(), is_error: false });
    }

    /// As the agents' writer ends a turn: thinking is blanked in place, then the state follows.
    fn finish(&mut self, id: MessageId, status: MessageStatus) {
        let thinking: Vec<usize> = self.get(id).parts.iter().enumerate().filter(|(_, p)| matches!(p, Part::Reasoning { .. })).map(|(i, _)| i).collect();
        for index in thinking {
            self.delta(id, PartDelta::Replace { index, part: Part::Text { text: String::new() } });
        }
        self.end(id, status);
    }

    /// As a daemon that died finds a turn: its thinking is still in it.
    fn end(&mut self, id: MessageId, status: MessageStatus) {
        let i = self.ix(id);
        self.messages[i].status = status.clone();
        self.messages[i].drop_reasoning();
        self.emit(Event::MessageFinished { id, category: self.category, room: self.room, status });
        let m = self.messages[i].clone();
        self.sink(&m, None);
    }

    fn delete(&mut self, id: MessageId) {
        self.messages.retain(|m| m.id != id);
        self.emit(Event::MessageDeleted { id, category: self.category, room: self.room });
    }

    /// The room as text, one line per segment: `name[+] what it draws [state]`.
    fn drawn(&self, names: &[(&str, Author)]) -> Vec<String> { drawn(&self.messages, 0, names) }
}

fn drawn(messages: &[Message], floor: u64, names: &[(&str, Author)]) -> Vec<String> {
    project(messages, floor)
        .iter()
        .map(|s| {
            let m = &messages[s.msg];
            let name = names.iter().find(|(_, a)| *a == m.author).map_or("?", |(n, _)| n);
            let mut line = format!("{name}{}", if s.continued() { "+" } else { "" });
            for sl in s.slices() {
                match &m.parts[sl.part] {
                    Part::Text { text } if !sl.text(text).trim().is_empty() => line.push_str(&format!(" {}", sl.text(text).trim())),
                    Part::Reasoning { .. } => line.push_str(" (thinking)"),
                    Part::ToolCall { call_id, .. } => {
                        let done = m.parts.iter().any(|p| matches!(p, Part::ToolResult { call_id: c, .. } if c == call_id));
                        line.push_str(&format!(" <{call_id}{}>", if done { " ok" } else { "" }));
                    }
                    Part::Permission { request } => line.push_str(if request.resolution == PermissionResolution::Pending { " <may I?>" } else { " <answered>" }),
                    Part::Decision { .. } => line.push_str(" <card>"),
                    Part::ContextInjected { .. } => line.push_str(" (context)"),
                    Part::Usage { .. } => line.push_str(" (tokens)"),
                    _ => {}
                }
            }
            match (&m.status, s.last) {
                (MessageStatus::Streaming, true) => line.push_str(" ..."),
                (MessageStatus::Failed { .. }, true) => line.push_str(" FAILED"),
                (MessageStatus::Cancelled, true) => line.push_str(" CANCELLED"),
                _ => {}
            }
            line
        })
        .collect()
}

fn usage() -> Part { Part::Usage { input_tokens: 1, output_tokens: 2, cached_tokens: 0 } }

fn permission(agent: AgentId, resolution: PermissionResolution) -> Part {
    Part::Permission {
        request: PermissionRequest {
            id: PermissionId::nil(),
            agent,
            category: CategoryId::nil(),
            subject: PermissionSubject::Network { host: "x.y".into() },
            reason: String::new(),
            signature: String::new(),
            resolution,
            created_ms: 0,
            deadline_ms: None,
            recommended: None,
            decided_by_timeout: false,
        },
    }
}

/// Two agents and the owner.
fn cast() -> (AgentId, AgentId, [(&'static str, Author); 4]) {
    let (a, b) = (AgentId::new(), AgentId::new());
    (a, b, [("a", Author::Agent(a)), ("b", Author::Agent(b)), ("you", Author::Human), ("sys", Author::System)])
}

// ───────────────────────────── by example ─────────────────────────────

/// The owner's request, step by step.
#[test]
fn a_running_turn_goes_on_below_the_message_that_interrupts_it() {
    let (a, b, who) = cast();
    let mut s = Sim::new();
    s.say(Author::Human, "Do it.");
    let t = s.start(a);
    s.text(t, "I read the file. The next st");
    assert_eq!(s.drawn(&who), ["you Do it.", "a I read the file. The next st ..."]);
    s.say(Author::Agent(b), "Hi all.");
    // At once: the old block is history, the turn runs at the bottom.
    assert_eq!(s.drawn(&who), ["you Do it.", "a I read the file. The next st", "b Hi all.", "a+ ..."]);
    s.text(t, "ep is a te");
    assert_eq!(s.drawn(&who), ["you Do it.", "a I read the file. The next step is a te", "b Hi all.", "a+ ..."]);
    s.text(t, "st. It pas");
    assert_eq!(s.drawn(&who), ["you Do it.", "a I read the file. The next step is a test.", "b Hi all.", "a+ It pas ..."]);
    // And again.
    s.say(Author::Human, "Good.");
    s.text(t, "ses. Done.");
    let end = ["you Do it.", "a I read the file. The next step is a test.", "b Hi all.", "a+ It passes.", "you Good.", "a+ Done. ..."];
    assert_eq!(s.drawn(&who), end);
    s.finish(t, MessageStatus::Complete);
    assert_eq!(s.drawn(&who)[..5], end[..5]);
    assert_eq!(s.drawn(&who)[5], "a+ Done.");
    // It is still one message.
    assert_eq!(s.get(t).text(), "I read the file. The next step is a test. It passes. Done.");
    assert_eq!(project(&s.client, 0), project(&s.messages, 0));
}

#[test]
fn a_turn_that_showed_nothing_yet_just_moves_down() {
    let (a, _, who) = cast();
    let mut s = Sim::new();
    let t = s.start(a);
    s.push(t, Part::ContextInjected { summary: "map".into(), tokens: 3 });
    s.think(t, "hmm");
    for i in 0..10 {
        s.say(Author::Human, &format!("{i}"));
    }
    let lines = s.drawn(&who);
    assert_eq!(lines.len(), 11, "{lines:?}");
    assert_eq!(lines[10], "a (context) (thinking) ...", "it begins here: no `continued`");
    assert_eq!(s.get(t).place.cuts.len(), 1, "a burst is one cut");
    // Something real, then a burst: one more cut.
    s.text(t, "Found it. ");
    for i in 0..10 {
        s.say(Author::Human, &format!("{i}"));
    }
    assert_eq!(s.get(t).place.cuts.len(), 2);
    // Thought, then nothing more to say: no hole and no empty block at the end.
    s.think(t, "more");
    assert_eq!(s.drawn(&who).last().unwrap(), "a+ (thinking) ...");
    s.push(t, usage());
    s.finish(t, MessageStatus::Complete);
    let lines = s.drawn(&who);
    assert_eq!(lines.len(), 21, "{lines:?}");
    assert_eq!(lines[10], "a (context) Found it. (tokens)");
    assert_eq!(lines[20], "you 9");
}

#[test]
fn what_is_open_goes_along_and_what_is_done_stays() {
    let (a, _, who) = cast();
    let mut s = Sim::new();
    let t = s.start(a);
    s.text(t, "Look.");
    s.call(t, "c1", "bash");
    s.call(t, "c2", "bash");
    s.call(t, "c3", "bash");
    s.result(t, "c2");
    s.push(t, permission(a, PermissionResolution::Pending));
    s.say(Author::Human, "one");
    assert_eq!(s.drawn(&who), ["a Look. <c2 ok>", "you one", "a+ <c1> <c3> <may I?> ..."]);
    s.result(t, "c1");
    let at = s.get(t).parts.iter().position(|p| matches!(p, Part::Permission { .. })).unwrap();
    s.delta(t, PartDelta::Replace { index: at, part: permission(a, PermissionResolution::Denied { reason: None }) });
    assert_eq!(s.drawn(&who)[2], "a+ <c1 ok> <c3> <answered> ...");
    s.say(Author::Human, "two");
    assert_eq!(s.drawn(&who), ["a Look. <c2 ok>", "you one", "a+ <c1 ok> <answered>", "you two", "a+ <c3> ..."]);
    s.say(Author::Human, "three");
    s.finish(t, MessageStatus::Cancelled);
    assert_eq!(s.drawn(&who), ["a Look. <c2 ok>", "you one", "a+ <c1 ok> <answered>", "you two", "you three", "a+ <c3> CANCELLED"]);
}

#[test]
fn a_card_goes_along_until_it_is_answered() {
    let (a, _, who) = cast();
    let mut s = Sim::new();
    let t = s.start(a);
    let card = DecisionId::new();
    s.pending.insert(card);
    s.text(t, "A plan.");
    s.push(t, Part::Decision { decision: card, class: DecisionClass::Plan, title: "Plan".into() });
    s.say(Author::Human, "hm");
    assert_eq!(s.drawn(&who), ["a A plan.", "you hm", "a+ <card> ..."]);
    s.pending.clear();
    s.say(Author::Human, "yes");
    assert_eq!(s.drawn(&who), ["a A plan.", "you hm", "a+ <card>", "you yes", "a+ ..."]);
}

/// Claude Code's `send_media`: the picture is a message of the agent, posted while the call is open.
#[test]
fn a_post_of_its_own_cuts_too_and_the_call_that_made_it_stays_above() {
    let (a, _, who) = cast();
    let mut s = Sim::new();
    let t = s.start(a);
    s.text(t, "Here.");
    s.call(t, "bash", "Bash");
    s.call(t, "media", "mcp__malachite__send_media");
    s.say(Author::Agent(a), "[picture]");
    s.result(t, "media");
    assert_eq!(s.drawn(&who), ["a Here. <media ok>", "a [picture]", "a+ <bash> ..."]);
    s.result(t, "bash");
    s.push(t, usage());
    s.finish(t, MessageStatus::Complete);
    assert_eq!(s.drawn(&who), ["a Here. <media ok>", "a [picture]", "a+ <bash ok> (tokens)"]);
}

/// Two pictures asked for at once: each stays above when *its* picture is in the chat, and the other one still runs.
#[test]
fn of_two_calls_the_one_that_posted_stays_above() {
    let (a, _, who) = cast();
    let named = |id: &str| Part::ToolCall { call_id: id.into(), name: "mcp__malachite__send_media".into(), input: serde_json::json!({ "path": id }) };
    let room = |posted: Option<&str>| {
        let mut s = Sim::new();
        let t = s.start(a);
        s.text(t, "Here.");
        s.push(t, named("one"));
        s.push(t, named("two"));
        let input = serde_json::json!({ "path": posted });
        s.call = posted.map(|_| ("send_media".to_string(), input));
        s.say(Author::Agent(a), "[picture]");
        s.drawn(&who)
    };
    assert_eq!(room(Some("two")), ["a Here. <two>", "a [picture]", "a+ <one> ..."]);
    assert_eq!(room(Some("one")), ["a Here. <one>", "a [picture]", "a+ <two> ..."]);
    // Nobody said which: calls of one answer run one after the other.
    assert_eq!(room(None), ["a Here. <one>", "a [picture]", "a+ <two> ..."]);
    // A call the turn does not have (yet): neither of them is done.
    let mut s = Sim::new();
    let t = s.start(a);
    s.push(t, named("one"));
    s.call = Some(("convert_media".into(), serde_json::json!({})));
    s.say(Author::Agent(a), "[picture]");
    assert_eq!(s.drawn(&who), ["a [picture]", "a <one> ..."]);
}

#[test]
fn a_failure_is_shown_where_the_turn_stood() {
    let (a, _, who) = cast();
    let mut s = Sim::new();
    let t = s.start(a);
    s.text(t, "Starting.");
    s.say(Author::Human, "ok");
    s.finish(t, MessageStatus::Failed { error: "boom".into() });
    assert_eq!(s.drawn(&who), ["a Starting.", "you ok", "a+ FAILED"]);
}

#[test]
fn several_running_turns_stay_at_the_bottom_in_one_order() {
    let (a, b, who) = cast();
    let mut s = Sim::new();
    let ta = s.start(a);
    s.text(ta, "One.");
    // Another turn begins: it is a newcomer like any other message.
    let tb = s.start(b);
    assert_eq!(s.drawn(&who), ["a One.", "b ...", "a+ ..."]);
    s.text(tb, "Two.");
    s.text(ta, " Three.");
    assert_eq!(s.drawn(&who), ["a One.", "b Two. ...", "a+ Three. ..."]);
    s.say(Author::Human, "hey");
    assert_eq!(s.drawn(&who), ["a One.", "b Two.", "a+ Three.", "you hey", "b+ ...", "a+ ..."], "the order of the running turns stays");
    // The lower one ends: the one still running goes on below it.
    s.text(ta, " Four.");
    s.finish(ta, MessageStatus::Complete);
    assert_eq!(s.drawn(&who), ["a One.", "b Two.", "a+ Three.", "you hey", "a+ Four.", "b+ ..."]);
    // The upper one ends: nothing moves.
    let tc = s.start(a);
    s.finish(tc, MessageStatus::Complete);
    s.text(tb, " Five.");
    s.finish(tb, MessageStatus::Complete);
    assert_eq!(s.drawn(&who).last().unwrap(), "b+ Five.");
    assert_eq!(project(&s.client, 0), project(&s.messages, 0));
}

#[test]
fn a_turn_that_ends_between_two_others_lets_them_keep_their_order() {
    let (a, b, who) = cast();
    let c = AgentId::new();
    let who = [&who[..], &[("c", Author::Agent(c))]].concat();
    let mut s = Sim::new();
    let [ta, tb, tc] = [a, b, c].map(|x| s.start(x));
    s.say(Author::Human, "go");
    for (t, text) in [(ta, "One."), (tb, "Two."), (tc, "Three.")] {
        s.text(t, text);
    }
    assert_eq!(s.drawn(&who), ["you go", "c Three. ...", "b Two. ...", "a One. ..."]);
    s.finish(tb, MessageStatus::Complete);
    // The one above goes on below it, and the one that stood there already stays behind that one: no cut for it.
    assert_eq!(s.drawn(&who), ["you go", "c Three.", "b Two.", "c+ ...", "a One. ..."]);
    assert_eq!((s.get(tc).place.cuts.len(), s.get(ta).place.cuts.len()), (2, 1));
    assert_eq!(s.client, s.messages, "the client moved it too");
}

/// The block below ends with work that began before what the block above ends with: becoming one block changes nothing.
#[test]
fn blocks_that_meet_keep_the_order_they_were_shown_in() {
    let (a, b, who) = cast();
    let mut s = Sim::new();
    let t = s.start(a);
    s.call(t, "c1", "bash");
    s.text(t, "Meanwhile.");
    let tb = s.start(b);
    s.result(t, "c1");
    assert_eq!(s.drawn(&who), ["a Meanwhile.", "b ...", "a+ <c1 ok> ..."]);
    // The turn between them has shown nothing and goes on below.
    s.say(Author::Human, "hm");
    assert_eq!(s.drawn(&who), ["a Meanwhile. <c1 ok>", "you hm", "b ...", "a+ ..."]);
    s.finish(tb, MessageStatus::Complete);
    assert_eq!(project(&s.client, 0), project(&s.messages, 0));
}

#[test]
fn a_deleted_message_leaves_no_seam() {
    let (a, _, who) = cast();
    let mut s = Sim::new();
    let t = s.start(a);
    s.text(t, "One. T");
    let gone = s.say(Author::Human, "oops");
    s.text(t, "wo. Three. Four.");
    assert_eq!(s.drawn(&who), ["a One. Two.", "you oops", "a+ Three. Four. ..."]);
    s.delete(gone);
    assert_eq!(s.drawn(&who), ["a One. Two. Three. Four. ..."]);
    let whole = &project(&s.messages, 0)[0];
    assert_eq!(whole.slices().collect::<Vec<_>>(), [Slice::whole(0)]);
    // Nor does the result of a tool that was called before the text and answers after it.
    let mut s = Sim::new();
    let t = s.start(a);
    s.call(t, "media", "mcp__malachite__send_media");
    s.text(t, "One. T");
    let gone = s.say(Author::Agent(a), "[picture]");
    s.text(t, "wo. Three.");
    s.delete(gone);
    s.result(t, "media");
    assert_eq!(project(&s.messages, 0)[0].slices().collect::<Vec<_>>(), [Slice::whole(0), Slice::whole(2), Slice::whole(1)]);
}

/// The page a client opens a busy room with shows a turn that began hours ago, and nothing of it that belongs elsewhere.
#[test]
fn a_long_turn_reaches_into_a_page() {
    let (a, _, who) = cast();
    let mut s = Sim::new();
    s.say(Author::Human, "go");
    let t = s.start(a);
    for i in 0..30 {
        s.text(t, &format!("Step {i}. "));
        s.say(Author::Human, &format!("note {i}"));
    }
    s.text(t, "Now this.");
    let page = RoomPage::of(&s.messages, None, 3);
    assert_eq!((page.messages.len(), page.reaching_in.len(), page.has_more), (3, 1, true));
    let floor = page.floor();
    let messages = page.into_messages();
    assert_eq!(drawn(&messages, floor, &who), ["you note 27", "a+ Step 28.", "you note 28", "a+ Step 29.", "you note 29", "a+ Now this. ..."]);
    // The page before, put in front of it as a client does: the same turn again, and the seams are where they were.
    let older = RoomPage::of(&s.messages, Some(floor), 2);
    assert_eq!(older.reaching_in.len(), 1);
    let older_floor = older.floor();
    let mut have = messages;
    for m in older.into_messages() {
        if !have.iter().any(|x| x.id == m.id) {
            let at = slot(&have, &m);
            have.insert(at, m);
        }
    }
    assert_eq!(drawn(&have, older_floor, &who)[..6], ["you note 25", "a+ Step 26.", "you note 26", "a+ Step 27.", "you note 27", "a+ Step 28."]);
}

// ───────────────────────────── compatibility ─────────────────────────────

#[test]
fn rooms_without_cuts_are_drawn_as_before() {
    let (a, b, _) = cast();
    let mut s = Sim::new();
    s.say(Author::Human, "1");
    s.say(Author::Agent(a), "2");
    let t = s.start(b);
    s.text(t, "3");
    s.finish(t, MessageStatus::Complete);
    // As an older mlcd sends them: no place at all.
    let old: Vec<Message> = s.messages.iter().map(|m| Message { place: Place::default(), ..m.clone() }).collect();
    for messages in [&s.messages, &old] {
        let p = project(messages, 0);
        assert_eq!(p.iter().map(|x| (x.msg, x.n, x.last)).collect::<Vec<_>>(), [(0, 0, true), (1, 0, true), (2, 0, true)]);
        assert!(p.iter().all(|x| x.slices().eq([Slice::whole(0)])));
    }
    // An older mlcd's order is the list's, whatever the floor.
    assert_eq!(project(&old, 99).len(), 3);
}

#[test]
fn the_wire_stays_compatible() {
    let (a, _, _) = cast();
    let mut s = Sim::new();
    let id = s.say(Author::Human, "hi");
    // A message as it always was: the new field is optional both ways.
    let bare = Message { place: Place::default(), ..s.get(id).clone() };
    let json = serde_json::to_value(&bare).unwrap();
    assert!(json.get("place").is_none());
    assert_eq!(serde_json::from_value::<Message>(json).unwrap(), bare);
    // With a place: written and read back, whole.
    let t = s.start(a);
    s.text(t, "One. Two");
    s.call(t, "c", "bash");
    s.say(Author::Human, "x");
    let m = s.get(t).clone();
    let json = serde_json::to_value(&m).unwrap();
    assert_eq!(json["place"], serde_json::json!({"seq": 2, "cuts": [{"at": {"seq": 3, "n": 1}, "ms": m.place.cuts[0].ms, "part": 2, "open": [1]}]}));
    assert_eq!(serde_json::from_value::<Message>(json).unwrap(), m);
    // The page, the request and the event.
    let page = RoomPage::of(&s.messages, None, 1);
    let r = Response::RoomPage(page);
    assert_eq!(serde_json::from_str::<Response>(&serde_json::to_string(&r).unwrap()).unwrap(), r);
    let q = Request::RoomPage { room: s.room, before: Some(4), limit: 50 };
    assert_eq!(serde_json::from_str::<Request>(&serde_json::to_string(&q).unwrap()).unwrap(), q);
    let ev = Event::MessageCut { id: t, category: s.category, room: s.room, keep: 0, cut: m.place.cuts[0].clone() };
    assert_eq!(ev.category(), Some(s.category));
    assert!(build::caps::DAEMON.contains(&build::caps::LIVE_TURN_V1) && build::caps::UI_WANTS.contains(&build::caps::LIVE_TURN_V1));
}

#[test]
fn removed_parts_take_their_cuts_along() {
    let (a, _, who) = cast();
    let mut s = Sim::new();
    let t = s.start(a);
    s.think(t, "hm");
    s.text(t, "One. Two");
    s.say(Author::Human, "x");
    s.text(t, " three. Four. ");
    s.think(t, "hm");
    s.call(t, "c1", "bash");
    s.call(t, "c2", "bash");
    s.result(t, "c2");
    s.say(Author::Human, "y");
    let before = s.drawn(&who);
    assert_eq!(before, ["a (thinking) One. Two three.", "you x", "a+ Four. (thinking) <c2 ok>", "you y", "a+ <c1> ..."]);
    // The daemon died: its thinking is dropped from the stored turn, which moves every index.
    s.end(t, MessageStatus::Failed { error: "interrupted".into() });
    assert_eq!(s.drawn(&who), ["a One. Two three.", "you x", "a+ Four. <c2 ok>", "you y", "a+ <c1> FAILED"]);
    assert_eq!(project(&s.client, 0), project(&s.messages, 0));
}

#[test]
fn copies_of_a_message_keep_the_better_place() {
    let cut = |seq| Cut { at: Pos { seq, n: 1 }, ms: 0, part: 1, offset: 0, open: vec![] };
    let newer = Place { seq: 3, cuts: vec![cut(5), cut(9)] };
    for (mut p, other) in [
        (Place::default(), &newer),
        (Place { seq: 3, cuts: vec![cut(5)] }, &newer),
        (newer.clone(), &Place { seq: 3, cuts: vec![cut(5)] }),
        (newer.clone(), &Place::default()),
    ] {
        p.merge(other);
        assert_eq!(p, newer);
    }
}

// ───────────────────────────── at random ─────────────────────────────

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize { (self.next() % n.max(1) as u64) as usize }
    fn one_in(&mut self, n: usize) -> bool { self.below(n) == 0 }
}

/// Pieces of what models write.
const PROSE: &[&str] = &[
    "Short one. ",
    "Let me check the parser first, e.g. how it reads **bold. Text** and `a. B`. ",
    "It works! Naïve cafés aren’t harmed. ",
    "\n\n",
    "\n",
    "I found:\n- one thing. More on it\n- another\n  - nested. Yes\n- the last\n\n",
    "Steps:\n\n1. First. Really\n2. Second\n   with more\n\n   and more\n3. Third\n\n",
    "```rust\nfn main() {\n    // A. B.\n\n    let x = 1;\n}\n```\n",
    "| a | b |\n|---|---|\n| 1. X | 2 |\n\n",
    "> quoted. More.\n> And more.\n\n",
    "## A heading. Yes\n",
    "終わりました。次に進みます。",
    "See [the docs. Really](https://x.y/z). ",
    "A very long sentence that goes on and on without an end in sight ",
    "---\n\n",
];

/// What a segment draws, by message and `n`.
fn views(messages: &[Message], floor: u64) -> Vec<(MessageId, Segment)> { project(messages, floor).into_iter().map(|s| (messages[s.msg].id, s)).collect() }

/// The same without the index into the list, which differs between lists.
fn comparable(messages: &[Message], floor: u64) -> Vec<(MessageId, u32, Pos, bool, Vec<Slice>)> {
    views(messages, floor).into_iter().map(|(id, s)| (id, s.n, s.pos, s.last, s.slices().collect())).collect()
}

fn visible(s: &str) -> String { s.chars().filter(|c| !c.is_whitespace()).collect() }

/// Every part and every character once.
fn assert_complete(messages: &[Message], step: usize) {
    let mut texts: HashMap<(MessageId, usize), Vec<Slice>> = HashMap::new();
    let mut parts: HashMap<(MessageId, usize), usize> = HashMap::new();
    let mut keys = HashSet::new();
    let mut lasts: HashMap<MessageId, usize> = HashMap::new();
    for (id, s) in views(messages, 0) {
        *lasts.entry(id).or_default() += usize::from(s.last);
        assert!(keys.insert((id, s.n)), "step {step}: two segments with one identity");
        for sl in s.slices() {
            assert!(keys.insert((id, 1_000_000 + sl.part as u32 * 1000 + sl.piece)), "step {step}: two slices with one identity");
            *parts.entry((id, sl.part)).or_default() += usize::from(sl.start == 0);
            texts.entry((id, sl.part)).or_default().push(sl);
        }
    }
    for m in messages {
        for (i, p) in m.parts.iter().enumerate() {
            match p {
                Part::Text { text } => {
                    let slices = texts.remove(&(m.id, i)).unwrap_or_default();
                    let shown: String = slices.iter().map(|s| s.text(text)).collect();
                    assert_eq!(visible(&shown), visible(text), "step {step}: {slices:?}");
                    assert!(slices.windows(2).all(|w| w[0].end == Some(w[1].start)), "step {step}: {slices:?}");
                }
                Part::Reasoning { text } if text.is_empty() => {}
                _ => assert_eq!(parts.get(&(m.id, i)), Some(&1), "step {step}: part {i} {p:?} of {:?}", m.place),
            }
        }
        assert!(lasts.get(&m.id).is_none_or(|n| *n == 1), "step {step}: one newest segment");
    }
}

/// What must stay where it was shown: text that is not blank, and finished work, from top to bottom.
fn settled(messages: &[Message]) -> Vec<(MessageId, usize, usize)> {
    let mut out = Vec::new();
    for (id, s) in views(messages, 0) {
        let parts = &messages[s.msg].parts;
        for sl in s.slices() {
            // Named by its place among the parts that stay: when a turn ends its thinking is blanked or dropped, and what
            // follows moves up. (Nothing else is an empty text.)
            let thought = |p: &Part| matches!(p, Part::Reasoning { .. }) || matches!(p, Part::Text { text } if text.is_empty());
            let part = parts[..sl.part].iter().filter(|p| !thought(p)).count();
            match &parts[sl.part] {
                Part::Text { text } => {
                    let t = sl.text(text);
                    let from = sl.start + (t.len() - t.trim_start().len());
                    for at in from..from + t.trim().len() {
                        out.push((id, part, at));
                    }
                }
                Part::ToolCall { call_id, .. } if parts.iter().any(|p| matches!(p, Part::ToolResult { call_id: c, .. } if c == call_id)) => {
                    out.push((id, part, 0));
                }
                Part::Commit { .. } => out.push((id, part, 0)),
                Part::Permission { request } if request.resolution != PermissionResolution::Pending => out.push((id, part, 0)),
                _ => {}
            }
        }
    }
    out
}

/// The room for a failed assertion.
fn room(messages: &[Message]) -> String {
    let line = |s: &Segment| {
        let m = &messages[s.msg];
        let cuts: Vec<String> = m.place.cuts.iter().map(|c| format!("{}.{}@{}+{}{:?}", c.at.seq, c.at.n, c.part, c.offset, c.open)).collect();
        let slices: Vec<String> = s
            .slices()
            .map(|sl| match &m.parts[sl.part] {
                Part::Text { text } => format!("{}:{:?}", sl.part, sl.text(text)),
                p => format!("{}:{p:?}", sl.part).chars().take(60).collect(),
            })
            .collect();
        let state = if s.live(messages) { " ..." } else { "" };
        format!("#{}.{} at {}.{} [{}] {}{state}", m.place.seq, s.n, s.pos.seq, s.pos.n, cuts.join(" "), slices.join(" "))
    };
    project(messages, 0).iter().map(line).collect::<Vec<_>>().join("\n")
}

fn running(messages: &[Message]) -> Vec<MessageId> {
    let p = project(messages, 0);
    let live: Vec<bool> = p.iter().map(|s| s.live(messages)).collect();
    // They are the end of the list, below everything that is finished.
    assert!(live.windows(2).all(|w| w[0] <= w[1]), "{live:?}");
    let ids: Vec<MessageId> = p.iter().filter(|s| s.live(messages)).map(|s| messages[s.msg].id).collect();
    assert_eq!(ids.len(), messages.iter().filter(|m| m.status == MessageStatus::Streaming).count(), "every running turn is drawn");
    ids
}

/// Loads the room page by page, as a client scrolling up, and compares each state with the room as a whole.
fn assert_paged(all: &[Message], limit: usize, step: usize) {
    let mut have: Vec<Message> = Vec::new();
    let mut before = None;
    loop {
        let page = RoomPage::of(all, before, limit);
        let (floor, more) = (page.floor(), page.has_more);
        for m in page.into_messages() {
            if !have.iter().any(|x| x.id == m.id) {
                let at = slot(&have, &m);
                have.insert(at, m);
            }
        }
        assert_eq!(comparable(&have, floor), comparable(all, floor), "step {step}: floor {floor}, pages of {limit}");
        if !more {
            break;
        }
        before = Some(floor);
    }
    assert_eq!(have, all);
}

#[test]
fn random_rooms_keep_every_promise() {
    let mut cuts = 0;
    let mut divided = 0;
    for seed in 1..=150u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let agents: Vec<AgentId> = (0..1 + r.below(4)).map(|_| AgentId::new()).collect();
        let mut turns: HashMap<AgentId, (MessageId, String)> = HashMap::new();
        let mut s = Sim::new();
        let mut calls = 0;
        for step in 0..120 {
            let was = (settled(&s.messages), running(&s.messages));
            let before = s.messages.clone();
            let mut deleted = None;
            let agent = agents[r.below(agents.len())];
            match (r.below(20), turns.get(&agent).cloned()) {
                (0, _) => drop(s.say(Author::Human, "A message of the owner.")),
                (1, _) => drop(s.say(Author::System, "A notice.")),
                (2, _) => drop(s.say(Author::Agent(agent), "A post of an agent.")),
                (3, _) if !s.messages.is_empty() => {
                    let id = s.messages[r.below(s.messages.len())].id;
                    if s.get(id).status != MessageStatus::Streaming {
                        s.delete(id);
                        deleted = Some(id);
                    }
                }
                (_, None) => {
                    let id = s.start(agent);
                    // Everything it will write, to be streamed in uneven chunks.
                    let script = (0..r.below(12)).map(|_| PROSE[r.below(PROSE.len())]).collect();
                    turns.insert(agent, (id, script));
                }
                (4, Some((t, _))) => {
                    s.push(t, usage());
                    let status = match r.below(4) {
                        0 => MessageStatus::Cancelled,
                        1 => MessageStatus::Failed { error: "x".into() },
                        _ => MessageStatus::Complete,
                    };
                    if r.one_in(4) { s.end(t, status) } else { s.finish(t, status) }
                    turns.remove(&agent);
                }
                (5, Some((t, _))) => s.think(t, "hm "),
                (6 | 7, Some((t, _))) => {
                    calls += 1;
                    s.call(t, &format!("c{calls}"), if r.one_in(3) { "mcp__malachite__send_media" } else { "bash" });
                }
                (8 | 9, Some((t, _))) => {
                    let parts = &s.get(t).parts;
                    let open = parts.iter().find_map(|p| match p {
                        Part::ToolCall { call_id, .. } if !parts.iter().any(|p| matches!(p, Part::ToolResult { call_id: c, .. } if c == call_id)) => Some(call_id.clone()),
                        _ => None,
                    });
                    if let Some(c) = open {
                        s.result(t, &c);
                    }
                }
                (10, Some((t, _))) => s.push(t, Part::Commit { changeset: ChangesetId::NULL, summary: "c".into(), files_changed: 1 }),
                (11, Some((t, _))) => s.push(t, Part::ContextInjected { summary: "m".into(), tokens: 1 }),
                (12, Some((t, _))) => s.push(t, permission(agent, PermissionResolution::Pending)),
                (13, Some((t, _))) => {
                    let at = s.get(t).parts.iter().position(|p| matches!(p, Part::Permission { request } if request.resolution == PermissionResolution::Pending));
                    if let Some(index) = at {
                        s.delta(t, PartDelta::Replace { index, part: permission(agent, PermissionResolution::Allowed { scope: PermissionScope::Once }) });
                    }
                }
                (_, Some((t, script))) => {
                    let mut n = (1 + r.below(40)).min(script.len());
                    while !script.is_char_boundary(n) {
                        n += 1;
                    }
                    if n > 0 {
                        s.text(t, &script[..n]);
                        turns.insert(agent, (t, script[n..].to_string()));
                    }
                }
            }
            assert_complete(&s.messages, step);
            // A client that followed the events, and one that loads the room now, see the same.
            assert_eq!(s.client, s.messages, "seed {seed} step {step}");
            // What was shown is still shown, once and in the same order, whatever arrives, ends or is deleted. (Not: in the
            // same segment. Two blocks of a turn become one when what stood between them is gone: deleted, or a turn that
            // had shown nothing yet and went on below.)
            let now = (settled(&s.messages), running(&s.messages));
            let shown: HashSet<_> = was.0.iter().copied().collect();
            let had = was.0.iter().filter(|k| Some(k.0) != deleted);
            if !now.0.iter().filter(|k| shown.contains(k)).eq(had) {
                panic!("seed {seed} step {step}: something that was shown moved or went\n{}\n--- now\n{}", room(&before), room(&s.messages));
            }
            let kept: Vec<MessageId> = now.1.iter().filter(|id| was.1.contains(id)).copied().collect();
            let had: Vec<MessageId> = was.1.iter().filter(|id| now.1.contains(id)).copied().collect();
            assert_eq!(kept, had, "seed {seed} step {step}: the running turns changed places");
            if step % 20 == 19 {
                for limit in [1, 3, 10] {
                    assert_paged(&s.messages, limit, step);
                }
                // In any order of arrival.
                let mut shuffled: Vec<Message> = Vec::new();
                let mut left = s.messages.clone();
                while !left.is_empty() {
                    let m = left.swap_remove(r.below(left.len()));
                    let at = slot(&shuffled, &m);
                    shuffled.insert(at, m);
                }
                assert_eq!(shuffled, s.messages);
            }
        }
        for m in &s.messages {
            cuts += m.place.cuts.len();
            divided += m.place.cuts.iter().filter(|c| c.offset > 0).count();
        }
        // No empty blocks: every segment but a running or broken turn's newest draws something of its own.
        for (id, seg) in views(&s.messages, 0) {
            let m = s.get(id);
            let draws = seg.slices().any(|sl| match &m.parts[sl.part] {
                Part::Text { text } => !sl.text(text).trim().is_empty(),
                Part::ToolResult { .. } => false,
                _ => true,
            });
            assert!(draws || m.place.cuts.is_empty() || (seg.last && m.status != MessageStatus::Complete), "seed {seed}: an empty block");
        }
    }
    assert!(cuts > 2000 && divided > 500, "the run cut often enough to mean something: {cuts} cuts, {divided} inside a text");
}

/// The break is found as soon as the character after it is visible, never moves, and nothing shown before it was after it.
#[test]
fn a_break_never_moves_while_the_text_grows() {
    let mut found = 0;
    for seed in 1..=250u64 {
        let mut r = Rng(seed.wrapping_mul(0xD134_2543_DE82_EF95));
        let text: String = (0..1 + r.below(8)).map(|_| PROSE[r.below(PROSE.len())]).collect();
        let ends: Vec<usize> = text.char_indices().map(|(i, c)| i + c.len_utf8()).collect();
        for _ in 0..6 {
            let from = r.below(ends.len());
            let reached = ends[from];
            let last = settle(&text, reached);
            let mut shown = reached; // how far the old block visibly went
            for &e in &ends[from..] {
                let prefix = &text[..e];
                match settle(prefix, reached) {
                    None => shown = prefix.trim_end().len().max(reached),
                    Some(b) => {
                        assert_eq!(Some(b), last, "{text:?} at {reached}: the break moved");
                        assert!(b >= shown, "{text:?} at {reached}: {:?} was shown above and is now below", &text[b..shown]);
                        assert_eq!(b, prefix.len() - prefix[b..].len());
                        assert!(prefix[b..].trim().chars().count() == 1, "{text:?} at {reached}: found late, at {:?}", &prefix[b..]);
                        found += 1;
                        break;
                    }
                }
            }
        }
    }
    assert!(found > 500, "{found}");
}
