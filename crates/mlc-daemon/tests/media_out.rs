//! Media out through the daemon (docs/specs/skills.md section 11): `send_media` and `convert_media` over
//! `InvokeTool` (the Claude Code route), the converter list, and what lands in the chat and the attachment store.
//! Real `sips` / `ffmpeg` run in the real sandbox when they exist; the test skips that part otherwise.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::json;
use std::sync::Arc;

async fn call(c: &Client, req: Request) -> Response { c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

async fn tool(c: &Client, agent: AgentId, name: &str, input: serde_json::Value) -> ToolOutput {
    match call(c, Request::InvokeTool { agent, name: name.into(), input }).await {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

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

#[tokio::test]
async fn agents_show_and_convert_files_and_the_chat_gets_them() {
    let home = tempfile::Builder::new().prefix("mlcmediaout").tempdir().unwrap();
    // SAFETY: single-test binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let project = home.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("notes.txt"), "base\n").unwrap();

    let mut cfg = DaemonConfig::with_data_dir(home.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.allow_network = false;
    // The real sandbox where this machine has one (the unit tests cover the unsandboxed paths).
    cfg.sandbox = std::path::Path::new("/usr/bin/sandbox-exec").exists();
    cfg.claude_binary = Some(home.path().join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "media-test").await.unwrap();
    let mut events = d.subscribe();

    // The daemon advertises it, and reports the converters it found.
    let Response::Hello { build, .. } = call(&c, Request::Hello { client: "t".into(), protocol_version: PROTOCOL_VERSION, build: None }).await else { panic!("hello") };
    assert!(build.expect("build").provides(mlc_protocol::build::caps::MEDIA_V1));
    let Response::MediaTools(tools) = call(&c, Request::MediaTools).await else { panic!("media tools") };
    let sips = std::path::Path::new("/usr/bin/sips").exists();
    assert_eq!(tools.find(MediaEngine::Sips).is_some(), sips, "{}", tools.summary());
    assert_eq!(tools.find(MediaEngine::Magick).is_some(), ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].iter().any(|d| std::path::Path::new(d).join("magick").exists()));

    let Response::Category(cat) = call(&c, Request::CreateCategory { name: "media".into(), root: project.clone() }).await else { panic!("category") };
    let spec = AgentSpec {
        name: "Ann".into(),
        provider: "custom:mock".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) = call(&c, Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await else {
        panic!("agent")
    };
    let work = d.workdir(cat.id, agent.id);
    std::fs::write(work.join("shot.png"), tiny_png()).unwrap();
    while events.try_recv().is_ok() {}

    // send_media: stored, answered, and posted as the agent's message with the caption first.
    let o = tool(&c, agent.id, "send_media", json!({"path": "shot.png", "caption": "the shot"})).await;
    assert!(!o.is_error && o.output.starts_with("Sent shot.png (image/png, "), "{o:?}");
    let msg = loop {
        match events.try_recv().expect("the agent's message") {
            Event::MessageCreated(m) if m.author == Author::Agent(agent.id) && m.parts.iter().any(|p| matches!(p, Part::Attachment { .. })) => break m,
            _ => {}
        }
    };
    assert_eq!(msg.room, agent.room);
    let [Part::Text { text }, Part::Attachment { attachment }] = &msg.parts[..] else { panic!("{:?}", msg.parts) };
    assert_eq!((text.as_str(), attachment.mime.as_str()), ("the shot", "image/png"));
    let (path, size) = c.read_attachment(attachment.id.clone()).await.unwrap();
    assert_eq!(std::fs::read(path).unwrap().len() as u64, size);
    // Noted for its category at once, so its handle works for the category's agents without a search of the rooms.
    let mark = |id: &mlc_protocol::attachment::AttachmentId| home.path().join("h/attachments/categories").join(cat.id.to_string()).join(id.as_str());
    assert!(mark(&attachment.id).is_file(), "the category's note of {}", attachment.id.as_str());

    // Refusals are tool errors, never a post.
    for p in ["../notes.txt", "/etc/hosts", "missing.png"] {
        let o = tool(&c, agent.id, "send_media", json!({"path": p})).await;
        assert!(o.is_error, "{p}: {o:?}");
    }
    while let Ok(ev) = events.try_recv() {
        assert!(!matches!(ev, Event::MessageCreated(m) if m.author == Author::Agent(agent.id)), "a refusal posts nothing");
    }

    // convert_media with whatever is really installed.
    let o = tool(&c, agent.id, "convert_media", json!({"input": "shot.png", "output": "out/shot.jpg"})).await;
    if tools.tools.is_empty() {
        assert!(o.is_error && o.output.contains("no converters found"), "{o:?}");
    } else {
        assert!(!o.is_error, "{o:?}");
        assert!(o.output.contains("Converted shot.png") && o.output.contains("Used "), "{o:?}");
        let jpg = std::fs::read(work.join("out/shot.jpg")).unwrap();
        assert!(jpg.starts_with(&[0xFF, 0xD8, 0xFF]), "a real jpeg");
        let conv = loop {
            match events.try_recv().expect("the converted file is posted") {
                Event::MessageCreated(m) if m.parts.iter().any(|p| matches!(p, Part::Attachment { attachment } if attachment.name == "shot.jpg")) => break m,
                _ => {}
            }
        };
        assert_eq!(conv.author, Author::Agent(agent.id));
        let converted = conv.parts.iter().find_map(|p| match p {
            Part::Attachment { attachment } => Some(attachment.id.clone()),
            _ => None,
        });
        assert!(mark(&converted.expect("the converted file")).is_file(), "the converted file is noted for its category too");
    }
    // A bad request never reaches a converter.
    let o = tool(&c, agent.id, "convert_media", json!({"input": "shot.png", "output": "../escape.jpg"})).await;
    assert!(o.is_error);
    assert!(!home.path().join("h").join("escape.jpg").exists());
    d.shutdown().await;
}
