//! Seatbelt confinement of the `claude` process tree.
//!
//! Claude Code runs its Bash tool itself, so commands the agent runs are not
//! confined by the daemon's per-command sandbox. The whole `claude` process
//! is therefore started under `sandbox-exec` with a profile that:
//!
//! * allows writes only to the workdir, temp dirs and the parts of `~/.claude`
//!   that hold session state (never `settings*.json`, hooks, commands, agents,
//!   skills, plugins, `CLAUDE.md` or `~/.claude.json`, which configure code that
//!   runs later outside the sandbox);
//! * denies reads and writes of credential locations passed by the daemon
//!   (minus the ones Claude Code itself needs to log in);
//! * allows Unix-domain sockets only in the workdir and the bridge-proxy dir
//!   (the daemon's control socket, tmux, browsers, other Claude sessions… are
//!   unreachable);
//! * lets signals reach only processes of the same sandbox, and blocks
//!   LaunchServices / Apple Events (`open`, `osascript`).
//!
//! On Linux [`ClaudeSandbox`] goes to bubblewrap instead, with the same rules (`jail.rs`).

use std::path::{Path, PathBuf};

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Env var: set to `0` to run `claude` unconfined (macOS; on Linux there is no such way).
pub const CLAUDE_SANDBOX_ENV: &str = "MLC_CLAUDE_SANDBOX";

/// Is Seatbelt available, and not disabled through [`CLAUDE_SANDBOX_ENV`]?
pub fn sandbox_default() -> bool {
    // On Linux the question is not whether to confine but whether to start: `command` refuses where it cannot.
    if cfg!(target_os = "linux") {
        return true;
    }
    Path::new(SANDBOX_EXEC).exists() && std::env::var(CLAUDE_SANDBOX_ENV).map(|v| v != "0").unwrap_or(true)
}

/// Inputs of [`claude_profile`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeSandbox {
    /// Agent workdir: writable, sockets allowed.
    pub workdir: PathBuf,
    /// `$HOME` (None: no home-relative rules).
    pub home: Option<PathBuf>,
    /// Directory of the MCP bridge proxy socket: sockets allowed, not writable.
    pub bridge_dir: Option<PathBuf>,
    /// Files/dirs that can be neither read nor written (credentials, the
    /// daemon's auth dir and database). Entries Claude Code needs itself
    /// (`~/.claude*`, the keychain) are skipped.
    pub deny_paths: Vec<PathBuf>,
    /// Unix sockets that must never be reachable (the daemon's control socket).
    pub deny_sockets: Vec<PathBuf>,
    /// Additional writable directories.
    pub extra_write: Vec<PathBuf>,
    /// What stays readable where nothing is otherwise shown: on a drive of Windows, in the shared `/tmp`. (On macOS all
    /// that is not denied can be read.)
    pub read: Vec<PathBuf>,
}

/// `program`, confined as `sb` says, in the folder `cwd` and as the leader of a process group of its own; with what is
/// needed to notice that the confinement no longer holds.
#[cfg(not(target_os = "linux"))]
pub(crate) fn command(sb: &ClaudeSandbox, program: &Path, cwd: &Path) -> Result<tokio::process::Command, String> {
    if !Path::new(SANDBOX_EXEC).exists() {
        return Err(format!("{SANDBOX_EXEC} is not available (set MLC_CLAUDE_SANDBOX=0 to run claude unconfined)"));
    }
    let mut c = tokio::process::Command::new(SANDBOX_EXEC);
    c.arg("-p").arg(claude_profile(sb)).arg(program).current_dir(cwd).process_group(0);
    Ok(c)
}

/// Is there a login for Claude Code? Only whether its file exists; Malachite never opens it. `None`: not to be told, because
/// it is in the keychain.
pub fn login_there() -> Option<bool> {
    #[cfg(target_os = "linux")]
    return Some(crate::jail::login_there());
    #[cfg(not(target_os = "linux"))]
    None
}

/// Session-state locations under `~/.claude` that Claude Code writes.
pub(crate) const CLAUDE_STATE_DIRS: &[&str] = &[
    "projects", "sessions", "session-env", "session-data", "shell-snapshots", "todos", "file-history", "paste-cache",
    "plans", "cache", "statsig", "debug", "telemetry", "backups", "metrics", "tasks", "jobs", "logs",
];

fn sbpl_str(p: &Path) -> String {
    let s = p.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if "\\.^$|?*+()[]{}\"".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `p`, its canonical form, and the `/private` aliases (Seatbelt matches resolved paths).
fn forms(p: &Path) -> Vec<PathBuf> {
    if !p.is_absolute() {
        return Vec::new();
    }
    let mut v = vec![p.to_path_buf()];
    if let Ok(c) = std::fs::canonicalize(p)
        && !v.contains(&c)
    {
        v.push(c);
    }
    let s = p.to_string_lossy().to_string();
    for (a, b) in [("/var/", "/private/var/"), ("/tmp", "/private/tmp"), ("/etc/", "/private/etc/")] {
        if let Some(rest) = s.strip_prefix(a) {
            let alt = PathBuf::from(format!("{b}{rest}"));
            if !v.contains(&alt) {
                v.push(alt);
            }
        }
    }
    v
}

fn push_forms(p: &Path, out: &mut Vec<PathBuf>) {
    for f in forms(p) {
        if !out.contains(&f) {
            out.push(f);
        }
    }
}

/// A directory that may be made writable: absolute, not `/`, not `$HOME`.
pub(crate) fn safe_root(p: &Path, home: Option<&Path>) -> bool {
    p.is_absolute() && p != Path::new("/") && home.is_none_or(|h| p != h)
}

/// Does Claude Code need `p` itself (login, its own state)? Such entries of
/// `deny_paths` are not applied.
pub(crate) fn needed_by_claude(p: &Path, home: Option<&Path>) -> bool {
    let Some(h) = home else { return false };
    let Ok(rel) = p.strip_prefix(h) else { return false };
    let s = rel.to_string_lossy();
    // `.z*` startup files: the Bash tool's shell snapshot sources them (the daemon's PATH is launchd's bare one, so
    // without them `node`, `bun`, … are not found). Agents' own commands to read them are refused by the policy, which
    // has its own list of what stays open here (mlc-policy `OPEN_TO_CLAUDE`).
    s.starts_with(".claude")
        || s.starts_with("Library/Keychains")
        || s.starts_with(".config/claude")
        || matches!(&*s, ".zshrc" | ".zshenv" | ".zprofile" | ".zlogin")
}

/// The Seatbelt profile for a `claude` process.
pub fn claude_profile(sb: &ClaudeSandbox) -> String {
    let home = sb.home.as_deref();
    let mut writable: Vec<PathBuf> = Vec::new();
    let mut add_w = |p: &Path| {
        if safe_root(p, home) {
            push_forms(p, &mut writable);
        }
    };
    add_w(&sb.workdir);
    if let Some(t) = std::env::var_os("TMPDIR") {
        let t = PathBuf::from(t);
        add_w(&t);
        if let Some(parent) = t.components().next_back().filter(|c| c.as_os_str() == "T").and(t.parent()) {
            add_w(&parent.join("C"));
        }
    }
    add_w(Path::new("/private/tmp"));
    add_w(Path::new("/private/var/tmp"));
    for p in &sb.extra_write {
        add_w(p);
    }
    let claude_dir = home.map(|h| h.join(".claude"));
    if let (Some(h), Some(c)) = (home, &claude_dir) {
        for d in CLAUDE_STATE_DIRS {
            add_w(&c.join(d));
        }
        add_w(&h.join("Library/Caches/claude-cli-nodejs"));
        add_w(&h.join(".cache/claude"));
        add_w(&h.join(".cache/claude-cli-nodejs"));
    }

    let mut out = String::with_capacity(8192);
    out.push_str("(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write*\n");
    for w in &writable {
        out.push_str(&format!("  (subpath {})\n", sbpl_str(w)));
    }
    if let Some(c) = &claude_dir {
        for c in forms(c) {
            let r = regex_escape(&c.to_string_lossy());
            out.push_str(&format!(
                "  (regex #\"^{r}/history\\.jsonl\") (regex #\"^{r}/\\.credentials\\.\") \
                 (regex #\"^{r}/(policy-limits|remote-settings)\\.json\") (regex #\"^{r}/\\.last-\")\n"
            ));
        }
    }
    out.push_str(
        "  (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/stdout\") (literal \"/dev/stderr\")\n  \
         (literal \"/dev/dtracehelper\") (literal \"/dev/tty\") (regex #\"^/dev/fd/\"))\n",
    );
    // Workspace git hooks run later, outside the sandbox; the proxy dir stays as created.
    let mut no_write: Vec<PathBuf> = Vec::new();
    push_forms(&sb.workdir.join(".git/hooks"), &mut no_write);
    if let Some(b) = &sb.bridge_dir {
        push_forms(b, &mut no_write);
    }
    out.push_str("(deny file-write*\n");
    for p in &no_write {
        out.push_str(&format!("  (subpath {})\n", sbpl_str(p)));
    }
    out.push_str(")\n");
    // Other terminals.
    out.push_str("(deny file-read* file-write* (regex #\"^/dev/(ttys|pty|tty[p-w])\"))\n");
    // Signals, LaunchServices, Apple Events.
    out.push_str(
        "(deny signal)\n(allow signal (target same-sandbox))\n\
         (deny appleevent-send)\n\
         (deny mach-lookup\n  \
           (global-name \"com.apple.coreservices.launchservicesd\")\n  \
           (global-name \"com.apple.coreservices.appleevents\")\n  \
           (global-name \"com.apple.coreservices.quarantine-resolver\")\n  \
           (global-name-regex #\"^com\\.apple\\.lsd\\.\"))\n\
         (deny process-exec (literal \"/usr/bin/open\") (literal \"/usr/bin/osascript\") (literal \"/usr/bin/automator\")\n  \
           (literal \"/usr/bin/shortcuts\") (literal \"/usr/bin/lsappinfo\"))\n",
    );
    // Unix sockets.
    out.push_str(
        "(deny network-outbound (remote unix-socket))\n\
         (allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n\
         (allow network-outbound (remote unix-socket (path-literal \"/private/var/run/syslog\")))\n",
    );
    let mut sockets: Vec<PathBuf> = Vec::new();
    if safe_root(&sb.workdir, home) {
        push_forms(&sb.workdir, &mut sockets);
    }
    if let Some(b) = &sb.bridge_dir {
        push_forms(b, &mut sockets);
    }
    for s in &sockets {
        out.push_str(&format!("(allow network-outbound (remote unix-socket (subpath {})))\n", sbpl_str(s)));
    }
    let mut deny_socks: Vec<PathBuf> = Vec::new();
    for s in &sb.deny_sockets {
        push_forms(s, &mut deny_socks);
    }
    for s in &deny_socks {
        out.push_str(&format!("(deny network-outbound (remote unix-socket (path-literal {})))\n", sbpl_str(s)));
    }
    // Credentials, last so they win.
    let mut secrets: Vec<PathBuf> = Vec::new();
    for p in &sb.deny_paths {
        if !needed_by_claude(p, home) {
            push_forms(p, &mut secrets);
        }
    }
    if let Some(c) = &claude_dir {
        // IDE lock files hold the auth tokens of editor extensions.
        push_forms(&c.join("ide"), &mut secrets);
    }
    secrets.extend(deny_socks);
    if !secrets.is_empty() {
        out.push_str("(deny file-read* file-write*\n");
        for s in &secrets {
            out.push_str(&format!("  (subpath {})\n", sbpl_str(s)));
        }
        out.push_str(")\n");
    }
    out
}

/// Credential locations denied when the daemon passes none (it normally
/// passes the full policy list).
pub fn default_deny_paths() -> Vec<PathBuf> {
    let mut v = vec![mlc_protocol::paths::auth_dir(), mlc_protocol::paths::db_path()];
    if let Some(h) = std::env::var_os("HOME").map(PathBuf::from) {
        for d in [
            ".ssh", ".aws", ".gnupg", ".netrc", ".git-credentials", ".config/gh", ".docker/config.json", ".kube",
            ".npmrc", ".pypirc", ".cargo/credentials.toml", ".cargo/credentials", ".config/gcloud", ".azure",
            ".password-store", ".vault-token", "Library/Cookies", ".zsh_history", ".bash_history",
        ] {
            v.push(h.join(d));
        }
    }
    v
}

/// Environment variables not passed to `claude` (its Bash tool would see them):
/// the daemon socket override, the SSH agent and credentials of other services.
pub fn is_withheld_env(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    if n.starts_with("MLC_SOCKET") || n == "SSH_AUTH_SOCK" {
        return true;
    }
    // Claude Code's own (API key, Bedrock/Vertex) credentials stay.
    mlc_protocol::keys::is_credential_env(&n)
        && !["ANTHROPIC_", "CLAUDE_", "AWS_", "GOOGLE_", "VERTEX_", "CLOUD_ML_", "AZURE_"].iter().any(|p| n.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_shape() {
        let sb = ClaudeSandbox {
            workdir: PathBuf::from("/Users/u/w"),
            home: Some(PathBuf::from("/Users/u")),
            bridge_dir: Some(PathBuf::from("/private/tmp/mlc-cc-1")),
            deny_paths: vec![
                PathBuf::from("/Users/u/.ssh"),
                PathBuf::from("/Users/u/.claude.json"),
                PathBuf::from("/Users/u/Library/Keychains"),
                PathBuf::from("/Users/u/.zshrc"),
                PathBuf::from("/data/auth"),
            ],
            deny_sockets: vec![PathBuf::from("/data/mlcd.sock")],
            extra_write: vec![],
            read: vec![],
        };
        let p = claude_profile(&sb);
        assert!(p.contains("(subpath \"/Users/u/w\")"));
        assert!(p.contains("(subpath \"/Users/u/.claude/projects\")"));
        assert!(!p.contains("(subpath \"/Users/u/.claude\")\n"), "{p}");
        assert!(!p.contains("(subpath \"/Users/u\")"));
        assert!(p.contains("(subpath \"/Users/u/.ssh\")"));
        assert!(p.contains("(subpath \"/data/auth\")"));
        assert!(!p.contains("Keychains"));
        assert!(!p.contains(".zshrc"), "the Bash tool's shell snapshot reads it");
        assert!(!p.contains("(subpath \"/Users/u/.claude.json\")"));
        assert!(p.contains("(subpath \"/Users/u/.claude/ide\")"));
        assert!(p.contains("(deny network-outbound (remote unix-socket (path-literal \"/data/mlcd.sock\")))"));
        assert!(p.contains("(allow network-outbound (remote unix-socket (subpath \"/private/tmp/mlc-cc-1\")))"));
        assert!(p.contains("(deny signal)"));
        assert!(p.contains("(deny appleevent-send)"));
        assert!(p.contains("(subpath \"/Users/u/w/.git/hooks\")"));
    }

    #[test]
    fn withheld_env() {
        assert!(is_withheld_env("OPENAI_API_KEY"));
        assert!(is_withheld_env("GITHUB_TOKEN"));
        assert!(is_withheld_env("TOKEN") && is_withheld_env("GITLAB_PAT") && is_withheld_env("PGPASSWORD"));
        assert!(!is_withheld_env("GOOGLE_APPLICATION_CREDENTIALS"), "Claude Code on Vertex reads it");
        assert!(is_withheld_env("MLC_SOCKET"));
        assert!(!is_withheld_env("ANTHROPIC_API_KEY"));
        assert!(!is_withheld_env("CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!is_withheld_env("PATH"));
    }
}
