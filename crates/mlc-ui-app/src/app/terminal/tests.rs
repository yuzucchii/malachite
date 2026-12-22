use std::time::{Duration, Instant};

use gpui::{TestAppContext, VisualTestContext};
use mlc_protocol::subzero::SzResponse;

use super::*;
use crate::app::explorer::tests::{TestSource, init_store, project};

#[test]
fn builtins_quoting_and_folders() {
    assert_eq!(builtin("clear"), Some(Builtin::Clear));
    assert_eq!(builtin("history"), Some(Builtin::History));
    assert_eq!(builtin("cd"), Some(Builtin::Cd(String::new())));
    assert_eq!(builtin("cd 'my folder'"), Some(Builtin::Cd("my folder".into())));
    assert_eq!(builtin(r"cd my\ folder"), Some(Builtin::Cd("my folder".into())));
    assert_eq!(builtin("cd \"a b\""), Some(Builtin::Cd("a b".into())));
    // Anything the shell would expand runs in the shell.
    assert_eq!(builtin("cd $HOME"), None);
    assert_eq!(builtin("cd src && ls"), None);
    assert_eq!(builtin("cd \"$X\""), None);
    assert_eq!(builtin("cdrom"), None);
    assert_eq!(unquote("a\\"), None);

    let temp = TempDir::new("mlc-terminal-cd");
    let root = temp.0.clone();
    std::fs::create_dir_all(root.join("src/app")).unwrap();
    let cwd = root.join("src").display().to_string();
    assert_eq!(change_dir(&cwd, "app", &root), Ok(root.join("src/app").display().to_string()));
    assert_eq!(change_dir(&cwd, "./app/../..", &root), Ok(root.display().to_string()));
    assert_eq!(change_dir(&cwd, "", &root), Ok(root.display().to_string()), "bare cd goes to the project root");
    assert_eq!(change_dir(&cwd, "nope", &root), Err("cd: no such folder: nope".into()));
    assert_eq!(display_dir(&root.display().to_string(), &root, "demo"), "demo");
    assert_eq!(display_dir(&root.join("src/app").display().to_string(), &root, "demo"), "demo/src/app");
    assert_eq!(display_dir("/", &root, "demo"), "/");
    assert!(matches!(new_owner("my app/2"), ProcOwner::Other(o) if o.starts_with("terminal:my-app-2:")));
}

/// A temporary folder, removed when dropped (also when a test fails).
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{name}-{}-{:?}", std::process::id(), std::thread::current().id()).replace(['(', ')'], ""));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn open<'a>(store: &Entity<AppStore>, id: CategoryId, cx: &'a mut TestAppContext) -> (Entity<Terminal>, &'a mut VisualTestContext) {
    let store = store.clone();
    let (terminal, cx) = cx.add_window_view(move |_, cx| Terminal::new(store, cx));
    cx.update(|window, cx| terminal.update(cx, |t, cx| t.show(Some((id, String::new())), window, cx)));
    cx.run_until_parked();
    (terminal, cx)
}

fn pump(cx: &mut VisualTestContext, what: &str, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{what}: not reached");
}

fn transcript(terminal: &Entity<Terminal>, id: CategoryId, cx: &mut VisualTestContext) -> String {
    terminal.read_with(cx, |t, _| t.shells.get(&id).map(|s| s.session.transcript()).unwrap_or_default())
}

fn run(terminal: &Entity<Terminal>, line: &str, cx: &mut VisualTestContext) {
    terminal.update(cx, |t, cx| {
        t.input.update(cx, |input, cx| input.set_text(line, cx));
        t.submit(line, cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
fn the_mock_runs_the_simulated_shell_over_its_files(cx: &mut TestAppContext) {
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source.clone(), cx);
    let id = project(&store, "malachite", cx);
    let (terminal, cx) = open(&store, id, cx);
    terminal.read_with(cx, |t, _| assert!(matches!(t.mode, Mode::Simulated) && t.active == Some(id)));
    pump(cx, "listing", |cx| terminal.read_with(cx, |t, _| t.shells.get(&id).is_some_and(|s| s.files.is_some())));

    run(&terminal, "ls", cx);
    let text = transcript(&terminal, id, cx);
    assert!(text.contains("/ $ ls") && text.contains("README.md") && text.contains("crates/"), "{text}");
    assert!(terminal.read_with(cx, |t, cx| t.input.read(cx).is_empty()), "the command line is cleared");

    run(&terminal, "cat README.md", cx);
    assert!(transcript(&terminal, id, cx).contains("# malachite"), "{}", transcript(&terminal, id, cx));

    run(&terminal, "cd crates/mlc-cli", cx);
    run(&terminal, "pwd", cx);
    assert!(transcript(&terminal, id, cx).ends_with("/crates/mlc-cli $ pwd\n/crates/mlc-cli"), "{}", transcript(&terminal, id, cx));

    run(&terminal, "grep report.contains", cx);
    assert!(transcript(&terminal, id, cx).contains("tests/cli.rs:4  assert!(report.contains"), "{}", transcript(&terminal, id, cx));
    let grep = source.requests(|r| matches!(r, Request::Grep { .. }));
    assert!(matches!(&grep[..], [Request::Grep { pattern, .. }] if pattern == r"(?i)report\.contains"), "{grep:?}");

    run(&terminal, "rm -rf /", cx);
    assert!(transcript(&terminal, id, cx).ends_with("Unsupported command. Type help to explore the simulated shell."));
    // Nothing reaches sub-zero or the OS.
    let spawned = |r: &Request| matches!(r, Request::Subzero { request: SzRequest::Register { .. } | SzRequest::ReleaseOwner { .. } });
    assert!(source.requests(spawned).is_empty());

    // History recall and Clear.
    terminal.update(cx, |t, cx| t.recall(true, cx));
    assert_eq!(terminal.read_with(cx, |t, cx| t.input.read(cx).text().to_owned()), "rm -rf /");
    terminal.update(cx, |t, cx| t.clear_output(cx));
    assert_eq!(transcript(&terminal, id, cx), "");

    // "Open in terminal" from the files widget enters the folder.
    cx.update(|window, cx| terminal.update(cx, |t, cx| t.show(Some((id, "crates".into())), window, cx)));
    run(&terminal, "pwd", cx);
    assert_eq!(transcript(&terminal, id, cx), "/crates $ pwd\n/crates");
}

fn group_gone(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    unsafe { libc::killpg(pid as i32, 0) != 0 }
}

/// The pids registered with sub-zero so far, with their owner and signature.
fn registered(source: &TestSource) -> Vec<(u32, String, Option<String>)> {
    source
        .requests(|r| matches!(r, Request::Subzero { request: SzRequest::Register { .. } }))
        .into_iter()
        .map(|r| match r {
            Request::Subzero {
                request: SzRequest::Register { pid, owner: ProcOwner::Other(owner), lifetime: LifetimeKind::Bounded, deadline_ms: Some(deadline), signature },
            } => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
                assert!(deadline > now + 25 * 60_000 && deadline <= now + 31 * 60_000, "a 30-minute deadline");
                (pid, owner, signature)
            }
            other => panic!("unexpected registration {other:?}"),
        })
        .collect()
}

#[gpui::test]
fn the_daemon_runs_real_commands_registered_with_sub_zero(cx: &mut TestAppContext) {
    // Real processes: their pipe threads wake the executor from outside.
    cx.executor().allow_parking();
    let source = TestSource::new("daemon", |r| matches!(r, Request::Subzero { .. }).then(|| Ok(Response::Subzero(SzResponse::Ok))));
    let temp = TempDir::new("mlc-terminal-run");
    let root = temp.0.join("scratch");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let root = root.canonicalize().unwrap();
    source.mock.handle(Request::CreateCategory { name: "scratch".into(), root: root.clone() }).unwrap();
    let store = init_store(source.clone(), cx);
    let id = project(&store, "scratch", cx);
    let (terminal, cx) = open(&store, id, cx);
    terminal.update(cx, |t, _| {
        assert!(matches!(t.mode, Mode::Process { .. }));
        // A plain shell: the test must not depend on the user's login shell setup.
        t.mode = Mode::Process { shell: "/bin/sh".into() };
    });
    let cwd = terminal.read_with(cx, |t, _| t.shells[&id].session.cwd.clone());
    assert_eq!(cwd, root.display().to_string(), "sessions start in the project root");

    run(&terminal, "echo hi", cx);
    pump(cx, "echo", |cx| terminal.read_with(cx, |t, _| !t.running() && t.shells[&id].procs.is_empty()));
    let text = transcript(&terminal, id, cx);
    assert_eq!(text, "scratch $ echo hi\nhi", "{text}");
    let first = registered(&source);
    let [(pid, owner, signature)] = &first[..] else { panic!("{first:?}") };
    assert!(owner.starts_with("terminal:scratch:") && signature.as_deref() == Some("echo hi"), "{owner} {signature:?}");
    assert!(group_gone(*pid));

    // `cd` is tracked by the session; failures and exit codes are shown.
    run(&terminal, "cd sub", cx);
    run(&terminal, "pwd -P; exit 3", cx);
    pump(cx, "pwd", |cx| terminal.read_with(cx, |t, _| !t.running()));
    let text = transcript(&terminal, id, cx);
    assert!(text.ends_with(&format!("scratch/sub $ pwd -P; exit 3\n{}\nexit 3", root.join("sub").display())), "{text}");
    run(&terminal, "cd missing", cx);
    assert!(transcript(&terminal, id, cx).ends_with("cd: no such folder: missing"));

    // Stop interrupts a long command (SIGINT to its group).
    run(&terminal, "sleep 30", cx);
    assert!(terminal.read_with(cx, |t, _| t.running()));
    let sleep = registered(&source).last().unwrap().0;
    let started = Instant::now();
    terminal.update(cx, |t, cx| t.stop(cx));
    pump(cx, "stop", |cx| terminal.read_with(cx, |t, _| !t.running()));
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(transcript(&terminal, id, cx).ends_with("^C\nStopped."), "{}", transcript(&terminal, id, cx));
    pump(cx, "sleep gone", |_| group_gone(sleep));

    // A background process outlives its line until the session ends.
    run(&terminal, "sleep 30 & echo started", cx);
    pump(cx, "background", |cx| transcript(&terminal, id, cx).contains("keep running until this session ends"));
    let background = registered(&source).last().unwrap().0;
    assert!(!group_gone(background) && !terminal.read_with(cx, |t, _| t.running()), "a new command can run");
    assert!(source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::ReleaseOwner { .. } })).is_empty());

    // Quitting kills it and releases the session's owner.
    terminal.update(cx, |t, cx| t.shutdown(cx));
    cx.run_until_parked();
    pump(cx, "background gone", |_| group_gone(background));
    let released = source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::ReleaseOwner { .. } }));
    assert!(
        matches!(&released[..], [Request::Subzero { request: SzRequest::ReleaseOwner { owner: ProcOwner::Other(o) } }] if o == owner),
        "{released:?}"
    );
    assert!(registered(&source).iter().all(|(_, o, _)| o == owner), "one owner per session");
}

/// A daemon-mode terminal on a new project `name` at `root` (a plain
/// `/bin/sh`, not the user's login shell), with `answer` for sub-zero.
fn daemon_terminal<'a>(
    name: &str,
    root: &Path,
    answer: impl Fn(&SzRequest) -> Option<SzResponse> + Send + Sync + 'static,
    cx: &'a mut TestAppContext,
) -> (Arc<TestSource>, Entity<AppStore>, CategoryId, Entity<Terminal>, &'a mut VisualTestContext) {
    cx.executor().allow_parking();
    let source = TestSource::new("daemon", move |r| match r {
        Request::Subzero { request } => Some(Ok(Response::Subzero(answer(request).unwrap_or(SzResponse::Ok)))),
        _ => None,
    });
    source.mock.handle(Request::CreateCategory { name: name.into(), root: root.to_path_buf() }).unwrap();
    let store = init_store(source.clone(), cx);
    let id = project(&store, name, cx);
    let (terminal, cx) = open(&store, id, cx);
    terminal.update(cx, |t, _| t.mode = Mode::Process { shell: "/bin/sh".into() });
    (source, store, id, terminal, cx)
}

fn input_text(terminal: &Entity<Terminal>, cx: &mut VisualTestContext) -> String { terminal.read_with(cx, |t, cx| t.input.read(cx).text().to_owned()) }

fn cwd(terminal: &Entity<Terminal>, id: CategoryId, cx: &mut VisualTestContext) -> String { terminal.read_with(cx, |t, _| t.shells[&id].session.cwd.clone()) }

/// A command is never moved to another folder: a missing or unreadable
/// folder refuses it (the line stays in the input), and a new session starts
/// in the root even when it is missing, without touching it.
#[gpui::test]
fn a_missing_or_unreadable_folder_refuses_the_command(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-gone");
    let root = temp.0.join("proj");
    std::fs::create_dir_all(root.join("web")).unwrap();
    let root = root.canonicalize().unwrap();
    let (source, store, id, terminal, cx) = daemon_terminal("proj", &root, |_| None, cx);
    let spawned = |source: &TestSource| source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::Register { .. } })).len();

    // The folder disappears under the session (a checkout, `rm -rf ../web`).
    run(&terminal, "cd web", cx);
    std::fs::remove_dir_all(root.join("web")).unwrap();
    run(&terminal, "touch marker", cx);
    let text = transcript(&terminal, id, cx);
    assert!(text.ends_with("proj/web no longer exists. Use cd to pick a folder (bare cd = project root)."), "{text}");
    assert_eq!(input_text(&terminal, cx), "touch marker", "the line stays in the input");
    assert_eq!(cwd(&terminal, id, cx), root.join("web").display().to_string(), "the session stays where it was");
    assert_eq!(spawned(&source), 0, "nothing ran");
    assert!(!root.join("marker").exists(), "not in the project root either");
    // A bare `cd` goes back to the root, where the line runs.
    run(&terminal, "cd", cx);
    run(&terminal, "touch marker", cx);
    pump(cx, "touch", |cx| terminal.read_with(cx, |t, _| !t.running() && t.shells[&id].procs.is_empty()));
    assert!(root.join("marker").exists() && spawned(&source) == 1);

    // No permission (macOS privacy settings report EPERM, chmod 000 EACCES).
    std::fs::create_dir_all(root.join("locked/inner")).unwrap();
    let mode = |m| std::fs::set_permissions(root.join("locked"), std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap();
    mode(0o000);
    run(&terminal, "cd locked/inner", cx);
    let cd_text = transcript(&terminal, id, cx);
    terminal.update(cx, |t, _| t.shells.get_mut(&id).unwrap().session.cwd = root.join("locked/inner").display().to_string());
    run(&terminal, "echo hi", cx);
    let text = transcript(&terminal, id, cx);
    // Unlocked before asserting, so the temp folder can always be removed.
    mode(0o755);
    assert!(cd_text.ends_with(&format!("cd: no permission to open {} (macOS privacy settings)", root.join("locked/inner").display())), "{cd_text}");
    assert!(text.ends_with(&format!("No permission to open {} (macOS privacy settings).", root.join("locked/inner").display())), "{text}");
    assert_eq!(input_text(&terminal, cx), "echo hi");
    assert_eq!(spawned(&source), 1);

    // A project whose root is missing: its session starts there anyway (no
    // home-folder fallback, no note), and commands are refused.
    let missing = temp.0.join("unmounted");
    source.mock.handle(Request::CreateCategory { name: "unmounted".into(), root: missing.clone() }).unwrap();
    let gone = loop {
        cx.run_until_parked();
        if let Some(id) = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "unmounted").map(|c| c.id)) {
            break id;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    cx.update(|window, cx| terminal.update(cx, |t, cx| t.show(Some((gone, String::new())), window, cx)));
    assert_eq!(cwd(&terminal, gone, cx), missing.display().to_string());
    assert_eq!(transcript(&terminal, gone, cx), "");
    run(&terminal, "echo hi", cx);
    let text = transcript(&terminal, gone, cx);
    assert_eq!(text, format!("The project folder {} is missing. Use cd to pick another folder.", missing.display()));
    run(&terminal, "cd", cx);
    assert!(transcript(&terminal, gone, cx).ends_with(&format!("cd: the project folder {} is missing", missing.display())));
    assert_eq!(cwd(&terminal, gone, cx), missing.display().to_string(), "a bare cd never goes elsewhere");
    assert_eq!(spawned(&source), 1);
}

/// A background job that does not hold the pipes: once it ends, its job is
/// dropped (a new command may reuse the pid; the old one must not linger).
#[gpui::test]
fn a_finished_background_group_is_dropped(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-bg");
    let root = temp.0.canonicalize().unwrap();
    let (_source, _store, id, terminal, cx) = daemon_terminal("bg", &root, |_| None, cx);
    run(&terminal, "sleep 30 >/dev/null 2>&1 &", cx);
    pump(cx, "background", |cx| transcript(&terminal, id, cx).contains("keep running until this session ends"));
    let pid = terminal.read_with(cx, |t, _| {
        let procs = &t.shells[&id].procs;
        assert!(procs.len() == 1 && procs[0].exit.is_some());
        procs[0].job.pid
    });
    assert!(!group_gone(pid));
    // The job ends on its own (here: killed from outside, as from the Processes widget).
    // SAFETY: the test's own background group.
    unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
    pump(cx, "dropped", |cx| terminal.read_with(cx, |t, _| t.shells[&id].procs.is_empty()));
}

/// Output and exits reach the job they belong to even when a pid comes back
/// for a later command of the same session.
#[gpui::test]
fn drains_follow_the_job_not_the_pid(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-reuse");
    let root = temp.0.canonicalize().unwrap();
    let (_source, _store, id, terminal, cx) = daemon_terminal("reuse", &root, |_| None, cx);
    run(&terminal, "sleep 30 >/dev/null 2>&1 &", cx);
    pump(cx, "background", |cx| transcript(&terminal, id, cx).contains("keep running until this session ends"));
    // A second job that ends at once, given the first job's pid as if reused.
    let spec_owner = ProcOwner::Other("terminal:reuse:test".into());
    let mut second = runner::Job::spawn(&runner::Spec { shell: Path::new("/bin/sh"), line: "echo second", cwd: &root, owner: &spec_owner }).unwrap();
    let start = Instant::now();
    while !second.group_gone() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let first = terminal.read_with(cx, |t, _| t.shells[&id].procs[0].job.pid);
    second.pid = first;
    let job = second.id;
    terminal.update(cx, |t, _| {
        t.shells.get_mut(&id).unwrap().procs.push(Proc { job: second, exit: None, _drain: Task::ready(()) });
    });
    let keep = terminal.update(cx, |t, cx| t.drain(id, job, cx));
    assert!(!keep, "the second job is done");
    terminal.read_with(cx, |t, _| {
        let procs = &t.shells[&id].procs;
        assert!(procs.len() == 1 && procs[0].job.id != job, "the second job was drained and dropped, the first kept");
    });
    assert!(transcript(&terminal, id, cx).ends_with("second"), "{}", transcript(&terminal, id, cx));
    terminal.update(cx, |t, cx| t.shutdown(cx));
    pump(cx, "first gone", |_| group_gone(first));
}

/// Removing the last project ends its session: its commands are killed and
/// its sub-zero owner released.
#[gpui::test]
fn removing_the_last_project_ends_its_session(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-last");
    let root = temp.0.canonicalize().unwrap();
    let (source, store, id, terminal, cx) = daemon_terminal("last", &root, |_| None, cx);
    run(&terminal, "sleep 30 >/dev/null 2>&1 &", cx);
    pump(cx, "background", |cx| transcript(&terminal, id, cx).contains("keep running until this session ends"));
    let pid = registered(&source).last().unwrap().0;
    let others: Vec<CategoryId> = store.read_with(cx, |s, _| s.categories.iter().map(|c| c.id).filter(|c| *c != id).collect());
    for other in others.into_iter().chain([id]) {
        store.update(cx, |s, cx| s.delete_category(other, cx)).detach();
        cx.run_until_parked();
    }
    assert!(store.read_with(cx, |s, _| s.categories.is_empty()));
    pump(cx, "killed", |_| group_gone(pid));
    let released = source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::ReleaseOwner { .. } }));
    assert_eq!(released.len(), 1, "{released:?}");
    assert!(terminal.read_with(cx, |t, _| t.shells.is_empty()));
}

fn tracked(pid: u32, owner: ProcOwner, state: ProcState) -> ProcInfo {
    use mlc_protocol::subzero::{EstimateSource, ProcKey, TrackedVia};
    ProcInfo {
        key: ProcKey { pid, start_us: 0 },
        ppid: 1,
        pgid: pid,
        owner,
        argv: vec!["sleep".into()],
        signature: "sleep".into(),
        started_ms: 0,
        lifetime: LifetimeKind::Bounded,
        estimate: EstimateSource::Unknown,
        deadline_ms: None,
        mem_bytes: 0,
        cpu_cores: 0.,
        state,
        tracked_via: TrackedVia::Registered,
    }
}

/// Sessions left by an app process that died without ending them (a crash,
/// SIGKILL) are released when the terminal starts; live ones are not.
#[gpui::test]
fn sessions_of_a_dead_app_process_are_released_at_start(cx: &mut TestAppContext) {
    assert_eq!(owner_pid("terminal:my-app:4242-3"), Some(4242));
    assert_eq!(owner_pid("terminal:a.b_c:1-1"), Some(1));
    assert_eq!(owner_pid("terminal:x:4242"), None);
    assert_eq!(owner_pid("mcp:4242-3"), None);
    let me = std::process::id();
    let other = |s: String| ProcOwner::Other(s);
    // 99_999_999 is above any pid macOS hands out: certainly not alive.
    let dead = other("terminal:old:99999999-1".into());
    let procs = vec![
        tracked(10, dead.clone(), ProcState::Running),
        tracked(11, dead.clone(), ProcState::Overdue),
        tracked(12, other(format!("terminal:mine:{me}-7")), ProcState::Running),
        // launchd: alive (another user's process answers EPERM).
        tracked(13, other("terminal:live:1-1".into()), ProcState::Running),
        tracked(14, other("terminal:ended:99999998-1".into()), ProcState::Exited { code: Some(0), signal: None }),
        tracked(15, other("mcp".into()), ProcState::Running),
        tracked(16, ProcOwner::Cli, ProcState::Running),
    ];
    assert_eq!(orphaned_owners(&procs, me, pid_alive), std::slice::from_ref(&dead));

    let temp = TempDir::new("mlc-terminal-sweep");
    let root = temp.0.canonicalize().unwrap();
    let listed = procs.clone();
    let (source, store, _id, terminal, cx) = daemon_terminal(
        "sweep",
        &root,
        move |r| matches!(r, SzRequest::ListProcs { owner: None }).then(|| SzResponse::Procs(listed.clone())),
        cx,
    );
    let releases = |source: &TestSource| source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::ReleaseOwner { .. } }));
    pump(cx, "released", |_| !releases(&source).is_empty());
    assert!(
        matches!(&releases(&source)[..], [Request::Subzero { request: SzRequest::ReleaseOwner { owner } }] if *owner == dead),
        "{:?}",
        releases(&source)
    );
    // Once per terminal: later store changes do not list again.
    let lists = |source: &TestSource| source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::ListProcs { .. } })).len();
    let listed = lists(&source);
    assert!(terminal.read_with(cx, |t, _| t.swept));
    for _ in 0..3 {
        store.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
    assert_eq!(lists(&source), listed);
    assert_eq!(releases(&source).len(), 1);
}

/// "Open in terminal" on a folder that is only in Malachite's copy says so
/// and keeps the current folder.
#[gpui::test]
fn opening_a_folder_missing_from_the_checkout_says_so(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-open");
    let root = temp.0.join("proj");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let root = root.canonicalize().unwrap();
    let (_source, _store, id, terminal, cx) = daemon_terminal("proj", &root, |_| None, cx);
    cx.update(|window, cx| terminal.update(cx, |t, cx| t.show(Some((id, "src".into())), window, cx)));
    assert_eq!(cwd(&terminal, id, cx), root.join("src").display().to_string());
    cx.update(|window, cx| terminal.update(cx, |t, cx| t.show(Some((id, "crates/new-thing".into())), window, cx)));
    assert_eq!(cwd(&terminal, id, cx), root.join("src").display().to_string(), "stays");
    let text = transcript(&terminal, id, cx);
    assert_eq!(
        text,
        format!("crates/new-thing is not in {}: only Malachite's copy of the project has it. Staying in proj/src.", root.display())
    );
    // The project itself never needs a check.
    cx.update(|window, cx| terminal.update(cx, |t, cx| t.show(Some((id, String::new())), window, cx)));
    assert_eq!(cwd(&terminal, id, cx), root.display().to_string());
}

/// The widget kind is `keep_alive`: looking at another tab of its pane does not end its running
/// command, and closing its tab does (the entity's release ends its sessions).
#[gpui::test]
fn a_hidden_terminal_tab_keeps_its_running_command_until_it_is_closed(cx: &mut TestAppContext) {
    use mlc_ui_workspace::{Dock, PlaceholderWidget};

    cx.executor().allow_parking();
    let source = TestSource::new("daemon", |r| matches!(r, Request::Subzero { .. }).then(|| Ok(Response::Subzero(SzResponse::Ok))));
    let temp = TempDir::new("mlc-terminal-hidden");
    let root = temp.0.join("scratch");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    source.mock.handle(Request::CreateCategory { name: "scratch".into(), root }).unwrap();
    let store = init_store(source.clone(), cx);
    let id = project(&store, "scratch", cx);
    cx.update(|cx| {
        register(cx);
        cx.default_global::<WidgetRegistry>().set_traits(KIND, kind_traits());
    });
    let (dock, cx) = cx.add_window_view(Dock::new);
    cx.update(|window, cx| {
        dock.update(cx, |dock, cx| dock.open_kind(KIND, json!({ "category": id.to_string() }), None, window, cx));
    });
    cx.run_until_parked();
    let (tab, terminal) = cx.update(|_, cx| {
        let dock = dock.read(cx);
        let tab = dock.find_tab_by_kind(KIND).expect("terminal tab");
        (tab, dock.find_widget_by_kind(KIND, cx).and_then(|w| w.downcast::<Terminal>()).expect("live terminal"))
    });
    terminal.update(cx, |t, _| t.mode = Mode::Process { shell: "/bin/sh".into() });
    run(&terminal, "sleep 30", cx);
    assert!(terminal.read_with(cx, |t, _| t.running()));
    let sleep = registered(&source).last().unwrap().0;
    drop(terminal);

    // Another view in the same pane hides the terminal.
    let pane = cx.update(|_, cx| dock.read(cx).locate_tab(tab).unwrap().0);
    cx.update(|window, cx| {
        dock.update(cx, |dock, cx| {
            let other = PlaceholderWidget::build("elsewhere", Value::Null, cx);
            dock.add_widget(other, Some(pane), window, cx)
        });
    });
    cx.run_until_parked();
    assert!(!cx.update(|_, cx| dock.read(cx).is_tab_visible(tab)), "the terminal is hidden");
    assert!(cx.update(|_, cx| dock.read(cx).tab(tab).unwrap().is_live()), "but alive");
    std::thread::sleep(Duration::from_millis(300));
    cx.run_until_parked();
    assert!(!group_gone(sleep), "the hidden terminal's command keeps running");
    assert!(source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::ReleaseOwner { .. } })).is_empty());

    // Closing the tab releases the widget, which ends its commands and releases the owner.
    cx.update(|window, cx| dock.update(cx, |dock, cx| dock.close_tab(tab, window, cx)));
    cx.run_until_parked();
    pump(cx, "the command is ended", |_| group_gone(sleep));
    assert_eq!(source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::ReleaseOwner { .. } })).len(), 1);
}

/// A restored terminal brings back its history, draft and folder, says that the scrollback is
/// gone, and does not touch the file system before the person submits something.
#[gpui::test]
fn a_restored_terminal_has_its_history_and_touches_nothing_until_submit(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let source = TestSource::new("daemon", |r| matches!(r, Request::Subzero { .. }).then(|| Ok(Response::Subzero(SzResponse::Ok))));
    let temp = TempDir::new("mlc-terminal-restore");
    let root = temp.0.join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    source.mock.handle(Request::CreateCategory { name: "proj".into(), root: root.clone() }).unwrap();
    let store = init_store(source.clone(), cx);
    let id = project(&store, "proj", cx);
    let gone = root.join("deleted-since");
    let saved = json!({ "v": 1, "category": id.to_string(), "sessions": [
        { "category": id.to_string(), "cwd": gone.display().to_string(), "history": ["cargo test", "ls"], "draft": "git sta" } ] });
    let (terminal, cx) = {
        let store = store.clone();
        cx.add_window_view(move |_, cx| Terminal::from_state(store, &saved, cx))
    };
    cx.run_until_parked();
    terminal.update(cx, |t, _| t.mode = Mode::Process { shell: "/bin/sh".into() });
    assert_eq!(input_text(&terminal, cx), "git sta");
    assert_eq!(transcript(&terminal, id, cx), "Restored in proj/deleted-since");
    assert_eq!(cwd(&terminal, id, cx), gone.display().to_string(), "no probe: the missing folder is accepted as saved");
    terminal.update(cx, |t, cx| t.recall(true, cx));
    assert_eq!(input_text(&terminal, cx), "ls");
    // The first submit finds the folder missing: refused, the line stays.
    terminal.update(cx, |t, cx| t.submit("echo hi", cx));
    assert!(transcript(&terminal, id, cx).ends_with("no longer exists. Use cd to pick a folder (bare cd = project root)."), "{}", transcript(&terminal, id, cx));
    assert!(registered(&source).is_empty(), "nothing ran");
    // Saved again: the folder and history survive, the draft is what is in the input.
    let now = cx.update(|_, cx| terminal.read(cx).save_state(cx));
    assert_eq!(now["sessions"][0]["history"], json!(["cargo test", "ls"]));
    assert_eq!(now["sessions"][0]["cwd"], json!(gone.display().to_string()));
}

/// Output is selected and copied; the selection stays on its lines while more come in and old ones go.
#[gpui::test]
fn output_can_be_copied(cx: &mut TestAppContext) {
    use mlc_ui_kit::select::probe::*;
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source, cx);
    let id = project(&store, "malachite", cx);
    let (terminal, cx) = open(&store, id, cx);
    let stream = |cx: &mut VisualTestContext, text: String| {
        terminal.update(cx, |t, cx| {
            t.shells.get_mut(&id).unwrap().session.stream(&text, false);
            cx.notify();
        });
        cx.run_until_parked();
    };
    stream(cx, "first line\n\n  third li".into());
    let (from, to) = (before(cx, "line"), behind(cx, "third li"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "line\n\n  third li");
    stream(cx, "ne\n".into());
    assert_eq!(copied(cx), "line\n\n  third li", "the open line goes on");
    stream(cx, (0..session::LINE_LIMIT - 4).map(|i| format!("more {i}\n")).collect());
    assert_eq!(copied(cx), "line\n\n  third li");
    stream(cx, "x\ny\nz\n".into());
    assert_eq!(copied(cx), "", "its first line is gone");
}
