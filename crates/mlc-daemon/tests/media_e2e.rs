//! Media out, end to end through the chat loop with a scripted model (docs/specs/skills.md section 11; package D2).
//! `media_out.rs` covers the Claude Code route (`InvokeTool`); this covers an agent's own turn: `send_media`,
//! `convert_media` round trips with whatever converters this machine really has (the test says which and skips
//! what cannot run), and files a model produced itself (`ChatEvent::Media`).

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_llm::mock::ScriptedChat;
use mlc_llm::{Backend, ChatEvent, StopReason};
use mlc_protocol::media::{MAX_ITEMS_PER_REPLY, pcm16_to_wav};
use mlc_protocol::*;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(60);

/// A 1x1 PNG, built by hand.
fn tiny_png() -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for b in data {
            c ^= *b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }
    fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = (body.len() as u32).to_be_bytes().to_vec();
        let mut i = kind.to_vec();
        i.extend_from_slice(body);
        v.extend_from_slice(&i);
        v.extend_from_slice(&crc(&i).to_be_bytes());
        v
    }
    let raw = [0u8, 200, 40, 40];
    let mut z = vec![0x78, 0x01, 1, 4, 0, !4u8, 0xFF];
    z.extend_from_slice(&raw);
    let (mut a, mut b) = (1u32, 0u32);
    for x in raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]));
    out.extend(chunk(b"IDAT", &z));
    out.extend(chunk(b"IEND", &[]));
    out
}

/// Half a second of a 440 Hz tone, 16 kHz mono.
fn tone_wav() -> Vec<u8> {
    let pcm: Vec<u8> = (0..8000).flat_map(|i| ((((i as f32) * 440.0 * std::f32::consts::TAU / 16000.0).sin() * 8000.0) as i16).to_le_bytes()).collect();
    pcm16_to_wav(&pcm, 16000, 1)
}

fn tool(call_id: &str, name: &str, args: serde_json::Value) -> Vec<ChatEvent> {
    vec![ChatEvent::ToolCall { call_id: call_id.into(), name: name.into(), arguments: args.to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }]
}

fn say(text: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: text.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

async fn turn_done(rx: &mut broadcast::Receiver<Event>, room: Room) {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(Event::MessageFinished { room: r, .. }) if r == room => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.expect("timed out waiting for the turn to end");
}

async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 200 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

fn tool_results(msgs: &[Message]) -> Vec<(String, bool)> {
    msgs.iter().flat_map(|m| m.parts.iter()).filter_map(|p| if let Part::ToolResult { output, is_error, .. } = p { Some((output.clone(), *is_error)) } else { None }).collect()
}

fn attachments(msgs: &[Message]) -> Vec<Attachment> {
    msgs.iter().flat_map(|m| m.parts.iter()).filter_map(|p| if let Part::Attachment { attachment } = p { Some(attachment.clone()) } else { None }).collect()
}

async fn bytes_of(c: &Client, a: &Attachment) -> Vec<u8> {
    let (path, size) = c.read_attachment(a.id.clone()).await.unwrap();
    let data = std::fs::read(path).unwrap();
    assert_eq!(data.len() as u64, size);
    data
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_sends_converts_and_receives_files_in_its_own_turn() {
    let home = tempfile::Builder::new().prefix("mlcmediae2e").tempdir().unwrap();
    // SAFETY: single-test binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let project = home.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), "# demo\n").unwrap();

    let many: Vec<ChatEvent> = (0..MAX_ITEMS_PER_REPLY + 3).map(|i| ChatEvent::Media { mime: "image/png".into(), name: Some(format!("gen-{i}.png")), data: tiny_png() }).collect();
    let mut produced = vec![
        ChatEvent::TextDelta { text: "Here is what I made.".into() },
        ChatEvent::Media { mime: "image/png".into(), name: Some("made.png".into()), data: tiny_png() },
        ChatEvent::Media { mime: "audio/wav".into(), name: None, data: tone_wav() },
    ];
    produced.push(ChatEvent::Done { stop: StopReason::EndTurn });
    let mut flood = many;
    flood.push(ChatEvent::Done { stop: StopReason::EndTurn });

    let mut s = ScriptedChat::new(vec![
        tool("m1", "send_media", json!({"path": "shot.png", "caption": "the **first** shot"})),
        tool("m2", "convert_media", json!({"input": "shot.png", "output": "out/shot.jpg"})),
        tool("m3", "convert_media", json!({"input": "out/shot.jpg", "output": "out/back.png"})),
        tool("m4", "send_media", json!({"path": "fake.png"})),
        tool("m5", "send_media", json!({"path": "link-out"})),
        tool("m6", "convert_media", json!({"input": "tone.wav", "output": "out/tone.flac"})),
        tool("m7", "convert_media", json!({"input": "fake.png", "output": "out/fake.jpg"})),
        say("All sent."),
        produced,
        flood,
    ]);
    s.provider = ProviderId::Custom("scripted".into());
    let s = Arc::new(s);

    let mut cfg = DaemonConfig::with_data_dir(home.path().join("h"));
    cfg.extra_backends = vec![Backend::Chat(s.clone())];
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.allow_network = false;
    cfg.sandbox = Path::new("/usr/bin/sandbox-exec").exists();
    cfg.claude_binary = Some(home.path().join("no-claude-here"));
    cfg.chordinator = false;
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "media-e2e").await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let mut events = c.events();

    let Response::MediaTools(tools) = c.call(Request::MediaTools).await.unwrap() else { panic!("media tools") };
    eprintln!("converters on this machine: {}", tools.summary());
    let can_images = tools.find(MediaEngine::Magick).is_some() || tools.find(MediaEngine::Sips).is_some() || tools.find(MediaEngine::Ffmpeg).is_some();
    let can_audio = tools.find(MediaEngine::Ffmpeg).is_some();

    let Response::Category(cat) = c.call(Request::CreateCategory { name: "media".into(), root: project.clone() }).await.unwrap() else { panic!() };
    let spec = AgentSpec { name: "Artist".into(), provider: "custom:scripted".parse().unwrap(), model: String::new(), system_prompt: None, permission_mode: PermissionMode::WorkspaceWrite, reasoning_effort: None, tuning: Default::default() };
    let Response::Agent(agent) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    let work = &agent.workdir;
    std::fs::write(work.join("shot.png"), tiny_png()).unwrap();
    std::fs::write(work.join("fake.png"), "this is only text, not a picture\n").unwrap();
    std::fs::write(work.join("tone.wav"), tone_wav()).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", work.join("link-out")).unwrap();

    // The model saw the tools.
    c.call(Request::SendMessage { room: agent.room, text: "make some pictures".into() }).await.unwrap();
    turn_done(&mut events, agent.room).await;
    let offered: Vec<String> = s.requests.lock().unwrap()[0].tools.iter().map(|t| t.name.clone()).collect();
    for t in ["send_media", "convert_media"] {
        assert!(offered.contains(&t.to_string()), "{t} offered: {offered:?}");
    }

    let msgs = history(&c, agent.room).await;
    let r = tool_results(&msgs);
    assert_eq!(r.len(), 7, "{r:#?}");

    // send_media: sniffed mime, size, the caption in the message
    assert!(!r[0].1 && r[0].0.starts_with("Sent shot.png (image/png, "), "{}", r[0].0);
    assert!(msgs.iter().any(|m| m.text().contains("the **first** shot") && m.parts.iter().any(|p| matches!(p, Part::Attachment { attachment } if attachment.name == "shot.png"))), "the caption comes with the file");
    // a text file named .png is a text file: the name is not trusted
    assert!(!r[3].1 && r[3].0.contains("text/plain") && !r[3].0.contains("image/png"), "{}", r[3].0);
    // a link out of the working copy is refused and nothing was posted for it
    assert!(r[4].1, "{}", r[4].0);
    assert!(attachments(&msgs).iter().all(|a| !a.name.contains("link-out") && !a.name.contains("hosts")));

    // convert_media round trip with the converters that exist
    if can_images {
        assert!(!r[1].1 && r[1].0.contains("Converted shot.png") && r[1].0.contains("Used "), "{}", r[1].0);
        assert!(!r[2].1, "{}", r[2].0);
        let jpg = std::fs::read(work.join("out/shot.jpg")).unwrap();
        assert!(jpg.starts_with(&[0xFF, 0xD8, 0xFF]), "a real jpeg");
        let png = std::fs::read(work.join("out/back.png")).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "and back to a real png");
        let names: Vec<String> = attachments(&msgs).iter().map(|a| a.name.clone()).collect();
        assert!(names.contains(&"shot.jpg".to_string()) && names.contains(&"back.png".to_string()), "both results are in the chat: {names:?}");
        let a = attachments(&msgs).into_iter().find(|a| a.name == "shot.jpg").unwrap();
        assert_eq!(a.mime, "image/jpeg");
        assert_eq!(bytes_of(&c, &a).await, jpg, "the chat holds the converted bytes");
        // converting something that is not an image fails with a reason (the sniffed type decides, not the name)
        assert!(r[6].1, "{}", r[6].0);
    } else {
        assert!(r[1].1 && r[1].0.contains("no converters found"), "{}", r[1].0);
    }
    if can_audio {
        assert!(!r[5].1, "{}", r[5].0);
        let flac = std::fs::read(work.join("out/tone.flac")).unwrap();
        assert!(flac.starts_with(b"fLaC"), "a real flac");
        let a = attachments(&msgs).into_iter().find(|a| a.name == "tone.flac").expect("the audio is in the chat");
        assert!(a.mime.starts_with("audio/"), "{}", a.mime);
    } else {
        assert!(r[5].1, "{}", r[5].0);
    }
    // nothing the agent did can write outside its working copy
    assert!(!home.path().join("h/out").exists());

    // The model's own files: an image and a sound become attachments of its message, in order, and never the turn's text.
    c.call(Request::SendMessage { room: agent.room, text: "now make something yourself".into() }).await.unwrap();
    turn_done(&mut events, agent.room).await;
    let msgs = history(&c, agent.room).await;
    let made: Vec<Attachment> = attachments(&msgs).into_iter().filter(|a| a.name == "made.png" || a.mime == "audio/wav").collect();
    assert_eq!(made.len(), 2, "{made:?}");
    assert_eq!(made[0].mime, "image/png");
    assert_eq!(bytes_of(&c, &made[0]).await, tiny_png());
    assert!(bytes_of(&c, &made[1]).await.starts_with(b"RIFF"), "a wav");
    assert!(!made[1].name.is_empty(), "a file without a name still gets one");
    assert!(msgs.iter().any(|m| m.text().contains("Here is what I made.")));

    // A model that floods the chat is cut at the per-reply limit.
    let before = attachments(&history(&c, agent.room).await).len();
    c.call(Request::SendMessage { room: agent.room, text: "more please".into() }).await.unwrap();
    turn_done(&mut events, agent.room).await;
    let after = attachments(&history(&c, agent.room).await);
    assert_eq!(after.len() - before, MAX_ITEMS_PER_REPLY, "at most {MAX_ITEMS_PER_REPLY} files per reply");
    // the produced files were not fed back to the model, only a line that says they were made
    let dump = format!("{:?}", s.requests.lock().unwrap().last().unwrap().turns);
    assert!(!dump.contains("Media("), "generated files are not part of the conversation");
    assert!(dump.contains("[Malachite: made.png, ") && dump.contains(" were made and sent for the request above"), "{dump}");
    d.shutdown().await;
}
