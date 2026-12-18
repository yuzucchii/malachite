//! Managed defaults (docs/specs/updates.md §11): the widgets a release ships are merged into the system
//! category through its VCS (`upstream` -> `main`), and `routing.toml` / `agents/chordinator.md` are kept
//! current without overwriting the user's edits.
//!
//! The daemon is driven the way production does it: a release directory with `bin/` and
//! `assets/defaults/**` under `<data dir>/releases`, a `current` link, and a start. Changing the release
//! means stopping the daemon, editing the user's `main` through the repository (what the user's own changes
//! look like), switching `current` and starting again: the sync runs at every daemon start.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::*;
use mlc_vcs::{MAIN_BRANCH, Repo};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);
const SYNCED: &str = "defaults.synced_release";

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcdef").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

/// `MLC_SYSTEM_CATEGORY` is read at daemon start; tests that differ in it must not overlap.
static ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TestEnv {
    dir: PathBuf,
}

impl TestEnv {
    fn new() -> Self { Self { dir: tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep() } }

    fn data_dir(&self) -> PathBuf { self.dir.join("h") }

    fn config(&self) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.data_dir());
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.restore_agents = false;
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg.chordinator = false;
        cfg
    }

    async fn start(&self) -> (DaemonHandle, Client) { self.start_with(true).await }

    async fn start_with(&self, system: bool) -> (DaemonHandle, Client) {
        let cfg = self.config();
        let d = {
            let _g = ENV.lock().await;
            // SAFETY: serialised by `ENV`; daemons read it only while starting.
            unsafe { std::env::set_var("MLC_SYSTEM_CATEGORY", if system { "1" } else { "0" }) };
            tokio::time::timeout(WAIT, Daemon::start(cfg)).await.expect("start in time").expect("daemon starts")
        };
        let c = Client::connect(d.socket_path(), "defaults-test").await.expect("client connects");
        (d, c)
    }

    /// Install release `id` (a `bin/` dir, the given default files, a few extra release files) and switch `current`.
    fn release(&self, id: &str, files: &[(&str, &str)]) {
        let root = self.data_dir().join("releases");
        let dir = root.join(id);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        for (path, data) in files {
            let p = dir.join("assets/defaults").join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        }
        let tmp = root.join(".current.tmp");
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(id, &tmp).unwrap();
        std::fs::rename(&tmp, root.join("current")).unwrap();
    }

    fn live(&self, name: &str) -> Option<String> { std::fs::read_to_string(self.data_dir().join("ui/widgets").join(name)).ok() }

    /// Commit to the system category's `main` the way a user's edit would land (the daemon is stopped).
    fn user_edit(&self, category: CategoryId, files: &[(&str, &str)]) {
        let repo = Repo::init_or_open(self.config().vcs_dir(category)).unwrap();
        let changes: Vec<(String, Option<Vec<u8>>)> = files.iter().map(|(p, d)| (p.to_string(), Some(d.as_bytes().to_vec()))).collect();
        repo.commit_files(MAIN_BRANCH, &changes, Author::Human, "my edit").unwrap();
    }

    fn main_head(&self, category: CategoryId) -> ChangesetId {
        Repo::init_or_open(self.config().vcs_dir(category)).unwrap().head(MAIN_BRANCH).unwrap()
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn stop(d: DaemonHandle) {
    tokio::time::timeout(WAIT, d.shutdown()).await.expect("daemon shuts down in time");
}

async fn setting(c: &Client, key: &str) -> Option<serde_json::Value> {
    let Response::Setting(v) = c.call(Request::GetSetting { key: key.into() }).await.unwrap() else { panic!() };
    v
}

async fn category(c: &Client) -> CategoryId {
    serde_json::from_value(setting(c, "system.category").await.expect("the system category exists")).unwrap()
}

/// The sync runs in the background: wait until it recorded `release`.
async fn synced(c: &Client, release: &str) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if setting(c, SYNCED).await == Some(serde_json::Value::String(release.into())) {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for the sync of {release}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Text of the messages in `Malachite/#ui`.
async fn ui_notices(c: &Client, category: CategoryId) -> Vec<String> {
    let channel: ChannelId = serde_json::from_value(setting(c, "system.ui_channel").await.unwrap()).unwrap();
    let Response::Messages(msgs) = c.call(Request::History { room: Room::channel(channel), before: None, limit: 50 }).await.unwrap() else {
        panic!("history")
    };
    msgs.into_iter()
        .filter(|m| m.category == category && m.author == Author::System)
        .flat_map(|m| m.parts.into_iter().filter_map(|p| if let Part::Text { text } = p { Some(text) } else { None }))
        .collect()
}

async fn pending(c: &Client, category: CategoryId) -> Vec<PendingMerge> {
    let Response::PendingMerges(m) = c.call(Request::PendingMerges { category }).await.unwrap() else { panic!() };
    m
}

const R1: &str = "0.1.0+111111111111";
const R2: &str = "0.2.0+222222222222";

// ───────────────────────────── widgets ─────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn first_sync_installs_the_shipped_widgets_and_says_so_in_ui() {
    let env = TestEnv::new();
    env.release(R1, &[("widgets/hello.kdl", "text \"hello\"\n"), ("widgets/clock.kdl", "text \"clock\"\n")]);
    let (d, c) = env.start().await;
    synced(&c, R1).await;
    let cat = category(&c).await;
    eventually("the widgets are live", || env.live("hello.kdl").is_some() && env.live("clock.kdl").is_some()).await;
    assert_eq!(env.live("hello.kdl").unwrap(), "text \"hello\"\n");
    let notices = ui_notices(&c, cat).await;
    assert!(notices.iter().any(|n| n.contains("Default widgets installed to 0.1.0")), "{notices:?}");
    assert!(pending(&c, cat).await.is_empty());
    // The category's README and marker are still there: the sync only adds and updates shipped files.
    let Response::Branches(branches) = c.call(Request::Branches { category: cat }).await.unwrap() else { panic!() };
    assert!(branches.iter().any(|b| b.name == "upstream"), "{branches:?}");
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_release_with_untouched_widgets_updates_them_all() {
    let env = TestEnv::new();
    env.release(R1, &[("widgets/hello.kdl", "text \"v1\"\n"), ("widgets/old.kdl", "text \"old\"\n")]);
    let (d, c) = env.start().await;
    synced(&c, R1).await;
    let cat = category(&c).await;
    eventually("first widgets", || env.live("old.kdl").is_some()).await;
    stop(d).await;

    env.release(R2, &[("widgets/hello.kdl", "text \"v2\"\n"), ("widgets/new.kdl", "text \"new\"\n")]);
    let (d, c) = env.start().await;
    synced(&c, R2).await;
    eventually("the update is live", || env.live("hello.kdl").as_deref() == Some("text \"v2\"\n") && env.live("new.kdl").is_some()).await;
    // The widget the release dropped goes away: the user never touched it.
    eventually("the dropped widget is removed", || env.live("old.kdl").is_none()).await;
    assert!(pending(&c, cat).await.is_empty());
    let notices = ui_notices(&c, cat).await;
    assert!(notices.iter().any(|n| n.contains("updated to 0.2.0")), "{notices:?}");
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn user_edits_a_and_the_release_edits_b_so_both_are_kept() {
    let env = TestEnv::new();
    env.release(R1, &[("widgets/a.kdl", "text \"a1\"\n"), ("widgets/b.kdl", "text \"b1\"\n")]);
    let (d, c) = env.start().await;
    synced(&c, R1).await;
    let cat = category(&c).await;
    eventually("first widgets", || env.live("b.kdl").is_some()).await;
    stop(d).await;

    env.user_edit(cat, &[("widgets/a.kdl", "text \"my a\"\n"), ("widgets/mine.kdl", "text \"mine\"\n")]);
    env.release(R2, &[("widgets/a.kdl", "text \"a1\"\n"), ("widgets/b.kdl", "text \"b2\"\n")]);
    let (d, c) = env.start().await;
    synced(&c, R2).await;
    eventually("b follows the release", || env.live("b.kdl").as_deref() == Some("text \"b2\"\n")).await;
    assert_eq!(env.live("a.kdl").as_deref(), Some("text \"my a\"\n"), "the user's edit survives");
    assert_eq!(env.live("mine.kdl").as_deref(), Some("text \"mine\"\n"), "the user's own widget survives");
    assert!(pending(&c, cat).await.is_empty());
    stop(d).await;
}

const BASE: &str = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n";

#[tokio::test(flavor = "multi_thread")]
async fn edits_to_different_lines_of_one_file_merge() {
    let env = TestEnv::new();
    env.release(R1, &[("widgets/w.kdl", BASE)]);
    let (d, c) = env.start().await;
    synced(&c, R1).await;
    let cat = category(&c).await;
    eventually("first widget", || env.live("w.kdl").is_some()).await;
    stop(d).await;

    env.user_edit(cat, &[("widgets/w.kdl", &BASE.replace("l2\n", "mine\n"))]);
    env.release(R2, &[("widgets/w.kdl", &BASE.replace("l9\n", "theirs\n"))]);
    let (d, c) = env.start().await;
    synced(&c, R2).await;
    let both = BASE.replace("l2\n", "mine\n").replace("l9\n", "theirs\n");
    eventually("the merged widget is live", || env.live("w.kdl").as_deref() == Some(both.as_str())).await;
    assert!(pending(&c, cat).await.is_empty(), "a clean merge waits for nobody");
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_waits_for_a_decision_and_main_does_not_move() {
    let env = TestEnv::new();
    env.release(R1, &[("widgets/w.kdl", BASE), ("widgets/other.kdl", "text \"o1\"\n")]);
    let (d, c) = env.start().await;
    synced(&c, R1).await;
    let cat = category(&c).await;
    eventually("first widgets", || env.live("w.kdl").is_some() && env.live("other.kdl").is_some()).await;
    stop(d).await;

    let mine = BASE.replace("l5\n", "mine\n");
    env.user_edit(cat, &[("widgets/w.kdl", &mine)]);
    let head_before = env.main_head(cat);
    env.release(R2, &[("widgets/w.kdl", &BASE.replace("l5\n", "theirs\n")), ("widgets/other.kdl", "text \"o2\"\n")]);
    let (d, c) = env.start().await;
    synced(&c, R2).await;

    let waiting = pending(&c, cat).await;
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let m = &waiting[0];
    assert_eq!((m.into.as_str(), m.from.as_deref()), ("main", Some("upstream")));
    assert_eq!(m.undecided().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["widgets/w.kdl"]);
    // Nothing moved: the user's widget and even the cleanly mergeable one stay as they were.
    assert_eq!(env.live("w.kdl").as_deref(), Some(mine.as_str()));
    assert_eq!(env.live("other.kdl").as_deref(), Some("text \"o1\"\n"));
    let Response::Log(log) = c.call(Request::Log { category: cat, branch: Some("main".into()), limit: 1 }).await.unwrap() else { panic!() };
    assert_eq!(log[0].id, head_before, "main did not move");
    let notices = ui_notices(&c, cat).await;
    assert!(
        notices.iter().any(|n| n.contains("Default widgets updated to 0.2.0: 1 merged, 1 needs a decision")),
        "{notices:?}"
    );

    // The person decides: take the shipped version; the merge lands and the widgets follow main.
    c.call(Request::ResolveFile {
        category: cat,
        merge: m.id.clone(),
        path: "widgets/w.kdl".into(),
        pick: ConflictChoice::Side { side: CandidateSide::Theirs },
        why: "take the new default".into(),
    })
    .await
    .unwrap();
    c.call(Request::FinishMerge { category: cat, merge: m.id.clone() }).await.unwrap();
    eventually("the decision is live", || {
        env.live("w.kdl").as_deref() == Some(BASE.replace("l5\n", "theirs\n").as_str()) && env.live("other.kdl").as_deref() == Some("text \"o2\"\n")
    })
    .await;
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn syncing_the_same_release_again_changes_nothing() {
    let env = TestEnv::new();
    env.release(R1, &[("widgets/w.kdl", BASE)]);
    let (d, c) = env.start().await;
    synced(&c, R1).await;
    let cat = category(&c).await;
    eventually("first widget", || env.live("w.kdl").is_some()).await;
    let notices = ui_notices(&c, cat).await.len();
    stop(d).await;
    let head = env.main_head(cat);

    for _ in 0..2 {
        let (d, c) = env.start().await;
        synced(&c, R1).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(ui_notices(&c, cat).await.len(), notices, "no second notice");
        stop(d).await;
        assert_eq!(env.main_head(cat), head, "main did not move");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_merge_is_not_announced_or_recreated_by_a_restart() {
    let env = TestEnv::new();
    env.release(R1, &[("widgets/w.kdl", BASE)]);
    let (d, c) = env.start().await;
    synced(&c, R1).await;
    let cat = category(&c).await;
    eventually("first widget", || env.live("w.kdl").is_some()).await;
    stop(d).await;
    env.user_edit(cat, &[("widgets/w.kdl", &BASE.replace("l5\n", "mine\n"))]);
    env.release(R2, &[("widgets/w.kdl", &BASE.replace("l5\n", "theirs\n"))]);

    let (d, c) = env.start().await;
    synced(&c, R2).await;
    let first = pending(&c, cat).await;
    let notices = ui_notices(&c, cat).await.len();
    stop(d).await;
    let (d, c) = env.start().await;
    synced(&c, R2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let again = pending(&c, cat).await;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].id, first[0].id, "the same merge keeps waiting");
    assert_eq!(ui_notices(&c, cat).await.len(), notices);
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_system_category_nothing_is_synced() {
    let env = TestEnv::new();
    env.release(R1, &[("widgets/w.kdl", BASE)]);
    let (d, c) = env.start_with(false).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(setting(&c, "system.category").await, None);
    assert_eq!(setting(&c, SYNCED).await, None);
    assert!(env.live("w.kdl").is_none() && !env.data_dir().join("ui/widgets").exists());
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_mode_without_a_current_release_syncs_nothing() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let _ = category(&c).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(setting(&c, SYNCED).await, None);
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_without_defaults_is_skipped_and_retried_with_the_next_one() {
    let env = TestEnv::new();
    env.release(R1, &[]);
    let (d, c) = env.start().await;
    let cat = category(&c).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(setting(&c, SYNCED).await, None, "a skipped sync is not recorded");
    assert!(ui_notices(&c, cat).await.is_empty());
    stop(d).await;

    env.release(R2, &[("widgets/w.kdl", BASE)]);
    let (d, c) = env.start().await;
    synced(&c, R2).await;
    eventually("the widget is live", || env.live("w.kdl").is_some()).await;
    stop(d).await;
}

// ───────────────────────────── plain files: routing.toml, agents/chordinator.md ─────────────────────────────

/// The shipped `routing.toml`, learned from a first start (the file is written when missing).
async fn shipped_routing(env: &TestEnv) -> String {
    let (d, _c) = env.start().await;
    stop(d).await;
    std::fs::read_to_string(env.data_dir().join("routing.toml")).unwrap()
}

fn seed_base(env: &TestEnv, rel: &str, text: &str) {
    let p = env.data_dir().join("defaults-base").join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

const LINE: &str = "to_chordinator = true";

#[tokio::test(flavor = "multi_thread")]
async fn missing_defaults_are_written_and_edits_survive_restarts() {
    let env = TestEnv::new();
    let shipped = shipped_routing(&env).await;
    assert!(shipped.contains(LINE));
    let prompt = std::fs::read_to_string(env.data_dir().join("agents/chordinator.md")).unwrap();
    assert!(prompt.contains("@chordinator"));
    // the shipped version is recorded as the base
    assert_eq!(std::fs::read_to_string(env.data_dir().join("defaults-base/routing.toml")).unwrap(), shipped);

    std::fs::write(env.data_dir().join("routing.toml"), "# mine\n").unwrap();
    std::fs::write(env.data_dir().join("agents/chordinator.md"), "You are my coordinator.\n").unwrap();
    for _ in 0..2 {
        let (d, _c) = env.start().await;
        stop(d).await;
        assert_eq!(std::fs::read_to_string(env.data_dir().join("routing.toml")).unwrap(), "# mine\n");
        assert_eq!(std::fs::read_to_string(env.data_dir().join("agents/chordinator.md")).unwrap(), "You are my coordinator.\n");
        assert!(!env.data_dir().join("routing.toml.new").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unedited_default_follows_the_new_release() {
    let env = TestEnv::new();
    let shipped = shipped_routing(&env).await;
    // What an older release shipped (and the user never touched).
    let old = shipped.replace(LINE, "to_chordinator = false");
    std::fs::write(env.data_dir().join("routing.toml"), &old).unwrap();
    seed_base(&env, "routing.toml", &old);
    let (d, _c) = env.start().await;
    stop(d).await;
    assert_eq!(std::fs::read_to_string(env.data_dir().join("routing.toml")).unwrap(), shipped);
    assert!(!env.data_dir().join("routing.toml.new").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edited_default_merges_the_new_release_when_it_can() {
    let env = TestEnv::new();
    let shipped = shipped_routing(&env).await;
    let old = shipped.replace(LINE, "to_chordinator = false");
    let mine = format!("{old}\n# my note\n");
    std::fs::write(env.data_dir().join("routing.toml"), &mine).unwrap();
    seed_base(&env, "routing.toml", &old);
    let (d, _c) = env.start().await;
    stop(d).await;
    let now = std::fs::read_to_string(env.data_dir().join("routing.toml")).unwrap();
    assert!(now.contains(LINE) && now.contains("# my note"), "{now}");
    assert!(!env.data_dir().join("routing.toml.new").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conflicting_edit_is_kept_and_the_new_default_goes_beside_it() {
    let env = TestEnv::new();
    let shipped = shipped_routing(&env).await;
    let old = shipped.replace(LINE, "to_chordinator = false");
    let mine = shipped.replace(LINE, "to_chordinator = \"maybe\"");
    std::fs::write(env.data_dir().join("routing.toml"), &mine).unwrap();
    seed_base(&env, "routing.toml", &old);
    let (d, _c) = env.start().await;
    stop(d).await;
    assert_eq!(std::fs::read_to_string(env.data_dir().join("routing.toml")).unwrap(), mine, "the user's file is untouched");
    assert_eq!(std::fs::read_to_string(env.data_dir().join("routing.toml.new")).unwrap(), shipped);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_from_an_older_malachite_with_no_recorded_base_is_never_overwritten() {
    let env = TestEnv::new();
    std::fs::create_dir_all(env.data_dir().join("agents")).unwrap();
    std::fs::write(env.data_dir().join("agents/chordinator.md"), "An older prompt.\n").unwrap();
    let (d, _c) = env.start().await;
    stop(d).await;
    assert_eq!(std::fs::read_to_string(env.data_dir().join("agents/chordinator.md")).unwrap(), "An older prompt.\n");
    assert!(std::fs::read_to_string(env.data_dir().join("agents/chordinator.md.new")).unwrap().contains("@chordinator"));
    // the daemon keeps working with the user's prompt, and the files it did not have are written
    assert!(env.data_dir().join("routing.toml").exists());
}
