//! Where the folders of mlcd are on this computer. On Windows mlcd runs in a Linux of its own and names its projects as
//! it sees them (`/projects/demo`); the terminal runs on the computer itself, where that is `D:\projects\demo`.
//! Elsewhere mlcd runs next to the app and a path is what it is.

pub(in super::super) use mlc_ui_state::local_path as local;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_git_bash_path_is_a_windows_path() {
        assert_eq!(shell_path("/d/projects/demo").as_deref(), Some(r"D:\projects\demo"));
        assert_eq!(shell_path("/d").as_deref(), Some(r"D:\"));
        assert_eq!(shell_path("D:/projects/x y").as_deref(), Some(r"D:\projects\x y"));
        assert_eq!(shell_path("/projects/demo"), None);
        assert_eq!(shell_path("//server/share"), None);
        assert_eq!(shell_path("src"), None);
    }

}
