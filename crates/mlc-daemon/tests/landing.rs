//! Agents bring branches in and land their own (`merge_branch`), over the real daemon: the same lines, moved files and
//! binaries; the question by permission mode; two agents landing at once; the owner's own changes in the project folder;
//! undo; and a merge the owner began and left to an agent.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);
const TEN: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";

struct Fixture {
    dir: tempfile::TempDir,
    d: DaemonHandle,
    c: Client,
    cat: CategoryId,
    /// Every permission card since the daemon started (the daemon lists only those still open).
    asked: Arc<Mutex<Vec<PermissionRequest>>>,
}

/// Every file below `dir`, with its contents.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(d) = open.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() { open.push(p) } else { out.insert(p.clone(), std::fs::read(&p).unwrap()); }
        }
    }
    out
}

impl Fixture {
    async fn new(files: &[(&str, &str)]) -> Fixture {
        static HOME: OnceLock<()> = OnceLock::new();
        HOME.get_or_init(|| {
            let home = tempfile::Builder::new().prefix("mlcland-home").tempdir().unwrap().keep();
            // SAFETY: set once, before the first daemon starts; nothing here reads another value.
            unsafe { std::env::set_var("MLC_HOME", home) };
        });
        let dir = tempfile::Builder::new().prefix("mlcland").tempdir().unwrap();
        let root = dir.path().join("proj");
        for (p, text) in files {
            std::fs::create_dir_all(root.join(p).parent().unwrap()).unwrap();
            std::fs::write(root.join(p), text).unwrap();
        }
        let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.path().join("no-claude-here"));
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "landing-test").await.unwrap();
        c.call(Request::Subscribe { category: None }).await.unwrap();
        let Response::Category(cat) = c.call(Request::CreateCategory { name: "my game".into(), root }).await.unwrap() else { panic!() };
        let (asked, mut ev) = (Arc::new(Mutex::new(Vec::new())), c.events());
        let cards = asked.clone();
        tokio::spawn(async move {
            while let Ok(e) = ev.recv().await {
                if let Event::PermissionRequested(p) = e {
                    cards.lock().unwrap().push(p);
                }
            }
        });
        Fixture { dir, d, c, cat: cat.id, asked }
    }

    async fn call(&self, req: Request) -> Response { self.c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

    async fn agent(&self, name: &str, mode: PermissionMode) -> AgentInfo {
        let spec = AgentSpec {
            name: name.into(),
            provider: "custom:mock".parse().unwrap(),
            model: String::new(),
            system_prompt: None,
            permission_mode: mode,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        match self.call(Request::SpawnAgent { category: self.cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await {
            Response::Agent(a) => a,
            other => panic!("{other:?}"),
        }
    }

    async fn tool(&self, a: &AgentInfo, name: &str, input: Value) -> ToolOutput {
        match self.call(Request::InvokeTool { agent: a.id, name: name.into(), input }).await {
            Response::ToolOutput(o) => o,
            other => panic!("{other:?}"),
        }
    }

    /// The tool's answer, which must not be an error.
    async fn ok(&self, a: &AgentInfo, name: &str, input: Value) -> String {
        let o = self.tool(a, name, input).await;
        assert!(!o.is_error, "{name}: {}", o.output);
        o.output
    }

    async fn fails(&self, a: &AgentInfo, name: &str, input: Value) -> String {
        let o = self.tool(a, name, input).await;
        assert!(o.is_error, "{name}: {}", o.output);
        o.output
    }

    /// Write files in the agent's working copy and commit them.
    async fn work(&self, a: &AgentInfo, files: &[(&str, &str)], message: &str) {
        for (p, text) in files {
            std::fs::create_dir_all(a.workdir.join(p).parent().unwrap()).unwrap();
            std::fs::write(a.workdir.join(p), text).unwrap();
        }
        self.ok(a, "commit", json!({ "message": message })).await;
    }

    async fn land(&self, a: &AgentInfo) -> String { self.ok(a, "merge_branch", json!({"into": "main"})).await }

    async fn log(&self, branch: &str) -> Vec<ChangesetInfo> {
        match self.call(Request::Log { category: self.cat, branch: Some(branch.into()), limit: 50 }).await {
            Response::Log(l) => l,
            other => panic!("{other:?}"),
        }
    }

    async fn head(&self, branch: &str) -> ChangesetId { self.log(branch).await[0].id }

    /// The whole of a branch, through a fresh agent's working copy.
    async fn on_main(&self, path: &str) -> Option<String> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let a = self.agent(&format!("eye{n}"), PermissionMode::ReadOnly).await;
        std::fs::read_to_string(a.workdir.join(path)).ok()
    }

    async fn lines(&self, room: Room) -> Vec<String> {
        match self.call(Request::History { room, before: None, limit: 200 }).await {
            Response::Messages(m) => m.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect(),
            other => panic!("{other:?}"),
        }
    }

    /// Wait until the agent's turn (on something it was told) is over.
    async fn rest(&self, a: &AgentInfo) {
        let end = std::time::Instant::now() + WAIT;
        loop {
            let Response::Agents(all) = self.call(Request::ListAgents { category: Some(self.cat) }).await else { panic!() };
            let now = all.iter().find(|x| x.id == a.id).unwrap();
            if matches!(now.state, AgentState::Idle) {
                return;
            }
            assert!(std::time::Instant::now() < end, "{:?}", now.state);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Main and the agent both changed `a.txt` and `b.txt`; the owner has begun to merge the agent's branch. Its id.
    async fn begun(&self, a: &AgentInfo) -> String {
        self.work(a, &[("a.txt", "agent\n"), ("b.txt", "agent\n")], "its work").await;
        let root = self.dir.path().join("proj");
        std::fs::write(root.join("a.txt"), "owner\n").unwrap();
        std::fs::write(root.join("b.txt"), "owner\n").unwrap();
        self.call(Request::VcsCommit { category: self.cat, branch: None, message: "mine".into(), paths: vec![] }).await;
        self.merge(a).await.expect("it waits")
    }

    /// The owner merges the agent's branch; the id when it waits.
    async fn merge(&self, a: &AgentInfo) -> Option<String> {
        match self.call(Request::Merge { category: self.cat, branch: a.branch.clone(), into: None }).await {
            Response::Merged { merge, .. } => merge,
            other => panic!("{other:?}"),
        }
    }

    async fn look(&self, branch: &str) -> Option<MergeableBranch> {
        match self.call(Request::MergeableBranches { category: self.cat, into: None, branch: Some(branch.into()) }).await {
            Response::MergeableBranches(mut v) => v.pop(),
            other => panic!("{other:?}"),
        }
    }

    async fn decide(&self, merge: &str, path: &str, pick: ConflictChoice) {
        self.call(Request::ResolveFile { category: self.cat, merge: merge.into(), path: path.into(), pick, why: String::new() }).await;
    }

    async fn refused(&self, req: Request) -> String {
        match self.c.call(req).await {
            Err(mlc_client::ClientError::Rpc(e)) => e.message,
            other => panic!("{other:?}"),
        }
    }

    fn cards(&self) -> Vec<PermissionRequest> { self.asked.lock().unwrap().clone() }

    async fn waiting(&self) -> Vec<PendingMerge> {
        match self.call(Request::PendingMerges { category: self.cat }).await {
            Response::PendingMerges(m) => m,
            other => panic!("{other:?}"),
        }
    }

    /// Run a tool that asks, answer its card, and give the card and the tool's answer.
    async fn answering(&self, a: &AgentInfo, input: Value, allow: bool, scope: PermissionScope) -> (PermissionRequest, ToolOutput) {
        let mut ev = self.c.events();
        let asked = async {
            loop {
                if let Event::PermissionRequested(p) = ev.recv().await.unwrap() {
                    self.call(Request::ResolvePermission { id: p.id, allow, scope, reason: None }).await;
                    return p;
                }
            }
        };
        let (o, p) = tokio::time::timeout(WAIT, async { tokio::join!(self.tool(a, "merge_branch", input), asked) }).await.expect("one card");
        (p, o)
    }
}

use PermissionMode::{FullAuto, ReadOnly, WorkspaceWrite};

/// What used to be impossible without the owner: an agent takes another agent's work and `main` into its branch. No
/// question in any mode, and its working copy has the files at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_brings_any_branch_in_without_a_question() {
    let f = Fixture::new(&[("a.txt", TEN), ("old/name.txt", "moved\n")]).await;
    let ann = f.agent("Ann", WorkspaceWrite).await;
    let bob = f.agent("Bob", WorkspaceWrite).await;
    let eve = f.agent("Eve", ReadOnly).await;
    f.work(&ann, &[("a.txt", "one\n2\n3\n4\n5\n6\n7\n8\n9\n10\n"), ("api.txt", "api\n")], "Add the API").await;
    std::fs::write(ann.workdir.join("draft.txt"), "not yet\n").unwrap();
    // Bob edits another line of the same file and has not committed it.
    std::fs::write(bob.workdir.join("a.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\nten\n").unwrap();
    let said = f.ok(&bob, "merge_branch", json!({"branch": "@ann"})).await;
    assert!(said.contains("Your uncommitted edits are committed first"), "{said}");
    assert!(said.contains(&format!("{} is in your branch and working copy now: 2 files changed (a.txt, api.txt).", ann.branch)), "{said}");
    assert!(said.contains("Add the API") && said.contains("combined line by line: a.txt. Run your check"), "{said}");
    assert!(said.contains("@ann has 1 file it has not committed (`draft.txt`); they are not in this."), "{said}");
    assert_eq!(std::fs::read_to_string(bob.workdir.join("a.txt")).unwrap(), "one\n2\n3\n4\n5\n6\n7\n8\n9\nten\n");
    assert_eq!(std::fs::read_to_string(bob.workdir.join("api.txt")).unwrap(), "api\n");
    let said = f.ok(&bob, "merge_branch", json!({"branch": ann.branch})).await;
    assert!(said.contains("already has everything"), "{said}");
    // By name, by branch, and in read-only mode too: only its own copy changes.
    f.ok(&eve, "merge_branch", json!({"branch": "Bob"})).await;
    assert!(eve.workdir.join("api.txt").is_file());
    assert!(f.cards().is_empty(), "nobody was asked");
    assert!(f.log("main").await.iter().all(|c| c.message != "Add the API"), "main has not moved");
    // What cannot be meant is said.
    assert!(f.fails(&bob, "merge_branch", json!({"branch": "@nobody"})).await.contains(&format!("{} (@ann)", ann.branch)));
    assert!(f.fails(&bob, "merge_branch", json!({"branch": bob.branch})).await.contains("your own branch"));
    assert!(f.fails(&bob, "merge_branch", json!({})).await.contains("say what to merge"));
    assert!(f.fails(&bob, "merge_branch", json!({"branch": ann.branch, "into": "main"})).await.contains("only your own branch can land"));
    f.d.shutdown().await;
}

/// Two agents worked on the same lines, a moved file and a binary: the one that comes second settles it on its own
/// branch, conflict by conflict, and lands. Nobody asks the owner anything (full-auto).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_comes_second_settles_the_files_and_lands() {
    let f = Fixture::new(&[("a.txt", TEN), ("old.txt", TEN), ("logo.bin", "x")]).await;
    let ann = f.agent("Ann", FullAuto).await;
    let bob = f.agent("Bob", FullAuto).await;
    // Ann moves old.txt and edits both; Bob edits old.txt where it was.
    std::fs::rename(ann.workdir.join("old.txt"), ann.workdir.join("new.txt")).unwrap();
    std::fs::write(ann.workdir.join("logo.bin"), b"\0ann").unwrap();
    f.work(&ann, &[("a.txt", "1\nann\n3\n4\n5\n6\n7\n8\nann too\n10\n")], "Ann's part").await;
    std::fs::write(bob.workdir.join("logo.bin"), b"\0bob").unwrap();
    f.work(&bob, &[("a.txt", "1\nbob\n3\n4\n5\n6\n7\n8\nbob too\n10\n"), ("old.txt", "1\n2\n3\n4\nfive\n6\n7\n8\n9\n10\n")], "Bob's part").await;
    let said = f.land(&ann).await;
    assert!(said.contains(&format!("Your branch is on main now ({})", f.head("main").await.short())), "{said}");

    let first = f.head("main").await;
    let said = f.fails(&bob, "merge_branch", json!({"into": "main"})).await;
    assert!(said.starts_with("Not landed yet: main has new work") && said.contains("a.txt [UNDECIDED]") && said.contains("logo.bin [UNDECIDED]"), "{said}");
    assert!(!said.contains("new.txt [UNDECIDED]"), "the edit followed the move: {said}");
    assert_eq!(f.head("main").await, first);
    assert_eq!(f.waiting().await[0].into, bob.branch, "it waits on Bob's branch, not on main");

    let said = f.ok(&bob, "merge_conflicts", json!({"path": "a.txt"})).await;
    assert!(said.contains("2 conflict(s)") && said.contains("=== conflict 2 of 2: target line 9, incoming line 9"), "{said}");
    assert!(said.contains("--- target:\nbob\n--- incoming:\nann\n--- both started from:\n2\n---\n  3\n"), "{said}");
    let picks = json!({"path": "a.txt", "conflicts": [{"take": "both"}, {"take": "text", "text": "both of us\n"}], "why": "both parts are wanted"});
    let said = f.ok(&bob, "resolve_conflict", picks).await;
    assert!(said.contains("Still undecided: logo.bin"), "{said}");
    assert!(f.ok(&bob, "merge_conflicts", json!({"path": "logo.bin"})).await.contains("as a whole: it is a binary file"));
    assert!(f.fails(&bob, "finish_merge", json!({})).await.contains("logo.bin"));
    f.ok(&bob, "resolve_conflict", json!({"path": "logo.bin", "pick": "incoming", "why": "Ann drew the newer one"})).await;
    let said = f.ok(&bob, "finish_merge", json!({})).await;
    assert!(said.contains("your branch and working copy hold both sides now. Run your check on it."), "{said}");
    assert_eq!(std::fs::read_to_string(bob.workdir.join("a.txt")).unwrap(), "1\nbob\nann\n3\n4\n5\n6\n7\n8\nboth of us\n10\n");
    assert_eq!(std::fs::read(bob.workdir.join("logo.bin")).unwrap(), b"\0ann");
    assert_eq!(std::fs::read_to_string(bob.workdir.join("new.txt")).unwrap(), "1\n2\n3\n4\nfive\n6\n7\n8\n9\n10\n");
    assert!(!bob.workdir.join("old.txt").exists());

    f.land(&bob).await;
    assert_eq!(f.head("main").await, f.head(&bob.branch).await, "what was tried is what landed");
    assert!(f.cards().is_empty());
    let lines = f.lines(bob.room).await;
    assert!(lines.contains(&format!("Merged `main` into `{}`: `a.txt` both sides combined (both parts are wanted); `logo.bin` took `main` (Ann drew the newer one).", bob.branch)), "{lines:#?}");
    assert_eq!(lines.iter().filter(|l| l.contains("is on `main` now")).count(), 1, "{lines:#?}");
    f.d.shutdown().await;
}

/// Lines of both sides stand together in a file nobody has tried: the agent checks it before main moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_combined_by_lines_is_checked_before_it_lands() {
    let f = Fixture::new(&[("a.txt", TEN)]).await;
    let ann = f.agent("Ann", FullAuto).await;
    let bob = f.agent("Bob", FullAuto).await;
    f.work(&ann, &[("a.txt", "ann\n2\n3\n4\n5\n6\n7\n8\n9\n10\n")], "top").await;
    f.work(&bob, &[("a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\nbob\n")], "bottom").await;
    f.land(&ann).await;
    let first = f.head("main").await;
    let said = f.fails(&bob, "merge_branch", json!({"into": "main"})).await;
    assert!(said.contains("First run your check on the combined files") && said.contains("combined line by line: a.txt"), "{said}");
    assert_eq!(f.head("main").await, first);
    f.land(&bob).await;
    assert_eq!(f.on_main("a.txt").await.as_deref(), Some("ann\n2\n3\n4\n5\n6\n7\n8\n9\nbob\n"));
    f.d.shutdown().await;
}

/// workspace-write: one card with one plain sentence; "Always" is remembered; a no moves nothing. Read-only: never, and
/// without a card.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn landing_asks_by_permission_mode() {
    let f = Fixture::new(&[("a.txt", "a\n")]).await;
    let ann = f.agent("Ann", WorkspaceWrite).await;
    let eve = f.agent("Eve", ReadOnly).await;
    assert!(f.land(&ann).await.contains("already has everything"));
    f.work(&ann, &[("b.txt", "b\n"), ("c.txt", "c\n")], "two files").await;
    let before = f.head("main").await;
    let input = json!({"into": "main"});
    let (card, o) = f.answering(&ann, input.clone(), false, PermissionScope::Once).await;
    assert_eq!(card.reason, format!("Merge {} into main: 2 files", ann.branch));
    assert!(matches!(&card.subject, PermissionSubject::Tool { name, input } if name == "merge_branch" && input["files"] == json!(["b.txt", "c.txt"])), "{card:?}");
    assert!(o.is_error, "{o:?}");
    assert_eq!(f.head("main").await, before, "a no moves nothing");
    // The owner speaks: the no is forgotten.
    f.call(Request::SendMessage { room: ann.room, text: "go on, merge it".into() }).await;
    let (_, o) = f.answering(&ann, input.clone(), true, PermissionScope::Agent).await;
    assert!(!o.is_error, "{o:?}");
    assert_eq!(f.head("main").await, f.head(&ann.branch).await);
    let asked = f.cards().len();
    f.work(&ann, &[("d.txt", "d\n")], "one more").await;
    f.land(&ann).await;
    assert_eq!(f.cards().len(), asked, "Always: no second question");
    // Uncommitted work is named, not silently left behind.
    std::fs::write(ann.workdir.join("e.txt"), "e\n").unwrap();
    assert!(f.fails(&ann, "merge_branch", input.clone()).await.contains("1 file not committed yet (`e.txt`)"));

    f.work(&eve, &[("eve.txt", "x\n")], "an edit the owner allowed").await;
    assert!(f.fails(&eve, "merge_branch", input).await.contains("read-only mode"));
    assert_eq!(f.cards().len(), asked);
    assert!(f.log("main").await.iter().all(|c| c.message != "an edit the owner allowed"));
    f.d.shutdown().await;
}

/// Agents landing at the same moment: every one arrives, no work is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_landing_at_once_all_arrive() {
    let f = Fixture::new(&[("a.txt", "a\n")]).await;
    let mut agents = Vec::new();
    for n in 0..4 {
        let a = f.agent(&format!("w{n}"), FullAuto).await;
        f.work(&a, &[(&format!("part{n}.txt"), "x\n")], &format!("part {n}")).await;
        agents.push(a);
    }
    let said = futures::future::join_all(agents.iter().map(|a| f.land(a))).await;
    assert!(said.iter().all(|s| s.contains("Your branch is on main now")), "{said:#?}");
    let eye = f.agent("eye", ReadOnly).await;
    for n in 0..4 {
        assert!(eye.workdir.join(format!("part{n}.txt")).is_file(), "part {n} is on main");
    }
    f.d.shutdown().await;
}

/// The owner edits files in the project folder and has not committed them. Landing the same files changes no byte of the
/// folder; when the owner commits, the two are merged, and what clashes waits for the owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owners_uncommitted_changes_are_never_overwritten() {
    let f = Fixture::new(&[("a.txt", TEN), ("b.txt", "b\n"), ("gone.txt", "g\n")]).await;
    let root = f.dir.path().join("proj");
    let ann = f.agent("Ann", FullAuto).await;
    std::fs::write(root.join("a.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\nowner\n").unwrap();
    std::fs::write(root.join("b.txt"), "owner's b\n").unwrap();
    std::fs::write(root.join("gone.txt"), "owner needs it\n").unwrap();
    std::fs::write(root.join("mine.txt"), "mine\n").unwrap();
    let folder = snapshot(&root);
    f.ok(&ann, "delete_file", json!({"path": "gone.txt"})).await;
    f.work(&ann, &[("a.txt", "ann\n2\n3\n4\n5\n6\n7\n8\n9\n10\n"), ("b.txt", "ann's b\n"), ("mine.txt", "ann's mine\n")], "Ann's work").await;
    f.land(&ann).await;
    assert_eq!(snapshot(&root), folder, "landing does not touch the project folder");
    let landed = f.head("main").await;
    let Response::PersonCommitted(p) = f.call(Request::VcsCommit { category: f.cat, branch: None, message: "my edits".into(), paths: vec![] }).await else {
        panic!()
    };
    assert_eq!(p.waiting, ["b.txt", "gone.txt", "mine.txt"]);
    assert_eq!(f.waiting().await[0].combined, ["a.txt"]);
    assert_eq!(f.head("main").await, landed, "nothing of Ann's is overwritten either");
    assert_eq!(snapshot(&root), folder);
    f.d.shutdown().await;
}

/// The room says what landed and how to take it back; the command does it, right after and after more has landed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_landing_can_be_taken_back() {
    let f = Fixture::new(&[("a.txt", TEN)]).await;
    let ann = f.agent("Ann", FullAuto).await;
    let bob = f.agent("Bob", FullAuto).await;
    f.work(&ann, &[("a.txt", "ann\n2\n3\n4\n5\n6\n7\n8\n9\n10\n"), ("new.txt", "n\n")], "Ann's work").await;
    let said = f.land(&ann).await;
    let id = f.head("main").await.short();
    let line = format!("`{}` is on `main` now: 2 files changed (`a.txt`, `new.txt`). Your project folder is as it was: `mlc vcs export 'my game'` puts `main` into its git repository when you want it there. Undo: `mlc vcs undo 'my game' --change {id}`", ann.branch);
    assert_eq!(f.lines(ann.room).await.iter().filter(|l| **l == line).count(), 1, "{:#?}", f.lines(ann.room).await);
    assert!(said.contains(&format!("mlc vcs undo 'my game' --change {id}")), "{said}");
    assert!(said.contains("The owner's project folder is as it was"), "{said}");
    let undo = |change: &str| Request::UndoChange { category: f.cat, branch: None, change: change.to_string() };
    let Response::Undone { head: back } = f.call(undo(&id)).await else { panic!() };
    assert_eq!((f.head("main").await, back.parents[0].short()), (back.id, id.clone()), "a new change, always");
    assert_eq!((f.on_main("a.txt").await.as_deref(), f.on_main("new.txt").await), (Some(TEN), None));
    // Ann hears it, and what the owner undid stays undone when she lands her next work.
    let told = f.lines(ann.room).await.pop().unwrap();
    assert!(told.starts_with(&format!("The owner took \"Ann's work\" ({id}) off `main` again.")) && told.contains(&format!("`mlc vcs undo 'my game' --change {}`", back.id.short())), "{told}");
    f.rest(&ann).await;
    f.work(&ann, &[("good.txt", "g\n")], "Ann's next").await;
    let said = f.land(&ann).await;
    assert!(said.contains("1 file changed (good.txt)"), "{said}");
    assert_eq!((f.on_main("a.txt").await.as_deref(), f.on_main("new.txt").await), (Some(TEN), None));
    // Taking the undo back puts the work back.
    f.call(undo(&back.id.short())).await;
    assert_eq!(f.on_main("new.txt").await.as_deref(), Some("n\n"));
    // Bob lands on top of it, then Ann's is taken out: his work stays.
    f.work(&bob, &[("bob.txt", "b\n")], "Bob's work").await;
    f.land(&bob).await;
    f.call(undo(&id)).await;
    assert_eq!((f.on_main("a.txt").await.as_deref(), f.on_main("new.txt").await, f.on_main("bob.txt").await.as_deref()), (Some(TEN), None, Some("b\n")));
    assert!(matches!(f.c.call(undo(&id)).await, Err(mlc_client::ClientError::Rpc(e)) if e.message == format!("change {id} is undone on main already")));
    assert!(matches!(f.c.call(undo("feedfeed")).await, Err(mlc_client::ClientError::Rpc(e)) if e.code == ErrorCode::NotFound));
    f.d.shutdown().await;
}

/// The owner takes work back while its agent is off: it hears that when it is on again, before it does anything else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_is_off_hears_later_what_was_taken_back() {
    let f = Fixture::new(&[("a.txt", TEN)]).await;
    let ann = f.agent("Ann", FullAuto).await;
    f.work(&ann, &[("new.txt", "n\n")], "Ann's work").await;
    f.land(&ann).await;
    let id = f.head("main").await.short();
    let me = || AgentRef::Id { id: ann.id };
    f.call(Request::AgentOff { agent: me(), confirm_busy: true }).await;
    f.call(Request::UndoChange { category: f.cat, branch: None, change: id }).await;
    let answers = async || match f.call(Request::History { room: ann.room, before: None, limit: 200 }).await {
        Response::Messages(m) => m.into_iter().filter(|m| m.author == Author::Agent(ann.id)).map(|m| m.text()).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    assert_eq!(answers().await, Vec::<String>::new());
    f.call(Request::AgentOn { agent: me(), deliver: None }).await;
    let end = std::time::Instant::now() + WAIT;
    // The mock says back what it was told.
    while !answers().await.iter().any(|t| t.contains("The owner took \"Ann's work\"")) {
        assert!(std::time::Instant::now() < end, "it was never told: {:?}", answers().await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f.d.shutdown().await;
}

/// The owner begins a merge into main, decides one file and leaves the rest to the agent: the agent gets it on its own
/// branch with the owner's decision, settles it and lands it without another question, in workspace-write too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_leaves_a_merge_to_the_agent() {
    let f = Fixture::new(&[("a.txt", "a\n"), ("b.txt", "b\n")]).await;
    let ann = f.agent("Ann", WorkspaceWrite).await;
    f.work(&ann, &[("a.txt", "ann\n"), ("b.txt", "ann\n")], "Ann's work").await;
    let root = f.dir.path().join("proj");
    std::fs::write(root.join("a.txt"), "owner\n").unwrap();
    std::fs::write(root.join("b.txt"), "owner\n").unwrap();
    f.call(Request::VcsCommit { category: f.cat, branch: None, message: "mine".into(), paths: vec![] }).await;
    let Response::Merged { merge: Some(id), .. } = f.call(Request::Merge { category: f.cat, branch: ann.branch.clone(), into: None }).await else {
        panic!("it waits")
    };
    assert!(f.lines(ann.room).await.iter().all(|l| !l.contains(&id)), "nobody is woken: the owner has it");
    f.call(Request::ResolveFile { category: f.cat, merge: id.clone(), path: "a.txt".into(), pick: ConflictChoice::Side { side: CandidateSide::Ours }, why: "mine is right".into() })
        .await;
    let mut ev = f.c.events();
    let Response::MergeSettling(s) = f.call(Request::SettleMerge { category: f.cat, merge: id.clone(), agent: None }).await else { panic!() };
    assert_eq!((s.agent, s.into.as_str(), s.landed.is_none()), (ann.id, "main", true));
    let next = s.merge.expect("the merge on Ann's branch");
    let m = f.waiting().await;
    assert_eq!((m.len(), m[0].id.as_str(), m[0].into.as_str()), (1, next.as_str(), ann.branch.as_str()));
    let kept = m[0].file("a.txt").unwrap().decision.clone().expect("the owner's decision is kept");
    assert_eq!((kept.by, kept.pick), (Author::Human, ConflictPick::Side { side: CandidateSide::Theirs }));
    let told = f.lines(ann.room).await;
    assert!(told.iter().any(|l| l.contains(&format!("(merge `{next}`)")) && l.contains("Decide `b.txt`") && l.contains("The owner has decided 1 file already")), "{told:#?}");
    // Her turn on the notice is over before she acts (the mock only answers it).
    tokio::time::timeout(WAIT, async {
        while !matches!(ev.recv().await.unwrap(), Event::MessageFinished { room, .. } if room == ann.room) {}
    })
    .await
    .expect("she takes the notice");
    f.ok(&ann, "resolve_conflict", json!({"path": "b.txt", "pick": "target", "why": "the owner asked for it"})).await;
    let said = f.ok(&ann, "finish_merge", json!({})).await;
    assert!(said.contains("no question comes"), "{said}");
    f.land(&ann).await;
    assert!(f.cards().is_empty(), "the owner has ordered it");
    assert_eq!((f.on_main("a.txt").await.as_deref(), f.on_main("b.txt").await.as_deref()), (Some("owner\n"), Some("ann\n")));
    // The order was for this merge: the next landing asks again.
    f.work(&ann, &[("c.txt", "c\n")], "more").await;
    let (_, o) = f.answering(&ann, json!({"into": "main"}), true, PermissionScope::Once).await;
    assert!(!o.is_error, "{o:?}");
    f.d.shutdown().await;
}

/// Handing over needs somebody who can do it, and a merge that is decided needs nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_a_merge_can_be_left_to() {
    let f = Fixture::new(&[("a.txt", "a\n")]).await;
    let eve = f.agent("Eve", ReadOnly).await;
    let bob = f.agent("Bob", FullAuto).await;
    f.work(&eve, &[("a.txt", "eve\n")], "Eve's").await;
    f.work(&bob, &[("a.txt", "bob\n")], "Bob's").await;
    f.land(&bob).await;
    let Response::Merged { merge: Some(id), .. } = f.call(Request::Merge { category: f.cat, branch: eve.branch.clone(), into: None }).await else { panic!() };
    let settle = |agent: Option<AgentRef>| Request::SettleMerge { category: f.cat, merge: id.clone(), agent };
    let refused = async |req: Request| match f.c.call(req).await {
        Err(mlc_client::ClientError::Rpc(e)) => e.message,
        other => panic!("{other:?}"),
    };
    assert!(refused(settle(None)).await.contains("Eve is in read-only mode"));
    assert!(refused(settle(Some(AgentRef::Id { id: bob.id }))).await.contains("Bob works on neither"));
    assert_eq!(f.waiting().await[0].id, id, "the merge is as it was");
    f.call(Request::ResolveFile { category: f.cat, merge: id.clone(), path: "a.txt".into(), pick: ConflictChoice::Side { side: CandidateSide::Theirs }, why: String::new() }).await;
    let Response::MergeSettling(s) = f.call(settle(None)).await else { panic!() };
    assert_eq!((s.merge, s.landed.map(|c| c.id)), (None, Some(f.head("main").await)));
    assert_eq!(f.on_main("a.txt").await.as_deref(), Some("eve\n"));
    f.d.shutdown().await;
}

const OURS: ConflictChoice = ConflictChoice::Side { side: CandidateSide::Ours };

/// The word that an agent may land a merge ends with that merge, also when the owner lands it themselves, and an undo
/// does not bring it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_order_to_land_is_for_its_merge_only() {
    let f = Fixture::new(&[("a.txt", "a\n"), ("b.txt", "b\n")]).await;
    let ann = f.agent("Ann", WorkspaceWrite).await;
    let id = f.begun(&ann).await;
    f.call(Request::SettleMerge { category: f.cat, merge: id, agent: None }).await;
    f.rest(&ann).await;
    // Beside it the owner cannot begin the same merge again.
    let said = f.refused(Request::Merge { category: f.cat, branch: ann.branch.clone(), into: None }).await;
    assert!(said.contains("Ann is settling this merge (2 of 2 files still open)") && said.contains("--abort` takes it back"), "{said}");
    assert_eq!(f.look(&ann.branch).await.unwrap().settling, Some(f.waiting().await[0].id.clone()));
    for path in ["a.txt", "b.txt"] {
        f.ok(&ann, "resolve_conflict", json!({"path": path, "pick": "target", "why": "the owner asked for it"})).await;
    }
    f.ok(&ann, "finish_merge", json!({})).await;
    // It is settled, and the owner is faster.
    assert_eq!(f.merge(&ann).await, None);
    assert_eq!(f.head("main").await, f.head(&ann.branch).await);
    f.work(&ann, &[("unrelated.txt", "x\n")], "something else").await;
    let (card, o) = f.answering(&ann, json!({"into": "main"}), false, PermissionScope::Once).await;
    assert!(o.is_error && card.reason.ends_with("into main: 1 file"), "{card:?} {o:?}");
    // Stepping main back to before the merge does not renew the order.
    f.call(Request::VcsUndo { category: f.cat, branch: None }).await;
    f.call(Request::SendMessage { room: ann.room, text: "again".into() }).await;
    let (_, o) = f.answering(&ann, json!({"into": "main"}), false, PermissionScope::Once).await;
    assert!(o.is_error, "{o:?}");
    f.d.shutdown().await;
}

/// Taking a merge back from the agent: it hears so, and lands nothing without a card any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_is_taken_back_from_the_agent() {
    let f = Fixture::new(&[("a.txt", "a\n"), ("b.txt", "b\n")]).await;
    let ann = f.agent("Ann", WorkspaceWrite).await;
    let id = f.begun(&ann).await;
    f.call(Request::SettleMerge { category: f.cat, merge: id, agent: None }).await;
    f.rest(&ann).await;
    let left = f.look(&ann.branch).await.unwrap().settling.unwrap();
    f.call(Request::AbortMerge { category: f.cat, merge: left.clone() }).await;
    let told = f.lines(ann.room).await.pop().unwrap();
    assert!(told.starts_with("The owner took the merge into `main` back from you") && told.contains(&left), "{told}");
    f.rest(&ann).await;
    assert_eq!(f.look(&ann.branch).await.unwrap().settling, None);
    assert!(f.merge(&ann).await.is_some(), "the owner can begin again");
    f.d.shutdown().await;
}

/// While the owner decides a merge, the agent of that branch goes on: it brings main in with a merge of its own, in which
/// the owner's decisions count, and does not land over what the owner has chosen. Theirs waits exactly as they left it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_the_owner_began_stays_theirs() {
    let f = Fixture::new(&[("a.txt", "a\n"), ("b.txt", TEN)]).await;
    let ann = f.agent("Ann", FullAuto).await;
    let bob = f.agent("Bob", FullAuto).await;
    let b = |who: &str| TEN.replace("2\n", &format!("{who}2\n")).replace("9\n", &format!("{who}9\n"));
    f.work(&bob, &[("a.txt", "bob\n"), ("b.txt", &b("b"))], "Bob's").await;
    f.land(&bob).await;
    f.work(&ann, &[("a.txt", "ann\n"), ("b.txt", &b("a"))], "Ann's").await;
    let id = f.merge(&ann).await.expect("it waits");
    f.decide(&id, "a.txt", OURS).await;
    f.decide(&id, "b.txt", ConflictChoice::Draft { picks: vec![Some(PartPick::Both), None] }).await;
    let mine = f.waiting().await;
    let parts = || Request::ConflictParts { category: f.cat, merge: id.clone(), path: "b.txt".into() };
    let main = f.head("main").await;
    let said = f.fails(&ann, "merge_branch", json!({"into": "main"})).await;
    assert!(said.contains("the owner is merging") && said.contains("--agent`"), "{said}");
    let said = f.ok(&ann, "merge_branch", json!({"branch": "main"})).await;
    assert!(said.contains("a.txt [decided: incoming by a person") && said.contains("b.txt [UNDECIDED]"), "{said}");
    f.ok(&ann, "resolve_conflict", json!({"path": "b.txt", "pick": "target", "why": "mine"})).await;
    f.ok(&ann, "finish_merge", json!({})).await;
    assert!(f.fails(&ann, "merge_branch", json!({"into": "main"})).await.contains("the owner is merging"));
    assert_eq!((f.waiting().await, f.head("main").await), (mine, main));
    let Response::ConflictParts(p) = f.call(parts()).await else { panic!() };
    assert_eq!(p.picks, [Some(PartPick::Both), None]);
    // Asked for again, with Ann's branch further on: the same merge, not one in which her answers have replaced theirs.
    assert_eq!(f.merge(&ann).await.as_deref(), Some(id.as_str()));
    f.decide(&id, "b.txt", ConflictChoice::Parts { picks: vec![PartPick::Both, PartPick::Ours] }).await;
    f.call(Request::FinishMerge { category: f.cat, merge: id }).await;
    assert_eq!((f.on_main("a.txt").await.as_deref(), f.on_main("b.txt").await), (Some("bob\n"), Some(b("b").replace("b2\n", "b2\na2\n"))));
    f.d.shutdown().await;
}

/// What is known about a branch before it is merged: how many places ask for a choice, and what its agent has not
/// committed, also when that is all there is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_is_looked_at() {
    let f = Fixture::new(&[("a.txt", TEN)]).await;
    let ann = f.agent("Ann", FullAuto).await;
    let bob = f.agent("Bob", FullAuto).await;
    assert_eq!(f.look(&ann.branch).await, None);
    std::fs::write(ann.workdir.join("work.txt"), "w\n").unwrap();
    let b = f.look(&ann.branch).await.expect("her work is not on the branch");
    assert!(b.files.is_empty() && b.note.as_deref().unwrap().contains("@ann has 1 file it has not committed (`work.txt`)"), "{b:?}");
    let two = |who: &str| TEN.replace("2\n", &format!("{who}\n")).replace("9\n", &format!("{who}\n"));
    f.work(&bob, &[("a.txt", &two("bob"))], "Bob's").await;
    f.land(&bob).await;
    f.work(&ann, &[("a.txt", &two("ann"))], "Ann's").await;
    let b = f.look(&ann.branch).await.unwrap();
    assert_eq!((b.conflicts.len(), b.places, b.note), (1, 2, None), "two conflicts in one file");
    // What a waiting merge brings is what its branch had then.
    let id = f.merge(&ann).await.unwrap();
    f.work(&ann, &[("later.txt", "l\n")], "later").await;
    assert_eq!(f.look(&id).await.unwrap().files, ["a.txt", "work.txt"]);
    f.d.shutdown().await;
}
