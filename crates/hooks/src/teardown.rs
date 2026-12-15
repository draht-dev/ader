//! Removal of a task's spill directory, anchored to directory descriptors.
//!
//! The walk goes project root, `.ader`, `tmp`, task directory, each opened relative to the one
//! before with `O_DIRECTORY | O_NOFOLLOW`, and everything inside is removed with `unlinkat`
//! relative to those descriptors. No name is resolved from the root of the file system after
//! the first open, so swapping an ancestor for a link while the removal runs cannot send it
//! somewhere else, and a link inside the tree is removed as a link, never followed.

use std::ffi::{CStr, CString, OsStr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{
    chmodat, fchmod, fstat, openat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags, CWD,
};
use rustix::io::Errno;

/// Directories nested deeper than this are reported, not followed: the walk recurses.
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

/// Removes `root/.ader/tmp/<task>`, which is `task_dir`, and then `root/.ader/tmp` if that is
/// left empty. Returns what could not be removed, one line each; a link or a missing directory
/// anywhere on the way means nothing is removed and nothing is reported.
pub fn remove_task_dir(root: &Path, task_dir: &Path) -> Vec<String> {
    let Some(name) = task_dir.file_name() else { return Vec::new() };
    let mut problems = Vec::new();
    let Ok(root_fd) = openat(CWD, root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
    else {
        return problems;
    };
    step("root");
    let mut chain = vec![root_fd];
    for (component, label) in [(".ader", ".ader"), ("tmp", "tmp")] {
        let Some(parent) = chain.last() else { return problems };
        match openat(parent, component, dir_flags(), Mode::empty()) {
            Ok(fd) => chain.push(fd),
            Err(e) if not_a_directory(e) => return problems,
            Err(e) => {
                problems.push(format!("cannot open {}: {e}", Path::new(".ader").join(component).display()));
                return problems;
            }
        }
        step(label);
    }
    let Some(tmp) = chain.last() else { return problems };
    let Ok(cname) = CString::new(name.as_bytes()) else { return problems };
    match openat(tmp, &cname, dir_flags(), Mode::empty()) {
        Ok(task) => {
            step("task");
            let shown = Path::new(".ader/tmp").join(name);
            empty_dir(&task, &shown, 0, &mut problems);
            drop(task);
            if let Err(e) = unlinkat(tmp, &cname, AtFlags::REMOVEDIR) {
                problems.push(format!("cannot remove {}: {e}", shown.display()));
            }
        }
        Err(e) if not_a_directory(e) => return problems,
        Err(e) => {
            problems.push(format!("cannot open {}: {e}", task_dir.display()));
            return problems;
        }
    }
    // Only if it is empty now: another task may be using it.
    if chain.len() == 3 {
        if let Some(ader) = chain.get(1) {
            let _ = unlinkat(ader, "tmp", AtFlags::REMOVEDIR);
        }
    }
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

/// Removes everything inside `dir`, not `dir` itself.
fn empty_dir(dir: &OwnedFd, shown: &Path, depth: usize, problems: &mut Vec<String>) {
    make_accessible(dir);
    let names: Vec<CString> = match Dir::read_from(dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_owned())
            .filter(|name| !matches!(name.to_bytes(), b"." | b".."))
            .collect(),
        Err(e) => {
            problems.push(format!("cannot list {}: {e}", shown.display()));
            return;
        }
    };
    for name in names {
        let child = shown.join(OsStr::from_bytes(name.to_bytes()));
        remove_entry(dir, &name, &child, depth, problems);
    }
}

fn remove_entry(dir: &OwnedFd, name: &CStr, shown: &Path, depth: usize, problems: &mut Vec<String>) {
    let is_dir = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => FileType::from_raw_mode(stat.st_mode) == FileType::Directory,
        Err(Errno::NOENT) => return,
        Err(e) => {
            problems.push(format!("cannot look at {}: {e}", shown.display()));
            return;
        }
    };
    if is_dir {
        let opened = match openat(dir, name, dir_flags(), Mode::empty()) {
            Err(Errno::ACCESS) => {
                let _ = open_up(dir, name);
                openat(dir, name, dir_flags(), Mode::empty())
            }
            other => other,
        };
        match opened {
            Ok(child) if depth < MAX_DEPTH => {
                empty_dir(&child, shown, depth + 1, problems);
                drop(child);
                remove_unless_gone(dir, name, AtFlags::REMOVEDIR, shown, problems);
            }
            Ok(_) => problems.push(format!("{} is nested too deeply to remove", shown.display())),
            // Swapped for a link or a file since it was looked at: removed as what it is now.
            Err(Errno::LOOP | Errno::NOTDIR) => {
                remove_unless_gone(dir, name, AtFlags::empty(), shown, problems)
            }
            Err(Errno::NOENT) => {}
            Err(e) => problems.push(format!("cannot open {}: {e}", shown.display())),
        }
    } else {
        remove_unless_gone(dir, name, AtFlags::empty(), shown, problems);
    }
}

/// Gives the owner access to the directory `name` in `dir` although it cannot be opened for
/// reading. The directory is pinned with `O_PATH | O_NOFOLLOW` (a link or a file is refused), and
/// the mode is changed through `/proc/self/fd`, which names exactly that inode: `chmod` by name
/// could be redirected by a swap, and `fchmod` does not work on an `O_PATH` descriptor.
fn open_up(dir: &OwnedFd, name: &CStr) -> rustix::io::Result<()> {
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

fn remove_unless_gone(dir: &OwnedFd, name: &CStr, flags: AtFlags, shown: &Path, problems: &mut Vec<String>) {
    match unlinkat(dir, name, flags) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => problems.push(format!("cannot remove {}: {e}", shown.display())),
    }
}
