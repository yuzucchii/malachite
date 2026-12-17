//! Attachments through the daemon (docs/specs/agentic-ui.md, Part 5): files and
//! pasted bytes are stored once per name and content under the data dir, the size limit
//! is a setting and oversize files are refused with a clear message.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::attachment::{AttachmentKind, AttachmentSource, MAX_BYTES_SETTING};
use mlc_protocol::*;
use std::sync::Arc;

async fn call_err(c: &Client, req: Request) -> RpcError {
    match c.call(req).await {
        Err(mlc_client::ClientError::Rpc(e)) => e,
        other => panic!("expected an error, got {other:?}"),
    }
}

#[tokio::test]
async fn attachments_are_stored_content_addressed() {
    let home = tempfile::Builder::new().prefix("mlcattach").tempdir().unwrap();
    // SAFETY: single-test binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let data = home.path().join("h");
    let mut cfg = DaemonConfig::with_data_dir(&data);
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.claude_binary = Some(home.path().join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "attach-test").await.unwrap();

    let project = home.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("notes.txt"), "base\n").unwrap();
    let cat = match c.call(Request::CreateCategory { name: "attach".into(), root: project.clone() }).await.unwrap() {
        Response::Category(cat) => cat,
        other => panic!("{other:?}"),
    };

    // A pasted screenshot.
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR rest of the image".to_vec();
    let shot = c.add_attachment(cat.id, AttachmentSource::Bytes { name: "pasted.png".into(), data: png.clone() }).await.unwrap();
    assert_eq!((shot.kind, shot.mime.as_str(), shot.size, shot.name.as_str()), (AttachmentKind::Image, "image/png", png.len() as u64, "pasted.png"));
    let stored = data.join("attachments").join(&shot.id.as_str()[..2]).join(shot.id.as_str());
    assert_eq!(std::fs::read(&stored).unwrap(), png, "stored under the data dir by content");
    let (path, size) = c.read_attachment(shot.id.clone()).await.unwrap();
    assert_eq!((path.canonicalize().unwrap(), size), (stored.canonicalize().unwrap(), png.len() as u64));

    // A file picked by path; the same name and content again is stored once.
    let src = project.join("main.rs");
    std::fs::write(&src, "fn main() {}\n").unwrap();
    let code = c.add_attachment(cat.id, AttachmentSource::Path { path: src.clone() }).await.unwrap();
    assert_eq!((code.kind, code.language.as_deref()), (AttachmentKind::Text, Some("rust")));
    let again = c.add_attachment(cat.id, AttachmentSource::Bytes { name: "main.rs".into(), data: b"fn main() {}\n".to_vec() }).await.unwrap();
    assert_eq!(again, code);
    // Under another name it is another attachment; the first id keeps its name.
    let copy = c.add_attachment(cat.id, AttachmentSource::Bytes { name: "copy.rs".into(), data: b"fn main() {}\n".to_vec() }).await.unwrap();
    assert_ne!(copy.id, code.id);
    let stored_code = data.join("attachments").join(&code.id.as_str()[..2]).join(format!("{}.json", code.id.as_str()));
    assert!(std::fs::read_to_string(stored_code).unwrap().contains("\"main.rs\""));
    // A damaged copy is not handed out.
    let code_file = data.join("attachments").join(&code.id.as_str()[..2]).join(code.id.as_str());
    std::fs::write(&code_file, "fn MAIN() {}\n").unwrap();
    let e = call_err(&c, Request::ReadAttachment { id: code.id.clone() }).await;
    assert!(e.message.contains("damaged"), "{}", e.message);

    // HTML is download-only whatever its name says.
    let page = c.add_attachment(cat.id, AttachmentSource::Bytes { name: "page.txt".into(), data: b"<!DOCTYPE html><p>hi".to_vec() }).await.unwrap();
    assert_eq!(page.kind, AttachmentKind::Html);

    // The limit is a setting; oversize is refused and nothing is stored.
    c.call(Request::SetSetting { key: MAX_BYTES_SETTING.into(), value: serde_json::json!(16) }).await.unwrap();
    let big = project.join("big.log");
    std::fs::write(&big, vec![b'x'; 40]).unwrap();
    let e = call_err(&c, Request::AddAttachment { category: cat.id, source: AttachmentSource::Path { path: big } }).await;
    assert_eq!(e.code, ErrorCode::BadRequest);
    assert_eq!(e.message, "big.log is 40 B; attachments can be at most 16 B (setting `attachments.max_bytes`)");
    let e = call_err(&c, Request::AddAttachment { category: cat.id, source: AttachmentSource::Bytes { name: "p.png".into(), data: png } }).await;
    assert!(e.message.starts_with("p.png is"), "{}", e.message);

    // Posting: the attachment rides on the message as a part, and a message may be attachments only.
    let Response::Channels(chs) = c.call(Request::ListChannels { category: cat.id }).await.unwrap() else { panic!() };
    let room = Room::channel(chs.iter().find(|ch| ch.name == "general").expect("#general").id);
    let posted = c.post_message(room, "look at this", vec![shot.id.clone()]).await.unwrap();
    let ids = |m: &Message| -> Vec<attachment::AttachmentId> {
        m.parts.iter().filter_map(|p| match p { Part::Attachment { attachment } => Some(attachment.id.clone()), _ => None }).collect()
    };
    assert_eq!((posted.message.text(), ids(&posted.message)), ("look at this".to_string(), vec![shot.id.clone()]));
    let only = c.post_message(room, "", vec![shot.id.clone()]).await.unwrap();
    assert_eq!((only.message.parts.len(), ids(&only.message)), (1, vec![shot.id.clone()]));
    let e = call_err(&c, Request::PostMessage { room, text: " ".into(), attachments: vec![] }).await;
    assert_eq!(e.code, ErrorCode::BadRequest);
    // A damaged stored copy (code_file above) is not attached.
    let e = call_err(&c, Request::PostMessage { room, text: "x".into(), attachments: vec![code.id.clone()] }).await;
    assert!(e.message.contains("damaged"), "{}", e.message);

    // Unknown category, unknown attachment, the daemon's own database.
    let e = call_err(&c, Request::AddAttachment { category: CategoryId::new(), source: AttachmentSource::Bytes { name: "a".into(), data: vec![1] } }).await;
    assert_eq!(e.code, ErrorCode::NotFound);
    let e = call_err(&c, Request::ReadAttachment { id: attachment::AttachmentId::parse(&"cd".repeat(32)).unwrap() }).await;
    assert_eq!(e.code, ErrorCode::NotFound);
    c.call(Request::SetSetting { key: MAX_BYTES_SETTING.into(), value: serde_json::json!(1 << 30) }).await.unwrap();
    let e = call_err(&c, Request::AddAttachment { category: cat.id, source: AttachmentSource::Path { path: data.join("malachite.db") } }).await;
    assert_eq!(e.code, ErrorCode::PermissionDenied);

    d.shutdown().await;
}
