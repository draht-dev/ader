//! Removing what programs leave behind: protected names under Landlock, and ader's own directory of a call.
//!
//! Landlock cannot stop a program from creating a name that is not for programs (`sub/.git`, `sub/ader.toml`). So when
//! the program has ended, ader searches the write roots and removes every such name that was not there before.
//!
//! A program can try to prevent that. It can take the owner's permissions on a directory away, also on one above the
//! project. It can nest directories deeper than a path can be long or than ader may open files. It can plant more names
//! than fit into memory, or settings that take long to read. A program of another ader can even put a link in the place
//! of a directory meanwhile. So everything here goes from one open directory to the next and follows no link. The search
//! reads no file, keeps no list of what it saw, and closes what it had to open on its way back. For the removal, the depth
//! costs neither stack nor open files: the way back up is `..`.

use std::collections::BTreeSet;
use std::ffi::{CStr, OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{chmod, fstat, openat, renameat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags, CWD};
use rustix::io::{Errno, Result};
use rustix::process::geteuid;

use crate::paths::Sandbox;
use crate::sandbox::{protected_name, too_deep, Planted};

/// How many paths are kept for the message.
const NAMED: usize = 10;

/// Removes the protected names in `roots` that are not in `before`. A directory that is [`too_deep`] goes as a whole: the
/// program made it, because with one that was there before it would not have been started.
pub fn remove_planted(sb: &Sandbox, roots: &[PathBuf], before: &BTreeSet<PathBuf>) -> Planted {
    let mut planted = Planted::default();
    for root in roots {
        let mut closed = Vec::new();
        let dir = reach(root, &mut closed);
        Search { sb, before, root, path: root.clone(), planted: &mut planted }.enter(dir);
        for (dir, mode) in closed {
            set_mode(&dir, mode);
        }
    }
    planted
}

struct Search<'a> {
    sb: &'a Sandbox,
    before: &'a BTreeSet<PathBuf>,
    root: &'a Path,
    /// Where the search is.
    path: PathBuf,
    planted: &'a mut Planted,
}

impl Search<'_> {
    /// Searches `dir`, which is at `self.path`.
    fn enter(&mut self, dir: Result<OwnedFd>) {
        match dir.and_then(|dir| self.search(dir)) {
            // It is gone, or no directory.
            Ok(()) | Err(Errno::NOENT | Errno::NOTDIR) => {}
            Err(e) => {
                let why = || format!("cannot search {}: {e}", self.path.display());
                self.planted.incomplete.get_or_insert_with(why);
            }
        }
    }

    fn search(&mut self, dir: OwnedFd) -> Result<()> {
        let mut open = Open::new(dir)?;
        while let Some(entry) = open.entries.read() {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            let protected = protected_name(name);
            let directory = matches!(entry.file_type(), FileType::Directory | FileType::Unknown);
            if is_dots(entry.file_name()) || !(protected || directory) {
                continue;
            }
            let dir = open.entries.fd()?;
            self.path.push(name);
            // In the order of the search before the program. What that passed over is not taken for new here.
            if protected {
                if !self.before.contains(&self.path) {
                    self.remove(dir, name, "");
                }
            } else if !self.sb.in_config(&self.path) {
                let inner = openat(dir, name, path_flags(), Mode::empty());
                if inner.is_ok() && too_deep(self.root, &self.path) {
                    self.remove(dir, name, "nested too deep, ");
                } else {
                    self.enter(inner);
                }
            }
            self.path.pop();
        }
        Ok(())
    }

    fn remove(&mut self, dir: BorrowedFd<'_>, name: &OsStr, why: &str) {
        let (list, outcome) = match remove_at(dir, name) {
            Ok(()) => (&mut self.planted.removed, format!("{why}removed")),
            Err(e) => (&mut self.planted.kept, format!("{why}could NOT be removed: {e}")),
        };
        if list.len() < NAMED {
            list.push((self.path.clone(), outcome));
        }
        self.planted.count += 1;
    }
}

/// A directory that can be listed and changed. If its owner could not do that before, they cannot do it afterwards either:
/// the mode the program chose stays.
struct Open {
    entries: Dir,
    closed: Option<u32>,
}

impl Open {
    fn new(dir: OwnedFd) -> Result<Self> {
        let closed = give_access(&dir, 0o700);
        let entries = list(&dir);
        if let (Err(_), Some(mode)) = (&entries, closed) {
            set_mode(&dir, mode);
        }
        Ok(Self { entries: entries?, closed })
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        if let (Ok(dir), Some(mode)) = (self.entries.fd(), self.closed) {
            set_mode(dir, mode);
        }
    }
}

/// Opens the directory at the absolute `path`. The directories above it that their owner cannot enter are opened for that,
/// and added to `closed` with the mode they had.
fn reach(path: &Path, closed: &mut Vec<(OwnedFd, u32)>) -> Result<OwnedFd> {
    let mut dir = openat(CWD, "/", path_flags(), Mode::empty())?;
    for part in path.components().skip(1) {
        let mode = give_access(&dir, 0o100);
        let next = openat(&dir, part.as_os_str(), path_flags(), Mode::empty());
        closed.extend(mode.map(|mode| (dir, mode)));
        dir = next?;
    }
    Ok(dir)
}

/// Gives the owner the permissions `bits` on `dir`, if they are this user and one of them is missing. Returns the mode it
/// had then.
fn give_access(dir: &OwnedFd, bits: u32) -> Option<u32> {
    let stat = fstat(dir).ok()?;
    let mode = stat.st_mode & 0o7777;
    let closed = stat.st_uid == geteuid().as_raw() && mode & bits != bits;
    (closed && set_mode(dir, mode | bits)).then_some(mode)
}

/// Through the descriptor, because somebody can put another directory at the path.
fn set_mode(dir: impl AsFd, mode: u32) -> bool {
    chmod(format!("/proc/self/fd/{}", dir.as_fd().as_raw_fd()), Mode::from_raw_mode(mode)).is_ok()
}

/// An `O_PATH` descriptor needs no permission on the directory itself, only search permission on the one above it.
fn path_flags() -> OFlags {
    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn list(dir: &OwnedFd) -> Result<Dir> {
    Dir::new(openat(dir, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?)
}

fn is_dots(name: &CStr) -> bool {
    matches!(name.to_bytes(), b"." | b"..")
}

/// Removes a directory of ader with everything that programs made in it.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let (above, name) = path.parent().zip(path.file_name()).ok_or(io::ErrorKind::InvalidInput)?;
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    remove_in(openat(CWD, above, flags, Mode::empty())?, name)
}

/// Removes `name` in `dir`: a file, or a directory with everything in it. It is no error if it is gone.
fn remove_at(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    match unlinkat(dir, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => return Ok(()),
        Err(Errno::ISDIR) => {}
        Err(e) => return Err(e.into()),
    }
    let dir = openat(dir, ".", path_flags(), Mode::empty())?;
    // Without its name it can do no harm, also if something in it cannot be removed or ader is killed meanwhile.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let other = OsString::from(format!("ader-removed-{now}"));
    if renameat(&dir, name, &dir, &other).is_err() {
        return remove_in(dir, name);
    }
    remove_in(dir, &other).map_err(|e| {
        io::Error::new(e.kind(), format!("{e}; what is left is now `{}`", other.to_string_lossy()))
    })
}

/// A directory on the way down.
struct Level {
    name: OsString,
    /// Device and inode of the directory it is in.
    above: (u64, u64),
    /// The directories beside it that are still to be removed.
    rest: Vec<OsString>,
}

/// Removes the directory `name` in `dir`. It goes on after an error and returns the first one.
fn remove_in(mut dir: OwnedFd, name: &OsStr) -> io::Result<()> {
    let mut failed: Option<Errno> = None;
    let mut way: Vec<Level> = Vec::new();
    let mut rest = vec![name.to_owned()];
    loop {
        if let Some(name) = rest.pop() {
            match empty(&dir, &name, &mut failed) {
                Ok((inner, dirs)) => {
                    way.push(Level { name, above: id(&dir)?, rest: std::mem::replace(&mut rest, dirs) });
                    dir = inner;
                }
                Err(Errno::NOENT) => {}
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
            continue;
        }
        let Some(level) = way.pop() else {
            return failed.map_or(Ok(()), |e| Err(e.into()));
        };
        #[cfg(test)]
        tests::before_going_up(&level.name);
        let above = openat(&dir, "..", path_flags(), Mode::empty())?;
        // Whoever is still running can have moved it. Then `..` is a directory that nobody asked to empty.
        if id(&above)? != level.above {
            return Err(io::Error::other("a directory in it was moved away meanwhile"));
        }
        match unlinkat(&above, &level.name, AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
        (dir, rest) = (above, level.rest);
    }
}

/// Opens the directory `name` in `dir` and removes everything in it but directories. Returns their names.
fn empty(dir: &OwnedFd, name: &OsStr, failed: &mut Option<Errno>) -> Result<(OwnedFd, Vec<OsString>)> {
    let inner = openat(dir, name, path_flags(), Mode::empty())?;
    give_access(&inner, 0o700);
    let mut dirs = Vec::new();
    for entry in list(&inner)? {
        let entry = entry?;
        if is_dots(entry.file_name()) {
            continue;
        }
        match unlinkat(&inner, entry.file_name(), AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(Errno::ISDIR) => dirs.push(OsStr::from_bytes(entry.file_name().to_bytes()).to_owned()),
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
    }
    Ok((inner, dirs))
}

#[allow(clippy::unnecessary_cast)]
fn id(dir: &OwnedFd) -> Result<(u64, u64)> {
    let stat = fstat(dir)?;
    Ok((stat.st_dev as u64, stat.st_ino as u64))
}

#[cfg(test)]
mod tests;
