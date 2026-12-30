//! Where systemd's unit for sub-zero is, on Linux. One of two starts it: a service of one user, which the person sets up
//! with `mlc subzero install`, or a service of the system that runs as that user, which an installer sets up.

use std::path::{Path, PathBuf};

/// The unit's name, in both places.
pub const UNIT: &str = "malachite.service";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `systemctl --user`: runs while the user is logged in, or always with `loginctl enable-linger`.
    User,
    /// `systemctl`: runs from the start of the machine, as an ordinary user.
    System,
}

impl Kind {
    /// What to type to ask systemd about our unit.
    pub fn status_command(self) -> &'static str {
        match self {
            Kind::User => "systemctl --user status malachite",
            Kind::System => "systemctl status malachite",
        }
    }
}

pub fn unit_file(kind: Kind) -> PathBuf {
    match kind {
        Kind::User => user_unit_in(&dirs::config_dir().unwrap_or_else(|| PathBuf::from(".config"))),
        Kind::System => Path::new("/etc/systemd/system").join(UNIT),
    }
}

/// The unit of a user whose settings are in `config` (`~/.config`).
pub fn user_unit_in(config: &Path) -> PathBuf { config.join("systemd/user").join(UNIT) }

/// The user a unit's text names (`User=`).
pub fn user_of(unit: &str) -> Option<&str> {
    unit.lines().rev().find_map(|l| l.trim().strip_prefix("User=")).map(str::trim).filter(|u| !u.is_empty())
}

/// How sub-zero is installed for whoever runs this program. The system's unit counts only for the user it runs as (and
/// for root, who looks after it): another user of this machine has a sub-zero of their own.
pub fn installed() -> Option<Kind> {
    if let Ok(unit) = std::fs::read_to_string(unit_file(Kind::System)) {
        // SAFETY: getuid never fails.
        let me = unsafe { libc::getuid() };
        if me == 0 || user_of(&unit).and_then(user_id) == Some(me) {
            return Some(Kind::System);
        }
    }
    unit_file(Kind::User).is_file().then_some(Kind::User)
}

/// The number of the user `name`, which may be a number already.
pub fn user_id(name: &str) -> Option<u32> { account(name).map(|a| a.uid).or_else(|| name.parse().ok()) }

/// One line of the list of users.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

pub fn account(name: &str) -> Option<Account> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name).ok()?;
    let mut buf = vec![0 as libc::c_char; 16 << 10];
    // SAFETY: passwd is plain old data; every pointer is valid, and the strings it returns lie in `buf`, which outlives
    // them here.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut found = std::ptr::null_mut();
        if libc::getpwnam_r(name.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) != 0 || found.is_null() {
            return None;
        }
        let home = std::ffi::OsStr::from_bytes(std::ffi::CStr::from_ptr(pw.pw_dir).to_bytes());
        Some(Account { uid: pw.pw_uid, gid: pw.pw_gid, home: home.into() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_user_of_a_unit() {
        assert_eq!(user_of("[Service]\nUser=malachite\nExecStart=x\n"), Some("malachite"));
        assert_eq!(user_of("[Service]\n#User=root\nUser=\n"), None);
    }

    #[test]
    fn knows_the_accounts_of_the_machine() {
        assert_eq!(account("root").map(|a| (a.uid, a.gid)), Some((0, 0)));
        assert_eq!(account("nobody-has-this-name"), None);
        assert_eq!(user_id("1234567"), Some(1_234_567));
    }

    #[test]
    fn the_unit_files() {
        assert_eq!(unit_file(Kind::System), Path::new("/etc/systemd/system/malachite.service"));
        assert_eq!(user_unit_in(Path::new("/home/a/.config")), Path::new("/home/a/.config/systemd/user/malachite.service"));
    }
}
