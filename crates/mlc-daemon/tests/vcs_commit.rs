//! A person commits (`VcsStatus`, `VcsCommit`): what they changed in the project folder lands on `main` as
//! their own change, next to what agents merged, and never over it.
//!
//! One daemon, one project per scenario. Agents are the always-available `custom:mock` ones, driven through
//! their tools, as in `merge_decisions.rs`.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(20);

async fn call(c: &Client, req: Request) -> Response {
    c.call(req).await.unwrap_or_else(|e| panic!("{e}"))
}

async fn call_err(c: &Client, req: Request) -> RpcError {
    match c.call(req).await {
        Err(mlc_client::ClientError::Rpc(e)) => e,
        other => panic!("expected an error, got {other:?}"),
    }
}

async fn wait_for(rx: &mut broadcast::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(ev) if f(&ev) => return ev,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

fn project(home: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let p = home.join(name);
    for (rel, text) in files {
        let f = p.join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    }
    p
}

/// Every file of the folder with its bytes and modification time: the folder must be the same afterwards.
fn snapshot(root: &Path) -> BTreeMap<String, (Vec<u8>, SystemTime)> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, (Vec<u8>, SystemTime)>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, root, out);
            } else {
                let md = std::fs::metadata(&p).unwrap();
                out.insert(p.strip_prefix(root).unwrap().display().to_string(), (std::fs::read(&p).unwrap(), md.modified().unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

async fn create(c: &Client, name: &str, root: &Path) -> Category {
    let Response::Category(cat) = call(c, Request::CreateCategory { name: name.into(), root: root.into() }).await else { panic!("category") };
    cat
}

async fn status(c: &Client, category: CategoryId) -> FolderChanges {
    let Response::FolderChanges(s) = call(c, Request::VcsStatus { category, branch: None }).await else { panic!("status") };
    s
}

async fn commit(c: &Client, category: CategoryId, message: &str, paths: &[&str]) -> PersonCommit {
    let req = Request::VcsCommit { category, branch: None, message: message.into(), paths: paths.iter().map(|p| p.to_string()).collect() };
    let Response::PersonCommitted(r) = call(c, req).await else { panic!("commit") };
    r
}

/// A file as `main` has it; `None` when `main` has no such file.
async fn on_main(c: &Client, category: CategoryId, path: &str) -> Option<String> {
    match c.call(Request::ReadFile { category, path: path.into(), branch: None, max_bytes: None }).await {
        Ok(Response::FileContents(f)) => f.text,
        Err(mlc_client::ClientError::Rpc(e)) if e.code == ErrorCode::NotFound => None,
        other => panic!("read {path}: {other:?}"),
    }
}

async fn log_head(c: &Client, category: CategoryId) -> ChangesetInfo {
    let Response::Log(l) = call(c, Request::Log { category, branch: None, limit: 1 }).await else { panic!("log") };
    l.into_iter().next().expect("main has a change")
}

/// An agent that wrote `files` and committed them on its branch.
async fn agent_with(c: &Client, category: CategoryId, name: &str, files: &[(&str, &str)]) -> AgentInfo {
    let spec = AgentSpec {
        name: name.into(),
        provider: "custom:mock".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) =
        call(c, Request::SpawnAgent { category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await
    else {
        panic!("agent")
    };
    for (path, text) in files {
        let o = tool(c, agent.id, "write_file", json!({"path": path, "content": text})).await;
        assert!(!o.is_error, "{o:?}");
    }
    let o = tool(c, agent.id, "commit", json!({"message": format!("{name}'s work")})).await;
    assert!(!o.is_error, "{o:?}");
    agent
}

async fn tool(c: &Client, agent: AgentId, name: &str, input: serde_json::Value) -> ToolOutput {
    match call(c, Request::InvokeTool { agent, name: name.into(), input }).await {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

async fn merge_into_main(c: &Client, category: CategoryId, agent: &AgentInfo) {
    let Response::Merged { merge: None, .. } = call(c, Request::Merge { category, branch: agent.branch.clone(), into: None }).await else {
        panic!("the agent's merge lands")
    };
}

#[tokio::test]
async fn a_person_commits_what_they_changed() {
    let home = tempfile::Builder::new().prefix("mlcvcscommit").tempdir().unwrap();
    // SAFETY: single-test binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let mut cfg = DaemonConfig::with_data_dir(home.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.claude_binary = Some(home.path().join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "vcs-commit-test").await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();

    added_modified_and_deleted_files_land_on_main(&c, home.path()).await;
    nothing_to_commit_and_refusals(&c, home.path()).await;
    a_person_edit_and_an_agent_merge_on_different_files_both_survive(&c, home.path()).await;
    the_same_file_changed_on_both_sides_waits_and_nothing_is_lost(&c, home.path()).await;
    paths_choose_what_is_committed(&c, home.path()).await;
    d.shutdown().await;
}

async fn added_modified_and_deleted_files_land_on_main(c: &Client, home: &Path) {
    let root = project(home, "basic", &[("a.txt", "one\n"), ("b.txt", "two\n"), ("keep.txt", "same\n")]);
    let cat = create(c, "basic", &root).await;
    let mut events = c.events();
    let before_snapshot = snapshot(&root);

    // The person's own work: one file of each kind.
    assert_eq!(status(c, cat.id).await.total(), 0, "a fresh project has nothing to commit");
    std::fs::write(root.join("a.txt"), "one, edited\n").unwrap();
    std::fs::remove_file(root.join("b.txt")).unwrap();
    std::fs::create_dir_all(root.join("new")).unwrap();
    std::fs::write(root.join("new/c.txt"), "three\n").unwrap();
    let edited = snapshot(&root);

    let s = status(c, cat.id).await;
    assert_eq!((s.added.as_slice(), s.modified.as_slice(), s.deleted.as_slice()), (&["new/c.txt".to_string()][..], &["a.txt".to_string()][..], &["b.txt".to_string()][..]));
    assert_eq!((s.added_count, s.modified_count, s.deleted_count), (1, 1, 1));
    assert!(s.shared.is_empty() && !s.earlier_missing && s.waiting_merge.is_none());
    // Looking changed nothing.
    let Response::Log(l) = call(c, Request::Log { category: cat.id, branch: None, limit: 0 }).await else { panic!("log") };
    assert_eq!(l.len(), 1, "status does not commit");

    let r = commit(c, cat.id, "Tidy up the notes", &[]).await;
    assert!(r.committed && r.waiting.is_empty() && r.merge.is_none());
    assert_eq!((r.added, r.modified, r.deleted), (1, 1, 1));
    let landed = r.landed.expect("it landed on main");
    // Main had not moved, so it fast-forwarded to the change as the person's line recorded it.
    assert_eq!((landed.author, landed.message.as_str(), landed.branch.as_str(), landed.files_changed), (Author::Human, "Tidy up the notes", "human", 3));
    assert!(landed.parents.len() == 1, "{landed:?}");
    assert_eq!(log_head(c, cat.id).await.id, landed.id, "the person's change is the head of main");
    assert_eq!(on_main(c, cat.id, "a.txt").await.as_deref(), Some("one, edited\n"));
    assert_eq!(on_main(c, cat.id, "b.txt").await, None);
    assert_eq!(on_main(c, cat.id, "new/c.txt").await.as_deref(), Some("three\n"));
    assert_eq!(on_main(c, cat.id, "keep.txt").await.as_deref(), Some("same\n"));
    let Response::Diff(diff) = call(c, Request::Diff { category: cat.id, changeset: landed.id }).await else { panic!("diff") };
    let kinds: BTreeMap<_, _> = diff.iter().map(|f| (f.path.as_str(), f.kind)).collect();
    assert_eq!(
        kinds,
        BTreeMap::from([("a.txt", FileChangeKind::Modified), ("b.txt", FileChangeKind::Removed), ("new/c.txt", FileChangeKind::Added)])
    );
    // The history and diff views hear of it like of any other commit.
    wait_for(&mut events, "Committed", |e| matches!(e, Event::Committed { changeset, .. } if changeset.id == landed.id)).await;

    // The person's line is a branch now, and the folder is clean again.
    let Response::Branches(branches) = call(c, Request::Branches { category: cat.id }).await else { panic!("branches") };
    assert!(branches.iter().any(|b| b.name == "human"));
    assert_eq!(status(c, cat.id).await.total(), 0);

    // The folder was only read: not a byte, not a modification time.
    assert_ne!(before_snapshot, edited);
    assert_eq!(snapshot(&root), edited, "the project folder is never written");
}

async fn nothing_to_commit_and_refusals(c: &Client, home: &Path) {
    let root = project(home, "idle", &[("a.txt", "one\n")]);
    let cat = create(c, "idle", &root).await;
    let head = log_head(c, cat.id).await.id;

    let r = commit(c, cat.id, "Nothing here", &[]).await;
    assert!(!r.committed && r.landed.is_none() && r.waiting.is_empty());
    assert_eq!(log_head(c, cat.id).await.id, head, "an empty commit adds nothing");

    std::fs::write(root.join("a.txt"), "two\n").unwrap();
    for message in ["", "  \n "] {
        let e = call_err(c, Request::VcsCommit { category: cat.id, branch: None, message: message.into(), paths: vec![] }).await;
        assert_eq!(e.code, ErrorCode::BadRequest, "{message:?}");
        assert!(e.message.contains("message"), "{}", e.message);
    }
    let long = "x".repeat(COMMIT_MESSAGE_MAX + 1);
    assert_eq!(call_err(c, Request::VcsCommit { category: cat.id, branch: None, message: long, paths: vec![] }).await.code, ErrorCode::BadRequest);
    let e = call_err(c, Request::VcsCommit { category: cat.id, branch: Some("no-such".into()), message: "m".into(), paths: vec![] }).await;
    assert_eq!(e.code, ErrorCode::NotFound);
    // `human` keeps the person's own commits; it is not somewhere to commit onto.
    let e = call_err(c, Request::VcsStatus { category: cat.id, branch: Some("human".into()) }).await;
    assert_eq!(e.code, ErrorCode::BadRequest);
    assert_eq!(log_head(c, cat.id).await.id, head, "refused commits add nothing");
    assert_eq!(status(c, cat.id).await.modified, ["a.txt"], "and leave the change outstanding");

    // A folder that is gone is said so, not read as "everything deleted".
    let gone = project(home, "gone", &[("a.txt", "x\n")]);
    let cat = create(c, "gone", &gone).await;
    std::fs::remove_dir_all(&gone).unwrap();
    let e = call_err(c, Request::VcsCommit { category: cat.id, branch: None, message: "m".into(), paths: vec![] }).await;
    assert_eq!(e.code, ErrorCode::Unavailable);
    assert!(e.message.contains("not there"), "{}", e.message);
}

async fn a_person_edit_and_an_agent_merge_on_different_files_both_survive(c: &Client, home: &Path) {
    let root = project(home, "both", &[("notes.txt", "base\n"), ("code.txt", "fn main() {}\n")]);
    let cat = create(c, "both", &root).await;

    // An agent's work reaches main, and is never copied into the folder: the folder is behind main.
    let ann = agent_with(c, cat.id, "Ann", &[("notes.txt", "ann\n"), ("only-ann.txt", "ann's file\n")]).await;
    merge_into_main(c, cat.id, &ann).await;
    assert_eq!(std::fs::read_to_string(root.join("notes.txt")).unwrap(), "base\n");
    let s = status(c, cat.id).await;
    assert_eq!(s.total(), 0, "a folder behind main is not the person deleting the agents' work: {s:?}");

    // The person edits another file and commits.
    std::fs::write(root.join("code.txt"), "fn main() { println!(); }\n").unwrap();
    let s = status(c, cat.id).await;
    assert_eq!((s.modified.as_slice(), s.added_count, s.deleted_count), (&["code.txt".to_string()][..], 0, 0));
    assert!(s.shared.is_empty());
    let r = commit(c, cat.id, "Print a line", &[]).await;
    let landed = r.landed.expect("landed");
    assert_eq!(landed.parents.len(), 2, "main had moved, so the change is a merge");
    assert_eq!((landed.author, landed.message.as_str(), landed.files_changed), (Author::Human, "Print a line", 1));
    assert_eq!(on_main(c, cat.id, "code.txt").await.as_deref(), Some("fn main() { println!(); }\n"));
    assert_eq!(on_main(c, cat.id, "notes.txt").await.as_deref(), Some("ann\n"), "the agent's work is kept");
    assert_eq!(on_main(c, cat.id, "only-ann.txt").await.as_deref(), Some("ann's file\n"));

    // A second agent merge and a second commit on top of that: still both.
    let bob = agent_with(c, cat.id, "Bob", &[("bob.txt", "bob\n")]).await;
    merge_into_main(c, cat.id, &bob).await;
    std::fs::write(root.join("code.txt"), "fn main() { println!(\"hi\"); }\n").unwrap();
    let r = commit(c, cat.id, "Say hi", &[]).await;
    assert!(r.committed && r.landed.is_some() && r.waiting.is_empty(), "{r:?}");
    assert_eq!(on_main(c, cat.id, "code.txt").await.as_deref(), Some("fn main() { println!(\"hi\"); }\n"));
    for (path, text) in [("notes.txt", "ann\n"), ("only-ann.txt", "ann's file\n"), ("bob.txt", "bob\n")] {
        assert_eq!(on_main(c, cat.id, path).await.as_deref(), Some(text), "{path}");
    }
}

async fn the_same_file_changed_on_both_sides_waits_and_nothing_is_lost(c: &Client, home: &Path) {
    let root = project(home, "clash", &[("notes.txt", "base\n"), ("other.txt", "o\n")]);
    let cat = create(c, "clash", &root).await;
    let mut events = c.events();
    let ann = agent_with(c, cat.id, "Ann", &[("notes.txt", "ann\n")]).await;
    merge_into_main(c, cat.id, &ann).await;
    let main_before = log_head(c, cat.id).await.id;

    std::fs::write(root.join("notes.txt"), "person\n").unwrap();
    std::fs::write(root.join("other.txt"), "o, edited\n").unwrap();
    let s = status(c, cat.id).await;
    assert_eq!(s.modified, ["notes.txt", "other.txt"]);
    assert_eq!(s.shared, ["notes.txt"], "the file both sides changed is called out before committing");

    let r = commit(c, cat.id, "Reword the notes", &[]).await;
    assert!(r.committed && r.landed.is_none(), "{r:?}");
    assert_eq!(r.waiting, ["notes.txt"]);
    let merge = r.merge.clone().expect("the waiting merge is named");
    // Nothing reached main, not even the file that did not clash, and nothing was overwritten.
    assert_eq!(log_head(c, cat.id).await.id, main_before);
    assert_eq!(on_main(c, cat.id, "notes.txt").await.as_deref(), Some("ann\n"));
    assert_eq!(on_main(c, cat.id, "other.txt").await.as_deref(), Some("o\n"));
    // The UI hears of the waiting merge, which is the person's own line coming into main.
    let Event::MergePending { merge: announced, .. } = wait_for(&mut events, "MergePending", |e| matches!(e, Event::MergePending { .. })).await
    else {
        unreachable!()
    };
    assert_eq!((announced.id.as_str(), announced.into.as_str(), announced.from.as_deref()), (merge.as_str(), "main", Some("human")));
    let s = status(c, cat.id).await;
    assert!(s.earlier_missing && s.waiting_merge.as_deref() == Some(merge.as_str()), "status says the last commit waits: {s:?}");
    assert_eq!(s.total(), 0);

    // Committing again while that waits replaces the waiting merge with one that holds both commits.
    std::fs::write(root.join("other.txt"), "o, edited twice\n").unwrap();
    let again = commit(c, cat.id, "Edit again", &[]).await;
    assert_eq!(again.waiting, ["notes.txt"], "{again:?}");
    let merge_before = merge;
    let merge = again.merge.clone().expect("a waiting merge");
    let Response::PendingMerges(waiting) = call(c, Request::PendingMerges { category: cat.id }).await else { panic!("merges") };
    assert_eq!(waiting.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), [merge.as_str()], "{merge_before} was replaced, not kept next to it");
    assert_eq!(log_head(c, cat.id).await.id, main_before, "main still has not moved");

    // Both versions are there to look at, and the person's is the one waiting to come in.
    let Response::VersionContents(v) = call(
        c,
        Request::ShowVersion {
            category: cat.id,
            merge: merge.clone(),
            path: "notes.txt".into(),
            candidate: CandidateRef::Side { side: CandidateSide::Theirs },
        },
    )
    .await
    else {
        panic!("version")
    };
    assert_eq!(v.text.as_deref(), Some("person\n"));

    // Deciding for the person's version and finishing lands everything; the agent's change stays in the history.
    call(
        c,
        Request::ResolveFile {
            category: cat.id,
            merge: merge.clone(),
            path: "notes.txt".into(),
            pick: ConflictChoice::Side { side: CandidateSide::Theirs },
            why: "the person's wording".into(),
        },
    )
    .await;
    let Response::Merged { merge: None, .. } = call(c, Request::FinishMerge { category: cat.id, merge }).await else { panic!("finish") };
    assert_eq!(on_main(c, cat.id, "notes.txt").await.as_deref(), Some("person\n"));
    assert_eq!(on_main(c, cat.id, "other.txt").await.as_deref(), Some("o, edited twice\n"));
    let Response::Log(history) = call(c, Request::Log { category: cat.id, branch: None, limit: 0 }).await else { panic!("log") };
    assert!(history.iter().any(|h| h.message == "Ann's work"), "the agent's change is still in the history");
    assert!(!status(c, cat.id).await.earlier_missing);
}

async fn paths_choose_what_is_committed(c: &Client, home: &Path) {
    let root = project(home, "pick", &[("keep.txt", "k\n")]);
    let cat = create(c, "pick", &root).await;
    std::fs::create_dir_all(root.join("x/deep")).unwrap();
    std::fs::write(root.join("x/1.txt"), "1\n").unwrap();
    std::fs::write(root.join("x/deep/2.txt"), "2\n").unwrap();
    std::fs::write(root.join("y.txt"), "y\n").unwrap();
    std::fs::write(root.join("keep.txt"), "k2\n").unwrap();

    // A typo, or a path outside the folder, commits nothing.
    let head = log_head(c, cat.id).await.id;
    for bad in ["nope.txt", "../outside", "/etc/passwd"] {
        let e = call_err(c, Request::VcsCommit { category: cat.id, branch: None, message: "m".into(), paths: vec![bad.into()] }).await;
        assert_eq!(e.code, ErrorCode::BadRequest, "{bad}");
    }
    let e = call_err(c, Request::VcsCommit { category: cat.id, branch: None, message: "m".into(), paths: vec!["x".into(), "typo.txt".into()] }).await;
    assert!(e.message.contains("typo.txt"), "{}", e.message);
    assert_eq!(log_head(c, cat.id).await.id, head, "a refused selection commits none of it");

    // A folder stands for the files under it; the rest stays outstanding.
    let r = commit(c, cat.id, "Add x", &["x"]).await;
    assert_eq!((r.added, r.modified, r.deleted), (2, 0, 0));
    assert_eq!(on_main(c, cat.id, "x/1.txt").await.as_deref(), Some("1\n"));
    assert_eq!(on_main(c, cat.id, "x/deep/2.txt").await.as_deref(), Some("2\n"));
    assert_eq!(on_main(c, cat.id, "y.txt").await, None);
    assert_eq!(on_main(c, cat.id, "keep.txt").await.as_deref(), Some("k\n"));
    let s = status(c, cat.id).await;
    assert_eq!((s.added.as_slice(), s.modified.as_slice()), (&["y.txt".to_string()][..], &["keep.txt".to_string()][..]));

    // A single file, then the rest.
    let r = commit(c, cat.id, "Add y", &["y.txt"]).await;
    assert_eq!((r.added, r.modified), (1, 0));
    assert_eq!(on_main(c, cat.id, "keep.txt").await.as_deref(), Some("k\n"), "only y.txt was committed");
    let r = commit(c, cat.id, "Edit keep", &[]).await;
    assert_eq!((r.added, r.modified), (0, 1));
    assert_eq!(on_main(c, cat.id, "keep.txt").await.as_deref(), Some("k2\n"));
    assert_eq!(status(c, cat.id).await.total(), 0);
}
