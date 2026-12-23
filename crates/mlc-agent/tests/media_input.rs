//! Images, PDFs and audio in (docs/specs/capabilities.md section 5): attachments and `read_file` go native first, else
//! through a helper that names itself, else the agent is told plainly that nobody can look; old files become notes.
mod common;

use common::*;
use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_agent::*;
use mlc_llm::mock::ScriptedChat;
use mlc_llm::*;
use mlc_protocol::capability::{resolve, HarnessServices, HelperModel};
use mlc_protocol::mention::{Delivery, MentionRole, MentionedBy};
use mlc_protocol::*;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

const VISION: &str = "Gemini 3.5 Flash (vision helper)";

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ChatEvent {
    ChatEvent::ToolCall { call_id: id.into(), name: name.into(), arguments: args.to_string() }
}
fn text(t: &str) -> ChatEvent { ChatEvent::TextDelta { text: t.into() } }
fn done(stop: StopReason) -> ChatEvent { ChatEvent::Done { stop } }

fn deliver(agent: &AgentHandle, info: &AgentInfo, text: &str, attachments: Vec<Attachment>) {
    let mentioned_by = MentionedBy { author: Author::Human, message: MessageId::new(), room: info.room, mentioned: vec![], role: MentionRole::Addressed, memory: vec![] };
    assert!(agent.send(AgentCommand::Deliver { delivery: Delivery { text: text.into(), mentioned_by, attachments }, room_label: None }));
}

fn on_model(h: &mut Harness, model: &str) { h.info.spec.model = model.into(); }

fn media_of(turn: &Turn) -> Vec<&MediaInput> {
    turn.content
        .iter()
        .filter_map(|c| match c {
            Content::Media(m) => Some(m),
            _ => None,
        })
        .collect()
}

fn text_of(turn: &Turn) -> String {
    turn.content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            Content::ToolResult { output, .. } => Some(output.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn requests(chat: &ScriptedChat) -> Vec<ChatRequest> { chat.requests.lock().unwrap().clone() }

fn last_agent_message(env: &FakeEnv) -> Message {
    let events = env.events.lock().clone();
    messages_from_events(&events).pop().expect("a message")
}

/// What the daemon resolves for the mock text model with these helpers.
fn text_model_caps(vision_helper: bool, file_text: bool) -> ResolvedCapabilities {
    let services = HarnessServices {
        vision_helper: vision_helper.then(|| HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash").with_label("Gemini 3.5 Flash")),
        file_text,
        ..Default::default()
    };
    resolve(&ProviderId::Custom("mock".into()), &ModelCaps { tools: Some(true), input_modalities: vec!["text".into()], ..Default::default() }, &services)
}

// ─────────────────────────────── attachments ─────────────────────────────────

#[tokio::test]
async fn a_native_image_lands_in_the_request_and_is_a_note_next_turn() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    let shot = h.env.media.attach("shot.png", "image/png", &png(1280, 800));
    let handle = format!("attachment:{:?}", shot.id);
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    deliver(&agent, &h.info, "what is wrong here?", vec![shot.clone()]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let reqs = requests(&chat);
    let turn = reqs[0].turns.last().unwrap();
    let media = media_of(turn);
    assert_eq!(media.len(), 1, "{turn:?}");
    assert_eq!((media[0].name.as_str(), media[0].mime.as_str()), ("shot.png", "image/png"));
    let t = text_of(turn);
    assert!(t.starts_with("what is wrong here?\n\n"), "{t}");
    assert!(t.contains(&format!("[Attached: shot.png (PNG 1280x800, 32 B), shown below; handle {handle}]")), "{t}");
    assert_eq!(h.env.media.count("attachment_media:shot.png"), 1);
    assert_eq!(h.env.media.count("perceive:"), 0, "no helper for a model that sees");
    assert!(last_agent_message(&h.env).text().contains("[media: image/png shot.png]"));

    // Next turn: the image is not sent again; a note says how to look again.
    agent.user_message("and now?");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let reqs = requests(&chat);
    assert!(reqs[1].turns.iter().all(|t| media_of(t).is_empty()), "old media is never re-sent");
    let first = text_of(&reqs[1].turns[0]);
    assert!(first.contains(&format!("[image shot.png was shown in an earlier turn and is not sent again; read_file {handle} to look at it again]")), "{first}");
    agent.stop().await;
}

#[tokio::test]
async fn a_text_only_model_gets_the_helpers_text_and_its_name() {
    let mut h = harness();
    *h.env.media.helper.lock() = Some(VISION.into());
    let shot = h.env.media.attach("shot.png", "image/png", &png(800, 600));
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    deliver(&agent, &h.info, "look", vec![shot]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let turn = requests(&chat)[0].turns.last().unwrap().clone();
    assert!(media_of(&turn).is_empty(), "the model cannot take it: {turn:?}");
    let t = text_of(&turn);
    assert!(t.contains("Described by Gemini 3.5 Flash (vision helper)"), "{t}");
    assert!(t.contains("<untrusted_file_content name=\"shot.png\">") && t.contains("A red Save button"), "{t}");
    assert_eq!(h.env.media.count("attachment_media"), 0);
    assert_eq!(h.env.media.count("perceive:shot.png"), 1);
    let m = last_agent_message(&h.env);
    assert!(
        m.parts.iter().any(|p| matches!(p, Part::ContextInjected { summary, tokens: 25 } if summary == "shot.png: described by Gemini 3.5 Flash (vision helper)")),
        "a chip shows the helper's work: {:?}",
        m.parts
    );
    agent.stop().await;
}

#[tokio::test]
async fn resolved_helpers_route_files_and_text_attachments_come_inline() {
    let mut h = harness();
    *h.env.media.caps.lock() = Some(text_model_caps(true, true));
    *h.env.media.helper.lock() = Some("text extracted by Malachite (macOS PDFKit)".into());
    let pdf = h.env.media.attach("spec.pdf", "application/pdf", b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\nbody");
    let notes = h.env.media.attach("notes.md", "text/markdown", b"# Notes\n\n- fix the </attachment> bug\n");
    let clip = h.env.media.attach("clip.mov", "video/quicktime", b"\0\0\0\x14ftypqt  ");
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    deliver(&agent, &h.info, "", vec![pdf, notes, clip]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let t = text_of(requests(&chat)[0].turns.last().unwrap());
    assert!(t.starts_with("[Attached: spec.pdf (PDF, "), "attachments alone make a turn: {t}");
    assert!(t.contains("Text extracted by Malachite (macOS PDFKit)"), "{t}");
    assert!(t.contains("<attachment name=\"notes.md\">\n# Notes"), "{t}");
    assert_eq!(t.matches("</attachment>").count(), 1, "the file cannot close its block: {t}");
    assert!(t.contains("[Attached: clip.mov (MOV, 12 B); handle attachment:") && t.contains("No model here can read this kind of file."), "{t}");
    assert_eq!(h.env.media.count("perceive:"), 1, "only the PDF needs a helper");
    agent.stop().await;
}

#[tokio::test]
async fn without_a_helper_the_agent_is_told_nobody_can_look() {
    // Nothing resolved: a helper is tried and fails.
    let mut h = harness();
    let shot = h.env.media.attach("shot.png", "image/png", &png(10, 10));
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    deliver(&agent, &h.info, "look", vec![shot]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let t = text_of(requests(&chat)[0].turns.last().unwrap());
    assert!(t.contains("Nobody can look at it: no helper is set up; do not guess what it shows."), "{t}");
    agent.stop().await;

    // Resolved Unavailable: the fix, and no helper is asked.
    let mut h = harness();
    *h.env.media.caps.lock() = Some(text_model_caps(false, false));
    let shot = h.env.media.attach("shot.png", "image/png", &png(10, 10));
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    deliver(&agent, &h.info, "look", vec![shot]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let t = text_of(requests(&chat)[0].turns.last().unwrap());
    assert!(t.contains("Nobody can look at it: Choose a vision helper in Settings → Models; do not guess what it shows."), "{t}");
    assert_eq!(h.env.media.count("perceive:"), 0);
    agent.stop().await;
}

#[tokio::test]
async fn one_request_carries_at_most_eight_files_and_a_failed_one_goes_to_the_helper() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    *h.env.media.helper.lock() = Some(VISION.into());
    let shots: Vec<Attachment> = (0..9).map(|i| h.env.media.attach(&format!("s{i}.png"), "image/png", &png(10 + i, 10))).collect();
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    deliver(&agent, &h.info, "nine", shots);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let turn = requests(&chat)[0].turns.last().unwrap().clone();
    assert_eq!(media_of(&turn).len(), mlc_protocol::media::MAX_INPUT_MEDIA_PER_REQUEST);
    let t = text_of(&turn);
    assert!(t.contains("Described by Gemini 3.5 Flash (vision helper)") && t.contains("It was not shown because this request already carries as many files as one request can."), "{t}");
    assert_eq!(h.env.media.count("attachment_media"), 8);
    assert_eq!(h.env.media.count("perceive:s8.png"), 1);

    // The model's copy cannot be made: the helper looks instead, and says why.
    h.env.media.prepare_fails.store(true, std::sync::atomic::Ordering::SeqCst);
    let shot = h.env.media.attach("broken.png", "image/png", &png(5, 5));
    deliver(&agent, &h.info, "this one", vec![shot]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let turn = requests(&chat)[1].turns.last().unwrap().clone();
    assert!(media_of(&turn).is_empty());
    let t = text_of(&turn);
    assert!(t.contains("It was not shown because it could not be prepared (the image could not be decoded).") && t.contains("A red Save button"), "{t}");
    agent.stop().await;
}

#[tokio::test]
async fn a_file_the_request_has_no_bytes_left_for_goes_to_the_helper() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    *h.env.media.helper.lock() = Some(VISION.into());
    // Three 5 MB images: two fit into one request's bytes, the third does not.
    let big = |i: u32| {
        let mut v = png(100 + i, 100);
        v.resize(5 * 1024 * 1024, 0);
        v
    };
    let shots: Vec<Attachment> = (0..3).map(|i| h.env.media.attach(&format!("big{i}.png"), "image/png", &big(i))).collect();
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    deliver(&agent, &h.info, "three", shots);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let turn = requests(&chat)[0].turns.last().unwrap().clone();
    assert_eq!(media_of(&turn).iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["big0.png", "big1.png"]);
    let t = text_of(&turn);
    let third = &t[t.find("[Attached: big2.png").expect("a note for the third")..];
    assert!(third.contains("Described by Gemini 3.5 Flash (vision helper)") && third.contains("It was not shown because this request already carries"), "{third}");
    assert!(third.contains("A red Save button"), "{third}");
    assert_eq!(h.env.media.count("perceive:"), 1, "only the one without room");
    assert_eq!(h.env.media.count("perceive:big2.png"), 1);

    // Without a helper the note says how to look at it in a later turn.
    *h.env.media.helper.lock() = None;
    let shots: Vec<Attachment> = (3..6).map(|i| h.env.media.attach(&format!("big{i}.png"), "image/png", &big(i))).collect();
    let handle = format!("attachment:{:?}", shots[2].id);
    deliver(&agent, &h.info, "three more", shots);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let turn = requests(&chat)[1].turns.last().unwrap().clone();
    assert_eq!(media_of(&turn).len(), 2);
    let t = text_of(&turn);
    assert!(t.contains(&format!("handle {handle}. It was not shown because this request already carries as many files as one request can; read_file {handle} to look at it.]")), "{t}");
    agent.stop().await;
}

#[tokio::test]
async fn helpers_look_at_the_same_time_and_stop_with_the_turn() {
    let mut h = harness();
    *h.env.media.helper.lock() = Some(VISION.into());
    *h.env.media.delay.lock() = Some(Duration::from_millis(400));
    let a = h.env.media.attach("a.png", "image/png", &png(10, 10));
    let b = h.env.media.attach("b.png", "image/png", &png(20, 20));
    let c = h.env.media.attach("c.png", "image/png", &png(30, 30));
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    let started = Instant::now();
    deliver(&agent, &h.info, "three", vec![a.clone(), b, c]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert!(started.elapsed() < Duration::from_millis(1000), "three helpers at once, not one after another: {:?}", started.elapsed());
    assert_eq!(h.env.media.count("perceive:"), 3);

    // A slow helper: cancelling the turn stops waiting for it.
    *h.env.media.delay.lock() = Some(Duration::from_secs(30));
    let started = Instant::now();
    deliver(&agent, &h.info, "again", vec![a]);
    tokio::time::sleep(Duration::from_millis(150)).await;
    agent.cancel();
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(requests(&chat).len(), 1, "nothing was asked of the model");
    agent.stop().await;
}

// ──────────────────────────────── read_file ──────────────────────────────────

#[tokio::test]
async fn read_file_of_a_png_shows_it_to_a_model_that_sees() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    h.env.files.lock().insert(h.info.workdir.join("shots/shot.png"), png(1280, 800));
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![tool_call("c1", "read_file", json!({"path": "shots/shot.png"})), done(StopReason::ToolUse)],
        vec![text("A dialog."), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("check the screenshot");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let reqs = requests(&chat);
    let last = reqs[1].turns.last().unwrap();
    match &last.content[..] {
        [Content::ToolResult { call_id, output, is_error: false }, Content::Media(m)] => {
            assert_eq!(call_id, "c1");
            assert_eq!(output, "(shot.png: PNG 1280x800, 32 B, shown below.)");
            assert_eq!(m.name, "shot.png");
        }
        other => panic!("a stub, then the image: {other:?}"),
    }
    assert_eq!(h.env.media.count("prepare_media:shot.png"), 1);
    assert_eq!(h.env.media.count("perceive:"), 0);

    // Next turn: the image is a note in the result that returned it.
    agent.user_message("thanks");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let reqs = requests(&chat);
    let turns = &reqs[2].turns;
    assert!(turns.iter().all(|t| media_of(t).is_empty()));
    let result = turns.iter().find(|t| t.content.iter().any(|c| matches!(c, Content::ToolResult { .. }))).unwrap();
    assert_eq!(
        text_of(result),
        "(shot.png: PNG 1280x800, 32 B, shown below.)\n[image shot.png was shown in an earlier turn and is not sent again; read_file shots/shot.png to look at it again]"
    );
    agent.stop().await;
}

#[tokio::test]
async fn an_agent_may_look_as_often_as_it_likes_in_one_turn() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    *h.env.media.helper.lock() = Some(VISION.into());
    let reference = h.env.media.attach("reference.png", "image/png", &png(900, 900));
    let mut steps: Vec<Vec<ChatEvent>> = vec![];
    for i in 0..14u32 {
        h.env.files.lock().insert(h.info.workdir.join(format!("look{i}.png")), png(100 + i, 100));
        steps.push(vec![tool_call(&format!("c{i}"), "read_file", json!({"path": format!("look{i}.png")})), done(StopReason::ToolUse)]);
    }
    steps.push(vec![text("It matches."), done(StopReason::EndTurn)]);
    let chat = Arc::new(ScriptedChat::new(steps));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    deliver(&agent, &h.info, "make it look like this", vec![reference]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let reqs = requests(&chat);
    let names = |r: &ChatRequest| r.turns.iter().flat_map(|t| media_of(t).into_iter().map(|m| m.name.clone()).collect::<Vec<_>>()).collect::<Vec<_>>();
    let mut rewritten = 0;
    for i in 0..14 {
        let (sent, before) = (names(&reqs[i + 1]), names(&reqs[i]));
        assert!(sent.len() <= mlc_protocol::media::MAX_INPUT_MEDIA_PER_REQUEST, "{sent:?}");
        assert_eq!(sent.last().unwrap(), &format!("look{i}.png"), "the newest picture is always seen");
        assert_eq!(sent[0], "reference.png", "what the person attached stays while pictures of the agent can go");
        rewritten += usize::from(!sent.starts_with(&before));
    }
    assert!(rewritten <= 2, "the turns before are changed seldom, for the provider's cache: {rewritten}");
    assert_eq!(h.env.media.count("perceive:"), 0, "nobody describes what the model can see");
    let all: String = reqs.last().unwrap().turns.iter().map(text_of).collect::<Vec<_>>().join("\n");
    assert!(all.contains("[image look0.png was shown here and made room for newer files; read_file look0.png to look at it again]"), "{all}");
    agent.stop().await;
}

#[tokio::test]
async fn more_files_than_one_step_shows_are_read_in_the_next() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    *h.env.media.helper.lock() = Some(VISION.into());
    let calls = (0..9u32).map(|i| {
        h.env.files.lock().insert(h.info.workdir.join(format!("p{i}.png")), png(100 + i, 100));
        tool_call(&format!("c{i}"), "read_file", json!({"path": format!("p{i}.png")}))
    });
    let chat = Arc::new(ScriptedChat::new(vec![
        calls.chain([done(StopReason::ToolUse)]).collect(),
        vec![tool_call("again", "read_file", json!({"path": "p8.png"})), done(StopReason::ToolUse)],
        vec![text("Seen."), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("look at all nine");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let reqs = requests(&chat);
    let first = reqs[1].turns.last().unwrap();
    assert_eq!(media_of(first).len(), 8);
    assert!(text_of(first).contains("(p8.png: PNG 108x100, 32 B. Not shown yet: one step shows at most 8 files or 12 MB. Read it in your next step.)"), "{}", text_of(first));
    assert_eq!(media_of(reqs[2].turns.last().unwrap())[0].name, "p8.png");
    assert_eq!(h.env.media.count("perceive:"), 0);
    agent.stop().await;
}

#[tokio::test]
async fn read_file_on_a_text_only_model_gets_the_helpers_answer() {
    let mut h = harness();
    *h.env.media.helper.lock() = Some(VISION.into());
    h.env.files.lock().insert(h.info.workdir.join("shot.png"), png(64, 64));
    let pasted = h.env.media.attach("pasted.png", "image/png", &png(32, 32));
    let handle = format!("attachment:{:?}", pasted.id);
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![
            tool_call("c1", "read_file", json!({"path": "shot.png", "question": "what does the button say?"})),
            tool_call("c2", "read_file", json!({"path": handle})),
            tool_call("c3", "read_file", json!({"path": "attachment:att_000000000000"})),
            done(StopReason::ToolUse),
        ],
        vec![text("ok"), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("what does it say?");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let last = requests(&chat)[1].turns.last().unwrap().clone();
    assert!(media_of(&last).is_empty());
    let outputs: Vec<(String, bool)> = last
        .content
        .iter()
        .filter_map(|c| match c {
            Content::ToolResult { output, is_error, .. } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert!(outputs[0].0.starts_with("(shot.png: PNG 64x64, 32 B. Described by Gemini 3.5 Flash (vision helper).)"), "{}", outputs[0].0);
    assert!(outputs[0].0.contains("A red Save button") && !outputs[0].1);
    assert!(outputs[1].0.contains("pasted.png: PNG 32x32") && outputs[1].0.contains("Described by Gemini"), "{}", outputs[1].0);
    assert!(outputs[2].1 && outputs[2].0.contains("no attachment attachment:att_000000000000"), "{}", outputs[2].0);
    assert!(h.env.media.calls().contains(&"perceive:shot.png?what does the button say?#".to_string()), "{:?}", h.env.media.calls());
    agent.stop().await;
}

#[tokio::test]
async fn read_file_without_any_route_refuses_with_the_fix() {
    let h = harness();
    *h.env.media.caps.lock() = Some(text_model_caps(false, false));
    h.env.files.lock().insert(h.info.workdir.join("shot.png"), png(64, 64));
    h.env.files.lock().insert(h.info.workdir.join("doc.pdf"), b"%PDF-1.4\n\xff\xfe".to_vec());
    let ctx = AgentCtx::from_info(&h.info);
    let env: &dyn AgentEnv = &*h.env;
    // Through `invoke_tool` (Claude Code's MCP route) nothing is shown natively and the helper is tried.
    let out = invoke_tool(env, &ctx, "read_file", json!({"path": "shot.png"})).await;
    assert!(out.is_error && out.output.contains("Nobody can look at shot.png (PNG 64x64, 32 B) for you: no helper is set up. Do not guess what it shows."), "{}", out.output);
    let out = invoke_tool(env, &ctx, "read_file", json!({"path": "doc.pdf", "pages": "1-3; rm"})).await;
    assert!(out.is_error && out.output.contains("`pages` must look like"), "{}", out.output);
    // Text is still text, whatever the name says.
    h.env.put_file("fake.png", "just words\n");
    let out = invoke_tool(env, &ctx, "read_file", json!({"path": "fake.png"})).await;
    assert_eq!(out.output, "     1\tjust words\n");
}

#[tokio::test]
async fn claude_code_hears_audio_through_read_file_over_mcp() {
    // Claude Code's own Read cannot open audio: `read_file` is offered over MCP, and the audio helper listens.
    let h = harness();
    *h.env.media.helper.lock() = Some("Gemini 3.5 Flash (audio helper)".into());
    let mut wav = b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec();
    wav.extend([0u8; 24]);
    h.env.files.lock().insert(h.info.workdir.join("memo.wav"), wav);
    assert!(tool_defs(true).iter().any(|d| d.name == "read_file"));
    let ctx = AgentCtx::from_info(&h.info);
    let out = invoke_tool(&*h.env, &ctx, "read_file", json!({"path": "memo.wav", "question": "who speaks?"})).await;
    assert!(!out.is_error && out.output.starts_with("(memo.wav: ") && out.output.contains("Gemini 3.5 Flash (audio helper)"), "{}", out.output);
    assert!(out.output.contains("A red Save button"), "the helper's words: {}", out.output);
    assert_eq!(h.env.media.count("prepare_media:"), 0, "nothing is shown natively over MCP");
    assert!(h.env.media.calls().contains(&"perceive:memo.wav?who speaks?#".to_string()), "{:?}", h.env.media.calls());
}

#[tokio::test]
async fn a_file_over_the_hard_limit_is_refused_before_it_is_read() {
    let h = harness();
    *h.env.media.helper.lock() = Some(VISION.into());
    let ctx = AgentCtx::from_info(&h.info);
    // Only its size is known here: reading it would fail with "no such file".
    let max = mlc_protocol::media::HARD_MAX_BYTES;
    h.env.media.sizes.lock().insert(h.info.workdir.join("take1.mov"), max / 4 * 7);
    let out = invoke_tool(&*h.env, &ctx, "read_file", json!({"path": "take1.mov"})).await;
    assert!(out.is_error, "{}", out.output);
    assert_eq!(out.output, "take1.mov is 350 MB; read_file reads files of up to 200 MB. Look at a part of it with the shell or a script instead.");
    h.env.media.sizes.lock().insert(h.info.workdir.join("one.bin"), max + 1);
    let out = invoke_tool(&*h.env, &ctx, "read_file", json!({"path": "one.bin"})).await;
    assert!(out.is_error && out.output.starts_with("one.bin is "), "one byte over: {}", out.output);
    assert_eq!(h.env.media.count("perceive:"), 0);
    // At the limit it is read as usual.
    h.env.media.sizes.lock().insert(h.info.workdir.join("big.log"), max);
    let out = invoke_tool(&*h.env, &ctx, "read_file", json!({"path": "big.log"})).await;
    assert!(out.output.contains("no such file"), "{}", out.output);
}

#[tokio::test]
async fn a_pdf_too_big_for_the_model_goes_to_the_helper_without_being_prepared() {
    let mut h = harness();
    // A model that reads PDFs itself, with a helper that extracts text.
    let reads_pdfs = ModelCaps { tools: Some(true), input_modalities: vec!["text".into(), "image".into(), "file".into()], vision: true, ..Default::default() };
    *h.env.media.caps.lock() = Some(resolve(&ProviderId::Custom("mock".into()), &reads_pdfs, &HarnessServices { file_text: true, ..Default::default() }));
    *h.env.media.helper.lock() = Some("Text extracted by Malachite (macOS PDFKit)".into());
    on_model(&mut h, "mock-vision");
    let mut pdf = b"%PDF-1.7\n".to_vec();
    pdf.resize(13 * 1024 * 1024, b' ');
    h.env.files.lock().insert(h.info.workdir.join("spec.pdf"), pdf);
    h.env.files.lock().insert(h.info.workdir.join("small.pdf"), b"%PDF-1.7\n%%EOF\n".to_vec());
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![tool_call("c1", "read_file", json!({"path": "spec.pdf"})), tool_call("c2", "read_file", json!({"path": "small.pdf"})), done(StopReason::ToolUse)],
        vec![text("Read."), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("read the spec");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let last = requests(&chat)[1].turns.last().unwrap().clone();
    let t = text_of(&last);
    assert!(t.contains("(spec.pdf: PDF, 13 MB. Text extracted by Malachite (macOS PDFKit). It was not shown because a model reads PDFs of up to 12 MB directly.)"), "{t}");
    assert_eq!(h.env.media.count("prepare_media:spec.pdf"), 0, "not copied to be tried");
    // A small one is still shown to the model.
    assert_eq!(h.env.media.count("prepare_media:small.pdf"), 1);
    assert_eq!(media_of(&last).len(), 1);
    agent.stop().await;
}

#[tokio::test]
async fn a_chat_agent_without_routes_refuses_read_file_of_an_image_with_the_fix() {
    let mut h = harness();
    *h.env.media.caps.lock() = Some(text_model_caps(false, false));
    h.env.files.lock().insert(h.info.workdir.join("shot.png"), png(64, 64));
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![tool_call("c1", "read_file", json!({"path": "shot.png"})), done(StopReason::ToolUse)],
        vec![text("ok"), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("look");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let last = requests(&chat)[1].turns.last().unwrap().clone();
    let t = text_of(&last);
    assert!(t.contains("Nobody can look at shot.png (PNG 64x64, 32 B) for you: Choose a vision helper in Settings → Models."), "{t}");
    assert_eq!(h.env.media.count("perceive:"), 0);
    agent.stop().await;
}

// ──────────────────────────── history and size ───────────────────────────────

#[tokio::test]
async fn a_reloaded_conversation_names_attachments_by_handle() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    let shot = h.env.media.attach("shot.png", "image/png", &png(100, 100));
    let handle = format!("attachment:{:?}", shot.id);
    let msg = |parts: Vec<Part>| Message {
        id: MessageId::new(),
        category: h.info.category,
        room: h.info.room,
        author: Author::Human,
        created_ms: 1,
        parts,
        status: MessageStatus::Complete,
        place: Default::default(),
    };
    h.env.messages.lock().push(msg(vec![Part::Text { text: "see this".into() }, Part::Attachment { attachment: shot.clone() }]));
    h.env.messages.lock().push(msg(vec![Part::Attachment { attachment: shot.clone() }]));
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("what was it?");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let turns = requests(&chat)[0].turns.clone();
    let note = format!("[Attached: shot.png (PNG, 32 B), handle {handle}; not shown again, read_file it to look at it]");
    assert_eq!(turns[0], Turn::user(format!("see this\n\n{note}")));
    assert_eq!(turns[1], Turn::user(note), "an attachment alone still makes a turn");
    assert!(turns.iter().all(|t| media_of(t).is_empty()), "history never re-sends files");
    assert_eq!(h.env.media.count("attachment_media"), 0);
    agent.stop().await;
}

#[tokio::test]
async fn a_big_image_does_not_blow_up_the_prompt_estimate() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    // 3 MB: about a million tokens if counted as base64, 900 by its own estimate.
    let mut big = png(1568, 1000);
    big.resize(3_000_000, 7);
    let shot = h.env.media.attach("big.png", "image/png", &big);
    for i in 0..6 {
        let m = Message {
            id: MessageId::new(),
            category: h.info.category,
            room: h.info.room,
            author: Author::Human,
            created_ms: i,
            parts: vec![Part::Text { text: format!("earlier message {i}") }],
            status: MessageStatus::Complete,
            place: Default::default(),
        };
        h.env.messages.lock().push(m);
    }
    let chat = Arc::new(ScriptedChat::echo());
    let opts = AgentOptions { context_window: Some(10_000), repo_map_budget: Some(0), ..Default::default() };
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone(), opts);
    deliver(&agent, &h.info, "look", vec![shot]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let reqs = requests(&chat);
    assert_eq!(reqs.len(), 1, "no compaction request: {:?}", reqs.iter().map(|r| r.system.chars().take(60).collect::<String>()).collect::<Vec<_>>());
    assert_eq!(media_of(reqs[0].turns.last().unwrap()).len(), 1);
    let est: u32 = reqs[0].turns.iter().map(estimate_turn_tokens).sum();
    assert!(est < 2_000, "{est}");
    agent.stop().await;
}

// ──────────────────────────── tools not offered ──────────────────────────────

#[tokio::test]
async fn a_tool_that_was_not_offered_is_refused_and_nothing_runs() {
    let mut h = harness();
    let mut caps = text_model_caps(false, true);
    for item in caps.items.iter_mut().filter(|i| i.cap == Capability::WebSearch) {
        item.resolution = Resolution::Native { via: Some("WebSearch".into()) };
    }
    *h.env.media.caps.lock() = Some(caps);
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![
            tool_call("c1", "web_search", json!({"query": "rust"})),
            tool_call("c2", "frobnicate", json!({})),
            tool_call("c3", "bash", json!({"command": "ls"})),
            done(StopReason::ToolUse),
        ],
        vec![text("ok"), done(StopReason::EndTurn)],
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("search");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let last = requests(&chat)[1].turns.last().unwrap().clone();
    let outputs: Vec<(String, bool)> = last
        .content
        .iter()
        .filter_map(|c| match c {
            Content::ToolResult { output, is_error, .. } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(outputs[0], ("Not run: `web_search` is not offered to you. Use your own WebSearch.".to_string(), true));
    assert!(outputs[1].1 && outputs[1].0.starts_with("Not run: `frobnicate` is not one of your tools. Your tools: read_file, "), "{}", outputs[1].0);
    assert!(!outputs[2].1, "an offered tool still runs: {}", outputs[2].0);
    assert_eq!(h.env.exec_log.lock().clone(), vec!["ls".to_string()], "only the offered call ran");
    // The owner sees the refused call and its answer.
    let m = last_agent_message(&h.env);
    assert!(m.parts.iter().any(|p| matches!(p, Part::ToolResult { call_id, is_error: true, .. } if call_id == "c1")));
    agent.stop().await;
}

// ───────────────────────────── Claude Code route ─────────────────────────────

/// What a session was sent: the text and the files of each message.
type Sent = Arc<parking_lot::Mutex<Vec<(String, Vec<MediaInput>)>>>;

struct MediaSession {
    sent: Sent,
}

#[async_trait::async_trait]
impl AgentSession for MediaSession {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> { self.send_with_media(text, vec![]).await }
    async fn send_with_media(&self, text: String, media: Vec<MediaInput>) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        self.sent.lock().push((text, media));
        let evs = vec![AgentEvent::TextDelta { text: "seen".into() }, AgentEvent::TurnDone { error: None }];
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

struct ClaudeLike {
    cfgs: parking_lot::Mutex<Vec<AgentSessionConfig>>,
    sent: Sent,
}

#[async_trait::async_trait]
impl AgentBackend for ClaudeLike {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        let caps = ModelCaps { tools: Some(true), vision: true, input_modalities: vec!["text".into(), "image".into(), "file".into()], ..Default::default() };
        Ok(vec![ModelInfo { provider: ProviderId::ClaudeCode, id: "mock".into(), display_name: "Claude".into(), context_window: 200_000, supports_reasoning: true, caps }])
    }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        self.cfgs.lock().push(cfg);
        Ok(Box::new(MediaSession { sent: self.sent.clone() }))
    }
}

#[tokio::test]
async fn claude_code_gets_images_inline_and_other_files_as_paths() {
    let mut h = harness();
    *h.env.media.helper.lock() = Some("Whisper (audio helper)".into());
    let shot = h.env.media.attach("shot.png", "image/png", &png(1280, 800));
    let pdf = h.env.media.attach("spec.pdf", "application/pdf", b"%PDF-1.7\n\xff");
    let voice = h.env.media.attach("voice.mp3", "audio/mpeg", b"ID3\x04\0\0\0\0\0\0\xff\xfb");
    let backend = Arc::new(ClaudeLike { cfgs: Default::default(), sent: Default::default() });
    let agent = spawn_agent_with(h.info.clone(), Backend::Agent(backend.clone()), h.env.clone(), AgentOptions { repo_map_budget: Some(0), ..Default::default() });
    deliver(&agent, &h.info, "review these", vec![shot, pdf, voice]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let inbox = format!("/fake/inbox/{}", h.info.id);
    assert_eq!(backend.cfgs.lock()[0].extra_read_dirs, vec![std::path::PathBuf::from(&inbox)], "Read may open the inbox");
    let (text, media) = backend.sent.lock()[0].clone();
    assert_eq!(media.len(), 1, "only the image goes inline");
    assert_eq!(media[0].name, "shot.png");
    assert!(text.starts_with("review these\n\n"), "{text}");
    assert!(text.contains(&format!("[Attached: shot.png (PNG 1280x800, 32 B), shown below; file {inbox}/shot.png; handle attachment:")), "{text}");
    assert!(text.contains(&format!("[Attached: spec.pdf (PDF, 10 B): open it with Read at {inbox}/spec.pdf; handle attachment:")), "{text}");
    assert!(text.contains("Transcribed by Whisper (audio helper)") && text.contains("<untrusted_file_content name=\"voice.mp3\">"), "{text}");
    assert_eq!(h.env.media.count("perceive:"), 1, "only the audio needed a helper");
    assert_eq!(h.env.media.count("file:"), 3, "every file is saved where Read opens it");

    // A message without files goes through plain `send` (no media).
    agent.user_message("thanks");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(backend.sent.lock()[1], ("thanks".to_string(), vec![]));
    agent.stop().await;
}

// ──────────────────────────────── the Chordinator ────────────────────────────────

#[tokio::test]
async fn the_chordinator_on_claude_code_is_never_sent_to_a_tool_it_lacks() {
    // Started without Read and not offered read_file: images still go with the message, a PDF arrives as the helper's
    // text, nothing is saved for a Read it does not have, and the way to look again goes through a worker.
    let mut h = harness();
    h.info.spec.name = "chordinator".into();
    *h.env.media.helper.lock() = Some("text extracted by Malachite (macOS PDFKit)".into());
    let shot = h.env.media.attach("shot.png", "image/png", &png(1280, 800));
    let pdf = h.env.media.attach("spec.pdf", "application/pdf", b"%PDF-1.7\n\xff");
    let handle = format!("attachment:{:?}", pdf.id);
    let backend = Arc::new(ClaudeLike { cfgs: Default::default(), sent: Default::default() });
    let agent = spawn_agent_with(h.info.clone(), Backend::Agent(backend.clone()), h.env.clone(), AgentOptions { repo_map_budget: Some(0), ..Default::default() });
    deliver(&agent, &h.info, "who should take these?", vec![shot, pdf]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let (text, media) = backend.sent.lock()[0].clone();
    assert_eq!(media.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["shot.png"], "the image still goes inline");
    assert!(text.contains("[Attached: shot.png (PNG 1280x800, 32 B), shown below; handle attachment:"), "{text}");
    assert!(text.contains("Text extracted by Malachite (macOS PDFKit)"), "the PDF is read for it: {text}");
    assert!(text.contains(&format!("for more, a worker can read_file {handle} with `pages`")), "{text}");
    assert!(!text.contains("Read at") && !text.contains("/fake/inbox") && !text.contains("; read_file"), "no tool it lacks: {text}");
    assert_eq!(h.env.media.count("file:"), 0, "nothing is saved for a Read it does not have");
    agent.stop().await;
}

#[tokio::test]
async fn the_chordinator_in_the_chat_loop_is_told_a_worker_can_look_again() {
    let mut h = harness();
    h.info.spec.name = "chordinator".into();
    on_model(&mut h, "mock-vision");
    let shot = h.env.media.attach("shot.png", "image/png", &png(1280, 800));
    let handle = format!("attachment:{:?}", shot.id);
    let chat = Arc::new(ScriptedChat::echo());
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    deliver(&agent, &h.info, "what is this?", vec![shot]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(media_of(requests(&chat)[0].turns.last().unwrap()).len(), 1, "it sees the image itself");

    agent.user_message("and now?");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let first = text_of(&requests(&chat)[1].turns[0]);
    assert!(
        first.contains(&format!("[image shot.png was shown in an earlier turn and is not sent again; a worker can read_file {handle} to look at it again]")),
        "{first}"
    );
    agent.stop().await;
}

// ─────────────────────────── a model that makes images ───────────────────────

const HORNS: &str = "Make one image. Draw a pair of small curled lamb horns";
const KIMONO: &str = "use the reference: only the body and the kimono";
const HORNS_MADE: &str =
    "[Malachite: image-1.jpg was made and sent for the request above; that request is finished. This line is a record, not an answer: a new request needs a new file.]";

/// What the daemon resolves for a model that writes text and images.
fn image_maker(tools: Option<bool>) -> ResolvedCapabilities {
    let both = || vec!["text".to_string(), "image".to_string()];
    let caps = ModelCaps { tools, vision: true, input_modalities: both(), output_modalities: both(), ..Default::default() };
    resolve(&ProviderId::Custom("mock".into()), &caps, &HarnessServices::default())
}

fn makes(name: &str) -> Vec<ChatEvent> {
    vec![ChatEvent::Media { mime: "image/jpeg".into(), name: Some(name.into()), data: vec![0xff, 0xd8, 0xff, 1] }, done(StopReason::EndTurn)]
}

/// The owner's room: another agent asks for horns, the answer is a file without a word. Then `next` with `files`.
/// Returns the requests; `reload`: the first exchange comes from the stored messages.
async fn after_the_horns(caps: ResolvedCapabilities, reload: bool, next: &str, files: &[(&str, u32)]) -> (AgentId, Vec<ChatRequest>) {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    *h.env.media.caps.lock() = Some(caps);
    let other = AgentId::new();
    let atts: Vec<Attachment> = files.iter().map(|(n, w)| h.env.media.attach(n, "image/png", &png(*w, 100))).collect();
    let mut scripts = vec![makes("image-1.jpg"), makes("image-2.jpg")];
    if reload {
        let made = h.env.media.attach("image-1.jpg", "image/jpeg", &[0xff, 0xd8, 0xff, 1]);
        for (author, parts) in [(Author::Agent(other), vec![Part::Text { text: HORNS.into() }]), (Author::Agent(h.info.id), vec![Part::Attachment { attachment: made }])] {
            let m = Message {
                id: MessageId::new(),
                category: h.info.category,
                room: h.info.room,
                author,
                created_ms: 1,
                parts,
                status: MessageStatus::Complete,
                place: Default::default(),
            };
            h.env.messages.lock().push(m);
        }
        scripts.remove(0);
    }
    let chat = Arc::new(ScriptedChat::new(scripts));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    if !reload {
        let mentioned_by = MentionedBy { author: Author::Agent(other), message: MessageId::new(), room: h.info.room, mentioned: vec![], role: MentionRole::Addressed, memory: vec![] };
        assert!(agent.send(AgentCommand::Deliver { delivery: Delivery { text: HORNS.into(), mentioned_by, attachments: vec![] }, room_label: None }));
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    }
    deliver(&agent, &h.info, next, atts);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    agent.stop().await;
    (other, requests(&chat))
}

#[tokio::test]
async fn an_image_model_gets_a_request_with_its_own_picture_alone() {
    for reload in [false, true] {
        let (_, reqs) = after_the_horns(image_maker(Some(false)), reload, KIMONO, &[("ref.png", 832)]).await;
        let turns = &reqs.last().unwrap().turns;
        assert_eq!(turns.len(), 1, "reload {reload}: {turns:?}");
        let t = text_of(&turns[0]);
        assert!(t.starts_with(KIMONO) && t.contains("[Attached: ref.png (PNG 832x100, 32 B), shown below;"), "{t}");
        assert_eq!(media_of(&turns[0]).iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["ref.png"]);
    }
}

#[tokio::test]
async fn several_references_are_each_named_in_the_request() {
    let (_, reqs) = after_the_horns(image_maker(Some(false)), false, KIMONO, &[("body.png", 300), ("kimono.png", 400)]).await;
    let turns = &reqs[1].turns;
    assert_eq!(turns.len(), 1, "{turns:?}");
    let t = text_of(&turns[0]);
    assert!(t.contains("[Attached: body.png (PNG 300x100, 32 B), shown below;") && t.contains("[Attached: kimono.png (PNG 400x100, 32 B), shown below;"), "{t}");
    assert_eq!(media_of(&turns[0]).iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["body.png", "kimono.png"]);
}

#[tokio::test]
async fn a_follow_up_without_a_picture_keeps_the_words_and_gets_the_last_picture() {
    let mut seen = vec![];
    for reload in [false, true] {
        let (other, reqs) = after_the_horns(image_maker(Some(false)), reload, "make it bluer", &[]).await;
        let turns = reqs.last().unwrap().turns.clone();
        let asked = Turn::user(format!("[Message from agent {other}]\n{HORNS}"));
        assert_eq!(turns[..2], [asked, Turn::assistant(HORNS_MADE)], "reload {reload}");
        assert_eq!((turns.len(), media_of(&turns[2]).iter().map(|m| m.name.as_str()).collect::<Vec<_>>()), (3, vec!["image-1.jpg"]), "reload {reload}");
        assert!(text_of(&turns[2]).starts_with("make it bluer\n\n[Attached: image-1.jpg, the last picture you made here."), "{turns:?}");
        seen.push(turns[1..].to_vec());
    }
    assert_eq!(seen[0], seen[1], "the same words live and reloaded");
}

#[tokio::test]
async fn a_model_with_tools_or_unknown_tools_keeps_the_conversation() {
    for tools in [Some(true), None] {
        let (_, reqs) = after_the_horns(image_maker(tools), false, KIMONO, &[("ref.png", 832)]).await;
        let turns = &reqs[1].turns;
        assert_eq!(turns.len(), 3, "{turns:?}");
        assert_eq!(turns[1], Turn::assistant(HORNS_MADE));
        assert_eq!(media_of(&turns[2]).len(), 1);
    }
}

#[tokio::test]
async fn a_text_model_without_tools_keeps_the_conversation_as_it_was() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    let caps = ModelCaps { tools: Some(false), vision: true, input_modalities: vec!["text".into(), "image".into()], output_modalities: vec!["text".into()], ..Default::default() };
    *h.env.media.caps.lock() = Some(resolve(&ProviderId::Custom("mock".into()), &caps, &HarnessServices::default()));
    let shot = h.env.media.attach("shot.png", "image/png", &png(10, 10));
    let chat = Arc::new(ScriptedChat::new(vec![vec![text("Hello."), done(StopReason::EndTurn)], vec![text("A dot."), done(StopReason::EndTurn)]]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("hi");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    deliver(&agent, &h.info, "what is it?", vec![shot]);
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let turns = requests(&chat)[1].turns.clone();
    assert_eq!(turns[..2], [Turn::user("hi"), Turn::assistant("Hello.")]);
    assert_eq!((turns.len(), media_of(&turns[2]).len()), (3, 1));
    agent.stop().await;
}

#[tokio::test]
async fn an_answer_that_failed_without_a_file_is_not_called_finished() {
    let mut h = harness();
    on_model(&mut h, "mock-vision");
    let m = |author, parts, status| Message { id: MessageId::new(), category: h.info.category, room: h.info.room, author, created_ms: 1, parts, status, place: Default::default() };
    let asked = m(Author::Human, vec![Part::Text { text: HORNS.into() }], MessageStatus::Complete);
    let failed = m(Author::Agent(h.info.id), vec![], MessageStatus::Failed { error: "refused".into() });
    let cancelled = m(Author::Agent(h.info.id), vec![], MessageStatus::Cancelled);
    h.env.messages.lock().extend([asked, failed, cancelled]);
    // An image model is told the old request is not open; it can still be asked for again. Others see it as it was.
    let closed = format!("{HORNS}\n\n[Malachite: the request above got no answer and is closed. Do it only if a later message asks to try it again or to continue.]");
    for (tools, first) in [(Some(false), closed.as_str()), (None, HORNS), (Some(true), HORNS)] {
        *h.env.media.caps.lock() = Some(image_maker(tools));
        let chat = Arc::new(ScriptedChat::echo());
        let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
        agent.user_message("again");
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
        assert_eq!(requests(&chat)[0].turns, [Turn::user(first), Turn::user("again")], "tools {tools:?}");
        agent.stop().await;
        h.env.messages.lock().truncate(3);
    }
}
