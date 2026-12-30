//! The system calls that a confined program does not get, as a seccomp filter for `bwrap --seccomp`.
//!
//! The mounts and namespaces of bubblewrap hold as long as nobody inside can make new ones, look into another process or
//! talk to a part of the kernel that knows nothing of them. So those doors are shut for good: the filter is inherited and
//! can never be taken off.

use libc::{sock_filter, SYS_clone, SYS_ioctl, SYS_socket, SYS_unshare};

const LD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
const JEQ: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
#[cfg(target_arch = "x86_64")]
const JGE: u16 = (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16;
const JSET: u16 = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
const RET: u16 = (libc::BPF_RET | libc::BPF_K) as u16;

/// Offsets in `struct seccomp_data`; the arguments are 64 bits wide and both machines are little endian, so the first
/// half is the low one.
const NR: u32 = 0;
const ARCH: u32 = 4;
const fn arg(n: u32) -> u32 { 16 + 8 * n }

#[cfg(target_arch = "x86_64")]
const THIS_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const THIS_ARCH: u32 = 0xC000_00B7;
/// A program of another machine type has other numbers for its calls: it gets none.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("mlc-jail knows the system calls of x86_64 and aarch64 only");

/// `open_tree_attr`, too new for libc.
const SYS_OPEN_TREE_ATTR: libc::c_long = 467;

/// Flags of clone/unshare that make a new namespace. `CLONE_NEWTIME` shares its bit with the signal number of `clone`, which
/// cannot make one.
const NEW_NAMESPACE: u32 = (libc::CLONE_NEWNS
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET) as u32;
const NEW_TIME: u32 = 0x80;

pub(crate) const TIOCSTI: u32 = 0x5412;
const TIOCLINUX: u32 = 0x541C;

/// Which doors the filter shuts. All of them, but for the tests that show what each one is good for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Doors {
    pub ptrace: bool,
    pub mount: bool,
    pub namespaces: bool,
    pub bpf: bool,
    pub keyrings: bool,
    pub io_uring: bool,
    pub tiocsti: bool,
    pub sockets: bool,
    /// Starting another process (only the readers of untrusted files lose this).
    pub fork: bool,
}

fn denied(d: Doors) -> Vec<(libc::c_long, i32)> {
    let mut v = Vec::new();
    let mut deny = |on: bool, errno: i32, calls: &[libc::c_long]| {
        if on {
            v.extend(calls.iter().map(|c| (*c, errno)));
        }
    };
    deny(d.ptrace, libc::EPERM, &[libc::SYS_ptrace, libc::SYS_process_vm_readv, libc::SYS_process_vm_writev, libc::SYS_pidfd_getfd, libc::SYS_kcmp]);
    deny(
        d.mount,
        libc::EPERM,
        &[
            libc::SYS_mount, libc::SYS_umount2, libc::SYS_pivot_root, libc::SYS_chroot, libc::SYS_open_tree, SYS_OPEN_TREE_ATTR, libc::SYS_move_mount,
            libc::SYS_fsopen, libc::SYS_fsconfig, libc::SYS_fsmount, libc::SYS_fspick, libc::SYS_mount_setattr, libc::SYS_open_by_handle_at,
        ],
    );
    // clone3 has its flags in memory, where a filter cannot look: "no such call" makes the C library use clone.
    deny(d.namespaces, libc::ENOSYS, &[libc::SYS_clone3]);
    deny(d.namespaces, libc::EPERM, &[libc::SYS_setns]);
    deny(d.bpf, libc::EPERM, &[libc::SYS_bpf, libc::SYS_perf_event_open, libc::SYS_userfaultfd, libc::SYS_fanotify_init]);
    deny(d.keyrings, libc::EPERM, &[libc::SYS_keyctl, libc::SYS_add_key, libc::SYS_request_key]);
    // Programs take this for an old kernel and use the ordinary calls.
    deny(d.io_uring, libc::ENOSYS, &[libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register]);
    // For root only, and no program of an agent has a use for them.
    deny(
        true,
        libc::EPERM,
        &[
            libc::SYS_init_module, libc::SYS_finit_module, libc::SYS_delete_module, libc::SYS_kexec_load, libc::SYS_reboot, libc::SYS_swapon, libc::SYS_swapoff,
            libc::SYS_acct, libc::SYS_quotactl, libc::SYS_settimeofday, libc::SYS_clock_settime, libc::SYS_syslog,
        ],
    );
    #[cfg(target_arch = "x86_64")]
    deny(!d.fork, libc::EPERM, &[libc::SYS_fork, libc::SYS_vfork]);
    v
}

fn op(code: u16, k: u32, jt: u8, jf: u8) -> sock_filter { sock_filter { code, jt, jf, k } }

fn errno(e: i32) -> u32 { libc::SECCOMP_RET_ERRNO | e as u32 }

/// The filter as the bytes that `bwrap --seccomp` reads.
pub(crate) fn filter(d: Doors) -> Vec<u8> {
    let mut f = vec![op(LD, ARCH, 0, 0), op(JEQ, THIS_ARCH, 1, 0), op(RET, errno(libc::ENOSYS), 0, 0), op(LD, NR, 0, 0)];
    // The x32 numbers: the same calls by another name.
    #[cfg(target_arch = "x86_64")]
    f.extend([op(JGE, 0x4000_0000, 0, 1), op(RET, errno(libc::ENOSYS), 0, 0)]);
    for (nr, e) in denied(d) {
        f.extend([op(JEQ, nr as u32, 0, 1), op(RET, errno(e), 0, 0)]);
    }
    // Calls that are refused for some arguments. Each block loads the argument and always answers, so the number of the
    // call is still loaded for the block after it.
    let mut when = |nr: libc::c_long, n: u32, tests: &[sock_filter]| {
        f.push(op(JEQ, nr as u32, 0, tests.len() as u8 + 2));
        f.push(op(LD, arg(n), 0, 0));
        f.extend_from_slice(tests);
        f.push(op(RET, libc::SECCOMP_RET_ALLOW, 0, 0));
    };
    let mut clone = Vec::new();
    if d.namespaces {
        clone.extend([op(JSET, NEW_NAMESPACE, 0, 1), op(RET, errno(libc::EPERM), 0, 0)]);
        when(SYS_unshare, 0, &[op(JSET, NEW_NAMESPACE | NEW_TIME, 0, 1), op(RET, errno(libc::EPERM), 0, 0)]);
    }
    if !d.fork {
        // A thread is not another process.
        clone.extend([op(JSET, libc::CLONE_THREAD as u32, 1, 0), op(RET, errno(libc::EPERM), 0, 0)]);
    }
    if !clone.is_empty() {
        when(SYS_clone, 0, &clone);
    }
    if d.tiocsti {
        // The kernel looks at the low half only, and so does this.
        when(SYS_ioctl, 1, &[op(JEQ, TIOCSTI, 1, 0), op(JEQ, TIOCLINUX, 0, 1), op(RET, errno(libc::EPERM), 0, 0)]);
    }
    if d.sockets {
        // Files, IPv4, IPv6 and questions about the network cards. Not AF_VSOCK (the way to the host of a virtual machine:
        // in WSL, to Windows), nor the kernel's crypto, packets, Bluetooth and the rest.
        let ok = [libc::AF_UNIX, libc::AF_INET, libc::AF_INET6, libc::AF_NETLINK];
        let mut t: Vec<sock_filter> = ok.iter().enumerate().map(|(i, a)| op(JEQ, *a as u32, (ok.len() - i) as u8, 0)).collect();
        t.push(op(RET, errno(libc::EAFNOSUPPORT), 0, 0));
        when(SYS_socket, 0, &t);
    }
    f.push(op(RET, libc::SECCOMP_RET_ALLOW, 0, 0));
    f.iter()
        .flat_map(|i| {
            let mut b = [0u8; 8];
            b[..2].copy_from_slice(&i.code.to_ne_bytes());
            b[2] = i.jt;
            b[3] = i.jf;
            b[4..].copy_from_slice(&i.k.to_ne_bytes());
            b
        })
        .collect()
}
