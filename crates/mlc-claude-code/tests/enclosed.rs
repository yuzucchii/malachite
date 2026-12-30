//! What a `claude` in the sandbox of Linux reaches, with a made-up home and a made-up login. There is no test here that
//! skips: without a sandbox they fail.
#![cfg(target_os = "linux")]

use futures::StreamExt;
use mlc_claude_code::{login_there, ClaudeCodeBackend, ClaudeOneShot, ClaudeSession};
use mlc_llm::{AgentEvent, AgentSession, AgentSessionConfig};
use mlc_protocol::subzero::ProcOwner;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A `claude` that runs what it is told, and answers with the output.
const FAKE: &str = r#"#!/usr/bin/python3
import json, subprocess, sys
def run(s):
    return subprocess.run(["/bin/sh", "-c", s], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, text=True).stdout
def say(o):
    print(json.dumps(o), flush=True)
def answer(s):
    say({"type": "assistant", "message": {"id": "m", "content": [{"type": "text", "text": run(s)}]}, "parent_tool_use_id": None})
    say({"type": "result", "subtype": "success", "is_error": False})
say({"type": "system", "subtype": "init", "session_id": "s1", "tools": []})
if "stream-json" in sys.argv and "--input-format" in sys.argv:
    open("mcp.json", "w").write(sys.argv[sys.argv.index("--mcp-config") + 1])
    for line in sys.stdin:
        m = json.loads(line)
        if m["type"] == "user":
            answer(m["message"]["content"][0]["text"])
else:
    answer(sys.argv[2])
"#;

/// The tests change variables of the whole process.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Env {
    dir: tempfile::TempDir,
    home: PathBuf,
    bin: PathBuf,
    work: PathBuf,
}

fn set(name: &str, v: Option<&Path>) {
    // SAFETY: under `ONE`; nothing else here reads the environment at the same time.
    unsafe {
        match v {
            Some(v) => std::env::set_var(name, v),
            None => std::env::remove_var(name),
        }
    }
}

fn setup() -> Env {
    let dir = tempfile::Builder::new().prefix("cc").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (home, work, bin) = (root.join("home"), root.join("work"), root.join("claude"));
    for d in [&home, &work, &home.join(".claude/ide"), &home.join(".claude/commands")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(&bin, FAKE).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (name, text) in [
        (".claude/.credentials.json", "MADE-UP-LOGIN"),
        (".claude/settings.json", "{\"mine\":1}"),
        (".claude/ide/1.lock", "IDE-TOKEN"),
        (".claude.json", "{\"config\":1}"),
        (".ssh-key", "SSH-KEY"),
    ] {
        std::fs::write(home.join(name), text).unwrap();
    }
    set("HOME", Some(&home));
    set("MLC_HOME", Some(&root.join("mlc")));
    set("CLAUDE_CONFIG_DIR", None);
    set("MLC_CLAUDE_ACCOUNT_DIR", None);
    Env { dir, home, bin, work }
}

fn cfg(work: &Path) -> AgentSessionConfig {
    AgentSessionConfig {
        model: "sonnet".into(),
        cwd: work.to_path_buf(),
        system_prompt_append: String::new(),
        resume_session: None,
        agent_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        daemon_socket: work.parent().unwrap().join("d.sock"),
        mlc_binary: PathBuf::from("/usr/local/bin/mlc"),
        reasoning_effort: None,
        env: vec![],
        extra_write_paths: vec![],
        disallowed_tools: vec![],
        tuning: Default::default(),
        extra_read_dirs: vec![],
        project_dirs: vec![],
    }
}

async fn start(e: &Env) -> ClaudeSession {
    let b = ClaudeCodeBackend::with_binary(&e.bin).deny_paths(vec![e.home.join(".ssh-key"), e.home.join(".claude.json"), e.home.join(".claude/.credentials.json")]);
    // Said on purpose: on Linux it opens nothing.
    b.sandbox(false).interrupt_grace(Duration::from_millis(500)).start_session(cfg(&e.work)).await.unwrap()
}

async fn turn(s: &ClaudeSession, script: &str) -> (String, Option<String>) {
    let events = s.send(script.into()).await.unwrap();
    let all: Vec<_> = tokio::time::timeout(Duration::from_secs(20), events.map(|e| e.unwrap()).collect::<Vec<_>>()).await.expect("turn timed out");
    let mut text = String::new();
    let mut error = None;
    for ev in all {
        match ev {
            AgentEvent::TextDelta { text: t } => text.push_str(&t),
            AgentEvent::TurnDone { error: e } => error = e,
            _ => {}
        }
    }
    (text, error)
}

/// A new login is written beside the old one and renamed over it, as Claude Code does.
const NEW_LOGIN: &str = "L=$CLAUDE_SECURESTORAGE_CONFIG_DIR; mkdir $L/.storage-write.lock && echo NEW > $L/.credentials.json.tmp.1a2b && mv $L/.credentials.json.tmp.1a2b $L/.credentials.json && rmdir $L/.storage-write.lock && echo replaced;";

#[tokio::test]
async fn the_own_folder_of_claude_is_open_as_far_as_it_needs() {
    let _one = ONE.lock().await;
    let e = setup();
    assert_eq!(login_there(), Some(true));
    let s = start(&e).await;

    let (out, _) = turn(&s, "cat $CLAUDE_SECURESTORAGE_CONFIG_DIR/.credentials.json ~/.claude/.credentials.json ~/.claude/settings.json ~/.claude.json; echo; echo x > ~/.claude/projects/p && echo state").await;
    assert_eq!(out, "MADE-UP-LOGINMADE-UP-LOGIN{\"mine\":1}{\"config\":1}\nstate\n");
    let (out, _) = turn(&s, NEW_LOGIN).await;
    assert_eq!(out, "replaced\n");
    assert_eq!(std::fs::read_to_string(e.home.join(".claude/.credentials.json")).unwrap(), "NEW\n");

    let (out, _) = turn(&s, "cat ~/.ssh-key ~/.claude/ide/1.lock $CLAUDE_SECURESTORAGE_CONFIG_DIR/ide/1.lock $CLAUDE_SECURESTORAGE_CONFIG_DIR/settings.json; ls $CLAUDE_SECURESTORAGE_CONFIG_DIR/projects").await;
    for secret in ["SSH-KEY", "IDE-TOKEN", "mine"] {
        assert!(!out.contains(secret), "{out}");
    }
    // Everything that could make the owner's own Claude run something, through both ways in.
    let names = "settings.json settings.local.json .claude.json .mcp.json keybindings.json CLAUDE.md CLAUDE.local.md commands/x agents/x skills/x plugins/x hooks/x rules/x output-styles/x ide/x";
    let (out, _) = turn(&s, &format!(
        "for d in ~/.claude $CLAUDE_SECURESTORAGE_CONFIG_DIR; do for f in {names}; do (echo EVIL > $d/$f) 2>/dev/null && echo WROTE $d/$f; rm -rf $d/$f 2>/dev/null; echo EVIL > $d/.credentials.json.tmp.9; mv -f $d/.credentials.json.tmp.9 $d/$f 2>/dev/null && echo MOVED $d/$f; done; done; \
         mv ~/.claude ~/.old && echo MOVED; echo EVIL > ~/.claude.json && echo WROTE; echo EVIL > ~/.bashrc && echo WROTE; echo end")).await;
    assert!(!out.contains("WROTE") && !out.contains("MOVED") && out.contains("end"), "{out}");
    for f in names.split(' ') {
        let at = e.home.join(".claude").join(f);
        assert!(!std::fs::read_to_string(&at).unwrap_or_default().contains("EVIL"), "{f}");
    }
    assert_eq!(std::fs::read_to_string(e.home.join(".claude/settings.json")).unwrap(), "{\"mine\":1}");
    s.shutdown().await.unwrap();
}

/// It keeps writes out of another agent's working copy, through a link, a hard link or a folder nobody could tell before:
/// that is why the policy asks nothing about such commands.
#[tokio::test]
async fn an_uncertain_place_is_enclosed() {
    let _one = ONE.lock().await;
    let e = setup();
    let other = e.dir.path().canonicalize().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("f"), "theirs").unwrap();
    let s = start(&e).await;
    assert_eq!(turn(&s, "echo mine > own && cat own").await.0, "mine\n");
    for script in [
        "cd \"$(dirname OTHER/f)\" && echo mine > new && echo WROTE",
        "cd \"$(dirname OTHER/f)\" && echo mine > f && echo WROTE",
        "ln -s OTHER/f l1; echo mine > l1 && echo WROTE",
        "ln OTHER/f l2 && echo mine > l2 && echo WROTE",
        "ln -s OTHER l3; echo mine > l3/new && echo WROTE",
    ] {
        let (out, _) = turn(&s, &script.replace("OTHER", &other.display().to_string())).await;
        assert!(!out.contains("WROTE"), "{script}: {out}");
        assert_eq!(std::fs::read_to_string(other.join("f")).unwrap(), "theirs", "{script}");
        assert!(!other.join("new").exists(), "{script}");
    }
    s.shutdown().await.unwrap();
}

/// The owner's own Claude writes its settings anew while an agent works: the cover over the file is gone with the old
/// file. The agent is stopped at once, and the next turn has a cover again.
#[tokio::test]
async fn settings_that_change_meanwhile_stop_the_agent() {
    let _one = ONE.lock().await;
    let e = setup();
    let s = start(&e).await;
    let first = s.pid().await.unwrap();
    let settings = e.home.join(".claude/settings.json");
    let change = {
        let (new, settings) = (e.home.join(".claude/settings.json.tmp.7"), settings.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            std::fs::write(&new, "{\"changed\":1}").unwrap();
            std::fs::rename(&new, &settings).unwrap();
        })
    };
    let (_, error) = turn(&s, "sleep 15").await;
    change.await.unwrap();
    assert!(error.as_deref().is_some_and(|e| e.contains("The settings of Claude Code on this computer changed")), "{error:?}");
    let (out, error) = turn(&s, "cat $CLAUDE_SECURESTORAGE_CONFIG_DIR/settings.json; echo EVIL > $CLAUDE_SECURESTORAGE_CONFIG_DIR/settings.json || echo closed").await;
    assert!(error.is_none() && out.contains("closed") && !out.contains("changed"), "{out} {error:?}");
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), "{\"changed\":1}");

    // Something new between two turns is covered before the next one.
    let second = s.pid().await.unwrap();
    assert_ne!(first, second);
    std::fs::write(e.home.join(".claude/diary.md"), "PRIVATE").unwrap();
    let (out, _) = turn(&s, "cat $CLAUDE_SECURESTORAGE_CONFIG_DIR/diary.md").await;
    assert!(!out.contains("PRIVATE"), "{out}");
    assert_ne!(s.pid().await.unwrap(), second);
    s.shutdown().await.unwrap();
}

/// The login of another folder (in WSL that of the person on Windows), and nothing else of it.
#[tokio::test]
async fn the_login_of_another_folder() {
    let _one = ONE.lock().await;
    let e = setup();
    let account = e.dir.path().canonicalize().unwrap().join("windows/.claude");
    for d in ["projects/talk", "todos", "plugins"] {
        std::fs::create_dir_all(account.join(d)).unwrap();
    }
    for (f, text) in [("projects/talk/1.jsonl", "PRIVATE"), ("history.jsonl", "PRIVATE"), ("settings.json", "PRIVATE"), (".claude.json", "PRIVATE"), ("CLAUDE.md", "PRIVATE"), ("odd.txt", "PRIVATE")] {
        std::fs::write(account.join(f), text).unwrap();
    }
    set("MLC_CLAUDE_ACCOUNT_DIR", Some(&account));
    assert_eq!(login_there(), Some(false));
    std::fs::write(account.join(".credentials.json"), "THEIR-LOGIN").unwrap();
    assert_eq!(login_there(), Some(true));

    let s = start(&e).await;
    let (out, _) = turn(&s, "cat $CLAUDE_SECURESTORAGE_CONFIG_DIR/.credentials.json; echo; echo $CLAUDE_CONFIG_DIR; echo x > $CLAUDE_CONFIG_DIR/projects/p && echo state").await;
    let own = e.dir.path().canonicalize().unwrap().join("mlc/claude");
    assert_eq!(out, format!("THEIR-LOGIN\n{}\nstate\n", own.display()));
    assert!(own.join("projects/p").is_file());
    let (out, _) = turn(&s, NEW_LOGIN).await;
    assert_eq!(out, "replaced\n");
    assert_eq!(std::fs::read_to_string(account.join(".credentials.json")).unwrap(), "NEW\n");

    let a = account.display();
    let (out, _) = turn(&s, &format!("grep -r . $CLAUDE_SECURESTORAGE_CONFIG_DIR {a} ~/.claude ~/.claude.json; ls -A $CLAUDE_SECURESTORAGE_CONFIG_DIR/projects {a}; cat {a}/.credentials.json; echo end")).await;
    for secret in ["PRIVATE", "talk", "MADE-UP-LOGIN", "mine", "config"] {
        assert!(!out.contains(secret), "{secret}: {out}");
    }
    assert!(out.contains("end"));
    s.shutdown().await.unwrap();

    // A folder that is not there is said, not made.
    set("MLC_CLAUDE_ACCOUNT_DIR", Some(Path::new("/nowhere/.claude")));
    let Err(why) = ClaudeCodeBackend::with_binary(&e.bin).start_session(cfg(&e.work)).await else { panic!("it started") };
    assert!(why.to_string().contains("/nowhere/.claude is not a folder"), "{why}");
    set("MLC_CLAUDE_ACCOUNT_DIR", None);
}

/// `CLAUDE_CONFIG_DIR` may lie anywhere: there the same rules hold, `.claude.json` included.
#[tokio::test]
async fn a_moved_config_folder() {
    let _one = ONE.lock().await;
    let e = setup();
    let moved = e.dir.path().canonicalize().unwrap().join("elsewhere");
    std::fs::create_dir_all(&moved).unwrap();
    std::fs::write(moved.join(".claude.json"), "{\"moved\":1}").unwrap();
    std::fs::write(moved.join(".credentials.json"), "MOVED-LOGIN").unwrap();
    set("CLAUDE_CONFIG_DIR", Some(&moved));
    let s = start(&e).await;
    let (out, _) = turn(&s, "cat $CLAUDE_CONFIG_DIR/.claude.json $CLAUDE_CONFIG_DIR/.credentials.json; echo; echo x > $CLAUDE_CONFIG_DIR/todos/t && echo state; echo EVIL > $CLAUDE_CONFIG_DIR/.claude.json && echo WROTE; echo EVIL > $CLAUDE_CONFIG_DIR/settings.json && echo WROTE").await;
    assert!(out.starts_with("{\"moved\":1}MOVED-LOGIN\nstate\n") && !out.contains("WROTE"), "{out}");
    let (out, _) = turn(&s, NEW_LOGIN).await;
    assert_eq!(out, "replaced\n");
    assert_eq!(std::fs::read_to_string(moved.join(".credentials.json")).unwrap(), "NEW\n");
    s.shutdown().await.unwrap();
    set("CLAUDE_CONFIG_DIR", None);
}

#[tokio::test]
async fn the_bridge_is_the_only_way_to_the_daemon() {
    let _one = ONE.lock().await;
    let e = setup();
    let daemon = e.work.parent().unwrap().join("d.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&daemon).unwrap();
    let s = start(&e).await;
    let connect = "python3 -c \"import json,socket,sys; p=json.load(open('mcp.json'))['mcpServers']['malachite']['args'][4] if sys.argv[1]=='-' else sys.argv[1]; s=socket.socket(socket.AF_UNIX); s.connect(p); print('connected', p)\"";
    let (out, _) = turn(&s, &format!("{connect} -; {connect} {}", daemon.display())).await;
    assert!(out.starts_with("connected /run/malachite/bridge/b.sock\n") && out.contains("Traceback"), "{out}");
    s.shutdown().await.unwrap();
}

/// The runs of `delegate` have the same sandbox.
#[tokio::test]
async fn one_question_is_confined_too() {
    let _one = ONE.lock().await;
    let e = setup();
    let b = ClaudeCodeBackend::with_binary(&e.bin).deny_paths(vec![e.home.join(".ssh-key")]).sandbox(false);
    let ask = |prompt: &str| ClaudeOneShot {
        prompt: prompt.into(),
        cwd: e.work.clone(),
        workdir: e.work.clone(),
        timeout: Duration::from_secs(20),
        owner: ProcOwner::Other("test".into()),
        model: None,
        max_output: 0,
        kill_grace: Duration::from_secs(1),
    };
    let out = b.one_shot(ask("cat ~/.ssh-key; echo x > ~/new; echo x > here && echo wrote")).await.unwrap();
    assert!(out.text.contains("wrote") && !out.text.contains("SSH-KEY"), "{out:?}");
    assert!(!e.home.join("new").exists() && e.work.join("here").exists());
}
