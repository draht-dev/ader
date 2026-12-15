//! Removal of a task's spill directory, anchored to directory descriptors.
//!
//! The walk starts at the project root descriptor the task opened when it began (a path is never
//! resolved again, so renaming the project and putting a link in its place leads nowhere), then
//! `.ader`, `tmp`, the task directory, each opened relative to the one before with
//! `O_DIRECTORY | O_NOFOLLOW`, and everything inside is removed with `unlinkat` relative to
//! those descriptors. A link inside the tree is removed as a link, never followed.
//!
//! Like `rm --one-file-system`, nothing on another file system or behind another mount point
//! (a different `st_dev`, or a different mount id where the kernel reports one) is entered,
//! changed or removed; it is reported and left alone. Directories nested deeper than
//! [`MAX_DEPTH`] are reported once and left alone too.

use std::ffi::{CStr, CString, OsStr};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{fchmod, fstat, openat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

/// Directories nested deeper than this are reported, not followed: the walk recurses. The limit
/// leaves a script's ordinary trees alone and keeps the stack use bounded.
const MAX_DEPTH: usize = 256;

#[cfg(test)]
type StepHook = Box<dyn Fn(&str)>;

#[cfg(test)]
thread_local! {
    /// Called with the name of the step the walk has just completed (`root`, `.ader`, `tmp`,
    /// `task`), so a test can change the tree between two steps.
    pub(crate) static HOOK: std::cell::RefCell<Option<StepHook>> =
        const { std::cell::RefCell::new(None) };
}

fn step(_name: &str) {
    #[cfg(test)]
    HOOK.with(|hook| {
        if let Some(hook) = &*hook.borrow() {
            hook(_name);
        }
    });
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Whether the failure means "there is no such directory here" (absent, or a link or a file where
/// a directory should be). Nothing is removed then, and nothing is wrong.
fn not_a_directory(e: Errno) -> bool {
    matches!(e, Errno::NOENT | Errno::LOOP | Errno::NOTDIR)
}

/// Where an entry lives: its device and, on Linux, its mount id. Two entries of one tree with
/// different places are separated by a mount point.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Place {
    dev: u64,
    /// `None` where the kernel does not report it (before Linux 5.8, other systems): only the
    /// device is compared then, and a bind mount of the same device cannot be told apart.
    mnt: Option<u64>,
}

struct Seen {
    kind: FileType,
    place: Place,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn look(dir: &OwnedFd, name: &CStr) -> rustix::io::Result<Seen> {
    use rustix::fs::{statx, StatxFlags};

    let wanted = StatxFlags::TYPE | StatxFlags::MNT_ID;
    match statx(dir, name, AtFlags::SYMLINK_NOFOLLOW | AtFlags::EMPTY_PATH, wanted) {
        Ok(x) => Ok(Seen {
            kind: FileType::from_raw_mode(x.stx_mode.into()),
            place: Place {
                dev: (u64::from(x.stx_dev_major) << 32) | u64::from(x.stx_dev_minor),
                mnt: (x.stx_mask & StatxFlags::MNT_ID.bits() != 0).then_some(x.stx_mnt_id),
            },
        }),
        Err(Errno::NOSYS) => look_plain(dir, name),
        Err(e) => Err(e),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn look(dir: &OwnedFd, name: &CStr) -> rustix::io::Result<Seen> {
    look_plain(dir, name)
}

/// An empty `name` is the directory `dir` itself.
fn look_plain(dir: &OwnedFd, name: &CStr) -> rustix::io::Result<Seen> {
    let stat = if name.is_empty() { fstat(dir)? } else { statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)? };
    Ok(Seen {
        kind: FileType::from_raw_mode(stat.st_mode),
        place: Place { dev: stat.st_dev as u64, mnt: None },
    })
}

/// Removes `.ader/tmp/<task_name>` under the project root `root` (a descriptor held since the
/// task began), and then `.ader/tmp` if that is left empty. Returns what could not be removed,
/// one line each; a link or a missing directory anywhere on the way means nothing is removed and
/// nothing is reported.
pub fn remove_task_dir(root: &OwnedFd, task_name: &OsStr) -> Vec<String> {
    let mut problems = Vec::new();
    step("root");
    let mut chain = Vec::new();
    for (parent_label, component) in [("", ".ader"), (".ader", "tmp")] {
        let parent = chain.last().unwrap_or(root);
        match openat(parent, component, dir_flags(), Mode::empty()) {
            Ok(fd) => chain.push(fd),
            Err(e) if not_a_directory(e) => return problems,
            Err(e) => {
                let shown = Path::new(parent_label).join(component);
                problems.push(format!("cannot open {}: {e}", shown.display()));
                return problems;
            }
        }
        step(component);
    }
    let [ader, tmp] = chain.as_slice() else { return problems };
    let Ok(cname) = CString::new(task_name.as_bytes()) else { return problems };
    let shown = Path::new(".ader/tmp").join(task_name);
    let opened = match openat(tmp, &cname, dir_flags(), Mode::empty()) {
        Err(Errno::ACCESS) => {
            let _ = open_up(tmp, &cname);
            openat(tmp, &cname, dir_flags(), Mode::empty())
        }
        other => other,
    };
    match opened {
        Ok(task) => {
            step("task");
            let here = look(&task, c"").ok().map(|seen| seen.place);
            let beside = look(tmp, c".").ok().map(|seen| seen.place);
            if here.is_some() && here == beside {
                let complete = empty_dir(&task, here, &shown, 0, &mut problems);
                drop(task);
                if complete {
                    if let Err(e) = unlinkat(tmp, &cname, AtFlags::REMOVEDIR) {
                        problems.push(format!("cannot remove {}: {e}", shown.display()));
                    }
                }
            } else {
                problems.push(format!(
                    "{} is on another file system or a mount point; left alone",
                    shown.display()
                ));
                return problems;
            }
        }
        Err(e) if not_a_directory(e) => return problems,
        Err(e) => {
            problems.push(format!("cannot open {}: {e}", shown.display()));
            return problems;
        }
    }
    // Only if it is empty now: another task may be using it.
    let _ = unlinkat(ader, "tmp", AtFlags::REMOVEDIR);
    problems
}

/// Gives the owner read, write and search on `dir`, through its descriptor.
fn make_accessible(dir: &OwnedFd) {
    if let Ok(stat) = fstat(dir) {
        let mode = stat.st_mode & 0o7777;
        if mode & 0o700 != 0o700 {
            let _ = fchmod(dir, Mode::from_raw_mode(mode | 0o700));
        }
    }
}

/// Removes everything inside `dir` (which lies at `place`), not `dir` itself. False when
/// something is left (already reported), so the caller does not try to remove `dir` and report
/// the same thing again for every ancestor.
fn empty_dir(
    dir: &OwnedFd,
    place: Option<Place>,
    shown: &Path,
    depth: usize,
    problems: &mut Vec<String>,
) -> bool {
    if depth >= MAX_DEPTH {
        problems.push(format!(
            "{} is nested too deeply to remove (more than {MAX_DEPTH} levels)",
            shown.display()
        ));
        return false;
    }
    make_accessible(dir);
    let names: Vec<CString> = match Dir::read_from(dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_owned())
            .filter(|name| !matches!(name.to_bytes(), b"." | b".."))
            .collect(),
        Err(e) => {
            problems.push(format!("cannot list {}: {e}", shown.display()));
            return false;
        }
    };
    let mut complete = true;
    for name in names {
        let child = shown.join(OsStr::from_bytes(name.to_bytes()));
        complete &= remove_entry(dir, place, &name, &child, depth, problems);
    }
    complete
}

/// True when `name` is gone afterwards.
fn remove_entry(
    dir: &OwnedFd,
    place: Option<Place>,
    name: &CStr,
    shown: &Path,
    depth: usize,
    problems: &mut Vec<String>,
) -> bool {
    let seen = match look(dir, name) {
        Ok(seen) => seen,
        Err(Errno::NOENT) => return true,
        Err(e) => {
            problems.push(format!("cannot look at {}: {e}", shown.display()));
            return false;
        }
    };
    if seen.kind != FileType::Directory {
        // A file on another device is a mount point's content only if its directory is one; a
        // mounted file (a bind mount over a file) cannot be unlinked and says so.
        return remove_unless_gone(dir, name, AtFlags::empty(), shown, problems);
    }
    if place.is_some_and(|here| here != seen.place) {
        problems.push(format!("{} is on another file system or a mount point; left alone", shown.display()));
        return false;
    }
    let opened = match openat(dir, name, dir_flags(), Mode::empty()) {
        Err(Errno::ACCESS) => {
            let _ = open_up(dir, name);
            openat(dir, name, dir_flags(), Mode::empty())
        }
        other => other,
    };
    match opened {
        Ok(child) => {
            // Looked at before it was opened: what was opened must be what was checked.
            if look(dir, name).map(|now| now.place).ok() != Some(seen.place) {
                problems.push(format!("{} changed while it was removed; left alone", shown.display()));
                return false;
            }
            let complete = empty_dir(&child, place, shown, depth + 1, problems);
            drop(child);
            complete && remove_unless_gone(dir, name, AtFlags::REMOVEDIR, shown, problems)
        }
        // Swapped for a link or a file since it was looked at: removed as what it is now.
        Err(Errno::LOOP | Errno::NOTDIR) => remove_unless_gone(dir, name, AtFlags::empty(), shown, problems),
        Err(Errno::NOENT) => true,
        Err(e) => {
            problems.push(format!("cannot open {}: {e}", shown.display()));
            false
        }
    }
}

/// Gives the owner access to the directory `name` in `dir` although it cannot be opened for
/// reading. The directory is pinned with `O_PATH | O_NOFOLLOW` (a link or a file is refused), and
/// the mode is changed through `/proc/self/fd`, which names exactly that inode: `chmod` by name
/// could be redirected by a swap, and `fchmod` does not work on an `O_PATH` descriptor.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_up(dir: &OwnedFd, name: &CStr) -> rustix::io::Result<()> {
    use std::os::fd::AsRawFd;

    use rustix::fs::{chmodat, CWD};

    let pinned = openat(
        dir,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mode = fstat(&pinned)?.st_mode & 0o7777;
    chmodat(
        CWD,
        format!("/proc/self/fd/{}", pinned.as_raw_fd()),
        Mode::from_raw_mode(mode | 0o700),
        AtFlags::empty(),
    )
}

/// Without `O_PATH` there is no way to change a directory's mode that cannot be redirected, so a
/// directory the owner cannot open stays as it is and is reported by the caller as not removable.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn open_up(_dir: &OwnedFd, _name: &CStr) -> rustix::io::Result<()> {
    Err(Errno::NOSYS)
}

fn remove_unless_gone(
    dir: &OwnedFd,
    name: &CStr,
    flags: AtFlags,
    shown: &Path,
    problems: &mut Vec<String>,
) -> bool {
    match unlinkat(dir, name, flags) {
        Ok(()) | Err(Errno::NOENT) => true,
        Err(e) => {
            problems.push(format!("cannot remove {}: {e}", shown.display()));
            false
        }
    }
}
