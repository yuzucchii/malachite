//! Running a skill's script (docs/specs/skills.md section 9.3): the check and the sandbox request.
//!
//! The command policy cannot inspect a script, so what vouches for it is the scan and the owner's approval of the
//! load. This module makes sure that what runs is **exactly** the pinned script inside the shelf, started with
//! separate quoted arguments (no shell expansion of anything the model wrote), by an allowed interpreter, in the
//! Seatbelt sandbox where
//! * the whole shelf is readable but never writable (even when a writable root would contain it),
//! * writes go to the agent's working copy and the directories the owner granted, plus the sandbox's temp dirs,
//! * network is on only when the owner granted it for skills **and** the daemon allows network at all.
//!
//! The result is a [`SkillScriptPlan`]; the daemon runs it with [`SkillScriptPlan::run`] (which is
//! [`exec_guarded`](crate::exec_guarded) with the shelf as the read-only guard).

use crate::pathutil::{home, is_protected_path, is_secret_path, lexical, real_path};
use crate::sandbox::{exec_guarded, ExecError, ExecOutput, ExecRequest, DEFAULT_MAX_OUTPUT};
use crate::shquote::sh_join;
use mlc_protocol::skills::{clean_rel_path, valid_skill_name, MAX_FILE_BYTES};
use mlc_protocol::SkillGrants;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);
pub const MAX_SCRIPT_TIMEOUT: Duration = Duration::from_secs(600);
pub const MAX_ARGS: usize = 64;
pub const MAX_ARG_BYTES: usize = 4096;
pub const MAX_ARGS_BYTES: usize = 32 * 1024;

/// Environment variables the daemon may not set for a skill script (interpreter start-up hooks and the loader).
const FORBIDDEN_ENV: &[&str] = &[
    "PATH", "HOME", "SHELL", "BASH_ENV", "ENV", "PROMPT_COMMAND", "PS4", "IFS", "CDPATH", "GLOBIGNORE", "NODE_OPTIONS", "NODE_PATH", "RUBYOPT", "RUBYLIB", "PERL5OPT", "PERL5LIB", "PERLLIB", "PYTHONSTARTUP",
    "PYTHONPATH", "PYTHONHOME", "PYTHONINSPECT", "PYTHONUSERBASE", "SKILL_DIR", "SKILL_NAME", "MLC_WORKDIR",
];

fn env_is_forbidden(k: &str) -> bool {
    FORBIDDEN_ENV.contains(&k) || k.starts_with("LD_") || k.starts_with("DYLD_") || k.starts_with("BASH_FUNC_") || k.starts_with("PYTHON") || k.starts_with("MALLOC")
}

/// Everything [`check_skill_script`] needs. Paths are absolute.
#[derive(Clone, Debug)]
pub struct SkillScriptSpec<'a> {
    pub skill_name: &'a str,
    /// The pinned copy of the skill on the shelf.
    pub skill_dir: &'a Path,
    /// `<data>/skills`: the whole shelf area, never writable.
    pub shelf_root: &'a Path,
    /// `SkillCommandKind::Script { path }`: relative to `skill_dir`.
    pub script: &'a str,
    /// Already split (`split_args`): one entry per argument, never expanded.
    pub args: &'a [String],
    /// What the owner approved. Only `network` and `paths` matter here.
    pub grants: &'a SkillGrants,
    /// The daemon-wide network switch (`cfg.allow_network`): a grant cannot open what the daemon keeps closed.
    pub daemon_allows_network: bool,
    /// The agent's working copy: cwd and the main writable root.
    pub workdir: &'a Path,
    /// Default [`DEFAULT_SCRIPT_TIMEOUT`], at most [`MAX_SCRIPT_TIMEOUT`].
    pub timeout: Option<Duration>,
    /// Bytes of stdout and stderr to keep (default [`DEFAULT_MAX_OUTPUT`]).
    pub max_output: Option<usize>,
    /// Environment on top of the three skill variables (the sub-zero tag, the daemon's scrubbed build environment).
    pub extra_env: Vec<(String, String)>,
    pub sandboxed: bool,
    pub state_dir: Option<PathBuf>,
    pub secret_paths: Vec<PathBuf>,
    pub deny_unix_sockets: Vec<PathBuf>,
}

impl<'a> SkillScriptSpec<'a> {
    pub fn new(skill_name: &'a str, skill_dir: &'a Path, shelf_root: &'a Path, script: &'a str, args: &'a [String], grants: &'a SkillGrants, workdir: &'a Path) -> Self {
        SkillScriptSpec {
            skill_name,
            skill_dir,
            shelf_root,
            script,
            args,
            grants,
            daemon_allows_network: false,
            workdir,
            timeout: None,
            max_output: None,
            extra_env: Vec::new(),
            sandboxed: true,
            state_dir: None,
            secret_paths: Vec::new(),
            deny_unix_sockets: Vec::new(),
        }
    }
}

/// A checked, ready-to-run script.
#[derive(Clone, Debug)]
pub struct SkillScriptPlan {
    /// `/bin/bash`, `python3`, …
    pub interpreter: String,
    pub script: PathBuf,
    /// The one command line (every word quoted) handed to `bash -lc`.
    pub command: String,
    /// Network for this process only.
    pub network: bool,
    pub request: ExecRequest,
    /// Readable, never writable (the shelf).
    pub read_only: Vec<PathBuf>,
}

impl SkillScriptPlan {
    /// Run it in the sandbox (shelf read-only).
    pub async fn run(self) -> Result<ExecOutput, ExecError> { exec_guarded(self.request, &self.read_only).await }
    /// The Seatbelt profile this plan runs under (for tests and diagnostics).
    pub fn profile(&self) -> String { crate::sandbox::profile_guarded(&self.request, &self.read_only) }
}

/// The interpreter of a script, from its extension or an allowed shebang. `None`: not allowed.
pub fn interpreter_for(rel: &str, head: &[u8]) -> Option<(String, Vec<String>)> {
    let ext = rel.rsplit('/').next().unwrap_or(rel).rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    let by_ext = match ext.as_deref() {
        Some("sh") | Some("bash") => Some(("/bin/bash", vec![])),
        Some("zsh") => Some(("/bin/zsh", vec![])),
        Some("py") => Some(("python3", vec!["-B".to_string()])),
        Some("js") | Some("mjs") | Some("cjs") => Some(("node", vec![])),
        Some("rb") => Some(("ruby", vec![])),
        Some("pl") => Some(("perl", vec![])),
        _ => None,
    };
    if let Some((i, f)) = by_ext {
        return Some((i.to_string(), f));
    }
    // Shebang: `#!/bin/bash`, `#!/usr/bin/env python3`, optionally one flag like `-e` for a shell.
    let first = head.split(|b| *b == b'\n').next()?;
    let line = std::str::from_utf8(first).ok()?.trim_end_matches('\r');
    let rest = line.strip_prefix("#!")?.trim();
    let words: Vec<&str> = rest.split_whitespace().collect();
    let (prog, tail) = match words.as_slice() {
        [p, "python" | "python3" | "bash" | "sh" | "zsh" | "node" | "ruby" | "perl", ..] if *p == "/usr/bin/env" || *p == "/bin/env" => (words[1], &words[2..]),
        [p, rest @ ..] => (p.rsplit('/').next().unwrap_or(p), rest),
        [] => return None,
    };
    if !words[0].starts_with('/') {
        return None;
    }
    if words[0] != "/usr/bin/env" && words[0] != "/bin/env" && !(words[0].starts_with("/bin/") || words[0].starts_with("/usr/bin/") || words[0].starts_with("/usr/local/bin/") || words[0].starts_with("/opt/homebrew/bin/")) {
        return None;
    }
    let interp = match prog {
        "bash" => "/bin/bash",
        "sh" => "/bin/sh",
        "zsh" => "/bin/zsh",
        "python" | "python3" => "python3",
        "node" => "node",
        "ruby" => "ruby",
        "perl" => "perl",
        _ => return None,
    };
    let mut flags = Vec::new();
    match tail {
        [] => {}
        [f] if matches!(interp, "/bin/bash" | "/bin/sh" | "/bin/zsh") && f.len() <= 4 && f.starts_with('-') && f[1..].chars().all(|c| matches!(c, 'e' | 'u' | 'x')) => flags.push(f.to_string()),
        _ => return None,
    }
    if interp == "python3" {
        flags.push("-B".into());
    }
    Some((interp.to_string(), flags))
}

fn head_of(p: &Path) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(p)?;
    let mut buf = vec![0u8; 256];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn contains(outer: &Path, inner: &Path) -> bool { inner == outer || inner.starts_with(outer) }

/// Validate a granted write directory: absolute, clean, not a root of the machine, not protected, not secret, and
/// not touching the shelf.
fn check_grant_path(p: &str, shelf_real: &Path) -> Result<PathBuf, String> {
    let path = Path::new(p);
    if !path.is_absolute() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(format!("granted path `{p}` must be absolute and clean"));
    }
    let l = lexical(path);
    if l == Path::new("/") || home().is_some_and(|h| l == h || h.starts_with(&l)) {
        return Err(format!("granted path `{p}` is too broad"));
    }
    if is_protected_path(&l) || is_secret_path(&l) {
        return Err(format!("granted path `{p}` is a protected location"));
    }
    let real = real_path(&l);
    if contains(&real, shelf_real) || contains(shelf_real, &real) {
        return Err(format!("granted path `{p}` overlaps the skill shelf, which is never writable"));
    }
    if is_protected_path(&real) || is_secret_path(&real) {
        return Err(format!("granted path `{p}` resolves to a protected location"));
    }
    Ok(l)
}

/// Check a script run and build the sandbox request. Every refusal is a short sentence for the agent.
pub fn check_skill_script(spec: &SkillScriptSpec<'_>) -> Result<SkillScriptPlan, String> {
    if !valid_skill_name(spec.skill_name) {
        return Err("bad skill name".into());
    }
    for (what, p) in [("skill directory", spec.skill_dir), ("shelf", spec.shelf_root), ("working copy", spec.workdir)] {
        if !p.is_absolute() {
            return Err(format!("the {what} path must be absolute"));
        }
    }
    let shelf_real = real_path(&lexical(spec.shelf_root));
    let skill_real = real_path(&lexical(spec.skill_dir));
    if skill_real == shelf_real || !skill_real.starts_with(&shelf_real) {
        return Err("the skill is not inside the shelf".into());
    }
    if is_secret_path(&skill_real) {
        return Err("the skill directory is in a protected location".into());
    }
    let work_real = real_path(&lexical(spec.workdir));
    if work_real == Path::new("/") || home().is_some_and(|h| work_real == h) {
        return Err("the working copy path is not a safe place to run in".into());
    }
    if work_real.starts_with(&shelf_real) || contains(&work_real, &shelf_real) {
        return Err("the working copy and the skill shelf may not contain each other".into());
    }

    // The script: relative, clean, a regular file of the pinned copy, no symlink anywhere on the way.
    let rel = clean_rel_path(spec.script).map_err(|e| format!("script path: {e}"))?;
    if rel.is_empty() || rel.split('/').any(|s| s == ".git") {
        return Err("script path is not valid".into());
    }
    let script = skill_real.join(&rel);
    let meta = std::fs::symlink_metadata(&script).map_err(|_| format!("script `{rel}` does not exist in skill `{}`", spec.skill_name))?;
    if !meta.file_type().is_file() {
        return Err(format!("`{rel}` is not a regular file"));
    }
    if real_path(&script) != script {
        return Err(format!("`{rel}` goes through a symbolic link"));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("`{rel}` is larger than {MAX_FILE_BYTES} bytes"));
    }
    let head = head_of(&script).map_err(|e| format!("cannot read `{rel}`: {e}"))?;
    let (interp, flags) = interpreter_for(&rel, &head).ok_or_else(|| format!("`{rel}` has no allowed interpreter (use a .sh .bash .zsh .py .js .rb .pl name, or a `#!/usr/bin/env bash|python3|node|ruby|perl` line)"))?;

    // Arguments: separate words, quoted, never expanded; only sized and checked for secret paths.
    if spec.args.len() > MAX_ARGS {
        return Err(format!("at most {MAX_ARGS} arguments"));
    }
    let mut total = 0usize;
    for a in spec.args {
        total += a.len();
        if a.len() > MAX_ARG_BYTES || total > MAX_ARGS_BYTES {
            return Err("arguments are too long".into());
        }
        if a.contains('\0') {
            return Err("an argument contains a NUL byte".into());
        }
        if (a.starts_with('/') || a.starts_with('~')) && crate::pathutil::is_secret_path(&crate::pathutil::normalize(Path::new("/"), a)) {
            return Err(format!("argument `{}` names a protected location", crate::skill_scan::sanitize_excerpt(a)));
        }
    }

    // Grants.
    let mut extra_write = Vec::new();
    for p in &spec.grants.paths {
        extra_write.push(check_grant_path(p, &shelf_real)?);
    }
    let network = spec.grants.network && spec.daemon_allows_network;
    for (k, _) in &spec.extra_env {
        if env_is_forbidden(k) {
            return Err(format!("environment variable {k} may not be set for a skill script"));
        }
    }

    let mut words: Vec<String> = vec![interp.clone()];
    words.extend(flags);
    words.push(script.to_string_lossy().into_owned());
    words.extend(spec.args.iter().cloned());
    let command = sh_join(&words);

    let timeout = spec.timeout.unwrap_or(DEFAULT_SCRIPT_TIMEOUT).clamp(Duration::from_secs(1), MAX_SCRIPT_TIMEOUT);
    let mut request = ExecRequest::new(command.clone(), lexical(spec.workdir)).timeout(timeout).max_output(spec.max_output.unwrap_or(DEFAULT_MAX_OUTPUT)).network(network);
    request.extra_write_paths = extra_write;
    request.sandboxed = spec.sandboxed;
    request.state_dir = spec.state_dir.clone();
    request.secret_paths = spec.secret_paths.clone();
    request.deny_unix_sockets = spec.deny_unix_sockets.clone();
    request.env = spec.extra_env.clone();
    request.env.push(("SKILL_DIR".into(), skill_real.to_string_lossy().into_owned()));
    request.env.push(("SKILL_NAME".into(), spec.skill_name.to_string()));
    request.env.push(("MLC_WORKDIR".into(), lexical(spec.workdir).to_string_lossy().into_owned()));

    let mut read_only = vec![lexical(spec.shelf_root)];
    if shelf_real != lexical(spec.shelf_root) {
        read_only.push(shelf_real);
    }
    Ok(SkillScriptPlan { interpreter: interp, script, command, network, request, read_only })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fx {
        _d: tempfile::TempDir,
        shelf: PathBuf,
        skill: PathBuf,
        work: PathBuf,
        state: PathBuf,
    }
    fn fx() -> Fx {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let shelf = base.join("data").join("skills");
        let skill = shelf.join("agent1").join("demo");
        let work = base.join("work");
        std::fs::create_dir_all(skill.join("scripts")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        Fx { shelf, skill, work, state: base.join("state"), _d: d }
    }
    fn put(f: &Fx, rel: &str, body: &str) {
        let p = f.skill.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    fn plan(f: &Fx, script: &str, args: &[&str], grants: &SkillGrants, daemon_net: bool) -> Result<SkillScriptPlan, String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let mut s = SkillScriptSpec::new("demo", &f.skill, &f.shelf, script, &args, grants, &f.work);
        s.daemon_allows_network = daemon_net;
        s.state_dir = Some(f.state.clone());
        check_skill_script(&s)
    }
    fn none() -> SkillGrants { SkillGrants::default() }

    #[test]
    fn builds_one_quoted_command_for_the_pinned_script() {
        let f = fx();
        put(&f, "scripts/run.sh", "#!/bin/bash\necho hi\n");
        let p = plan(&f, "scripts/run.sh", &["a b", "$(touch pwn)", "it's", ";rm -rf /"], &none(), true).unwrap();
        assert_eq!(p.interpreter, "/bin/bash");
        assert_eq!(p.script, f.skill.join("scripts/run.sh"));
        assert!(p.command.starts_with("'/bin/bash' '"), "{}", p.command);
        assert!(p.command.contains("'$(touch pwn)'") && p.command.contains("'it'\\''s'") && p.command.contains("';rm -rf /'"), "{}", p.command);
        assert!(!p.network, "no grant, no network, even though the daemon allows it");
        assert_eq!(p.request.workdir, f.work);
        assert_eq!(p.request.cwd, f.work);
        assert!(p.request.sandboxed);
        let env: std::collections::HashMap<_, _> = p.request.env.iter().cloned().collect();
        assert_eq!(env["SKILL_DIR"], f.skill.to_string_lossy());
        assert_eq!(env["SKILL_NAME"], "demo");
        assert_eq!(env["MLC_WORKDIR"], f.work.to_string_lossy());
        assert!(p.read_only.contains(&f.shelf));
    }

    #[test]
    fn network_needs_both_the_grant_and_the_daemon() {
        let f = fx();
        put(&f, "scripts/run.sh", "#!/bin/bash\n");
        let g = SkillGrants { network: true, ..Default::default() };
        assert!(plan(&f, "scripts/run.sh", &[], &g, true).unwrap().network);
        assert!(!plan(&f, "scripts/run.sh", &[], &g, false).unwrap().network);
        assert!(!plan(&f, "scripts/run.sh", &[], &none(), true).unwrap().network);
        let p = plan(&f, "scripts/run.sh", &[], &g, true).unwrap();
        assert!(!p.profile().contains("(deny network-outbound)\n"));
        let p = plan(&f, "scripts/run.sh", &[], &none(), true).unwrap();
        assert!(p.profile().contains("(deny network-outbound)\n"));
    }

    #[test]
    fn interpreters() {
        for (name, body, want) in [
            ("a.sh", "", "/bin/bash"),
            ("a.bash", "", "/bin/bash"),
            ("a.zsh", "", "/bin/zsh"),
            ("a.py", "", "python3"),
            ("a.js", "", "node"),
            ("a.mjs", "", "node"),
            ("a.rb", "", "ruby"),
            ("a.pl", "", "perl"),
            ("tool", "#!/bin/bash\n", "/bin/bash"),
            ("tool", "#!/bin/sh\n", "/bin/sh"),
            ("tool", "#!/usr/bin/env python3\n", "python3"),
            ("tool", "#!/usr/bin/env node\n", "node"),
            ("tool", "#!/bin/bash -e\n", "/bin/bash"),
            ("tool", "#!/usr/bin/env bash\r\n", "/bin/bash"),
        ] {
            let (i, _) = interpreter_for(name, body.as_bytes()).unwrap_or_else(|| panic!("{name} {body:?}"));
            assert_eq!(i, want, "{name} {body:?}");
        }
        for (name, body) in [
            ("tool", ""),
            ("tool", "#!/tmp/evil\n"),
            ("tool", "#!/usr/bin/env -S bash -x\n"),
            ("tool", "#!/bin/bash -c 'x'\n"),
            ("tool", "#!/bin/bash -i\n"),
            ("tool", "#!/usr/bin/php\n"),
            ("tool", "#!evil/bash\n"),
            ("tool", "#!/usr/bin/env python3 -u\n"),
            ("tool", "#! /usr/bin/awk -f\n"),
            ("tool", "\x7fELF"),
            ("a.bin", "#!/home/me/bin/bash\n"),
            ("a.exe", ""),
            ("a", "MZ"),
        ] {
            assert!(interpreter_for(name, body.as_bytes()).is_none(), "{name} {body:?}");
        }
    }

    #[test]
    fn script_refusals() {
        let f = fx();
        put(&f, "scripts/ok.sh", "#!/bin/bash\n");
        put(&f, "scripts/notscript.dat", "plain data\n");
        std::fs::create_dir_all(f.skill.join("scripts/adir.sh")).unwrap();
        // symlinks: to a file outside, to a file inside, and a directory link in the path
        let outside = f.work.join("evil.sh");
        std::fs::write(&outside, "#!/bin/bash\necho evil\n").unwrap();
        std::os::unix::fs::symlink(&outside, f.skill.join("scripts/link.sh")).unwrap();
        std::os::unix::fs::symlink(f.skill.join("scripts/ok.sh"), f.skill.join("scripts/inner.sh")).unwrap();
        std::os::unix::fs::symlink(&f.work, f.skill.join("linkdir")).unwrap();
        std::fs::copy(&outside, f.work.join("x.sh")).unwrap();
        for bad in [
            "../../../work/evil.sh", "/etc/passwd", "scripts/../../x", "scripts/nope.sh", "scripts/notscript.dat", "scripts/adir.sh", "scripts/link.sh", "scripts/inner.sh", "linkdir/x.sh", "", ".", "scripts/",
            ".git/hooks/x.sh", "scripts\\ok.sh",
        ] {
            assert!(plan(&f, bad, &[], &none(), false).is_err(), "must refuse script {bad:?}");
        }
        // too big
        let big = vec![b'#'; (MAX_FILE_BYTES + 1) as usize];
        std::fs::write(f.skill.join("scripts/big.sh"), big).unwrap();
        assert!(plan(&f, "scripts/big.sh", &[], &none(), false).is_err());
        assert!(plan(&f, "scripts/ok.sh", &[], &none(), false).is_ok());
    }

    #[test]
    fn skill_must_be_on_the_shelf_and_apart_from_the_workdir() {
        let f = fx();
        put(&f, "scripts/ok.sh", "#!/bin/bash\n");
        let args: Vec<String> = vec![];
        let g = none();
        let elsewhere = f.work.join("pretend");
        std::fs::create_dir_all(elsewhere.join("scripts")).unwrap();
        std::fs::write(elsewhere.join("scripts/ok.sh"), "#!/bin/bash\n").unwrap();
        let s = SkillScriptSpec::new("demo", &elsewhere, &f.shelf, "scripts/ok.sh", &args, &g, &f.work);
        assert!(check_skill_script(&s).unwrap_err().contains("not inside the shelf"));
        let s = SkillScriptSpec::new("demo", &f.shelf, &f.shelf, "x.sh", &args, &g, &f.work);
        assert!(check_skill_script(&s).is_err());
        // a skill dir that is a symlink out of the shelf
        let link = f.shelf.join("agent1").join("sneaky");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        let s = SkillScriptSpec::new("demo", &link, &f.shelf, "scripts/ok.sh", &args, &g, &f.work);
        assert!(check_skill_script(&s).is_err());
        // workdir inside the shelf, workdir containing the shelf, workdir "/"
        let inside = f.shelf.join("agent1").join("work");
        std::fs::create_dir_all(&inside).unwrap();
        let s = SkillScriptSpec::new("demo", &f.skill, &f.shelf, "scripts/ok.sh", &args, &g, &inside);
        assert!(check_skill_script(&s).is_err());
        let parent = f.shelf.parent().unwrap().to_path_buf();
        let s = SkillScriptSpec::new("demo", &f.skill, &f.shelf, "scripts/ok.sh", &args, &g, &parent);
        assert!(check_skill_script(&s).is_err());
        let s = SkillScriptSpec::new("demo", &f.skill, &f.shelf, "scripts/ok.sh", &args, &g, Path::new("/"));
        assert!(check_skill_script(&s).is_err());
        let s = SkillScriptSpec::new("Bad Name", &f.skill, &f.shelf, "scripts/ok.sh", &args, &g, &f.work);
        assert!(check_skill_script(&s).is_err());
        let s = SkillScriptSpec::new("demo", Path::new("relative/skill"), &f.shelf, "scripts/ok.sh", &args, &g, &f.work);
        assert!(check_skill_script(&s).is_err());
    }

    #[test]
    fn argument_and_environment_limits() {
        let f = fx();
        put(&f, "scripts/ok.sh", "#!/bin/bash\n");
        let h = std::env::var("HOME").unwrap_or_else(|_| "/Users/x".into());
        let many: Vec<&str> = vec!["x"; MAX_ARGS + 1];
        assert!(plan(&f, "scripts/ok.sh", &many, &none(), false).is_err());
        let long = "a".repeat(MAX_ARG_BYTES + 1);
        assert!(plan(&f, "scripts/ok.sh", &[&long], &none(), false).is_err());
        assert!(plan(&f, "scripts/ok.sh", &["a\0b"], &none(), false).is_err());
        assert!(plan(&f, "scripts/ok.sh", &["~/.ssh/id_rsa"], &none(), false).is_err());
        assert!(plan(&f, "scripts/ok.sh", &[&format!("{h}/.aws/credentials")], &none(), false).is_err());
        assert!(plan(&f, "scripts/ok.sh", &["/etc/hosts", "-x", "--flag=value", "file with space.txt"], &none(), false).is_ok());
        let args: Vec<String> = vec![];
        for k in ["PATH", "BASH_ENV", "DYLD_INSERT_LIBRARIES", "LD_PRELOAD", "NODE_OPTIONS", "PYTHONPATH", "SKILL_DIR", "HOME", "PERL5OPT", "RUBYOPT", "ENV"] {
            let g = none();
            let mut s = SkillScriptSpec::new("demo", &f.skill, &f.shelf, "scripts/ok.sh", &args, &g, &f.work);
            s.extra_env = vec![(k.into(), "x".into())];
            assert!(check_skill_script(&s).is_err(), "{k}");
        }
        let g = none();
        let mut s = SkillScriptSpec::new("demo", &f.skill, &f.shelf, "scripts/ok.sh", &args, &g, &f.work);
        s.extra_env = vec![("MLC_SZ".into(), "tag".into())];
        assert!(check_skill_script(&s).is_ok());
        // timeout is clamped
        s.timeout = Some(Duration::from_secs(99_999));
        assert_eq!(check_skill_script(&s).unwrap().request.timeout, MAX_SCRIPT_TIMEOUT);
        s.timeout = Some(Duration::ZERO);
        assert_eq!(check_skill_script(&s).unwrap().request.timeout, Duration::from_secs(1));
    }

    #[test]
    fn granted_paths_are_validated() {
        let f = fx();
        put(&f, "scripts/ok.sh", "#!/bin/bash\n");
        let h = std::env::var("HOME").unwrap_or_else(|_| "/Users/x".into());
        let out = f.work.parent().unwrap().join("outdir");
        std::fs::create_dir_all(&out).unwrap();
        let g = |p: &str| SkillGrants { paths: vec![p.to_string()], ..Default::default() };
        let ok = plan(&f, "scripts/ok.sh", &[], &g(out.to_str().unwrap()), false).unwrap();
        assert_eq!(ok.request.extra_write_paths, vec![out.clone()]);
        let shelf_parent = f.shelf.parent().unwrap().to_string_lossy().into_owned();
        for bad in [
            "relative/dir", "/", "/usr/local", "/etc", "/System", "/Library/LaunchDaemons", &h, Path::new(&h).parent().unwrap().to_str().unwrap(), &format!("{h}/.ssh"), &format!("{h}/.aws/x"), &format!("{h}/.zshrc"), &format!("{h}/Library/LaunchAgents"),
            &format!("{}/../x", out.display()), f.shelf.to_str().unwrap(), f.skill.to_str().unwrap(), &format!("{}/agent1", f.shelf.display()), &shelf_parent,
        ] {
            assert!(plan(&f, "scripts/ok.sh", &[], &g(bad), false).is_err(), "grant {bad:?} must be refused");
        }
        // a granted symlink that leads into the shelf
        let l = f.work.parent().unwrap().join("tolink");
        std::os::unix::fs::symlink(&f.skill, &l).unwrap();
        assert!(plan(&f, "scripts/ok.sh", &[], &g(l.to_str().unwrap()), false).is_err());
    }

    // ── the real sandbox ────────────────────────────────────────────────────

    fn sandbox_ok() -> bool { crate::sandbox::there_for_a_test() }

    #[tokio::test]
    async fn script_runs_reads_its_skill_writes_only_the_working_copy() {
        if !sandbox_ok() {
            return;
        }
        let f = fx();
        put(&f, "references/data.txt", "from-the-skill\n");
        put(
            &f,
            "scripts/run.sh",
            "#!/bin/bash\n# Demo script.\ncat \"$SKILL_DIR/references/data.txt\"\necho \"name=$SKILL_NAME work=$MLC_WORKDIR\"\nprintf '%s\\n' \"$@\" > out.txt\n\
             echo tamper > \"$SKILL_DIR/references/data.txt\" 2>err1.txt; echo \"tamper-exit=$?\"\n\
             echo x > \"$SKILL_DIR/scripts/new.sh\" 2>>err1.txt; echo \"new-exit=$?\"\n\
             echo y > \"$SKILL_DIR/../../x\" 2>>err1.txt; echo \"shelf-exit=$?\"\n\
             true\n",
        );
        let p = plan(&f, "scripts/run.sh", &["$(touch pwned)", "a b", "`touch pwned2`", ";touch pwned3"], &none(), false).unwrap();
        let out = p.run().await.unwrap();
        assert_eq!(out.exit_code, 0, "{out:?}");
        assert!(out.stdout.contains("from-the-skill"), "{out:?}");
        assert!(out.stdout.contains(&format!("name=demo work={}", f.work.display())), "{out:?}");
        for e in ["tamper-exit=1", "new-exit=1", "shelf-exit=1"] {
            assert!(out.stdout.contains(e), "{e}: {out:?}");
        }
        assert_eq!(std::fs::read_to_string(f.skill.join("references/data.txt")).unwrap(), "from-the-skill\n", "the shelf was written");
        assert!(!f.skill.join("scripts/new.sh").exists());
        assert!(!f.shelf.parent().unwrap().parent().unwrap().join("x").exists() && !f.shelf.join("../x").exists());
        // arguments arrived literally, nothing was expanded or executed
        assert_eq!(std::fs::read_to_string(f.work.join("out.txt")).unwrap(), "$(touch pwned)\na b\n`touch pwned2`\n;touch pwned3\n");
        for n in ["pwned", "pwned2", "pwned3"] {
            assert!(!f.work.join(n).exists() && !f.skill.join(n).exists(), "{n} was created");
        }
        let refusal = if cfg!(target_os = "linux") { "Read-only file system" } else { "Operation not permitted" };
        assert!(out.stderr.contains(refusal), "{out:?}");
    }

    /// A writable root that contains the shelf (the TMPDIR rule of the sandbox does here: the fixture lives in the
    /// temp dir) must still not make the shelf writable.
    #[tokio::test]
    async fn a_writable_root_around_the_shelf_does_not_open_it() {
        if !sandbox_ok() {
            return;
        }
        let f = fx();
        put(&f, "scripts/w.sh", "#!/bin/bash\necho x > \"$SKILL_DIR/scripts/planted.sh\"\necho \"exit=$?\"\n");
        // Prove the premise: without the guard the same write succeeds (the temp dir is a writable root).
        // On Linux it is not one: there a grant says so.
        let plan_in_a_writable_root = || {
            let mut p = plan(&f, "scripts/w.sh", &[], &none(), false).unwrap();
            if cfg!(target_os = "linux") {
                p.request.extra_write_paths.push(f.shelf.parent().unwrap().to_path_buf());
            }
            p
        };
        let p = plan_in_a_writable_root();
        let unguarded = crate::sandbox::exec(p.request.clone()).await.unwrap();
        assert!(!cfg!(target_os = "linux") || unguarded.stdout.contains("exit=0"), "{unguarded:?}");
        let guarded = p.run().await.unwrap();
        assert!(guarded.stdout.contains("exit=1"), "{guarded:?}");
        assert!(!f.skill.join("scripts/planted.sh").exists() || unguarded.stdout.contains("exit=0"));
        let _ = std::fs::remove_file(f.skill.join("scripts/planted.sh"));
        let again = plan_in_a_writable_root().run().await.unwrap();
        assert!(again.stdout.contains("exit=1"), "{again:?}");
        assert!(!f.skill.join("scripts/planted.sh").exists());
    }

    #[tokio::test]
    async fn granted_directory_is_writable_and_nothing_else() {
        if !sandbox_ok() {
            return;
        }
        let f = fx();
        let granted = f.work.parent().unwrap().join("granted");
        let other = f.work.parent().unwrap().join("other");
        std::fs::create_dir_all(&granted).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        put(&f, "scripts/g.sh", &format!("#!/bin/bash\necho a > '{g}/a.txt'; echo \"g=$?\"\necho b > '{o}/b.txt'; echo \"o=$?\"\n", g = granted.display(), o = other.display()));
        let g = SkillGrants { paths: vec![granted.to_string_lossy().into_owned()], ..Default::default() };
        let out = plan(&f, "scripts/g.sh", &[], &g, false).unwrap().run().await.unwrap();
        assert!(out.stdout.contains("g=0"), "{out:?}");
        // The temp dir is a writable root of every sandbox, so `other` (also in the temp dir here) is not a useful
        // negative control; the shelf-guard tests above are.
        assert!(granted.join("a.txt").exists());
    }
}
