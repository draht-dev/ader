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
//! changed or removed; it is reported and left alone. The check is made on the opened
//! descriptor (a pinned `O_PATH` one where the directory cannot be opened for reading), before
//! any `chmod`, `unlink` or descent, and compares with the project root's device and mount.
//! A sandboxed script cannot make mounts, so this is defense in depth, not the boundary.
//!
//! Directories more than [`MAX_DEPTH`] levels below the task directory are left exactly as they
//! are (no `chmod`, no descent) and reported once; so is everything above them up to the task
//! directory, which stays in place.

use std::ffi::{CStr, CString, OsStr};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{fchmod, fstat, openat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

/// Directories nested more than this many levels below the task directory, whose children are
/// level 1, are reported, not followed: the walk recurses. The limit leaves a script's ordinary
/// trees alone and keeps the stack use bounded.
const MAX_DEPTH: usize = 256;

/// Longest path component shown as it is; a longer one is described by its length.
const SHOWN_COMPONENT: usize = 80;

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

#[cfg(test)]
thread_local! {
    /// Makes this thread's walks behave as on a system without the Linux recovery, so the
    /// portable behavior is tested where CI runs.
    pub(crate) static PORTABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether directories without owner access can be opened up: Linux and Android only.
pub(crate) fn recovery_available() -> bool {
    #[cfg(test)]
    if PORTABLE.with(|flag| flag.get()) {
        return false;
    }
    cfg!(any(target_os = "linux", target_os = "android"))
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Whether the failure means "there is no directory here" (absent, or a link or a file where a
/// directory should be).
fn not_a_directory(e: Errno) -> bool {
    matches!(e, Errno::NOENT | Errno::LOOP | Errno::NOTDIR)
}

/// What the walk carries: where the project root lives, and how to hide secrets in a diagnostic.
struct Ctx<'a> {
    home: Place,
    redact: &'a dyn Fn(&str) -> String,
}

impl Ctx<'_> {
    /// A path for a diagnostic, short whatever the tree looks like: the first and the last
    /// component and how many lie between. The whole path is redacted first, so a secret that
    /// spans components is hidden before any component is dropped; a component that is long is
    /// described by its length instead of being cut, so a secret in it is either shown whole (and
    /// redacted by the caller again) or not at all.
    fn show(&self, path: &Path) -> String {
        let hidden = (self.redact)(&path.to_string_lossy());
        let parts: Vec<String> = hidden
            .split('/')
            .map(|part| {
                if part.len() > SHOWN_COMPONENT {
                    format!("<name of {} bytes>", part.len())
                } else {
                    part.to_owned()
                }
            })
            .collect();
        match parts.as_slice() {
            [first, middle @ .., last] if middle.len() > 2 => {
                format!("{first}/...({} more)/{last}", middle.len())
            }
            _ => parts.join("/"),
        }
    }
}

/// Where an entry lives: its device and, on Linux, its mount id. Two entries of one tree with
/// different places are separated by a mount point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    dev: u64,
    /// `None` where the kernel does not report it (before Linux 5.8, other systems): only the
    /// device is compared then, and a bind mount of the same device cannot be told apart.
    mnt: Option<u64>,
}

pub(crate) struct Seen {
    pub(crate) kind: FileType,
    pub(crate) place: Place,
    pub(crate) mode: Mode,
    pub(crate) linked: bool,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn look(dir: &OwnedFd, name: &CStr) -> rustix::io::Result<Seen> {
    use rustix::fs::{statx, StatxFlags};

    let required = StatxFlags::TYPE | StatxFlags::MODE | StatxFlags::NLINK;
    let wanted = required | StatxFlags::MNT_ID;
    match statx(dir, name, AtFlags::SYMLINK_NOFOLLOW | AtFlags::EMPTY_PATH, wanted) {
        Ok(x) => {
            let place = Place {
                dev: (u64::from(x.stx_dev_major) << 32) | u64::from(x.stx_dev_minor),
                mnt: (x.stx_mask & StatxFlags::MNT_ID.bits() != 0).then_some(x.stx_mnt_id),
            };
            if x.stx_mask & required.bits() != required.bits() {
                return Ok(Seen { place, ..look_plain(dir, name)? });
            }
            Ok(Seen {
                kind: FileType::from_raw_mode(x.stx_mode.into()),
                place,
                mode: Mode::from_raw_mode(x.stx_mode.into()),
                linked: x.stx_nlink > 1,
            })
        }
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
        mode: Mode::from_raw_mode(stat.st_mode),
        linked: stat.st_nlink > 1,
    })
}

/// Why a directory could not be opened for the walk.
enum Refused {
    Os(Errno),
    /// On another device or behind a mount point.
    Elsewhere,
    /// Not the directory the task made.
    Replaced,
}

/// Device and inode of what `fd` refers to.
type Ident = (u64, u64);

#[allow(clippy::unnecessary_cast)]
fn ident(fd: &OwnedFd) -> rustix::io::Result<Ident> {
    let stat = fstat(fd)?;
    Ok((stat.st_dev as u64, stat.st_ino as u64))
}

#[cfg(test)]
thread_local! {
    /// Makes this thread's next final look at the task directory's name fail with EIO.
    pub(crate) static FAIL_FINAL_LOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn final_look(tmp: &OwnedFd, name: &CStr) -> rustix::io::Result<rustix::fs::Stat> {
    #[cfg(test)]
    if FAIL_FINAL_LOOK.with(|fail| fail.replace(false)) {
        return Err(Errno::IO);
    }
    statat(tmp, name, AtFlags::SYMLINK_NOFOLLOW)
}

#[allow(clippy::unnecessary_cast)]
fn is_ident(stat: &rustix::fs::Stat, want: Ident) -> bool {
    (stat.st_dev as u64, stat.st_ino as u64) == want
}

/// `Ok` when `expect` is none or names what `fd` is.
fn is_expected(fd: &OwnedFd, expect: Option<Ident>) -> Result<(), Refused> {
    match expect {
        None => Ok(()),
        Some(want) => match ident(fd) {
            Ok(have) if have == want => Ok(()),
            Ok(_) => Err(Refused::Replaced),
            Err(e) => Err(Refused::Os(e)),
        },
    }
}

/// Opens the directory `name` in `parent` and checks, on the opened descriptor, that it lies
/// where the project root does. A directory the owner cannot open is pinned with `O_PATH`,
/// checked the same way, and only then given owner access.
/// With `expect`, it must also be that very directory (device and inode), checked before anything
/// is changed.
fn open_dir(parent: &OwnedFd, name: &CStr, home: Place, expect: Option<Ident>) -> Result<OwnedFd, Refused> {
    let checked = |fd: OwnedFd| match look(&fd, c"") {
        Ok(seen) if seen.place == home => is_expected(&fd, expect).map(|()| fd),
        Ok(_) => Err(Refused::Elsewhere),
        Err(e) => Err(Refused::Os(e)),
    };
    match openat(parent, name, dir_flags(), Mode::empty()) {
        Ok(fd) => checked(fd),
        Err(Errno::ACCESS) => {
            open_up(parent, name, home, expect)?;
            checked(openat(parent, name, dir_flags(), Mode::empty()).map_err(Refused::Os)?)
        }
        Err(e) => Err(Refused::Os(e)),
    }
}

/// Removes `.ader/tmp/<task_name>` under the project root `root` (a descriptor held since the
/// task began), and then `.ader/tmp` if that is left empty. Returns what could not be removed,
/// one line each. The task directory exists whenever this runs, so a link, a missing directory
/// or another file system anywhere on the way is reported too: whatever the task wrote is still
/// there.
pub fn remove_task_dir(
    root: &OwnedFd,
    task_name: &OsStr,
    held: &OwnedFd,
    redact: &dyn Fn(&str) -> String,
) -> Vec<String> {
    let mut problems = Vec::new();
    step("root");
    let Ok(home) = look(root, c"").map(|seen| seen.place) else {
        problems.push("cannot look at the project root; left alone".to_owned());
        return problems;
    };
    let cx = Ctx { home, redact };
    // Without the held directory's identity nothing can tell the task's directory from another
    // that took its name, so nothing is removed.
    let Ok(held_ident) = ident(held) else {
        problems.push("cannot look at the task directory; left alone".to_owned());
        return problems;
    };
    let mut chain = Vec::new();
    let mut shown = std::path::PathBuf::new();
    let mut names: Vec<std::ffi::CString> = vec![c".ader".to_owned(), c"tmp".to_owned()];
    names.extend(CString::new(task_name.as_bytes()));
    if names.len() != 3 {
        return problems;
    }
    for (i, name) in names.iter().enumerate() {
        shown.push(OsStr::from_bytes(name.to_bytes()));
        let parent = chain.last().unwrap_or(root);
        // The last one must be the directory the task made, not another that took its name.
        let expect = (i == 2).then_some(held_ident);
        match open_dir(parent, name, home, expect) {
            Ok(fd) => chain.push(fd),
            Err(Refused::Elsewhere) => {
                problems.push(format!(
                    "{} is on another file system or a mount point; left alone",
                    cx.show(&shown)
                ));
                return problems;
            }
            Err(Refused::Replaced) => {
                problems.push(format!("{} is not the directory the task made; left alone", cx.show(&shown)));
                return problems;
            }
            Err(Refused::Os(e)) if not_a_directory(e) => {
                problems.push(format!("{} is missing or not a directory; left alone", cx.show(&shown)));
                return problems;
            }
            Err(Refused::Os(e)) => {
                problems.push(format!("cannot open {}: {e}", cx.show(&shown)));
                return problems;
            }
        }
        step([".ader", "tmp", "task"].get(i).copied().unwrap_or("task"));
    }
    let [ader, tmp, task] = chain.as_slice() else { return problems };
    let cname = names[2].as_c_str();
    let complete = empty_dir(task, &cx, &shown, 0, &mut problems);
    // Only when it is gone, and only if it is empty then: another task may be using `tmp`.
    if complete {
        // The name may have been given to another directory since it was opened. Looking again
        // just before the removal, and removing only on a positive answer, leaves one window: a
        // swap between this look and the unlink makes `unlinkat` try the replacement, which it
        // removes only if it is empty. A look that fails is no answer: nothing is removed.
        match final_look(tmp, cname) {
            Ok(stat) if is_ident(&stat, held_ident) => {}
            Ok(_) => {
                problems.push(format!("{} is not the directory the task made; left alone", cx.show(&shown)));
                return problems;
            }
            Err(e) => {
                problems.push(format!(
                    "cannot confirm {} is the task's directory ({e}); left alone",
                    cx.show(&shown)
                ));
                return problems;
            }
        }
        match unlinkat(tmp, cname, AtFlags::REMOVEDIR) {
            Ok(()) => {
                let _ = unlinkat(ader, "tmp", AtFlags::REMOVEDIR);
            }
            Err(e) => problems.push(format!("cannot remove {}: {e}", cx.show(&shown))),
        }
    }
    problems
}

/// Gives the owner read, write and search on `dir`, through its descriptor. Outside Linux and
/// Android a directory the owner can read is left as it is: there is no pinned way to change
/// the modes of the ones that cannot be opened, so the whole recovery is Linux's.
fn make_accessible(dir: &OwnedFd) {
    if let Ok(stat) = fstat(dir) {
        let mode = stat.st_mode & 0o7777;
        let readable = mode & 0o400 != 0;
        if mode & 0o700 != 0o700 && (recovery_available() || !readable) {
            let _ = fchmod(dir, Mode::from_raw_mode(mode | 0o700));
        }
    }
}

/// Removes everything inside `dir` (`depth` levels below the task directory), not `dir`
/// itself. False when something is left (already reported), so the caller does not try to
/// remove `dir` and report the same thing again for every ancestor.
fn empty_dir(dir: &OwnedFd, cx: &Ctx, shown: &Path, depth: usize, problems: &mut Vec<String>) -> bool {
    make_accessible(dir);
    let names: Vec<CString> = match Dir::read_from(dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_owned())
            .filter(|name| !matches!(name.to_bytes(), b"." | b".."))
            .collect(),
        Err(e) => {
            problems.push(format!("cannot list {}: {e}", cx.show(shown)));
            return false;
        }
    };
    let mut complete = true;
    for name in names {
        let child = shown.join(OsStr::from_bytes(name.to_bytes()));
        complete &= remove_entry(dir, cx, &name, &child, depth, problems);
    }
    complete
}

/// True when `name` is gone afterwards.
fn remove_entry(
    dir: &OwnedFd,
    cx: &Ctx,
    name: &CStr,
    shown: &Path,
    depth: usize,
    problems: &mut Vec<String>,
) -> bool {
    let seen = match look(dir, name) {
        Ok(seen) => seen,
        Err(Errno::NOENT) => return true,
        Err(e) => {
            problems.push(format!("cannot look at {}: {e}", cx.show(shown)));
            return false;
        }
    };
    if seen.kind != FileType::Directory {
        // A mounted file cannot be unlinked, and says so.
        return remove_unless_gone(dir, cx, name, AtFlags::empty(), shown, problems);
    }
    // Before the directory is opened, let alone changed: this level is too deep.
    if depth + 1 > MAX_DEPTH {
        problems.push(format!("{} is nested more than {MAX_DEPTH} levels deep; left alone", cx.show(shown)));
        return false;
    }
    match open_dir(dir, name, cx.home, None) {
        Ok(child) => {
            let complete = empty_dir(&child, cx, shown, depth + 1, problems);
            drop(child);
            complete && remove_unless_gone(dir, cx, name, AtFlags::REMOVEDIR, shown, problems)
        }
        Err(Refused::Elsewhere) => {
            problems
                .push(format!("{} is on another file system or a mount point; left alone", cx.show(shown)));
            false
        }
        Err(Refused::Replaced) => false,
        // Swapped for a link or a file since it was looked at: removed as what it is now.
        Err(Refused::Os(Errno::LOOP | Errno::NOTDIR)) => {
            remove_unless_gone(dir, cx, name, AtFlags::empty(), shown, problems)
        }
        Err(Refused::Os(Errno::NOENT)) => true,
        Err(Refused::Os(e)) => {
            problems.push(format!("cannot open {}: {e}", cx.show(shown)));
            false
        }
    }
}

/// Gives the owner access to the directory `name` in `parent` although it cannot be opened for
/// reading. The directory is pinned with `O_PATH | O_NOFOLLOW` (a link or a file is refused),
/// checked to be where `home` is, and the mode is changed through `/proc/self/fd`, which names
/// exactly that inode: `chmod` by name could be redirected by a swap, and `fchmod` does not work
/// on an `O_PATH` descriptor.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_up(parent: &OwnedFd, name: &CStr, home: Place, expect: Option<Ident>) -> Result<(), Refused> {
    use std::os::fd::AsRawFd;

    use rustix::fs::{chmodat, CWD};

    if !recovery_available() {
        return Err(Refused::Os(Errno::ACCESS));
    }
    let pinned = openat(
        parent,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(Refused::Os)?;
    match look(&pinned, c"") {
        Ok(seen) if seen.place == home => {}
        Ok(_) => return Err(Refused::Elsewhere),
        Err(e) => return Err(Refused::Os(e)),
    }
    is_expected(&pinned, expect)?;
    let mode = fstat(&pinned).map_err(Refused::Os)?.st_mode & 0o7777;
    chmodat(
        CWD,
        format!("/proc/self/fd/{}", pinned.as_raw_fd()),
        Mode::from_raw_mode(mode | 0o700),
        AtFlags::empty(),
    )
    .map_err(Refused::Os)
}

/// Without `O_PATH` there is no way to change a directory's mode that cannot be redirected, so a
/// directory the owner cannot open stays as it is and is reported as not openable.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn open_up(_parent: &OwnedFd, _name: &CStr, _home: Place, _expect: Option<Ident>) -> Result<(), Refused> {
    Err(Refused::Os(Errno::ACCESS))
}

fn remove_unless_gone(
    dir: &OwnedFd,
    cx: &Ctx,
    name: &CStr,
    flags: AtFlags,
    shown: &Path,
    problems: &mut Vec<String>,
) -> bool {
    match unlinkat(dir, name, flags) {
        Ok(()) | Err(Errno::NOENT) => true,
        Err(e) => {
            problems.push(format!("cannot remove {}: {e}", cx.show(shown)));
            false
        }
    }
}

/// Check the open descriptor itself, including the log's link count and permissions in the same call.
pub(crate) fn inspect(fd: &OwnedFd) -> rustix::io::Result<Seen> {
    look(fd, c"")
}

/// The place of `fd`; `None` when it cannot be looked at.
pub(crate) fn place_of(fd: &OwnedFd) -> Option<Place> {
    inspect(fd).ok().map(|seen| seen.place)
}

/// Whether `a` and `b` are on the same device and mount.
pub(crate) fn same_place(a: &OwnedFd, b: &OwnedFd) -> bool {
    matches!((look(a, c""), look(b, c"")), (Ok(x), Ok(y)) if x.place == y.place)
}
