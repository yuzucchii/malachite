//! `mlc merge` against a real daemon: from scripts, and by keys through a pseudo terminal.
//!
//! Everything lives in a temp dir (`MLC_HOME`, `HOME`), sub-zero is a fake that says hello, and the daemon runs in this
//! process, without sandbox and network. Each `mlc` is killed when its test is over.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(60);

struct Fixture {
    d: DaemonHandle,
    c: Client,
    cat: CategoryId,
    /// Last, so that it goes last: the daemon writes until it is gone.
    dir: tempfile::TempDir,
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn fake_subzero(sock: PathBuf) {
    use mlc_protocol::subzero::*;
    let listener = tokio::net::UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut rd, mut wr) = s.into_split();
                while let Ok(Some(f)) = wire::read_frame::<_, SzClientFrame>(&mut rd).await {
                    let result = match f.request {
                        SzRequest::Hello { .. } => Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fake".into(), build: None }),
                        _ => Ok(SzResponse::Ok),
                    };
                    if wire::write_frame(&mut wr, &SzServerFrame::Response { id: f.id, result }).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
}

impl Fixture {
    async fn new(files: &[(&str, &[u8])]) -> Fixture {
        static HOME: OnceLock<()> = OnceLock::new();
        HOME.get_or_init(|| {
            let home = tempfile::Builder::new().prefix("mlcmerge-home").tempdir().unwrap().keep();
            // SAFETY: set once, before the first daemon starts; nothing here reads another value.
            unsafe { std::env::set_var("MLC_HOME", home) };
        });
        let dir = tempfile::Builder::new().prefix("mlcmerge").tempdir().unwrap();
        let root = dir.path().join("proj");
        write_all(&root, files);
        fake_subzero(dir.path().join("sz.sock"));
        let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.path().join("no-claude-here"));
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "merge-test").await.unwrap();
        let cat = category(&c, "my game", root).await;
        Fixture { d, c, cat, dir }
    }

    async fn call(&self, req: Request) -> Response { self.c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

    async fn agent(&self, name: &str) -> AgentInfo { self.agent_in(self.cat, name).await }

    async fn agent_in(&self, category: CategoryId, name: &str) -> AgentInfo {
        let spec = AgentSpec {
            name: name.into(),
            provider: "custom:mock".parse().unwrap(),
            model: String::new(),
            system_prompt: None,
            permission_mode: PermissionMode::FullAuto,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        match self.call(Request::SpawnAgent { category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await {
            Response::Agent(a) => a,
            other => panic!("{other:?}"),
        }
    }

    async fn tool(&self, a: &AgentInfo, name: &str, input: Value) -> String {
        match self.call(Request::InvokeTool { agent: a.id, name: name.into(), input }).await {
            Response::ToolOutput(o) if !o.is_error => o.output,
            other => panic!("{name}: {other:?}"),
        }
    }

    /// Write files in the agent's working copy, delete `gone`, and commit.
    async fn work(&self, a: &AgentInfo, files: &[(&str, &[u8])], gone: &[&str], message: &str) {
        write_all(&a.workdir, files);
        for p in gone {
            self.tool(a, "delete_file", json!({ "path": p })).await;
        }
        self.tool(a, "commit", json!({ "message": message })).await;
    }

    /// The same, and the work is on main.
    async fn on_main(&self, a: &AgentInfo, files: &[(&str, &[u8])], gone: &[&str], message: &str) {
        self.work(a, files, gone, message).await;
        let r = self.call(Request::Merge { category: self.cat, branch: a.branch.clone(), into: None }).await;
        assert!(matches!(r, Response::Merged { merge: None, .. }), "{r:?}");
    }

    /// What main holds, through a fresh agent's working copy.
    async fn main(&self) -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        self.agent(&format!("eye{}", N.fetch_add(1, std::sync::atomic::Ordering::SeqCst))).await.workdir
    }

    async fn waiting(&self) -> Vec<PendingMerge> {
        match self.call(Request::PendingMerges { category: self.cat }).await {
            Response::PendingMerges(m) => m,
            other => panic!("{other:?}"),
        }
    }

    /// `mlc`, somewhere outside of the project.
    fn command(&self, args: &[&str]) -> Command {
        let home = self.dir.path();
        let mut c = Command::new(env!("CARGO_BIN_EXE_mlc"));
        c.current_dir(home)
            .env("MLC_HOME", home)
            .env("HOME", home)
            .env("TERM", "xterm-256color")
            .env("MLC_SUBZERO", "inproc")
            .env("MLC_SUBZERO_SOCKET", home.join("sz.sock"));
        for v in ["MLC_SOCKET", "NO_COLOR", "CLICOLOR_FORCE", "VISUAL", "EDITOR"] {
            c.env_remove(v);
        }
        c.arg("--socket").arg(self.d.socket_path()).arg("--no-autostart").args(args);
        c
    }

    async fn mlc(&self, args: &[&str]) -> Out {
        let mut c = tokio::process::Command::from(self.command(args));
        let o = c.stdin(Stdio::null()).kill_on_drop(true).output();
        let o = tokio::time::timeout(WAIT, o).await.expect("mlc ends").unwrap();
        Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8(o.stdout).unwrap(), stderr: String::from_utf8(o.stderr).unwrap() }
    }

    async fn ok(&self, args: &[&str]) -> String {
        let o = self.mlc(args).await;
        assert_eq!(o.code, 0, "{args:?}: {}{}", o.stdout, o.stderr);
        o.stdout
    }

    /// The output of a command that ends with `code`.
    async fn ok_code(&self, code: i32, args: &[&str]) -> String {
        let o = self.mlc(args).await;
        assert_eq!(o.code, code, "{args:?}: {}{}", o.stdout, o.stderr);
        o.stdout
    }

    /// An editor that says it is open (`open`) and waits for `go`; then the file is `text`. For `EDITOR`.
    fn slow_editor(&self, text: &str) -> PathBuf {
        let p = self.dir.path().join("slow");
        std::fs::write(self.dir.path().join("typed"), text).unwrap();
        std::fs::write(&p, "#!/bin/sh\ntouch \"$HOME/open\"\nwhile [ ! -e \"$HOME/go\" ]; do sleep 0.02; done\nrm \"$HOME/go\" \"$HOME/open\"\ncp \"$HOME/typed\" \"$1\"\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    async fn editor_is_open(&self) {
        let end = Instant::now() + WAIT;
        while !self.dir.path().join("open").exists() {
            assert!(Instant::now() < end, "the editor never opened");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    fn editor_saves(&self) { std::fs::write(self.dir.path().join("go"), "").unwrap(); }

    async fn json(&self, args: &[&str]) -> (i32, Value) {
        let o = self.mlc(&[&["--json"], args].concat()).await;
        (o.code, serde_json::from_str(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}{}", o.stdout, o.stderr)))
    }
}

async fn category(c: &Client, name: &str, root: PathBuf) -> CategoryId {
    match c.call(Request::CreateCategory { name: name.into(), root }).await.unwrap() {
        Response::Category(k) => k.id,
        other => panic!("{other:?}"),
    }
}

fn write_all(dir: &Path, files: &[(&str, &[u8])]) {
    for (p, bytes) in files {
        std::fs::create_dir_all(dir.join(p).parent().unwrap()).unwrap();
        std::fs::write(dir.join(p), bytes).unwrap();
    }
}

fn read(dir: &Path, path: &str) -> String { std::fs::read_to_string(dir.join(path)).unwrap() }

/// `mlc` on a terminal of its own. Its settings are read at the outer end: the inner one is gone with `mlc`.
struct Terminal {
    child: Child,
    master: File,
    got: Arc<Mutex<Vec<u8>>>,
    before: libc::termios,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn settings(f: &File) -> libc::termios {
    // SAFETY: tcgetattr fills `t`, which we own.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(f.as_raw_fd(), &mut t), 0);
        t
    }
}

impl Terminal {
    fn start(mut c: Command, cols: u16, rows: u16) -> Terminal {
        let (mut m, mut s) = (-1, -1);
        let mut size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: openpty fills two descriptors, which become ours.
        let (master, slave) = unsafe {
            assert_eq!(libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), &mut size), 0);
            (File::from(OwnedFd::from_raw_fd(m)), File::from(OwnedFd::from_raw_fd(s)))
        };
        // SAFETY: only marks our own descriptors to be closed in the child.
        unsafe {
            libc::fcntl(m, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(s, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        let end = || Stdio::from(slave.try_clone().unwrap());
        c.stdin(end()).stdout(end()).stderr(end());
        // SAFETY: setsid and ioctl are async-signal-safe.
        unsafe {
            c.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let before = settings(&master);
        let child = c.spawn().unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        let (mut rd, sink) = (master.try_clone().unwrap(), got.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = rd.read(&mut buf) {
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Terminal { child, master, got, before }
    }

    fn raw(&self) -> String { String::from_utf8_lossy(&self.got.lock().unwrap()).into_owned() }

    /// The last whole screen drawn.
    fn screen(&self) -> String {
        let raw = self.raw();
        let Some(end) = raw.rfind("\x1b[?2026l") else { return String::new() };
        let start = raw[..end].rfind("\x1b[?2026h").unwrap();
        plain(&raw[start..end])
    }

    /// Wait until `seen` gives something on `text`.
    async fn wait(&self, what: &str, text: impl Fn(&Terminal) -> String) -> String {
        let end = Instant::now() + WAIT;
        loop {
            let t = text(self);
            if t.contains(what) {
                return t;
            }
            assert!(Instant::now() < end, "never saw {what:?} in:\n{t}\n--- all:\n{}", self.raw());
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    /// Wait until the screen shows `what`.
    async fn see(&self, what: &str) -> String { self.wait(what, Terminal::screen).await }

    /// Wait until `what` was written outside of the screen.
    async fn said(&self, what: &str) -> String { self.wait(what, |t| plain(&t.raw())).await }

    fn press(&mut self, keys: &str) { self.master.write_all(keys.as_bytes()).unwrap(); }

    fn resize(&self, cols: u16, rows: u16) {
        let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: ioctl reads `size`.
        assert_eq!(unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) }, 0);
    }

    /// Wait for the end; the terminal is as it was. The exit code and what stands after the last screen.
    async fn end(&mut self) -> (i32, String) {
        let end = Instant::now() + WAIT;
        let status = loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                break s;
            }
            assert!(Instant::now() < end, "mlc does not end:\n{}", self.raw());
            tokio::time::sleep(Duration::from_millis(15)).await;
        };
        // What was written last may still be on its way.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = settings(&self.master);
        assert_eq!((now.c_lflag, now.c_iflag, now.c_oflag), (self.before.c_lflag, self.before.c_iflag, self.before.c_oflag), "the terminal's settings are back");
        let raw = self.raw();
        assert_eq!(raw.matches("\x1b[?1049h").count(), raw.matches("\x1b[?1049l").count(), "the person's screen is back");
        assert_eq!(raw.matches("\x1b[?25l").count(), raw.matches("\x1b[?25h").count(), "the cursor is back");
        (status.code().unwrap_or(-1), plain(raw.rsplit("\x1b[?1049l").next().unwrap()))
    }
}

/// Without colours and cursor moves.
fn plain(s: &str) -> String {
    let (mut out, mut it) = (String::new(), s.chars());
    while let Some(c) = it.next() {
        match c {
            '\x1b' => {
                it.next();
                for c in it.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

const POEM: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";

fn poem(second: &str, ninth: &str) -> String { POEM.replace("two\n", second).replace("nine\n", ninth) }

/// Ann's branch and main both changed `src/code.txt` in two places, `logo.png` and `old.txt` (which main deleted).
/// Only Ann added `new.txt`.
async fn both_changed() -> (Fixture, AgentInfo) {
    let f = Fixture::new(&[("src/code.txt", POEM.as_bytes()), ("logo.png", b"\x89PNG\0base"), ("old.txt", b"old\n"), ("calm.txt", b"calm\n")]).await;
    let (ann, bob) = (f.agent("Ann").await, f.agent("Bob").await);
    f.on_main(&bob, &[("src/code.txt", poem("TWO of Bob\n", "NINE of Bob\n").as_bytes()), ("logo.png", b"\x89PNG\0bob")], &["old.txt"], "Bob's round").await;
    f.work(&ann, &[("src/code.txt", poem("two of Ann\n", "nine of Ann\n").as_bytes()), ("logo.png", b"\x89PNG\0ann!"), ("old.txt", b"old, by Ann\n"), ("new.txt", b"new\n")], &[], "Ann's round").await;
    (f, ann)
}

// ───────────────────────────── without a terminal ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_list_says_what_can_be_merged_and_how_it_would_go() {
    let (f, ann) = both_changed().await;
    let cleo = f.agent("Cleo").await;
    f.work(&cleo, &[("calm.txt", b"calmer\n")], &[], "Calm it down").await;
    let out = f.ok(&["merge"]).await;
    let line = |of: &str| out.lines().find(|l| l.contains(of)).unwrap_or_else(|| panic!("{of} in\n{out}")).to_string();
    assert!(out.starts_with("Work that is not on main (my game)\n"), "{out}");
    let l = line(&ann.branch);
    assert!(l.contains("Ann") && l.contains("4 files") && l.contains("4 conflicts") && l.contains("Ann's round"), "{l}");
    let l = line(&cleo.branch);
    assert!(l.contains("1 file ") && l.contains("clean") && l.contains("Calm it down"), "{l}");
    assert!(!out.contains("agent/bob"), "everything of Bob is on main: {out}");
    assert!(out.contains("Merge one: mlc merge agent/") && !out.contains('\x1b'), "{out}");
    let (code, v) = f.json(&["merge"]).await;
    assert_eq!((code, v["into"].as_str(), v["branches"].as_array().unwrap().len()), (0, Some("main"), 2));
    // Looking changes nothing.
    assert!(f.waiting().await.is_empty());

    // Clean: done, with what changed and the way back.
    let out = f.ok(&["merge", "@cleo"]).await;
    assert!(out.starts_with(&format!("Merged {} into main: 1 file changed.\n  calm.txt\n", cleo.branch)), "{out}");
    let undo = out.lines().find_map(|l| l.strip_prefix("Undo: mlc ")).unwrap_or_else(|| panic!("{out}"));
    assert_eq!(read(&f.main().await, "calm.txt"), "calmer\n");
    assert_eq!(read(&f.dir.path().join("proj"), "calm.txt"), "calm\n", "the project folder is left alone, as the text says");
    assert!(out.contains("Your project folder is as it was."), "{out}");
    let args: Vec<String> = undo.replace("'my game'", "my_game").split(' ').map(|a| a.replace('_', " ")).collect();
    f.ok(&args.iter().map(String::as_str).collect::<Vec<_>>()).await;
    assert_eq!(read(&f.main().await, "calm.txt"), "calm\n");

    // Undone it is not on main, though merging it again would do nothing: what brings it back is said, and works.
    let o = f.mlc(&args.iter().map(String::as_str).collect::<Vec<_>>()).await;
    assert!(o.code == 1 && o.stderr.contains("is undone on main already") && !o.stderr.contains("Conflict"), "{}", o.stderr);
    let out = f.ok(&["merge", &cleo.branch]).await;
    assert!(out.contains("undone there") && !out.contains("already has everything"), "{out}");
    let back = out.lines().find_map(|l| l.strip_prefix("Bring it back: mlc ")).expect("the command").to_string();
    let (code, v) = f.json(&["merge", &cleo.branch]).await;
    assert_eq!((code, v["up_to_date"].as_bool(), v["bring_back"].as_str()), (0, Some(false), Some(format!("mlc {back}").as_str())), "{v}");
    let back: Vec<String> = back.replace("'my game'", "my_game").split(' ').map(|a| a.replace('_', " ")).collect();
    let out = f.ok(&back.iter().map(String::as_str).collect::<Vec<_>>()).await;
    assert!(out.contains("bring back \"") && out.contains("Bring it back: mlc vcs undo"), "{out}");
    assert_eq!(read(&f.main().await, "calm.txt"), "calmer\n");
    let (code, v) = f.json(&["merge", &cleo.branch]).await;
    assert_eq!((code, v["up_to_date"].as_bool()), (0, Some(true)), "{v}");
    let o = f.mlc(&["merge", "nobody"]).await;
    assert!(o.code == 1 && o.stderr.contains("no branch or agent `nobody`"), "{}", o.stderr);
    f.d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_script_decides_every_file_and_finishes() {
    let (f, ann) = both_changed().await;
    let o = f.mlc(&["merge", "@ann"]).await;
    assert_eq!(o.code, 2, "files wait: {}{}", o.stdout, o.stderr);
    for part in ["3 files conflict in merging", "main has not changed", "  src/code.txt  both changed it", "  old.txt  deleted or moved on main, changed on", "--current|--incoming|--both <path>", "--agent", "--abort"] {
        assert!(o.stdout.contains(part), "{part} in {}", o.stdout);
    }
    // One wrong path and nothing is decided.
    let o = f.mlc(&["merge", "@ann", "--current", "logo.png", "--incoming", "nope.txt"]).await;
    assert!(o.code == 1 && o.stderr.contains("nope.txt is not in conflict") && o.stderr.contains("src/code.txt"), "{}", o.stderr);
    let o = f.mlc(&["merge", "@ann", "--current", "logo.png", "--incoming", "logo.png"]).await;
    assert!(o.code == 1 && o.stderr.contains("named twice"), "{}", o.stderr);
    assert!(f.waiting().await[0].files.iter().all(|f| !f.is_decided()));

    let (code, v) = f.json(&["merge", "@ann", "--both", "src/code.txt", "--continue"]).await;
    assert_eq!((code, v["merged"].as_bool(), v["waiting"]["files"].as_array().unwrap().len()), (2, Some(false), 3), "{v}");
    let mine = f.dir.path().join("mine.png");
    std::fs::write(&mine, b"\x89PNG\0by hand \xff\xfe").unwrap();
    let (code, v) = f.json(&["merge", "@ann", "--resolve-with", "mine.png", "logo.png", "--incoming", "old.txt", "--continue"]).await;
    assert_eq!((code, v["merged"].as_bool(), v["from"].as_str()), (0, Some(true), Some(ann.branch.as_str())), "{v}");
    assert!(v["undo"].as_str().unwrap().starts_with("mlc vcs undo 'my game' --change "), "{v}");
    let main = f.main().await;
    assert_eq!(read(&main, "src/code.txt"), poem_both());
    assert_eq!(std::fs::read(main.join("logo.png")).unwrap(), std::fs::read(&mine).unwrap());
    assert_eq!((read(&main, "old.txt"), read(&main, "new.txt")), ("old, by Ann\n".into(), "new\n".into()));
    let o = f.mlc(&["merge", "@ann", "--continue"]).await;
    assert!(o.code == 1 && o.stderr.contains(&format!("no merge of `@ann` is waiting for a decision: main has everything from {}", ann.branch)), "{}", o.stderr);
    f.d.shutdown().await;
}

fn poem_both() -> String { poem("TWO of Bob\ntwo of Ann\n", "NINE of Bob\nnine of Ann\n") }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn giving_up_and_handing_over() {
    let (f, ann) = both_changed().await;
    let o = f.mlc(&["merge", "@ann", "--abort"]).await;
    assert!(o.code == 1 && o.stderr.contains("is waiting"), "--abort starts nothing: {}", o.stderr);
    assert_eq!(f.mlc(&["merge", "@ann"]).await.code, 2);
    // The old commands show the same merge.
    assert!(f.ok(&["vcs", "conflicts", "my game"]).await.contains("src/code.txt"));
    let out = f.ok(&["merge", "@ann", "--abort"]).await;
    assert!(out.contains("Gave up merging") && f.waiting().await.is_empty(), "{out}");

    // One command: merge it, one file is mine, the rest is Ann's.
    let out = f.ok(&["merge", "@ann", "--current", "logo.png", "--agent"]).await;
    assert!(out.contains("Ann has the merge now: it decides 2 files and then puts the result on main. Your decisions on 1 file stay."), "{out}");
    let m = f.waiting().await;
    assert_eq!((m.len(), m[0].into.as_str(), m[0].undecided().count()), (1, ann.branch.as_str(), 2));
    let o = f.mlc(&["merge", "--agent=zoe"]).await;
    assert!(o.code == 1 && o.stderr.contains("no agent `zoe` works on"), "{}", o.stderr);

    // By the name it was handed over with it is seen, not begun a second time, and taken back.
    for more in [&["merge", "@ann"][..], &["merge", "@ann", "--current", "old.txt", "--continue"], &["merge", "@ann", "--agent"]] {
        let o = f.mlc(more).await;
        assert!(o.code == 2 && o.stdout.contains("Ann is settling this merge: it was left to it, and 2 of 3 files still open."), "{more:?}: {}{}", o.stdout, o.stderr);
        assert!(o.stdout.contains(&format!("Take it back: mlc merge {} --abort", ann.branch)), "{}", o.stdout);
    }
    assert_eq!(f.waiting().await, m);
    let out = f.ok(&["merge"]).await;
    assert!(out.contains("Ann settles it") && !out.contains("Waiting for a decision"), "{out}");
    let out = f.ok(&["merge", "@ann", "--abort"]).await;
    assert!(out.contains(&format!("Took the merge of {} into main back from Ann and gave it up.", ann.branch)) && f.waiting().await.is_empty(), "{out}");
    assert_eq!(f.mlc(&["merge", "@ann"]).await.code, 2, "it can be begun again");
    f.d.shutdown().await;
}

/// What the text after a merge says landed is what landed: not what came on the branch while it waited, and not a file that
/// stays as it is on main. The rest is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_what_landed_is_said_to_have_landed() {
    let (f, ann) = both_changed().await;
    assert_eq!(f.mlc(&["merge", "@ann"]).await.code, 2);
    f.ok_code(2, &["merge", "@ann", "--current", "logo.png"]).await;
    f.work(&ann, &[("extra.txt", b"x\n")], &[], "One more").await;
    // Going on is going on with the same merge, and it says so.
    let id = f.waiting().await[0].id.clone();
    let out = f.ok_code(2, &["merge", "@ann"]).await;
    assert!(out.contains(&format!("{} has newer changes that are not in this merge.", ann.branch)) && out.contains("2 files conflict"), "{out}");
    assert_eq!(f.waiting().await[0].id, id);
    let out = f.ok(&["merge", "@ann", "--incoming", "old.txt", "--both", "src/code.txt", "--continue"]).await;
    assert!(out.starts_with(&format!("Merged {} into main: 3 files changed, 3 conflicting files settled.\n  new.txt\n  old.txt\n  src/code.txt\n", ann.branch)), "{out}");
    assert!(out.contains("has newer changes that are not in this (extra.txt). Merge it once more to get them."), "{out}");
    assert!(!f.main().await.join("extra.txt").exists());
    let (code, v) = f.json(&["merge", "@ann"]).await;
    assert_eq!((code, v["files"].clone(), v["newer"].clone()), (0, json!(["extra.txt"]), json!([])), "{v}");

    // Nothing to merge, but not everything either.
    std::fs::write(ann.workdir.join("work.txt"), "w\n").unwrap();
    let out = f.ok(&["merge", "@ann"]).await;
    assert!(out.contains("main already has everything from") && out.contains("@ann has 1 file it has not committed (`work.txt`)"), "{out}");
    f.d.shutdown().await;
}

/// `--into @agent` means that agent's branch at every step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_target_can_be_named_by_its_agent() {
    let f = Fixture::new(&[("a.txt", b"a\n")]).await;
    let (ann, bob) = (f.agent("Ann").await, f.agent("Bob").await);
    f.work(&ann, &[("a.txt", b"ann\n")], &[], "Ann's").await;
    f.work(&bob, &[("a.txt", b"bob\n")], &[], "Bob's").await;
    let out = f.ok(&["merge", "--into", "@bob"]).await;
    assert!(out.contains(&format!("Work that is not on {}", bob.branch)) && out.contains(&ann.branch), "{out}");
    let into = ["merge", "@ann", "--into", "@bob"];
    f.ok_code(2, &into).await;
    f.ok(&[&into[..], &["--abort"]].concat()).await;
    f.ok_code(2, &into).await;
    let out = f.ok(&[&into[..], &["--incoming", "a.txt", "--continue"]].concat()).await;
    assert!(out.contains(&format!("into {}: 1 file changed", bob.branch)), "{out}");
    let o = f.mlc(&["merge", "@ann", "--into", "@nobody"]).await;
    assert!(o.code == 1 && o.stderr.contains("no branch or agent `@nobody`"), "{}", o.stderr);
    f.d.shutdown().await;
}

/// The lines in `--help` work as they stand, on a branch nobody has begun to merge; and one wrong file stops all of them
/// before anything is decided.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_command_merges_from_the_beginning() {
    let (f, ann) = both_changed().await;
    let o = f.mlc(&["merge", "@ann", "--continue"]).await;
    assert!(o.code == 1 && o.stderr.contains(&format!("Begin it with: mlc merge {}", ann.branch)) && f.waiting().await.is_empty(), "{}", o.stderr);
    let o = f.mlc(&["merge", "@ann", "--current", "src/code.txt", "--both", "logo.png", "--continue"]).await;
    assert!(o.code == 1 && o.stderr.contains("logo.png has no lines to take from both sides (it is a binary file)"), "{}", o.stderr);
    let o = f.mlc(&["merge", "@ann", "--current", "old.txt", "--incoming", "./old.txt"]).await;
    assert!(o.code == 1 && o.stderr.contains("old.txt is named twice"), "{}", o.stderr);
    assert!(f.waiting().await[0].files.iter().all(|f| !f.is_decided()));
    f.ok(&["merge", "@ann", "--abort"]).await;
    let out = f.ok(&["merge", &ann.branch, "--current", "logo.png", "--incoming", "old.txt", "--both", "./src/code.txt", "--continue"]).await;
    assert!(out.contains("3 conflicting files settled"), "{out}");
    assert_eq!(read(&f.main().await, "src/code.txt"), poem_both());
    f.d.shutdown().await;
}

/// An agent writes the messages of its changes. None of them steers the terminal of the person who reads them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_cannot_steer_the_terminal() {
    let f = Fixture::new(&[("a.txt", b"a\n")]).await;
    let (ann, bob) = (f.agent("Ann").await, f.agent("Bob").await);
    f.on_main(&bob, &[("a.txt", b"bob\n")], &[], "Bob's").await;
    f.work(&ann, &[("a.txt", b"ann\n")], &[], "x\x1b]0;OWNED\x07y").await;
    let safe = |s: &str| !s.contains("\x1b]") && !s.contains('\x07') && s.contains("␛]0;OWNED␇y");
    for args in [&["merge"][..], &["vcs", "log", "my game", "--branch", &ann.branch]] {
        let out = f.ok(args).await;
        assert!(safe(&out), "{out:?}");
    }
    let mut t = Terminal::start(f.command(&["merge", "@ann"]), 80, 24);
    t.said("leave it for now").await;
    t.press("r");
    t.see("OWNED").await;
    assert!(safe(&t.raw()), "{:?}", t.raw());
    t.press("q");
    t.end().await;
    let out = f.ok(&["vcs", "conflicts", "my game"]).await;
    assert!(safe(&out), "{out:?}");
    f.d.shutdown().await;
}

/// From outside of every project folder, as the app's line is copied: the branch says which project.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_branch_finds_its_project() {
    let f = Fixture::new(&[("a.txt", b"a\n")]).await;
    let other = f.dir.path().join("other");
    write_all(&other, &[("b.txt", b"b\n")]);
    let cat = category(&f.c, "other", other.clone()).await;
    let (ann, zoe) = (f.agent("Ann").await, f.agent_in(cat, "Zoe").await);
    f.work(&ann, &[("a.txt", b"ann\n")], &[], "Ann's").await;
    f.work(&zoe, &[("b.txt", b"zoe\n")], &[], "Zoe's").await;
    let o = f.mlc(&["merge"]).await;
    assert!(o.code == 1 && o.stderr.contains("Name one with --project: 'my game', other"), "{}", o.stderr);
    let out = f.ok(&["merge", &zoe.branch]).await;
    assert!(out.contains("mlc vcs undo other --change"), "{out}");
    // Inside a project folder it is that one.
    let mut c = f.command(&["merge"]);
    c.current_dir(f.dir.path().join("proj"));
    let o = c.output().unwrap();
    assert!(String::from_utf8_lossy(&o.stdout).contains(&ann.branch), "{o:?}");
    f.d.shutdown().await;
}

/// More than one piece of a version: printed whole, and taken whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_file_is_never_cut() {
    let big = |who: &str| (0..120_000).map(|i| format!("{who} line {i} é\n")).collect::<String>();
    let f = Fixture::new(&[("big.txt", b"base\n")]).await;
    let (ann, bob) = (f.agent("Ann").await, f.agent("Bob").await);
    f.on_main(&bob, &[("big.txt", big("bob").as_bytes())], &[], "Bob's").await;
    f.work(&ann, &[("big.txt", big("ann").as_bytes())], &[], "Ann's").await;
    assert_eq!(f.mlc(&["merge", "@ann"]).await.code, 2);
    let o = f.mlc(&["vcs", "show", "my game", "big.txt", "incoming"]).await;
    assert!(o.code == 0 && o.stdout == big("ann"), "{} of {} bytes, {}", o.stdout.len(), big("ann").len(), o.stderr);
    f.ok(&["merge", "@ann", "--both", "big.txt", "--continue"]).await;
    assert_eq!(read(&f.main().await, "big.txt"), big("bob") + &big("ann"));
    f.d.shutdown().await;
}

// ───────────────────────────── with keys ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_resolves_quits_goes_on_and_lands() {
    let (f, ann) = both_changed().await;
    let mut t = Terminal::start(f.command(&["merge", &ann.branch]), 80, 24);
    let menu = t.said("leave it for now").await;
    for part in ["3 files conflict in merging", "r  resolve here", "a  let Ann settle it", "l  leave it for now"] {
        assert!(menu.contains(part), "{part} in {menu}");
    }
    t.press("r");
    // The files go in order: the image first.
    let s = t.see("file 1 of 3").await;
    assert!(s.contains("logo.png") && s.contains("it is a binary file") && s.contains("0 of 4 settled"), "{s}");
    t.press("i");
    let s = t.see("old.txt").await;
    assert!(s.contains("main deleted it, or moved it somewhere else") && s.contains("old, by Ann"), "{s}");
    t.press("c");
    let s = t.see("conflict 1 of 2").await;
    for part in ["Current change  main, Bob, ", "Bob's round", "c     2 │ TWO of Bob", "Incoming change  agent/ann-", "i     2 │ two of Ann", "│ three", "2 of 4 settled"] {
        assert!(s.contains(part), "{part} in {s}");
    }
    assert!(t.raw().contains("\x1b[32mc     2 │ TWO of Bob") || t.raw().contains("\x1b[32m c     2 │ TWO of Bob"), "in colour");
    // The window changes: drawn again at once.
    t.resize(120, 30);
    t.wait(&"─".repeat(120), Terminal::screen).await;
    t.press("b");
    t.see("conflict 2 of 2").await;
    t.press("q");
    let (code, last) = t.end().await;
    assert_eq!(code, 2, "{last}");
    assert!(last.contains("Your choices are saved. 2 of 3 files decided, and main has not changed.") && last.contains(&format!("Go on: mlc merge {}", ann.branch)), "{last}");

    // Later: the choices are there, half a file too. The last conflict is written by hand.
    let (vim, new) = (f.dir.path().join("vim"), f.dir.path().join("new.txt"));
    std::fs::write(&vim, "#!/bin/sh\necho \"$1\" > \"$HOME/line\"\ncp \"$2\" \"$HOME/seen.txt\"\necho \"$2\" > \"$HOME/name\"\ncp \"$HOME/new.txt\" \"$2\"\n").unwrap();
    std::fs::set_permissions(&vim, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(&new, poem("TWO of Bob\ntwo of Ann\n", "nine of both\n")).unwrap();
    let mut c = f.command(&["merge", &ann.branch]);
    c.env("EDITOR", &vim);
    let mut t = Terminal::start(c, 80, 24);
    assert!(t.said("leave it for now").await.contains("logo.png  decided"));
    t.press("r");
    let s = t.see("conflict 2 of 2").await;
    assert!(s.contains("3 of 4 settled"), "{s}");
    t.press("e");
    let s = t.see("Merge agent/ann").await;
    assert!(s.contains("4 of 4 settled") && s.contains("src/code.txt  1 both, 2 your own lines"), "{s}");
    let seen = read(f.dir.path(), "seen.txt");
    let marked = format!("two of Ann\nthree\nfour\nfive\nsix\nseven\neight\n<<<<<<< current change (main), conflict 2\nNINE of Bob\n=======\nnine of Ann\n>>>>>>> incoming change ({}), conflict 2\nten\n", ann.branch);
    assert!(seen.contains(&marked) && seen.matches("<<<<<<<").count() == 1, "{seen}");
    assert_eq!(read(f.dir.path(), "line"), "+10\n");
    let name = read(f.dir.path(), "name");
    assert!(name.ends_with("/code.txt\n") && !Path::new(name.trim()).exists(), "its copy is gone: {name}");
    // Everything can be looked at before the one question is answered.
    t.press("j");
    t.press("\r");
    let (code, last) = t.end().await;
    assert_eq!(code, 0, "{last}");
    assert!(last.contains("3 files changed, 3 conflicting files settled.") && !last.contains("old.txt"), "old.txt stays as it is on main: {last}");
    assert!(last.contains("Undo: mlc vcs undo 'my game' --change "), "{last}");
    let main = f.main().await;
    assert_eq!(read(&main, "src/code.txt"), std::fs::read_to_string(&new).unwrap());
    assert_eq!(std::fs::read(main.join("logo.png")).unwrap(), b"\x89PNG\0ann!");
    assert!(!main.join("old.txt").exists() && main.join("new.txt").exists());
    f.d.shutdown().await;
}

/// However it ends (Ctrl-C, a signal, the window closed), the choices are kept and the terminal is as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leaving_in_any_way_keeps_the_choices() {
    let (f, ann) = both_changed().await;
    let picks = async |f: &Fixture| f.waiting().await[0].files.iter().filter(|f| f.is_decided()).count();
    let mut t = Terminal::start(f.command(&["merge", &ann.branch]), 80, 24);
    t.said("leave it for now").await;
    t.press("r");
    t.see("logo.png").await;
    t.press("c");
    t.see("old.txt").await;
    t.press("\x03");
    let (code, last) = t.end().await;
    assert!(code == 2 && last.contains("1 of 3 files decided"), "{code} {last}");

    let mut t = Terminal::start(f.command(&["merge", &ann.branch]), 80, 24);
    t.said("leave it for now").await;
    t.press("r");
    t.see("old.txt").await;
    t.press("i");
    t.see("conflict 1 of 2").await;
    // SAFETY: a signal to the child this test started.
    unsafe { libc::kill(t.child.id() as i32, libc::SIGTERM) };
    let (code, last) = t.end().await;
    assert!(code == 2 && last.contains("2 of 3 files decided"), "{code} {last}");

    // The window is closed.
    let mut t = Terminal::start(f.command(&["merge", &ann.branch]), 80, 24);
    t.said("leave it for now").await;
    t.press("r");
    t.see("conflict 1 of 2").await;
    // SAFETY: as above.
    unsafe { libc::kill(t.child.id() as i32, libc::SIGHUP) };
    t.end().await;
    assert_eq!(picks(&f).await, 2);
    // Leaving at the menu.
    let mut t = Terminal::start(f.command(&["merge", &ann.branch]), 80, 24);
    t.said("leave it for now").await;
    t.press("l");
    assert_eq!(t.end().await.0, 2);
    f.d.shutdown().await;
}

/// No colour when it is not wanted, and one file left to the agent from the screen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_file_is_left_to_the_agent() {
    let (f, ann) = both_changed().await;
    let mut c = f.command(&["merge", &ann.branch]);
    c.env("NO_COLOR", "1");
    let mut t = Terminal::start(c, 80, 24);
    t.said("leave it for now").await;
    t.press("r");
    t.see("logo.png").await;
    t.press("c");
    t.see("old.txt").await;
    t.press("i");
    t.see("conflict 1 of 2").await;
    t.press("a");
    let s = t.see("Hand the merge to Ann?").await;
    assert!(s.contains("src/code.txt  left to Ann") && s.contains("Your choices stay"), "{s}");
    let raw = t.raw();
    assert!(!raw.contains("\x1b[3") && !raw.contains("\x1b[1m") && !raw.contains("\x1b[2m") && !raw.contains("\x1b[9"), "no colours: {raw:?}");
    t.press("\r");
    let (code, last) = t.end().await;
    assert!(code == 0 && last.contains("it decides 1 file and then puts the result on main. Your decisions on 2 files stay."), "{code} {last}");
    let m = f.waiting().await;
    assert_eq!((m[0].into.as_str(), m[0].undecided().map(|f| f.path.as_str()).collect::<Vec<_>>()), (ann.branch.as_str(), vec!["src/code.txt"]));
    f.d.shutdown().await;
}

/// main moves while the screen is open: what did not change stays decided, and the person is told. When the merge is
/// given up meanwhile, that is said.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_target_moves_under_an_open_screen() {
    let (f, ann) = both_changed().await;
    let bob = f.agent("Bert").await;
    let mut t = Terminal::start(f.command(&["merge", &ann.branch]), 80, 24);
    t.said("leave it for now").await;
    t.press("r");
    for (at, key) in [("logo.png", "i"), ("old.txt", "i"), ("conflict 1 of 2", "c"), ("conflict 2 of 2", "i")] {
        t.see(at).await;
        t.press(key);
    }
    t.see("Merge agent/ann").await;
    f.on_main(&bob, &[("src/code.txt", poem("TWO of Bob\n", "NINE of Bert\n").as_bytes())], &[], "Bert's round").await;
    t.press("\r");
    let s = t.see("main changed meanwhile").await;
    assert!(s.contains("1 file to decide again; your other choices are kept") && s.contains("conflict 1 of 1") && s.contains("c     9 │ NINE of Bert") && s.contains("i     9 │ nine of Ann"), "{s}");
    let id = f.waiting().await[0].id.clone();
    f.call(Request::AbortMerge { category: f.cat, merge: id }).await;
    t.press("c");
    let (code, last) = t.end().await;
    assert!(code == 1 && last.contains("somebody finished it or gave it up meanwhile"), "{code} {last}");
    f.d.shutdown().await;
}

/// The file `mlc` says it has kept a text in.
fn kept(last: &str) -> String {
    let file = last.lines().find_map(|l| l.split("It is kept in ").nth(1)).unwrap_or_else(|| panic!("no file named in {last}"));
    let text = std::fs::read_to_string(file).unwrap();
    std::fs::remove_dir_all(Path::new(file).parent().unwrap()).unwrap();
    text
}

/// While an editor is open the merge is made again from another window: the text goes into the new one when the file asks
/// the same there. Otherwise, and when mlcd is gone, it is in a file and the person is told which.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_written_in_the_editor_is_never_lost() {
    const TYPED: &str = "1\nHALF AN HOUR OF MY WORK\n3\n";
    let f = Fixture::new(&[("a.txt", b"1\n2\n3\n")]).await;
    let (ann, bob) = (f.agent("Ann").await, f.agent("Bob").await);
    f.on_main(&bob, &[("a.txt", b"1\nbob\n3\n")], &[], "Bob's").await;
    f.work(&ann, &[("a.txt", b"1\nann\n3\n")], &[], "Ann's").await;
    let slow = f.slow_editor(TYPED);
    let editing = async || {
        let mut c = f.command(&["merge", "@ann"]);
        c.env("EDITOR", &slow);
        let mut t = Terminal::start(c, 100, 24);
        t.said("leave it for now").await;
        t.press("r");
        t.see("conflict 1 of 1").await;
        t.press("e");
        f.editor_is_open().await;
        t
    };
    // Another file came on the branch: the same question, so the text is the answer to it.
    let mut t = editing().await;
    let first = f.waiting().await[0].id.clone();
    f.work(&ann, &[("extra.txt", b"x\n")], &[], "More").await;
    f.ok_code(2, &["merge", "@ann"]).await;
    assert_ne!(f.waiting().await[0].id, first);
    f.editor_saves();
    let s = t.see("Merge agent/ann").await;
    assert!(s.contains("HALF AN HOUR") && s.contains("1 of 1 settled"), "{s}");
    t.press("q");
    let (code, last) = t.end().await;
    assert!(code == 2 && last.contains("1 of 1 file decided") && !last.contains("It is kept in"), "{code} {last}");
    f.ok(&["merge", "@ann", "--abort"]).await;

    // The same file changed: the question is another one.
    let mut t = editing().await;
    f.work(&ann, &[("a.txt", b"1\nann again\n3\n")], &[], "Again").await;
    f.ok_code(2, &["merge", "@ann"]).await;
    f.editor_saves();
    let s = t.see("a.txt is different in it").await;
    assert!(s.contains("you get it when you leave") && s.contains("ann again") && s.contains("0 of 1 settled"), "{s}");
    t.press("q");
    let (code, last) = t.end().await;
    assert!(code == 2 && last.contains("What you wrote for a.txt is not in the merge") && last.contains("--resolve-with "), "{last}");
    assert_eq!(kept(&last), TYPED);

    // Given up meanwhile.
    let mut t = editing().await;
    f.ok(&["merge", "@ann", "--abort"]).await;
    f.editor_saves();
    let (code, last) = t.end().await;
    assert!(code == 1 && last.contains("somebody finished it or gave it up meanwhile"), "{code} {last}");
    assert_eq!(kept(&last), TYPED);

    // A marker is left in the text, and the person leaves at the question.
    let half = "1\n<<<<<<< current change (main), conflict 1\nMY WORK\n3\n";
    for key in ["\x03", "q"] {
        f.slow_editor(half);
        let mut t = editing().await;
        f.editor_saves();
        t.see("drop the edit").await;
        t.press(key);
        let (code, last) = t.end().await;
        assert!(code == 2 && last.contains("0 of 1 file decided") && last.contains("What you wrote for a.txt is not in the merge"), "{code} {last}");
        assert_eq!(kept(&last), half);
    }

    // mlcd is gone.
    f.slow_editor(TYPED);
    let mut t = editing().await;
    f.d.shutdown().await;
    f.editor_saves();
    let (code, last) = t.end().await;
    assert_eq!((code, kept(&last)), (1, TYPED.to_string()), "{last}");
}

/// The agent of the branch goes on while its merge is on the screen: it brings main into its branch and tries to land. The
/// owner's screen and choices are as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agent_goes_on_while_the_owner_resolves() {
    let (f, ann) = both_changed().await;
    let mut t = Terminal::start(f.command(&["merge", &ann.branch]), 80, 24);
    t.said("leave it for now").await;
    t.press("r");
    for (at, key) in [("logo.png", "i"), ("old.txt", "i"), ("conflict 1 of 2", "b")] {
        t.see(at).await;
        t.press(key);
    }
    t.see("conflict 2 of 2").await;
    f.tool(&ann, "merge_branch", json!({ "branch": "main" })).await;
    let r = f.call(Request::InvokeTool { agent: ann.id, name: "merge_branch".into(), input: json!({ "into": "main" }) }).await;
    assert!(matches!(&r, Response::ToolOutput(o) if o.is_error && o.output.contains("the owner is merging")), "{r:?}");
    t.press("b");
    let s = t.see("Merge agent/ann").await;
    assert!(s.contains("4 of 4 settled"), "{s}");
    t.press("\r");
    let (code, last) = t.end().await;
    assert!(code == 0 && last.contains("3 conflicting files settled"), "{code} {last}");
    assert_eq!(read(&f.main().await, "src/code.txt"), poem_both());
    f.d.shutdown().await;
}

/// What lands on main is in the owner's git branch when `mlc` says so, and `mlc vcs sync` says where the two stand.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn main_goes_into_git() {
    let f = Fixture::new(&[("a.txt", b"a\n"), ("b.txt", b"b\n")]).await;
    let proj = f.dir.path().join("proj");
    let git = |args: &[&str]| {
        let out = Command::new("git").args(["-c", "user.name=T", "-c", "user.email=t@t"]).args(args).current_dir(&proj).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim_end().to_string()
    };
    let o = f.mlc(&["vcs", "sync", "my game"]).await;
    assert!(o.code == 1 && o.stderr.contains("not a git repository"), "{}", o.stderr);
    git(&["init", "-q", "-b", "trunk"]);
    // Before the settings of whoever runs the tests: their key signs nothing.
    for (name, value) in [("user.name", "T"), ("user.email", "t@t"), ("commit.gpgsign", "false")] {
        git(&["config", name, value]);
    }
    git(&["add", "."]);
    git(&["commit", "-qm", "start"]);
    let same = "main and your git branch trunk have the same files. That stays so by itself.\n";
    assert_eq!(f.ok(&["vcs", "sync", "my game"]).await, same);

    let ann = f.agent("Ann").await;
    f.work(&ann, &[("a.txt", b"of Ann\n")], &[], "Ann's round").await;
    let out = f.ok(&["merge", "@ann"]).await;
    assert!(out.ends_with("\nIt is in your git branch trunk, too.\n"), "{out}");
    assert_eq!((read(&proj, "a.txt"), git(&["log", "--format=%s"]), git(&["status", "--porcelain"])), ("of Ann\n".into(), "Ann's round\nstart".into(), String::new()));
    write_all(&proj, &[("b.txt", b"mine\n")]);
    let out = f.ok(&["vcs", "commit", "-m", "Mine", "my game"]).await;
    assert!(out.ends_with("\nIt is in your git branch trunk, too.\n"), "{out}");
    assert_eq!((git(&["log", "-1", "--format=%s"]), git(&["status", "--porcelain"])), ("Mine".into(), String::new()));

    // Something is in the way: said right there, and the merge itself is done.
    write_all(&proj, &[("a.txt", b"not committed\n")]);
    f.work(&ann, &[("a.txt", b"of Ann again\n")], &[], "Ann's next").await;
    let out = f.ok(&["merge", "@ann"]).await;
    let why = "What is new on `main` can't go into your git branch `trunk` yet, because of files you have not committed: `a.txt`.";
    assert!(out.starts_with("Merged ") && out.contains(why), "{out}");
    assert!(f.ok_code(2, &["vcs", "sync", "my game"]).await.starts_with(why));
    let (code, v) = f.json(&["vcs", "sync", "my game"]).await;
    assert_eq!((code, v["branch"].as_str(), v["merge"].is_null()), (2, Some("trunk"), true), "{v}");
    git(&["checkout", "-q", "a.txt"]);
    assert_eq!(f.ok(&["vcs", "sync", "my game"]).await, same);

    let out = f.ok(&["vcs", "sync", "my game", "--off"]).await;
    assert_eq!(out, "main and your git repository go their own ways from now on. `mlc vcs sync 'my game'` brings them together again.\n");
    f.work(&ann, &[("a.txt", b"the third\n")], &[], "Ann's third").await;
    let out = f.ok(&["merge", "@ann"]).await;
    assert!(out.contains("Your project folder is as it was."), "{out}");
    git(&["branch", "other"]);
    assert_eq!(f.ok(&["vcs", "sync", "my game", "--branch", "other"]).await, same.replace("trunk", "other"));
    assert_eq!((read(&proj, "a.txt"), git(&["show", "other:a.txt"])), ("of Ann again\n".into(), "the third".into()));
    git(&["branch", "-D", "other"]);
    let o = f.mlc(&["vcs", "sync", "my game"]).await;
    assert!(o.code == 1 && o.stderr.contains("`mlc vcs sync 'my game' --branch NAME`"), "{} {}", o.code, o.stderr);
    f.d.shutdown().await;
}
