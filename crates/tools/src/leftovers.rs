//! Cleaning up after programs: protected names under Landlock, and ader's own directory of a call.
//!
//! Landlock cannot stop a program from creating a name that is not for programs (`sub/.git`, `sub/ader.toml`). So when
//! the program has ended, ader searches the write roots for them. Where the program could write, none was there before,
//! because ader gives no directory that holds one. So what it finds there is new, and it is moved to `.ader/removed`.
//! Nobody can tell who made it, so it is never deleted: it can be a repository that the user moved there while the program
//! ran. It is locked away, because it can be a trap as well. Elsewhere such a name stays, new or not: the program could not
//! create it there.
//!
//! What cannot be moved there keeps its place. A program can bring that about, it only has to fill the disk. So nothing may
//! be easier for it then. First ader deletes the program's own directory, which goes with the call anyway and can be what
//! fills the disk. If that does not help, ader gives such a name another one and searches what is in it within the same
//! limits as everything else, and closes what it does not search or cannot rename. Only a name that stands for something
//! which stays is deleted then: a link, and one of several names of a file.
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
    chmod, fstat, mkdirat, openat, openat2, readlinkat, renameat, renameat_with, statat, unlinkat, AtFlags,
    Dir, FileType, Mode, OFlags, RenameFlags, ResolveFlags, Stat, CWD,
};
use rustix::io::{Errno, Result};
use rustix::path::Arg;
use rustix::process::geteuid;

use crate::paths::Sandbox;
use crate::sandbox::{protected_name, too_deep, Native, Planted};
use crate::stage::{short, without_middle};

/// How many paths are kept for the message.
const NAMED: usize = 10;

/// Takes the protected names out of what the program could write in. A directory that is [`too_deep`] goes as a whole:
/// with one that was there before, the program would not have been started. `scratch` is the program's own directory.
pub fn remove_planted(sb: &Sandbox, given: &Native, scratch: &Path) -> Planted {
    let mut planted = Planted::default();
    let state = sb.root().join(".ader");
    let mut shelf =
        Shelf { state, scratch: Scratch::Pending(scratch.to_owned()), made: None, closed: Vec::new() };
    for root in &given.roots {
        let mut closed = Vec::new();
        let dir = reach(root, &mut closed);
        let path = root.clone();
        Search { sb, given, root, path, planted: &mut planted, shelf: &mut shelf }.enter(dir, false);
        close(closed);
    }
    planted.doubts = shelf.leave();
    if planted.count == 0 && !planted.doubts.is_empty() {
        // Otherwise there would be nothing to report.
        let why = || "the file system did not say what became of a name".to_owned();
        planted.incomplete.get_or_insert_with(why);
    }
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
                    self.take(dir, name, false);
                }
            } else if !self.sb.in_config(&self.path) {
                #[cfg(test)]
                tests::somebody_else_acts(name);
                let inner = openat(dir, name, path_flags(), Mode::empty());
                if inner.is_err() || !too_deep(self.root, &self.path) {
                    self.enter(inner, writable);
                } else if writable {
                    self.take(dir, name, true);
                }
            }
            self.path.pop();
        }
        Ok(())
    }

    /// Takes `name`, which is at `self.path`, out of `dir`. `deep`: the name itself does no harm, but the directory is
    /// too deep to be searched.
    fn take(&mut self, dir: BorrowedFd<'_>, name: &OsStr, deep: bool) {
        #[cfg(test)]
        tests::somebody_else_acts(name);
        let was = self.path.strip_prefix(self.sb.root()).unwrap_or(&self.path);
        let mut inner = None;
        let (gone, outcome) = match self.shelf.take(dir, name, was) {
            Ok(list) => {
                self.planted.list.get_or_insert(list);
                (true, "moved away".to_owned())
            }
            // From another file system, for example.
            Err(e) => {
                let here = self.path.clone();
                let (gone, outcome) = if deep {
                    // Another name would not help. And some file systems name what was renamed again in the list of `dir`,
                    // which ader is still reading, so this could go on without end.
                    match self.close_deep(dir, name, &here) {
                        Some(true) => (false, format!("closed, because it cannot be moved: {e}")),
                        Some(false) => (false, format!("could NOT be removed: {e}")),
                        None => return,
                    }
                } else {
                    match rename(dir, name) {
                        Ok(other) => {
                            let path = here.with_file_name(&other);
                            let mut outcome = format!("renamed to `{other}`");
                            if !too_deep(self.root, &path) {
                                inner = Some((path, openat(dir, &other, path_flags(), Mode::empty())));
                            } else if self.close_deep(dir, OsStr::new(&other), &path) == Some(true) {
                                outcome += " and closed";
                            }
                            (true, outcome)
                        }
                        // Somebody was faster.
                        Err(Errno::NOENT) => return,
                        Err(e) => disarm(dir, name, e, &self.shelf.scratch),
                    }
                };
                self.planted.in_place = true;
                (gone, outcome)
            }
        };
        self.planted.count += 1;
        let list = if gone { &mut self.planted.removed } else { &mut self.planted.kept };
        if list.len() < NAMED {
            let why = if deep { "nested too deep, " } else { "" };
            list.push((self.path.clone(), format!("{why}{outcome}")));
        }
        // It stays where programs work. With a `HEAD` in it, they could create nothing beside it any more.
        if let Some((path, dir)) = inner {
            self.path = path;
            self.enter(dir, true);
        }
    }

    /// Closes the directory `name` in `dir`, which is at `path` and too deep to be searched. Returns whether that helped,
    /// and None if it is gone or no directory.
    fn close_deep(&mut self, dir: BorrowedFd<'_>, name: &OsStr, path: &Path) -> Option<bool> {
        let closed = match openat(dir, name, path_flags(), Mode::empty()) {
            Err(Errno::NOENT | Errno::NOTDIR) => return None,
            it => it.is_ok_and(|it| shut(&it)),
        };
        if !closed {
            let path = short(self.sb, path);
            let why = format!("`{path}` is nested too deep, and could not be closed");
            self.planted.incomplete.get_or_insert(why);
        }
        Some(closed)
    }
}

/// Makes `name` in `dir` harmless, which can be neither moved nor renamed because of `e`. On a full disk a full directory
/// has no room for another name. Returns whether it is gone, and what became of it.
fn disarm(dir: BorrowedFd<'_>, name: &OsStr, e: Errno, scratch: &Scratch) -> (bool, String) {
    let because = format!("because it cannot be moved: {e}");
    // A link has no permissions of its own, and a file has the same ones under all its names. So whoever closes them can hit
    // what came with the project, or what the user works with. That stays, and this is only one way to it.
    let one_of_several = match (readlinkat(dir, name, Vec::new()), there(dir, name)) {
        (Ok(target), _) => {
            let path = Path::new(OsStr::from_bytes(target.as_bytes()));
            let shown = escaped(path);
            // Escaping even one backslash can push a short target over the message limit.
            let shown =
                if path.to_string_lossy().chars().count() <= 300 { shown } else { without_middle(&shown) };
            Some(format!("a link to `{shown}`"))
        }
        (_, Ok(it)) if it.st_nlink > 1 && FileType::from_raw_mode(it.st_mode) != FileType::Directory => {
            if !matches!(scratch, Scratch::Gone) {
                return (false, format!("could NOT be removed: another name may be temporary ({e})"));
            }
            Some(format!("another name of the file with inode {} on device {}", it.st_ino, it.st_dev))
        }
        (_, Ok(_)) => None,
        // Then nobody knows whether it has others.
        (_, Err(_)) => return (false, format!("could NOT be removed: {e}")),
    };
    if let Some(what) = one_of_several {
        if unlinkat(dir, name, AtFlags::empty()).is_ok() {
            return (true, format!("{what}, deleted, {because}"));
        }
    } else {
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        if openat(dir, name, flags, Mode::empty()).is_ok_and(|it| shut(&it)) {
            return (false, format!("closed, {because}"));
        }
    }
    (false, format!("could NOT be removed: {e}"))
}

/// Gives `name` in `dir` a name under which it does no harm.
fn rename(dir: BorrowedFd<'_>, name: &OsStr) -> Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let was: String = name.to_string_lossy().trim_start_matches('.').chars().take(50).collect();
    let other = format!("ader-removed-{was}-{now}");
    relocate(dir, name, None, &other)?;
    Ok(other)
}

fn there(dir: BorrowedFd<'_>, name: impl Arg) -> Result<Stat> {
    statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
}

/// Moves `name` to the private shelf, or renames it in place if there is no shelf.
fn relocate(dir: BorrowedFd<'_>, name: &OsStr, shelf: Option<BorrowedFd<'_>>, other: &str) -> Result<()> {
    let to = shelf.unwrap_or(dir);
    // A directory that moves gets another `..`. For that its owner has to be allowed to write in it.
    let inner = openat(dir, name, path_flags(), Mode::empty()).ok();
    let closed = inner.as_ref().and_then(|inner| give_access(inner, 0o700));
    let moved = match renameat_with(dir, name, to, other, RenameFlags::NOREPLACE) {
        // Only the fresh, private shelf has a single writer. In the original directory somebody
        // could create the destination between the check and an ordinary rename.
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) if shelf.is_some() => match there(to, other) {
            Err(Errno::NOENT) => renameat(dir, name, to, other),
            _ => Err(Errno::EXIST),
        },
        moved => moved,
    };
    if let Some((inner, mode)) = inner.zip(closed) {
        set_mode(&inner, mode);
    }
    // A network file system can report that it failed although it did it, and then not find it either. What is no longer where
    // it was counts as moved, or nobody would hear of it.
    let done =
        |e| there(to, other).is_ok() || e != Errno::NOENT && matches!(there(dir, name), Err(Errno::NOENT));
    match moved {
        Err(Errno::EXIST | Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => moved,
        Err(e) if done(e) => Ok(()),
        moved => moved,
    }
}

/// On one line. What is no valid text shows its bytes, or two names could look the same.
fn escaped(path: &Path) -> String {
    let mut text = String::new();
    for chunk in path.as_os_str().as_bytes().utf8_chunks() {
        text.extend(chunk.valid().escape_debug());
        text.extend(chunk.invalid().escape_ascii().map(char::from));
    }
    text
}

/// `.ader/removed/<time>` in the project, where ader puts what it takes away. It is made for the first name.
///
/// Nobody shall get into it by accident. Git runs commands that it finds in the settings of a repository, and many shell
/// prompts run Git wherever somebody goes. So it is closed in the end, and a file beside it says so.
struct Shelf {
    /// The project's `.ader`.
    state: PathBuf,
    /// The program's own directory, until ader deletes it.
    scratch: Scratch,
    made: Option<Result<Made>>,
    /// As in [`reach`].
    closed: Vec<(OwnedFd, u32)>,
}

enum Scratch {
    Pending(PathBuf),
    Gone,
    Failed,
}

struct Made {
    name: String,
    /// The directory it is in.
    above: OwnedFd,
    dir: OwnedFd,
    /// The file beside it, which says where each name was.
    list: PathBuf,
    /// None if something wrong is in it that cannot be taken back.
    lines: Option<File>,
    /// The number that was given last. None is given twice, because a name can be there without ader knowing it.
    last: usize,
    /// How many names were moved.
    count: usize,
    /// Whether nobody knows if a name that is in the list was moved.
    unsure: bool,
}

fn about(shelf: &str) -> String {
    format!(
        "These names were new after a program ran under Landlock. ader cannot tell who made them, so it moved them to\n\
         the directory `{shelf}`, each under its number.\n\n\
         ader closes the directory (mode 000) when the call ends, because Git runs commands from the settings of a\n\
         repository, and a program may have put some there. Many shell prompts run Git in every directory that you enter.\n\n\
         If one of them is yours: chmod 700 the directory, read `config` and `hooks` without going there, and move it\n\
         back.\n\n\
         Before deleting the others, check for mounts inside this directory, including bind mounts. Unmount them first.\n\
         Then run these commands in the project. Only change permissions on directories. A file can have another name\n\
         that you use.\n\n\
         find .ader/removed/{shelf} -type d -exec chmod u+rwx {{}} \\;\n\
         rm -rf .ader/removed/{shelf}\n\n"
    )
}

impl Shelf {
    /// Moves `name` from `dir` there and returns the path of the list. `was` is where it was.
    fn take(&mut self, dir: BorrowedFd<'_>, name: &OsStr, was: &Path) -> Result<PathBuf> {
        let moved = self.put(dir, name, was);
        if moved.is_ok() || matches!(there(dir, name), Err(Errno::NOENT)) {
            return moved;
        }
        let Scratch::Pending(scratch) = &self.scratch else { return moved };
        // That can be what fills the disk. And a name in there would count as another one of a file (see [`disarm`]),
        // although it goes with the call.
        self.scratch = match remove_tree(scratch) {
            Ok(()) => Scratch::Gone,
            Err(_) => Scratch::Failed,
        };
        self.made.take_if(|made| made.is_err());
        self.put(dir, name, was)
    }

    fn put(&mut self, dir: BorrowedFd<'_>, name: &OsStr, was: &Path) -> Result<PathBuf> {
        let now = || format!("{}-{}", now_rfc3339().replace(':', "-"), std::process::id());
        let made = self.made.take().unwrap_or_else(|| self.make(now()));
        let made = self.made.insert(made).as_mut().map_err(|e| *e)?;
        let lines = made.lines.as_mut().ok_or(Errno::IO)?;
        made.last += 1;
        let number = made.last.to_string();
        // Written in one piece, and not every character on its own.
        let line = format!("{number}\t{}\n", escaped(was));
        let end = lines.metadata().map_err(|_| Errno::IO)?.len();
        // The line comes first: without room for it, the name must not move.
        let written = lines.write_all(line.as_bytes()).map_err(|_| Errno::IO);
        let moved = written.and_then(|()| relocate(dir, name, Some(made.dir.as_fd()), &number));
        match moved {
            Ok(()) => made.count += 1,
            // Somebody was faster. Or a network file system moved it without knowing that, and then this line is all that
            // says so.
            Err(Errno::NOENT) => made.unsure = true,
            Err(_) => {
                if lines.set_len(end).is_err() {
                    made.lines = None;
                }
            }
        }
        moved.map(|()| made.list.clone())
    }

    fn make(&mut self, name: String) -> Result<Made> {
        let state = reach(&self.state, &mut self.closed)?;
        let above = self.step(state, "removed", false)?;
        let dir = self.step(above.try_clone().map_err(|_| Errno::MFILE)?, &name, true)?;
        let list = format!("{name}.txt");
        let flags = OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let lines =
            openat(&above, &list, flags, Mode::RUSR | Mode::WUSR).map(File::from).and_then(|mut lines| {
                // On a full disk.
                lines.write_all(about(&name).as_bytes()).map(|()| lines).map_err(|_| {
                    let _ = unlinkat(&above, &list, AtFlags::empty());
                    Errno::IO
                })
            });
        if lines.is_err() {
            let _ = unlinkat(&above, &name, AtFlags::REMOVEDIR);
        }
        let list = self.state.join("removed").join(list);
        Ok(Made { name, above, dir, list, lines: Some(lines?), last: 0, count: 0, unsure: false })
    }

    /// Makes the directory `name` in `dir` and opens it. If it is not to be `new`, it can be there already.
    fn step(&mut self, dir: OwnedFd, name: &str, new: bool) -> Result<OwnedFd> {
        let mode = give_access(&dir, 0o700);
        let made = match mkdirat(&dir, name, Mode::RWXU) {
            Err(Errno::EXIST) if !new => Ok(()),
            made => made,
        };
        let opened = made.and_then(|()| openat(&dir, name, path_flags(), Mode::empty()));
        self.closed.extend(mode.map(|mode| (dir, mode)));
        opened
    }

    /// Leaves everything as it was, but for the names that are there now. Returns what the user has to know about those.
    fn leave(self) -> Vec<String> {
        let mut doubts = Vec::new();
        if let Some(Ok(made)) = self.made {
            // If it is not empty after all, a network file system was wrong about a move.
            if made.count == 0 && unlinkat(&made.above, &made.name, AtFlags::REMOVEDIR).is_ok() {
                let _ = unlinkat(&made.above, format!("{}.txt", made.name), AtFlags::empty());
            } else {
                let shelf = format!(".ader/removed/{}", made.name);
                // As long as it can be listed.
                let known = !made.unsure && count(&made.dir) == Ok(made.count);
                if !shut(&made.dir) {
                    doubts.push(format!(
                        "`{shelf}` could not be closed: do not go into it, because Git runs commands from the settings of \
                         a repository."
                    ));
                }
                // On a network there can be too little room without anybody having said so.
                let saved = made.lines.is_some_and(|lines| lines.sync_all().is_ok());
                if !known || !saved {
                    doubts.push(format!(
                        "`{shelf}.txt` may lack something, or name something that is not there."
                    ));
                }
            }
        }
        close(self.closed);
        doubts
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

/// Takes everybody's permissions on `it` away, so that nothing in it is used by accident. Returns whether that helps, which
/// only a try can tell: root needs no permission, and some file systems have none or ask for none.
fn shut(it: &OwnedFd) -> bool {
    if !set_mode(it, 0) {
        return false;
    }
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let read = openat(CWD, through(it), flags, Mode::empty());
    // Whoever may not list a directory can still have the right to use what is in it.
    let entered = openat(it, ".", path_flags(), Mode::empty());
    matches!(read, Err(Errno::ACCESS)) && entered.is_err()
}

/// The path of what is open as `it`. Somebody can put something else at the path it had.
fn through(it: impl AsFd) -> String {
    format!("/proc/self/fd/{}", it.as_fd().as_raw_fd())
}

fn set_mode(dir: impl AsFd, mode: u32) -> bool {
    chmod(through(dir), Mode::from_raw_mode(mode)).is_ok()
}

/// An `O_PATH` descriptor needs no permission on the directory itself, only search permission on the one above it.
fn path_flags() -> OFlags {
    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn list(dir: &OwnedFd) -> Result<Dir> {
    Dir::new(openat(dir, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?)
}

/// How many names are in `dir`.
fn count(dir: &OwnedFd) -> Result<usize> {
    let mut count = 0;
    for entry in list(dir)? {
        count += usize::from(!is_dots(entry?.file_name()));
    }
    Ok(count)
}

fn is_dots(name: &CStr) -> bool {
    matches!(name.to_bytes(), b"." | b"..")
}

/// Deletes a directory of ader with everything that programs made in it. A file `lock` in it goes last: only by that can a
/// later ader tell that somebody died or failed here, and go on.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let (above, name) = path.parent().zip(path.file_name()).ok_or(io::ErrorKind::InvalidInput)?;
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    remove_in(openat(CWD, above, flags, Mode::empty())?, name)
}

const LOCK: &CStr = c"lock";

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
            let keep = way.is_empty().then_some(LOCK);
            match empty(&dir, &name, keep, &mut failed) {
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
        if way.is_empty() && failed.is_none() {
            let _ = unlinkat(&dir, LOCK, AtFlags::empty());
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

/// Opens the directory `name` in `dir` and removes everything in it but directories and the file `keep`. Returns the names
/// of the directories.
fn empty(
    dir: &OwnedFd,
    name: &OsStr,
    keep: Option<&CStr>,
    failed: &mut Option<Errno>,
) -> Result<(OwnedFd, Vec<OsString>)> {
    // Not where something else is mounted: that is not ader's.
    let inner = match openat2(dir, name, path_flags(), Mode::empty(), ResolveFlags::NO_XDEV) {
        // An old system, or a container that lets nobody ask.
        Err(Errno::NOSYS | Errno::PERM) => openat(dir, name, path_flags(), Mode::empty())?,
        inner => inner?,
    };
    give_access(&inner, 0o700);
    let mut dirs = Vec::new();
    for entry in list(&inner)? {
        let entry = entry?;
        // Asked for, because not every file system says it in the list. If nobody can say it, the name stays.
        let is_file = |name| match there(inner.as_fd(), name) {
            Ok(it) => FileType::from_raw_mode(it.st_mode) == FileType::RegularFile,
            Err(_) => true,
        };
        let kept = Some(entry.file_name()) == keep && is_file(entry.file_name());
        if is_dots(entry.file_name()) || kept {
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
