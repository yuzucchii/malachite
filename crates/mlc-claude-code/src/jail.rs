//! The confinement of the `claude` process tree on Linux: what [`claude_profile`](crate::sandbox::claude_profile) says to
//! Seatbelt, said to [`mlc_jail`].
//!
//! Claude Code replaces its login by a rename: a new file beside it, then the new name over the old one. That needs a folder
//! it can write in, and the folder of the login also holds what must stay shut (`settings.json` with its hooks, commands,
//! skills, plugins). So it is shown twice:
//!
//! * at its own place, *rebuilt*: every entry read-only, the session state writable, `ide` empty;
//! * at [`LOGIN_INSIDE`], as `CLAUDE_SECURESTORAGE_CONFIG_DIR`, *whole*: writable, and every entry but the login covered.
//!   What must not come into being there is made beforehand, empty, because only what exists can be covered ([`fill`]).
//!
//! A cover goes away when a program outside replaces the file under it. [`Watch`] notices: `claude` is then ended, and the
//! next turn starts it again with fresh covers.
//!
//! With [`ACCOUNT_DIR_ENV`] the login is that of another folder, and everything else is Malachite's own (`$MLC_HOME/claude`).

use crate::sandbox::{needed_by_claude, safe_root, ClaudeSandbox, CLAUDE_STATE_DIRS};
use mlc_jail::{Folder, Jail, Refused, INSIDE};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The folder whose Claude login is used, when it is not that of this Linux user: in WSL `/mnt/c/Users/<name>/.claude`.
pub const ACCOUNT_DIR_ENV: &str = "MLC_CLAUDE_ACCOUNT_DIR";

/// Where the folder with the login is found inside.
pub const LOGIN_INSIDE: &str = "/run/malachite/claude-login";

const LOGIN: &str = ".credentials.json";
/// What Claude Code makes in the folder of the login: the login, its new version, and a folder as a lock.
const LOGIN_NAMES: &[&str] = &[".credentials*", ".storage-write.lock"];

/// Entries that make a program of the owner run something, or that hold secrets, and the content of an empty one (`None`: a
/// folder). Claude Code reads them too, and complains about one without the parts it expects.
const GUARDED: &[(&str, Option<&str>)] = &[
    ("settings.json", Some("{}\n")),
    ("settings.local.json", Some("{}\n")),
    (".claude.json", Some("{}\n")),
    (".mcp.json", Some("{\"mcpServers\": {}}\n")),
    ("keybindings.json", Some("{\"bindings\": []}\n")),
    ("CLAUDE.md", Some("")),
    ("CLAUDE.local.md", Some("")),
    ("commands", None),
    ("agents", None),
    ("skills", None),
    ("plugins", None),
    ("hooks", None),
    ("rules", None),
    ("output-styles", None),
    ("ide", None),
];

/// Claude Code writes these all the time, and they say nothing.
const HARMLESS: &[&str] = &[".credentials", ".storage-write.lock", ".last-", "stats-cache.json", "policy-limits.json", "remote-settings.json"];

struct Places {
    config: PathBuf,
    login: PathBuf,
    /// `config` is Malachite's own, and `login` somebody else's.
    own: bool,
}

fn env_dir(name: &str) -> Option<PathBuf> { std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from) }

fn places(home: Option<&Path>) -> Option<Places> {
    if let Some(login) = env_dir(ACCOUNT_DIR_ENV) {
        return Some(Places { config: mlc_protocol::paths::data_dir().join("claude"), login, own: true });
    }
    let config = env_dir("CLAUDE_CONFIG_DIR").or_else(|| home.map(|h| h.join(".claude")))?;
    Some(Places { login: config.clone(), config, own: false })
}

/// Is there a login? Only whether the file exists: Malachite never opens it.
pub(crate) fn login_there() -> bool {
    places(std::env::var_os("HOME").map(PathBuf::from).as_deref()).is_some_and(|p| p.login.join(LOGIN).is_file())
}

/// The sandbox of a `claude` process that works in `cwd`, with the variables it needs and a watch over the covers.
pub(crate) fn jail(sb: &ClaudeSandbox, cwd: &Path) -> Result<(Jail, Vec<(&'static str, OsString)>, Watch), Refused> {
    let home = sb.home.as_deref();
    let places = places(home).ok_or_else(|| Refused("Claude Code cannot start: neither HOME nor CLAUDE_CONFIG_DIR is set.".into()))?;
    let cannot = |p: &Path, e: std::io::Error| Refused(format!("Claude Code cannot start: {} cannot be made ({e}).", p.display()));
    if places.own && !(places.login.is_absolute() && places.login.is_dir()) {
        return Err(Refused(format!("Claude Code cannot start: {ACCOUNT_DIR_ENV}={} is not a folder.", places.login.display())));
    }
    make_private(&places.config).map_err(|e| cannot(&places.config, e))?;
    for d in CLAUDE_STATE_DIRS {
        let d = places.config.join(d);
        make_private(&d).map_err(|e| cannot(&d, e))?;
    }
    fill(&places.login)?;
    // Before the mounts are chosen: a change in between then counts as one.
    let watch = Watch { seen: entries(&places.login), dir: places.login.clone() };

    let mut write: Vec<PathBuf> = vec![sb.workdir.clone()];
    write.extend(sb.extra_write.iter().filter(|p| safe_root(p, home)).cloned());
    let caches = home.into_iter().flat_map(|h| [h.join(".cache/claude"), h.join(".cache/claude-cli-nodejs")]);
    write.extend(caches.filter(|c| std::fs::create_dir_all(c).is_ok()));

    let mut hide: Vec<PathBuf> = sb.deny_sockets.clone();
    // Its own files stay open to it, as on macOS; in Malachite's own folder there is nothing of the owner.
    let of_claude = |p: &Path| p.starts_with(&places.config) || (!places.own && home.is_some_and(|h| p == h.join(".claude.json")));
    let other = |p: &Path| needed_by_claude(p, home) && !p.to_string_lossy().contains("/.claude");
    hide.extend(sb.deny_paths.iter().filter(|p| !of_claude(p) && !other(p)).cloned());
    if places.own {
        hide.push(places.login.clone());
        hide.extend(home.into_iter().flat_map(|h| [h.join(".claude"), h.join(".claude.json")]));
    }

    let state = CLAUDE_STATE_DIRS.iter().copied().chain(["history.jsonl", "policy-limits.json", "remote-settings.json"]);
    let mut folders = vec![
        Folder { at: places.config.clone(), from: places.config.clone(), write: state.map(str::to_string).collect(), hide: vec!["ide".into()], whole: false },
        Folder { at: LOGIN_INSIDE.into(), from: places.login.clone(), write: LOGIN_NAMES.iter().map(|n| n.to_string()).collect(), hide: vec![], whole: true },
    ];
    let mut sockets = vec![sb.workdir.clone()];
    if let Some(b) = &sb.bridge_dir {
        folders.push(Folder { at: crate::bridge::BRIDGE_INSIDE.into(), from: b.clone(), ..Folder::default() });
        sockets.push(b.clone());
    }

    let mut env: Vec<(&'static str, OsString)> = vec![("CLAUDE_SECURESTORAGE_CONFIG_DIR", LOGIN_INSIDE.into()), ("TMPDIR", "/tmp".into())];
    if places.own {
        env.push(("CLAUDE_CONFIG_DIR", places.config.clone().into()));
    }
    let docker = mlc_jail::agent_docker();
    if docker.is_some() {
        // The owner's own `~/.docker` holds the logins of registries.
        env.push(("DOCKER_CONFIG", "/tmp/.docker".into()));
    }
    let jail = Jail {
        cwd: cwd.to_path_buf(),
        network: true,
        tmp: Some(tmp_of(&sb.workdir)),
        write,
        read: sb.read.iter().cloned().chain([cwd.to_path_buf()]).collect(),
        git: vec![sb.workdir.clone()],
        folders,
        hide,
        sockets,
        docker,
        ..Jail::default()
    };
    Ok((jail, env, watch))
}

/// The private `/tmp` of the agent that works in `workdir`.
fn tmp_of(workdir: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    workdir.hash(&mut h);
    mlc_protocol::paths::data_dir().join("sandbox/claude-tmp").join(format!("{:012x}", h.finish() & 0xffff_ffff_ffff))
}

fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.is_dir() { Ok(()) } else { std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) }
}

/// Make the [`GUARDED`] entries that `dir` does not have.
fn fill(dir: &Path) -> Result<(), Refused> {
    use std::os::unix::fs::OpenOptionsExt;
    for (name, content) in GUARDED {
        let at = dir.join(name);
        // A link that leads nowhere is an entry too.
        if std::fs::symlink_metadata(&at).is_ok() {
            continue;
        }
        let made = match content {
            None => std::fs::create_dir(&at),
            Some(text) => std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&at).and_then(|mut f| std::io::Write::write_all(&mut f, text.as_bytes())),
        };
        match made {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            // Where the daemon can make nothing, neither can an agent.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem) => {}
            Err(e) => return Err(Refused(format!("Claude Code cannot start: {} cannot be made, and an agent could do it ({e}).", at.display()))),
        }
    }
    Ok(())
}

/// The entries of `dir` with the number of the file, which is another one after a replacement.
fn entries(dir: &Path) -> BTreeMap<OsString, u64> {
    use std::os::unix::fs::DirEntryExt;
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| (e.file_name(), e.ino())).collect()
}

/// Do the covers over the folder of the login still lie where they were put?
#[derive(Clone, Debug)]
pub(crate) struct Watch {
    dir: PathBuf,
    seen: BTreeMap<OsString, u64>,
}

impl Watch {
    /// One of the [`GUARDED`] entries was replaced or removed: `claude` could now write a new one.
    pub(crate) fn open(&self) -> bool {
        let now = entries(&self.dir);
        // Not to be read for a moment (a drive of Windows that sleeps) is no change.
        !now.is_empty() && GUARDED.iter().any(|(n, _)| self.seen.get(std::ffi::OsStr::new(n)) != now.get(std::ffi::OsStr::new(n)))
    }

    /// Something else came or was replaced since, and can be read now.
    pub(crate) fn more_to_see(&self) -> bool {
        entries(&self.dir).iter().any(|(name, ino)| {
            let n = name.to_string_lossy();
            self.seen.get(name) != Some(ino) && !HARMLESS.iter().any(|h| n.starts_with(h)) && !n.contains(".tmp.") && !n.ends_with(".lock")
        })
    }

    /// Returns once [`Watch::open`].
    pub(crate) async fn until_open(&self) {
        while !self.open() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
}

/// What the person reads when `claude` was ended because of [`Watch::open`].
pub(crate) const COVERS_GONE: &str =
    "The settings of Claude Code on this computer changed while the agent was working, so it was stopped to keep them out of its reach. Send the message again.";

/// Everything `claude` finds inside lies below [`INSIDE`].
const _: () = assert!(LOGIN_INSIDE.len() > INSIDE.len());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_entries_are_made_and_a_replaced_one_is_noticed() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("settings.json"), "mine").unwrap();
        fill(t.path()).unwrap();
        assert_eq!(std::fs::read_to_string(t.path().join("settings.json")).unwrap(), "mine");
        assert!(t.path().join("commands").is_dir() && t.path().join("CLAUDE.md").is_file());
        let w = Watch { dir: t.path().into(), seen: entries(t.path()) };
        // A new login is no change.
        std::fs::write(t.path().join(".credentials.json.tmp.1"), "x").unwrap();
        std::fs::rename(t.path().join(".credentials.json.tmp.1"), t.path().join(".credentials.json")).unwrap();
        assert!(!w.open() && !w.more_to_see());
        std::fs::write(t.path().join("diary.md"), "x").unwrap();
        assert!(!w.open() && w.more_to_see());
        std::fs::write(t.path().join("new"), "x").unwrap();
        std::fs::rename(t.path().join("new"), t.path().join("settings.json")).unwrap();
        assert!(w.open());
    }
}
