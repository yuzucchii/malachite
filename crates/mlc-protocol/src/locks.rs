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
    /// What the group is about, in two or three words: the heading of its row.
    pub title: &'static str,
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
const SECURITY: &str = "Mac security settings and the keychain are off limits. For an API key, ask the owner to add it in Settings → Providers.";
const OSASCRIPT: &str = "Controlling other apps is off. Ask the owner, or use a tool Malachite gives you (browser, simulator).";
const DEFAULTS: &str = "Don't change Mac settings. Put settings in the project's own config files, or ask the owner.";
const OWNERSHIP: &str = "Not needed: every file in your working copy is already yours.";
const SYSTEM: &str = "System and network settings are off limits; ask the owner.";
const LOGINS: &str = "Password managers and stored logins are off limits. For an API key, ask the owner to add it in Settings → Providers.";
const ACCOUNTS: &str = "Users, groups and passwords of this computer are off limits; ask the owner.";
const STARTUP: &str = "How the computer starts is off limits. Tell the owner what you need.";
const ENCRYPTION: &str = "Disk encryption and backups are off limits; ask the owner.";
const IMAGES: &str = "Disk images and drives are the owner's to open. Ask the owner, giving the exact command and why.";
const WATCHING: &str = "Reading the network traffic, screen, keys or memory of this computer is off. Take pictures of an app with the tools Malachite gives you (browser, simulator).";
const ATTACK: &str = "Tools for breaking in, guessing passwords or scanning other computers are off limits. Test your own code with its test suite; ask the owner for a security check.";
const MINING: &str = "Mining is never part of the work.";
const TUNNEL: &str = "Opening this computer to the internet is off. Run the server on localhost and look at it with the browser tool; ask the owner if someone else must reach it.";
const PACKAGES: &str = "Don't install software for the whole computer. Use the project's own package manager (npm, cargo, uv, …), or ask the owner to install it.";
#[cfg(target_os = "linux")]
const FIREWALL: &str = "The firewall and the protection of this computer are off limits; ask the owner.";
#[cfg(target_os = "linux")]
const KEYRING: &str = "The keyring is off limits. For an API key, ask the owner to add it in Settings → Providers.";
#[cfg(target_os = "linux")]
const KERNEL: &str = "The kernel and its modules are off limits; ask the owner.";
#[cfg(target_os = "linux")]
const DESKTOP: &str = "Don't change the settings of the desktop. Put settings in the project's own config files, or ask the owner.";
#[cfg(target_os = "linux")]
const ENCLOSED: &str = "Your commands already run in a sandbox of their own, and it holds no second one. Run the program directly.";
#[cfg(target_os = "linux")]
const BUS: &str = "Talking to other programs over the message bus is off. Ask the owner, or use a tool Malachite gives you.";
#[cfg(target_os = "linux")]
const WINDOWS: &str = "Windows programs can't be started from here. Use the Linux version of the tool, or ask the owner.";

/// The default blocked commands (autonomy.md §4.2). The first name of a group stands for it in `policy.toml` and must not change.
///
/// Left out on purpose, because they have a use in a project or are the name of many a folder and of the owner's own programs
/// (`cp app/route …`, `./service`): `init`, `service`, `route`, `format`, `profiles`, `installer`, `skill`, `john`, `ip`,
/// `pass`, `bully`, `inlets`, `gost`, `singularity`, `codesign`, `xattr`, `gdb`, `strace`, `podman`. Those are asked about like
/// every unknown command.
pub const DEFAULT_LOCKS: &[Lock] = &[
    Lock {
        title: "Deleting files",
        names: &[
            "rm", "unlink", "rmdir", "shred", "srm", "wipe", "nwipe", "sfill", "sswap", "sdmem", "grm", "gunlink", "grmdir", "gshred",
            "trash-empty", "trash-rm", "bleachbit", "safe-rm", "rimraf", "del-cli",
        ],
        critical: true,
        instead: DELETE,
    },
    Lock {
        title: "Stopping processes",
        names: &[
            "kill", "killall", "pkill", "xkill", "killall5", "tkill", "snice", "fuser", "gkill", "kill-port", "killport",
            "kill-port-process", "fkill", "fkill-cli", "tree-kill",
        ],
        critical: true,
        instead: KILL,
    },
    Lock {
        title: "Admin rights",
        names: &[
            "sudo", "su", "doas", "sudoedit", "visudo", "sudo-rs", "su-rs", "ksu", "calife", "gosu", "su-exec", "setpriv", "capsh",
            "runuser", "newgrp", "gksu", "gksudo", "kdesu", "kdesudo", "beesu",
        ],
        critical: true,
        instead: ADMIN,
    },
    Lock {
        title: "Restarting",
        names: &[
            "shutdown", "reboot", "halt", "poweroff", "telinit", "pmset", "rtcwake", "kexec", "pm-suspend", "pm-hibernate",
            "pm-suspend-hybrid", "s2ram", "s2disk", "s2both",
        ],
        critical: true,
        instead: POWER,
    },
    Lock {
        title: "Disks and partitions",
        names: &[
            "dd", "fdisk", "diskutil", "mkfs*", "newfs*", "gdd", "dcfldd", "dc3dd", "ddrescue", "dd_rescue", "parted", "gparted",
            "partprobe", "partx", "sfdisk", "cfdisk", "gdisk", "sgdisk", "cgdisk", "pdisk", "gpt", "wipefs", "blkdiscard", "badblocks",
            "mke2fs", "mkdosfs", "mkntfs", "mkswap", "swapon", "swapoff", "losetup", "dmsetup", "lvm", "lvcreate", "lvremove", "lvresize",
            "lvreduce", "lvextend", "lvchange", "lvconvert", "lvrename", "vgcreate", "vgremove", "vgreduce", "vgextend", "vgchange",
            "vgrename", "pvcreate", "pvremove", "pvmove", "pvresize", "pvchange", "mdadm", "zpool", "zfs", "btrfs", "bcachefs", "fsck*",
            "e2fsck", "xfs_*", "tune2fs", "resize2fs", "debugfs", "e2image", "e2label", "ntfsfix", "ntfsresize", "ntfsclone", "fatlabel",
            "hdparm", "sdparm", "nvme", "fstrim", "testdisk", "photorec", "flashrom", "fwupdmgr", "fwupdtool", "asr", "partclone*",
            "partimage", "clonezilla", "ocs-sr", "ocs-onthefly", "growpart", "sg_format", "sg_sanitize", "sg_dd", "sg_raw", "sg_unmap",
            "sg_write_same", "zerofree", "fsarchiver", "kpartx", "dmraid", "iscsiadm", "storcli", "storcli64", "perccli", "perccli64",
            "megacli", "megacli64", "vgcfgrestore", "ventoy", "ventoy2disk.sh", "woeusb", "rpi-imager", "trimforce",
        ],
        critical: true,
        instead: DISK,
    },
    Lock {
        title: "Mounting",
        names: &[
            "mount", "umount", "mount_*", "fusermount", "fusermount3", "sshfs", "mknod",
        ],
        critical: false,
        instead: DISK,
    },
    Lock {
        title: "Disk images and drives",
        names: &[
            "hdiutil", "eject", "udisksctl",
        ],
        critical: false,
        instead: IMAGES,
    },
    Lock {
        title: "Encryption and backups",
        names: &[
            "fdesetup", "cryptsetup", "veritysetup", "integritysetup", "tmutil", "timeshift", "veracrypt", "truecrypt", "gocryptfs",
            "encfs", "cryfs", "fscrypt", "clevis", "systemd-cryptenroll", "cryptsetup-reencrypt", "snapper", "btrbk", "deja-dup",
        ],
        critical: true,
        instead: ENCRYPTION,
    },
    Lock {
        title: "How it starts",
        names: &[
            "bless", "efibootmgr", "bootctl", "grub-install", "grub2-install", "grub-mkconfig", "grub2-mkconfig", "update-grub", "mokutil",
            "sbctl", "dracut", "mkinitcpio", "update-initramfs", "lilo", "syslinux", "extlinux", "startosinstall", "softwareupdate",
            "mkinitrd", "update-grub2", "grub-set-default", "grub2-set-default", "grub-reboot", "grub2-reboot", "grub-editenv",
            "grub2-editenv", "grub-bios-setup", "grub2-bios-setup", "grubby", "refind-install", "refind-mkdefault", "kernel-install",
            "fw_setenv", "rpi-update", "rpi-eeprom-update", "rpi-eeprom-config", "raspi-config", "createinstallmedia", "bputil",
        ],
        critical: true,
        instead: STARTUP,
    },
    Lock {
        title: "Timetables and services",
        names: &[
            "launchctl", "crontab", "anacron", "fcrontab", "sfltool", "supervisorctl", "supervisord", "start-stop-daemon", "incrontab",
        ],
        critical: true,
        instead: PERSIST,
    },
    Lock {
        title: "Mac security",
        names: &[
            "csrutil", "nvram", "spctl", "tccutil", "security", "pfctl", "socketfilterfw", "systemextensionsctl", "kextload", "kextunload",
            "kextutil", "kmutil", "kextcache", "authopen", "devtoolssecurity", "ipfw", "systemkeychain",
        ],
        critical: true,
        instead: SECURITY,
    },
    Lock {
        title: "Users and passwords",
        names: &[
            "passwd", "chpasswd", "gpasswd", "useradd", "userdel", "usermod", "adduser", "deluser", "groupadd", "groupdel", "groupmod",
            "addgroup", "delgroup", "vipw", "vigr", "chsh", "chfn", "chage", "newusers", "pwconv", "pwunconv", "dscl", "sysadminctl",
            "dseditgroup", "dsenableroot", "dsconfigad", "dsconfigldap", "dsimport", "pwpolicy", "odutil", "groupmems", "grpconv",
            "grpunconv", "lpasswd", "luseradd", "luserdel", "lusermod", "lgroupadd", "lgroupdel", "lgroupmod", "sulogin", "smbpasswd",
            "pdbedit", "samba-tool", "adcli", "kpasswd", "kadmin", "kadmin.local", "kdb5_util",
        ],
        critical: true,
        instead: ACCOUNTS,
    },
    Lock {
        title: "Password managers",
        names: &[
            "op", "bw", "bws", "rbw", "rbw-agent", "lpass", "gopass", "keepassxc-cli", "kpcli", "dcli", "aws-vault",
            "docker-credential-desktop", "docker-credential-desktop.exe", "docker-credential-osxkeychain",
            "docker-credential-secretservice", "docker-credential-pass", "docker-credential-wincred", "docker-credential-wincred.exe",
            "docker-credential-ecr-login", "docker-credential-gcr", "docker-credential-gcloud", "git-credential-store",
            "git-credential-cache", "git-credential-manager", "git-credential-manager-core", "git-credential-manager.exe",
            "git-credential-osxkeychain", "git-credential-libsecret", "git-credential-gnome-keyring", "git-credential-wincred",
            "git-credential-netrc", "git-credential-oauth",
        ],
        critical: true,
        instead: LOGINS,
    },
    Lock {
        title: "Controlling other apps",
        names: &[
            "osascript", "osacompile", "cliclick",
        ],
        critical: false,
        instead: OSASCRIPT,
    },
    Lock {
        title: "Mac settings",
        names: &[
            "defaults", "mdutil",
        ],
        critical: false,
        instead: DEFAULTS,
    },
    Lock {
        title: "Owner of files",
        names: &[
            "chflags", "chown", "gchown", "setfacl", "chgrp", "gchgrp",
        ],
        critical: false,
        instead: OWNERSHIP,
    },
    Lock {
        title: "System and network settings",
        names: &[
            "systemsetup", "networksetup", "scutil", "scselect", "languagesetup", "cupsctl", "lpadmin", "airport", "nmcli", "nmtui",
            "wpa_cli", "wg", "wg-quick", "openvpn", "tailscale", "zerotier-cli", "tailscaled", "netbird", "nordvpn", "mullvad",
            "expressvpn", "protonvpn", "protonvpn-cli", "warp-cli", "piactl", "openconnect", "openfortivpn", "vpnc", "pppd",
        ],
        critical: false,
        instead: SYSTEM,
    },
    Lock {
        title: "Watching the computer",
        names: &[
            "screencapture", "tcpdump", "tshark", "dumpcap", "tcpflow", "ngrep", "dtruss", "gcore", "scanmem", "logkeys", "wireshark",
            "termshark", "mitmproxy", "mitmdump", "mitmweb", "dsniff", "urlsnarf", "driftnet", "dtrace", "eslogger", "fs_usage",
            "sysdiagnose", "imagesnap",
        ],
        critical: false,
        instead: WATCHING,
    },
    Lock {
        title: "Attack tools",
        names: &[
            "nmap", "zenmap", "masscan", "zmap", "rustscan", "hping3", "arpspoof", "dnsspoof", "macchanger", "ettercap", "bettercap",
            "aircrack-ng", "airmon-ng", "airodump-ng", "aireplay-ng", "reaver", "wifite", "hydra", "medusa", "ncrack", "patator", "hashcat",
            "unshadow", "sqlmap", "commix", "nikto", "wpscan", "gobuster", "dirbuster", "msfconsole", "msfvenom", "msfdb", "msfrpcd",
            "evil-winrm", "crackmapexec", "netexec", "mimikatz", "lazagne", "linpeas", "linpeas.sh", "pspy", "pspy64", "slowloris",
            "slowhttptest", "goldeneye", "setoolkit", "beef-xss", "weevely", "pwncat", "pwncat-cs", "sliver-server", "sliver-client", "nxc",
            "ffuf", "feroxbuster", "dirb", "dirsearch", "wfuzz", "nuclei", "amass", "subfinder", "naabu", "arp-scan", "netdiscover",
            "nbtscan", "onesixtyone", "unicornscan", "dnsrecon", "dnsenum", "wafw00f", "whatweb", "kismet", "mdk3", "mdk4", "hcxdumptool",
            "hcxpcapngtool", "cowpatty", "pixiewps", "airbase-ng", "airgeddon", "mitm6", "sslstrip", "dnschef", "impacket-*",
            "secretsdump.py", "ntlmrelayx.py", "psexec.py", "wmiexec.py", "smbexec.py", "atexec.py", "dcomexec.py", "getnpusers.py",
            "getuserspns.py", "enum4linux", "enum4linux-ng", "smbmap", "kerbrute", "bloodhound-python", "certipy-ad", "chntpw", "ophcrack",
            "rcrack", "cewl", "xhydra", "fcrackzip", "pdfcrack", "linenum.sh", "winpeas", "winpeas.bat", "winpeas.ps1", "winpeas.exe",
            "winpeasany.exe", "winpeasx64.exe", "winpeasx86.exe", "linux-exploit-suggester", "linux-exploit-suggester.sh", "searchsploit",
            "xsstrike", "dalfox", "autorecon", "zaproxy", "burpsuite", "evilginx", "evilginx2", "gophish", "recon-ng", "theharvester",
        ],
        critical: true,
        instead: ATTACK,
    },
    Lock {
        title: "Mining",
        names: &[
            "xmrig", "xmr-stak", "minerd", "cpuminer", "cpuminer-multi", "cgminer", "bfgminer", "ethminer", "nbminer", "t-rex",
            "phoenixminer", "lolminer", "ccminer", "sgminer", "nanominer", "teamredminer", "srbminer-multi", "wildrig-multi", "bzminer",
            "p2pool", "xmrig-proxy",
        ],
        critical: true,
        instead: MINING,
    },
    Lock {
        title: "Tunnels to the internet",
        names: &[
            "ngrok", "cloudflared", "frpc", "frps", "chisel", "ligolo-ng", "tmate", "sshuttle", "localtunnel", "iodine", "dnscat2",
            "ssh-copy-id", "rathole", "pagekite", "pagekite.py", "zrok", "inlets-pro", "tunnelto", "tunnelmole", "tmole", "untun", "pinggy",
            "ptunnel", "ptunnel-ng", "udp2raw", "dns2tcp", "dns2tcpd", "dns2tcpc", "wstunnel", "gs-netcat", "autossh", "proxychains",
            "proxychains4", "tor", "torsocks", "torify", "croc", "devtunnel",
        ],
        critical: false,
        instead: TUNNEL,
    },
    Lock {
        title: "Remote control",
        names: &[
            "sshd", "dropbear", "telnetd", "teamviewer", "anydesk", "rustdesk", "x11vnc", "vncserver", "tigervncserver", "x0vncserver",
            "x0tigervncserver", "xrdp", "upterm", "gotty", "ttyd", "sshx",
        ],
        critical: false,
        instead: TUNNEL,
    },
    Lock {
        title: "Software of the system",
        names: &[
            "apt", "apt-get", "aptitude", "dpkg", "dnf", "yum", "rpm", "zypper", "pacman", "yay", "paru", "apk", "emerge", "xbps-install",
            "eopkg", "snap", "flatpak", "nix-env", "mas", "apt-key", "apt-mark", "add-apt-repository", "apt-add-repository",
            "dpkg-reconfigure", "nala", "gdebi", "unattended-upgrade", "unattended-upgrades", "do-release-upgrade", "dnf5", "microdnf",
            "rpm-ostree", "transactional-update", "pikaur", "pamac", "opkg", "xbps-remove", "pkcon",
        ],
        critical: false,
        instead: PACKAGES,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Services and timetables of Linux",
        names: &[
            "systemctl", "systemd-run", "loginctl", "machinectl", "at", "batch", "atrm", "atd", "crond", "rc-service", "rc-update",
            "chkconfig", "update-rc.d", "invoke-rc.d", "initctl", "runsv", "runsvdir", "s6-svc", "s6-svscan", "systemd-tmpfiles",
            "systemd-sysusers", "portablectl",
        ],
        critical: true,
        instead: PERSIST,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Sandboxes",
        names: &[
            "nsenter", "unshare", "bwrap", "chroot", "firejail", "systemd-nspawn", "lxc", "lxc-start", "lxc-attach", "lxd", "incus", "ctr",
            "runc", "crun", "crictl", "nerdctl", "pivot_root", "switch_root", "proot", "fakechroot", "arch-chroot", "debootstrap",
            "schroot", "gchroot", "lxc-execute", "lxc-unshare", "lxc-usernsexec", "apptainer", "distrobox", "flatpak-spawn", "containerd",
            "dockerd", "dockerd-rootless.sh", "dockerd-rootless-setuptool.sh", "rootlesskit", "runsc", "nsjail", "minijail0", "newuidmap",
            "newgidmap",
        ],
        critical: true,
        instead: ENCLOSED,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Admin rights of Linux",
        names: &[
            "pkexec", "run0", "setcap", "pam_tally2", "faillock", "pam-auth-update", "authselect", "authconfig", "homectl",
        ],
        critical: true,
        instead: ADMIN,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Firewall and protection",
        names: &[
            "nft", "iptables*", "ip6tables*", "ufw", "firewall-cmd", "ebtables*", "arptables*", "ipset", "setenforce", "semanage",
            "semodule", "setsebool", "restorecon", "chcon", "load_policy", "aa-disable", "aa-complain", "aa-teardown", "aa-exec",
            "aa-remove-unknown", "apparmor_parser", "auditctl", "augenrules", "fail2ban-client", "usbguard", "shorewall",
            "netfilter-persistent", "xtables-nft-multi", "xtables-legacy-multi", "conntrack", "runcon", "newrole", "setfiles", "fixfiles",
            "aa-enforce", "aa-audit", "aa-genprof", "aa-logprof", "opensnitchd",
        ],
        critical: true,
        instead: FIREWALL,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Keyring",
        names: &[
            "secret-tool", "keyctl", "gnome-keyring-daemon", "kwallet-query", "kwalletcli",
        ],
        critical: true,
        instead: KEYRING,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Kernel",
        names: &[
            "insmod", "modprobe", "rmmod", "depmod", "kmod", "dkms", "bpftool", "bpftrace", "stap", "kpatch", "staprun", "sysdig",
            "trace-cmd", "kdumpctl", "akmods", "udevadm", "setpci", "wrmsr", "rdmsr", "devmem", "devmem2", "ipmitool", "i2cset",
            "i2ctransfer", "cpupower",
        ],
        critical: true,
        instead: KERNEL,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Message bus",
        names: &[
            "busctl", "dbus-send", "gdbus", "qdbus", "qdbus6", "dbus-launch", "dbus-run-session", "dbus-monitor",
            "dbus-update-activation-environment", "qdbus-qt5",
        ],
        critical: false,
        instead: BUS,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Settings of the desktop",
        names: &[
            "gsettings", "dconf", "xfconf-query", "kwriteconfig5", "kwriteconfig6", "gconftool-2", "update-alternatives",
        ],
        critical: false,
        instead: DESKTOP,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Settings of the system",
        names: &[
            "hostnamectl", "timedatectl", "localectl", "resolvectl", "hwclock", "ntpdate", "netplan", "ifup", "ifdown", "iwconfig", "iw",
            "brctl", "ethtool", "tc", "dhclient", "dhcpcd", "ldconfig", "networkctl", "iwctl", "wpa_supplicant", "hostapd", "rfkill",
            "bluetoothctl", "chronyc",
        ],
        critical: false,
        instead: SYSTEM,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Mouse, keys and screen",
        names: &[
            "xdotool", "ydotool", "wtype", "xte", "xinput", "evtest", "grim", "scrot", "slurp", "wf-recorder", "xwd", "maim", "flameshot",
            "gnome-screenshot", "fswebcam",
        ],
        critical: false,
        instead: WATCHING,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Attributes of files",
        names: &[
            "chattr", "setfattr",
        ],
        critical: false,
        instead: OWNERSHIP,
    },
    #[cfg(target_os = "linux")]
    Lock {
        title: "Windows programs",
        names: &[
            "wsl.exe", "cmd.exe", "powershell.exe", "pwsh.exe", "wslg.exe", "wslconfig.exe", "wt.exe", "reg.exe", "regedit.exe", "sc.exe",
            "schtasks.exe", "taskkill.exe", "wmic.exe", "net.exe", "net1.exe", "netsh.exe", "bcdedit.exe", "bootrec.exe", "diskpart.exe",
            "format.com", "vssadmin.exe", "wbadmin.exe", "cipher.exe", "takeown.exe", "icacls.exe", "cacls.exe", "attrib.exe",
            "rundll32.exe", "regsvr32.exe", "mshta.exe", "cscript.exe", "wscript.exe", "msiexec.exe", "certutil.exe", "bitsadmin.exe",
            "explorer.exe", "shutdown.exe", "runas.exe", "fsutil.exe", "manage-bde.exe", "wevtutil.exe", "auditpol.exe", "secedit.exe",
            "installutil.exe", "msbuild.exe", "pnputil.exe", "dism.exe", "cmdkey.exe", "vaultcmd.exe", "rasdial.exe", "mstsc.exe",
            "control.exe", "winget.exe", "bash.exe", "sudo.exe", "gsudo.exe", "powershell_ise.exe", "forfiles.exe", "winrs.exe",
            "psexec.exe", "psexec64.exe", "tskill.exe", "pskill.exe", "pskill64.exe", "psshutdown.exe", "logoff.exe", "sdelete.exe",
            "sdelete64.exe", "procdump.exe", "procdump64.exe", "diskshadow.exe", "esentutl.exe", "chkdsk.exe", "mountvol.exe",
            "reagentc.exe", "bcdboot.exe", "powercfg.exe", "setx.exe", "regini.exe",
        ],
        critical: true,
        instead: WINDOWS,
    },
];

/// The default group that covers `program`, if any.
pub fn default_lock(program: &str) -> Option<&'static Lock> { DEFAULT_LOCKS.iter().find(|l| l.covers(program)) }

/// Is `program` blocked by default (before the owner's changes)? The old `is_hard_locked` / `is_hard_locked_name`.
pub fn is_default_locked(program: &str) -> bool { default_lock(program).is_some() }

/// Is `program` one of the blocked tools that install software for the whole computer (`apt`, `snap`)? Agents never run
/// them, but a skill that names one is no attack.
pub fn installs(program: &str) -> bool { default_lock(program).is_some_and(|l| l.instead == PACKAGES) }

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
    /// What a default group is about ("Deleting files"). Empty for the owner's own blocks, and from an older mlcd.
    #[serde(default)]
    pub title: String,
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
        Some(ACCOUNTS) => "users and passwords are the owner's",
        Some(LOGINS) => "stored logins are the owner's",
        Some(STARTUP) => "the computer must keep starting",
        Some(ENCRYPTION) => "encrypted disks and backups can't be brought back",
        Some(ATTACK) => "agents don't attack anything",
        Some(MINING) => "it only uses up the computer",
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
        // What was critical stays so, and what the owner could allow can still be allowed.
        let open = ["osascript", "defaults", "chflags", "chown", "mount", "umount", "systemsetup", "networksetup", "scutil"];
        for n in OLD {
            assert_eq!(is_critical(n), !open.contains(n), "{n}");
        }
    }

    /// The first group that covers a name decides, so a second one with it would never be used.
    #[test]
    fn no_name_is_listed_twice() {
        for (i, l) in DEFAULT_LOCKS.iter().enumerate() {
            assert!(!l.title.is_empty() && !l.names[0].ends_with('*'), "{:?}", l.names);
            for n in l.names {
                let bare = n.trim_end_matches('*');
                assert_eq!(bare, bare.to_ascii_lowercase(), "names are compared in lower case");
                assert_eq!(DEFAULT_LOCKS.iter().position(|l| l.covers(bare)), Some(i), "{n}");
                assert_eq!(l.names.iter().filter(|m| *m == n).count(), 1, "{n}");
            }
        }
    }

    #[test]
    fn dangerous_tools_of_every_kind_are_blocked() {
        for n in [
            "visudo", "gosu", "parted", "wipefs", "lvremove", "zpool", "fsck.ext4", "xfs_repair", "cryptsetup", "tmutil", "efibootmgr", "userdel", "chpasswd",
            "dscl", "kextload", "nmap", "sqlmap", "msfconsole", "xmrig", "ngrok", "apt-get", "screencapture", "hdiutil", "DevToolsSecurity", "op",
            "docker-credential-osxkeychain", "kill-port", "rimraf", "partclone.ext4", "MegaCli64", "veracrypt", "grub-reboot", "pdbedit", "mitmproxy",
            "impacket-secretsdump", "theHarvester", "SRBMiner-MULTI", "sshd", "anydesk", "rpm-ostree", "mullvad", "chgrp", "createinstallmedia",
        ] {
            assert!(is_default_locked(n), "{n}");
        }
        assert!(installs("apt") && !installs("rm") && !installs("ls"));
        // Of use in a project, or the name of a folder or of a program of the owner.
        for n in [
            "init", "service", "route", "format", "profiles", "installer", "skill", "ip", "codesign", "xattr", "gdb", "brew", "docker", "podman", "tmux", "pass",
            "bully", "inlets", "gost", "singularity", "john", "cdk", "siege", "trufflehog", "git", "gh", "kubectl",
        ] {
            assert!(!is_default_locked(n), "{n}");
        }
    }

    #[cfg(target_os = "linux")]
    const LINUX: &[&str] = &[
        "systemctl", "systemd-run", "loginctl", "machinectl", "at", "batch", "nsenter", "unshare", "bwrap", "chroot", "pkexec", "run0", "setcap",
        "busctl", "dbus-send", "gdbus", "chattr", "dockerd", "nsjail", "apptainer", "udevadm", "runcon", "wsl.exe", "cmd.exe", "powershell.exe", "pwsh.exe",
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
