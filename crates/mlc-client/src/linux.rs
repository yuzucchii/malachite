//! The Linux that mlcd runs in on Windows: a WSL distribution of Malachite's own, reached with `wsl.exe`. Its paths are
//! not paths of Windows, so the client translates folders and copies attachments between the two. `setup` creates the
//! distribution and keeps its programs up to date.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use mlc_protocol::RpcError;
use mlc_protocol::attachment::too_large;
use mlc_protocol::rpc::ErrorCode;
use tokio::process::Command;

/// Below the home folder: keys and sign-ins that are never attached. mlcd has the full rule for its own machine, but
/// there it sees the copy of a file, not where the file came from.
const SECRETS: &[&str] = &[
    ".ssh", ".aws", ".azure", ".gnupg", ".kube", ".docker", ".pulumi", ".netrc", "_netrc", ".git-credentials", ".npmrc", ".pypirc",
    ".config/gh", ".config/gcloud", ".claude.json", ".claude/.credentials.json", ".codex/auth.json", ".grok/auth.json",
    "AppData/Roaming/gcloud", "AppData/Roaming/GitHub CLI", "AppData/Roaming/Microsoft/Credentials", "AppData/Roaming/Microsoft/Protect",
    "AppData/Local/Microsoft/Credentials", "AppData/Local/Google/Chrome", "AppData/Local/Microsoft/Edge", "AppData/Roaming/Mozilla",
];

/// May the person attach `path`, a file of this computer? The checks mlcd makes for a file of its own machine, before
/// anything is copied.
pub(crate) fn may_attach(path: &Path, home: Option<&Path>, max: u64) -> Result<(), RpcError> {
    let shown = path.display();
    if !path.is_absolute() {
        return Err(RpcError::bad_request(format!("{shown} is not an absolute path")));
    }
    let small = |p: &Path| below(p).to_lowercase();
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if let Some(home) = home {
        let secret = |p: &Path, home: &Path| {
            let (p, home) = (small(p), small(home));
            SECRETS.iter().any(|s| {
                let s = format!("{home}/{}", s.to_lowercase());
                p == s || p.starts_with(&format!("{s}/"))
            })
        };
        if secret(path, home) || secret(&real(path), &real(home)) {
            return Err(RpcError::new(ErrorCode::PermissionDenied, format!("{shown} can't be attached")));
        }
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => RpcError::not_found(format!("file {shown}")),
        _ => RpcError::internal(format!("can't read {shown}: {e}")),
    })?;
    if meta.is_dir() {
        return Err(RpcError::bad_request(format!("{name} is a folder; attach files one by one")));
    }
    if meta.len() > max {
        return Err(RpcError::bad_request(too_large(&name, meta.len(), max)));
    }
    Ok(())
}

/// How to reach the container: `docker.exe` and the container's name.
/// Name of the distribution; `MLC_WSL_DISTRO` names another one (tests, a second installation).
pub const DISTRO: &str = "Malachite";
/// The data folder in the distribution.
pub const HOME: &str = "/data";

/// How a program is started in the distribution: `wsl.exe -d Malachite --exec …`.
#[derive(Clone, Debug)]
pub struct Linux {
    pub wsl: PathBuf,
    pub distro: String,
}

/// A number no other call of this process gets, and no other process has now.
fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

impl Default for Linux {
    fn default() -> Self {
        Linux { wsl: "wsl.exe".into(), distro: std::env::var("MLC_WSL_DISTRO").unwrap_or_else(|_| DISTRO.into()) }
    }
}

impl Linux {
    /// `program args…` in the distribution, as its own user. Arguments arrive as they are: `--exec` uses no shell.
    pub fn command(&self, program: &str) -> Command { self.command_as(None, program) }

    /// The same as `user`, for the few steps that need `root`.
    pub fn command_as(&self, user: Option<&str>, program: &str) -> Command {
        let mut c = Command::new(&self.wsl);
        c.args(["-d", &self.distro]).args(user.iter().flat_map(|u| ["-u", u])).args(["--cd", "/", "--exec", program]);
        quiet(&mut c);
        c.kill_on_drop(true);
        c
    }

    /// `sh -c script`, with `args` as `$1…`: names never become part of the script.
    fn sh(&self, script: &str, args: &[&str]) -> Command {
        let mut c = self.command("sh");
        c.args(["-c", script, "sh"]).args(args).stderr(Stdio::piped());
        c
    }

    /// The file `path` of the distribution, `size` bytes, copied to `dir/<its name>`. A stored attachment is named by its
    /// content, so a copy of the right size is used again.
    pub async fn fetch(&self, path: &Path, size: u64, dir: &Path) -> io::Result<PathBuf> {
        let name = path.file_name().ok_or_else(|| io::Error::other("the stored file has no name"))?;
        let dest = dir.join(name);
        if tokio::fs::metadata(&dest).await.is_ok_and(|m| m.is_file() && m.len() == size) {
            return Ok(dest);
        }
        tokio::fs::create_dir_all(dir).await?;
        let part = dir.join(format!("{}.{}.part", name.to_string_lossy(), unique()));
        let copied = async {
            let file = std::fs::File::create(&part)?;
            let out = self.sh("exec cat -- \"$1\"", &[&path.to_string_lossy()]).stdin(Stdio::null()).stdout(file).spawn()?.wait_with_output().await?;
            check(&out)?;
            let got = tokio::fs::metadata(&part).await?.len();
            if got != size {
                return Err(io::Error::other(format!("only {got} of {size} bytes arrived")));
            }
            tokio::fs::rename(&part, &dest).await
        }
        .await;
        if let Err(e) = copied {
            let _ = tokio::fs::remove_file(&part).await;
            // Another request may have brought the same file meanwhile.
            if !tokio::fs::metadata(&dest).await.is_ok_and(|m| m.is_file() && m.len() == size) {
                return Err(e);
            }
        }
        Ok(dest)
    }

    /// Copy the file `path` of Windows into the distribution, under its own name in a new folder, until the answer
    /// is dropped.
    pub async fn put(&self, path: &Path) -> io::Result<Placed> {
        let name = path.file_name().ok_or_else(|| io::Error::other("the file has no name"))?.to_string_lossy();
        let file = std::fs::File::open(path)?;
        let root = format!("/tmp/malachite-attach-{}", unique());
        let placed = Placed { linux: self.clone(), path: format!("{root}/{name}"), root };
        let script = "umask 077 && mkdir -p -- \"$(dirname -- \"$1\")\" && exec cat > \"$1\"";
        let out = self.sh(script, &[&placed.path]).stdin(file).stdout(Stdio::null()).spawn()?.wait_with_output().await?;
        check(&out)?;
        Ok(placed)
    }
}

/// What the app brings for its Linux, in the folder of `malachite.exe`.
const BASE: &str = "malachite-linux.tar";
const ENGINE: &str = "malachite-engine.tar";
/// The checksum of [`ENGINE`]: the version the distribution must have.
const ENGINE_VERSION: &str = "malachite-engine.sha256";

impl Linux {
    /// Make the distribution ready: created if it is missing, with the programs that came with this app. `beside` is the
    /// folder of the app, `step` is told what takes long. Quick when there is nothing to do.
    pub async fn prepare(&self, beside: &Path, step: impl Fn(&str)) -> io::Result<()> {
        if !self.exists().await? {
            step("Creating Malachite's Linux…");
            self.create(beside).await?;
        }
        // An app without the engine beside it (a build of a developer) uses what is there.
        let Ok(wanted) = tokio::fs::read_to_string(beside.join(ENGINE_VERSION)).await else { return Ok(()) };
        let wanted = wanted.split_whitespace().next().unwrap_or_default().to_owned();
        if wanted.len() != 64 || !wanted.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other(format!("{ENGINE_VERSION} is damaged; install Malachite again")));
        }
        let has = self.command("cat").arg("/opt/malachite/VERSION").stdin(Stdio::null()).output().await?;
        if String::from_utf8_lossy(&has.stdout).trim() == wanted {
            return Ok(());
        }
        step("Installing this version in Malachite's Linux…");
        self.install(&beside.join(ENGINE), &wanted).await
    }

    /// Whether Windows knows the distribution.
    async fn exists(&self) -> io::Result<bool> {
        let mut c = Command::new(&self.wsl);
        c.args(["--list", "--quiet"]).env("WSL_UTF8", "1").stdin(Stdio::null()).kill_on_drop(true);
        quiet(&mut c);
        // Without any distribution `wsl --list` fails; without WSL there is no useful answer at all.
        let out = c.output().await.map_err(|_| io::Error::other(NO_WSL))?;
        Ok(text(&out.stdout).lines().any(|l| l.trim().eq_ignore_ascii_case(&self.distro)))
    }

    async fn create(&self, beside: &Path) -> io::Result<()> {
        let base = beside.join(BASE);
        if !base.is_file() {
            return Err(io::Error::other(format!("{BASE} is missing beside the app; install Malachite again")));
        }
        // The disk with the conversations: beside the app when that folder can be written, so it is on the drive the
        // owner chose.
        let mut disk = beside.join("linux");
        if tokio::fs::create_dir_all(&disk).await.is_err() {
            disk = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("Malachite").join("linux");
            tokio::fs::create_dir_all(&disk).await?;
        }
        let mut c = Command::new(&self.wsl);
        c.arg("--import").arg(&self.distro).arg(&disk).arg(&base).args(["--version", "2"]).env("WSL_UTF8", "1").stdin(Stdio::null());
        quiet(&mut c);
        let out = c.output().await?;
        // Two windows that start together: the second finds it made.
        if out.status.success() || self.exists().await? {
            return Ok(());
        }
        let why = text(if out.stderr.is_empty() { &out.stdout } else { &out.stderr });
        Err(io::Error::other(format!("Windows could not create Malachite's Linux: {}. {NO_WSL}", why.trim())))
    }

    async fn install(&self, engine: &Path, version: &str) -> io::Result<()> {
        let tar = std::fs::File::open(engine).map_err(|e| io::Error::other(format!("{ENGINE}: {e}")))?;
        let login = std::env::home_dir().map(|h| h.join(".claude")).filter(|d| d.is_dir());
        let login = match login {
            Some(d) => {
                self.learn_folders().await;
                in_linux(&d).map(|d| d.to_string_lossy().into_owned()).unwrap_or_default()
            }
            None => String::new(),
        };
        // Checked before anything of it runs. The lock is for two windows that start together.
        let script = r#"set -eu
exec 9>/run/malachite-install.lock; flock 9
[ "$(cat /opt/malachite/VERSION 2>/dev/null)" != "$1" ] || { cat > /dev/null; exit 0; }
dir="/opt/malachite/v-$1"; tar="$(mktemp /opt/malachite-engine.XXXXXX)"; trap 'rm -f "$tar"' EXIT
cat > "$tar"
echo "$1  $tar" | sha256sum -c --status || { echo "the engine beside the app is damaged; install Malachite again" >&2; exit 1; }
rm -rf "$dir"; mkdir -p "$dir"; tar -xf "$tar" -C "$dir" --no-same-owner
shift; "$dir/install.sh" "$@" >&2"#;
        let mut c = self.command_as(Some("root"), "sh");
        c.args(["-c", script, "sh", version, &login]).args(git_settings().await).stdin(tar).stdout(Stdio::null()).stderr(Stdio::piped());
        let out = c.spawn()?.wait_with_output().await?;
        if out.status.success() {
            return Ok(());
        }
        // The last thing said is the reason; what came before are its steps.
        let why = text(&out.stderr);
        let why = why.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("no reason given").to_owned();
        Err(io::Error::other(format!("could not install this version in Malachite's Linux: {why}")))
    }

    /// Windows stops a distribution that no window uses, and the agents with it. One hidden program keeps it running
    /// after the app is closed; a second one ends at once.
    pub fn keep_running(&self) -> io::Result<()> {
        let mut c = self.command("flock");
        c.args(["-n", "/tmp/malachite-keep", "sleep", "infinity"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        c.kill_on_drop(false).spawn().map(drop)
    }
}

const NO_WSL: &str = "Malachite needs WSL 2: run `wsl --install --no-distribution` in a terminal as administrator, and restart the computer";

/// `(folder in the distribution, folder of Windows)`, longest first. Empty until [`Linux::learn_folders`] was told.
static FOLDERS: RwLock<Vec<(String, String)>> = RwLock::new(Vec::new());

impl Linux {
    /// Ask the distribution which folders of Windows it shows, and where. Says whether it named any.
    pub async fn learn_folders(&self) -> bool {
        let out = match self.command("cat").arg("/proc/self/mountinfo").stdin(Stdio::null()).output().await {
            Ok(out) if out.status.success() => out,
            Ok(out) => {
                tracing::warn!("{} did not say which folders it shows: {}", self.distro, message(&out.stderr));
                return false;
            }
            Err(e) => {
                tracing::warn!("could not ask {} which folders it shows: {e}", self.distro);
                return false;
            }
        };
        let found = folders(&String::from_utf8_lossy(&out.stdout));
        let known = !found.is_empty();
        *FOLDERS.write().unwrap_or_else(|e| e.into_inner()) = found;
        known
    }
}

/// How Windows names the folder `path` of the distribution: `D:\projects\x` for `/projects/x`, and
/// `\\wsl.localhost\Malachite\data\x` for what only the distribution has. A path of Windows stays what it is.
pub fn on_windows(path: &Path) -> PathBuf {
    let known = FOLDERS.read().unwrap_or_else(|e| e.into_inner());
    let path = path.to_string_lossy();
    if let Some(p) = to_windows(&path, &known) {
        return p.into();
    }
    if path.starts_with('/') && !path.starts_with("//") {
        return share(&path, &Linux::default().distro).into();
    }
    path.into_owned().into()
}

fn share(path: &str, distro: &str) -> String { format!(r"\\wsl.localhost\{distro}{}", path.replace('/', "\\")) }

/// How the distribution names the folder `path` of Windows; `None` when it does not show it.
pub fn in_linux(path: &Path) -> Option<PathBuf> {
    let known = FOLDERS.read().unwrap_or_else(|e| e.into_inner());
    to_linux(&path.to_string_lossy(), &known).map(PathBuf::from)
}

/// The drives of Windows in `/proc/self/mountinfo`. A mount of drvfs has the drive in its options (`aname=drvfs;path=D:\`)
/// or as its source, and the folder of the drive as its root.
fn folders(mountinfo: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = mountinfo
        .lines()
        .filter_map(|line| {
            let (mount, fs) = line.split_once(" - ")?;
            let mut mount = mount.split(' ').skip(3);
            let (root, target) = (unescape(mount.next()?), unescape(mount.next()?));
            let mut fs = fs.split(' ');
            let kind = fs.next()?;
            let source = unescape(fs.next()?);
            let options = unescape(fs.next().unwrap_or_default());
            if !matches!(kind, "9p" | "drvfs" | "virtiofs") {
                return None;
            }
            let share = options.split([';', ',']).find_map(|o| o.strip_prefix("path=")).map(str::to_owned).unwrap_or(source);
            let drive = share.as_bytes();
            if !(drive.len() >= 2 && drive[0].is_ascii_alphabetic() && drive[1] == b':') {
                return None;
            }
            let share = share.replace('/', "\\");
            let folder = format!("{}{}", share.trim_end_matches('\\'), root.replace('/', "\\"));
            Some((target.trim_end_matches('/').to_owned(), folder.trim_end_matches('\\').to_owned()))
        })
        .collect();
    found.sort_by_key(|(inside, _)| std::cmp::Reverse(inside.len()));
    found
}

/// `\040` for a space: how the kernel writes a name in `mountinfo`.
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        let code = (bytes[i] == b'\\').then(|| field.get(i + 1..i + 4)).flatten().and_then(|o| u8::from_str_radix(o, 8).ok());
        out.push(code.unwrap_or(bytes[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn to_windows(path: &str, folders: &[(String, String)]) -> Option<String> {
    folders.iter().find_map(|(inside, here)| {
        let rest = path.strip_prefix(inside.as_str())?;
        // A drive alone is `D:\`, not `D:`: that is the current folder of the drive.
        let drive = if rest.trim_end_matches('/').is_empty() && here.ends_with(':') { "\\" } else { "" };
        (rest.is_empty() || rest.starts_with('/')).then(|| format!("{here}{}{drive}", rest.trim_end_matches('/').replace('/', "\\")))
    })
}

fn to_linux(path: &str, folders: &[(String, String)]) -> Option<String> {
    let path = path.replace('/', "\\");
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path).trim_end_matches('\\');
    // The deepest folder of Windows counts, whatever its name in the distribution.
    folders
        .iter()
        .filter_map(|(inside, here)| {
            let (start, rest) = (path.get(..here.len())?, path.get(here.len()..)?);
            // Windows does not tell capitals apart.
            (start.eq_ignore_ascii_case(here) && (rest.is_empty() || rest.starts_with('\\'))).then(|| (here.len(), format!("{inside}{}", rest.replace('\\', "/"))))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, p)| p)
}

/// The folders and name of `path`: `Users/me/a.png` for `C:\Users\me\a.png`.
fn below(path: &Path) -> String {
    let parts: Vec<_> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(p) => Some(p.to_string_lossy()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

fn check(out: &std::process::Output) -> io::Result<()> {
    if out.status.success() {
        return Ok(());
    }
    Err(io::Error::other(message(&out.stderr)))
}

/// `wsl.exe` itself may write UTF-16, programs in the distribution write UTF-8.
fn text(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[1] == 0 {
        let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&wide)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// What a program said about its failure.
fn message(stderr: &[u8]) -> String {
    text(stderr).lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("it failed without saying why").to_owned()
}

/// What the git in Linux has to know of the git here, as `key=value`: it commits for the same person, into the same folders.
async fn git_settings() -> Vec<String> {
    let mut settings = Vec::new();
    for key in ["core.autocrlf", "user.name", "user.email", "commit.gpgsign"] {
        let mut git = Command::new("git");
        quiet(&mut git);
        // Not in the folder of the app, which may be in a repository with settings of its own.
        git.args(["config", "--get", key]).current_dir(std::env::temp_dir()).stdin(Stdio::null());
        if let Ok(out) = git.output().await
            && out.status.success()
        {
            settings.push(format!("{key}={}", String::from_utf8_lossy(&out.stdout).trim()));
        }
    }
    settings
}

/// No console window for a program the app starts.
fn quiet(c: &mut Command) {
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    #[cfg(not(windows))]
    let _ = c;
}

/// A file [`Linux::put`] placed; its folder goes when this is dropped.
pub struct Placed {
    linux: Linux,
    root: String,
    pub path: String,
}

impl Drop for Placed {
    fn drop(&mut self) {
        let mut c = self.linux.sh("rm -rf -- \"$1\"", &[&self.root]);
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(false);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = c.status().await;
            });
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A `wsl.exe` that runs the command here: `-d box --cd / --exec …` becomes `…`.
    fn fake(dir: &Path) -> Linux {
        let wsl = dir.join("wsl");
        std::fs::write(&wsl, "#!/bin/sh\n[ \"$*\" != \"${*#-d box --cd / --exec }\" ] || { echo 'There is no such distribution' >&2; exit 1; }\nshift 5\nexec \"$@\"\n").unwrap();
        std::fs::set_permissions(&wsl, std::fs::Permissions::from_mode(0o755)).unwrap();
        Linux { wsl, distro: "box".into() }
    }

    /// A `wsl.exe` that knows `box` once it was imported, and runs commands with `/opt/malachite` in `dir/opt`.
    fn fake_windows(dir: &Path) -> Linux {
        let wsl = dir.join("wsl");
        let script = r#"#!/bin/sh
here="$(dirname "$0")"
case "$1" in
  --list) cat "$here/known" 2>/dev/null || { echo "no distributions" >&2; exit 1; }; exit ;;
  --import) echo "$*" >> "$here/imports"; echo "$2" > "$here/known"; exit ;;
esac
[ "$1 $2" = "-d box" ] || exit 1
shift 2; [ "$1" != -u ] || shift 2; shift 3
[ "$1" != sh ] || { body="$(printf %s "$3" | sed "s#/opt/malachite#$here/opt/malachite#g; s#/run/#$here/#g")"; shift 3; exec sh -c "$body" "$@"; }
[ "$1" != cat ] || exec cat "$here$2"
exec "$@"
"#;
        std::fs::write(&wsl, script).unwrap();
        std::fs::set_permissions(&wsl, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(dir.join("opt")).unwrap();
        Linux { wsl, distro: "box".into() }
    }

    /// An engine beside the app whose installer does `script`, and its checksum.
    fn engine(app: &Path, script: &str) -> String {
        let stage = app.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("install.sh"), format!("#!/bin/sh\nset -e\n{script}\n")).unwrap();
        std::fs::set_permissions(stage.join("install.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = |c: &mut std::process::Command| String::from_utf8(c.output().unwrap().stdout).unwrap();
        run(std::process::Command::new("tar").arg("-C").arg(&stage).arg("-cf").arg(app.join(ENGINE)).arg("."));
        let sum = run(std::process::Command::new("sha256sum").arg(ENGINE).current_dir(app));
        std::fs::write(app.join(ENGINE_VERSION), &sum).unwrap();
        sum[..64].to_owned()
    }

    #[tokio::test]
    async fn the_linux_is_created_once_and_follows_the_version_of_the_app() {
        let (dir, app) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (linux, app) = (fake_windows(dir.path()), app.path());
        let steps = std::cell::RefCell::new(Vec::new());
        let step = |s: &str| steps.borrow_mut().push(s.to_owned());
        let done = r#"dir="$(cd "$(dirname "$0")" && pwd)"; echo x >> "$dir/../runs"; echo "${dir##*/v-}" > "$dir/../VERSION""#;

        let why = linux.prepare(app, step).await.unwrap_err().to_string();
        assert!(why.starts_with("malachite-linux.tar is missing"), "{why}");
        std::fs::write(app.join(BASE), b"").unwrap();
        let first = engine(app, done);
        linux.prepare(app, step).await.unwrap();
        linux.prepare(app, step).await.unwrap();
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("imports").lines().count(), 1);
        assert!(read("imports").contains(&format!("--import box {}", app.join("linux").display())));
        assert_eq!((read("opt/malachite/VERSION").trim(), read("opt/malachite/runs").lines().count()), (first.as_str(), 1));

        let second = engine(app, &format!("{done}\n# newer"));
        linux.prepare(app, step).await.unwrap();
        assert_eq!((read("opt/malachite/VERSION").trim(), read("opt/malachite/runs").lines().count()), (second.as_str(), 2));
        assert_eq!(steps.borrow().iter().filter(|s| s.starts_with("Installing")).count(), 2);
        assert_eq!(read("imports").lines().count(), 1, "an update keeps the disk with the conversations");
    }

    #[tokio::test]
    async fn a_damaged_or_failing_engine_is_not_taken_as_installed() {
        let (dir, app) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (linux, app) = (fake_windows(dir.path()), app.path());
        std::fs::write(dir.path().join("known"), "Ubuntu\nbox\n").unwrap();
        engine(app, "echo working >&2; echo 'no space left' >&2; exit 3");
        let why = linux.prepare(app, |_| ()).await.unwrap_err().to_string();
        assert!(why.ends_with(": no space left"), "{why}");
        std::fs::write(app.join(ENGINE), b"half of it").unwrap();
        let why = linux.prepare(app, |_| ()).await.unwrap_err().to_string();
        assert!(why.ends_with("is damaged; install Malachite again"), "{why}");
        assert!(!dir.path().join("opt/malachite/VERSION").exists() && !dir.path().join("imports").exists());
        assert!(!std::fs::read_dir(dir.path().join("opt")).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with("malachite-engine")));
    }

    #[test]
    fn folders_have_two_names() {
        // As WSL 3.0 writes them: a drive, a folder of a drive in another place, a folder with a space, and no drive.
        let info = r"80 73 0:51 / /mnt/d rw,noatime shared:9 - 9p D:\134 rw,aname=drvfs;path=D:\134;uid=0,access=client
81 73 0:52 /projects /projects rw,noatime - 9p D:\134 rw,aname=drvfs;path=D:\134;uid=1000
82 73 0:53 / /mis\040cosas rw - 9p C:\134Mis\040cosas rw,aname=drvfs;path=C:\134Mis\040cosas
83 73 0:54 / /usr/lib/wsl/drivers ro - 9p drivers ro,aname=drivers;fmask=222
84 73 8:32 / /data rw - ext4 /dev/sdc rw";
        let known = folders(info);
        let windows = |p| to_windows(p, &known);
        assert_eq!(windows("/projects/demo/src").as_deref(), Some(r"D:\projects\demo\src"));
        assert_eq!(windows("/mnt/d").as_deref(), Some(r"D:\"));
        assert_eq!(windows("/mis cosas/x").as_deref(), Some(r"C:\Mis cosas\x"));
        assert_eq!(windows("/projects-old/x"), None);
        assert_eq!(windows("/data/mlcd.sock"), None);
        assert_eq!(share("/data/a b", "Malachite"), r"\\wsl.localhost\Malachite\data\a b");
        let linux = |p| to_linux(p, &known);
        assert_eq!(linux(r"D:\projects\demo").as_deref(), Some("/projects/demo"), "the deepest folder counts");
        assert_eq!(linux(r"\\?\d:\Projects\a b\").as_deref(), Some("/projects/a b"));
        assert_eq!(linux("D:/otra").as_deref(), Some("/mnt/d/otra"));
        assert_eq!(linux(r"D:\projects-old").as_deref(), Some("/mnt/d/projects-old"));
        assert_eq!(linux(r"E:\x"), None);
    }

    #[test]
    fn both_ways_wsl_writes_are_read() {
        let wide: Vec<u8> = "\r\nNo existe.\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(message(&wide), "No existe.");
        assert_eq!(message("cat: ñ\n".as_bytes()), "cat: ñ");
    }

    #[tokio::test]
    async fn a_stored_file_is_brought_over_once() {
        let dir = tempfile::tempdir().unwrap();
        let (c, here) = (fake(dir.path()), dir.path().join("here"));
        let stored = dir.path().join("a \"b\" $(c)");
        std::fs::write(&stored, b"\x00\xffdata\r\n").unwrap();
        let got = c.fetch(&stored, 8, &here).await.unwrap();
        assert_eq!(std::fs::read(&got).unwrap(), b"\x00\xffdata\r\n");
        std::fs::remove_file(&stored).unwrap();
        assert_eq!(c.fetch(&stored, 8, &here).await.unwrap(), got, "the copy is used again");
        assert_eq!(std::fs::read_dir(&here).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_failed_copy_says_why_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (c, here) = (fake(dir.path()), dir.path().join("here"));
        let stored = dir.path().join("x");
        std::fs::write(&stored, b"four").unwrap();
        assert!(c.fetch(&stored, 9, &here).await.unwrap_err().to_string().contains("only 4 of 9 bytes"));
        assert!(c.fetch(&dir.path().join("gone"), 4, &here).await.is_err());
        let gone = Linux { distro: "other".into(), ..c };
        assert_eq!(gone.fetch(&stored, 4, &here).await.unwrap_err().to_string(), "There is no such distribution");
        assert_eq!(std::fs::read_dir(&here).unwrap().count(), 0);
    }

    #[test]
    fn keys_folders_and_large_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/id"), b"k").unwrap();
        std::fs::write(home.join(".sshnote.txt"), b"1234").unwrap();
        std::os::unix::fs::symlink(home.join(".ssh/id"), home.join("link")).unwrap();
        let ask = |name: &str, max| may_attach(&home.join(name), Some(home), max).map_err(|e| e.message);
        for secret in [".ssh/id", ".SSH/id", "link"] {
            assert!(ask(secret, 9).unwrap_err().ends_with("can't be attached"), "{secret}");
        }
        assert_eq!(ask(".sshnote.txt", 4), Ok(()));
        assert!(ask(".sshnote.txt", 3).unwrap_err().contains("at most"));
        assert!(ask("", 9).unwrap_err().contains("is a folder"));
        assert!(ask("missing", 9).is_err());
        assert!(may_attach(Path::new("a.txt"), Some(home), 9).is_err());
    }

    #[tokio::test]
    async fn a_picked_file_keeps_its_name_and_goes_after_use() {
        let dir = tempfile::tempdir().unwrap();
        let c = fake(dir.path());
        let picked = dir.path().join("mi foto ñ.png");
        std::fs::write(&picked, b"png").unwrap();
        let placed = c.put(&picked).await.unwrap();
        let there = PathBuf::from(&placed.path);
        assert!(there.file_name() == picked.file_name() && there != picked, "{there:?}");
        assert_eq!(std::fs::read(&there).unwrap(), b"png");
        drop(placed);
        for _ in 0..100 {
            if !there.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{there:?} was left behind");
    }
}
