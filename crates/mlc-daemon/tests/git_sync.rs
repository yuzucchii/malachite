//! `main` and the git branch of the project's folder are the same a moment after one of them moved, over the real daemon.
//! What the VCS does for that in every case is tested in `mlc-vcs/tests/git_sync.rs`.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);

fn git(dir: &Path, args: &[&str]) -> String {
    let user = ["-c", "user.name=T", "-c", "user.email=t@t"];
    let out = Command::new("git").args(user).args(args).current_dir(dir).envs([("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")]).output().expect("git runs");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim_end().to_string()
}

/// `git init` for a person T. What is set here counts before the settings of whoever runs the tests: their key signs nothing.
fn init(dir: &Path, branch: &str) {
    git(dir, &["init", "-q", "-b", branch]);
    for (name, value) in [("user.name", "T"), ("user.email", "t@t"), ("commit.gpgsign", "false")] {
        git(dir, &["config", name, value]);
    }
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !done().await {
        assert!(Instant::now() < end, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    d: DaemonHandle,
    c: Client,
}

struct Project<'a> {
    f: &'a Fixture,
    root: PathBuf,
    cat: Category,
}

impl Fixture {
    async fn new() -> Fixture {
        let dir = tempfile::Builder::new().prefix("mlcgit").tempdir().unwrap();
        // The person's shell finds another git than mlcd does.
        let (shell, git) = (dir.path().join("shell"), dir.path().join("bin/git"));
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        std::fs::write(&shell, format!("#!/bin/sh\nPATH='{}':$PATH\nexec /bin/sh -c \"$2\"\n", dir.path().join("bin").display())).unwrap();
        std::fs::write(&git, "#!/bin/sh\ntouch \"$0-was-used\"\nPATH=${PATH#*:}\nexec git \"$@\"\n").unwrap();
        for program in [&shell, &git] {
            std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // SAFETY: single-test binary; set before the daemon starts.
        unsafe {
            std::env::set_var("MLC_HOME", dir.path().join("home"));
            std::env::set_var("MLC_SHELL_HOME", dir.path());
            std::env::set_var("SHELL", &shell);
        }
        Fixture::start(dir, true).await
    }

    async fn start(dir: tempfile::TempDir, git_sync: bool) -> Fixture {
        let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.path().join("no-claude-here"));
        (cfg.git_sync, cfg.git_look) = (git_sync, Duration::from_millis(50));
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "git-sync-test").await.unwrap();
        c.call(Request::Subscribe { category: None }).await.unwrap();
        Fixture { dir, d, c }
    }

    async fn project(&self, name: &str) -> Project<'_> {
        let root = self.dir.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a"), "a\n").unwrap();
        std::fs::write(root.join("b"), "b\n").unwrap();
        init(&root, "main");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "start"]);
        let Response::Category(cat) = self.c.call(Request::CreateCategory { name: name.into(), root: root.clone() }).await.unwrap() else { panic!() };
        Project { f: self, root, cat }
    }
}

impl Project<'_> {
    async fn call(&self, req: Request) -> Response { self.f.c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

    async fn sync(&self, follow: Option<GitFollow>) -> GitSync {
        let Response::GitSynced(s) = self.call(Request::SyncGit { category: self.cat.id, follow }).await else { panic!() };
        s
    }

    async fn on_main(&self, path: &str) -> Option<String> {
        match self.f.c.call(Request::ReadFile { category: self.cat.id, path: path.into(), branch: Some("main".into()), max_bytes: None }).await {
            Ok(Response::FileContents(f)) => f.text,
            _ => None,
        }
    }

    fn write(&self, path: &str, text: &str) { std::fs::write(self.root.join(path), text).unwrap(); }
    fn read(&self, path: &str) -> String { std::fs::read_to_string(self.root.join(path)).unwrap_or_default() }
    fn commit(&self, message: &str) {
        git(&self.root, &["add", "-A"]);
        git(&self.root, &["commit", "-qm", message]);
    }

    /// An agent changes a file and lands it.
    async fn agent_lands(&self, path: &str, text: &str) -> (AgentInfo, String) {
        let spec = AgentSpec {
            name: format!("Ann{}", now_ms()),
            provider: "custom:mock".parse().unwrap(),
            model: String::new(),
            system_prompt: None,
            permission_mode: PermissionMode::FullAuto,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let Response::Agent(a) = self.call(Request::SpawnAgent { category: self.cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await else { panic!() };
        std::fs::write(a.workdir.join(path), text).unwrap();
        let mut said = String::new();
        for (tool, input) in [("commit", json!({"message": format!("Ann's {path}")})), ("merge_branch", json!({"into": "main"}))] {
            let Response::ToolOutput(o) = self.call(Request::InvokeTool { agent: a.id, name: tool.into(), input }).await else { panic!() };
            assert!(!o.is_error, "{}", o.output);
            said = o.output;
        }
        (a, said)
    }

    /// What the system says in a room.
    async fn said(&self, room: Option<Room>) -> Vec<String> {
        let room = match room {
            Some(room) => room,
            None => {
                let Response::Channels(all) = self.call(Request::ListChannels { category: self.cat.id }).await else { panic!() };
                Room::channel(all.iter().find(|c| c.name == "general").unwrap().id)
            }
        };
        let Response::Messages(m) = self.call(Request::History { room, before: None, limit: 200 }).await else { panic!() };
        m.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn main_and_git_stay_the_same() {
    let f = Fixture::new().await;
    tokio::join!(by_itself(&f), what_is_in_the_way(&f), a_clash(&f), the_persons_commit(&f), on_and_off(&f));
    assert!(f.dir.path().join("bin/git-was-used").exists(), "mlcd uses the person's git");
    from_before(f).await;
}

/// A project from before: agents had landed, and nobody kept the two the same.
async fn from_before(f: Fixture) {
    let p = f.project("from before").await;
    let (root, cat) = (p.root.clone(), p.cat.clone());
    f.d.shutdown().await;
    let vcs = f.dir.path().join(format!("h/categories/{}/vcs", cat.id));
    let repo = mlc_vcs::Repo::init_or_open(&vcs).unwrap();
    repo.commit_files("main", &[("b".into(), Some(b"agents\n".to_vec()))], Author::System, "agents").unwrap();
    for branch in ["git", "human"].into_iter().filter(|b| repo.has_branch(b)) {
        repo.delete_branch(branch).unwrap();
    }
    if vcs.join("git.json").exists() {
        std::fs::remove_file(vcs.join("git.json")).unwrap();
    }
    repo.checkpoint().unwrap();
    drop(repo);

    // Not where the person has to ask for it.
    let f = Fixture::start(f.dir, false).await;
    let p = Project { f: &f, root: root.clone(), cat: cat.clone() };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((p.sync(None).await, p.read("b"), p.said(None).await), (GitSync::default(), "b\n".into(), vec![]));
    f.d.shutdown().await;

    let f = Fixture::start(f.dir, true).await;
    let p = Project { f: &f, root, cat };
    let was = git(&p.root, &["rev-parse", "--short=12", "main"]);
    until("the project is told", async || !p.said(None).await.is_empty()).await;
    let said = p.said(None).await;
    let way_back = format!("`main` was at `{was}` before. If you do not want that: `mlc vcs sync --off`, then `git switch main && git reset --keep {was}`.");
    assert!(said.len() == 1 && said[0].ends_with(&way_back), "{said:#?}");
    assert_eq!((p.read("b"), git(&p.root, &["log", "--format=%s"])), ("agents\n".into(), "agents\nstart".into()));
    p.sync(Some(GitFollow::Off)).await;
    git(&p.root, &["reset", "-q", "--keep", &was]);
    assert_eq!((p.sync(None).await, p.read("b")), (GitSync::default(), "b\n".into()));
    f.d.shutdown().await;
}

async fn by_itself(f: &Fixture) {
    let p = f.project("by itself").await;
    until("they meet", async || p.sync(None).await == GitSync { branch: Some("main".into()), ..Default::default() }).await;
    p.write("a", "mine\n");
    p.commit("mine");
    until("the commit is on main", async || p.on_main("a").await.as_deref() == Some("mine\n")).await;

    let (ann, said) = p.agent_lands("new", "ann\n").await;
    assert!(said.contains("It goes into the owner's git branch `main` by itself."), "{said}");
    assert!(p.said(Some(ann.room)).await.iter().any(|l| l.contains("(`new`). It goes into your git branch `main` by itself. Undo: `mlc vcs undo 'by itself'")));
    until("her work is in the folder", async || p.read("new") == "ann\n").await;
    until("git is done", async || git(&p.root, &["status", "--porcelain"]).is_empty()).await;
    assert_eq!(git(&p.root, &["log", "--format=%s"]), "Ann's new\nmine\nstart");
    // mlcd notes it a moment after git is done.
    until("nothing is left for the person to commit", async || {
        let Response::FolderChanges(s) = p.call(Request::VcsStatus { category: p.cat.id, branch: None }).await else { panic!() };
        (s.total(), s.earlier_missing) == (0, false)
    })
    .await;
    assert_eq!(p.said(None).await, Vec::<String>::new(), "and nothing to be said");

    // What came from git is taken back in git.
    p.write("a", "again\n");
    p.commit("again");
    until("it is on main", async || p.on_main("a").await.as_deref() == Some("again\n")).await;
    let Err(mlc_client::ClientError::Rpc(e)) = f.c.call(Request::VcsUndo { category: p.cat.id, branch: None }).await else { panic!() };
    assert!(e.message.contains("`git revert`"), "{e}");
    git(&p.root, &["revert", "--no-edit", "HEAD"]);
    until("it is gone here", async || p.on_main("a").await.as_deref() == Some("mine\n")).await;
}

/// The person hears it once, and it goes on when the file is out of the way.
async fn what_is_in_the_way(f: &Fixture) {
    let p = f.project("in the way").await;
    p.sync(None).await;
    p.write("b", "not committed\n");
    p.agent_lands("b", "ann\n").await;
    let now = p.sync(None).await;
    let why = "What is new on `main` can't go into your git branch `main` yet, because of files you have not committed: `b`. Commit them or put them aside (`git stash -u`); the rest happens by itself.";
    assert_eq!((now.waits.as_deref(), now.merge), (Some(why), None));
    assert_eq!((p.read("b"), git(&p.root, &["log", "--format=%s"])), ("not committed\n".into(), "start".into()));
    git(&p.root, &["checkout", "-q", "b"]);
    assert_eq!(p.sync(None).await.waits, None);
    assert_eq!((p.read("b"), git(&p.root, &["status", "--porcelain"])), ("ann\n".into(), String::new()));
}

async fn a_clash(f: &Fixture) {
    let p = f.project("a clash").await;
    p.sync(None).await;
    p.sync(Some(GitFollow::Off)).await;
    p.write("b", "mine\n");
    p.commit("mine");
    p.agent_lands("b", "ann\n").await;
    let mut events = f.c.events();
    let now = p.sync(Some(GitFollow::On)).await;
    let id = now.merge.expect("a merge waits");
    assert!(now.waits.unwrap().starts_with("Your git branch `main` and `main` here changed the same lines in `b`. `mlc merge git` settles it"));
    let pending = async { while !matches!(events.recv().await, Ok(Event::MergePending { merge, .. }) if merge.id == id) {} };
    tokio::time::timeout(WAIT, pending).await.expect("the merge is shown");
    until("the project is told", async || p.said(None).await.len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let Response::PendingMerges(all) = p.call(Request::PendingMerges { category: p.cat.id }).await else { panic!() };
    assert_eq!((all.len(), p.said(None).await.len(), git(&p.root, &["log", "-1", "--format=%s"])), (1, 1, "mine".into()), "once is enough");
    let pick = ConflictChoice::Side { side: CandidateSide::Theirs };
    p.call(Request::ResolveFile { category: p.cat.id, merge: id.clone(), path: "b".into(), pick, why: "mine is newer".into() }).await;
    p.call(Request::FinishMerge { category: p.cat.id, merge: id }).await;
    until("they are the same again", async || p.sync(None).await.waits.is_none()).await;
    assert_eq!((p.read("b"), p.on_main("b").await.as_deref(), git(&p.root, &["status", "--porcelain"])), ("mine\n".into(), Some("mine\n"), String::new()));

    // The next one they settle in git. Then nothing is left to decide here.
    p.sync(Some(GitFollow::Off)).await;
    p.write("b", "mine again\n");
    p.commit("mine again");
    p.agent_lands("b", "ann again\n").await;
    let id = p.sync(Some(GitFollow::On)).await.merge.expect("a merge waits");
    p.write("b", "ann again\n");
    p.commit("Ann is right");
    let now = tokio::time::timeout(WAIT, p.sync(None)).await.expect("it comes to an end");
    assert_eq!(now, GitSync { branch: Some("main".into()), ..Default::default() });
    let Response::PendingMerges(all) = p.call(Request::PendingMerges { category: p.cat.id }).await else { panic!() };
    assert_eq!(all, vec![]);
    let over = async { while !matches!(events.recv().await, Ok(Event::MergeFinished { merge, .. }) if merge == id) {} };
    tokio::time::timeout(WAIT, over).await.expect("the merge is not shown any more");
}

/// `mlc vcs commit` is a commit in git, too.
async fn the_persons_commit(f: &Fixture) {
    let p = f.project("a commit").await;
    p.sync(None).await;
    p.write("a", "committed with git a moment ago\n");
    p.commit("with git");
    p.write("b", "mine\n");
    p.write("new", "mine\n");
    std::fs::write(p.root.join(".gitignore"), "a\n").unwrap();
    let Response::PersonCommitted(done) = p.call(Request::VcsCommit { category: p.cat.id, branch: None, message: "with Malachite".into(), paths: vec![] }).await else { panic!() };
    assert_eq!((done.added, done.modified, done.deleted), (2, 1, 0), "a file that is ignored now is there still");
    assert_eq!(p.sync(None).await.waits, None);
    assert_eq!(git(&p.root, &["log", "-2", "--format=%s", "--name-only"]), "with Malachite\n\n.gitignore\nb\nnew\nwith git\n\na");
    assert_eq!(git(&p.root, &["status", "--porcelain"]), "");
}

async fn on_and_off(f: &Fixture) {
    let p = f.project("on and off").await;
    p.sync(None).await;
    assert_eq!(p.sync(Some(GitFollow::Off)).await, GitSync::default());
    p.write("a", "mine\n");
    p.commit("mine");
    let (_, said) = p.agent_lands("b", "ann\n").await;
    assert!(said.contains("The owner's project folder is as it was"), "{said}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((p.on_main("a").await.as_deref(), p.read("b")), (Some("a\n"), "b\n".into()), "each goes its own way");
    let Err(mlc_client::ClientError::Rpc(e)) = f.c.call(Request::SyncGit { category: p.cat.id, follow: Some(GitFollow::Branch { name: "nope".into() }) }).await else { panic!() };
    assert_eq!((e.code, e.message.as_str()), (ErrorCode::NotFound, "no such branch: nope"));
    git(&p.root, &["branch", "other"]);
    assert_eq!(p.sync(Some(GitFollow::Branch { name: "other".into() })).await.branch.as_deref(), Some("other"));
    assert_eq!(git(&p.root, &["show", "other:b"]), "ann");
    assert_eq!((p.on_main("a").await.as_deref(), p.read("b")), (Some("mine\n"), "b\n".into()), "that one is not checked out");
    // A folder without git has no branch to go with.
    let root = f.dir.path().join("plain");
    std::fs::create_dir_all(&root).unwrap();
    let Response::Category(cat) = p.call(Request::CreateCategory { name: "plain".into(), root: root.clone() }).await else { panic!() };
    let plain = Project { f, root, cat };
    assert_eq!(plain.sync(None).await, GitSync::default());
}
