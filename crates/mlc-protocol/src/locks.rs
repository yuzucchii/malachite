//! Blocked commands and what to do instead (docs/specs/autonomy.md §4).
//!
//! * [`DEFAULT_LOCKS`] is the one table of commands agents never run, each with the line an agent is told instead.
//!   `mlc-policy` and `mlc-skills` both read it (it replaces their two copies of the `matches!` list).
//! * The owner's changes live in `policy.toml` (`[[block]]` tables and `[defaults] unblocked`); their wire forms are
//!   [`Block`] and [`PolicyView`] (RPC caps `policy.edit.v1`).
//! * [`deny_line`] is the single line an agent sees when it hits a blocked command, on both routes. It is folded into
//!   `PolicyDecision::Deny { reason }`, so the wire does not change.
//!
//! Tool names in the texts are those of the chat-loop route; for Claude Code agents the daemon rewrites them to
//! `mcp__malachite__…` ([`for_claude_code`]).

use crate::ids::{AgentId, CategoryId};
use crate::model::PermissionScope;
use serde::{Deserialize, Serialize};

/// One default blocked group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lock {
    /// Program names (argv0's file name). A name ending in `*` is a prefix (`mkfs*`).
    pub names: &'static [&'static str],
    /// Can never be unblocked (deletes data outside the VCS, kills processes, raises privileges, touches disks or boot,
    /// persists past Malachite, or weakens security). Only its "instead" text can change.
    pub critical: bool,
    /// What the agent is told to do instead.
    pub instead: &'static str,
}

impl Lock {
    /// Does this group cover `program` (a bare name, or a path whose file name is checked)? In any case: the disk of a Mac
    /// ignores it, so `/bin/RM` is `rm`.
    pub fn covers(&self, program: &str) -> bool {
        let name = program_name(program).to_ascii_lowercase();
        self.names.iter().any(|n| match n.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => name == *n,
        })
    }

    /// The first name, as shown in a table row.
    pub fn name(&self) -> &'static str { self.names[0] }
}

/// The file name of a program path (`/bin/rm` → `rm`).
pub fn program_name(program: &str) -> &str { program.rsplit('/').next().unwrap_or(program) }

const DELETE: &str = "Use delete_file: it removes the file and can be undone.";
const KILL: &str = "You can't signal processes. Stop a program you left running with stop_process. A command you start with bash ends when it finishes or times out: give it timeout_secs, and run servers in the same command that uses them. Stop a helper agent with fire_child, a workflow with cancel_workflow.";
const ADMIN: &str = "Nothing runs as admin here. Ask the owner with ask_user, giving the exact command and why; keep working meanwhile.";
const POWER: &str = "Never needed. If you think the computer needs a restart, tell the owner.";
const DISK: &str = "Disk tools are off limits. Use normal file tools inside your workspace; ask the owner for disk work.";
const PERSIST: &str =
    "To run something on a timetable, ask @chordinator for a schedule in plain English (\"every weekday at 9:30\"). Background services: ask the owner.";
const SECURITY: &str = "Mac security settings and the keychain are off limits. For an API key, ask the owner to add it in Settings → Keys.";
const OSASCRIPT: &str = "Controlling other apps is off. Ask the owner, or use a tool Malachite gives you (browser, simulator).";
const DEFAULTS: &str = "Don't change Mac settings. Put settings in the project's own config files, or ask the owner.";
const OWNERSHIP: &str = "Not needed: every file in your working copy is already yours.";
const SYSTEM: &str = "System and network settings are off limits; ask the owner.";
#[cfg(target_os = "linux")]
const ENCLOSED: &str = "Your commands already run in a sandbox of their own, and it holds no second one. Run the program directly.";
#[cfg(target_os = "linux")]
const BUS: &str = "Talking to other programs over the message bus is off. Ask the owner, or use a tool Malachite gives you.";
#[cfg(target_os = "linux")]
const WINDOWS: &str = "Windows programs can't be started from here. Use the Linux version of the tool, or ask the owner.";

/// The default blocked commands (autonomy.md §4.2). The same set as the old `is_hard_locked` lists.
pub const DEFAULT_LOCKS: &[Lock] = &[
    Lock { names: &["rm", "unlink", "rmdir", "shred", "srm"], critical: true, instead: DELETE },
    Lock { names: &["kill", "killall", "pkill", "xkill"], critical: true, instead: KILL },
    Lock { names: &["sudo", "su", "doas"], critical: true, instead: ADMIN },
    Lock { names: &["shutdown", "reboot", "halt", "poweroff"], critical: true, instead: POWER },
    Lock { names: &["dd", "fdisk", "diskutil", "mkfs*", "newfs*"], critical: true, instead: DISK },
    Lock { names: &["mount", "umount"], critical: false, instead: DISK },
    Lock { names: &["launchctl", "crontab"], critical: true, instead: PERSIST },
    Lock { names: &["csrutil", "nvram", "spctl", "tccutil", "security", "pfctl"], critical: true, instead: SECURITY },
    Lock { names: &["osascript"], critical: false, instead: OSASCRIPT },
    Lock { names: &["defaults"], critical: false, instead: DEFAULTS },
    Lock { names: &["chflags", "chown"], critical: false, instead: OWNERSHIP },
    Lock { names: &["systemsetup", "networksetup", "scutil"], critical: false, instead: SYSTEM },
    // What hands work to another process, or makes a sandbox of its own, on Linux.
    #[cfg(target_os = "linux")]
    Lock { names: &["systemctl", "systemd-run", "loginctl", "machinectl", "at", "batch"], critical: true, instead: PERSIST },
    #[cfg(target_os = "linux")]
    Lock { names: &["nsenter", "unshare", "bwrap", "chroot"], critical: true, instead: ENCLOSED },
    #[cfg(target_os = "linux")]
    Lock { names: &["pkexec", "run0", "setcap"], critical: true, instead: ADMIN },
    #[cfg(target_os = "linux")]
    Lock { names: &["busctl", "dbus-send", "gdbus"], critical: false, instead: BUS },
    #[cfg(target_os = "linux")]
    Lock { names: &["chattr"], critical: false, instead: OWNERSHIP },
    #[cfg(target_os = "linux")]
    Lock { names: &["wsl.exe", "cmd.exe", "powershell.exe", "pwsh.exe"], critical: true, instead: WINDOWS },
];

/// The default group that covers `program`, if any.
pub fn default_lock(program: &str) -> Option<&'static Lock> { DEFAULT_LOCKS.iter().find(|l| l.covers(program)) }

/// Is `program` blocked by default (before the owner's changes)? The old `is_hard_locked` / `is_hard_locked_name`.
pub fn is_default_locked(program: &str) -> bool { default_lock(program).is_some() }

/// Is `program` a critical default (never unblockable)?
pub fn is_critical(program: &str) -> bool { default_lock(program).is_some_and(|l| l.critical) }

/// What `find -delete` is told (it is caught by the policy's argument check, not by name).
pub const FIND_DELETE_INSTEAD: &str = DELETE;

/// The one line an agent sees: "`kill` is blocked here. Instead: You can't signal processes. …".
pub fn deny_line(program: &str, instead: &str) -> String {
    let name = program_name(program);
    let instead = instead.trim();
    if instead.is_empty() { format!("`{name}` is blocked here.") } else { format!("`{name}` is blocked here. Instead: {instead}") }
}

/// The Claude Code route's form of a text: the harness tool names become `mcp__malachite__<name>`.
pub fn for_claude_code(text: &str) -> String {
    const TOOLS: &[&str] = &["delete_file", "ask_user", "fire_child", "cancel_workflow", "stop_process", "timeout_secs"];
    let mut out = text.to_string();
    for t in TOOLS {
        if *t == "timeout_secs" {
            continue; // a bash parameter, not a tool
        }
        out = replace_word(&out, t, &format!("mcp__malachite__{t}"));
    }
    out
}

fn replace_word(text: &str, word: &str, with: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(word) {
        let before = rest[..i].chars().next_back();
        let after = rest[i + word.len()..].chars().next();
        let boundary = |c: Option<char>| c.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        out.push_str(&rest[..i]);
        out.push_str(if boundary(before) && boundary(after) { with } else { word });
        rest = &rest[i + word.len()..];
    }
    out.push_str(rest);
    out
}

/// A `[[block]]` of `policy.toml`: a block the owner added, or the owner's text for a default (same `match` = override).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    /// Same glob as `[[rule]]`; a bare word matches the program name.
    #[serde(rename = "match")]
    pub pattern: String,
    /// What the agent is told instead (may be empty).
    #[serde(default)]
    pub instead: String,
}

/// One row of the blocked-commands table (`GetPolicy`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockRow {
    /// The commands of the row (a default group's names, or the owner's one pattern).
    pub names: Vec<String>,
    pub critical: bool,
    /// The text agents get now (the owner's when set).
    pub instead: String,
    /// The built-in text (empty for the owner's own blocks).
    #[serde(default)]
    pub default_instead: String,
    /// A default the owner unblocked (non-critical only).
    #[serde(default)]
    pub unblocked: bool,
    /// Added by the owner (not a default).
    #[serde(default)]
    pub custom: bool,
}

/// A stored pre-approval (`ListApprovals`, `AddApproval`). The wire form of `mlc_policy::Approval`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ApprovalEntry {
    pub scope: PermissionScope,
    /// Set for `Agent` scope.
    #[serde(default)]
    pub agent: Option<AgentId>,
    /// Set for `Category` scope.
    #[serde(default)]
    pub category: Option<CategoryId>,
    pub signature: String,
}

/// What `GetPolicy` answers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyView {
    /// Defaults first (in [`DEFAULT_LOCKS`] order, with the effective text), then the owner's own blocks.
    pub locks: Vec<LockRow>,
    /// The owner's `[[block]]` tables as written.
    #[serde(default)]
    pub blocks: Vec<Block>,
    /// `[defaults] unblocked`.
    #[serde(default)]
    pub unblocked: Vec<String>,
    /// The `[[rule]]` tables, one line each in English (read-only in the UI).
    #[serde(default)]
    pub rules: Vec<String>,
    #[serde(default)]
    pub approvals: Vec<ApprovalEntry>,
    /// Where `policy.toml` lives (the "Edit policy.toml" button).
    #[serde(default)]
    pub path: Option<std::path::PathBuf>,
}

/// The sentence for an attempt to unblock a critical command.
pub fn cant_unblock(program: &str) -> String {
    let name = program_name(program);
    let why = match default_lock(name).map(|l| l.instead) {
        Some(DELETE) => "deleting must stay undoable",
        Some(KILL) => "stopping processes must go through the harness",
        Some(ADMIN) => "nothing runs as admin",
        Some(POWER) if cfg!(target_os = "macos") => "only the owner restarts the Mac",
        Some(POWER) => "only the owner restarts the computer",
        Some(DISK) => "disk tools can't be undone",
        Some(PERSIST) => "nothing may outlive Malachite",
        Some(SECURITY) => "security settings must stay as they are",
        _ => "it is a critical command",
    };
    format!("`{name}` can't be unblocked ({why}); you can change what agents are told instead.")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names of the old `is_hard_locked` list, unchanged.
    const OLD: &[&str] = &[
        "rm", "unlink", "shred", "srm", "rmdir", "xkill", "kill", "killall", "pkill", "sudo", "su", "doas", "shutdown", "reboot", "halt", "poweroff",
        "dd", "fdisk", "diskutil", "launchctl", "csrutil", "nvram", "spctl", "tccutil", "security", "osascript", "defaults", "chflags", "crontab",
        "systemsetup", "networksetup", "scutil", "pfctl", "mount", "umount", "chown",
    ];

    #[test]
    fn the_table_is_the_old_list() {
        for n in OLD {
            assert!(is_default_locked(n), "{n}");
        }
        assert!(is_default_locked("mkfs.ext4") && is_default_locked("newfs_hfs") && is_default_locked("/bin/rm"));
        assert!(is_default_locked("/bin/RM") && is_default_locked("Kill") && is_default_locked("MKFS.ext4") && is_critical("SUDO"));
        assert!(!is_default_locked("ls") && !is_default_locked("rmate") && !is_default_locked("git"));
        let count: usize = DEFAULT_LOCKS.iter().map(|l| l.names.len()).sum();
        #[cfg(not(target_os = "linux"))]
        assert_eq!(count, OLD.len() + 2, "the old list plus mkfs* and newfs*");
        #[cfg(target_os = "linux")]
        assert_eq!(count, OLD.len() + 2 + LINUX.len(), "the old list plus mkfs* and newfs*, and those of Linux");
    }

    #[cfg(target_os = "linux")]
    const LINUX: &[&str] = &[
        "systemctl", "systemd-run", "loginctl", "machinectl", "at", "batch", "nsenter", "unshare", "bwrap", "chroot", "pkexec", "run0", "setcap",
        "busctl", "dbus-send", "gdbus", "chattr", "wsl.exe", "cmd.exe", "powershell.exe", "pwsh.exe",
    ];

    #[cfg(target_os = "linux")]
    #[test]
    fn ways_out_of_a_linux_sandbox_are_blocked() {
        for n in LINUX {
            assert!(is_default_locked(n), "{n}");
        }
        assert!(is_critical("systemd-run") && is_critical("/usr/bin/nsenter") && is_critical("pkexec") && is_critical("CMD.EXE"));
        assert!(!is_default_locked("docker"), "it reaches nothing in the sandbox but the Docker of the agents");
    }

    #[test]
    fn every_default_says_what_to_do_instead() {
        for l in DEFAULT_LOCKS {
            assert!(!l.instead.trim().is_empty(), "{:?}", l.names);
        }
        assert!(is_critical("rm") && is_critical("kill") && is_critical("sudo") && is_critical("crontab"));
        assert!(!is_critical("defaults") && !is_critical("osascript") && !is_critical("mount") && !is_critical("chown"));
    }

    #[test]
    fn deny_lines() {
        assert_eq!(deny_line("/bin/rm", DELETE), "`rm` is blocked here. Instead: Use delete_file: it removes the file and can be undone.");
        assert!(deny_line("kill", KILL).starts_with("`kill` is blocked here. Instead: You can't signal processes."));
        assert!(deny_line("sudo", ADMIN).contains("ask_user"));
        assert_eq!(deny_line("x", "  "), "`x` is blocked here.");
        assert_eq!(
            for_claude_code(&deny_line("rm", DELETE)),
            "`rm` is blocked here. Instead: Use mcp__malachite__delete_file: it removes the file and can be undone."
        );
        assert!(for_claude_code(KILL).contains("mcp__malachite__fire_child") && for_claude_code(KILL).contains(" timeout_secs"));
        assert_eq!(cant_unblock("rm"), "`rm` can't be unblocked (deleting must stay undoable); you can change what agents are told instead.");
    }

    #[test]
    fn blocks_use_match_on_the_wire() {
        let b: Block = serde_json::from_str(r#"{"match":"git push --force*","instead":"Push normally."}"#).unwrap();
        assert_eq!(b.pattern, "git push --force*");
        let v: PolicyView = serde_json::from_str(r#"{"locks":[]}"#).unwrap();
        assert!(v.blocks.is_empty() && v.approvals.is_empty());
    }
}
