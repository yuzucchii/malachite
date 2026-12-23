//! Where the folders of mlcd are on this computer. On Windows mlcd runs in a container and names its projects as it sees
//! them (`/projects/roleplay`); the terminal runs on the computer itself, where that is `D:\projects\roleplay`. The
//! container's bind mounts say which is which. Elsewhere mlcd runs next to the app and a path is what it is.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// `(folder in the container, folder on this computer)`, longest first. Empty until [`learn`] was told.
static MOUNTS: RwLock<Vec<(String, String)>> = RwLock::new(Vec::new());

/// `path` as this computer names it.
pub(in super::super) fn local(path: &Path) -> PathBuf {
    let mounts = MOUNTS.read().unwrap_or_else(|e| e.into_inner());
    translate(&path.to_string_lossy(), &mounts).map_or_else(|| path.to_path_buf(), PathBuf::from)
}

/// Ask Docker for the mounts of mlcd's container. Blocks for as long as `docker` takes; says whether it named any.
#[cfg(windows)]
pub(super) fn learn() -> bool {
    use std::os::windows::process::CommandExt as _;
    let container = std::env::var("MLC_DOCKER_CONTAINER").unwrap_or_else(|_| "malachite".into());
    let answer = std::process::Command::new("docker.exe")
        .args(["inspect", "--format", "{{json .Mounts}}", &container])
        .stdin(std::process::Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output();
    let mounts = match answer {
        Ok(out) if out.status.success() => mounts(&String::from_utf8_lossy(&out.stdout)),
        Ok(out) => {
            tracing::warn!("terminal: docker did not say where the projects are: {}", String::from_utf8_lossy(&out.stderr).trim());
            return false;
        }
        Err(e) => {
            tracing::warn!("terminal: could not ask docker where the projects are: {e}");
            return false;
        }
    };
    let known = !mounts.is_empty();
    *MOUNTS.write().unwrap_or_else(|e| e.into_inner()) = mounts;
    known
}

/// The bind mounts of `docker inspect`'s `.Mounts` (a volume has no folder here).
#[cfg(any(windows, test))]
fn mounts(json: &str) -> Vec<(String, String)> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json.trim()).unwrap_or_default();
    let mut mounts: Vec<(String, String)> = list
        .iter()
        .filter(|m| m["Type"] == "bind")
        .filter_map(|m| Some((m["Destination"].as_str()?.trim_end_matches('/').to_owned(), windows_folder(m["Source"].as_str()?)?)))
        .collect();
    mounts.sort_by_key(|(inside, _)| std::cmp::Reverse(inside.len()));
    mounts
}

/// `D:\projects` for how Docker Desktop names it: as it is, or `/run/desktop/mnt/host/d/projects`, or `/host_mnt/d/projects`.
#[cfg(any(windows, test))]
fn windows_folder(source: &str) -> Option<String> {
    if source.as_bytes().get(1) == Some(&b':') {
        return Some(source.replace('/', "\\"));
    }
    shell_path(["/run/desktop/mnt/host", "/host_mnt"].iter().find_map(|prefix| source.strip_prefix(prefix))?)
}

/// `D:\projects` for `/d/projects` or `D:/projects`, as Git Bash writes a path.
pub(super) fn shell_path(path: &str) -> Option<String> {
    if let [drive, b':', b'/', ..] = path.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        return Some(path.replace('/', "\\"));
    }
    let rest = path.strip_prefix('/')?;
    let (drive, folder) = rest.split_once('/').unwrap_or((rest, ""));
    let drive = Some(drive).filter(|d| d.len() == 1)?.chars().next().filter(char::is_ascii_alphabetic)?;
    Some(format!("{}:\\{}", drive.to_ascii_uppercase(), folder.replace('/', "\\")))
}

fn translate(path: &str, mounts: &[(String, String)]) -> Option<String> {
    mounts.iter().find_map(|(inside, here)| {
        let rest = path.strip_prefix(inside.as_str())?;
        (rest.is_empty() || rest.starts_with('/')).then(|| format!("{}{}", here.trim_end_matches('\\'), rest.replace('/', "\\")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_of_the_container_is_found_on_this_computer() {
        let json = r#"[{"Type":"volume","Source":"/var/lib/docker/volumes/x/_data","Destination":"/data"},
            {"Type":"bind","Source":"/run/desktop/mnt/host/d/projects","Destination":"/projects"},
            {"Type":"bind","Source":"/host_mnt/e/tools","Destination":"/projects/tools"},
            {"Type":"bind","Source":"C:\\Users\\me","Destination":"/me/"}]"#;
        let mounts = mounts(json);
        let find = |path| translate(path, &mounts);
        assert_eq!(find("/projects/roleplay/src").as_deref(), Some(r"D:\projects\roleplay\src"));
        assert_eq!(find("/projects").as_deref(), Some(r"D:\projects"));
        assert_eq!(find("/projects/tools/bin").as_deref(), Some(r"E:\tools\bin"), "the nearest mount counts");
        assert_eq!(find("/me").as_deref(), Some(r"C:\Users\me"));
        assert_eq!(find("/projects-old/x"), None);
        assert_eq!(find("/data/mlcd.sock"), None, "a volume has no folder here");
        assert_eq!(find(r"D:\projects\roleplay"), None);
    }

    #[test]
    fn a_git_bash_path_is_a_windows_path() {
        assert_eq!(shell_path("/d/projects/roleplay").as_deref(), Some(r"D:\projects\roleplay"));
        assert_eq!(shell_path("/d").as_deref(), Some(r"D:\"));
        assert_eq!(shell_path("D:/projects/x y").as_deref(), Some(r"D:\projects\x y"));
        assert_eq!(shell_path("/projects/roleplay"), None);
        assert_eq!(shell_path("//server/share"), None);
        assert_eq!(shell_path("src"), None);
    }

    #[test]
    fn without_mounts_a_path_is_what_it_is() { assert_eq!(local(Path::new("/home/me/project")), PathBuf::from("/home/me/project")) }
}
