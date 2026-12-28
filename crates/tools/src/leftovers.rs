//! Cleaning up after programs: protected names under Landlock, and ader's own directory of a call.
//!
//! Landlock cannot stop a program from creating a name that is not for programs (`sub/.git`, `sub/ader.toml`). So when
//! the program has ended, ader searches the write roots for them. Where the program could write, none was there before,
//! because ader gives no directory that holds one. So what it finds there is new, and it is moved to `.ader/removed`.
//! Nobody can tell who made it, so it is never deleted: it can be a repository that the user moved there while the program
//! ran. It is locked away, because it can be a trap as well. Elsewhere such a name stays, new or not: the program could not
//! create it there.
//!
//! ader keeps no list of the names that were there before. It could mislead: with two aders in one project, a program of
//! one can put another directory in the place of one that held a repository.
//!
//! A program can try to hide what it made. It can take the owner's permissions on a directory away, also on one above the
//! project. It can nest directories deeper than a path can be long or than ader may open files. It can plant more names
//! than fit into memory, or settings that take long to read. A program of another ader can even put a link in the place
//! of a directory meanwhile. So everything here goes from one open directory to the next and follows no link. The search
//! reads no file, keeps no list of what it saw, and closes what it had to open on its way back. When ader deletes its own
//! directory of a call, the depth costs neither stack nor open files: the way back up is `..`.

use std::ffi::{CStr, OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ader_hooks::now_rfc3339;
use rustix::fs::{
    chmod, fstat, mkdirat, openat, renameat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags, CWD,
};
use rustix::io::{Errno, Result};
use rustix::process::geteuid;

use crate::paths::Sandbox;
use crate::sandbox::{protected_name, too_deep, Native, Planted};

/// How many paths are kept for the message.
const NAMED: usize = 10;

/// Takes the protected names out of what the program could write in. A directory that is [`too_deep`] goes as a whole:
/// with one that was there before, the program would not have been started.
pub fn remove_planted(sb: &Sandbox, given: &Native) -> Planted {
    let mut planted = Planted::default();
    let mut shelf = Shelf { state: sb.root().join(".ader"), made: None, closed: Vec::new() };
    for root in &given.roots {
        let mut closed = Vec::new();
        let dir = reach(root, &mut closed);
        let path = root.clone();
        Search { sb, given, root, path, planted: &mut planted, shelf: &mut shelf }.enter(dir, false);
        close(closed);
    }
    shelf.leave();
    planted
}

struct Search<'a> {
    sb: &'a Sandbox,
    given: &'a Native,
    root: &'a Path,
    /// Where the search is.
    path: PathBuf,
    planted: &'a mut Planted,
    shelf: &'a mut Shelf,
}

impl Search<'_> {
    /// Searches `dir`, which is at `self.path`. `writable`: whether the program could write in the directory around it.
    fn enter(&mut self, dir: Result<OwnedFd>, writable: bool) {
        match dir.and_then(|dir| self.search(dir, writable)) {
            // It is gone, or no directory.
            Ok(()) | Err(Errno::NOENT | Errno::NOTDIR) => {}
            Err(e) => {
                let why = || format!("cannot search {}: {e}", self.path.display());
                self.planted.incomplete.get_or_insert_with(why);
            }
        }
    }

    fn search(&mut self, dir: OwnedFd, writable: bool) -> Result<()> {
        let writable = writable || self.given.dirs.contains(&id(&dir)?);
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
            // In the order of the search before the program, which gives nothing that it passes over.
            if protected {
                if writable {
                    self.take(dir, name, "");
                }
            } else if !self.sb.in_config(&self.path) {
                #[cfg(test)]
                tests::somebody_else_acts(name);
                let inner = openat(dir, name, path_flags(), Mode::empty());
                if inner.is_err() || !too_deep(self.root, &self.path) {
                    self.enter(inner, writable);
                } else if writable {
                    self.take(dir, name, "nested too deep, ");
                }
            }
            self.path.pop();
        }
        Ok(())
    }

    /// Takes `name` out of `dir`.
    fn take(&mut self, dir: BorrowedFd<'_>, name: &OsStr, why: &str) {
        let mut renamed = None;
        let (list, outcome) = match self.shelf.take(dir, name, &self.sb.display(&self.path)) {
            Ok(list) => {
                self.planted.list.get_or_insert_with(|| list.to_owned());
                (&mut self.planted.removed, "moved away".to_owned())
            }
            // From another file system, for example.
            Err(_) => match rename(dir, name) {
                Ok(other) => (&mut self.planted.removed, format!("renamed to `{}`", renamed.insert(other))),
                // Somebody was faster.
                Err(Errno::NOENT) => return,
                Err(e) => (&mut self.planted.kept, format!("could NOT be removed: {e}")),
            },
        };
        self.planted.count += 1;
        if list.len() < NAMED {
            list.push((self.path.clone(), format!("{why}{outcome}")));
        }
        // It stays where programs work. With a `HEAD` in it, they could create nothing beside it any more.
        if let Some(other) = renamed.filter(|_| why.is_empty()) {
            self.path.set_file_name(&other);
            self.enter(openat(dir, &other, path_flags(), Mode::empty()), true);
        }
    }
}

/// Gives `name` in `dir` a name under which it does no harm.
fn rename(dir: BorrowedFd<'_>, name: &OsStr) -> Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let was: String = name.to_string_lossy().trim_start_matches('.').chars().take(20).collect();
    let other = format!("ader-removed-{was}-{now}");
    renameat(dir, name, dir, &other)?;
    Ok(other)
}

/// `.ader/removed/<time>` in the project, where ader puts what it takes away. It is made for the first name.
///
/// Nobody shall get into it by accident. Git runs commands that it finds in the settings of a repository, and many shell
/// prompts run Git wherever somebody goes. So it is closed in the end, and a file beside it says so.
struct Shelf {
    /// The project's `.ader`.
    state: PathBuf,
    made: Option<Result<Made>>,
    /// As in [`reach`].
    closed: Vec<(OwnedFd, u32)>,
}

struct Made {
    name: String,
    /// The directory it is in.
    above: OwnedFd,
    dir: OwnedFd,
    /// The file beside it, which says where each name was.
    list: PathBuf,
    lines: File,
    count: usize,
}

fn about(shelf: &str) -> String {
    format!(
        "These names were new after a program ran under Landlock. ader cannot tell who made them, so it moved them to\n\
         the directory `{shelf}`, each under its number.\n\n\
         The directory is closed (mode 000), because Git runs commands from the settings of a repository, and a program\n\
         may have put some there. Many shell prompts run Git in every directory that you enter.\n\n\
         If one of them is yours: chmod 700 the directory, read `config` and `hooks` without going there, and move it\n\
         back. If none is: chmod -R u+rwX the directory and delete it.\n\n"
    )
}

impl Shelf {
    /// Moves `name` from `dir` there and returns the path of the list. `was` is where it was.
    fn take(&mut self, dir: BorrowedFd<'_>, name: &OsStr, was: &str) -> Result<&Path> {
        let made = self.made.take().unwrap_or_else(|| self.make());
        let made = self.made.insert(made).as_mut().map_err(|e| *e)?;
        // A directory that moves gets another `..`. For that its owner has to be allowed to write in it.
        if let Ok(inner) = openat(dir, name, path_flags(), Mode::empty()) {
            give_access(&inner, 0o700);
        }
        let number = made.count + 1;
        // Written in one piece. By itself `escape_debug` would write every character on its own.
        let line = format!("{number}\t{}\n", was.escape_debug());
        let end = made.lines.metadata().map_err(|_| Errno::IO)?.len();
        // The line comes first: without room for it, the name must not move.
        let written = made.lines.write_all(line.as_bytes()).map_err(|_| Errno::IO);
        if let Err(e) = written.and_then(|()| renameat(dir, name, &made.dir, number.to_string())) {
            let _ = made.lines.set_len(end);
            return Err(e);
        }
        made.count = number;
        Ok(&made.list)
    }

    fn make(&mut self) -> Result<Made> {
        let state = reach(&self.state, &mut self.closed)?;
        let above = self.step(state, "removed")?;
        let name = format!("{}-{}", now_rfc3339().replace(':', "-"), std::process::id());
        let dir = self.step(above.try_clone().map_err(|_| Errno::MFILE)?, &name)?;
        let list = format!("{name}.txt");
        let flags = OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mut lines = File::from(openat(&above, &list, flags, Mode::RUSR | Mode::WUSR)?);
        lines.write_all(about(&name).as_bytes()).map_err(|_| Errno::IO)?;
        let list = self.state.join("removed").join(list);
        Ok(Made { name, above, dir, list, lines, count: 0 })
    }

    /// Opens the directory `name` in `dir`. It is made if it is missing.
    fn step(&mut self, dir: OwnedFd, name: &str) -> Result<OwnedFd> {
        let mode = give_access(&dir, 0o700);
        let made = match mkdirat(&dir, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => openat(&dir, name, path_flags(), Mode::empty()),
            Err(e) => Err(e),
        };
        self.closed.extend(mode.map(|mode| (dir, mode)));
        made
    }

    /// Leaves everything as it was, but for the names that are there now.
    fn leave(self) {
        match self.made {
            Some(Ok(made)) if made.count > 0 => {
                set_mode(&made.dir, 0);
            }
            Some(Ok(made)) => {
                let _ = unlinkat(&made.above, format!("{}.txt", made.name), AtFlags::empty());
                let _ = unlinkat(&made.above, made.name, AtFlags::REMOVEDIR);
            }
            _ => {}
        }
        close(self.closed);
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

fn close(opened: Vec<(OwnedFd, u32)>) {
    for (dir, mode) in opened {
        set_mode(&dir, mode);
    }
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

/// Deletes a directory of ader with everything that programs made in it.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let (above, name) = path.parent().zip(path.file_name()).ok_or(io::ErrorKind::InvalidInput)?;
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    remove_in(openat(CWD, above, flags, Mode::empty())?, name)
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
        tests::somebody_else_acts(&level.name);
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
