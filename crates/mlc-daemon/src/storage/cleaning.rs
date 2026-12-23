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
    assert_eq!(std::fs::read_dir(d.data().join(".removing")).unwrap().count(), 0);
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
        fill(&a.workdir.join("target/app"), 2 * MB);
    }
    // It last worked four days ago; mlcd reads that when it starts.
    let then = now_ms() - 4 * 24 * 3_600_000;
    d.daemon.core.store.update_agent(rested.id, |a| a.created_ms = then).unwrap();
    d.daemon.core.store.set_agent_active(rested.id, then).unwrap();
    d.daemon.shutdown().await;
    d.daemon = start(d.dir.path(), mac.clone()).await;
    let core = &d.daemon.core;
    core.store.set_agent_active(rested.id, then).unwrap();

    let there = || [&rested, &fresh].map(|a| a.workdir.join("target/app").exists());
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
