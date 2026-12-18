//! Channel icons (`Request::SetChannelIcon`), end to end through an in-process daemon: a change is
//! stored, answered and published, survives a restart, touches only the parts sent (left out = kept,
//! reset = the default) and two changes of different parts at once both land; forums, missing channels
//! and unknown names are refused without changing anything.

use mlc_client::{Client, ClientError};
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::appearance::{CHANNEL_COLORS, CHANNEL_ICONS};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

/// One MLC_HOME per test binary; each test gets its own data dir + socket in it.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcicons").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

struct TestEnv {
    dir: PathBuf,
    project: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
        let project = dir.join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
        Self { dir, project }
    }

    fn config(&self) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = false;
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg
    }

    async fn start(&self) -> (DaemonHandle, Client) {
        let d = Daemon::start(self.config()).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "channel-icons").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn create_category(c: &Client, env: &TestEnv) -> Category {
    match c.call(Request::CreateCategory { name: "demo".into(), root: env.project.clone() }).await.unwrap() {
        Response::Category(cat) => cat,
        other => panic!("{other:?}"),
    }
}

async fn create_channel(c: &Client, cat: CategoryId, name: &str, kind: ChannelKind) -> Channel {
    match c.call(Request::CreateChannel { category: cat, name: name.into(), kind, topic: None }).await.unwrap() {
        Response::Channel(ch) => ch,
        other => panic!("{other:?}"),
    }
}

/// One part of a `SetChannelIcon`: left out, reset to the default, or set to a name.
#[derive(Clone, Copy)]
enum P {
    Keep,
    Reset,
    Name(&'static str),
}
use P::*;

impl P {
    fn wire(self) -> Option<Option<String>> {
        match self {
            Keep => None,
            Reset => Some(None),
            Name(name) => Some(Some(name.into())),
        }
    }
}

async fn set(c: &Client, id: ChannelId, icon: P, color: P) -> Result<Channel, ClientError> {
    match c.call(Request::SetChannelIcon { id, icon: icon.wire(), color: color.wire() }).await? {
        Response::Channel(ch) => Ok(ch),
        other => panic!("{other:?}"),
    }
}

fn look(ch: &Channel) -> (Option<&str>, Option<&str>) {
    (ch.icon.as_deref(), ch.icon_color.as_deref())
}

async fn listed(c: &Client, cat: CategoryId, id: ChannelId) -> Channel {
    match c.call(Request::ListChannels { category: cat }).await.unwrap() {
        Response::Channels(list) => list.into_iter().find(|ch| ch.id == id).expect("the channel is listed"),
        other => panic!("{other:?}"),
    }
}

fn code(e: ClientError) -> ErrorCode {
    match e {
        ClientError::Rpc(r) => r.code,
        other => panic!("not an RPC error: {other}"),
    }
}

/// Wait until `events` carries a `ChannelUpserted` of exactly `expected`. Events and answers travel
/// separately, so an older event of the same channel may arrive first: those are skipped.
async fn saw(events: &mut tokio::sync::broadcast::Receiver<Event>, expected: &Channel) {
    tokio::time::timeout(WAIT, async {
        loop {
            match events.recv().await.expect("events stay open") {
                Event::ChannelUpserted(ch) if ch == *expected => return,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no ChannelUpserted of {expected:?} arrived"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_is_stored_published_and_touches_only_the_parts_sent() {
    let env = TestEnv::new();
    let (daemon, c) = env.start().await;
    let cat = create_category(&c, &env).await;
    let ch = create_channel(&c, cat.id, "builds", ChannelKind::Text).await;
    assert_eq!(look(&ch), (None, None), "a new channel has the default look");
    let mut events = c.events();

    let got = set(&c, ch.id, Name("rocket-launch"), Name("teal")).await.unwrap();
    assert_eq!(look(&got), (Some("rocket-launch"), Some("teal")));
    assert_eq!((got.name.as_str(), got.position, got.created_ms), (ch.name.as_str(), ch.position, ch.created_ms), "nothing else changed");
    saw(&mut events, &got).await; // every client is told
    assert_eq!(listed(&c, cat.id, ch.id).await, got);

    // Names are trimmed and lower-cased; a part left out stays as it was.
    let got = set(&c, ch.id, Name(" Bug "), Keep).await.unwrap();
    assert_eq!(look(&got), (Some("bug"), Some("teal")));
    saw(&mut events, &got).await;
    let got = set(&c, ch.id, Keep, Name("pink")).await.unwrap();
    assert_eq!(look(&got), (Some("bug"), Some("pink")));
    // `Reset` is the default for that part alone.
    let got = set(&c, ch.id, Reset, Keep).await.unwrap();
    assert_eq!(look(&got), (None, Some("pink")), "a color alone is fine: the default `#`, tinted");
    saw(&mut events, &got).await;
    let got = set(&c, ch.id, Keep, Reset).await.unwrap();
    assert_eq!(look(&got), (None, None));

    // Nothing to change is allowed and changes nothing; blank names are the default.
    set(&c, ch.id, Name("star"), Name("red")).await.unwrap();
    assert_eq!(look(&set(&c, ch.id, Keep, Keep).await.unwrap()), (Some("star"), Some("red")));
    assert_eq!(look(&set(&c, ch.id, Name(" "), Name("")).await.unwrap()), (None, None));

    // Renaming keeps the look (the rename path reads the stored channel).
    set(&c, ch.id, Name("database"), Name("blue")).await.unwrap();
    let renamed = match c.call(Request::RenameChannel { id: ch.id, name: "pipelines".into() }).await.unwrap() {
        Response::Channel(ch) => ch,
        other => panic!("{other:?}"),
    };
    assert_eq!((renamed.name.as_str(), look(&renamed)), ("pipelines", (Some("database"), Some("blue"))));
    daemon.shutdown().await;
}

/// Two clients (here: two requests at once) that change different parts must not undo each other: each
/// sends only its own part and the daemon merges it with what is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_of_different_parts_at_once_both_land() {
    let env = TestEnv::new();
    let (daemon, c) = env.start().await;
    let cat = create_category(&c, &env).await;
    let ch = create_channel(&c, cat.id, "builds", ChannelKind::Text).await;
    set(&c, ch.id, Name("cloud"), Name("sky")).await.unwrap();
    for round in 0..30 {
        let (icon, color) = if round % 2 == 0 { ("bug", "red") } else { ("flask", "green") };
        let (a, b) = tokio::join!(set(&c, ch.id, Name(icon), Keep), set(&c, ch.id, Keep, Name(color)));
        a.unwrap();
        b.unwrap();
        assert_eq!(look(&listed(&c, cat.id, ch.id).await), (Some(icon), Some(color)), "round {round}");
    }
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_choice_survives_a_restart() {
    let env = TestEnv::new();
    let (daemon, c) = env.start().await;
    let cat = create_category(&c, &env).await;
    let ch = create_channel(&c, cat.id, "notes", ChannelKind::Text).await;
    let plain = create_channel(&c, cat.id, "plain", ChannelKind::Text).await;
    set(&c, ch.id, Name("book-open"), Name("orange")).await.unwrap();
    daemon.shutdown().await;
    drop(c);

    let (daemon, c) = env.start().await;
    let ch = listed(&c, cat.id, ch.id).await;
    assert_eq!(look(&ch), (Some("book-open"), Some("orange")));
    let plain = listed(&c, cat.id, plain.id).await;
    assert_eq!(look(&plain), (None, None), "another channel is untouched");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forums_missing_channels_and_unknown_names_are_refused() {
    let env = TestEnv::new();
    let (daemon, c) = env.start().await;
    let cat = create_category(&c, &env).await;
    let text = create_channel(&c, cat.id, "builds", ChannelKind::Text).await;
    let forum = create_channel(&c, cat.id, "tasks", ChannelKind::Forum).await;
    set(&c, text.id, Name("flask"), Name("green")).await.unwrap();
    let mut events = c.events();

    // A forum keeps its own icon, whatever is asked, even a reset or nothing at all.
    for (icon, color) in [(Name("bug"), Keep), (Keep, Name("red")), (Reset, Reset), (Keep, Keep)] {
        let e = set(&c, forum.id, icon, color).await.unwrap_err();
        assert_eq!(code(e), ErrorCode::BadRequest);
    }
    let forum = listed(&c, cat.id, forum.id).await;
    assert_eq!(look(&forum), (None, None));

    // An unknown channel is NotFound, and wins over a bad name.
    assert_eq!(code(set(&c, ChannelId::new(), Name("bug"), Keep).await.unwrap_err()), ErrorCode::NotFound);
    assert_eq!(code(set(&c, ChannelId::new(), Name("nope"), Keep).await.unwrap_err()), ErrorCode::NotFound);

    // A name outside the catalogs is refused (`#` is the default, not an icon) and says which one; a
    // bad part refuses the whole request, so the good part isn't applied either.
    for (icon, color, what) in [
        (Name("rocket"), Keep, "icon"),
        (Name("hash"), Keep, "icon"),
        (Keep, Name("beige"), "color"),
        (Name("bug"), Name("#ff0000"), "color"),
        (Name("teal"), Keep, "icon"),
    ] {
        let e = set(&c, text.id, icon, color).await.unwrap_err();
        assert!(e.to_string().contains(what), "{e}");
        assert_eq!(code(e), ErrorCode::BadRequest);
    }

    // None of that changed the channel.
    let after = listed(&c, cat.id, text.id).await;
    assert_eq!(look(&after), (Some("flask"), Some("green")));
    // And a later change still goes through and is published.
    let next = set(&c, text.id, Name("cpu"), Keep).await.unwrap();
    saw(&mut events, &next).await;

    // Every name the catalogs list is accepted (the GUI offers exactly these).
    for icon in CHANNEL_ICONS {
        assert_eq!(set(&c, text.id, Name(icon), Keep).await.unwrap().icon.as_deref(), Some(icon));
    }
    for color in CHANNEL_COLORS {
        assert_eq!(set(&c, text.id, Keep, Name(color)).await.unwrap().icon_color.as_deref(), Some(color));
    }
    daemon.shutdown().await;
}
