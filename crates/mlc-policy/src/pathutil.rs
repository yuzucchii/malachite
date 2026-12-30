//! Path helpers: lexical normalization and the secret / protected / temp zones.

use std::path::{Component, Path, PathBuf};

pub(crate) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Resolve `p` against `base` and remove `.`/`..` lexically (no symlink
/// resolution; see [`real_path`]). `~`, `~/…`, `~user` and `~user/…` expand
/// to home directories (an unknown `~user` stays a relative name, as in bash).
pub fn normalize(base: &Path, p: &str) -> PathBuf {
    let joined = if let Some(t) = p.strip_prefix('~') {
        let (user, rest) = match t.find('/') {
            Some(i) => (&t[..i], &t[i + 1..]),
            None => (t, ""),
        };
        let home = if user.is_empty() { Some(home().unwrap_or_else(|| PathBuf::from("/"))) } else { home_of(user) };
        match home {
            Some(h) if rest.is_empty() => h,
            Some(h) => h.join(rest),
            None => base.join(p),
        }
    } else if p.starts_with('/') {
        PathBuf::from(p)
    } else {
        base.join(p)
    };
    lexical(&joined)
}

/// Home directory of a user name (`getpwnam_r`).
pub fn home_of(user: &str) -> Option<PathBuf> {
    use std::ffi::{CStr, CString};
    if user.is_empty() || user.contains(['/', '\0']) {
        return None;
    }
    let name = CString::new(user).ok()?;
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: getpwnam_r writes into `pwd` and `buf` (both owned here, sized as passed).
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwnam_r(name.as_ptr(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result);
        if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        let dir = CStr::from_ptr(pwd.pw_dir).to_string_lossy().into_owned();
        (!dir.is_empty()).then(|| PathBuf::from(dir))
    }
}

/// Maximum number of symlinks followed while resolving one path.
const MAX_SYMLINK_HOPS: u32 = 40;

/// Like `realpath(3)`, but the path does not have to exist: symlinks in every
/// existing prefix are resolved (dangling links are followed to their
/// target), `..` applies to the resolved directory, and the missing tail is
/// appended as-is. `p` should be absolute (relative paths are made lexical only).
pub fn real_path(p: &Path) -> PathBuf {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    if !p.is_absolute() {
        return lexical(p);
    }
    fn push(queue: &mut VecDeque<OsString>, p: &Path, front: bool) {
        let parts: Vec<OsString> = p
            .components()
            .filter_map(|c| match c {
                Component::Normal(n) => Some(n.to_os_string()),
                Component::ParentDir => Some(OsString::from("..")),
                _ => None,
            })
            .collect();
        if front {
            for part in parts.into_iter().rev() {
                queue.push_front(part);
            }
        } else {
            queue.extend(parts);
        }
    }
    let mut queue = VecDeque::new();
    push(&mut queue, p, false);
    let mut out = PathBuf::from("/");
    let mut hops = 0u32;
    let mut exists = true;
    while let Some(c) = queue.pop_front() {
        if c == ".." {
            out.pop();
            continue;
        }
        let cand = out.join(&c);
        if exists {
            match std::fs::symlink_metadata(&cand) {
                Ok(m) if m.file_type().is_symlink() && hops < MAX_SYMLINK_HOPS => {
                    hops += 1;
                    if let Ok(target) = std::fs::read_link(&cand) {
                        if target.is_absolute() {
                            out = PathBuf::from("/");
                        }
                        push(&mut queue, &target, true);
                        continue;
                    }
                }
                Ok(_) => {}
                Err(_) => exists = false,
            }
        }
        out = cand;
    }
    out
}

pub(crate) fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("/");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// macOS symlinks a few top-level dirs into /private.
fn variants(p: &Path) -> Vec<PathBuf> {
    let mut v = vec![p.to_path_buf()];
    let s = p.to_string_lossy();
    for (a, b) in [("/private/var/", "/var/"), ("/private/tmp", "/tmp"), ("/private/etc", "/etc")] {
        if let Some(rest) = s.strip_prefix(a) {
            v.push(PathBuf::from(format!("{b}{rest}")));
        } else if let Some(rest) = s.strip_prefix(b) {
            v.push(PathBuf::from(format!("{a}{rest}")));
        }
    }
    v
}

/// Roots that count as "the workspace": the lexical workdir, its /private twin,
/// and its canonical form.
pub(crate) fn workspace_roots(workdir: &Path) -> Vec<PathBuf> {
    // A relative or root workdir would make everything "inside": refuse it.
    if !workdir.is_absolute() {
        return Vec::new();
    }
    let lex = lexical(workdir);
    if lex == Path::new("/") || home().is_some_and(|h| lex == h) {
        return Vec::new();
    }
    let mut roots = variants(&lex);
    if let Ok(c) = std::fs::canonicalize(&lex)
        && !roots.contains(&c) {
            roots.push(c);
        }
    roots
}

pub(crate) fn within_any(p: &Path, roots: &[PathBuf]) -> bool {
    let vs = variants(p);
    roots.iter().any(|r| vs.iter().any(|v| v.starts_with(r)))
}

/// Credential, token and private-data locations under `$HOME`: never readable
/// or writable by agents (policy and Seatbelt). Relative to `$HOME`.
pub const HOME_SECRETS: &[&str] = &[
    // keys & cloud credentials
    ".ssh",
    ".aws",
    ".gnupg",
    "Library/Keychains",
    ".netrc",
    ".git-credentials",
    ".config/git/credentials",
    ".subversion/auth",
    ".config/gh",
    ".config/hub",
    ".config/glab-cli",
    ".docker/config.json",
    ".kube",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".config/gcloud",
    ".azure",
    ".oci",
    ".config/doctl",
    ".config/rclone",
    ".s3cfg",
    ".boto",
    ".terraform.d",
    ".vault-token",
    ".password-store",
    ".config/op",
    ".op",
    ".config/sops",
    ".config/age",
    ".pgpass",
    ".my.cnf",
    ".kaggle",
    ".huggingface",
    ".cache/huggingface/token",
    ".config/configstore",
    ".config/github-copilot",
    ".config/stripe",
    ".tsh",
    // package-registry tokens
    ".npmrc",
    ".yarnrc.yml",
    ".pypirc",
    ".gem/credentials",
    ".nuget/NuGet/NuGet.Config",
    ".m2/settings-security.xml",
    // other agents' / tools' tokens
    ".claude.json",
    ".claude/.credentials.json",
    ".codex/auth.json",
    ".grok/auth.json",
    ".local/share/opencode/auth.json",
    ".config/claude",
    "Library/Application Support/Claude",
    // zsh startup files: owners export API keys there (agents were seen grepping keys out of `~/.zshrc`). The
    // harness's own shell is `bash -lc` with the login PATH computed outside the sandbox, so nothing inside needs
    // them; the bash files stay readable because `bash -l` reads them. Claude Code reads them for its shell snapshot
    // (mlc-claude-code `needed_by_claude`).
    ".zshrc",
    ".zshenv",
    ".zprofile",
    ".zlogin",
    // shell histories
    ".zsh_history",
    ".zsh_sessions",
    ".bash_history",
    ".bash_sessions",
    ".sh_history",
    ".history",
    ".python_history",
    ".node_repl_history",
    ".psql_history",
    ".mysql_history",
    ".sqlite_history",
    ".lesshst",
    ".local/share/fish/fish_history",
    // browsers, messages, mail, cookies
    "Library/Cookies",
    "Library/Messages",
    "Library/Mail",
    "Library/Safari",
    "Library/Accounts",
    "Library/Application Support/Google",
    "Library/Application Support/Firefox",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Arc",
    "Library/Application Support/Vivaldi",
    "Library/Application Support/Slack",
    "Library/Application Support/discord",
    "Library/Application Support/Signal",
    "Library/Application Support/Telegram Desktop",
    "Library/Application Support/1Password",
    "Library/Application Support/com.apple.TCC",
    "Library/Containers/com.apple.mail",
    "Library/Group Containers/2BUA8C4S2C.com.1password",
    // the same on Linux
    ".mozilla",
    ".thunderbird",
    ".config/google-chrome",
    ".config/chromium",
    ".config/BraveSoftware",
    ".config/microsoft-edge",
    ".config/vivaldi",
    ".config/Slack",
    ".config/discord",
    ".config/Signal",
    ".config/1Password",
    ".local/share/TelegramDesktop",
    ".local/share/keyrings",
    ".local/share/kwalletd",
];

/// More places of the same kind that only Linux has, relative to `$HOME`. Apart from [`HOME_SECRETS`], because that list is
/// part of the macOS profiles.
#[cfg(target_os = "linux")]
const LINUX_HOME_SECRETS: &[&str] = &[
    ".pki",
    ".config/opera",
    ".config/Bitwarden",
    ".config/keepassxc",
    ".config/Element",
    ".config/evolution",
    ".config/kwalletrc",
    ".config/containers/auth.json",
    ".config/user-tmpfiles.d",
    ".local/share/evolution",
    ".local/share/gnome-keyring",
    ".local/share/containers",
    ".local/share/docker",
    ".local/share/python_keyring",
    ".gemini/oauth_creds.json",
    ".gemini/google_accounts.json",
    // the browsers and messengers of Flatpak and Snap keep the same files here
    ".var/app",
    "snap/firefox",
    "snap/chromium",
    "snap/thunderbird",
];

/// The machine's own.
#[cfg(target_os = "linux")]
fn linux_secrets() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = ["/etc/shadow", "/etc/shadow-", "/etc/gshadow", "/etc/gshadow-", "/etc/sudoers", "/etc/sudoers.d", "/etc/ssl/private"]
        .iter()
        .map(PathBuf::from)
        .collect();
    let keys = std::fs::read_dir("/etc/ssh").into_iter().flatten().flatten().map(|e| e.path());
    v.extend(keys.filter(|p| p.to_string_lossy().ends_with("_key")));
    if let Some(h) = home() {
        v.extend(LINUX_HOME_SECRETS.iter().map(|d| h.join(d)));
    }
    // Where Claude Code and Grok keep their login when the owner moved it.
    for (dir, all) in [("CLAUDE_CONFIG_DIR", false), ("MLC_CLAUDE_ACCOUNT_DIR", true)] {
        if let Some(d) = std::env::var_os(dir).map(PathBuf::from).filter(|d| d.is_absolute()) {
            v.extend([d.join(".credentials.json"), d.join(".claude.json")]);
            if all {
                v.push(d);
            }
        }
    }
    for dir in ["GROK_HOME", "MLC_GROK_ACCOUNT_DIR"] {
        if let Some(d) = std::env::var_os(dir).map(PathBuf::from).filter(|d| d.is_absolute()) {
            v.push(d.join("auth.json"));
        }
    }
    v
}

/// Folders the owner closed to every agent (`[defaults] never_read` of `policy.toml`).
static NEVER_READ: std::sync::RwLock<Vec<PathBuf>> = std::sync::RwLock::new(Vec::new());

/// Close `dirs` to every agent of this process, as if they held credentials. Nothing is taken back while it runs: agents
/// that are at work were given what was open at their start, and the owner would not know which.
pub fn never_read(dirs: &[PathBuf]) {
    let mut v = NEVER_READ.write().unwrap_or_else(|e| e.into_inner());
    for d in dirs.iter().map(|d| lexical(d)).filter(|d| d.is_absolute() && d != Path::new("/")) {
        if !v.contains(&d) {
            v.push(d);
        }
    }
}

/// Is `path` in a folder that the owner closed ([`never_read`])?
pub fn is_never_read(path: &Path) -> bool {
    let v = NEVER_READ.read().unwrap_or_else(|e| e.into_inner());
    if v.is_empty() {
        return false;
    }
    let p = lexical(path);
    let real = real_path(&p);
    v.iter().any(|d| p.starts_with(d) || real.starts_with(d) || real.starts_with(real_path(d)))
}

/// The [`HOME_SECRETS`] that the sandbox of a `claude` process leaves readable, because Claude Code reads them itself
/// (mlc-claude-code `needed_by_claude`; a test of mlc-daemon compares the two). For those the policy is the only guard.
pub const OPEN_TO_CLAUDE: &[&str] =
    &[".zshrc", ".zshenv", ".zprofile", ".zlogin", ".claude.json", ".claude/.credentials.json", ".config/claude", "Library/Keychains"];

/// Does the end of a path whose beginning is unknown name one of [`OPEN_TO_CLAUDE`]? By the last component, which is
/// telling for all but `.config/claude`.
pub(crate) fn may_be_open_secret(tail: &str) -> bool {
    let parts: Vec<&str> = tail.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    OPEN_TO_CLAUDE.iter().any(|secret| {
        let (dir, name) = secret.rsplit_once('/').unwrap_or(("", secret));
        parts.iter().enumerate().any(|(i, p)| {
            p.eq_ignore_ascii_case(name) && (name != "claude" || i > 0 && parts[i - 1].eq_ignore_ascii_case(dir))
        })
    })
}

/// Does this program text name one of them?
pub(crate) fn mentions_open_secret(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    OPEN_TO_CLAUDE.iter().any(|secret| {
        let name = secret.rsplit('/').next().unwrap_or(secret);
        text.contains(&if name == "claude" { secret.to_string() } else { name.to_ascii_lowercase() })
    })
}

/// Credentials and keys: never readable or writable by agents.
pub fn secret_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(h) = home() {
        for d in HOME_SECRETS {
            v.push(h.join(d));
        }
    }
    v.push(mlc_protocol::paths::auth_dir());
    #[cfg(target_os = "linux")]
    v.extend(linux_secrets());
    v.extend(NEVER_READ.read().unwrap_or_else(|e| e.into_inner()).iter().cloned());
    v
}

/// Is `path` (absolute) a credential location, lexically or once symlinks are
/// resolved? Also covers the daemon database.
pub fn is_secret_path(path: &Path) -> bool {
    let p = lexical(path);
    if is_secret_path_lexical(&p) {
        return true;
    }
    let real = real_path(&p);
    real != p && is_secret_path_lexical(&real)
}

/// `p` in small letters: the disk ignores case, so `~/.ZSHRC` is `~/.zshrc`.
pub(crate) fn small(p: &Path) -> PathBuf {
    PathBuf::from(p.to_string_lossy().to_lowercase())
}

/// [`is_secret_path`] without symlink resolution.
pub(crate) fn is_secret_path_lexical(p: &Path) -> bool {
    is_within_secrets(p, &secret_dirs().iter().map(|d| small(d)).collect::<Vec<_>>())
}

/// Secrets of the system rather than of a home: password hashes, the secrets mounted into a container, and the
/// environment and memory of processes (the daemon's, or an agent's own, hold tokens). `p` in small letters.
fn is_system_secret(p: &Path) -> bool {
    if ["/etc/shadow", "/etc/gshadow", "/run/secrets", "/var/run/secrets"].iter().any(|s| p.starts_with(s)) {
        return true;
    }
    // The folder of all services of the owner's session, and the place where `claude` finds its login in the sandbox.
    if cfg!(target_os = "linux") && ["/run/user", "/run/malachite"].iter().any(|s| p.starts_with(s)) {
        return true;
    }
    p.starts_with("/proc") && p.components().count() > 3 && p.file_name().is_some_and(|n| n == "environ" || n == "mem")
}

/// Is `p` in one of `secrets` (in small letters), or the database of the daemon?
pub(crate) fn is_within_secrets(p: &Path, secrets: &[PathBuf]) -> bool {
    let vs: Vec<PathBuf> = variants(p).iter().map(|v| small(v)).collect();
    if secrets.iter().any(|d| vs.iter().any(|v| v.starts_with(d))) || vs.iter().any(|v| is_system_secret(v)) {
        return true;
    }
    let db = small(&mlc_protocol::paths::db_path());
    let dbs = db.to_string_lossy();
    vs.iter().any(|v| {
        let s = v.to_string_lossy();
        s == dbs || s.starts_with(&format!("{dbs}-"))
    })
}

/// Temporary locations writable without asking.
pub(crate) fn is_temp_path(p: &Path) -> bool {
    let s = p.to_string_lossy();
    if s == "/tmp" || s.starts_with("/tmp/") || s == "/private/tmp" || s.starts_with("/private/tmp/") {
        return true;
    }
    if let Some(t) = std::env::var_os("TMPDIR") {
        let t = lexical(Path::new(&t));
        if !t.as_os_str().is_empty() && within_any(p, &variants(&t)) {
            return true;
        }
    }
    false
}

/// Device files that are harmless to write to.
pub(crate) fn is_harmless_device(s: &str) -> bool {
    matches!(s, "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/tty" | "/dev/zero")
        || s.starts_with("/dev/fd/")
}

/// System locations and persistence vectors: writing there is never auto-allowed.
pub(crate) fn is_protected_path(p: &Path) -> bool {
    let s = p.to_string_lossy();
    for pre in ["/System", "/bin", "/sbin", "/usr", "/etc", "/private/etc", "/Library", "/Applications", "/opt", "/cores", "/lib", "/lib32", "/lib64", "/boot", "/run", "/sys", "/proc"] {
        if s == pre || s.starts_with(&format!("{pre}/")) {
            return true;
        }
    }
    if (s.starts_with("/var/") || s.starts_with("/private/var/")) && !is_temp_path(p) && !s.contains("/var/folders/") {
        return true;
    }
    // Not when it is the owner's own home: then every file of it would be one.
    if cfg!(target_os = "linux") && ["/root", "/srv", "/dev"].iter().any(|pre| p.starts_with(pre) && home().is_none_or(|h| !h.starts_with(pre))) {
        return true;
    }
    if let Some(h) = home() {
        for f in [
            ".zshrc",
            ".zshenv",
            ".zprofile",
            ".zlogin",
            ".bashrc",
            ".bash_profile",
            ".profile",
            ".config/fish",
            ".gitconfig",
            "Library/LaunchAgents",
            "Library/LaunchDaemons",
            ".local/bin",
            ".cargo",
            ".rustup",
            ".config",
            ".claude",
            ".mcp.json",
            ".npm",
            ".gradle",
            ".m2",
            ".yarn",
            ".yarnrc",
            ".gemrc",
            ".gem",
            ".bundle",
            ".pub-cache",
            ".deno",
            ".bun",
            "go",
            ".vimrc",
            ".vim",
            ".emacs",
            ".emacs.d",
            ".tmux.conf",
            ".inputrc",
            ".curlrc",
            ".wgetrc",
            ".hgrc",
            ".vscode",
            ".cursor",
            "Library/Application Support/Code",
            "Library/Application Support/Cursor",
            "Library/Caches",
            ".cache",
            ".local/share",
        ] {
            if p.starts_with(h.join(f)) {
                return true;
            }
        }
    }
    // The daemon's own data (other agents' workdirs, VCS store, database).
    let data = mlc_protocol::paths::data_dir();
    within_any(p, &variants(&lexical(&data)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_keeps_its_secrets_too() {
        for p in [
            "/etc/shadow", "/etc/gshadow", "/run/secrets/db", "/proc/1/environ", "/proc/self/environ", "/proc/42/task/43/environ", "/proc/42/mem",
        ] {
            assert!(is_secret_path_lexical(Path::new(p)), "{p}");
        }
        for p in ["/etc/passwd", "/proc/meminfo", "/proc/cpuinfo", "/proc/self/status", "/w/proc/1/environ", "/run/lock"] {
            assert!(!is_secret_path_lexical(Path::new(p)), "{p}");
        }
        for p in ["/lib/x86_64-linux-gnu/libc.so.6", "/boot/vmlinuz", "/run/x", "/sys/kernel", "/proc/sys/kernel/core_pattern"] {
            assert!(is_protected_path(Path::new(p)), "{p}");
        }
        assert!(!is_protected_path(Path::new("/library/x")) && !is_protected_path(Path::new("/projects/x")));
        assert_eq!(is_protected_path(Path::new("/srv/x")), cfg!(target_os = "linux"));
        #[cfg(target_os = "linux")]
        for p in ["/run/user/1000/bus", "/run/malachite/claude-login/.credentials.json", "/etc/sudoers.d/x", "/etc/shadow-"] {
            assert!(is_secret_path_lexical(Path::new(p)), "{p}");
        }
        if let Some(h) = home() {
            assert!(is_secret_path_lexical(&h.join(".mozilla/firefox/x/logins.json")));
            assert!(is_secret_path_lexical(&h.join(".local/share/keyrings/login.keyring")));
        }
    }

    #[test]
    fn normalize_paths() {
        let b = Path::new("/w/a");
        assert_eq!(normalize(b, "x/../y"), PathBuf::from("/w/a/y"));
        assert_eq!(normalize(b, "../../../etc"), PathBuf::from("/etc"));
        assert_eq!(normalize(b, "/tmp/./x"), PathBuf::from("/tmp/x"));
        assert!(within_any(&normalize(b, "src/main.rs"), &workspace_roots(b)));
        assert!(!within_any(&normalize(b, "../b"), &workspace_roots(b)));
        assert!(within_any(Path::new("/private/var/x/y"), &workspace_roots(Path::new("/var/x"))));
    }
}
