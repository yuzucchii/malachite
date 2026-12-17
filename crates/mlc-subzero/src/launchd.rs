//! LaunchAgent `dev.malachite.subzero` (KeepAlive, RunAtLoad).
//!
//! Install is always an explicit user action (`mlc subzero install`); agents
//! cannot do it (`launchctl` is hard-locked by mlc-policy).
//!
//! Every `launchctl` call goes through the internal [`Launchctl`] trait, so the
//! command sequences are unit-tested without ever running the real tool.

use anyhow::{Context, bail};
use mlc_protocol::subzero::LAUNCHD_LABEL;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Any single `launchctl` call is killed after this long.
const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(15);

/// The plist XML: runs `<subzero_bin> run`, `MLC_HOME` in its environment,
/// stdout/stderr → `<data_dir>/subzero/subzero.log`, KeepAlive + RunAtLoad,
/// ProcessType Interactive.
pub fn plist_xml(subzero_bin: &Path, data_dir: &Path) -> String {
    let bin = xml_escape(&subzero_bin.to_string_lossy());
    let home = xml_escape(&data_dir.to_string_lossy());
    let log = xml_escape(&data_dir.join("subzero").join("subzero.log").to_string_lossy());
    let label = xml_escape(LAUNCHD_LABEL);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{bin}</string>
		<string>run</string>
	</array>
	<key>EnvironmentVariables</key>
	<dict>
		<key>MLC_HOME</key>
		<string>{home}</string>
	</dict>
	<key>KeepAlive</key>
	<true/>
	<key>RunAtLoad</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Not representable in XML 1.0.
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

/// Write the plist (0644) and `launchctl bootstrap gui/<uid> <plist>`
/// (falls back to `launchctl load -w`). Idempotent.
pub fn install(subzero_bin: &Path, data_dir: &Path) -> anyhow::Result<()> {
    install_with(&SystemLaunchctl, &mlc_protocol::paths::launch_agent_plist(), current_uid(), subzero_bin, data_dir)
}

/// `launchctl bootout gui/<uid>/<label>` and remove the plist.
pub fn uninstall() -> anyhow::Result<()> {
    uninstall_with(&SystemLaunchctl, &mlc_protocol::paths::launch_agent_plist(), current_uid())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchdStatus {
    NotInstalled,
    Installed { running: bool, pid: Option<u32> },
}

pub fn status() -> LaunchdStatus {
    status_with(&SystemLaunchctl, &mlc_protocol::paths::launch_agent_plist(), current_uid())
}

/// True when this process was started by launchd for our label
/// (`XPC_SERVICE_NAME == LAUNCHD_LABEL`).
pub fn started_by_launchd() -> bool {
    std::env::var("XPC_SERVICE_NAME").is_ok_and(|v| v == mlc_protocol::subzero::LAUNCHD_LABEL)
}

// ───────────────────────────── internals ─────────────────────────────

fn current_uid() -> u32 {
    // SAFETY: getuid never fails.
    unsafe { libc::getuid() }
}

/// Result of one `launchctl` invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LcOutput {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl LcOutput {
    fn text(&self) -> String { format!("{} {}", self.stdout.trim(), self.stderr.trim()).trim().to_string() }
}

/// How `launchctl` is run (real binary, or a recorder in tests).
pub(crate) trait Launchctl {
    fn run(&self, args: &[&str]) -> io::Result<LcOutput>;
}

pub(crate) struct SystemLaunchctl;

impl Launchctl for SystemLaunchctl {
    fn run(&self, args: &[&str]) -> io::Result<LcOutput> { run_with_timeout("/bin/launchctl", args, LAUNCHCTL_TIMEOUT) }
}

/// Run a short command, capturing output; killed (and reaped) after `timeout`.
pub(crate) fn run_with_timeout(program: &str, args: &[&str], timeout: Duration) -> io::Result<LcOutput> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Drain the pipes on short-lived threads so a chatty child can't block on a full pipe.
    let mut out_pipe = child.stdout.take().expect("piped");
    let mut err_pipe = child.stderr.take().expect("piped");
    let out_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out_pipe.read_to_string(&mut s);
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err_pipe.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_t.join();
            let _ = err_t.join();
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("{program} timed out after {timeout:?}")));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(LcOutput {
        success: status.success(),
        code: status.code(),
        stdout: out_t.join().unwrap_or_default(),
        stderr: err_t.join().unwrap_or_default(),
    })
}

fn domain(uid: u32) -> String { format!("gui/{uid}") }
fn service(uid: u32) -> String { format!("gui/{uid}/{LAUNCHD_LABEL}") }

fn is_loaded(lc: &dyn Launchctl, uid: u32) -> bool {
    lc.run(&["print", &service(uid)]).is_ok_and(|o| o.success)
}

pub(crate) fn install_with(
    lc: &dyn Launchctl,
    plist: &Path,
    uid: u32,
    subzero_bin: &Path,
    data_dir: &Path,
) -> anyhow::Result<()> {
    let xml = plist_xml(subzero_bin, data_dir);
    // launchd opens the log path itself; its directory must exist.
    let log_dir = data_dir.join("subzero");
    fs::create_dir_all(&log_dir).with_context(|| format!("creating {}", log_dir.display()))?;
    if let Some(dir) = plist.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let previous = fs::read_to_string(plist).ok();
    let changed = previous.as_deref() != Some(xml.as_str());
    if changed {
        write_atomic(plist, &xml).with_context(|| format!("writing {}", plist.display()))?;
    }
    let plist_s = plist.to_string_lossy().into_owned();

    // A loaded job with an outdated plist must be booted out to pick up the new one.
    if is_loaded(lc, uid) {
        if !changed {
            return Ok(());
        }
        let _ = lc.run(&["bootout", &service(uid)]);
    }

    let boot = lc.run(&["bootstrap", &domain(uid), &plist_s]).context("running launchctl bootstrap")?;
    if boot.success {
        return Ok(());
    }
    let text = boot.text();
    // "service already loaded", or the (unhelpful) "5: Input/output error" macOS
    // reports for an already-bootstrapped job: success if it's really loaded.
    if text.to_ascii_lowercase().contains("already") || is_loaded(lc, uid) {
        return Ok(());
    }
    let load = lc.run(&["load", "-w", &plist_s]).context("running launchctl load")?;
    if load.success && !load.text().to_ascii_lowercase().contains("error") {
        return Ok(());
    }
    if is_loaded(lc, uid) {
        return Ok(());
    }
    bail!("launchctl bootstrap failed ({text}); launchctl load -w failed ({})", load.text())
}

pub(crate) fn uninstall_with(lc: &dyn Launchctl, plist: &Path, uid: u32) -> anyhow::Result<()> {
    let out = lc.run(&["bootout", &service(uid)]).context("running launchctl bootout")?;
    if !out.success && is_loaded(lc, uid) {
        if plist.exists() {
            let _ = lc.run(&["unload", "-w", &plist.to_string_lossy()]);
        }
        if is_loaded(lc, uid) {
            bail!("launchctl bootout {} failed: {}", service(uid), out.text());
        }
    }
    match fs::remove_file(plist) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", plist.display())),
    }
}

pub(crate) fn status_with(lc: &dyn Launchctl, plist: &Path, uid: u32) -> LaunchdStatus {
    if !plist.exists() {
        return LaunchdStatus::NotInstalled;
    }
    match lc.run(&["print", &service(uid)]) {
        Ok(o) if o.success => {
            let (state, pid) = parse_print(&o.stdout);
            LaunchdStatus::Installed { running: state.as_deref() == Some("running") || pid.is_some(), pid }
        }
        _ => LaunchdStatus::Installed { running: false, pid: None },
    }
}

/// `state` and `pid` of the service's top-level block in `launchctl print` output.
fn parse_print(out: &str) -> (Option<String>, Option<u32>) {
    let mut depth = 0usize;
    let (mut state, mut pid) = (None, None);
    for line in out.lines() {
        let t = line.trim();
        if t == "}" {
            depth = depth.saturating_sub(1);
            continue;
        }
        let opens = t.ends_with('{');
        if depth == 1
            && let Some((k, v)) = t.split_once(" = ")
        {
            match k.trim() {
                "state" if state.is_none() => state = Some(v.trim().to_string()),
                "pid" if pid.is_none() => pid = v.trim().parse().ok(),
                _ => {}
            }
        }
        if opens {
            depth += 1;
        }
    }
    (state, pid)
}

fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.set_permissions(fs::Permissions::from_mode(0o644))?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    /// Records calls; answers from a closure. Never runs launchctl.
    struct FakeLc<F: Fn(&[&str]) -> LcOutput> {
        calls: RefCell<Vec<String>>,
        answer: F,
    }
    impl<F: Fn(&[&str]) -> LcOutput> Launchctl for FakeLc<F> {
        fn run(&self, args: &[&str]) -> io::Result<LcOutput> {
            self.calls.borrow_mut().push(args.join(" "));
            Ok((self.answer)(args))
        }
    }
    fn fake<F: Fn(&[&str]) -> LcOutput>(answer: F) -> FakeLc<F> { FakeLc { calls: RefCell::new(Vec::new()), answer } }
    fn ok(stdout: &str) -> LcOutput { LcOutput { success: true, code: Some(0), stdout: stdout.into(), stderr: String::new() } }
    fn fail(code: i32, stderr: &str) -> LcOutput {
        LcOutput { success: false, code: Some(code), stdout: String::new(), stderr: stderr.into() }
    }

    /// Minimal well-formedness check: balanced tags, no stray `&`/`<`.
    fn check_xml(xml: &str) -> Vec<String> {
        let mut stack: Vec<String> = Vec::new();
        let mut texts = Vec::new();
        let mut rest = xml;
        while let Some(i) = rest.find('<') {
            let text = &rest[..i];
            assert!(!text.contains('>'), "stray > in {text:?}");
            for (j, _) in text.match_indices('&') {
                let ent = &text[j..];
                assert!(
                    ["&amp;", "&lt;", "&gt;", "&quot;", "&apos;"].iter().any(|e| ent.starts_with(e)),
                    "bad entity in {text:?}"
                );
            }
            if !text.trim().is_empty() {
                texts.push(text.to_string());
            }
            let end = rest[i..].find('>').expect("unclosed tag") + i;
            let tag = &rest[i + 1..end];
            rest = &rest[end + 1..];
            if tag.starts_with('?') || tag.starts_with('!') || tag.ends_with('/') {
                continue;
            }
            if let Some(name) = tag.strip_prefix('/') {
                assert_eq!(stack.pop().as_deref(), Some(name), "mismatched </{name}>");
            } else {
                stack.push(tag.split_whitespace().next().unwrap().to_string());
            }
        }
        assert!(stack.is_empty(), "unclosed: {stack:?}");
        texts
    }

    #[test]
    fn plist_is_well_formed_and_escaped() {
        let bin = PathBuf::from("/Apps/M&M <dev>/subzero");
        let data = PathBuf::from("/Users/a\"b/Library/Application Support/malachite");
        let xml = plist_xml(&bin, &data);
        let texts = check_xml(&xml);
        assert!(texts.contains(&"/Apps/M&amp;M &lt;dev&gt;/subzero".to_string()), "{texts:?}");
        assert!(texts.contains(&LAUNCHD_LABEL.to_string()));
        assert!(texts.contains(&"run".to_string()));
        assert!(texts.contains(&"Interactive".to_string()));
        assert!(texts.contains(&"MLC_HOME".to_string()));
        let log = "/Users/a&quot;b/Library/Application Support/malachite/subzero/subzero.log";
        assert_eq!(texts.iter().filter(|t| *t == log).count(), 2, "stdout + stderr");
        for k in ["KeepAlive", "RunAtLoad"] {
            assert!(xml.contains(&format!("<key>{k}</key>\n\t<true/>")), "{k}");
        }
        // ProgramArguments = [bin, "run"].
        let pa = xml.split("<key>ProgramArguments</key>").nth(1).unwrap();
        let arr = &pa[..pa.find("</array>").unwrap()];
        assert_eq!(arr.matches("<string>").count(), 2);
        assert!(arr.find("subzero</string>").unwrap() < arr.find("<string>run</string>").unwrap());
    }

    #[test]
    fn plist_passes_plutil_when_available() {
        if !Path::new("/usr/bin/plutil").exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.plist");
        fs::write(&p, plist_xml(Path::new("/a & b/subzero"), &tmp.path().join("<home>"))).unwrap();
        let out = run_with_timeout("/usr/bin/plutil", &["-lint", &p.to_string_lossy()], Duration::from_secs(10)).unwrap();
        assert!(out.success, "{}", out.text());
    }

    #[test]
    fn install_fresh_bootstraps() {
        let tmp = tempfile::tempdir().unwrap();
        let plist = tmp.path().join("LaunchAgents").join("x.plist");
        let data = tmp.path().join("home");
        let lc = fake(|a| if a[0] == "print" { fail(113, "Could not find service") } else { ok("") });
        install_with(&lc, &plist, 501, Path::new("/bin/subzero"), &data).unwrap();
        let ps = plist.to_string_lossy();
        assert_eq!(
            *lc.calls.borrow(),
            vec![format!("print gui/501/{LAUNCHD_LABEL}"), format!("bootstrap gui/501 {ps}")]
        );
        assert_eq!(fs::read_to_string(&plist).unwrap(), plist_xml(Path::new("/bin/subzero"), &data));
        assert_eq!(fs::metadata(&plist).unwrap().permissions().mode() & 0o777, 0o644);
        assert!(data.join("subzero").is_dir());
    }

    #[test]
    fn install_is_idempotent_when_loaded_and_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let plist = tmp.path().join("x.plist");
        let data = tmp.path().join("home");
        fs::write(&plist, plist_xml(Path::new("/bin/subzero"), &data)).unwrap();
        let lc = fake(|_| ok("state = running"));
        install_with(&lc, &plist, 501, Path::new("/bin/subzero"), &data).unwrap();
        assert_eq!(*lc.calls.borrow(), vec![format!("print gui/501/{LAUNCHD_LABEL}")]);
    }

    #[test]
    fn install_changed_plist_reloads() {
        let tmp = tempfile::tempdir().unwrap();
        let plist = tmp.path().join("x.plist");
        fs::write(&plist, "old").unwrap();
        let lc = fake(|_| ok(""));
        install_with(&lc, &plist, 7, Path::new("/new/subzero"), tmp.path()).unwrap();
        let calls = lc.calls.borrow();
        assert_eq!(calls[0], format!("print gui/7/{LAUNCHD_LABEL}"));
        assert_eq!(calls[1], format!("bootout gui/7/{LAUNCHD_LABEL}"));
        assert!(calls[2].starts_with("bootstrap gui/7 "));
    }

    #[test]
    fn install_already_loaded_is_success() {
        let tmp = tempfile::tempdir().unwrap();
        let plist = tmp.path().join("x.plist");
        let lc = fake(|a| match a[0] {
            "print" => fail(113, "Could not find service"),
            "bootstrap" => fail(37, "Bootstrap failed: 37: Operation already in progress (service already loaded)"),
            _ => panic!("unexpected {a:?}"),
        });
        install_with(&lc, &plist, 501, Path::new("/bin/subzero"), tmp.path()).unwrap();
        assert_eq!(lc.calls.borrow().len(), 2);
    }

    #[test]
    fn install_falls_back_to_load() {
        let tmp = tempfile::tempdir().unwrap();
        let plist = tmp.path().join("x.plist");
        let lc = fake(|a| match a[0] {
            "print" => fail(113, "Could not find service"),
            "bootstrap" => fail(5, "Bootstrap failed: 5: Input/output error"),
            "load" => ok(""),
            _ => panic!("unexpected {a:?}"),
        });
        install_with(&lc, &plist, 501, Path::new("/bin/subzero"), tmp.path()).unwrap();
        let calls = lc.calls.borrow();
        assert_eq!(calls.last().unwrap(), &format!("load -w {}", plist.to_string_lossy()));

        let lc = fake(|a| match a[0] {
            "print" => fail(113, "Could not find service"),
            "bootstrap" => fail(5, "Bootstrap failed: 5: Input/output error"),
            "load" => fail(1, "Load failed: 5: Input/output error"),
            _ => panic!("unexpected {a:?}"),
        });
        let e = install_with(&lc, &plist, 501, Path::new("/bin/subzero"), tmp.path()).unwrap_err();
        assert!(format!("{e:#}").contains("Input/output error"));
    }

    #[test]
    fn uninstall_boots_out_and_removes() {
        let tmp = tempfile::tempdir().unwrap();
        let plist = tmp.path().join("x.plist");
        fs::write(&plist, "x").unwrap();
        let lc = fake(|_| ok(""));
        uninstall_with(&lc, &plist, 501).unwrap();
        assert_eq!(*lc.calls.borrow(), vec![format!("bootout gui/501/{LAUNCHD_LABEL}")]);
        assert!(!plist.exists());

        // Not loaded and no plist: still fine.
        let lc = fake(|_| fail(3, "Boot-out failed: 3: No such process"));
        uninstall_with(&lc, &plist, 501).unwrap();

        // Stuck loaded: error, plist kept.
        fs::write(&plist, "x").unwrap();
        let lc = fake(|a| if a[0] == "print" { ok("") } else { fail(1, "nope") });
        assert!(uninstall_with(&lc, &plist, 501).is_err());
        assert!(plist.exists());
        assert!(lc.calls.borrow().iter().any(|c| c.starts_with("unload -w ")));
    }

    #[test]
    fn status_parses_print() {
        let tmp = tempfile::tempdir().unwrap();
        let plist = tmp.path().join("x.plist");
        let lc = fake(|_| panic!("must not call launchctl when not installed"));
        assert_eq!(status_with(&lc, &plist, 501), LaunchdStatus::NotInstalled);
        fs::write(&plist, "x").unwrap();
        let out = format!(
            "gui/501/{LAUNCHD_LABEL} = {{\n\tactive count = 1\n\tpath = {}\n\ttype = LaunchAgent\n\tstate = running\n\n\tprogram = /bin/subzero\n\tenvironment = {{\n\t\tMLC_HOME = /x\n\t\tpid = 9\n\t}}\n\n\tpid = 4242\n\tendpoints = {{\n\t\tstate = active\n\t}}\n}}\n",
            plist.display()
        );
        let lc = fake(move |_| ok(&out));
        assert_eq!(status_with(&lc, &plist, 501), LaunchdStatus::Installed { running: true, pid: Some(4242) });
        let lc = fake(|_| ok(&format!("gui/501/{LAUNCHD_LABEL} = {{\n\tstate = not running\n\tlast exit code = 1\n}}\n")));
        assert_eq!(status_with(&lc, &plist, 501), LaunchdStatus::Installed { running: false, pid: None });
        let lc = fake(|_| fail(113, "Could not find service"));
        assert_eq!(status_with(&lc, &plist, 501), LaunchdStatus::Installed { running: false, pid: None });
    }
}
