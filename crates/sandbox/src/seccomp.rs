//! The seccomp deny-list. It does not replace Landlock or the mount namespace; it closes what
//! they do not cover: sockets of every family but `AF_UNIX`, debugging other processes,
//! mounting, kernel-facing interfaces and namespace creation.

use std::collections::BTreeMap;

use seccompiler::{
    apply_filter, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

use crate::spec::Net;

type Rules = BTreeMap<i64, Vec<SeccompRule>>;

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
    libc::SYS_kexec_file_load,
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

fn program(rules: Rules, errno: i32) -> Result<BpfProgram, String> {
    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(|e| format!("seccomp: {e}"))?;
    let errno = u32::try_from(errno).map_err(|e| e.to_string())?;
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, SeccompAction::Errno(errno), arch)
        .map_err(|e| e.to_string())?;
    BpfProgram::try_from(filter).map_err(|e| e.to_string())
}

/// Installs the filters on the calling thread (and so on everything it starts). The caller has
/// set `no_new_privs`.
pub fn apply(net: Net) -> Result<(), String> {
    let mut eperm: Rules = DENIED.iter().map(|nr| (*nr, Vec::new())).collect();
    match net {
        Net::None => {
            let not_unix =
                |arg| condition(arg, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, libc::AF_UNIX as u64);
            for nr in [libc::SYS_socket, libc::SYS_socketpair] {
                eperm.insert(nr, vec![rule(vec![not_unix(0)?])?]);
            }
        }
    }
    // Several rules for one call are alternatives: any namespace flag denies it.
    let mut by_flag = Vec::new();
    for flag in NAMESPACE_FLAGS {
        let flag = u64::try_from(*flag).map_err(|e| e.to_string())?;
        by_flag.push(rule(vec![condition(0, SeccompCmpArgLen::Qword, SeccompCmpOp::MaskedEq(flag), flag)?])?);
    }
    eperm.insert(libc::SYS_clone, by_flag);

    let enosys: Rules = UNIMPLEMENTED.iter().map(|nr| (*nr, Vec::new())).collect();
    for (rules, errno) in [(eperm, libc::EPERM), (enosys, libc::ENOSYS)] {
        let bpf = program(rules, errno)?;
        apply_filter(&bpf).map_err(|e| format!("seccomp: {e}"))?;
    }
    Ok(())
}
