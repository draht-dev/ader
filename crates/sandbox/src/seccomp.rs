//! The seccomp deny-list. It does not replace Landlock or the mount namespace; it closes what
//! they do not cover: sockets of every family but `AF_UNIX` (and those too where Landlock cannot
//! scope them, see [`UnixSockets`]; a program with a network of its own gets TCP as well), debugging other
//! processes, mounting, kernel-facing interfaces and namespace creation.

use std::collections::BTreeMap;

use seccompiler::{
    apply_filter, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

// Only the x86-64 x32 guard builds filter instructions by hand.
#[cfg(target_arch = "x86_64")]
use seccompiler::sock_filter;

type Rules = BTreeMap<i64, Vec<SeccompRule>>;

/// `kexec_file_load`. The `libc` crate has no constant for it on aarch64 musl; arm64 uses the
/// generic syscall table (`include/uapi/asm-generic/unistd.h`), where it is 294.
#[cfg(all(target_arch = "aarch64", target_env = "musl"))]
const SYS_KEXEC_FILE_LOAD: i64 = 294;
#[cfg(not(all(target_arch = "aarch64", target_env = "musl")))]
const SYS_KEXEC_FILE_LOAD: i64 = libc::SYS_kexec_file_load;

/// Denied with `EPERM`, whatever the arguments.
const DENIED: &[i64] = &[
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_pidfd_getfd,
    libc::SYS_kcmp,
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
    libc::SYS_chroot,
    libc::SYS_move_mount,
    libc::SYS_open_tree,
    libc::SYS_fsopen,
    libc::SYS_fsconfig,
    libc::SYS_fsmount,
    libc::SYS_fspick,
    libc::SYS_mount_setattr,
    libc::SYS_unshare,
    libc::SYS_setns,
    libc::SYS_init_module,
    libc::SYS_finit_module,
    libc::SYS_delete_module,
    libc::SYS_kexec_load,
    SYS_KEXEC_FILE_LOAD,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_keyctl,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    libc::SYS_open_by_handle_at,
    libc::SYS_name_to_handle_at,
    libc::SYS_swapon,
    libc::SYS_swapoff,
    libc::SYS_reboot,
    libc::SYS_acct,
    libc::SYS_quotactl,
    libc::SYS_vhangup,
];

/// Answered with `ENOSYS`, so that libraries fall back to the older call that can be filtered:
/// `clone3` passes its flags in memory, where seccomp cannot see them, and io_uring is a large
/// kernel surface of its own.
const UNIMPLEMENTED: &[i64] =
    &[libc::SYS_clone3, libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register];

/// `clone` flags that create a namespace.
const NAMESPACE_FLAGS: &[i32] = &[
    libc::CLONE_NEWNS,
    libc::CLONE_NEWUSER,
    libc::CLONE_NEWPID,
    libc::CLONE_NEWNET,
    libc::CLONE_NEWIPC,
    libc::CLONE_NEWUTS,
    libc::CLONE_NEWCGROUP,
];

fn rule(conditions: Vec<SeccompCondition>) -> Result<SeccompRule, String> {
    SeccompRule::new(conditions).map_err(|e| e.to_string())
}

fn condition(
    arg: u8,
    len: SeccompCmpArgLen,
    op: SeccompCmpOp,
    value: u64,
) -> Result<SeccompCondition, String> {
    SeccompCondition::new(arg, len, op, value).map_err(|e| e.to_string())
}

/// `x32` makes the program answer every x32 number as well; only the first of the installed
/// filters does, so that the result is that filter's error and not the other's (the kernel
/// would pick one of two different errors).
fn program(rules: Rules, errno: i32, x32: bool) -> Result<BpfProgram, String> {
    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(|e| format!("seccomp: {e}"))?;
    let errno = u32::try_from(errno).map_err(|e| e.to_string())?;
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, SeccompAction::Errno(errno), arch)
        .map_err(|e| e.to_string())?;
    let bpf = BpfProgram::try_from(filter).map_err(|e| e.to_string())?;
    Ok(if x32 { deny_x32(bpf, errno) } else { bpf })
}

/// On x86-64 the x32 ABI shares `AUDIT_ARCH_X86_64` with the native one and marks its calls with
/// bit 30 of the number, so a filter that matches native numbers lets `nr | 0x40000000` fall to
/// the default (allow). Every number with that bit is answered with the error instead.
#[cfg(target_arch = "x86_64")]
fn deny_x32(bpf: BpfProgram, errno: u32) -> BpfProgram {
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JGE_K: u16 = 0x35;
    const BPF_RET_K: u16 = 0x06;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    // `seccomp_data.nr` is at offset 0. The jumps of the original program are relative, so
    // putting instructions in front of it does not disturb them.
    let mut out = vec![
        sock_filter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: 0 },
        sock_filter { code: BPF_JGE_K, jt: 0, jf: 1, k: X32_BIT },
        sock_filter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ERRNO | errno },
    ];
    out.extend(bpf);
    out
}

#[cfg(not(target_arch = "x86_64"))]
fn deny_x32(bpf: BpfProgram, _errno: u32) -> BpfProgram {
    bpf
}

#[cfg(target_arch = "x86_64")]
const X32_BIT: u32 = 0x4000_0000;

/// Whether the program may create `AF_UNIX` sockets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnixSockets {
    /// `socket` and `socketpair` with `AF_UNIX` work: build tools talk to their own children.
    Allowed,
    /// `socket(AF_UNIX, ..)` fails with `EPERM`; `socketpair` still works. For kernels on which
    /// Landlock cannot refuse `connect` to a pathname socket (below ABI 9): a daemon socket such
    /// as Docker's, which a program that reaches it can use to write anywhere, would be open. A
    /// socket pair has no name and connects nothing outside the program's own processes.
    Denied,
}

/// `socket` in a network namespace of its own, where TCP leads to nothing but what the program started itself
/// (and to ader's proxy, if there is one): UNIX sockets and TCP over IPv4 and IPv6. Every other
/// family, and every other type or protocol of those two (UDP, raw, MPTCP, SCTP), is denied.
fn tcp_only() -> Result<Vec<SeccompRule>, String> {
    let arg = |arg, op, value: i32| condition(arg, SeccompCmpArgLen::Dword, op, value as u64);
    // The rest of the argument holds SOCK_CLOEXEC and SOCK_NONBLOCK.
    const TYPE_MASK: u64 = 0xf;
    let mut denied = vec![rule(vec![
        arg(0, SeccompCmpOp::Ne, libc::AF_UNIX)?,
        arg(0, SeccompCmpOp::Ne, libc::AF_INET)?,
        arg(0, SeccompCmpOp::Ne, libc::AF_INET6)?,
    ])?];
    for family in [libc::AF_INET, libc::AF_INET6] {
        for kind in (0..=TYPE_MASK as i32).filter(|kind| *kind != libc::SOCK_STREAM) {
            denied.push(rule(vec![
                arg(0, SeccompCmpOp::Eq, family)?,
                arg(1, SeccompCmpOp::MaskedEq(TYPE_MASK), kind)?,
            ])?);
        }
        denied.push(rule(vec![
            arg(0, SeccompCmpOp::Eq, family)?,
            arg(2, SeccompCmpOp::Ne, 0)?,
            arg(2, SeccompCmpOp::Ne, libc::IPPROTO_TCP)?,
        ])?);
    }
    Ok(denied)
}

fn filter_rules(own_network: bool, unix: UnixSockets) -> Result<Rules, String> {
    let mut eperm: Rules = DENIED.iter().map(|nr| (*nr, Vec::new())).collect();
    let not_unix = |arg| condition(arg, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, libc::AF_UNIX as u64);
    eperm.insert(libc::SYS_socketpair, vec![rule(vec![not_unix(0)?])?]);
    // No rule is a denial whatever the arguments.
    let socket = match unix {
        UnixSockets::Allowed if own_network => tcp_only()?,
        UnixSockets::Allowed => vec![rule(vec![not_unix(0)?])?],
        UnixSockets::Denied => Vec::new(),
    };
    eperm.insert(libc::SYS_socket, socket);
    // Several rules for one call are alternatives: any namespace flag denies it.
    let mut by_flag = Vec::new();
    for flag in NAMESPACE_FLAGS {
        let flag = u64::try_from(*flag).map_err(|e| e.to_string())?;
        by_flag.push(rule(vec![condition(0, SeccompCmpArgLen::Qword, SeccompCmpOp::MaskedEq(flag), flag)?])?);
    }
    eperm.insert(libc::SYS_clone, by_flag);
    // Every process may change the limits of all others of the same user, also of ader: with no more open files it could
    // not search for what a program planted, and with no more time or bytes to write it would end before. Landlock does
    // not forbid that. The first argument is the process (0: the caller itself), the third the new limit (null: only read).
    let another = condition(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, 0)?;
    let change = condition(2, SeccompCmpArgLen::Qword, SeccompCmpOp::Ne, 0)?;
    eperm.insert(libc::SYS_prlimit64, vec![rule(vec![another, change])?]);
    Ok(eperm)
}

/// Installs the filters on the calling thread (and so on everything it starts). The caller has
/// set `no_new_privs`. `own_network`: it is in a network namespace of its own.
pub fn apply(own_network: bool, unix: UnixSockets) -> Result<(), String> {
    let eperm = filter_rules(own_network, unix)?;
    let enosys: Rules = UNIMPLEMENTED.iter().map(|nr| (*nr, Vec::new())).collect();
    for (set, errno, x32) in [(eperm, libc::EPERM, true), (enosys, libc::ENOSYS, false)] {
        let bpf = program(set, errno, x32)?;
        apply_filter(&bpf).map_err(|e| format!("seccomp: {e}"))?;
    }
    Ok(())
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    /// Runs `bpf` for a syscall number the way the kernel does (only what these programs use).
    fn run(bpf: &[sock_filter], nr: u32, arch: u32) -> u32 {
        run_with_args(bpf, nr, arch, [0; 6])
    }

    fn run_with_args(bpf: &[sock_filter], nr: u32, arch: u32, args: [u64; 6]) -> u32 {
        let (mut acc, mut pc) = (0u32, 0usize);
        loop {
            let i = &bpf[pc];
            pc += 1;
            match i.code {
                0x20 => {
                    acc = match i.k {
                        0 => nr,
                        4 => arch,
                        // `args[i]` is at 16 + 8 * i, low word first.
                        16..=63 => {
                            let arg = args[(i.k as usize - 16) / 8];
                            if i.k.is_multiple_of(8) {
                                arg as u32
                            } else {
                                (arg >> 32) as u32
                            }
                        }
                        _ => 0,
                    }
                }
                0x15 => pc += usize::from(if acc == i.k { i.jt } else { i.jf }),
                0x35 => pc += usize::from(if acc >= i.k { i.jt } else { i.jf }),
                0x05 => pc += i.k as usize,
                0x06 => return i.k,
                0x54 => acc &= i.k,
                0x25 => pc += usize::from(if acc > i.k { i.jt } else { i.jf }),
                other => panic!("unexpected instruction {other:#x}"),
            }
        }
    }

    #[test]
    fn x32_numbers_of_denied_calls_do_not_fall_through_to_allow() {
        let mut rules: Rules = BTreeMap::new();
        rules.insert(libc::SYS_ptrace, Vec::new());
        let bpf = program(rules, libc::EPERM, true).unwrap();
        let errno = 0x0005_0000 | u32::try_from(libc::EPERM).unwrap();
        let native = u32::try_from(libc::SYS_ptrace).unwrap();
        let arch = 0xc000_003e; // AUDIT_ARCH_X86_64
        assert_eq!(run(&bpf, native, arch), errno, "the native call is denied");
        assert_eq!(run(&bpf, native | 0x4000_0000, arch), errno, "the same call through the x32 ABI");
        assert_eq!(run(&bpf, 0x4000_0000 | 39, arch), errno, "an x32 call that is not on the list at all");
        assert_eq!(run(&bpf, u32::try_from(libc::SYS_getpid).unwrap(), arch), 0x7fff_0000, "native getpid");
        // The second installed filter leaves x32 numbers to the first, so the answer is its error.
        let mut other: Rules = BTreeMap::new();
        other.insert(libc::SYS_clone3, Vec::new());
        let enosys = program(other, libc::ENOSYS, false).unwrap();
        assert_eq!(run(&enosys, 0x4000_0000 | 39, arch), 0x7fff_0000);
    }

    const ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
    const ALLOW: u32 = 0x7fff_0000;

    fn verdict(unix: UnixSockets, nr: i64, domain: i32) -> u32 {
        let bpf = program(filter_rules(false, unix).unwrap(), libc::EPERM, true).unwrap();
        let mut args = [0u64; 6];
        args[0] = domain as u64;
        run_with_args(&bpf, u32::try_from(nr).unwrap(), ARCH, args)
    }

    #[test]
    fn socket_creation_follows_the_unix_socket_policy() {
        let eperm = 0x0005_0000 | u32::try_from(libc::EPERM).unwrap();
        let cases = [
            // (policy, call, domain, verdict)
            (UnixSockets::Allowed, libc::SYS_socket, libc::AF_UNIX, ALLOW),
            (UnixSockets::Allowed, libc::SYS_socketpair, libc::AF_UNIX, ALLOW),
            (UnixSockets::Denied, libc::SYS_socket, libc::AF_UNIX, eperm),
            (UnixSockets::Denied, libc::SYS_socketpair, libc::AF_UNIX, ALLOW),
        ];
        for (unix, nr, domain, expected) in cases {
            assert_eq!(verdict(unix, nr, domain), expected, "{unix:?} call {nr} domain {domain}");
        }
        // In the network of the machine no other family, whatever the policy: not even a pair.
        for unix in [UnixSockets::Allowed, UnixSockets::Denied] {
            for nr in [libc::SYS_socket, libc::SYS_socketpair] {
                for domain in [libc::AF_INET, libc::AF_INET6, libc::AF_NETLINK, libc::AF_PACKET] {
                    assert_eq!(verdict(unix, nr, domain), eperm, "{unix:?} call {nr} domain {domain}");
                }
            }
        }
        // Calls the policy does not mention are not touched.
        assert_eq!(verdict(UnixSockets::Denied, libc::SYS_getpid, 0), ALLOW);
    }

    /// Otherwise a program could take ader the means to clean up after it, or end it.
    #[test]
    fn a_program_changes_only_its_own_limits() {
        let eperm = 0x0005_0000 | u32::try_from(libc::EPERM).unwrap();
        let bpf = program(filter_rules(false, UnixSockets::Allowed).unwrap(), libc::EPERM, true).unwrap();
        let prlimit = |pid: u64, new: u64| {
            let args = [pid, 7, new, 0x7fff_0000_1000, 0, 0];
            run_with_args(&bpf, u32::try_from(libc::SYS_prlimit64).unwrap(), ARCH, args)
        };
        // Both halves of the pointer count.
        for new in [0x1000, 0x7fff_0000_0000] {
            assert_eq!(prlimit(0, new), ALLOW, "its own");
            assert_eq!(prlimit(4711, new), eperm, "those of another process");
            // The kernel looks only at the lower half of the number.
            assert_eq!(prlimit(1 << 32, new), ALLOW);
        }
        assert_eq!(prlimit(4711, 0), ALLOW, "reading them");
    }

    #[test]
    fn in_a_network_of_its_own_a_program_gets_tcp_and_unix_sockets_only() {
        let eperm = 0x0005_0000 | u32::try_from(libc::EPERM).unwrap();
        let bpf = program(filter_rules(true, UnixSockets::Allowed).unwrap(), libc::EPERM, true).unwrap();
        let socket = |family: i32, kind: i32, protocol: i32| {
            let args = [family as u64, kind as u64, protocol as u64, 0, 0, 0];
            run_with_args(&bpf, u32::try_from(libc::SYS_socket).unwrap(), ARCH, args)
        };
        let flags = libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        for family in [libc::AF_INET, libc::AF_INET6] {
            assert_eq!(socket(family, libc::SOCK_STREAM, 0), ALLOW);
            assert_eq!(socket(family, libc::SOCK_STREAM | flags, libc::IPPROTO_TCP), ALLOW);
            for kind in [libc::SOCK_DGRAM, libc::SOCK_RAW, libc::SOCK_SEQPACKET, libc::SOCK_DCCP] {
                assert_eq!(socket(family, kind | flags, 0), eperm, "family {family} type {kind}");
            }
            for protocol in [libc::IPPROTO_MPTCP, libc::IPPROTO_SCTP] {
                assert_eq!(socket(family, libc::SOCK_STREAM, protocol), eperm, "protocol {protocol}");
            }
        }
        assert_eq!(socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0), ALLOW);
        for family in [libc::AF_NETLINK, libc::AF_PACKET, libc::AF_VSOCK, libc::AF_BLUETOOTH] {
            assert_eq!(socket(family, libc::SOCK_STREAM, 0), eperm, "family {family}");
        }
    }
}
