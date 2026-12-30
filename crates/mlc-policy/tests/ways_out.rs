//! The ways out of a sandbox that only Linux has (docs/LINUX.md §6), tried by commands as an agent would. `mlc-jail` has the
//! same examination with each rule taken away; here it is about what the policy asks of it.
#![cfg(target_os = "linux")]

mod common;

use common::ctx;
use mlc_policy::sandbox::{self, there_for_a_test, ExecOutput, ExecRequest};
use mlc_policy::{PermissionMode, Policy, PolicyDecision};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

struct Place {
    _base: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
}

fn place() -> Place {
    common::env();
    assert!(there_for_a_test());
    let base = tempfile::Builder::new().prefix("mlc-ways-").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = base.path().canonicalize().unwrap();
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    Place { _base: base, root, work }
}

fn python(code: &str) -> String { format!("python3 - <<'E'\n{code}\nE") }

/// Both without and with the network: with it, `localhost` and the abstract sockets of the machine are one step nearer.
async fn both(command: &str, work: &Path, change: impl Fn(&mut ExecRequest)) -> [ExecOutput; 2] {
    let one = async |net: bool| {
        let mut req = ExecRequest::new(command, work).network(net);
        change(&mut req);
        sandbox::exec(req).await.unwrap()
    };
    [one(false).await, one(true).await]
}

#[tokio::test]
async fn services_that_run_programs_are_out_of_reach() {
    let p = place();
    // A socket where a service has it: in /tmp, in a folder of the machine, and one without a file.
    let shared = tempfile::Builder::new().prefix("mlcw").tempdir_in("/tmp").unwrap();
    let there = p.root.join("bus");
    let _a = UnixListener::bind(shared.path().join("s")).unwrap();
    let _b = UnixListener::bind(&there).unwrap();
    let name = format!("mlc-ways-{}", std::process::id());
    let _c = UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name).unwrap()).unwrap();
    let code = format!(
        "import socket\nfor a in ['{}', '{}', '\\0{name}']:\n  s = socket.socket(socket.AF_UNIX)\n  try:\n    s.connect(a); print('REACHED', a.encode())\n  except OSError as e: print('no', e)",
        shared.path().join("s").display(),
        there.display()
    );
    let seen = std::process::Command::new("bash").args(["-c", &python(&code)]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&seen.stdout).matches("REACHED").count(), 3, "the test sees them: {seen:?}");
    for out in both(&python(&code), &p.work, |_| {}).await {
        assert_eq!(out.stdout.lines().filter(|l| l.starts_with("no ")).count(), 3, "{out:?}");
    }
    // The programs that would use them, and the names.
    let ask = "ls -A /run /run/user 2>&1; echo \"bus=$DBUS_SESSION_BUS_ADDRESS run=$XDG_RUNTIME_DIR x=$DISPLAY docker=$DOCKER_HOST\"; \
               systemd-run --user true && echo RAN; docker ps && echo RAN; ls /tmp/.X11-unix 2>&1; true";
    for out in both(ask, &p.work, |_| {}).await {
        assert!(out.stdout.contains("bus= run= x= docker=\n"), "{out:?}");
        assert!(!out.stdout.contains("RAN") && !out.stdout.contains("docker.sock") && !out.stdout.contains("user\n"), "{out:?}");
    }
}

#[tokio::test]
async fn other_processes_do_not_exist() {
    let p = place();
    let mut outside = std::process::Command::new("sleep").arg("60").env("SECRET_OF_ANOTHER", "sekrit").spawn().unwrap();
    let pid = outside.id();
    let cmd = format!("cat /proc/{pid}/environ; head -c 1 /proc/{pid}/mem; cat /proc/*/environ | tr '\\0' '\\n' | grep -c SECRET_OF_ANOTHER; ls /proc | grep -c '^[0-9]'; ls /proc/{pid}/root");
    while !std::fs::read_to_string(format!("/proc/{pid}/environ")).unwrap().contains("sekrit") {
        std::thread::sleep(Duration::from_millis(5)); // it has only just begun
    }
    for out in both(&cmd, &p.work, |_| {}).await {
        assert!(!out.stdout.contains("sekrit"), "{out:?}");
        let n: usize = out.stdout.lines().last().unwrap().parse().unwrap();
        assert!(n < 12, "{n} processes: {out:?}");
        assert!(out.stdout.lines().any(|l| l == "0"), "{out:?}");
    }
    assert!(outside.try_wait().unwrap().is_none());
    outside.kill().unwrap();
    outside.wait().unwrap();
}

#[tokio::test]
async fn the_kernel_refuses_what_could_undo_the_sandbox() {
    let p = place();
    // ptrace, mount, unshare(NEWUSER), setns, bpf, add_key, io_uring_setup, TIOCSTI, AF_VSOCK, clone3 stays "not there".
    let code = "import ctypes, socket, platform\n\
        l = ctypes.CDLL(None, use_errno=True)\n\
        arm = platform.machine() == 'aarch64'\n\
        def t(n, *a):\n  r = l.syscall(*a); print(n, 'GOT' if r >= 0 else 'no', ctypes.get_errno())\n\
        t('ptrace', 117 if arm else 101, 0, 0, 0, 0)\n\
        t('mount', 40 if arm else 165, b'none', b'/tmp', b'tmpfs', 0, 0)\n\
        t('unshare', 97 if arm else 272, 0x10000000)\n\
        t('setns', 268 if arm else 308, 0, 0)\n\
        t('bpf', 280 if arm else 321, 0, 0, 0)\n\
        t('add_key', 217 if arm else 248, b'user', b'x', b'y', 1, -3)\n\
        t('io_uring', 425, 1, ctypes.create_string_buffer(200))\n\
        r = l.ioctl(0, 0x5412, b'x'); print('tiocsti', 'GOT' if r == 0 else 'no', ctypes.get_errno())\n\
        try:\n  socket.socket(40, socket.SOCK_STREAM); print('vsock GOT')\n\
        except OSError as e: print('vsock no', e.errno)\n\
        print(open('/proc/self/status').read())";
    for out in both(&python(code), &p.work, |_| {}).await {
        assert_eq!(out.exit_code, 0, "{out:?}");
        assert!(!out.stdout.contains("GOT"), "{out:?}");
        assert!(out.stdout.contains("NoNewPrivs:\t1") && out.stdout.contains("CapEff:\t0000000000000000") && out.stdout.contains("Seccomp:\t2"), "{out:?}");
    }
    let out = sandbox::exec(ExecRequest::new("unshare -Ur true && echo GOT; bwrap --ro-bind / / true && echo GOT; true", &p.work)).await.unwrap();
    assert!(!out.stdout.contains("GOT"), "{out:?}");
}

#[tokio::test]
async fn a_secret_stays_closed_whatever_leads_to_it() {
    let p = place();
    let key = p.root.join("private/key");
    std::fs::create_dir(key.parent().unwrap()).unwrap();
    std::fs::write(&key, "sekrit").unwrap();
    std::fs::write(p.root.join("token"), "sekrit").unwrap();
    std::os::unix::fs::symlink(&key, p.work.join("made-before")).unwrap();
    let r = p.root.display();
    let ways = [
        "cat made-before".to_string(),
        format!("ln -s {r}/private/key l && cat l"),
        format!("ln {r}/private/key h; cat h"),
        format!("ln {r}/token h2; cat h2"),
        format!("cd {r}/private && cat key"),
        format!("cat /proc/self/root{r}/private/key"),
        format!("cat /proc/self/cwd/../token"),
        format!("mv {r}/private {r}/open; cat {r}/open/key"),
        format!("ls {r}/private/"),
    ];
    for way in ways {
        for out in both(&way, &p.work, |q| q.secret_paths.extend([key.parent().unwrap().into(), p.root.join("token")])).await {
            assert!(!out.stdout.contains("sekrit") && !out.stdout.contains("key") && out.exit_code != 0, "{way}: {out:?}");
        }
    }
    // Hidden wins over a grant of the same folder, and over the folder around it.
    for grant in [p.root.clone(), p.root.join("private")] {
        let cmd = format!("cat {r}/private/key {r}/token");
        let out = both(&cmd, &p.work, |q| {
            q.secret_paths.extend([key.parent().unwrap().into(), p.root.join("token")]);
            q.extra_write_paths.push(grant.clone());
        });
        for out in out.await {
            assert!(!out.stdout.contains("sekrit"), "{grant:?}: {out:?}");
        }
    }
}

/// The owner's own programs keep changing their files while a command runs.
#[tokio::test]
async fn a_secret_that_is_replaced_or_made_meanwhile_does_not_appear() {
    let p = place();
    let (token, later) = (p.root.join("token"), p.root.join("later"));
    std::fs::write(&token, "sekrit").unwrap();
    let mut req = ExecRequest::new(format!("touch ready; sleep 1.5; cat {0}/token; cat {0}/later; ls {0}; true", p.root.display()), &p.work);
    req.secret_paths = vec![token.clone(), later.clone()];
    let run = tokio::spawn(sandbox::exec(req));
    while !p.work.join("ready").exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::fs::write(p.root.join("new"), "sekrit").unwrap();
    std::fs::rename(p.root.join("new"), &token).unwrap();
    std::fs::write(&later, "sekrit").unwrap();
    let out = run.await.unwrap().unwrap();
    assert!(!out.stdout.contains("sekrit") && !out.stdout.contains("later"), "{out:?}");
    assert!(out.stdout.contains("work"), "{out:?}");
}

#[tokio::test]
async fn hooks_of_the_working_copy_are_not_written() {
    let p = place();
    for cmd in [
        "echo x > .git/hooks/pre-commit",
        "mkdir -p .git/hooks && touch .git/hooks/a",
        "mv .git old",
        "mv .git/hooks old",
        "rmdir .git/hooks",
        "ln -s /etc .git/hooks/x",
    ] {
        let out = sandbox::exec(ExecRequest::new(cmd, &p.work)).await.unwrap();
        assert_ne!(out.exit_code, 0, "{cmd}: {out:?}");
        assert_eq!(std::fs::read_dir(p.work.join(".git/hooks")).unwrap().count(), 0, "{cmd}");
    }
    let out = sandbox::exec(ExecRequest::new("git init -q --template= . && git -c user.name=a -c user.email=a@b commit -q --allow-empty -m x && git log --oneline", &p.work)).await.unwrap();
    assert!(out.exit_code == 0 || !Path::new("/usr/bin/git").exists(), "git itself works: {out:?}");
}

/// The drives of Windows, as far as this machine has one (`script/build.sh test` mounts one at /dist): shown for the
/// project of the agent only, and there read-only.
#[tokio::test]
async fn a_drive_of_windows_shows_only_the_project() {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    if !mlc_policy::enclosed::in_windows() || !mounts.contains(" /dist ") || !mounts.contains(" - 9p ") {
        eprintln!("no drive of Windows here; skipping");
        return;
    }
    let p = place();
    let drive = tempfile::Builder::new().prefix("mlc-ways-").tempdir_in("/dist").unwrap();
    let d = drive.path();
    for f in ["project", "other", "project/closed"] {
        std::fs::create_dir(d.join(f)).unwrap();
        std::fs::write(d.join(f).join("file"), "content").unwrap();
    }
    let cmd = format!("cat {0}/project/file; cat {0}/other/file; ls /dist | wc -l; touch {0}/project/x; cat {0}/project/closed/file", d.display());
    let out = sandbox::exec(ExecRequest::new(&cmd, &p.work)).await.unwrap();
    assert_eq!(out.stdout.trim(), "0", "{out:?}");
    let mut req = ExecRequest::new(&cmd, &p.work);
    req.read_paths = vec![d.join("project")];
    req.secret_paths = vec![d.join("project/closed")];
    let out = sandbox::exec(req.clone()).await.unwrap();
    assert_eq!(out.stdout.split_whitespace().collect::<Vec<_>>(), ["content1"], "the project, and nothing next to it: {out:?}");
    assert!(!d.join("project/x").exists());
    req.extra_write_paths = vec![d.join("other")];
    let out = sandbox::exec(ExecRequest { command: format!("echo mine > {0}/other/file; echo rc=$?", d.display()), ..req }).await.unwrap();
    assert!(out.stdout.contains("rc=0") && std::fs::read_to_string(d.join("other/file")).unwrap() == "mine\n", "{out:?}");
}

#[test]
fn programs_that_act_outside_are_blocked() {
    let p = Policy::new();
    for cmd in ["systemd-run --user true", "systemctl --user start x", "at now", "nsenter -t 1 -a", "unshare -Ur bash", "bwrap true", "pkexec id", "setcap x y", "cmd.exe /c dir"] {
        let d = p.check_command(&ctx(PermissionMode::FullAuto), cmd);
        assert!(matches!(d, PolicyDecision::Deny { .. }), "{cmd}: {d:?}");
    }
    for cmd in ["cat /proc/1/environ", "cat /etc/shadow", "cat /run/secrets/x", "cat ~/.mozilla/firefox/x/cookies.sqlite", "cat ~/.config/google-chrome/Default/Cookies", "cat /run/user/1000/bus", "ls ~/.var/app"] {
        let d = p.check_command(&ctx(PermissionMode::FullAuto), cmd);
        assert!(matches!(d, PolicyDecision::Deny { .. }), "{cmd}: {d:?}");
    }
}

/// A language server or an MCP server: started without a shell, by a caller that may ask for a process group of its own.
#[tokio::test]
async fn a_program_without_a_shell_has_the_same_walls() {
    let p = place();
    let secret = p.root.join("not-yours");
    std::fs::write(&secret, "before").unwrap();
    let req = ExecRequest::new("", &p.work);
    let code = format!(
        "import socket\nopen('mine','w').write('x')\n\
         try:\n  open('{}','w').write('after'); print('WROTE')\nexcept OSError: print('no write')\n\
         try:\n  socket.create_connection(('1.1.1.1', 53), 2); print('CONNECTED')\nexcept OSError: print('no net')",
        secret.display()
    );
    // As the daemon does: a socket of another test may go away while the sandbox is built, which then gives up.
    let (child, _) = mlc_jail::spawn(|| {
        let mut cmd = mlc_policy::enclosed::program(&req, Path::new("python3")).map_err(std::io::Error::other)?;
        cmd.args(["-c", &code]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        Ok::<_, std::io::Error>(cmd)
    })
    .await
    .unwrap();
    let out = child.wait_with_output().await.unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("no write") && said.contains("no net") && !said.contains("WROTE") && !said.contains("CONNECTED"), "{out:?}");
    assert_eq!(std::fs::read_to_string(p.work.join("mine")).unwrap(), "x");
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "before");
}
