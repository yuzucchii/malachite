//! A request that was not finished brings its own files again when it goes on, whatever interrupted it; a model that
//! only makes images gets the picture that a request without one is about (docs/specs/skills.md section 11).
//! Everything is checked on the turns the model receives.
mod common;

use common::*;
use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_agent::*;
use mlc_llm::*;
use mlc_protocol::capability::{resolve, HarnessServices};
use mlc_protocol::mention::{Delivery, MentionRole, MentionedBy};
use mlc_protocol::tuning::version_line;
use mlc_protocol::usage::{is_continue_notice, CONTINUED_ONLINE_NOTICE, CUT_SHORT_NOTICE, RESUMED_BY_OWNER_NOTICE, RESUMED_NOTICE};
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

const HORNS: &str = "Draw a pair of small curled lamb horns";
const KIMONO: &str = "use the reference: only the body and the kimono";
const BLUER: &str = "make it bluer";

// ───────────────────────────── a model that can be interrupted ─────────────────────────────

enum Reply {
    Refuse(LlmError),
    Stream(Vec<Result<ChatEvent, LlmError>>),
    /// These come, then nothing more: the turn waits until it is stopped.
    Hang(Vec<ChatEvent>),
}

#[derive(Default)]
struct Model {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl Model {
    fn then(&self, r: Reply) -> &Self {
        self.replies.lock().push_back(r);
        self
    }
    fn calls(&self) -> usize { self.requests.lock().len() }
    fn last(&self) -> Vec<Turn> { self.requests.lock().last().expect("a request").turns.clone() }
}

#[async_trait::async_trait]
impl ChatBackend for Model {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        self.requests.lock().push(req);
        Ok(match self.replies.lock().pop_front() {
            Some(Reply::Refuse(e)) => return Err(e),
            Some(Reply::Stream(items)) => futures::stream::iter(items).boxed(),
            Some(Reply::Hang(items)) => futures::stream::iter(items.into_iter().map(Ok)).chain(futures::stream::pending()).boxed(),
            None => futures::stream::iter(says("ok").into_iter().map(Ok)).boxed(),
        })
    }
}

fn says(t: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: t.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

/// An answer with these pictures and no word.
fn makes(names: &[&str]) -> Reply {
    let mut v: Vec<_> = names.iter().map(|n| Ok(ChatEvent::Media { mime: "image/jpeg".into(), name: Some((*n).into()), data: [b"\xff\xd8\xff", n.as_bytes()].concat() })).collect();
    v.push(Ok(ChatEvent::Done { stop: StopReason::EndTurn }));
    Reply::Stream(v)
}

fn caps(tools: Option<bool>, out: &[&str]) -> ResolvedCapabilities {
    let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let caps = ModelCaps { tools, vision: true, input_modalities: list(&["text", "image", "file", "audio"]), output_modalities: list(out), ..Default::default() };
    resolve(&ProviderId::Custom("mock".into()), &caps, &HarnessServices::default())
}
fn painter() -> ResolvedCapabilities { caps(Some(false), &["text", "image"]) }
fn worker() -> ResolvedCapabilities { caps(Some(true), &["text"]) }

// ───────────────────────────────── the agent's room ─────────────────────────────────

struct Room1 {
    h: Harness,
    model: Arc<Model>,
    agent: AgentHandle,
    kept: usize,
}

impl Room1 {
    fn new(c: ResolvedCapabilities) -> Room1 {
        let mut h = harness();
        h.info.spec.model = "mock-vision".into();
        *h.env.media.caps.lock() = Some(c);
        let model = Arc::new(Model::default());
        let agent = spawn_agent(h.info.clone(), Backend::Chat(model.clone()), h.env.clone());
        Room1 { h, model, agent, kept: 0 }
    }
    fn file(&self, name: &str) -> Attachment {
        let mime = if name.ends_with(".pdf") { "application/pdf" } else if name.ends_with(".md") { "text/markdown" } else { "image/png" };
        let data = match mime { "application/pdf" => b"%PDF-1.7\n\xff".to_vec(), "text/markdown" => b"# Brief\nround ears\n".to_vec(), _ => png(name.len() as u32, 10) };
        self.h.env.media.attach(name, mime, &data)
    }
    fn message(&self, author: Author, text: &str, files: &[Attachment]) -> Message {
        let mut parts = vec![Part::Text { text: text.into() }];
        parts.extend(files.iter().cloned().map(|attachment| Part::Attachment { attachment }));
        Message { id: MessageId::new(), category: self.h.info.category, room: self.h.info.room, author, created_ms: now_ms(), parts, status: MessageStatus::Complete, place: Default::default() }
    }
    /// A posted message, handed to the agent as the daemon does.
    fn post(&self, author: Author, text: &str, files: &[Attachment]) {
        let m = self.message(author, text, files);
        self.h.env.messages.lock().push(m.clone());
        self.hand(author, text, files, m.id, m.room);
    }
    fn hand(&self, author: Author, text: &str, files: &[Attachment], message: MessageId, room: Room) {
        let mentioned_by = MentionedBy { author, message, room, mentioned: vec![], role: MentionRole::Addressed, memory: vec![] };
        assert!(self.agent.send(AgentCommand::Deliver { delivery: Delivery { text: text.into(), mentioned_by, attachments: files.to_vec() }, room_label: None }));
    }
    /// Wait for the end of the turn; its message stays in the room.
    async fn ends(&mut self) -> MessageStatus {
        let s = wait_finished(&mut self.h.events).await;
        self.keep();
        s
    }
    /// Everything it has to do is done (several requests that were cut have an answer each).
    async fn rests(&mut self) {
        for _ in 0..1000 {
            if self.agent.at_rest() { break; }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(self.agent.at_rest());
        while self.h.events.try_recv().is_ok() {}
        self.keep();
    }
    fn keep(&mut self) {
        let all = messages_from_events(&self.h.env.events.lock().clone());
        self.h.env.messages.lock().extend(all[self.kept..].iter().cloned());
        self.kept = all.len();
    }
    async fn say(&mut self, author: Author, text: &str, files: &[Attachment]) -> MessageStatus {
        self.post(author, text, files);
        self.ends().await
    }
    async fn owner(&mut self, text: &str, files: &[Attachment]) { assert_eq!(self.say(Author::Human, text, files).await, MessageStatus::Complete); }
    /// The model was asked `n` times in all.
    async fn asked(&self, n: usize) {
        for _ in 0..500 {
            if self.model.calls() >= n { return; }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("asked {} times, not {n}", self.model.calls());
    }
    /// mlcd restarts. `kept`: what the agent stored about its requests is there; else only the room is.
    async fn restart(&mut self, kept: bool) {
        self.agent.stop().await;
        self.keep();
        while self.h.events.try_recv().is_ok() {}
        if !kept {
            *self.h.env.requests.lock() = None;
        }
        self.agent = spawn_agent(self.h.info.clone(), Backend::Chat(self.model.clone()), self.h.env.clone());
    }
}

fn files_of(t: &Turn) -> Vec<String> { t.content.iter().filter_map(|c| if let Content::Media(m) = c { Some(m.name.clone()) } else { None }).collect() }
fn words(t: &Turn) -> String {
    t.content.iter().filter_map(|c| match c { Content::Text { text } | Content::ToolResult { output: text, .. } => Some(text.as_str()), _ => None }).collect::<Vec<_>>().join("\n")
}
/// The files of each answer in the room, oldest first.
fn answers(r: &Room1) -> Vec<Vec<String>> {
    let own = |m: &&Message| m.author == Author::Agent(r.h.info.id);
    r.h.env.messages.lock().iter().filter(own).map(|m| m.parts.iter().filter_map(|p| if let Part::Attachment { attachment } = p { Some(attachment.name.clone()) } else { None }).collect()).collect()
}
fn all_files(turns: &[Turn]) -> Vec<String> { turns.iter().flat_map(files_of).collect() }
fn all_words(turns: &[Turn]) -> String { turns.iter().map(words).collect::<Vec<_>>().join("\n---\n") }

// ─────────────────────────── every interruption ───────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cut { RateLimit, Dropped, DroppedHalfway, UsageHold, Stop, Failed, Restart }
const CUTS: [Cut; 7] = [Cut::RateLimit, Cut::Dropped, Cut::DroppedHalfway, Cut::UsageHold, Cut::Stop, Cut::Failed, Cut::Restart];
#[derive(Clone, Copy, Debug, PartialEq)]
enum After { Live, Kept, RoomOnly }

/// `KIMONO` with `files` is interrupted by `cut` (and mlcd restarts meanwhile, for `after`), then goes on.
/// Answers the words it goes on with.
async fn interrupted(r: &mut Room1, cut: Cut, after: After, text: &str, files: &[Attachment]) -> &'static str {
    let calls = r.model.calls();
    r.model.then(match cut {
        Cut::RateLimit => Reply::Refuse(LlmError::Http { status: 429, body: "slow down".into() }),
        Cut::Dropped => Reply::Refuse(LlmError::Transport("connection reset by peer".into())),
        Cut::DroppedHalfway => Reply::Stream(vec![Ok(ChatEvent::TextDelta { text: "Here it".into() }), Err(LlmError::Transport("gone".into()))]),
        Cut::UsageHold => Reply::Refuse(LlmError::RateLimited { message: "limit".into(), retry_after_ms: Some(3 * 3_600_000) }),
        Cut::Failed => Reply::Refuse(LlmError::Http { status: 402, body: "out of credit".into() }),
        Cut::Stop | Cut::Restart => Reply::Hang(vec![ChatEvent::TextDelta { text: "Here".into() }]),
    });
    r.post(Author::Human, text, files);
    r.asked(calls + 1).await;
    match cut {
        Cut::Stop => { r.agent.cancel(); assert_eq!(r.ends().await, MessageStatus::Cancelled); }
        Cut::Restart => {}
        Cut::Failed => assert!(matches!(r.ends().await, MessageStatus::Failed { .. })),
        _ => assert_eq!(r.ends().await, MessageStatus::Complete, "paused"),
    }
    if after != After::Live || cut == Cut::Restart {
        r.restart(after != After::RoomOnly).await;
    }
    match cut {
        Cut::Stop | Cut::Failed => "continue",
        Cut::Restart => CUT_SHORT_NOTICE,
        Cut::UsageHold if after == After::Live => RESUMED_BY_OWNER_NOTICE,
        Cut::UsageHold => CONTINUED_ONLINE_NOTICE,
        _ => RESUMED_NOTICE,
    }
}

async fn goes_on(r: &mut Room1, line: &str) {
    let who = if is_continue_notice(line) { Author::System } else { Author::Human };
    assert_eq!(r.say(who, line, &[]).await, MessageStatus::Complete);
    r.rests().await;
}

#[tokio::test]
async fn an_image_model_gets_the_unfinished_request_alone_with_its_files_again() {
    for cut in CUTS {
        for after in [After::Live, After::Kept, After::RoomOnly] {
            let mut r = Room1::new(painter());
            let agent = Author::Agent(AgentId::new());
            r.model.then(makes(&["image-1.jpg"]));
            let old = r.file("old.png");
            r.say(agent, HORNS, &[old]).await;
            let (body, kimono) = (r.file("body.png"), r.file("the-kimono.png"));
            let line = interrupted(&mut r, cut, after, KIMONO, &[body, kimono]).await;
            r.model.then(makes(&["image-1.jpg"]));
            goes_on(&mut r, line).await;
            let turns = r.model.last();
            let what = format!("{cut:?} {after:?}: {turns:?}");
            assert_eq!(turns.len(), 1, "{what}");
            assert_eq!(all_files(&turns), ["body.png", "the-kimono.png"], "{what}");
            let t = words(&turns[0]);
            assert!(t.starts_with(KIMONO) && t.contains(line) && t.contains("[Attached: body.png (") && t.contains("[Attached: the-kimono.png ("), "{what}");
            assert!(!t.contains("not sent again") && !t.contains("closed") && !t.contains(HORNS), "{what}");

            // It is finished now: its files do not come back, the picture made of them does.
            r.owner(BLUER, &[]).await;
            assert_eq!(all_files(&r.model.last()), ["image-1.jpg"], "{cut:?} {after:?}");
            r.agent.stop().await;
        }
    }
}

#[tokio::test]
async fn a_model_with_tools_sees_the_files_of_an_unfinished_request_again() {
    for cut in CUTS {
        for after in [After::Live, After::Kept, After::RoomOnly] {
            let mut r = Room1::new(worker());
            let old = r.file("old.png");
            r.owner("what is this?", &[old]).await;
            let files = [r.file("shot.png"), r.file("spec.pdf"), r.file("brief.md")];
            let line = interrupted(&mut r, cut, after, "build this", &files).await;
            goes_on(&mut r, line).await;
            let turns = r.model.last();
            let what = format!("{cut:?} {after:?}: {turns:?}");
            assert_eq!(all_files(&turns), ["shot.png", "spec.pdf"], "each once, the finished request's not at all: {what}");
            assert_eq!(files_of(turns.last().unwrap()), ["shot.png", "spec.pdf"], "{what}");
            assert!(words(turns.last().unwrap()).contains(line), "{what}");
            let t = all_words(&turns);
            assert!(t.contains("what is this?") && t.matches("build this").count() == 1 && t.matches("round ears").count() == 1, "{what}");

            r.owner("thanks", &[]).await;
            assert!(all_files(&r.model.last()).is_empty(), "{cut:?} {after:?}: finished, so not again");
            r.agent.stop().await;
        }
    }
}

#[tokio::test]
async fn a_request_interrupted_twice_still_has_its_files() {
    for c in [painter(), worker()] {
        let mut r = Room1::new(c);
        let shot = r.file("shot.png");
        interrupted(&mut r, Cut::Dropped, After::Live, KIMONO, &[shot]).await;
        for restart in [false, true, true] {
            r.model.then(Reply::Refuse(LlmError::Transport("gone".into())));
            goes_on(&mut r, RESUMED_NOTICE).await;
            assert_eq!(all_files(&r.model.last()), ["shot.png"], "restart {restart}");
            if restart {
                r.restart(true).await;
            }
        }
        goes_on(&mut r, RESUMED_NOTICE).await;
        assert_eq!(all_files(&r.model.last()), ["shot.png"]);
        r.agent.stop().await;
    }
}

#[tokio::test]
async fn an_unfinished_request_from_another_room_survives_a_restart_with_its_words_and_files() {
    for c in [painter(), worker()] {
        let mut r = Room1::new(c);
        let shot = r.file("shot.png");
        r.model.then(Reply::Hang(vec![]));
        // Mentioned in another room: this room never shows the message.
        r.hand(Author::Human, KIMONO, &[shot], MessageId::new(), Room::channel(ChannelId::new()));
        r.asked(1).await;
        r.restart(true).await;
        goes_on(&mut r, CUT_SHORT_NOTICE).await;
        let turns = r.model.last();
        assert_eq!(all_files(&turns), ["shot.png"], "{turns:?}");
        assert_eq!(all_words(&turns).matches(KIMONO).count(), 1, "{turns:?}");
        r.agent.stop().await;
    }
}

#[tokio::test]
async fn a_request_that_waited_when_mlcd_stopped_is_done_after_the_one_that_was_cut() {
    // An image model gets each of them alone, one after the other.
    let mut r = Room1::new(painter());
    let (a, b) = (r.file("first.png"), r.file("second.png"));
    r.model.then(Reply::Hang(vec![]));
    r.post(Author::Human, "a hat", std::slice::from_ref(&a));
    r.asked(1).await;
    r.post(Author::Agent(AgentId::new()), "a coat", std::slice::from_ref(&b));
    r.restart(true).await;
    // Cut again in the first of them, then in the second.
    r.model.then(Reply::Refuse(LlmError::Transport("gone".into())));
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    assert_eq!((r.model.calls(), all_files(&r.model.last())), (2, vec!["first.png".to_string()]));
    r.model.then(makes(&["hat.jpg"])).then(Reply::Refuse(LlmError::Transport("gone".into())));
    goes_on(&mut r, RESUMED_NOTICE).await;
    r.restart(true).await;
    r.model.then(makes(&["coat.jpg"]));
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    let mut reqs: Vec<Vec<Turn>> = r.model.requests.lock()[2..].iter().map(|q| q.turns.clone()).collect();
    assert_eq!(all_files(&reqs.remove(1)), ["second.png"], "cut before it was made");
    assert_eq!(reqs.len(), 2, "{reqs:?}");
    for (turns, (file, text, not)) in reqs.iter().zip([("first.png", "a hat", "a coat"), ("second.png", "a coat", "a hat")]) {
        assert_eq!((turns.len(), all_files(turns)), (1, vec![file.to_string()]), "{turns:?}");
        assert!(words(&turns[0]).contains(text) && !words(&turns[0]).contains(not), "{turns:?}");
    }
    r.agent.stop().await;

    // Each has its own answer in the room; the conversation for the next request has both.
    let mut r = Room1::new(painter());
    r.model.then(Reply::Hang(vec![]));
    r.post(Author::Human, "a hat", &[a]);
    r.asked(1).await;
    r.post(Author::Agent(AgentId::new()), "a coat", &[b]);
    r.restart(true).await;
    r.model.then(makes(&["hat.jpg"])).then(makes(&["coat.jpg"]));
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    assert_eq!(answers(&r)[1..], [vec!["hat.jpg".to_string()], vec!["coat.jpg".into()]]);
    r.owner(BLUER, &[]).await;
    let turns = r.model.last();
    assert_eq!(all_files(&turns), ["coat.jpg"], "the newest");
    let answer = &turns[turns.len() - 2];
    assert!(turns[turns.len() - 3].role == Role::User && answer.role == Role::Assistant && words(answer).contains("hat.jpg") && words(answer).contains("coat.jpg"), "{turns:?}");
    r.agent.stop().await;

    // A model with tools sees both requests in the conversation, with the files of both.
    let mut r = Room1::new(worker());
    let (a, b) = (r.file("first.png"), r.file("second.png"));
    r.model.then(Reply::Hang(vec![]));
    r.post(Author::Human, "a hat", &[a]);
    r.asked(1).await;
    r.post(Author::Agent(AgentId::new()), "a coat", &[b]);
    r.restart(true).await;
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    let turns = r.model.last();
    assert_eq!(all_files(&turns), ["first.png", "second.png"], "{turns:?}");
    r.owner("thanks", &[]).await;
    assert!(all_files(&r.model.last()).is_empty());
    r.agent.stop().await;
}

/// mlcd is gone at once: only what was stored before is there.
async fn crash(r: &mut Room1) {
    let (requests, waiting) = (r.h.env.requests.lock().clone(), r.h.env.waiting.lock().clone());
    r.restart(true).await;
    assert_eq!(*r.h.env.waiting.lock(), None, "a stop leaves nothing waiting: it is in the requests");
    (*r.h.env.requests.lock(), *r.h.env.waiting.lock()) = (requests, waiting);
}

#[tokio::test]
async fn a_message_that_waited_when_mlcd_crashed_is_done_after_the_one_that_was_cut() {
    let mut r = Room1::new(painter());
    let (a, b) = (r.file("first.png"), r.file("second.png"));
    r.model.then(makes(&["zero.jpg"])).then(Reply::Hang(vec![]));
    r.owner("a shoe", &[]).await;
    r.post(Author::Human, "a hat", &[a]);
    r.asked(2).await;
    r.post(Author::Agent(AgentId::new()), "a coat", &[b]);
    let c = r.file("third.png");
    r.post(Author::Agent(AgentId::new()), "a glove", &[c]);
    for _ in 0..500 {
        if r.h.env.waiting.lock().as_ref().is_some_and(|w| w.contains("a glove")) { break; }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    crash(&mut r).await;
    r.model.then(makes(&["hat.jpg"])).then(makes(&["coat.jpg"])).then(makes(&["glove.jpg"]));
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    let reqs: Vec<Vec<Turn>> = r.model.requests.lock()[2..].iter().map(|q| q.turns.clone()).collect();
    assert_eq!(reqs.len(), 3, "each once: {reqs:?}");
    for (turns, (file, text)) in reqs.iter().zip([("first.png", "a hat"), ("second.png", "a coat"), ("third.png", "a glove")]) {
        assert!(all_words(turns).contains(text), "{turns:?}");
        assert_eq!(all_files(turns), [file], "{turns:?}");
    }
    // Everything is done: nothing comes again, now or after the next crash.
    assert_eq!(*r.h.env.waiting.lock(), None);
    crash(&mut r).await;
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    assert_eq!(r.model.calls(), 5);
    r.agent.stop().await;

    // One that began since it was written down is not done twice; a model with tools has them all too.
    let mut r = Room1::new(worker());
    r.model.then(Reply::Hang(vec![])).then(Reply::Hang(vec![]));
    r.post(Author::Human, "a hat", &[]);
    r.asked(1).await;
    r.post(Author::Human, "a coat", &[]);
    r.post(Author::Human, "a glove", &[]);
    for _ in 0..500 {
        if r.h.env.waiting.lock().as_ref().is_some_and(|w| w.contains("a glove")) { break; }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    r.agent.cancel();
    r.asked(2).await;
    crash(&mut r).await;
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    let t = all_words(&r.model.last());
    assert!(t.matches("a coat").count() == 1 && t.matches("a glove").count() == 1, "{t}");
    r.agent.stop().await;
}

/// The first turn of a new process says "go on"; while it still reads the room, somebody writes. That message gets its
/// own turn, so what waited before the crash is not looked up where it is stored now.
#[tokio::test]
async fn a_message_that_comes_while_the_first_turn_loads_is_drawn_once() {
    let mut r = Room1::new(painter());
    r.model.then(Reply::Hang(vec![]));
    r.post(Author::Human, "a hat", &[]);
    r.asked(1).await;
    r.restart(true).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *r.h.env.slow_room.lock() = Some(gate.clone());
    r.model.then(makes(&["hat.jpg"])).then(makes(&["dog.jpg"]));
    r.post(Author::System, CUT_SHORT_NOTICE, &[]);
    for _ in 0..500 {
        if r.h.env.slow_room.lock().is_none() { break; }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    r.post(Author::Human, "a dog", &[]);
    for _ in 0..500 {
        if r.h.env.waiting.lock().as_ref().is_some_and(|w| w.contains("a dog")) { break; }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    gate.notify_one();
    for _ in 0..2 { r.ends().await; }
    let drawn: Vec<String> = r.model.requests.lock()[1..].iter().map(|q| words(q.turns.last().unwrap())).collect();
    assert_eq!(drawn.len(), 2, "{drawn:?}");
    assert!(drawn[0].starts_with("a hat") && drawn[1].starts_with("a dog"), "{drawn:?}");
    r.agent.stop().await;
}

/// The limit is over; answers whether the agent was held.
fn hold_ends(r: &Room1) -> bool { std::mem::replace(&mut *r.h.env.hold.lock(), FakeHold::Armed) == FakeHold::Held }
fn holds_at_a_limit(r: &Room1) { *r.h.env.hold.lock() = FakeHold::Armed; }

#[tokio::test]
async fn a_request_that_waited_behind_a_paused_one_does_not_take_its_place() {
    for after in [After::Live, After::Kept] {
        for other in [Author::Human, Author::Agent(AgentId::new())] {
            let mut r = Room1::new(painter());
            holds_at_a_limit(&r);
            r.model.then(Reply::Refuse(LlmError::Http { status: 429, body: "slow down".into() }));
            r.post(Author::Human, "a cat", &[]);
            r.post(other, "a dog", &[]);
            r.ends().await;
            r.ends().await;
            assert!(hold_ends(&r) && r.model.calls() == 1, "the second one was refused by the hold");
            if after != After::Live { r.restart(true).await; }
            r.model.then(makes(&["cat.jpg"])).then(makes(&["dog.jpg"]));
            goes_on(&mut r, RESUMED_NOTICE).await;
            let reqs: Vec<Vec<Turn>> = r.model.requests.lock()[1..].iter().map(|q| q.turns.clone()).collect();
            let last: Vec<String> = reqs.iter().map(|t| words(t.last().unwrap())).collect();
            assert!(last.len() == 2 && last[0].contains("a cat") && last[1].contains("a dog"), "{after:?} {other:?}: {last:?}");
            assert!(!last[0].contains("a dog") && !last[1].contains("a cat"), "{after:?} {other:?}: {last:?}");
            goes_on(&mut r, RESUMED_NOTICE).await;
            assert_eq!(r.model.calls(), 3, "both are done");
            r.agent.stop().await;
        }
    }
    // A model with tools sees both, with the files of both.
    let mut r = Room1::new(worker());
    holds_at_a_limit(&r);
    let (a, b) = (r.file("cat.png"), r.file("dog.png"));
    r.model.then(Reply::Refuse(LlmError::Http { status: 429, body: "slow down".into() }));
    r.post(Author::Human, "a cat", &[a]);
    r.post(Author::Agent(AgentId::new()), "a dog", &[b]);
    r.ends().await;
    r.ends().await;
    assert!(hold_ends(&r));
    goes_on(&mut r, RESUMED_NOTICE).await;
    assert_eq!(all_files(&r.model.last()), ["cat.png", "dog.png"]);
    r.agent.stop().await;
}

#[tokio::test]
async fn what_a_hold_refused_is_not_done_long_after_the_owner_ended_it_without_continuing() {
    let mut r = Room1::new(painter());
    holds_at_a_limit(&r);
    let limit = || Reply::Refuse(LlmError::Http { status: 429, body: "slow down".into() });
    r.model.then(limit());
    r.post(Author::Human, "a cat", &[]);
    r.post(Author::Agent(AgentId::new()), "a dog", &[]);
    r.ends().await;
    r.ends().await;
    // Cancelled: nobody tells the agent to go on. It is asked other things, and one of them is paused.
    assert!(hold_ends(&r));
    r.owner("a bird", &[]).await;
    r.model.then(limit());
    r.owner("a fish", &[]).await;
    assert!(hold_ends(&r));
    let calls = r.model.calls();
    goes_on(&mut r, RESUMED_NOTICE).await;
    assert_eq!(r.model.calls(), calls + 1, "{:?}", r.model.last());
    assert!(words(r.model.last().last().unwrap()).contains("a fish"));
    r.agent.stop().await;
}

/// The owner asks for a hat (with `pic`), and for `second` (with `own`) while it is made; mlcd restarts. Answers what
/// the model gets for the second one.
async fn second_of_two(second: &str, pic: Option<&str>, own: Option<&str>) -> Vec<Turn> {
    let mut r = Room1::new(painter());
    let files = |n: Option<&str>| n.map(|n| r.file(n)).into_iter().collect::<Vec<_>>();
    let (a, b) = (files(pic), files(own));
    r.model.then(Reply::Hang(vec![]));
    r.post(Author::Human, "a hat", &a);
    r.asked(1).await;
    r.post(Author::Human, second, &b);
    r.restart(true).await;
    r.model.then(makes(&["hat.jpg"])).then(makes(&["2.jpg"]));
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    assert_eq!(r.model.calls(), 3);
    let turns = r.model.last();
    r.agent.stop().await;
    turns
}

#[tokio::test]
async fn the_second_of_two_requests_that_were_cut_goes_on_from_what_became_of_the_first() {
    // The first is not asked for again, neither in the request nor as an open one before it.
    for own in [None, Some("castle.png")] {
        let turns = second_of_two("a castle", Some("hat.png"), own).await;
        let last = words(turns.last().unwrap());
        assert!(last.starts_with("a castle") && !last.contains("a hat"), "{turns:?}");
        assert!(!all_words(&turns).contains("got no answer"), "{turns:?}");
        assert_eq!(all_files(&turns), [own.unwrap_or("hat.jpg")], "{turns:?}");
    }
    // A change has the picture that was just made, in a conversation that says so.
    let turns = second_of_two(BLUER, None, None).await;
    assert_eq!(all_files(&turns), ["hat.jpg"], "{turns:?}");
    assert_eq!(turns.iter().map(|t| t.role).collect::<Vec<_>>(), [Role::User, Role::Assistant, Role::User], "{turns:?}");
    assert!(words(&turns[0]) == "a hat" && words(&turns[1]).contains("hat.jpg was made and sent"), "{turns:?}");
}

#[tokio::test]
async fn a_crash_between_two_requests_of_one_turn_does_not_draw_the_first_again() {
    let mut r = Room1::new(painter());
    r.model.then(Reply::Hang(vec![]));
    r.post(Author::Human, "a hat", &[]);
    r.asked(1).await;
    r.post(Author::Human, "a castle", &[]);
    r.restart(true).await;
    r.model.then(makes(&["hat.jpg"])).then(Reply::Hang(vec![]));
    r.post(Author::System, CUT_SHORT_NOTICE, &[]);
    r.asked(3).await;
    crash(&mut r).await;
    r.model.then(makes(&["castle.jpg"]));
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    assert_eq!(r.model.calls(), 4, "{:?}", r.model.last());
    assert!(words(r.model.last().last().unwrap()).starts_with("a castle"), "{:?}", r.model.last());
    r.agent.stop().await;
}

#[tokio::test]
async fn files_that_come_again_keep_to_the_limits_and_a_new_one_goes_first() {
    let mut r = Room1::new(worker());
    let shots: Vec<Attachment> = (0..8).map(|i| r.file(&format!("s{i}.png"))).collect();
    interrupted(&mut r, Cut::Stop, After::Live, "compare", &shots).await;
    let new = r.file("new.png");
    r.owner("and this one", &[new]).await;
    let turns = r.model.last();
    let files = files_of(turns.last().unwrap());
    assert_eq!((files.len(), files[0].as_str()), (8, "new.png"), "{files:?}");
    r.agent.stop().await;
}

#[tokio::test]
async fn compaction_while_a_request_waits_does_not_take_its_words_or_files() {
    let mut r = Room1::new(worker());
    r.agent.stop().await;
    let opts = AgentOptions { context_window: Some(12_000), repo_map_budget: Some(0), ..Default::default() };
    r.agent = spawn_agent_with(r.h.info.clone(), Backend::Chat(r.model.clone()), r.h.env.clone(), opts);
    let shot = r.file("shot.png");
    interrupted(&mut r, Cut::Dropped, After::Live, "build this", &[shot]).await;
    // A long answer of the interrupted turn, and the pause again.
    r.model.then(Reply::Stream(vec![Ok(ChatEvent::TextDelta { text: "x ".repeat(30_000) }), Err(LlmError::Transport("gone".into()))]));
    goes_on(&mut r, RESUMED_NOTICE).await;
    r.model.then(Reply::Stream(says("a summary").into_iter().map(Ok).collect()));
    goes_on(&mut r, RESUMED_NOTICE).await;
    let turns = r.model.last();
    assert!(all_words(&turns).contains("a summary"), "it was compacted: {turns:?}");
    assert_eq!(all_files(&turns), ["shot.png"], "{turns:?}");
    r.agent.stop().await;
}

#[tokio::test]
async fn a_file_the_model_refuses_does_not_make_every_later_message_fail() {
    let refuse = || Reply::Refuse(LlmError::Http { status: 400, body: "cannot process the image".into() });
    // A model with tools can open the file again itself.
    let mut r = Room1::new(worker());
    let shot = r.file("broken.png");
    r.model.then(refuse());
    r.say(Author::Human, "look", &[shot]).await;
    r.owner("never mind it, say hello", &[]).await;
    assert!(all_files(&r.model.last()).is_empty());
    r.agent.stop().await;

    // An image model gets the reference once more (it is what the next words are about), then not again.
    let mut r = Room1::new(painter());
    r.model.then(makes(&["image-1.jpg"])).then(refuse()).then(refuse());
    r.owner(HORNS, &[]).await;
    let shot = r.file("ref.png");
    r.say(Author::Human, KIMONO, &[shot]).await;
    r.say(Author::Human, "a castle", &[]).await;
    assert_eq!(all_files(&r.model.last()), ["ref.png"]);
    r.owner("a castle", &[]).await;
    assert!(all_files(&r.model.last()).is_empty(), "{:?}", r.model.last());
    r.agent.stop().await;

    // The same for a picture it made: once may be the words.
    let mut r = Room1::new(painter());
    r.model.then(makes(&["image-1.jpg"])).then(refuse()).then(refuse());
    r.owner(HORNS, &[]).await;
    for words in ["make it obscene", BLUER] {
        r.say(Author::Human, words, &[]).await;
        assert_eq!(all_files(&r.model.last()), ["image-1.jpg"], "{words}");
    }
    r.owner("a castle", &[]).await;
    assert!(all_files(&r.model.last()).is_empty(), "{:?}", r.model.last());
    r.agent.stop().await;
}

#[tokio::test]
async fn an_answer_that_was_cut_after_its_picture_came_is_not_made_twice() {
    let mut r = Room1::new(painter());
    r.model.then(Reply::Stream(vec![
        Ok(ChatEvent::Media { mime: "image/jpeg".into(), name: Some("image-1.jpg".into()), data: vec![0xff, 0xd8, 0xff] }),
        Err(LlmError::Transport("gone".into())),
    ]));
    let shot = r.file("ref.png");
    r.owner(KIMONO, &[shot]).await;
    goes_on(&mut r, RESUMED_NOTICE).await;
    assert_eq!(r.model.calls(), 1, "nothing is left to draw");
    assert_eq!(r.h.env.messages.lock().last().unwrap().text(), mlc_protocol::usage::NOTHING_LEFT_ANSWER);
    r.owner(BLUER, &[]).await;
    assert_eq!(all_files(&r.model.last()), ["image-1.jpg"]);
    r.agent.stop().await;
}

// ─────────────────────────── the picture a request is about ───────────────────────────

const LAST: &str = "[Attached: image-1.jpg, the last picture you made here. If the request changes or refers to it, work from it exactly as it is; if the request asks for a new picture, ignore it.]";

#[tokio::test]
async fn the_last_picture_goes_along_with_a_request_that_brings_none() {
    for after in [After::Live, After::Kept, After::RoomOnly] {
        let mut r = Room1::new(painter());
        r.model.then(makes(&["image-1.jpg"]));
        let shot = r.file("ref.png");
        r.owner(KIMONO, &[shot]).await;
        if after != After::Live { r.restart(after == After::Kept).await; }
        r.model.then(makes(&["image-2.jpg"]));
        r.owner(BLUER, &[]).await;
        let turns = r.model.last();
        assert_eq!(all_files(&turns), ["image-1.jpg"], "{after:?} {turns:?}");
        let last = turns.last().unwrap();
        assert_eq!((words(last), files_of(last).len()), (format!("{BLUER}\n\n{LAST}"), 1), "{after:?}");
        assert!(turns.len() == 3 && words(&turns[0]).starts_with(KIMONO), "the conversation stays: {turns:?}");

        // The newest one, each time; a request for a new picture gets it too, with the words that say to ignore it.
        if after != After::Live { r.restart(after == After::Kept).await; }
        r.owner("now draw a castle, a new picture", &[]).await;
        let turns = r.model.last();
        assert_eq!(all_files(&turns), ["image-2.jpg"], "{after:?} {turns:?}");
        assert!(words(turns.last().unwrap()).contains("if the request asks for a new picture, ignore it.]"), "{turns:?}");
        r.agent.stop().await;
    }
}

#[tokio::test]
async fn a_request_with_its_own_picture_goes_alone_with_only_that() {
    let mut r = Room1::new(painter());
    r.model.then(makes(&["image-1.jpg"]));
    r.owner(HORNS, &[]).await;
    assert!(all_files(&r.model.last()).is_empty(), "nothing was made yet");
    let shot = r.file("ref.png");
    r.owner(KIMONO, &[shot]).await;
    let turns = r.model.last();
    assert_eq!((turns.len(), all_files(&turns)), (1, vec!["ref.png".to_string()]), "{turns:?}");
    assert!(!words(&turns[0]).contains("image-1.jpg"), "{turns:?}");
    // A text file is not a picture: the last one goes along.
    r.model.then(makes(&["image-2.jpg"]));
    let shot = r.file("ref2.png");
    r.owner(KIMONO, &[shot]).await;
    let brief = r.file("brief.md");
    r.owner("as the brief says", &[brief]).await;
    let last = r.model.last().pop().unwrap();
    assert_eq!(files_of(&last), ["image-2.jpg"]);
    assert!(words(&last).contains("round ears"), "{last:?}");
    r.agent.stop().await;
}

#[tokio::test]
async fn all_pictures_of_the_newest_answer_go_along_in_order() {
    for after in [After::Live, After::Kept, After::RoomOnly] {
        // One answer with three pictures.
        let mut r = Room1::new(painter());
        r.model.then(makes(&["a.jpg", "b.jpg", "c.jpg"]));
        r.owner("three horns", &[]).await;
        if after != After::Live { r.restart(after == After::Kept).await; }
        r.owner("the second one, but bluer", &[]).await;
        let last = r.model.last().pop().unwrap();
        assert_eq!(files_of(&last), ["a.jpg", "b.jpg", "c.jpg"], "{after:?}");
        let t = words(&last);
        assert!(t.contains("[Attached: a.jpg, picture 1 of the 3 you made last here.]\n[Attached: b.jpg, picture 2 of the 3 you made last here.]\n[Attached: c.jpg, picture 3 of the 3"), "{t}");
        assert!(t.contains("work from it exactly as it is; if the request asks for a new picture, ignore them.]"), "{t}");
        r.agent.stop().await;

        // The versions of one request of `ask_child`: an answer each, all with the same file name.
        let mut r = Room1::new(painter());
        let parent = Author::Agent(AgentId::new());
        r.model.then(makes(&["base.jpg"]));
        r.say(parent, "Request 1: a hat", &[]).await;
        for k in 1..=3 {
            r.model.then(if k == 2 { Reply::Stream(says("I cannot.").into_iter().map(Ok).collect()) } else { makes(&["image-1.jpg"]) });
            r.say(parent, &format!("Request 2: make it bluer\n\n{}", version_line(k, 3)), &[]).await;
            assert_eq!(all_files(&r.model.last()), ["base.jpg"], "every version starts from the same picture (version {k})");
        }
        if after != After::Live { r.restart(after == After::Kept).await; }
        r.say(parent, "Request 3: the third one, but darker", &[]).await;
        let last = r.model.last().pop().unwrap();
        assert_eq!(files_of(&last), ["image-1.jpg", "image-1.jpg"], "{after:?}");
        let t = words(&last);
        assert!(t.contains("[Attached: image-1.jpg, picture 1 of the 3 you made last here.]\n[Attached: image-1.jpg, picture 3 of the 3 you made last here.]"), "{t}");
        r.agent.stop().await;
    }
}

#[tokio::test]
async fn a_reference_newer_than_every_picture_is_the_one_being_worked_on() {
    for (cut, after) in [(Cut::Stop, After::Live), (Cut::Failed, After::Live), (Cut::Stop, After::Kept), (Cut::Failed, After::RoomOnly)] {
        let mut r = Room1::new(painter());
        r.model.then(makes(&["image-1.jpg"]));
        r.owner(HORNS, &[]).await;
        let shot = r.file("ref.png");
        interrupted(&mut r, cut, after, KIMONO, &[shot]).await;
        // Other words than "continue": the unfinished request and its reference are what they are about.
        r.owner("with a red hat", &[]).await;
        let turns = r.model.last();
        assert_eq!((turns.len(), all_files(&turns)), (1, vec!["ref.png".to_string()]), "{cut:?} {after:?} {turns:?}");
        let t = words(&turns[0]);
        assert!(t.starts_with(KIMONO) && t.contains("with a red hat") && t.contains("if they ask for something else, do only that"), "{t}");
        r.agent.stop().await;
    }
    // Answered with a question instead of a picture: the reference is still the one being worked on.
    let mut r = Room1::new(painter());
    r.model.then(Reply::Stream(says("Which style?").into_iter().map(Ok).collect()));
    let shot = r.file("ref.png");
    r.owner(KIMONO, &[shot]).await;
    r.owner("anime", &[]).await;
    let turns = r.model.last();
    assert_eq!((turns.len(), all_files(&turns)), (3, vec!["ref.png".to_string()]), "{turns:?}");
    assert!(words(&turns[2]).starts_with("anime\n\n[Attached: ref.png, the picture of the request before"), "{turns:?}");
    r.agent.stop().await;
}

#[tokio::test]
async fn an_interrupted_change_has_the_picture_it_changes_again() {
    for cut in CUTS {
        for after in [After::Live, After::Kept, After::RoomOnly] {
            let mut r = Room1::new(painter());
            r.model.then(makes(&["image-1.jpg"]));
            r.owner(HORNS, &[]).await;
            let line = interrupted(&mut r, cut, after, BLUER, &[]).await;
            goes_on(&mut r, line).await;
            let turns = r.model.last();
            assert_eq!(all_files(&turns), ["image-1.jpg"], "{cut:?} {after:?} {turns:?}");
            assert_eq!(files_of(turns.last().unwrap()).len(), 1);
            let t = all_words(&turns);
            assert!(t.contains(HORNS) && t.matches(BLUER).count() == 1 && t.contains(line), "{cut:?} {after:?} {t}");
            r.agent.stop().await;
        }
    }
}

#[tokio::test]
async fn two_people_take_turns() {
    for after in [After::Live, After::Kept, After::RoomOnly] {
        let mut r = Room1::new(painter());
        let cook = Author::Agent(AgentId::new());
        r.model.then(makes(&["owner-1.jpg"]));
        let a = r.file("owner-ref.png");
        r.owner("a cat", &[a]).await;
        r.model.then(makes(&["cook-1.jpg"]));
        let b = r.file("cook-ref.png");
        r.say(cook, "a dog", &[b]).await;
        assert_eq!((r.model.last().len(), all_files(&r.model.last())), (1, vec!["cook-ref.png".to_string()]));
        if after != After::Live { r.restart(after == After::Kept).await; }
        // The owner sees the room: "it" is the newest picture in it.
        r.model.then(makes(&["owner-2.jpg"]));
        r.owner(BLUER, &[]).await;
        assert_eq!(all_files(&r.model.last()), ["cook-1.jpg"], "{after:?}");
        // An agent knows the pictures it was given.
        r.say(cook, "make it darker", &[]).await;
        let last = r.model.last().pop().unwrap();
        assert_eq!(files_of(&last), ["cook-1.jpg"], "{after:?}");
        assert!(words(&last).contains("[Attached: cook-1.jpg, the last picture you made for this agent."), "{last:?}");

        // One is stopped, the other is served, the first goes on: with its own reference.
        let c = r.file("owner-3.png");
        interrupted(&mut r, Cut::Stop, after, KIMONO, &[c]).await;
        r.model.then(makes(&["cook-2.jpg"]));
        r.say(cook, "a bird", &[]).await;
        assert_eq!(all_files(&r.model.last()), ["cook-1.jpg"], "the owner's reference is not the cook's");
        r.owner("continue", &[]).await;
        let turns = r.model.last();
        assert_eq!((turns.len(), all_files(&turns)), (1, vec!["owner-3.png".to_string()]), "{after:?} {turns:?}");
        assert!(words(&turns[0]).starts_with(KIMONO) && !words(&turns[0]).contains("a bird"), "{turns:?}");
        r.agent.stop().await;
    }
}

#[tokio::test]
async fn only_a_model_that_just_makes_images_gets_its_pictures_again() {
    for c in [caps(Some(true), &["text", "image"]), caps(None, &["text", "image"]), caps(Some(false), &["text"])] {
        let mut r = Room1::new(c);
        r.model.then(makes(&["image-1.jpg"]));
        r.owner(HORNS, &[]).await;
        r.owner(BLUER, &[]).await;
        let turns = r.model.last();
        assert!(all_files(&turns).is_empty() && words(&turns[2]) == BLUER, "{turns:?}");
        r.agent.stop().await;
    }
}

#[tokio::test]
async fn a_deleted_message_takes_its_files_with_it() {
    for restart in [false, true] {
        let mut r = Room1::new(painter());
        r.model.then(makes(&["image-1.jpg"])).then(makes(&["image-2.jpg"]));
        r.owner(HORNS, &[]).await;
        r.owner(BLUER, &[]).await;
        // The owner deletes the last picture: the one before is the last now.
        let last = r.h.env.messages.lock().pop().unwrap();
        r.h.env.deleted.lock().push(last.id);
        if restart { r.restart(true).await; }
        r.owner("darker", &[]).await;
        assert_eq!(all_files(&r.model.last()), ["image-1.jpg"], "restart {restart}");
        // A request that was stopped and deleted is not gone on with.
        let shot = r.file("ref.png");
        interrupted(&mut r, Cut::Stop, After::Live, KIMONO, &[shot]).await;
        let asked = r.h.env.messages.lock().iter().rfind(|m| m.text() == KIMONO).unwrap().id;
        r.h.env.deleted.lock().push(asked);
        if restart { r.restart(true).await; }
        r.owner("a castle", &[]).await;
        assert_eq!(all_files(&r.model.last()), ["image-1.jpg"], "restart {restart}");
        r.agent.stop().await;
    }
}

/// The owner deletes the request itself, and what it was answered with held no picture: its own picture is still "the
/// one being worked on" and must go with it.
#[tokio::test]
async fn a_deleted_request_that_was_answered_in_words_takes_its_picture_with_it() {
    for (delete, restart) in [(false, false), (true, false), (true, true)] {
        let mut r = Room1::new(painter());
        r.model.then(Reply::Stream(says("Which style?").into_iter().map(Ok).collect()));
        let shot = r.file("private.png");
        r.owner(KIMONO, &[shot]).await;
        if delete {
            let id = r.h.env.messages.lock().iter().find(|m| m.text() == KIMONO).unwrap().id;
            r.h.env.deleted.lock().push(id);
        }
        if restart { r.restart(true).await; }
        r.owner("draw a castle", &[]).await;
        let files = all_files(&r.model.last());
        if delete { assert!(files.is_empty(), "restart {restart}: {files:?}") } else { assert_eq!(files, ["private.png"]) }
        r.agent.stop().await;
    }
}

/// A connection that the provider reports as dropped inside its stream (`mlc-providers` makes it an HTTP status) is a
/// pause like any other drop, and takes no reference away.
#[tokio::test]
async fn a_drop_that_the_provider_reports_inside_its_stream_pauses_and_keeps_the_files() {
    for c in [painter(), worker()] {
        let mut r = Room1::new(c);
        let shot = r.file("ref.png");
        for status in [500, 502, 529] {
            r.model.then(Reply::Stream(vec![Err(LlmError::Http { status, body: "Provider disconnected".into() })]));
        }
        r.owner(KIMONO, &[shot]).await;
        assert!(r.h.env.messages.lock().last().unwrap().text().contains("Paused: the provider broke off"));
        for _ in 0..3 {
            goes_on(&mut r, RESUMED_NOTICE).await;
            assert_eq!(all_files(&r.model.last()), ["ref.png"]);
        }
        r.agent.stop().await;
    }
}

/// One request fails, `who` says `line`: what the model gets then. `away`: it was asked in another channel, so the room
/// does not have its words.
async fn after_a_failure(c: ResolvedCapabilities, file: &str, away: bool, restart: bool, who: Author, line: &str) -> Vec<Turn> {
    let mut r = Room1::new(c);
    let f = r.file(file);
    r.model.then(Reply::Refuse(LlmError::Http { status: 402, body: "out of credit".into() }));
    if away {
        r.hand(Author::Human, KIMONO, &[f], MessageId::new(), Room::channel(ChannelId::new()));
        r.ends().await;
    } else {
        r.say(Author::Human, KIMONO, &[f]).await;
    }
    if restart { r.restart(true).await; }
    r.say(who, line, &[]).await;
    r.agent.stop().await;
    r.model.last()
}

#[tokio::test]
async fn an_unfinished_request_comes_back_whole_whoever_says_to_go_on() {
    for (who, line) in [(Author::System, RESUMED_NOTICE), (Author::Human, "continue")] {
        // Its words, which only the stored list still has, once.
        for c in [painter(), worker()] {
            let t = after_a_failure(c, "s.png", true, true, who, line).await;
            assert_eq!(all_words(&t).matches(KIMONO).count(), 1, "{line}: {t:?}");
            assert_eq!(all_files(&t), ["s.png"], "{line}: {t:?}");
            assert!(words(t.last().unwrap()).trim_end().contains(line), "{t:?}");
        }
        // Files that are no pictures: a PDF the model reads itself, a text file that arrives as words.
        for restart in [false, true] {
            for c in [painter(), worker()] {
                let t = after_a_failure(c, "spec.pdf", false, restart, who, line).await;
                assert_eq!(all_files(&t), ["spec.pdf"], "{line} {restart}: {t:?}");
                assert_eq!(all_words(&t).matches(KIMONO).count(), 1, "{line} {restart}: {t:?}");
            }
            for c in [painter(), worker()] {
                let t = after_a_failure(c, "brief.md", false, restart, who, line).await;
                assert_eq!(all_words(&t).matches("round ears").count(), 1, "{line} {restart}: {t:?}");
                assert_eq!(all_words(&t).matches(KIMONO).count(), 1, "{line} {restart}: {t:?}");
            }
        }
    }
}

// ─────────────────────────── several requests that waited together ───────────────────────────

fn limit() -> Reply { Reply::Refuse(LlmError::Http { status: 429, body: "slow down".into() }) }

/// These requests, asked while the agent was free, all wait behind the first one, which met a limit. Answers their ids.
async fn all_wait(r: &mut Room1, asked: &[(Author, &str, &[Attachment])]) -> Vec<MessageId> {
    holds_at_a_limit(r);
    r.model.then(limit());
    let mut ids = vec![];
    for (who, text, files) in asked {
        r.post(*who, text, files);
        ids.push(r.h.env.messages.lock().last().unwrap().id);
    }
    for _ in asked { r.ends().await; }
    assert!(hold_ends(r));
    ids
}

fn times_asked(r: &Room1, what: &str) -> usize { r.model.requests.lock().iter().filter(|q| words(q.turns.last().unwrap()).contains(what)).count() }

/// Each answer names the request it is for while it is written (the daemon reads it there), and every picture that was
/// paid for arrives, however many requests waited.
#[tokio::test]
async fn requests_that_waited_together_have_an_answer_each() {
    let mut r = Room1::new(painter());
    let names: Vec<String> = (0..45).map(|n| format!("thing{n:02}")).collect();
    let asked: Vec<(Author, &str, &[Attachment])> = names.iter().map(|n| (Author::Agent(AgentId::new()), n.as_str(), [].as_slice())).collect();
    let ids = all_wait(&mut r, &asked).await;
    let from = answers(&r).len();
    for n in &names[..44] { r.model.then(makes(&[&format!("{n}.jpg")])); }
    r.model.then(Reply::Hang(vec![]));
    r.post(Author::System, RESUMED_NOTICE, &[]);
    r.asked(1 + 45).await;
    assert_eq!(r.agent.current_input(), ids.last().copied());
    assert!(r.agent.info().state == AgentState::Thinking && r.agent.has_pending_input());
    r.agent.cancel();
    r.rests().await;
    let got = answers(&r)[from..].to_vec();
    assert_eq!(got.len(), 45);
    assert!(got[..44].iter().zip(&names).all(|(files, n)| *files == [format!("{n}.jpg")]), "{got:?}");
    r.agent.stop().await;
}

#[tokio::test]
async fn a_request_is_done_though_the_one_before_it_fails() {
    for status in [400, 402] {
        for other in [Author::Human, Author::Agent(AgentId::new())] {
            let mut r = Room1::new(painter());
            all_wait(&mut r, &[(Author::Human, "a cat", &[]), (other, "a dog", &[])]).await;
            r.model.then(Reply::Refuse(LlmError::Http { status, body: "no".into() })).then(makes(&["dog.jpg"]));
            assert!(matches!(r.say(Author::System, RESUMED_NOTICE, &[]).await, MessageStatus::Failed { .. }));
            r.rests().await;
            assert_eq!((r.model.calls(), times_asked(&r, "a dog")), (3, 1), "{:?}", r.model.last());
            assert!(!words(r.model.last().last().unwrap()).contains("a cat"), "{:?}", r.model.last());
            assert!(matches!(r.agent.info().state, AgentState::Idle));
            // The one that failed is not paid for again by itself.
            goes_on(&mut r, RESUMED_NOTICE).await;
            assert_eq!(r.model.calls(), 3);
            r.agent.stop().await;
        }
    }
    // Held again in the second: that one goes on, not the first, which failed.
    let mut r = Room1::new(painter());
    all_wait(&mut r, &[(Author::Human, "a cat", &[]), (Author::Agent(AgentId::new()), "a dog", &[]), (Author::Human, "a bird", &[])]).await;
    holds_at_a_limit(&r);
    r.model.then(Reply::Refuse(LlmError::Http { status: 400, body: "no".into() })).then(limit());
    r.say(Author::System, RESUMED_NOTICE, &[]).await;
    r.rests().await;
    assert!(hold_ends(&r));
    goes_on(&mut r, RESUMED_NOTICE).await;
    assert_eq!((times_asked(&r, "a cat"), times_asked(&r, "a dog"), times_asked(&r, "a bird")), (2, 2, 1));
    r.agent.stop().await;
}

/// mlcd is gone between the answer to one and the beginning of the next: no message says that anything was cut, only
/// what is stored does ([`was_going_on`]).
#[tokio::test]
async fn a_crash_between_two_answers_shows_in_what_is_stored() {
    let mut r = Room1::new(painter());
    all_wait(&mut r, &[(Author::Human, "a cat", &[]), (Author::Agent(AgentId::new()), "a dog", &[])]).await;
    assert!(!was_going_on(r.h.env.requests.lock().as_ref().unwrap()), "it waits for the limit");
    r.model.then(makes(&["cat.jpg"])).then(Reply::Hang(vec![]));
    r.post(Author::System, RESUMED_NOTICE, &[]);
    r.asked(3).await;
    // (Stored at the end of the first answer, and not since.)
    let between = r.h.env.requests.lock().clone();
    assert!(was_going_on(between.as_ref().unwrap()));
    r.restart(true).await;
    *r.h.env.requests.lock() = between;
    r.model.then(makes(&["dog.jpg"]));
    goes_on(&mut r, CUT_SHORT_NOTICE).await;
    assert_eq!((times_asked(&r, "a cat"), r.model.calls()), (2, 4));
    assert!(words(r.model.last().last().unwrap()).contains("a dog"));
    assert!(!was_going_on(r.h.env.requests.lock().as_ref().unwrap()));
    r.agent.stop().await;
}

#[tokio::test]
async fn stopping_the_first_of_two_ends_the_second_too() {
    let mut r = Room1::new(painter());
    all_wait(&mut r, &[(Author::Human, "a cat", &[]), (Author::Agent(AgentId::new()), "a dog", &[])]).await;
    r.model.then(Reply::Hang(vec![]));
    r.post(Author::System, RESUMED_NOTICE, &[]);
    r.asked(2).await;
    r.agent.cancel();
    r.rests().await;
    holds_at_a_limit(&r);
    r.model.then(limit());
    r.owner("a fish", &[]).await;
    assert!(hold_ends(&r));
    goes_on(&mut r, RESUMED_NOTICE).await;
    assert_eq!((r.model.calls(), times_asked(&r, "a dog")), (4, 0), "{:?}", r.model.last());
    r.agent.stop().await;
}

/// The only request the agent knows is paused; its message is deleted, or whoever asked was told that it is not done.
#[tokio::test]
async fn a_request_that_is_gone_while_it_is_paused_is_not_done() {
    for (withdrawn, restart) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut r = Room1::new(painter());
        let shot = r.file("ref.png");
        let me = Author::Agent(AgentId::new());
        let id = all_wait(&mut r, &[(me, KIMONO, &[shot])]).await[0];
        let stored = r.h.env.requests.lock().clone().unwrap();
        assert!(has_unfinished(&stored, &[]) && !has_unfinished(&stored, &[id]));
        if withdrawn {
            r.h.env.withdrawn.lock().push(id);
        } else {
            r.h.env.deleted.lock().push(id);
            r.h.env.messages.lock().retain(|m| m.id != id);
        }
        if restart { r.restart(true).await; }
        goes_on(&mut r, RESUMED_NOTICE).await;
        assert_eq!(r.model.calls(), 1, "withdrawn {withdrawn}, restart {restart}: {:?}", r.model.last());
        // Nor does the next request of the same author carry it along.
        r.say(me, "a teapot", &[]).await;
        let turns = r.model.last();
        assert!(all_files(&turns).is_empty() && !words(turns.last().unwrap()).contains(KIMONO), "{turns:?}");
        r.agent.stop().await;
    }
}

#[tokio::test]
async fn a_request_deleted_while_the_one_before_it_is_made_is_not_done() {
    let mut r = Room1::new(painter());
    let shot = r.file("private.png");
    let ids = all_wait(&mut r, &[(Author::Human, "a cat", &[]), (Author::Agent(AgentId::new()), "a dog", &[shot]), (Author::Human, "a bird", &[])]).await;
    let slow = LlmError::RateLimited { message: "wait".into(), retry_after_ms: Some(1000) };
    r.model.then(Reply::Stream(vec![Err(slow)])).then(makes(&["cat.jpg"])).then(makes(&["bird.jpg"]));
    r.post(Author::System, RESUMED_NOTICE, &[]);
    r.asked(2).await;
    r.h.env.deleted.lock().push(ids[1]);
    r.asked(4).await;
    r.rests().await;
    assert_eq!((r.model.calls(), times_asked(&r, "a dog"), times_asked(&r, "a bird")), (4, 0, 1));
    r.agent.stop().await;
}

/// The conversation has words that contain the lost ones: those are not them.
#[tokio::test]
async fn lost_words_are_not_found_in_other_words() {
    for (said, lost) in [("a cat with a hat", "a cat"), ("draw\na cat\nwith a hat", "a cat"), ("not a cat", "a cat")] {
        for c in [painter(), worker()] {
            let mut r = Room1::new(c);
            r.owner(said, &[]).await;
            r.model.then(Reply::Refuse(LlmError::Http { status: 402, body: "out".into() }));
            r.hand(Author::Human, lost, &[], MessageId::new(), Room::channel(ChannelId::new()));
            r.ends().await;
            r.restart(true).await;
            goes_on(&mut r, RESUMED_NOTICE).await;
            assert!(words(r.model.last().last().unwrap()).contains(lost), "{said}: {:?}", r.model.last());
            r.agent.stop().await;
        }
    }
    // The room has them with the name they were addressed to, and a note of the file: these are the same words.
    let mut r = Room1::new(worker());
    r.model.then(Reply::Refuse(LlmError::Http { status: 402, body: "out".into() }));
    let shot = r.file("shot.png");
    let m = r.message(Author::Human, "@pix build this", std::slice::from_ref(&shot));
    r.h.env.messages.lock().push(m.clone());
    r.hand(Author::Human, "build this", &[shot], m.id, m.room);
    r.ends().await;
    r.restart(true).await;
    goes_on(&mut r, RESUMED_NOTICE).await;
    assert_eq!(all_words(&r.model.last()).matches("build this").count(), 1, "{:?}", r.model.last());
    r.agent.stop().await;
}
