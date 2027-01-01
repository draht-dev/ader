//! Landlock: the file-system and network rules of the native backend.

use std::collections::BTreeSet;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use landlock::{
    make_bitflags, Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, PathBeneath, PathFd,
    Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr, RulesetStatus, Scope, ABI,
};

use rustix::fs::{fstat, openat2, FileType, Mode, OFlags, ResolveFlags, CWD};
use rustix::io::Errno;

use crate::seccomp::UnixSockets;
use crate::spec::Spec;
use crate::{DEVICE_FILES, PROC_FILES, SYSTEM_READ};

/// The oldest Landlock ABI the native backend accepts, and what it guarantees (the mandatory
/// properties, which `docs/sandbox.md` lists too): V3 (Linux 6.2) is the first that can deny
/// `truncate(2)` (without it a file that the program may not write can still be emptied) and,
/// since V2, `refer` (without it a hard link makes a protected file writable under another
/// name). On an older kernel the backend is not weakened but unavailable.
pub const MIN_ABI: ABI = ABI::V3;

/// The first ABI that can refuse `connect(2)` to a pathname UNIX socket (`ResolveUnix`). Below it a
/// program could reach the Docker or an ssh-agent socket the user can open, so seccomp refuses to
/// create UNIX sockets instead (see [`unix_sockets`]).
const RESOLVE_UNIX_ABI: ABI = ABI::V9;

/// What seccomp must do about UNIX sockets when Landlock enforces `abi`: where Landlock cannot
/// scope them, they cannot be created.
pub fn unix_sockets(abi: ABI) -> UnixSockets {
    if abi >= RESOLVE_UNIX_ABI {
        UnixSockets::Allowed
    } else {
        UnixSockets::Denied
    }
}

/// What a write grant gives: everything that changes the tree, but no reading. Reading is the
/// business of the read list, so that `read` and `write` stay independent.
fn write_only() -> BitFlags<AccessFs> {
    AccessFs::from_all(MIN_ABI) & !AccessFs::from_read(MIN_ABI)
}

/// Restricts the calling thread, and everything it starts, to the rules of `spec`, and returns
/// the ABI that is enforced (at most the one in `spec.landlock_abi_cap`). Fails when the kernel is
/// older than [`MIN_ABI`].
pub fn restrict(spec: &Spec) -> Result<ABI, String> {
    let all = AccessFs::from_all(MIN_ABI);
    // Newer features are used when the kernel has them: pathname UNIX sockets (V9), TCP (V4),
    // signals to and abstract sockets of processes outside the sandbox (V6).
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(all)
        .map_err(|e| format!("Landlock ABI 3 (Linux 6.2) or newer is required: {e}"))?
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::ResolveUnix)
        .and_then(|r| r.handle_access(AccessNet::from_all(ABI::V4)))
        .and_then(|r| r.scope(make_bitflags!(Scope::{AbstractUnixSocket | Signal})))
        .map_err(|e| format!("Landlock: {e}"))?
        .create()
        .map_err(|e| format!("Landlock: {e}"))?;

    let read = AccessFs::from_read(MIN_ABI);
    let file = AccessFs::from_file(MIN_ABI);
    let own_proc = PathBuf::from(format!("/proc/{}", std::process::id()));
    let reads: Vec<PathBuf> = SYSTEM_READ
        .iter()
        .chain(PROC_FILES)
        .map(PathBuf::from)
        .chain(spec.read.iter().map(|p| p.to_path()))
        // The program's own `/proc/<pid>`: this process becomes the program, so the pid is the same.
        .chain([own_proc])
        .collect();
    let scratch = spec.scratch.to_path();
    let devices: Vec<&Path> = DEVICE_FILES.iter().map(Path::new).collect();
    let rules = reads
        .iter()
        .map(|p| (p.as_path(), read))
        .chain([(scratch.as_path(), all)])
        .chain(devices.into_iter().map(|p| (p, file)));
    let hidden: BTreeSet<PathBuf> = spec.hidden.iter().map(|(path, _)| path.to_path()).collect();
    for (path, access) in rules {
        if path.ancestors().any(|above| hidden.contains(above)) {
            continue;
        }
        if holds(&hidden, path) {
            ruleset = around(ruleset, path, access, &hidden)?;
            continue;
        }
        // A path that does not exist (or cannot be opened) grants nothing: that only narrows the rules.
        let Ok(fd) = PathFd::new(path) else { continue };
        // Directory-only rights are refused for a file.
        let access = if path.is_dir() { access } else { access & file };
        if access.is_empty() {
            continue;
        }
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|e| format!("Landlock rule for {}: {e}", path.display()))?;
    }
    for path in &spec.write {
        let path = path.to_path();
        // ader looked at it a moment ago. Meanwhile somebody, like a program of another ader, can have put a link there that
        // leads out of the project, or a directory that holds a repository.
        let replaced = || {
            format!("`{}` was replaced while the program was being started. Run it again.", path.display())
        };
        let flags = OFlags::PATH | OFlags::CLOEXEC;
        let fd = match openat2(CWD, &path, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS) {
            Ok(fd) => fd,
            Err(Errno::LOOP) => return Err(replaced()),
            // It is gone.
            Err(Errno::NOENT | Errno::NOTDIR) => continue,
            // Without the right the program would fail for no reason that anybody could see.
            Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
        };
        let stat = fstat(&fd).map_err(|e| format!("cannot examine {}: {e}", path.display()))?;
        #[allow(clippy::unnecessary_cast)]
        let id = (stat.st_dev as u64, stat.st_ino as u64);
        let access = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory if !spec.write_dirs.contains(&id) => return Err(replaced()),
            FileType::Directory => write_only(),
            _ => write_only() & file,
        };
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|e| format!("Landlock rule for {}: {e}", path.display()))?;
    }

    // Landlock sets `no_new_privs` itself.
    let status = ruleset.restrict_self().map_err(|e| format!("Landlock: {e}"))?;
    if status.ruleset == RulesetStatus::NotEnforced {
        return Err("Landlock is not enforced on this kernel".into());
    }
    let abi = ABI::from(status.landlock);
    Ok(spec.landlock_abi_cap.map_or(abi, |cap| abi.min(ABI::from(i32::from(cap)))))
}

/// Whether one of `hidden` is `path` or in it. What is in a directory comes right after it in this order.
fn holds(hidden: &BTreeSet<PathBuf>, path: &Path) -> bool {
    hidden
        .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
        .next()
        .is_some_and(|next| next.starts_with(path))
}

/// Grants `access` to all in the directory `top` but what is `hidden`. Grants only add up, so a directory on the way to
/// something hidden gets none as a whole, and each of its other entries gets one. Names can be listed everywhere below
/// `top`: without that a program would find nothing in such a directory, and often not say so.
fn around(
    mut ruleset: RulesetCreated,
    top: &Path,
    access: BitFlags<AccessFs>,
    hidden: &BTreeSet<PathBuf>,
) -> Result<RulesetCreated, String> {
    let failed =
        |path: &Path, e: &dyn std::fmt::Display| format!("Landlock rule for {}: {e}", path.display());
    let fd = PathFd::new(top).map_err(|e| failed(top, &e))?;
    ruleset =
        ruleset.add_rule(PathBeneath::new(fd, access & AccessFs::ReadDir)).map_err(|e| failed(top, &e))?;
    let mut todo = vec![top.to_owned()];
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| failed(&dir, &e))? {
            let path = entry.map_err(|e| failed(&dir, &e))?.path();
            if hidden.contains(&path) {
                continue;
            }
            if holds(hidden, &path) {
                todo.push(path);
                continue;
            }
            // What a link leads to has its own place among the grants, or none.
            let flags = OFlags::PATH | OFlags::CLOEXEC;
            let fd = match openat2(CWD, &path, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS) {
                Ok(fd) => fd,
                Err(Errno::LOOP | Errno::NOENT | Errno::NOTDIR) => continue,
                Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
            };
            let stat = fstat(&fd).map_err(|e| format!("cannot examine {}: {e}", path.display()))?;
            let access = match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => access,
                _ => access & AccessFs::from_file(MIN_ABI),
            };
            ruleset = ruleset.add_rule(PathBeneath::new(fd, access)).map_err(|e| failed(&path, &e))?;
        }
    }
    Ok(ruleset)
}

/// Whether this kernel can enforce [`MIN_ABI`], decided by creating (not applying) a ruleset.
pub fn supported() -> Result<(), String> {
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(MIN_ABI))
        .and_then(|r| r.create())
        .map(drop)
        .map_err(|e| format!("Landlock ABI 3 (Linux 6.2) or newer is required: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_sockets_are_refused_below_the_abi_that_can_scope_them() {
        for abi in [ABI::Unsupported, ABI::V3, ABI::V4, ABI::V5, ABI::V6, ABI::V7, ABI::V8] {
            assert_eq!(unix_sockets(abi), UnixSockets::Denied, "{abi:?}");
        }
        for abi in [ABI::V9, ABI::V10] {
            assert_eq!(unix_sockets(abi), UnixSockets::Allowed, "{abi:?}");
        }
    }
}
