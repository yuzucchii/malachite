//! The sandbox for commands on Linux: what `profile_guarded` says to `sandbox-exec`, said to [`mlc_jail`].
//!
//! Three things are stricter than there. A command writes in the private `$TMPDIR` of its own working copy only, and sees
//! it as `/tmp` too; the shared `/tmp`, with the files and sockets of every other program, is not shown. A `localhost`
//! without the network permission is its own and not the machine's. And there is no switch: `ExecRequest::sandboxed` counts
//! for macOS alone.

use crate::pathutil::{home, lexical, secret_dirs};
use crate::sandbox::{is_safe_writable_root, private_tmp, state_dir, ExecError, ExecRequest};
use mlc_jail::Jail;
use std::path::{Path, PathBuf};

impl From<mlc_jail::Refused> for ExecError {
    fn from(r: mlc_jail::Refused) -> Self { ExecError::Refused(r.0) }
}

/// Caches that builds write and that no variable moves elsewhere; only those the owner has.
fn cache_dirs() -> Vec<PathBuf> {
    let there = |h: PathBuf| [".swiftpm", ".dartServer"].map(|d| h.join(d)).into_iter().filter(|d| d.is_dir());
    home().into_iter().flat_map(there).collect()
}

/// Something that is granted and not there yet can only be shown once it exists. A grant names a folder, or a single
/// file where the folder would be too much; a name with an extension is taken for a file.
pub fn granted(p: &Path) -> Option<PathBuf> {
    if !is_safe_writable_root(p) {
        return None;
    }
    let p = lexical(p);
    if !p.exists() {
        match (p.extension(), p.parent()) {
            (Some(_), Some(parent)) if parent.is_dir() => drop(std::fs::File::create_new(&p)),
            _ => drop(std::fs::create_dir_all(&p)),
        }
    }
    // One that cannot be made is not a reason to refuse the command: it just is not writable.
    p.exists().then_some(p)
}

/// What `req` may do, run in `cwd`. `read_only` as for `profile_guarded`.
pub(crate) fn jail(req: &ExecRequest, read_only: &[PathBuf], cwd: &Path) -> Jail {
    let state = state_dir(req);
    let extra: Vec<PathBuf> = req.extra_write_paths.iter().filter_map(|p| granted(p)).collect();
    let mut write = vec![req.workdir.clone(), state.join("cache")];
    write.extend(cache_dirs());
    write.extend(extra.iter().cloned());

    // Not `cwd`: an agent names it, and naming a place must not open it.
    let mut read = vec![state.join("browsers")];
    read.extend(req.read_paths.iter().cloned());
    read.extend(read_only.iter().cloned());

    let mut sockets = vec![req.workdir.clone()];
    sockets.extend(extra);

    Jail {
        cwd: cwd.to_path_buf(),
        network: req.allow_network,
        tmp: Some(private_tmp(req)),
        write,
        read,
        freeze: read_only.to_vec(),
        git: vec![req.workdir.clone()],
        hide: hidden(&req.secret_paths, &req.deny_unix_sockets),
        sockets,
        docker: mlc_jail::agent_docker(),
        ..Jail::default()
    }
}

/// What nobody inside gets, for every user of the sandbox: the secrets of the policy, `secrets` of the caller, the
/// database with the files next to it, and the sockets of the daemon.
pub fn hidden(secrets: &[PathBuf], sockets: &[PathBuf]) -> Vec<PathBuf> {
    let mut v = secret_dirs();
    v.extend(secrets.iter().cloned());
    let mut dbs = vec![mlc_protocol::paths::db_path()];
    dbs.extend(secrets.iter().filter(|p| p.extension().is_some_and(|e| e == "db")).cloned());
    for db in dbs {
        v.extend(["", "-wal", "-shm", "-journal"].iter().map(|s| PathBuf::from(format!("{}{s}", db.display()))));
    }
    v.push(mlc_protocol::paths::socket_path());
    v.extend(std::env::var_os("MLC_SOCKET").map(PathBuf::from));
    v.extend(sockets.iter().cloned());
    v.retain(|p| p.is_absolute());
    v
}

/// The login shell with the command of `req` in its sandbox.
pub(crate) fn command(req: &ExecRequest, read_only: &[PathBuf], cwd: &Path) -> Result<tokio::process::Command, ExecError> {
    let jail = jail(req, read_only, cwd);
    let mut c = jail.command("/bin/bash")?;
    c.arg("-lc").arg(&req.command);
    if jail.docker.is_some() {
        // The owner's own `~/.docker` holds the logins of registries.
        c.env("DOCKER_CONFIG", state_dir(req).join("cache/docker"));
    }
    Ok(c.into())
}

/// `program` itself, without a shell, in the sandbox of the commands of `req`: a language server, an MCP server of the owner.
/// Its folder is `req.cwd`. No Docker: it has not been asked about.
pub fn program(req: &ExecRequest, program: &Path) -> Result<tokio::process::Command, ExecError> {
    if !is_safe_writable_root(&req.workdir) {
        return Err(ExecError::BadWorkdir(req.workdir.clone()));
    }
    crate::sandbox::prepare_state(req);
    let jail = Jail { docker: None, ..jail(req, &[], &req.cwd) };
    Ok(jail.command(program)?.into())
}

/// Is this Linux inside Windows (WSL)?
pub fn in_windows() -> bool { mlc_jail::is_wsl() }
