//! The sandboxes of the programs that the daemon starts itself on Linux: the ADK runner, `grok`, `codex` and `gemini` for `delegate`,
//! the readers of untrusted files. What `adk::sandbox_profile` and `perceive`'s `own_profile` say to Seatbelt, said to
//! [`mlc_jail`]. (Commands: `mlc_policy::enclosed`. `claude`: `mlc_claude_code`.)

use crate::config::DaemonConfig;
use mlc_jail::{Folder, Jail, Lent, Refused};
use mlc_llm::AgentSessionConfig;
use std::path::{Path, PathBuf};

fn home() -> Option<PathBuf> { std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute()) }

/// What none of them gets: what no command gets, the skill shelves, and the whole folder of Claude Code, which only `claude`
/// has a use for.
fn closed(cfg: &DaemonConfig) -> Vec<PathBuf> {
    let mut v = mlc_policy::enclosed::hidden(&[cfg.auth_dir(), cfg.db_path(), cfg.skills_dir()], &[cfg.socket.clone()]);
    v.extend(home().into_iter().flat_map(|h| [h.join(".claude"), h.join(".claude.json")]));
    v
}

/// The runner of an ADK agent: as `claude`, with its state folder writable and `adc`, the file of the Google sign-in, readable.
pub(crate) fn adk(cfg: &DaemonConfig, session: &AgentSessionConfig, state_dir: &Path, bridge_dir: &Path, adc: Option<&Path>) -> Jail {
    let paths = crate::adk::paths(cfg);
    let mut write = vec![session.cwd.clone(), state_dir.to_path_buf()];
    write.extend(session.extra_write_paths.iter().filter_map(|p| mlc_policy::enclosed::granted(p)));
    let mut read = vec![paths.venv(), paths.runner_dir(), session.mlc_binary.clone()];
    read.extend(session.extra_read_dirs.iter().chain(&session.project_dirs).cloned());
    Jail {
        cwd: session.cwd.clone(),
        network: true,
        tmp: Some(state_dir.join("tmp")),
        write,
        read,
        git: vec![session.cwd.clone()],
        folders: vec![Folder { at: mlc_claude_code::bridge::BRIDGE_INSIDE.into(), from: bridge_dir.to_path_buf(), ..Folder::default() }],
        hide: closed(cfg),
        // The folder that the owner closed stays closed, whatever is in it.
        reveal: adc.filter(|p| p.is_absolute() && !mlc_policy::is_never_read(p)).map(Path::to_path_buf).into_iter().collect(),
        sockets: vec![session.cwd.clone(), bridge_dir.to_path_buf()],
        docker: mlc_jail::agent_docker(),
        ..Jail::default()
    }
}

/// Where `grok` finds the folder with the sign-in inside.
pub(crate) const GROK_LOGIN: &str = "/run/malachite/grok-login";

/// The Grok CLI of an agent: as the runner of ADK, with the sign-in writable (a renewed one has to be kept) and nothing else of
/// the folder it is in.
pub(crate) fn grok(cfg: &DaemonConfig, session: &AgentSessionConfig, binary: &Path, state_dir: &Path, bridge_dir: &Path, login: Option<&mlc_grok::Login>) -> Jail {
    let mut jail = adk(cfg, session, state_dir, bridge_dir, None);
    jail.read = vec![binary.to_path_buf(), session.mlc_binary.clone()];
    jail.read.extend(session.extra_read_dirs.iter().chain(&session.project_dirs).cloned());
    if let Some(login) = login.filter(|l| l.dir.is_absolute() && !mlc_policy::is_never_read(&l.file())) {
        jail.folders.push(Folder { at: GROK_LOGIN.into(), from: login.dir.clone(), write: vec![mlc_grok::Login::NAMES.into()], hide: vec![], whole: true });
    }
    jail
}

/// Where `codex` finds its own folder inside.
const CODEX_HOME: &str = "/run/malachite/codex";

/// The sandbox of `codex` or `gemini` for one sub-task, and the variables it needs. Such a program only answers: the working
/// copy is read-only. It keeps sessions, logs and caches in a folder next to its login, and the settings there name
/// programs that it starts; so it gets a folder of Malachite instead, in which the login of the owner is the only thing that
/// is his and writable (a renewed one has to be kept).
pub(crate) fn delegate(cfg: &DaemonConfig, cli: &str, binary: &Path, workdir: &Path, root: Option<PathBuf>, cwd: &Path) -> Result<(Jail, Vec<(String, String)>), Refused> {
    let home = home().ok_or_else(|| Refused(format!("{cli} cannot start: HOME is not set.")))?;
    let state = cfg.sandbox_state_dir().join("delegate");
    let own = state.join(cli);
    let codex = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".codex"));
    let (theirs, at, logins, settings): (_, _, &[&str], &[&str]) = match cli {
        "codex" => (codex, PathBuf::from(CODEX_HOME), &["auth.json"], &["config.toml"]),
        _ => (home.join(".gemini"), home.join(".gemini"), &["oauth_creds.json", "google_accounts.json"], &["settings.json"]),
    };
    for d in [&own, &at].into_iter().filter(|d| !d.starts_with(mlc_jail::INSIDE)) {
        std::fs::create_dir_all(d).map_err(|e| Refused(format!("{cli} cannot start: {} cannot be made ({e}).", d.display())))?;
    }
    let lend = |names: &[&str], write: bool| -> Vec<Lent> {
        let one = |n: &&str| Lent { at: at.join(n), from: theirs.join(n), write };
        names.iter().map(one).filter(|l| !mlc_policy::is_never_read(&l.from)).collect()
    };
    let mut env = vec![("TMPDIR".to_string(), "/tmp".to_string())];
    if cli == "codex" {
        env.push(("CODEX_HOME".into(), CODEX_HOME.into()));
    }
    let mut read = vec![binary.to_path_buf(), workdir.to_path_buf(), cwd.to_path_buf()];
    read.extend(root);
    let jail = Jail {
        cwd: cwd.to_path_buf(),
        network: true,
        tmp: Some(state.join("tmp").join(workdir.file_name().unwrap_or_default())),
        read,
        freeze: vec![workdir.to_path_buf()],
        folders: vec![Folder { at: at.clone(), from: own, write: vec!["*".into()], hide: vec![], whole: true }],
        lent: [lend(logins, true), lend(settings, false)].concat(),
        hide: closed(cfg),
        ..Jail::default()
    };
    Ok((jail, env))
}

/// The narrow one for a program that reads a file somebody sent: no network, no other program, and only `dir` is writable.
pub(crate) fn narrow(program: &Path, dir: &Path, secrets: &[PathBuf], sockets: &[PathBuf]) -> Jail {
    Jail {
        cwd: dir.to_path_buf(),
        fork: false,
        write: vec![dir.to_path_buf()],
        read: vec![program.to_path_buf()],
        hide: mlc_policy::enclosed::hidden(secrets, sockets),
        ..Jail::default()
    }
}

/// Try the sandbox from inside before the first agent starts, once in the life of this process. A failure is remembered by
/// [`mlc_jail::ready`], which every start of an agent asks: the daemon goes on, so that the owner can read why.
pub(crate) fn prove(cfg: &DaemonConfig) {
    static DONE: std::sync::Once = std::sync::Once::new();
    DONE.call_once(|| {
        let sockets = [cfg.socket.clone(), cfg.resolved_subzero_socket()];
        let answer = match prober() {
            Some(exe) => mlc_jail::prove(&exe, &cfg.sandbox_state_dir(), &sockets),
            None => {
                tracing::warn!("no mlcd next to this program: the sandbox was only tried with a shell");
                mlc_jail::ready()
            }
        };
        match answer {
            Ok(()) => tracing::info!("the sandbox holds"),
            Err(e) => tracing::error!("{e}"),
        }
        if let Some(p) = std::env::var_os(mlc_jail::AGENT_DOCKER_ENV).filter(|p| !p.is_empty())
            && let Err(e) = mlc_jail::agent_docker_at(Path::new(&p))
        {
            tracing::warn!("{e}");
        }
    });
}

/// The program that answers to [`mlc_jail::PROBE_FLAG`]: mlcd itself, or the one next to a program that has the daemon in it
/// (tests).
fn prober() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    if me.file_name().is_some_and(|n| n == "mlcd") {
        return Some(me);
    }
    me.ancestors().skip(1).take(2).map(|d| d.join("mlcd")).find(|p| p.is_file())
}

/// Folders of Windows leave the `PATH` of this process: their programs do not run in the sandbox, and one of them found first
/// (`codex` of npm on Windows) would stand in the way of the right one.
pub fn without_windows(path: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
    std::env::join_paths(std::env::split_paths(path).filter(|d| !mlc_jail::on_windows_drive(d))).ok()
}
