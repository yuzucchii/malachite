//! sub-zero as a systemd service (Linux): `malachite.service`, either of the user who installs it or of the system, which
//! then runs it as an ordinary user ([`Kind`]).
//!
//! Install is always an explicit user action (`mlc subzero install`, or an installer run as root). What we ask systemd
//! goes through the internal [`Systemctl`] trait, so the command sequences are unit-tested without the real tool.

use crate::tools::{Output, run_with_timeout, write_atomic};
use anyhow::{Context, bail};
use mlc_protocol::service::{Account, Kind, UNIT, account, unit_file, user_unit_in};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// How long systemd gives sub-zero to end everything, before it kills what is left. Sub-zero needs up to 20 s when nothing
/// ends by itself: the app 2, its daemons 5, their processes 7, fired commands 3, its own threads 2.
const STOP_TIMEOUT_S: u64 = 30;
/// A call that stops sub-zero may take that long, and some for systemd itself.
const STOPPING: Duration = Duration::from_secs(STOP_TIMEOUT_S + 30);
/// Every other call.
const QUICK: Duration = Duration::from_secs(20);

pub const NO_SYSTEMD: &str = "this system does not run systemd, so nothing can start sub-zero by itself: \
    start `subzero run` and leave it running, then `mlc` works";

/// Is systemd the init system here? What `sd_booted(3)` looks at.
pub fn booted() -> bool { Path::new("/run/systemd/system").is_dir() }

/// Did systemd start this process itself? (Our environment reaches the agents, so the number has to be ours.)
pub fn started_by_systemd() -> bool {
    std::env::var("SYSTEMD_EXEC_PID").is_ok_and(|v| v.parse() == Ok(std::process::id()))
}

// ── the unit ──

/// What differs between two of our units.
#[derive(Clone, Debug)]
pub struct Unit {
    pub subzero: PathBuf,
    /// Written into the unit; `None` where `env_file` says it.
    pub home: Option<PathBuf>,
    pub scope: Scope,
}

#[derive(Clone, Debug)]
pub enum Scope {
    User,
    System { user: String, env_file: Option<PathBuf> },
}

impl Scope {
    fn kind(&self) -> Kind {
        match self {
            Scope::User => Kind::User,
            Scope::System { .. } => Kind::System,
        }
    }
}

/// Settings of this machine, made by hand: beside the installer's file, which each update writes again.
fn local_env(env_file: &Path) -> PathBuf {
    let mut p = env_file.as_os_str().to_owned();
    p.push(".local");
    p.into()
}

/// In a unit `%` starts a placeholder.
fn percent(p: &Path) -> String { p.to_string_lossy().replace('%', "%%") }
fn quoted(s: &str) -> String { format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")) }

/// The unit's text. Why each line that is not plain:
/// * `KillMode=mixed`: sub-zero alone is asked to end and stops the others in order; whatever is left when it is gone is
///   killed, also what left its process group. After `TimeoutStopSec` all of it is.
/// * `StartLimitIntervalSec=0`: systemd never gives up starting it, like launchd.
/// * `OOMPolicy=continue`: when memory runs out and the kernel ends a compiler, the others go on.
/// * `LimitNICE=+0`: sub-zero may take back the lower priority it gave a process.
pub fn unit_text(u: &Unit) -> String {
    let mut service = String::new();
    let after = match &u.scope {
        Scope::User => "",
        Scope::System { user, env_file } => {
            service += &format!("User={user}\n");
            if let Some(f) = env_file {
                service += &format!("EnvironmentFile={}\nEnvironmentFile=-{}\n", percent(f), percent(&local_env(f)));
            }
            "After=network.target\n"
        }
    };
    if let Some(home) = &u.home {
        service += &format!("Environment={}\n", quoted(&format!("MLC_HOME={}", percent(home))));
    }
    let wanted_by = match u.scope {
        Scope::User => "default.target",
        Scope::System { .. } => "multi-user.target",
    };
    format!(
        "# Written by `subzero install`, which writes it again. Your own settings: `{edit}`.\n\
         [Unit]\n\
         Description=Malachite (sub-zero)\n\
         {after}\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         Type=exec\n\
         {service}\
         ExecStart={subzero} run\n\
         Restart=always\n\
         RestartSec=2\n\
         KillMode=mixed\n\
         TimeoutStopSec={STOP_TIMEOUT_S}\n\
         OOMPolicy=continue\n\
         LimitNICE=+0\n\
         \n\
         [Install]\n\
         WantedBy={wanted_by}\n",
        subzero = quoted(&percent(&u.subzero)),
        edit = if u.scope.kind() == Kind::User { "systemctl --user edit malachite" } else { "systemctl edit malachite" },
    )
}

/// The path to start sub-zero by. Where an installer keeps each version in a folder of its own and `current` beside them
/// points to the one in use, that is the path through `current`: the next update removes this version's folder.
pub fn stable_binary(exe: &Path) -> PathBuf {
    let stable = || {
        let (dir, name) = (exe.parent()?, exe.file_name()?);
        let current = dir.parent()?.join("current");
        let link = fs::symlink_metadata(&current).ok()?.is_symlink();
        (link && fs::canonicalize(&current).ok()? == dir).then(|| current.join(name))
    };
    stable().unwrap_or_else(|| exe.to_path_buf())
}

// ── install ──

/// A new unit, and systemd told about it. `false`: it was there and running already, and stays as it is.
pub fn install(u: &Unit) -> anyhow::Result<bool> {
    let text = checked_text(u)?;
    install_with(&System, u.scope.kind(), &unit_file(u.scope.kind()), &text)
}

fn checked_text(u: &Unit) -> anyhow::Result<String> {
    let env_file = match &u.scope {
        Scope::System { env_file, .. } => env_file.as_ref(),
        Scope::User => None,
    };
    for p in [Some(&u.subzero), u.home.as_ref(), env_file].into_iter().flatten() {
        if !p.is_absolute() || p.to_str().is_none_or(|s| s.contains(char::is_control)) {
            bail!("a systemd unit cannot name {p:?}: it needs an absolute path without special characters");
        }
    }
    Ok(unit_text(u))
}

/// Stop sub-zero and everything it runs, and remove the unit.
pub fn uninstall(kind: Kind) -> anyhow::Result<()> { uninstall_with(&System, kind, &unit_file(kind)) }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub running: bool,
    pub pid: Option<u32>,
}

/// What systemd says about the installed unit.
pub fn status(kind: Kind) -> Status { status_with(&System, kind) }

/// Does a service of this user run when they are not logged in?
pub fn lingers() -> bool {
    // SAFETY: getuid never fails.
    let me = unsafe { libc::getuid() }.to_string();
    run_with_timeout(Command::new("loginctl").args(["show-user", &me, "--property=Linger", "--value"]), QUICK)
        .is_ok_and(|o| o.stdout.trim() == "yes")
}

/// What `subzero install --system` was told.
#[derive(Clone, Debug)]
pub struct SystemRequest {
    pub user: String,
    pub env_file: Option<PathBuf>,
    /// `--home`.
    pub home: Option<PathBuf>,
}

/// Checked, and what follows from it.
#[derive(Clone, Debug)]
pub struct SystemPlan {
    pub account: Account,
    pub home: PathBuf,
    pub socket: PathBuf,
    /// The unit has to name `home`, for no file does.
    pub home_in_unit: bool,
}

impl SystemRequest {
    pub fn plan(&self) -> anyhow::Result<SystemPlan> {
        let account = account(&self.user).with_context(|| format!("there is no user {:?} on this system", self.user))?;
        self.plan_for(account)
    }

    fn plan_for(&self, account: Account) -> anyhow::Result<SystemPlan> {
        for p in [&self.env_file, &self.home].into_iter().flatten().filter(|p| !p.is_absolute()) {
            bail!("{} must be an absolute path", p.display());
        }
        if account.uid == 0 {
            bail!("sub-zero and the agents must not run as root: name an ordinary user with --user");
        }
        let own = user_unit_in(&account.home.join(".config"));
        if own.exists() {
            bail!("{} has a service of their own ({}): remove it first with `mlc subzero uninstall` as that user", self.user, own.display());
        }
        let mut env = String::new();
        if let Some(f) = &self.env_file {
            env = fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
            // Read last, as systemd does: it wins.
            if let Ok(local) = fs::read_to_string(local_env(f)) {
                env = format!("{env}\n{local}");
            }
        }
        let from_env = env_value(&env, "MLC_HOME").map(PathBuf::from);
        if let (Some(a), Some(b)) = (&self.home, &from_env)
            && a != b
        {
            bail!("--home says {}, but the file of --env-file says MLC_HOME={}", a.display(), b.display());
        }
        let home_in_unit = from_env.is_none();
        let home = from_env.or_else(|| self.home.clone()).unwrap_or_else(|| account.home.join(".local/share/malachite"));
        let socket = env_value(&env, "MLC_SUBZERO_SOCKET").map_or_else(|| home.join("subzero.sock"), PathBuf::from);
        Ok(SystemPlan { account, home, socket, home_in_unit })
    }
}

/// The value of `key` in a file for `EnvironmentFile=`: the last one counts, quotes around it do not belong to it.
fn env_value(text: &str, key: &str) -> Option<String> {
    let value = text.lines().rev().find_map(|l| {
        let (k, v) = l.trim().split_once('=')?;
        (k.trim_end() == key).then_some(v.trim())
    })?;
    let inner = ['"', '\''].iter().find_map(|&q| value.strip_prefix(q)?.strip_suffix(q));
    Some(inner.unwrap_or(value).to_string()).filter(|v| !v.is_empty())
}

/// Make the data folder if the user cannot do that themselves, because it belongs into a folder of root's. Everything in
/// it they then write as themselves.
pub fn make_home(home: &Path, account: &Account) -> anyhow::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let Some(parent) = home.parent().filter(|_| !home.exists()) else { return Ok(()) };
    let there = parent.ancestors().find(|p| p.exists()).unwrap_or(Path::new("/"));
    if fs::metadata(there)?.uid() != 0 {
        return Ok(());
    }
    let make = || {
        fs::create_dir_all(parent)?;
        fs::DirBuilder::new().mode(0o700).create(home)?;
        std::os::unix::fs::lchown(home, Some(account.uid), Some(account.gid))
    };
    make().with_context(|| format!("creating {}", home.display()))
}

// ───────────────────────────── internals ─────────────────────────────

/// How `systemctl` is run (the real one, or a recorder in tests).
trait Systemctl {
    fn run(&self, kind: Kind, args: &[&str], timeout: Duration) -> io::Result<Output>;
}

struct System;

impl Systemctl for System {
    fn run(&self, kind: Kind, args: &[&str], timeout: Duration) -> io::Result<Output> {
        let mut cmd = Command::new("systemctl");
        if kind == Kind::User {
            cmd.arg("--user");
            // Without a login of its own (`su`, `docker exec`) a shell does not know where the user's systemd listens.
            // SAFETY: getuid never fails.
            let dir = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
            if std::env::var_os("XDG_RUNTIME_DIR").is_none() && dir.is_dir() {
                cmd.env("XDG_RUNTIME_DIR", dir);
            }
        }
        run_with_timeout(cmd.args(args), timeout)
    }
}

fn call(sc: &dyn Systemctl, kind: Kind, args: &[&str], timeout: Duration) -> anyhow::Result<()> {
    let what = format!("systemctl {}{}", if kind == Kind::User { "--user " } else { "" }, args.join(" "));
    let out = sc.run(kind, args, timeout).with_context(|| format!("running `{what}`"))?;
    if !out.success {
        bail!("`{what}` failed: {}", out.text());
    }
    Ok(())
}

fn install_with(sc: &dyn Systemctl, kind: Kind, file: &Path, text: &str) -> anyhow::Result<bool> {
    // Before anything is written: a unit that systemd never hears of would look installed.
    call(sc, kind, &["show", "--property=Version"], QUICK).context(match kind {
        Kind::User => "cannot reach the systemd of this user: log in as the user itself, not through `su` or `sudo`",
        Kind::System => "cannot reach systemd",
    })?;
    let changed = fs::read_to_string(file).ok().as_deref() != Some(text);
    if changed {
        let dir = file.parent().context("a unit is in a folder")?;
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        write_atomic(file, text).with_context(|| format!("writing {}", file.display()))?;
    }
    call(sc, kind, &["daemon-reload"], QUICK)?;
    call(sc, kind, &["enable", UNIT], QUICK)?;
    // An installer calls this after it changed the programs, so theirs always starts again.
    if kind == Kind::User && !changed && status_with(sc, kind).running {
        return Ok(false);
    }
    call(sc, kind, &["restart", UNIT], STOPPING)?;
    Ok(true)
}

fn uninstall_with(sc: &dyn Systemctl, kind: Kind, file: &Path) -> anyhow::Result<()> {
    call(sc, kind, &["disable", "--now", UNIT], STOPPING)?;
    fs::remove_file(file).with_context(|| format!("removing {}", file.display()))?;
    call(sc, kind, &["daemon-reload"], QUICK)?;
    // Only cleans up a remembered failure; without one it says so and fails.
    let _ = sc.run(kind, &["reset-failed", UNIT], QUICK);
    Ok(())
}

fn status_with(sc: &dyn Systemctl, kind: Kind) -> Status {
    let Ok(out) = sc.run(kind, &["show", UNIT, "--property=ActiveState,MainPID"], QUICK) else { return Status::default() };
    let value = |key: &str| out.stdout.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
    Status {
        running: value("ActiveState") == Some("active"),
        pid: value("MainPID").and_then(|p| p.parse().ok()).filter(|&p| p > 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Records calls; answers from a closure. Never runs systemctl.
    struct Fake<F: Fn(&[&str]) -> Output> {
        calls: RefCell<Vec<String>>,
        answer: F,
    }
    impl<F: Fn(&[&str]) -> Output> Systemctl for Fake<F> {
        fn run(&self, kind: Kind, args: &[&str], _: Duration) -> io::Result<Output> {
            self.calls.borrow_mut().push(format!("{kind:?} {}", args.join(" ")));
            Ok((self.answer)(args))
        }
    }
    fn fake<F: Fn(&[&str]) -> Output>(answer: F) -> Fake<F> { Fake { calls: RefCell::default(), answer } }
    fn ok(stdout: &str) -> Output { Output { success: true, code: Some(0), stdout: stdout.into(), stderr: String::new() } }
    fn fail(stderr: &str) -> Output { Output { success: false, code: Some(1), stderr: stderr.into(), ..Output::default() } }

    #[test]
    fn the_unit_of_a_user() {
        let u = Unit { subzero: "/opt/my \"apps\"/100%/subzero".into(), home: Some("/home/a b/data".into()), scope: Scope::User };
        assert_eq!(
            unit_text(&u),
            r#"# Written by `subzero install`, which writes it again. Your own settings: `systemctl --user edit malachite`.
[Unit]
Description=Malachite (sub-zero)
StartLimitIntervalSec=0

[Service]
Type=exec
Environment="MLC_HOME=/home/a b/data"
ExecStart="/opt/my \"apps\"/100%%/subzero" run
Restart=always
RestartSec=2
KillMode=mixed
TimeoutStopSec=30
OOMPolicy=continue
LimitNICE=+0

[Install]
WantedBy=default.target
"#
        );
    }

    #[test]
    fn the_unit_of_the_system() {
        let scope = Scope::System { user: "malachite".into(), env_file: Some("/etc/malachite/env".into()) };
        let text = unit_text(&Unit { subzero: "/opt/malachite/current/subzero".into(), home: None, scope });
        assert_eq!(
            text,
            r#"# Written by `subzero install`, which writes it again. Your own settings: `systemctl edit malachite`.
[Unit]
Description=Malachite (sub-zero)
After=network.target
StartLimitIntervalSec=0

[Service]
Type=exec
User=malachite
EnvironmentFile=/etc/malachite/env
EnvironmentFile=-/etc/malachite/env.local
ExecStart="/opt/malachite/current/subzero" run
Restart=always
RestartSec=2
KillMode=mixed
TimeoutStopSec=30
OOMPolicy=continue
LimitNICE=+0

[Install]
WantedBy=multi-user.target
"#
        );
        assert_eq!(mlc_protocol::service::user_of(&text), Some("malachite"));
    }

    #[test]
    fn a_unit_names_only_plain_absolute_paths() {
        let unit = |home: &str| Unit { subzero: "/a/subzero".into(), home: Some(home.into()), scope: Scope::User };
        assert!(checked_text(&unit("/data")).is_ok());
        assert!(checked_text(&unit("data")).is_err());
        assert!(checked_text(&unit("/data\nExecStartPre=/bin/x")).is_err());
    }

    #[test]
    fn the_path_goes_through_current() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for v in ["v-1", "v-2"] {
            fs::create_dir(root.join(v)).unwrap();
            fs::write(root.join(v).join("subzero"), "x").unwrap();
        }
        let exe = root.join("v-1/subzero");
        assert_eq!(stable_binary(&exe), exe, "there is no `current`");
        std::os::unix::fs::symlink("v-1", root.join("current")).unwrap();
        assert_eq!(stable_binary(&exe), root.join("current/subzero"));
        assert_eq!(stable_binary(&root.join("v-2/subzero")), root.join("v-2/subzero"), "`current` is another version");
    }

    #[test]
    fn install_starts_it_and_leaves_a_running_one_of_the_user_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("systemd/user").join(UNIT);
        let sc = fake(|a| if a[0] == "show" { ok("ActiveState=active\nMainPID=7\n") } else { ok("") });
        assert!(install_with(&sc, Kind::User, &file, "one").unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "one");
        assert_eq!(*sc.calls.borrow(), ["User show --property=Version", "User daemon-reload", "User enable malachite.service", "User restart malachite.service"]);
        assert!(!install_with(&sc, Kind::User, &file, "one").unwrap(), "the same again");
        assert!(sc.calls.borrow().last().unwrap().contains("show"));
        assert!(install_with(&sc, Kind::User, &file, "two").unwrap(), "a new unit");
        // The programs behind the same unit are new.
        assert!(install_with(&sc, Kind::System, &file, "two").unwrap());
        assert_eq!(sc.calls.borrow().last().unwrap(), "System restart malachite.service");
    }

    #[test]
    fn install_says_what_systemd_said() {
        let tmp = tempfile::tempdir().unwrap();
        let sc = fake(|_| fail("Failed to connect to bus: No medium found"));
        let file = tmp.path().join(UNIT);
        let e = install_with(&sc, Kind::User, &file, "x").unwrap_err();
        let e = format!("{e:#}");
        assert!(e.contains("log in as the user") && e.contains("connect to bus"), "{e}");
        assert!(!file.exists(), "nothing looks installed");
    }

    #[test]
    fn uninstall_stops_it_before_the_unit_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(UNIT);
        fs::write(&file, "x").unwrap();
        let there = file.clone();
        let sc = fake(move |a| {
            assert_eq!(there.exists(), a[0] == "disable");
            if a[0] == "reset-failed" { fail("not loaded") } else { ok("") }
        });
        uninstall_with(&sc, Kind::System, &file).unwrap();
        assert_eq!(sc.calls.borrow()[0], "System disable --now malachite.service");
        assert!(!file.exists());
        // It cannot be stopped: the unit stays, so that one can try again.
        fs::write(&file, "x").unwrap();
        assert!(uninstall_with(&fake(|_| fail("no")), Kind::System, &file).is_err());
        assert!(file.exists());
    }

    #[test]
    fn reads_the_state() {
        let st = |s: &'static str| status_with(&fake(move |_| ok(s)), Kind::User);
        assert_eq!(st("MainPID=42\nActiveState=active\n"), Status { running: true, pid: Some(42) });
        assert_eq!(st("ActiveState=activating\nMainPID=0\n"), Status { running: false, pid: None });
        assert_eq!(status_with(&fake(|_| fail("no bus")), Kind::User), Status::default());
    }

    #[test]
    fn plans_a_service_of_the_system() {
        let tmp = tempfile::tempdir().unwrap();
        let env = tmp.path().join("env");
        let who = |uid| Account { uid, gid: uid, home: tmp.path().join("home") };
        let mut r = SystemRequest { user: "malachite".into(), env_file: Some(env.clone()), home: None };
        assert!(r.plan_for(who(1000)).is_err(), "the file must be there");
        fs::write(&env, "# MLC_HOME=/no\nPATH=/x:/y\nMLC_HOME=\"/data\"\n").unwrap();
        let p = r.plan_for(who(1000)).unwrap();
        assert_eq!((p.home.as_path(), p.socket.as_path(), p.home_in_unit), (Path::new("/data"), Path::new("/data/subzero.sock"), false));
        // Made by hand on this machine: it wins.
        fs::write(tmp.path().join("env.local"), "MLC_HOME=/big disk\nMLC_SUBZERO_SOCKET='/run/x.sock'\n").unwrap();
        let p = r.plan_for(who(1000)).unwrap();
        assert_eq!((p.home.as_path(), p.socket.as_path()), (Path::new("/big disk"), Path::new("/run/x.sock")));
        r.home = Some("/other".into());
        assert!(r.plan_for(who(1000)).is_err(), "two folders");
        r.env_file = None;
        let p = r.plan_for(who(1000)).unwrap();
        assert!(p.home_in_unit && p.home == Path::new("/other"));
        r.home = None;
        assert_eq!(r.plan_for(who(1000)).unwrap().home, tmp.path().join("home/.local/share/malachite"));
        assert!(r.plan_for(who(0)).is_err(), "never as root");
        let own = user_unit_in(&tmp.path().join("home/.config"));
        fs::create_dir_all(own.parent().unwrap()).unwrap();
        fs::write(&own, "").unwrap();
        assert!(r.plan_for(who(1000)).is_err(), "never two for one user");
    }
}
