//! Headless Chromium for sandboxed commands: screenshots, WebGL checks, Playwright, CDP scripts.
//!
//! What starts inside the Seatbelt profile of [`crate::sandbox`] (checked on macOS 27 with Chromium 159 and 161):
//! * Playwright's `chrome-headless-shell`, with `--no-sandbox`. Chromium cannot apply its own Seatbelt inside ours
//!   ("sandbox initialization failed: Operation not permitted"): its GPU process dies and the browser exits. WebGL
//!   runs on the GPU with `--use-angle=metal`, or on SwiftShader with `--enable-unsafe-swiftshader`.
//! * Not a browser *app* (Chrome, Chrome for Testing, Brave, Edge, Playwright's WebKit): they abort at start in
//!   HIServices `_RegisterApplication`, because they check in with LaunchServices and the profile denies
//!   `com.apple.coreservices.launchservicesd` (allowing it would let a command launch apps outside the sandbox).
//!
//! So every sandboxed command gets:
//! * `PLAYWRIGHT_BROWSERS_PATH` = `<state>/cache/ms-playwright`, private and writable, so `npx playwright install`
//!   downloads into it. Without it Playwright locks the owner's read-only `~/Library/Caches/ms-playwright` and retries
//!   for ten minutes before it fails. [`seed`] links the owner's complete headless shells (and ffmpeg) into it, so a
//!   matching revision is found without a download. They are symlinks, not copies: no disk, and Seatbelt checks a
//!   write on the resolved path, so the owner's browsers stay read-only (a poisoned browser would later run outside
//!   the sandbox). A link whose browser is gone is removed.
//! * A launcher `<state>/browsers/chrome-headless-shell` ([`prepare`], written by the daemon; nothing inside the
//!   sandbox can write there) that runs the newest headless shell of the private registry with [`LAUNCHER_FLAGS`]
//!   before the caller's own (Chromium takes the last value of a repeated switch), or says how to get one
//!   ([`MISSING`]). It is `CHROME_PATH` and `PUPPETEER_EXECUTABLE_PATH`, and its directory is put in front of `PATH`.
//!
//! Like the other tool caches, the private registry is shared by the agents of one daemon.

use crate::pathutil::{home, lexical};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// File name of the launcher (on `PATH`, and `CHROME_PATH`).
pub const LAUNCHER: &str = "chrome-headless-shell";
/// Flags the launcher puts before the caller's: no nested Chromium sandbox, WebGL on the GPU (Metal), SwiftShader as
/// the fallback. A caller's own `--use-angle=…` comes later and wins.
#[cfg(not(target_os = "linux"))]
pub const LAUNCHER_FLAGS: &[&str] = &["--no-sandbox", "--use-angle=metal", "--enable-unsafe-swiftshader"];
/// On Linux the sandbox shows no graphics device: WebGL is drawn by the processor.
#[cfg(target_os = "linux")]
pub const LAUNCHER_FLAGS: &[&str] = &["--no-sandbox", "--use-angle=swiftshader", "--enable-unsafe-swiftshader"];

/// Registry entries (`<prefix><revision>`) linked from the owner's cache: the headless shell, the only Chromium that
/// starts inside the sandbox, and ffmpeg (Playwright's video recording).
const SEEDED: &[&str] = &[HEADLESS_SHELL, "ffmpeg-"];
const HEADLESS_SHELL: &str = "chromium_headless_shell-";
/// Playwright's marker of a finished download.
const COMPLETE: &str = "INSTALLATION_COMPLETE";

/// The sandbox's private Playwright registry (`PLAYWRIGHT_BROWSERS_PATH`).
pub fn private_registry(state: &Path) -> PathBuf { state.join("cache").join("ms-playwright") }

/// The launcher of the sandbox whose private state is `state`.
pub fn launcher(state: &Path) -> PathBuf { state.join("browsers").join(LAUNCHER) }

/// The owner's Playwright browsers: this process's `PLAYWRIGHT_BROWSERS_PATH` when it is absolute, else
/// `~/Library/Caches/ms-playwright` (on Linux `~/.cache/ms-playwright`).
pub fn owner_registry() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH").map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Some(p);
    }
    home().map(|h| h.join(if cfg!(target_os = "linux") { ".cache/ms-playwright" } else { "Library/Caches/ms-playwright" }))
}

fn revision(name: &str, prefix: &str) -> Option<u64> { name.strip_prefix(prefix)?.parse().ok() }

fn seeded_kind(name: &str) -> bool { SEEDED.iter().any(|p| revision(name, p).is_some()) }

/// Link the complete browsers of `owner` into `private` and remove links of `private` that no longer lead to a
/// complete browser. A real directory of `private` (a browser downloaded inside the sandbox) is never touched, nothing
/// is written in `owner`, and a `private` that is a symlink is refused.
pub fn seed(owner: &Path, private: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(private)?;
    if !std::fs::symlink_metadata(private)?.is_dir() {
        return Err(std::io::Error::other(format!("{} is not a directory", private.display())));
    }
    for e in std::fs::read_dir(private)?.flatten() {
        let name = e.file_name();
        if seeded_kind(&name.to_string_lossy())
            && e.file_type().is_ok_and(|t| t.is_symlink())
            && !e.path().join(COMPLETE).is_file()
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let Ok(entries) = std::fs::read_dir(owner) else { return Ok(()) };
    for e in entries.flatten() {
        let name = e.file_name();
        if !seeded_kind(&name.to_string_lossy()) || !e.path().join(COMPLETE).is_file() {
            continue;
        }
        let dst = private.join(&name);
        if std::fs::symlink_metadata(&dst).is_err() {
            let _ = std::os::unix::fs::symlink(e.path(), &dst);
        }
    }
    Ok(())
}

/// The executable of the newest complete headless shell of `registry`.
pub fn newest_headless_shell(registry: &Path) -> Option<PathBuf> {
    let mut best: Option<(u64, PathBuf)> = None;
    for e in std::fs::read_dir(registry).ok()?.flatten() {
        let Some(rev) = revision(&e.file_name().to_string_lossy(), HEADLESS_SHELL) else { continue };
        if best.as_ref().is_some_and(|(b, _)| *b >= rev) || !e.path().join(COMPLETE).is_file() {
            continue;
        }
        if let Some(exe) = shell_executable(&e.path()) {
            best = Some((rev, exe));
        }
    }
    best.map(|(_, exe)| exe)
}

/// `<dir>/chrome-headless-shell-<platform>/chrome-headless-shell`, when it is an executable file.
fn shell_executable(dir: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("chrome-headless-shell-"))
        .map(|e| e.path().join(LAUNCHER))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// What the launcher says when there is no headless Chromium yet.
pub const MISSING: &str = "no headless Chromium on this machine yet. Run `npx playwright install chromium-headless-shell` \
(about 100 MB, needs network access; it goes into the sandbox's own browser cache), then run this again.";

/// The launcher script: `exe` with [`LAUNCHER_FLAGS`] before the caller's flags; without `exe` (none was found
/// before the command started), the newest headless shell of `registry` at run time (a command may install one
/// and use it right away), else [`MISSING`] and exit 127.
pub fn launcher_script(exe: Option<&Path>, registry: &Path) -> String {
    let flags = LAUNCHER_FLAGS.join(" ");
    let q = |p: &Path| crate::shquote::sh_quote(&p.to_string_lossy());
    let head = "#!/bin/sh\n# Written by Malachite (mlc-policy browsers.rs): Playwright's headless Chromium for sandboxed commands.\n\
                # Chromium's own sandbox cannot start inside the command's sandbox, which still holds.\n";
    match exe {
        Some(exe) => format!("{head}exec {} {flags} \"$@\"\n", q(exe)),
        None => format!(
            "{head}newest=\nfor exe in {}/{HEADLESS_SHELL}*/chrome-headless-shell-*/{LAUNCHER}; do\n  [ -x \"$exe\" ] && newest=$exe\ndone\n\
             [ -n \"$newest\" ] && exec \"$newest\" {flags} \"$@\"\necho {} >&2\nexit 127\n",
            q(registry),
            crate::shquote::sh_quote(&format!("{LAUNCHER}: {MISSING}"))
        ),
    }
}

/// Seed the private registry from the owner's ([`seed`]) and (re)write the launcher for its newest headless shell
/// (or the searching one of [`launcher_script`] when there is none). Returns the launcher. Cheap (a few directory
/// reads): runs before every sandboxed command, so a browser the agent downloaded is picked up by the next one.
pub fn prepare(state: &Path) -> Option<PathBuf> {
    let private = private_registry(state);
    if let Some(owner) = owner_registry().filter(|o| lexical(o) != lexical(&private))
        && let Err(e) = seed(&owner, &private)
    {
        tracing::debug!("seeding {}: {e}", private.display());
    }
    // A seeded link resolves to the owner's read-only copy: point there rather than at a link an agent can replace.
    let exe = newest_headless_shell(&private).map(|exe| std::fs::canonicalize(&exe).unwrap_or(exe));
    let launcher = launcher(state);
    match write_if_changed(&launcher, &launcher_script(exe.as_deref(), &private)) {
        Ok(()) => Some(launcher),
        Err(e) => {
            tracing::warn!("writing {}: {e}", launcher.display());
            None
        }
    }
}

/// Write an executable script atomically (temp file + rename) unless it already has `body`.
fn write_if_changed(path: &Path, body: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::read_to_string(path).is_ok_and(|old| old == body) {
        return Ok(());
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().ok_or_else(|| std::io::Error::other("launcher has no parent"))?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{LAUNCHER}.{}.{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&tmp, body)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Environment of a sandboxed command: the private Playwright registry and Puppeteer cache and, once [`prepare`]
/// wrote the launcher, `CHROME_PATH` / `PUPPETEER_EXECUTABLE_PATH` (Puppeteer then skips its own download: the
/// Chrome app it would fetch cannot start in the sandbox).
pub fn env(state: &Path) -> Vec<(String, String)> {
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    let mut env = vec![
        ("PLAYWRIGHT_BROWSERS_PATH".to_string(), s(private_registry(state))),
        ("PUPPETEER_CACHE_DIR".to_string(), s(state.join("cache").join("puppeteer"))),
    ];
    let launcher = launcher(state);
    if launcher.is_file() {
        let l = s(launcher);
        env.push(("CHROME_PATH".into(), l.clone()));
        env.push(("PUPPETEER_EXECUTABLE_PATH".into(), l));
        env.push(("PUPPETEER_SKIP_DOWNLOAD".into(), "1".into()));
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_shell(registry: &Path, rev: u64, complete: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = registry.join(format!("{HEADLESS_SHELL}{rev}"));
        let exe = dir.join("chrome-headless-shell-mac-arm64").join(LAUNCHER);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        if complete {
            std::fs::write(dir.join(COMPLETE), "").unwrap();
        }
        exe
    }

    #[test]
    fn seeds_links_and_prunes_them() {
        let t = tempfile::tempdir().unwrap();
        let (owner, private) = (t.path().join("owner"), t.path().join("state/cache/ms-playwright"));
        fake_shell(&owner, 1254, true);
        fake_shell(&owner, 1255, true);
        fake_shell(&owner, 1300, false); // a download that never finished
        std::fs::create_dir_all(owner.join("chromium-1255")).unwrap(); // the full browser: cannot start in the sandbox
        std::fs::write(owner.join("chromium-1255").join(COMPLETE), "").unwrap();
        std::fs::create_dir_all(owner.join("ffmpeg-1013")).unwrap();
        std::fs::write(owner.join("ffmpeg-1013").join(COMPLETE), "").unwrap();
        // The agent downloaded 1260 itself: a real directory that stays as it is.
        let own = fake_shell(&private, 1260, true);

        seed(&owner, &private).unwrap();
        let mut names: Vec<String> =
            std::fs::read_dir(&private).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["chromium_headless_shell-1254", "chromium_headless_shell-1255", "chromium_headless_shell-1260", "ffmpeg-1013"]);
        let link = private.join("chromium_headless_shell-1255");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), owner.join("chromium_headless_shell-1255"));
        assert!(!std::fs::symlink_metadata(private.join("chromium_headless_shell-1260")).unwrap().file_type().is_symlink());
        assert_eq!(newest_headless_shell(&private).unwrap(), own);

        // The owner's cache drops 1254: its link goes, the rest stays; seeding again changes nothing else.
        std::fs::remove_dir_all(owner.join("chromium_headless_shell-1254")).unwrap();
        seed(&owner, &private).unwrap();
        assert!(std::fs::symlink_metadata(private.join("chromium_headless_shell-1254")).is_err());
        assert!(link.join(COMPLETE).is_file());
        assert!(own.is_file());
    }

    #[test]
    fn a_symlinked_private_registry_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let (owner, elsewhere, private) = (t.path().join("owner"), t.path().join("elsewhere"), t.path().join("ms-playwright"));
        fake_shell(&owner, 1255, true);
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &private).unwrap();
        assert!(seed(&owner, &private).is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn launcher_puts_its_flags_first_and_quotes_the_path() {
        let s = launcher_script(Some(Path::new("/a b/it's/chrome-headless-shell")), Path::new("/r"));
        assert!(s.starts_with("#!/bin/sh\n"));
        assert!(s.contains(&format!("exec '/a b/it'\\''s/chrome-headless-shell' {} \"$@\"\n", LAUNCHER_FLAGS.join(" "))), "{s}");
    }

    /// Without a browser the launcher finds one installed later, else explains how to get one.
    #[test]
    fn searching_launcher() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("st ate");
        let registry = private_registry(&state);
        std::fs::create_dir_all(&registry).unwrap();
        let launcher = prepare_at(&state);
        let out = std::process::Command::new(&launcher).arg("--version").output().unwrap();
        assert_eq!(out.status.code(), Some(127));
        assert!(String::from_utf8_lossy(&out.stderr).contains("npx playwright install chromium-headless-shell"));
        // A headless shell appears (`npx playwright install` in the same command): the same launcher runs it.
        let exe = fake_shell(&registry, 1260, true);
        std::fs::write(&exe, "#!/bin/sh\necho \"shell $*\"\n").unwrap();
        let out = std::process::Command::new(&launcher).arg("--version").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("shell {} --version", LAUNCHER_FLAGS.join(" ")));
        // The next command gets a launcher pinned to it.
        prepare_at(&state);
        assert!(std::fs::read_to_string(&launcher).unwrap().contains(&format!("exec {}", crate::shquote::sh_quote(&std::fs::canonicalize(&exe).unwrap().to_string_lossy()))));
    }

    /// [`prepare`] without the owner's registry.
    fn prepare_at(state: &Path) -> PathBuf {
        let private = private_registry(state);
        let exe = newest_headless_shell(&private).map(|exe| std::fs::canonicalize(&exe).unwrap_or(exe));
        write_if_changed(&launcher(state), &launcher_script(exe.as_deref(), &private)).unwrap();
        launcher(state)
    }

    #[test]
    fn env_names_the_launcher_only_when_there_is_one() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let names = |env: Vec<(String, String)>| env.into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(names(env(state)), ["PLAYWRIGHT_BROWSERS_PATH", "PUPPETEER_CACHE_DIR"]);
        fake_shell(&private_registry(state), 7, true);
        prepare_at(state);
        let e = env(state);
        assert!(e.contains(&("CHROME_PATH".into(), launcher(state).to_string_lossy().into_owned())));
        assert!(e.iter().any(|(k, _)| k == "PUPPETEER_EXECUTABLE_PATH"));
    }
}
