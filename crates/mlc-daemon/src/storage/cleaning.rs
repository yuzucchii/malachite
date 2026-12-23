//! Tests of disk space over the socket, with a real mlcd and agents: counting while clients watch, the list, and a cleaning that
//! never takes what somebody works on or what is saved nowhere else.

use super::{GB, clean};
use crate::mac::{Mac, MemoryNow};
use crate::{Daemon, DaemonConfig, DaemonHandle};
use mlc_client::Client;
use mlc_llm::Backend;
use mlc_llm::mock::ScriptedChat;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(60);
const MB: usize = 1 << 20;

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcstor").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon of this test module starts.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

struct Demo {
    dir: tempfile::TempDir,
    daemon: DaemonHandle,
    c: Client,
    cat: Category,
}

/// A Mac with this much space left.
struct Left(AtomicU64);

impl Mac for Left {
    fn memory(&self) -> Option<MemoryNow> { None }
    fn disk_free(&self, _: &Path) -> Option<u64> { Some(self.0.load(Ordering::Relaxed)) }
    fn cores(&self) -> usize { 4 }
    fn ram(&self) -> u64 { 16 << 30 }
}

async fn start(dir: &Path, mac: Arc<dyn Mac>) -> DaemonHandle {
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    let mut slow = ScriptedChat::echo().with_delay(Duration::from_secs(20));
    slow.provider = ProviderId::Custom("slow".into());
    cfg.extra_backends = vec![Backend::Chat(Arc::new(slow))];
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    (cfg.index_watch, cfg.sandbox, cfg.allow_network, cfg.subzero, cfg.chordinator, cfg.mac) = (false, false, false, false, false, mac);
    Daemon::start(cfg).await.unwrap()
}

impl Demo {
    async fn new() -> Self { Self::on(Arc::new(crate::mac::RoomyMac)).await }

    async fn on(mac: Arc<dyn Mac>) -> Self {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join("web")).unwrap();
        for (p, text) in [("Cargo.toml", "[package]\n"), ("web/package.json", "{}\n"), (".gitignore", "target/\nnode_modules/\nout/\n")] {
            std::fs::write(project.join(p), text).unwrap();
        }
        let daemon = start(dir.path(), mac).await;
        let mut build = mlc_protocol::build::current("mlc");
        build.wants = vec![mlc_protocol::build::caps::STORAGE_V1.into()];
        let c = Client::connect_as(daemon.socket_path(), "storage", Some(build)).await.unwrap();
        c.call(Request::Subscribe { category: None }).await.unwrap();
        let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
        Self { dir, daemon, c, cat }
    }

    fn data(&self) -> PathBuf { self.dir.path().join("h") }

    async fn agent(&self, name: &str, provider: &str) -> AgentInfo {
        let spec = AgentSpec {
            name: name.into(),
            provider: provider.parse().unwrap(),
            model: "mock".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        match self.c.call(Request::SpawnAgent { category: self.cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() {
            Response::Agent(a) => a,
            other => panic!("{other:?}"),
        }
    }

    async fn commit(&self, a: &AgentInfo) {
        let ws = self.daemon.core.workspace_for(&mlc_agent::AgentCtx::from_info(a)).await.unwrap();
        ws.commit(Author::Agent(a.id), "work").await.unwrap().unwrap();
    }

    /// Paths of `a`'s files that differ from its branch.
    async fn changed(&self, a: &AgentInfo) -> Vec<String> {
        let ws = self.daemon.core.workspace_for(&mlc_agent::AgentCtx::from_info(a)).await.unwrap();
        ws.status().await.unwrap().into_iter().map(|c| c.path).collect()
    }

    async fn off(&self, a: &AgentInfo) {
        self.c.call(Request::AgentOff { agent: AgentRef::Id { id: a.id }, confirm_busy: true }).await.unwrap();
    }

    async fn plan(&self, what: &[CleanWhat]) -> CleanPlan {
        // SAFETY: no arguments. Blocks are counted once they are on disk.
        unsafe { libc::sync() };
        match self.c.call(Request::PlanCleaning { what: what.to_vec(), agents: vec![] }).await.unwrap() {
            Response::CleanPlan(p) => p,
            other => panic!("{other:?}"),
        }
    }

    async fn clean(&self, plan: &CleanPlan, items: &[u32]) -> CleanReport {
        match self.c.call(Request::CleanStorage { plan: plan.id.clone(), items: items.to_vec() }).await.unwrap() {
            Response::Cleaned(r) => r,
            other => panic!("{other:?}"),
        }
    }

    async fn status(&self) -> StorageStatus {
        match self.c.call(Request::Storage { refresh: false }).await.unwrap() {
            Response::Storage(s) => s,
            other => panic!("{other:?}"),
        }
    }
}

/// `n` bytes nothing else has.
fn fill(p: &Path, n: usize) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut x = (p.as_os_str().len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let data: Vec<u8> = (0..n / 8)
        .flat_map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()
        })
        .collect();
    std::fs::write(p, data).unwrap();
}

fn owned(p: &CleanPlan) -> Vec<(String, String)> {
    let mut v: Vec<_> = p.items.iter().map(|i| (i.owner.clone(), i.name.clone())).collect();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn builds_of_resting_agents_go_and_everything_else_stays() {
    let d = Demo::new().await;
    let (rests, works) = (d.agent("rests", "custom:mock").await, d.agent("works", "custom:slow").await);
    for a in [&rests, &works] {
        fill(&a.workdir.join("target/debug/app"), 3 * MB);
        fill(&a.workdir.join("web/node_modules/lib/index.js"), 2 * MB);
        fill(&a.workdir.join("out/film.mov"), 2 * MB);
        fill(&a.workdir.join(".scratch/frames/1.png"), 2 * MB);
    }
    fill(&d.data().join(format!("categories/{}/target/{}/debug/x", d.cat.id, rests.id)), 4 * MB);
    let mut rx = d.c.events();
    d.c.call(Request::SendMessage { room: works.room, text: "go".into() }).await.unwrap();
    tokio::time::timeout(WAIT, async {
        while !matches!(rx.recv().await, Ok(Event::AgentUpserted(a)) if a.id == works.id && a.state.lifecycle() == Lifecycle::Busy) {}
    })
    .await
    .unwrap();

    let plan = d.plan(&[CleanWhat::Builds]).await;
    let mine = |n: &str| ("@rests in demo".to_string(), n.to_string());
    assert_eq!(owned(&plan), [mine("Build folder"), mine("target"), mine("web/node_modules")]);
    assert!(plan.bytes >= 9 * MB as u64 && plan.bytes < 10 * MB as u64, "{}", plan.bytes);
    let why = |end: &str| plan.kept.iter().find(|k| k.path.ends_with(end)).map(|k| k.reason.clone()).unwrap_or_default();
    assert!(why(&format!("{}/target", works.id)).contains("working") && why(&format!("{}/out", rests.id)).contains("nowhere else"), "{:?}", plan.kept);
    assert!(why(&format!("{}/.scratch", rests.id)).contains("nowhere else"));

    let r = d.clean(&plan, &[]).await;
    assert_eq!((r.removed, r.bytes, r.kept.len()), (3, plan.bytes, 0));
    let there = |a: &AgentInfo, p: &str| a.workdir.join(p).exists();
    assert!(!there(&rests, "target") && !there(&rests, "web/node_modules"));
    assert!(["web/package.json", "out/film.mov", ".scratch/frames/1.png"].iter().all(|p| there(&rests, p)));
    assert!(["target/debug/app", "web/node_modules/lib/index.js"].iter().all(|p| there(&works, p)));
    // Nothing is left on its way out, neither here nor in the build store.
    let left = |p: &str| std::fs::read_dir(d.data().join(p)).map_or(0, |d| d.count());
    assert_eq!((left(".removing"), left("builds/making")), (0, 0));
    assert_eq!(d.status().await.last_clean.unwrap().removed, 3);
    let again = d.c.call(Request::CleanStorage { plan: plan.id, items: vec![] }).await;
    assert!(again.unwrap_err().to_string().contains("make a new one"), "one yes, one cleaning");
    d.daemon.shutdown().await;
}

/// The list was right when it was made. What counts is what is true when its turn comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_item_is_checked_again() {
    let d = Demo::new().await;
    let [no_manifest, has_program, committed, link] = [d.agent("a", "custom:mock").await, d.agent("b", "custom:mock").await, d.agent("c", "custom:mock").await, d.agent("d", "custom:mock").await];
    for a in [&no_manifest, &has_program, &committed, &link] {
        fill(&a.workdir.join("target/debug/app"), 2 * MB);
    }
    let plan = d.plan(&[CleanWhat::Builds]).await;
    assert_eq!(plan.items.len(), 4);
    std::fs::remove_file(no_manifest.workdir.join("Cargo.toml")).unwrap();
    let mut program = std::process::Command::new("/bin/sleep").arg("120").current_dir(has_program.workdir.join("web")).spawn().unwrap();
    std::fs::write(committed.workdir.join(".gitignore"), "").unwrap();
    d.commit(&committed).await;
    let elsewhere = d.dir.path().join("elsewhere");
    std::fs::rename(link.workdir.join("target"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, link.workdir.join("target")).unwrap();

    let r = d.clean(&plan, &[]).await;
    let _ = program.kill();
    let _ = program.wait();
    assert_eq!((r.removed, r.bytes), (0, 0));
    let why = |a: &AgentInfo| r.kept.iter().find(|k| k.agent == Some(a.id)).map(|k| k.reason.as_str()).unwrap();
    assert!(why(&no_manifest).contains("can be made again"), "{}", why(&no_manifest));
    assert!(why(&has_program).contains("program still runs"), "{}", why(&has_program));
    assert!(why(&committed).contains("part of the project"), "{}", why(&committed));
    assert!(elsewhere.join("debug/app").exists() && [&no_manifest, &has_program, &committed].iter().all(|a| a.workdir.join("target/debug/app").exists()));
    d.daemon.shutdown().await;
}

/// A folder with the name of a build, or an environment in a folder of one's own, may hold work that nobody committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_in_what_looks_like_a_build_stays() {
    let d = Demo::new().await;
    let a = d.agent("a", "custom:mock").await;
    let at = |p: &str| a.workdir.join(p);
    std::fs::write(at("settings.gradle"), "include 'build'\n").unwrap();
    std::fs::write(at("requirements.txt"), "flask\n").unwrap();
    // `python -m venv .` in a folder of one's own; a new Python makes the project ignore all of it.
    std::fs::create_dir_all(at("ignored")).unwrap();
    for (p, text) in [("tool/pyvenv.cfg", ""), ("ignored/pyvenv.cfg", ""), ("ignored/.gitignore", "*\n")] {
        std::fs::create_dir_all(at(p).parent().unwrap()).unwrap();
        std::fs::write(at(p), text).unwrap();
    }
    for p in ["build/src/main/java/App.java", "tool/lib/x.py", "ignored/main.py", "target/debug/app"] {
        fill(&at(p), 2 * MB);
    }
    let plan = d.plan(&[CleanWhat::Builds]).await;
    assert_eq!(owned(&plan), [("@a in demo".to_string(), "target".to_string())]);
    let why = |end: &str| plan.kept.iter().find(|k| k.path.ends_with(end)).map(|k| k.reason.as_str()).unwrap_or_default();
    assert!(why("build").contains("does not ignore") && why("build").contains("build/src/main/java/App.java"), "{:?}", plan.kept);
    assert!(why("tool").contains("does not ignore") && why("ignored").contains("nowhere else"), "{:?}", plan.kept);

    // The project stops ignoring it while the list is open.
    std::fs::write(at(".gitignore"), "node_modules/\n").unwrap();
    let r = d.clean(&plan, &[]).await;
    assert!(r.removed == 0 && r.kept[0].reason.contains("does not ignore"), "{r:?}");
    assert!(["build/src/main/java/App.java", "tool/lib/x.py", "ignored/main.py", "target/debug/app"].iter().all(|p| at(p).exists()));
    d.daemon.shutdown().await;
}

/// A program somebody built is what the build was for: it stays, the list does not promise its space, and the files of its
/// agent are not put away while only they have it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_results_in_a_build_stay() {
    use std::os::unix::fs::PermissionsExt;
    let d = Demo::new().await;
    let a = d.agent("a", "custom:mock").await;
    let at = |p: &str| a.workdir.join(p);
    fill(&at("target/debug/app"), 3 * MB);
    std::fs::set_permissions(at("target/debug/app"), std::fs::Permissions::from_mode(0o755)).unwrap();
    fill(&at("target/debug/deps/x.rlib"), 2 * MB);
    let plan = d.plan(&[CleanWhat::Builds]).await;
    assert_eq!((plan.items.len(), plan.bytes / MB as u64), (1, 2), "{plan:?}");
    assert!(plan.items[0].again.contains("Finished results in it stay"), "{plan:?}");
    let r = d.clean(&plan, &[]).await;
    assert_eq!((r.removed, r.bytes / MB as u64), (1, 2), "{r:?}");
    assert!(at("target/debug/app").exists() && !at("target/debug/deps").exists());

    d.off(&a).await;
    let plan = d.plan(&[CleanWhat::WorkingCopies]).await;
    let why = plan.kept.iter().find(|k| k.path == a.workdir).map(|k| k.reason.as_str());
    assert_eq!((plan.items.len(), why), (0, Some("Saved nowhere else: target/debug/app.")));
    d.daemon.shutdown().await;
}

/// What cargo does not put into its folder somebody else did: the list does not offer what the cleaning would leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_folder_with_something_else_in_it_is_not_offered() {
    let d = Demo::new().await;
    let a = d.agent("a", "custom:mock").await;
    let room = d.data().join(format!("categories/{}/target/{}", d.cat.id, a.id));
    fill(&room.join("debug/x"), 2 * MB);
    assert_eq!(d.plan(&[CleanWhat::Builds]).await.items.len(), 1);
    fill(&room.join("notes/mine.md"), MB);
    let plan = d.plan(&[CleanWhat::Builds]).await;
    assert!(plan.items.is_empty() && plan.kept.iter().any(|k| k.path == room), "{plan:?}");
    d.daemon.shutdown().await;
}

/// Compressed builds have a control of their own (docs/specs/build-store.md): the list says where, and takes none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compressed_builds_are_named_and_stay() {
    let d = Demo::new().await;
    let pack = d.data().join("builds/packs/x");
    fill(&pack, 2 * MB);
    let plan = d.plan(&[CleanWhat::Builds]).await;
    let kept = plan.kept.iter().find(|k| k.path == d.data().join("builds")).map(|k| k.reason.as_str()).unwrap_or_default();
    assert!(plan.items.is_empty() && kept.contains("mlc storage builds delete"), "{plan:?}");
    d.daemon.shutdown().await;
    assert!(pack.exists());
}

/// A build an agent left running works in its folder and writes to the one next to it (`CARGO_TARGET_DIR`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_folder_stays_while_a_program_runs_in_the_agents_files() {
    let d = Demo::new().await;
    let a = d.agent("a", "custom:mock").await;
    let room = d.data().join(format!("categories/{}/target/{}", d.cat.id, a.id));
    fill(&room.join("debug/x"), 2 * MB);
    let plan = d.plan(&[CleanWhat::Builds]).await;
    assert_eq!(plan.items.len(), 1);
    let mut program = std::process::Command::new("/bin/sleep").arg("120").current_dir(&a.workdir).env("CARGO_TARGET_DIR", &room).spawn().unwrap();
    let r = d.clean(&plan, &[]).await;
    let _ = program.kill();
    let _ = program.wait();
    assert!(r.removed == 0 && r.kept[0].reason.contains("program still runs") && room.join("debug/x").exists(), "{r:?}");
    d.daemon.shutdown().await;
}

/// What the Finder calls locked is to stay, and nothing around it goes.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_with_a_locked_file_stays_whole() {
    let d = Demo::new().await;
    let a = d.agent("a", "custom:mock").await;
    let at = |p: &str| a.workdir.join(p);
    fill(&at("target/debug/app"), 2 * MB);
    fill(&at("target/debug/locked"), 2 * MB);
    let flag = |f: &str| assert!(std::process::Command::new("/usr/bin/chflags").arg(f).arg(at("target/debug/locked")).status().unwrap().success());
    flag("uchg");
    let plan = d.plan(&[CleanWhat::Builds]).await;
    let r = d.clean(&plan, &[]).await;
    flag("nouchg");
    assert!(r.removed == 0 && r.kept[0].path == at("target") && r.kept[0].reason.contains("locked debug/locked"), "{r:?}");
    assert!(at("target/debug/app").exists() && at("target/debug/locked").exists());
    d.daemon.shutdown().await;
}

/// mlcd dies while a working copy is looked through on its way out: at the next start it is back, with what only it has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_working_copy_whose_check_did_not_end_is_back_after_a_restart() {
    let mut d = Demo::new().await;
    let (a, b) = (d.agent("a", "custom:mock").await, d.agent("b", "custom:mock").await);
    for x in [&a, &b] {
        d.off(x).await;
    }
    fill(&a.workdir.join("out/film.mov"), 2 * MB);
    d.daemon.shutdown().await;
    let room = d.data().join(".checking");
    let trial = |x: &AgentInfo| room.join(format!("{}.{}", x.category, x.id));
    std::fs::create_dir_all(&room).unwrap();
    std::fs::rename(&a.workdir, trial(&a)).unwrap();
    // Somebody made files in its old place since: neither is lost.
    fill(&trial(&b).join("only.txt"), 8);
    // What was already decided goes.
    fill(&d.data().join(".removing/old/x"), 8);
    d.daemon = start(d.dir.path(), Arc::new(crate::mac::RoomyMac)).await;
    assert!(a.workdir.join("out/film.mov").exists() && !trial(&a).exists());
    assert!(trial(&b).join("only.txt").exists() && b.workdir.join("Cargo.toml").exists());
    d.c = Client::connect_as(d.daemon.socket_path(), "storage", None).await.unwrap();
    d.c.call(Request::AgentOn { agent: AgentRef::Id { id: a.id }, deliver: None }).await.unwrap();
    assert!(a.workdir.join("out/film.mov").exists());
    assert_eq!(d.changed(&a).await, Vec::<String>::new());
    tokio::time::timeout(WAIT, async {
        while d.data().join(".removing/old").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    d.daemon.shutdown().await;
}

/// A recommendation promises what the list then holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopped_agents_are_recommended_only_when_their_files_can_go() {
    let d = Demo::new().await;
    let (dirty, done) = (d.agent("dirty", "custom:mock").await, d.agent("done", "custom:mock").await);
    fill(&dirty.workdir.join("art/big.psd"), 80 * MB);
    // What is committed is in the history anyway; what putting it away frees is the build.
    fill(&done.workdir.join("target/debug/app"), 60 * MB);
    for a in [&dirty, &done] {
        d.off(a).await;
    }
    let said = async || {
        // SAFETY: no arguments.
        unsafe { libc::sync() };
        d.daemon.core.clone().storage_refresh().await;
        let c = d.status().await;
        c.advice.iter().find(|a| a.action == AdviceAction::Clean { what: CleanWhat::WorkingCopies }).map_or(0, |a| a.bytes) / MB as u64
    };
    let first = said().await;
    let plan = d.plan(&[CleanWhat::WorkingCopies]).await;
    assert_eq!((first, plan.items.iter().map(|i| i.agent).collect::<Vec<_>>()), (plan.bytes / MB as u64, vec![Some(done.id)]));
    assert!(first >= 60, "{first}");
    // It is looked at again when something changed, in the files or in the history.
    std::fs::write(done.workdir.join("later.txt"), "x").unwrap();
    assert_eq!(said().await, 0);
    d.commit(&done).await;
    assert_eq!(said().await, first);
    d.daemon.shutdown().await;
}

/// `cargo install` and `go install` put programs next to the caches: nothing brings those back by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn programs_that_agents_installed_are_no_cache() {
    let d = Demo::new().await;
    let at = |p: &str| d.data().join("sandbox/cache").join(p);
    let stay = ["cargo/bin/ripgrep", "go/bin/gopls", "unknown/data"];
    let go = ["cargo/registry/cache/x.crate", "go/pkg/mod/y@v1/y.go", "npm/_cacache/z"];
    stay.iter().chain(&go).for_each(|p| fill(&at(p), 2 * MB));
    let plan = d.plan(&[CleanWhat::Caches]).await;
    let mut names: Vec<&str> = plan.items.iter().map(|i| i.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["Cache of cargo/registry", "Cache of go/pkg/mod", "Cache of npm"]);
    let kept: Vec<&Path> = plan.kept.iter().filter(|k| k.reason.contains("installed")).map(|k| k.path.as_path()).collect();
    assert!(kept.len() == 3 && kept.contains(&at("cargo").as_path()), "{:?}", plan.kept);
    let r = d.clean(&plan, &[]).await;
    assert_eq!((r.removed, r.kept.len()), (3, 0), "{r:?}");
    assert!(stay.iter().all(|p| at(p).exists()) && !go.iter().any(|p| at(p).exists()));
    d.daemon.shutdown().await;
}

/// Versions of Malachite that are neither running nor the way back nor among the newest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_versions_go_and_the_ones_in_use_stay() {
    use mlc_release::layout::{KEEP_RELEASES, Releases};
    let d = Demo::new().await;
    let r = Releases::new(&d.data());
    let mut ids = Vec::new();
    for n in 0..KEEP_RELEASES + 3 {
        let bins = d.dir.path().join(format!("bins{n}"));
        mlc_release::manifest::BINARIES.iter().for_each(|b| fill(&bins.join(b), MB));
        std::fs::write(bins.join("mlcd"), format!("version {n}")).unwrap();
        let _lock = r.lock().unwrap();
        ids.push(r.import_local(&bins).unwrap().id);
        // When it came is what "newest" goes by.
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let id = |n: usize| mlc_release::manifest::ReleaseId::parse(&ids[n]).unwrap();
    r.switch_current(&id(0)).unwrap();
    let plan = d.plan(&[CleanWhat::Releases]).await;
    let mut names: Vec<String> = plan.items.iter().map(|i| i.name.clone()).collect();
    names.sort();
    let mut old = [format!("Version {}", ids[1]), format!("Version {}", ids[2])];
    old.sort();
    assert_eq!(names, old);
    // One of them is put to use while the list is open.
    r.switch_current(&id(1)).unwrap();
    let report = d.clean(&plan, &[]).await;
    assert!(report.removed == 1 && report.kept.len() == 1 && report.kept[0].reason.contains("in use"), "{report:?}");
    let there: Vec<bool> = (0..ids.len()).map(|n| r.dir(&id(n)).exists()).collect();
    assert_eq!(there, [true, true, false, true, true, true]);
    d.daemon.shutdown().await;
}

/// Without a result there are no numbers, whether somebody counts right now or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_counted_is_not_zero() {
    let d = Demo::new().await;
    let st = d.daemon.core.storage_status();
    assert!(st.counted_ms.is_none() && st.counting.is_none() && st.kinds.iter().all(|k| k.counting), "{st:?}");
    d.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_of_a_stopped_agent_are_put_away_and_come_back() {
    let d = Demo::new().await;
    let [done, dirty, result, on] = [d.agent("done", "custom:mock").await, d.agent("dirty", "custom:mock").await, d.agent("result", "custom:mock").await, d.agent("on", "custom:mock").await];
    for a in [&done, &dirty, &result, &on] {
        fill(&a.workdir.join("target/debug/app"), 2 * MB);
        std::fs::write(a.workdir.join("work.txt"), a.spec.name.as_bytes()).unwrap();
        d.commit(a).await;
    }
    std::fs::write(dirty.workdir.join("later.txt"), "x").unwrap();
    // What an agent that ran a program has: `run_code` writes it again.
    std::fs::create_dir_all(done.workdir.join(".scratch/code")).unwrap();
    for p in [".scratch/.gitignore", ".scratch/code/.gitignore", ".scratch/code/x.py"] {
        std::fs::write(done.workdir.join(p), "*\n").unwrap();
    }
    fill(&result.workdir.join("out/film.mov"), 2 * MB);
    for a in [&done, &dirty, &result] {
        d.off(a).await;
    }
    let plan = d.plan(&[CleanWhat::Builds, CleanWhat::WorkingCopies]).await;
    let files = plan.items.iter().filter(|i| i.what == CleanWhat::WorkingCopies).map(|i| i.agent).collect::<Vec<_>>();
    assert_eq!(files, [Some(done.id)]);
    assert!(!plan.items.iter().any(|i| i.agent == Some(done.id) && i.what == CleanWhat::Builds), "its builds go with it");
    let why = |a: &AgentInfo| plan.kept.iter().find(|k| k.path == a.workdir).map(|k| k.reason.as_str()).unwrap();
    assert_eq!((why(&dirty), why(&result)), ("Not committed: later.txt.", "Saved nowhere else: out/film.mov."));
    let id = plan.items.iter().find(|i| i.what == CleanWhat::WorkingCopies).unwrap().id;
    let r = d.clean(&plan, &[id]).await;
    assert_eq!((r.removed, r.kept.len()), (1, 0), "{r:?}");
    assert!(!done.workdir.exists() && dirty.workdir.join("later.txt").exists() && result.workdir.join("out/film.mov").exists());

    d.c.call(Request::AgentOn { agent: AgentRef::Id { id: done.id }, deliver: None }).await.unwrap();
    assert_eq!(std::fs::read_to_string(done.workdir.join("work.txt")).unwrap(), "done");
    assert_eq!(d.changed(&done).await, Vec::<String>::new());
    d.daemon.shutdown().await;
}

/// A working copy that is gone (an agent's folder deleted by hand, a restored backup) is laid out again from its branch
/// when the agent comes back, not taken for one whose files were all deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_without_its_folder_gets_its_files_back() {
    let d = Demo::new().await;
    let a = d.agent("lost", "custom:mock").await;
    d.off(&a).await;
    std::fs::remove_dir_all(&a.workdir).unwrap();
    d.c.call(Request::AgentOn { agent: AgentRef::Id { id: a.id }, deliver: None }).await.unwrap();
    assert!(a.workdir.join("Cargo.toml").exists());
    assert_eq!(d.changed(&a).await, Vec::<String>::new());
    d.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn caches_are_emptied_also_write_protected_ones() {
    use std::os::unix::fs::PermissionsExt;
    let d = Demo::new().await;
    let npm = d.data().join("sandbox/cache/npm");
    fill(&npm.join("mod/file"), 2 * MB);
    std::fs::set_permissions(npm.join("mod"), std::fs::Permissions::from_mode(0o555)).unwrap();
    let unused = d.data().join("cache/fp/ab").join(format!("ab{}", "0".repeat(62)));
    fill(&unused, 3 * MB);
    let plan = d.plan(&[CleanWhat::Caches]).await;
    let names: Vec<&str> = plan.items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["Copies that no agent uses", "Cache of npm"]);
    assert_eq!(plan.bytes, 5 * MB as u64);
    let r = d.clean(&plan, &[]).await;
    assert_eq!((r.removed, r.kept.len()), (2, 0), "{r:?}");
    assert!(!unused.exists() && npm.is_dir() && std::fs::read_dir(&npm).unwrap().next().is_none());
    d.daemon.shutdown().await;
}

/// The first look is told while it runs, the result stays over a restart, and who does not know the event is not sent it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn counting_is_told_and_kept() {
    let d = Demo::new().await;
    let a = d.agent("a", "custom:mock").await;
    fill(&a.workdir.join("art/big.png"), 8 * MB);
    // SAFETY: no arguments.
    unsafe { libc::sync() };
    let old = Client::connect_as(d.daemon.socket_path(), "old", None).await.unwrap();
    old.call(Request::Subscribe { category: None }).await.unwrap();
    let (mut rx, mut old_rx) = (d.c.events(), old.events());
    let first = d.status().await;
    assert!(first.counting.is_some() && first.counted_ms.is_none() && first.kinds.iter().all(|k| k.counting));
    let st = tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(Event::StorageChanged(s)) = rx.recv().await
                && s.counting.is_none()
            {
                return s;
            }
        }
    })
    .await
    .unwrap();
    assert!(st.counted_ms.is_some() && st.kinds.iter().all(|k| !k.counting) && st.error.is_none());
    let disk = st.disk.clone().unwrap();
    assert!(disk.total > disk.free && disk.used() > 0 && !disk.name.is_empty());
    assert_eq!(st.kinds.iter().map(|k| k.bytes).sum::<u64>(), st.bytes);
    assert_eq!(st.projects.iter().map(|p| p.bytes).sum::<u64>(), st.bytes);
    let Response::StorageShares(shares) = d.c.call(Request::StorageDetail { kind: Some(StorageKind::Images), category: Some(d.cat.id) }).await.unwrap() else { panic!() };
    assert_eq!((shares[0].name.as_str(), shares[0].bytes), ("@a", 8 * MB as u64));
    assert_eq!((shares[0].items[0].name.as_str(), &shares[0].items[0].path), ("art/big.png", &a.workdir.join("art/big.png")));
    assert!(shares[0].items[0].path.exists());

    old.call(Request::ListCategories).await.unwrap();
    while let Ok(e) = old_rx.try_recv() {
        assert!(!matches!(e, Event::StorageChanged(_)));
    }
    d.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cleaning_by_itself_is_off_until_it_is_turned_on() {
    let d = Demo::new().await;
    assert_eq!(d.status().await.auto, AutoClean { on: false, after_days: 3, below_gb: 20 });
    use mlc_protocol::storage::settings;
    let set = |key: &str, value: serde_json::Value| d.c.call(Request::SetSetting { key: key.into(), value });
    assert!(set(settings::BELOW_GB, 0.into()).await.is_err());
    let mut rx = d.c.events();
    set(settings::AUTO, true.into()).await.unwrap();
    let said = async {
        loop {
            if let Ok(Event::StorageChanged(s)) = rx.recv().await
                && s.auto.on
            {
                return;
            }
        }
    };
    tokio::time::timeout(WAIT, said).await.unwrap();
    d.daemon.shutdown().await;
}

/// Only when the disk is nearly full, only builds, only of agents that have not worked for the days it says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn by_itself_only_when_space_is_short_and_agents_rest() {
    let mac = Arc::new(Left((25 * GB).into()));
    let mut d = Demo::on(mac.clone()).await;
    let (rested, fresh) = (d.agent("rested", "custom:mock").await, d.agent("fresh", "custom:mock").await);
    for a in [&rested, &fresh] {
        fill(&a.workdir.join("target/debug/app"), 2 * MB);
    }
    // It last worked four days ago; mlcd reads that when it starts.
    let then = now_ms() - 4 * 24 * 3_600_000;
    d.daemon.core.store.update_agent(rested.id, |a| a.created_ms = then).unwrap();
    d.daemon.core.store.set_agent_active(rested.id, then).unwrap();
    d.daemon.shutdown().await;
    d.daemon = start(d.dir.path(), mac.clone()).await;
    let core = &d.daemon.core;
    core.store.set_agent_active(rested.id, then).unwrap();

    let there = || [&rested, &fresh].map(|a| a.workdir.join("target/debug/app").exists());
    let auto = |on: bool| core.store.set_setting(mlc_protocol::storage::settings::AUTO, &serde_json::json!(on)).unwrap();
    auto(true);
    clean::by_itself(core).await;
    assert_eq!(there(), [true, true], "25 GB are free");
    mac.0.store(5 * GB, Ordering::Relaxed);
    auto(false);
    clean::by_itself(core).await;
    assert_eq!(there(), [true, true], "it is off");
    auto(true);
    clean::by_itself(core).await;
    assert_eq!(there(), [false, true]);
    assert!(core.storage.inner.lock().last_clean.as_ref().is_some_and(|r| r.by_itself && r.removed == 1));
    d.daemon.shutdown().await;
}

/// What everybody else feels while 400,000 files are looked at.
/// `cargo test -p mlc-daemon --lib storage::cleaning::measure -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "makes 400,000 files"]
async fn measure_what_others_feel() {
    let d = Demo::new().await;
    let a = d.agent("a", "custom:mock").await;
    super::tests::many_files(&d.data());
    // SAFETY: no arguments.
    unsafe { libc::sync() };
    tokio::time::sleep(Duration::from_secs(20)).await;
    let ask = async |what: &str, until: &dyn Fn() -> bool| {
        let ws = d.daemon.core.workspace_for(&mlc_agent::AgentCtx::from_info(&a)).await.unwrap();
        let (mut asks, mut commits) = (Vec::new(), Vec::new());
        while !until() || asks.len() < 300 {
            let t = std::time::Instant::now();
            d.c.call(Request::History { room: a.room, before: None, limit: 50 }).await.unwrap();
            asks.push(t.elapsed());
            if asks.len() % 10 == 0 {
                std::fs::write(a.workdir.join("x.txt"), format!("{}", asks.len())).unwrap();
                let t = std::time::Instant::now();
                ws.commit(Author::Agent(a.id), "x").await.unwrap();
                commits.push(t.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for (name, mut v) in [("read a room", asks), ("commit a file", commits)] {
            v.sort();
            println!("{what}: {name}: half in {:?}, 99 % in {:?}, slowest {:?} ({} times)", v[v.len() / 2], v[v.len() * 99 / 100], v[v.len() - 1], v.len());
        }
    };
    ask("nothing else runs", &|| true).await;
    let t = std::time::Instant::now();
    d.c.call(Request::Storage { refresh: true }).await.unwrap();
    ask("during the first look", &|| d.daemon.core.storage.inner.lock().now.is_none()).await;
    println!("the first look took {:?}", t.elapsed());
    d.daemon.shutdown().await;
}
