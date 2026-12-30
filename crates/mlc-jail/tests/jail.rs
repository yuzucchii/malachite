//! What the parts of a `Jail` mean, seen from inside. That the sandbox holds is examined in `src/probe.rs`.
#![cfg(target_os = "linux")]

use mlc_jail::{never_started, signal_inside, Folder, Jail, Lent, INSIDE, TRIES};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Outside `/tmp`, which is another one inside.
fn dir() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::Builder::new().prefix("mlc-jail-").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let p = t.path().canonicalize().unwrap();
    std::fs::create_dir(p.join("work")).unwrap();
    (t, p)
}

fn sh(jail: &Jail, script: &str) -> Output {
    let mut out = None;
    for _ in 0..TRIES {
        let o = jail.command("/bin/sh").unwrap().args(["-c", script]).stdin(Stdio::null()).output().unwrap();
        let again = never_started(&String::from_utf8_lossy(&o.stderr));
        out = Some(o);
        if !again {
            break;
        }
    }
    out.unwrap()
}

fn said(o: &Output) -> String { String::from_utf8_lossy(&o.stdout).into_owned() }

fn jail(root: &Path) -> Jail { Jail { cwd: root.join("work"), write: vec![root.join("work")], tmp: Some(root.join("tmp")), ..Jail::default() } }

#[test]
fn a_folder_shows_the_chosen_entries() {
    let (_t, r) = dir();
    let c = r.join("config");
    std::fs::create_dir_all(c.join("state")).unwrap();
    std::fs::create_dir_all(c.join("ide")).unwrap();
    std::fs::write(c.join("ide/lock"), "sekrit").unwrap();
    std::fs::write(c.join("settings.json"), "{}").unwrap();
    std::fs::write(c.join("history"), "").unwrap();
    std::fs::write(c.join(".credentials.json"), "sekrit").unwrap();
    let f = Folder { at: c.clone(), from: c.clone(), write: vec!["state".into(), "history".into()], hide: vec!["ide".into(), ".credentials*".into()], whole: false };
    let j = Jail { folders: vec![f], ..jail(&r) };
    let d = c.display();
    let o = sh(&j, &format!("cat {d}/settings.json; echo a > {d}/state/a && echo b >> {d}/history && echo ok; cat {d}/ide/lock {d}/.credentials.json; for f in settings.json new state2/x; do echo x > {d}/$f && echo WROTE; done; mv {d}/state {d}/old && echo WROTE; true"));
    assert_eq!(said(&o), "{}ok\n", "{o:?}");
    assert!(c.join("state/a").is_file() && std::fs::read_to_string(c.join("history")).unwrap() == "b\n");
}

/// The folder of `codex`: one of Malachite, in which only the login is the owner's.
#[test]
fn a_file_is_lent_into_another_folder() {
    let (_t, r) = dir();
    let (theirs, own) = (r.join("theirs"), r.join("own"));
    std::fs::create_dir_all(&theirs).unwrap();
    std::fs::create_dir_all(&own).unwrap();
    for (n, text) in [("auth.json", "old"), ("config.toml", "theirs"), ("talks", "sekrit")] {
        std::fs::write(theirs.join(n), text).unwrap();
    }
    let at = Path::new(INSIDE).join("cli");
    let lend = |n: &str, write| Lent { at: at.join(n), from: theirs.join(n), write };
    let j = Jail {
        folders: vec![Folder { at: at.clone(), from: own.clone(), write: vec!["*".into()], hide: vec![], whole: true }],
        lent: vec![lend("auth.json", true), lend("config.toml", false), lend("missing", true)],
        hide: vec![theirs.clone()],
        ..jail(&r)
    };
    let script = format!("cd {0} && cat auth.json config.toml; echo new > auth.json; echo x > config.toml; echo x > session; ls; cat {1}/talks; true", at.display(), theirs.display());
    let o = sh(&j, &script);
    assert_eq!(said(&o), "oldtheirsauth.json\nconfig.toml\nsession\n", "{o:?}");
    let has = |p: &Path, n: &str| std::fs::read_to_string(p.join(n)).unwrap_or_default();
    assert_eq!((has(&theirs, "auth.json").as_str(), has(&theirs, "config.toml").as_str()), ("new\n", "theirs"));
    // What stays behind are the empty files over which the lent ones lay.
    assert_eq!((has(&own, "auth.json").as_str(), has(&own, "session").as_str()), ("", "x\n"));
}

/// A place that is not shown is no folder to work in, and naming it does not open it.
#[test]
fn a_working_folder_that_is_not_shown_is_refused() {
    let (_t, r) = dir();
    let elsewhere = tempfile::tempdir().unwrap();
    let e = Jail { cwd: elsewhere.path().into(), ..jail(&r) }.command("/bin/true").unwrap_err();
    assert!(e.0.contains("is closed to agents"), "{e}");
}

/// The folder with the login of Claude Code: files are replaced in it by a rename, and nothing else of it is seen.
#[test]
fn a_whole_folder_lets_one_file_be_replaced() {
    let (_t, r) = dir();
    let login = r.join("account");
    std::fs::create_dir_all(login.join("projects")).unwrap();
    std::fs::write(login.join("projects/talk"), "sekrit").unwrap();
    std::fs::write(login.join(".credentials.json"), "old").unwrap();
    std::fs::write(login.join("settings.json"), "sekrit").unwrap();
    let at = PathBuf::from(INSIDE).join("login");
    let f = Folder { at: at.clone(), from: login.clone(), write: vec![".credentials.json".into()], hide: vec![], whole: true };
    let j = Jail { folders: vec![f], hide: vec![login.clone()], ..jail(&r) };
    let d = at.display();
    let o = sh(&j, &format!(
        "cat {d}/.credentials.json; mkdir {d}/.lock && echo new > {d}/.credentials.json.tmp && mv {d}/.credentials.json.tmp {d}/.credentials.json && rmdir {d}/.lock && echo ' ok'; \
         cat {d}/projects/talk {d}/settings.json {0}/settings.json {0}/.credentials.json; mv {d}/settings.json {d}/x && echo MOVED; echo x > {d}/settings.json && echo WROTE; true", login.display()));
    assert_eq!(said(&o), "old ok\n", "{o:?}");
    assert_eq!(std::fs::read_to_string(login.join(".credentials.json")).unwrap(), "new\n");
    assert_eq!(std::fs::read_to_string(login.join("settings.json")).unwrap(), "sekrit");
}

#[test]
fn one_file_of_a_hidden_place_can_be_revealed() {
    let (_t, r) = dir();
    let cloud = r.join("cloud");
    std::fs::create_dir(&cloud).unwrap();
    std::fs::write(cloud.join("adc.json"), "for the runner").unwrap();
    std::fs::write(cloud.join("other.db"), "sekrit").unwrap();
    let j = Jail { hide: vec![cloud.clone()], reveal: vec![cloud.join("adc.json")], ..jail(&r) };
    let o = sh(&j, &format!("cat {0}/adc.json; ls {0}; cat {0}/other.db; echo x > {0}/adc.json", cloud.display()));
    assert_eq!(said(&o), "for the runner", "{o:?}");
}

#[test]
fn frozen_wins_over_writable_and_hidden_over_all() {
    let (_t, r) = dir();
    for d in ["work/skill", "work/secret"] {
        std::fs::create_dir(r.join(d)).unwrap();
        std::fs::write(r.join(d).join("f"), "content").unwrap();
    }
    let mut j = jail(&r);
    j.write.extend([r.join("work/skill"), r.join("work/secret")]);
    j.read.push(r.join("work/secret"));
    j.freeze.push(r.join("work/skill"));
    j.hide.push(r.join("work/secret"));
    let o = sh(&j, "echo x > skill/f && echo WROTE; cat skill/f; cat secret/f; echo x > new && echo ok");
    assert_eq!(said(&o), "contentok\n", "{o:?}");
}

/// `/tmp` inside is the private folder, and what is granted in the real one is there too.
#[test]
fn the_shared_tmp_is_not_shown() {
    let (_t, r) = dir();
    let shared = tempfile::Builder::new().prefix("mlcj").tempdir_in("/tmp").unwrap();
    std::fs::write(shared.path().join("f"), "granted").unwrap();
    let other = tempfile::Builder::new().prefix("mlcj").tempdir_in("/tmp").unwrap();
    let mut j = jail(&r);
    j.write.push(shared.path().into());
    let o = sh(&j, &format!("cat {}/f; ls -d {} ; echo x > /tmp/mine; ls {}/tmp/mine", shared.path().display(), other.path().display(), r.display()));
    assert_eq!(said(&o), format!("granted{}/tmp/mine\n", r.display()), "{o:?}");
}

/// A signal for the program, as `claude` gets one to stop a turn, and not for what stands around it.
#[test]
fn a_signal_reaches_the_program_inside() {
    let (_t, r) = dir();
    let ready = r.join("work/ready");
    for all in [false, true] {
        let mut child = started(&r, "trap 'exit 7' INT; echo ready > ready; while :; do sleep 0.05; done", &ready);
        assert!(signal_inside(child.id(), libc::SIGINT, all));
        assert_eq!(child.wait().unwrap().code(), Some(7));
        std::fs::remove_file(&ready).unwrap();
    }
    assert!(!signal_inside(u32::MAX - 1, 0, false));
}

/// A program that has made the file `sign`; see [`never_started`] for the tries.
fn started(r: &Path, script: &str, sign: &Path) -> std::process::Child {
    for _ in 0..TRIES {
        let mut child = jail(r).command("/bin/bash").unwrap().args(["-c", script]).spawn().unwrap();
        let mut ended = false;
        until("it runs", || {
            ended = child.try_wait().unwrap().is_some();
            ended || sign.exists()
        });
        if sign.exists() {
            return child;
        }
    }
    panic!("it did not start");
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn runs(args: &str) -> bool {
    let o = Command::new("ps").args(["-eo", "stat=,args="]).output().unwrap();
    String::from_utf8_lossy(&o.stdout).lines().any(|l| l.ends_with(args) && !l.starts_with('Z'))
}

/// A server that a command leaves in the background goes on, as on macOS; the end of its group ends it, whatever it did to
/// get away.
#[test]
fn what_is_left_in_the_background() {
    let (_t, r) = dir();
    let mut child = started(&r, "setsid sleep 77.25 >/dev/null 2>&1 & touch done", &r.join("work/done"));
    let group = child.id() as i32;
    assert!(child.wait().unwrap().success());
    std::thread::sleep(Duration::from_millis(200));
    let left = runs("sleep 77.25");
    // SAFETY: the group of our own child; its number is not given again while a member lives.
    unsafe { libc::killpg(group, libc::SIGKILL) };
    until("nothing is left", || !runs("sleep 77.25"));
    eprintln!("left in the background after the command: {left}");
    assert!(left);
}

/// `/bin/sudo` and the like keep their bit on the disk and gain nothing.
#[test]
fn setuid_programs_gain_nothing() {
    let (_t, r) = dir();
    let p = r.join("work/id");
    std::fs::copy("/usr/bin/id", &p).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o4755)).unwrap();
    let o = sh(&jail(&r), "./id -u; grep NoNewPrivs /proc/self/status");
    let me = unsafe { libc::getuid() };
    assert_eq!(said(&o), format!("{me}\nNoNewPrivs:\t1\n"), "{o:?}");
}
