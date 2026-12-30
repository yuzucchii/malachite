use std::time::{Duration, Instant};

use gpui::{TestAppContext, VisualTestContext};
use mlc_protocol::subzero::SzResponse;

use super::*;
use crate::app::explorer::tests::{TestSource, init_store, project};

#[test]
fn folders_and_owners_have_names() {
    let root = Path::new("/work/demo");
    assert_eq!(display_dir("/work/demo", root, "demo"), "demo");
    assert_eq!(display_dir("/work/demo/src/app", root, "demo"), "demo/src/app");
    assert_eq!(display_dir("/", root, "demo"), "/");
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
        // A shell waits a moment on the simulated clock, for a switch that only passes by.
        cx.executor().advance_clock(Duration::from_millis(10));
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
    // Where it is, copy and clear are in the header.
    let controls = cx.update(|_, cx| Terminal::controls(&terminal, cx));
    assert_eq!(controls.problems(), Vec::<String>::new());
    assert_eq!(controls.context.as_deref(), Some("malachite · Simulated"));
    assert!(controls.run("stop-command").is_none() && controls.run("clear-output").is_some(), "nothing runs");
    let copy = controls.run("copy-output").unwrap();
    cx.update(|window, cx| copy(window, cx));
    assert!(cx.read_from_clipboard().and_then(|c| c.text()).is_some_and(|t| t.contains("README.md")));
    assert_eq!(cx.update(|_, cx| Terminal::controls(&terminal, cx)).actions[0].label, "Copied");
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

fn gone(pid: u32) -> bool {
    // A zombie of this process is gone too: its parent collects it when it gets to it.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rsplit(')').next().is_some_and(|rest| rest.trim_start().starts_with('Z')),
        Err(_) => !pid_alive(pid),
    }
}

/// The shells registered with sub-zero so far: pid and owner.
fn registered(source: &TestSource) -> Vec<(u32, ProcOwner)> {
    source
        .requests(|r| matches!(r, Request::Subzero { request: SzRequest::Register { .. } }))
        .into_iter()
        .map(|r| match r {
            Request::Subzero { request: SzRequest::Register { pid, owner, lifetime: LifetimeKind::Unbounded, deadline_ms: None, .. } } => (pid, owner),
            other => panic!("unexpected registration {other:?}"),
        })
        .collect()
}

fn released(source: &TestSource) -> Vec<ProcOwner> {
    source
        .requests(|r| matches!(r, Request::Subzero { request: SzRequest::ReleaseOwner { .. } }))
        .into_iter()
        .map(|r| match r {
            Request::Subzero { request: SzRequest::ReleaseOwner { owner } } => owner,
            _ => unreachable!(),
        })
        .collect()
}

/// Everything on the screen and above it.
fn screen_text(terminal: &Entity<Terminal>, id: CategoryId, cx: &mut VisualTestContext) -> String {
    terminal.read_with(cx, |t, _| t.shells.get(&id).and_then(|s| s.live.as_ref()).map(|live| live.text()).unwrap_or_default())
}

fn shell_is_up(terminal: &Entity<Terminal>, id: CategoryId, cx: &mut VisualTestContext) {
    pump(cx, "a shell", |cx| {
        assert_eq!(ended(terminal, id, cx), None);
        terminal.read_with(cx, |t, _| t.shells.get(&id).is_some_and(|s| s.live.is_some()))
    });
}

/// Type a line as a person does: the text through the input handler, Enter as a key.
fn enter(line: &str, cx: &mut VisualTestContext) {
    cx.simulate_input(line);
    cx.simulate_keystrokes("enter");
}

fn wait_for(terminal: &Entity<Terminal>, id: CategoryId, text: &str, cx: &mut VisualTestContext) {
    let start = Instant::now();
    while !screen_text(terminal, id, cx).contains(text) {
        assert!(start.elapsed() < Duration::from_secs(10), "no {text:?} in:\n{}", screen_text(terminal, id, cx));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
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
    assert!(terminal.read_with(cx, |t, _| matches!(&t.mode, Mode::Process { shell } if shell == Path::new("/bin/sh"))));
    (source, store, id, terminal, cx)
}

fn cwd(terminal: &Entity<Terminal>, id: CategoryId, cx: &mut VisualTestContext) -> String { terminal.read_with(cx, |t, _| t.shells[&id].folder()) }

fn ended(terminal: &Entity<Terminal>, id: CategoryId, cx: &mut VisualTestContext) -> Option<String> {
    terminal.read_with(cx, |t, _| t.shells.get(&id).and_then(|s| s.ended.clone()))
}

/// Keys go to a real shell on a real terminal, what it prints is on the screen, and it is sub-zero's while it lives.
#[gpui::test]
fn the_daemon_mode_is_a_real_terminal(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-live");
    let root = temp.0.join("scratch");
    std::fs::create_dir_all(root.join("sub dir")).unwrap();
    let root = root.canonicalize().unwrap();
    let (source, _store, id, terminal, cx) = daemon_terminal("scratch", &root, |_| None, cx);
    shell_is_up(&terminal, id, cx);
    assert_eq!(cwd(&terminal, id, cx), root.display().to_string(), "it starts in the project's folder");
    let shells = registered(&source);
    let [(pid, owner)] = &shells[..] else { panic!("{shells:?}") };
    assert!(matches!(owner, ProcOwner::Other(o) if o.starts_with("terminal:scratch:")), "{owner}");

    enter("test -t 0 && test -t 1 && echo yes-$((40+2)) $TERM", cx);
    wait_for(&terminal, id, "yes-42 xterm-256color", cx);
    // As wide as the panel, and told so when that changes.
    let columns = terminal.read_with(cx, |t, _| t.shells[&id].live.as_ref().unwrap().size().columns);
    enter("echo w=$(stty size | cut -d' ' -f2)", cx);
    wait_for(&terminal, id, &format!("w={columns}"), cx);
    cx.simulate_resize(gpui::size(px(420.), px(300.)));
    cx.run_until_parked();
    let narrow = terminal.read_with(cx, |t, _| t.shells[&id].live.as_ref().unwrap().size().columns);
    assert!(narrow < columns && narrow > 20, "{narrow} of {columns}");
    enter("echo n=$(stty size | cut -d' ' -f2)", cx);
    wait_for(&terminal, id, &format!("n={narrow}"), cx);

    // Ctrl+C is the shell's: it ends what runs, not the shell.
    // The program says that it runs: until it has the terminal, Ctrl+C would only reach the shell, which then waits for it.
    enter("sh -c 'echo up-$((40+2)); exec sleep 60'; echo not-this", cx);
    wait_for(&terminal, id, "up-42", cx);
    enter("echo typed-ahead", cx);
    cx.simulate_keystrokes("ctrl-c");
    enter("echo aft''er", cx);
    wait_for(&terminal, id, "after", cx);

    // "Open in terminal" types a cd, also for a name with a space.
    cx.update(|window, cx| terminal.update(cx, |t, cx| t.show(Some((id, "sub dir".into())), window, cx)));
    let sub = root.join("sub dir").display().to_string();
    pump(cx, "cd", |cx| cwd(&terminal, id, cx) == sub);

    // The shell ends: said, released, and Enter starts another one where it was.
    enter("exit 3", cx);
    pump(cx, "the end", |cx| ended(&terminal, id, cx).is_some());
    assert_eq!(ended(&terminal, id, cx).unwrap(), "The shell ended with code 3.");
    pump(cx, "release", |_| released(&source) == [owner.clone()]);
    pump(cx, "gone", |_| gone(*pid));
    cx.simulate_keystrokes("enter");
    pump(cx, "another shell", |cx| ended(&terminal, id, cx).is_none() && registered(&source).len() == 2);
    assert_eq!(cwd(&terminal, id, cx), sub);

    // Quitting ends it.
    let last = registered(&source)[1].0;
    terminal.update(cx, |t, cx| t.shutdown(cx));
    pump(cx, "quit", |_| gone(last) && released(&source).len() == 2);
}

/// Colours, a selection with the mouse, and the clipboard: Ctrl+C copies what is selected, Ctrl+V types what was copied.
#[gpui::test]
fn output_is_selected_copied_and_pasted(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-copy");
    let root = temp.0.canonicalize().unwrap();
    let (_source, _store, id, terminal, cx) = daemon_terminal("copy", &root, |_| None, cx);
    shell_is_up(&terminal, id, cx);
    enter("PS1='> '; clear; printf '\\033[31mred\\033[0m plain\\n'", cx);
    wait_for(&terminal, id, "red plain\n>", cx);
    cx.run_until_parked();
    let view = terminal.read_with(cx, |t, _| t.view.unwrap());
    let text = screen_text(&terminal, id, cx);
    let row = text.lines().position(|l| l.starts_with("red plain")).unwrap() as f32;
    let at = |column: f32| view.bounds.origin + gpui::point(view.cell.width * column, view.cell.height * (row + 0.5));
    cx.simulate_mouse_down(at(4.2), gpui::MouseButton::Left, Default::default());
    cx.simulate_mouse_move(at(8.9), gpui::MouseButton::Left, Default::default());
    cx.simulate_mouse_up(at(8.9), gpui::MouseButton::Left, Default::default());
    cx.simulate_keystrokes("ctrl-c");
    let copied = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied.as_deref(), Some("plain"));
    cx.simulate_input("echo x");
    cx.simulate_keystrokes("ctrl-v enter");
    wait_for(&terminal, id, "xplain", cx);
    // Nothing selected and nothing runs: Ctrl+C is a new prompt, and the clipboard stays.
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("plain"));
}

/// The screen follows what is printed. Scrolled up it stays, says so, and one click or a key goes back to the end.
#[gpui::test]
fn the_screen_follows_the_output_until_it_is_scrolled_up(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-follow");
    let root = temp.0.canonicalize().unwrap();
    let (_source, _store, id, terminal, cx) = daemon_terminal("follow", &root, |_| None, cx);
    shell_is_up(&terminal, id, cx);
    let back = |cx: &mut VisualTestContext| terminal.read_with(cx, |t, _| t.scrolled_back());
    let up = |cx: &mut VisualTestContext| {
        let position = terminal.read_with(cx, |t, _| t.view.unwrap().bounds.center());
        cx.simulate_event(gpui::ScrollEvent { position, delta: gpui::ScrollDelta::Lines(gpui::point(0., 5.)), ..Default::default() });
        cx.run_until_parked();
    };
    enter("i=0; while [ $i -lt 200 ]; do i=$((i+1)); echo row-$i; done", cx);
    wait_for(&terminal, id, "row-200", cx);
    assert!(!back(cx) && cx.debug_bounds("terminal-end").is_none());
    up(cx);
    assert!(back(cx));
    let button = cx.debug_bounds("terminal-end").expect("a way back to the end");
    cx.simulate_click(button.center(), Default::default());
    cx.run_until_parked();
    assert!(!back(cx) && cx.debug_bounds("terminal-end").is_none());
    up(cx);
    cx.simulate_input("e");
    cx.run_until_parked();
    assert!(!back(cx), "typing shows what is typed");
}

/// A shell never starts somewhere else than its project: a missing or closed folder is said.
#[gpui::test]
fn a_missing_or_closed_folder_is_said(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-gone");
    let missing = temp.0.canonicalize().unwrap().join("unmounted");
    let (source, _store, id, terminal, cx) = daemon_terminal("unmounted", &missing, |_| None, cx);
    pump(cx, "said", |cx| ended(&terminal, id, cx).is_some());
    assert_eq!(ended(&terminal, id, cx).unwrap(), format!("The folder {} is missing.", missing.display()));
    assert!(registered(&source).is_empty());
    // It is there now, but closed.
    std::fs::create_dir_all(missing.join("inner")).unwrap();
    let mode = |m| std::fs::set_permissions(&missing, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap();
    mode(0o000);
    let closed = live::cannot_open(&missing.join("inner"));
    mode(0o755);
    assert!(closed.unwrap().starts_with("No permission to open "));
    cx.simulate_keystrokes("enter");
    shell_is_up(&terminal, id, cx);
    assert_eq!(cwd(&terminal, id, cx), missing.display().to_string());
}

/// Looking at a project does not leave a shell behind; one that was used goes on.
#[gpui::test]
fn only_a_used_shell_outlives_a_change_of_project(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-switch");
    let root = temp.0.canonicalize().unwrap();
    for name in ["one", "two"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    let (source, store, one, terminal, cx) = daemon_terminal("one", &root.join("one"), |_| None, cx);
    source.mock.handle(Request::CreateCategory { name: "two".into(), root: root.join("two") }).unwrap();
    pump(cx, "two", |cx| store.read_with(cx, |s, _| s.categories.iter().any(|c| c.name == "two")));
    let two = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "two").unwrap().id);
    let show = |id: CategoryId, cx: &mut VisualTestContext| {
        cx.update(|window, cx| terminal.update(cx, |t, cx| t.show(Some((id, String::new())), window, cx)));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        shell_is_up(&terminal, id, cx);
    };
    shell_is_up(&terminal, one, cx);
    enter("X=kept", cx);
    show(two, cx);
    let unused = registered(&source)[1].0;
    show(one, cx);
    pump(cx, "the unused one is gone", |_| gone(unused));
    assert!(!gone(registered(&source)[0].0));
    enter("echo it-$X", cx);
    wait_for(&terminal, one, "it-kept", cx);
}

/// Removing the last project ends its shell and what runs in it.
#[gpui::test]
fn removing_the_last_project_ends_its_session(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-last");
    let root = temp.0.canonicalize().unwrap();
    let (source, store, id, terminal, cx) = daemon_terminal("last", &root, |_| None, cx);
    shell_is_up(&terminal, id, cx);
    let pid = registered(&source)[0].0;
    let others: Vec<CategoryId> = store.read_with(cx, |s, _| s.categories.iter().map(|c| c.id).filter(|c| *c != id).collect());
    for other in others.into_iter().chain([id]) {
        store.update(cx, |s, cx| s.delete_category(other, cx)).detach();
        cx.run_until_parked();
    }
    assert!(store.read_with(cx, |s, _| s.categories.is_empty()));
    // While the others went it may have been left and shown again, with another shell.
    let shells = registered(&source);
    pump(cx, "ended", |_| gone(pid) && shells.iter().all(|s| gone(s.0)));
    assert_eq!(released(&source), shells.into_iter().map(|s| s.1).collect::<Vec<_>>());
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

/// "Open in terminal" on a folder that is only in Malachite's copy says so, and nothing is typed into a running program.
#[gpui::test]
fn opening_a_folder_that_is_not_there_or_while_busy_says_so(cx: &mut TestAppContext) {
    let temp = TempDir::new("mlc-terminal-open");
    let root = temp.0.join("proj");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let root = root.canonicalize().unwrap();
    let (_source, _store, id, terminal, cx) = daemon_terminal("proj", &root, |_| None, cx);
    shell_is_up(&terminal, id, cx);
    let notice = |folder: &str, cx: &mut VisualTestContext| {
        cx.update(|window, cx| terminal.update(cx, |t, cx| t.show(Some((id, folder.into())), window, cx)));
        terminal.read_with(cx, |t, _| t.shells[&id].notice.clone())
    };
    let text = notice("crates/new-thing", cx).unwrap();
    assert_eq!(text, format!("crates/new-thing is not in {}: only Malachite's copy of the project has it.", root.display()));
    assert_eq!(cwd(&terminal, id, cx), root.display().to_string(), "stays");
    // A full-screen program.
    enter("printf '\\033[?1049h'; cat", cx);
    pump(cx, "busy", |cx| terminal.read_with(cx, |t, _| t.shells[&id].busy()));
    assert_eq!(notice("src", cx).as_deref(), Some("A program is running here. Open another terminal for src."));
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
    shell_is_up(&terminal, id, cx);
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
    assert!(!gone(sleep), "the hidden terminal's command keeps running");
    assert!(source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::ReleaseOwner { .. } })).is_empty());

    // Closing the tab releases the widget, which ends its commands and releases the owner.
    cx.update(|window, cx| dock.update(cx, |dock, cx| dock.close_tab(tab, window, cx)));
    cx.run_until_parked();
    pump(cx, "the command is ended", |_| gone(sleep));
    assert_eq!(source.requests(|r| matches!(r, Request::Subzero { request: SzRequest::ReleaseOwner { .. } })).len(), 1);
}

/// A restored terminal starts in the folder it was in, or in the project's when that one is gone.
#[gpui::test]
fn a_restored_terminal_is_where_it_was(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let source = TestSource::new("daemon", |r| matches!(r, Request::Subzero { .. }).then(|| Ok(Response::Subzero(SzResponse::Ok))));
    let temp = TempDir::new("mlc-terminal-restore");
    let root = temp.0.join("proj");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let root = root.canonicalize().unwrap();
    source.mock.handle(Request::CreateCategory { name: "proj".into(), root: root.clone() }).unwrap();
    let store = init_store(source.clone(), cx);
    let id = project(&store, "proj", cx);
    for (saved, folder) in [(root.join("src"), root.join("src")), (root.join("deleted-since"), root.clone())] {
        let state = json!({ "v": 1, "category": id.to_string(), "sessions": [{ "category": id.to_string(), "cwd": saved.display().to_string() }] });
        let store = store.clone();
        let (terminal, cx) = cx.add_window_view(move |_, cx| Terminal::from_state(store, &state, cx));
        shell_is_up(&terminal, id, cx);
        assert_eq!(cwd(&terminal, id, cx), folder.display().to_string());
        let now = cx.update(|_, cx| terminal.read(cx).save_state(cx));
        assert_eq!(now["sessions"][0]["cwd"], json!(folder.display().to_string()));
    }
}

/// What our Bash says in its title is where it is; other programs only set a title.
#[test]
fn titles_say_where_the_shell_is() {
    let mut shell = Shell::default();
    shell.titled("malachite:run");
    assert!(shell.running());
    shell.titled("vim  README.md\u{7}");
    assert_eq!(shell.title.as_deref(), Some("vim  README.md"));
    shell.titled("malachite:cwd:/d/projects/x y");
    assert!(!shell.running() && shell.title.is_none());
    assert_eq!(shell.session.cwd, r"D:\projects\x y");
    shell.titled("malachite:cwd://server/share");
    assert_eq!(shell.session.cwd, r"D:\projects\x y", "never a folder on the network");
}

/// Output is selected and copied; the selection stays on its lines while more come in and old ones go.
#[gpui::test]
fn output_can_be_copied(cx: &mut TestAppContext) {
    use mlc_ui_kit::select::probe::*;
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source, cx);
    let id = project(&store, "malachite", cx);
    let (terminal, cx) = open(&store, id, cx);
    let print = |cx: &mut VisualTestContext, text: String| {
        terminal.update(cx, |t, cx| {
            t.shells.get_mut(&id).unwrap().session.push(session::Kind::Out, &text);
            cx.notify();
        });
        cx.run_until_parked();
    };
    print(cx, "first line\n\n  third line".into());
    let (from, to) = (before(cx, "line"), behind(cx, "third li"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "line\n\n  third li");
    print(cx, (3..session::LINE_LIMIT).map(|i| format!("more {i}")).collect::<Vec<_>>().join("\n"));
    assert_eq!(copied(cx), "line\n\n  third li");
    print(cx, "x\ny".into());
    assert_eq!(copied(cx), "", "its first line is gone");
}
