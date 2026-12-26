//! Staging: what a sandboxed program changed in the project is not applied by the program but
//! read afterwards from the overlay's upper directory by ader, checked against the complete
//! protected-path policy and against what somebody else did meanwhile, and then applied all
//! together or not at all.
//!
//! The upper directory of an overlay holds exactly the differences to the project: new and
//! changed files and directories, symbolic links, and deletions as whiteouts (a character
//! device 0:0, or an empty file with the xattr `user.overlay.whiteout`). A directory that
//! replaces an existing one is marked opaque (`user.overlay.opaque` = `y`). Renamed directories
//! (`redirect`) and metadata-only copy-ups (`metacopy`) are not represented here: a batch that
//! contains them is rejected, never guessed.
//!
//! Applying is two-phase. *Prepare* builds all new content in a private directory on the
//! project's own file system (every entry created exclusively, never following a link). *Commit*
//! only renames: originals are moved aside, not deleted, and put back if anything fails. The
//! moved-aside originals are deleted after the whole batch succeeded.

mod conflict;
mod ignored;
mod times;
pub use conflict::{id, Before, Id};

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, File, FileTimes, FileType, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{symlink, DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::thread;

use rustix::fs::{
    lgetxattr, lgetxattr_query, mkdirat, openat, seek, unlinkat, AtFlags, Mode, OFlags, SeekFrom, CWD,
};
use rustix::io::Errno;

use crate::gitconfig::{self, GitPaths};
use crate::paths::Sandbox;
use crate::seen::lock_parent;
use conflict::{Check, Place, Placed};
use times::Times;

/// Mode bits that survive: permissions and sticky, never set-id.
const KEEP_MODE: u32 = 0o1777;
/// Every mode bit, for what is put back after a failure: set-id and sticky bits included.
const ALL_MODE: u32 = 0o7777;
/// Work between two looks at the clock: files and copied chunks.
const TICK_EVERY: usize = 16;
/// Size of one chunk when a file is copied; the clock is looked at between chunks.
const CHUNK: usize = 1 << 20;
/// Keep the writing descriptors until fsync, but never one for every file of a large build.
const SYNC_BATCH: usize = 128;
/// Enough concurrent fsyncs for the filesystem to share journal commits.
const SYNC_WORKERS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A directory that is new or replaces something: the whole subtree of `upper` is its
    /// content.
    Dir,
    File,
    Symlink(PathBuf),
    /// The path was removed.
    Whiteout,
    /// An existing directory whose permission bits changed.
    Mode(u32),
}

#[derive(Debug, Clone)]
pub struct Change {
    /// The path as the project sees it.
    pub path: PathBuf,
    /// Where the new content is, for files, directories and links.
    pub upper: PathBuf,
    pub kind: Kind,
    /// Whatever is at `path` now is replaced as a whole (an opaque directory, or a change of
    /// type), not merged.
    pub replaces: bool,
    /// Part of a subtree that a `Dir` change brings along: checked, but not applied on its own.
    pub inside: bool,
}

/// Everything a program changed under one overlay, and what ader cannot take over.
#[derive(Debug, Default)]
pub struct Collected {
    pub changes: Vec<Change>,
    /// Entries that cannot be applied faithfully (device files, overlay redirects).
    pub unsupported: Vec<(PathBuf, String)>,
}

/// What a failed attribute read says about the marker. A file system that cannot hold `user.*`
/// attributes cannot hold the overlay's markers either, so `ENOTSUP` means "no marker" like
/// `ENODATA` does. Every other error (I/O, permission, a stale handle) says nothing about the
/// marker: taking it for "absent" would merge an opaque directory into what it replaced, or turn
/// a whiteout into an empty file.
fn marker_is_absent(e: Errno) -> bool {
    matches!(e, Errno::NODATA | Errno::NOTSUP)
}

/// The most an extended attribute can hold on Linux (`XATTR_SIZE_MAX`).
const XATTR_MAX: usize = 64 * 1024;

/// The overlay marker `name` of the entry at `path` itself, never of a symlink's target, in full
/// (a redirect holds a path). `None` when there is none.
fn xattr(path: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let name = format!("user.overlay.{name}");
    let mut buf = vec![0u8; 256];
    // The value can change between asking for its size and reading it, so the read is repeated.
    for _ in 0..8 {
        match lgetxattr(path, &name, &mut buf) {
            Ok(n) => {
                buf.truncate(n);
                return Ok(Some(buf));
            }
            Err(Errno::RANGE) => match lgetxattr_query(path, &name) {
                Ok(n) if n <= XATTR_MAX => buf = vec![0u8; n.max(buf.len() + 1)],
                Ok(n) => {
                    return Err(io::Error::other(format!(
                        "the marker {name} of {} is {n} bytes",
                        path.display()
                    )))
                }
                Err(e) if marker_is_absent(e) => return Ok(None),
                Err(e) => return Err(e.into()),
            },
            Err(e) if marker_is_absent(e) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    Err(io::Error::other(format!("the marker {name} of {} keeps changing", path.display())))
}

fn is_whiteout(meta: &fs::Metadata, path: &Path) -> io::Result<bool> {
    let kind = meta.file_type();
    if kind.is_char_device() && meta.rdev() == 0 {
        return Ok(true);
    }
    Ok(kind.is_file() && meta.len() == 0 && xattr(path, "whiteout")?.is_some())
}

/// The entries of `dir` in name order. The clock is looked at while they are read and around the
/// sort, so that a very wide directory cannot hold up a cancelled call.
fn read_sorted<E: From<io::Error> + From<Stop>>(
    dir: &Path,
    ticker: &Ticker<'_>,
) -> Result<Vec<fs::DirEntry>, E> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        ticker.tick()?;
        entries.push(entry?);
    }
    ticker.check()?;
    entries.sort_by_key(|e| e.file_name());
    ticker.check()?;
    Ok(entries)
}

/// Why collecting stopped.
#[derive(Debug)]
pub enum CollectError {
    Io(io::Error),
    Stop(Stop),
}

impl From<io::Error> for CollectError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Stop> for CollectError {
    fn from(s: Stop) -> Self {
        Self::Stop(s)
    }
}

/// Counts work and looks at the clock every [`TICK_EVERY`] steps.
struct Ticker<'a> {
    alive: &'a dyn Fn() -> Result<(), Stop>,
    steps: Cell<usize>,
}

impl<'a> Ticker<'a> {
    fn new(alive: &'a dyn Fn() -> Result<(), Stop>) -> Self {
        Self { alive, steps: Cell::new(0) }
    }

    fn check(&self) -> Result<(), Stop> {
        (self.alive)()
    }

    fn tick(&self) -> Result<(), Stop> {
        let n = self.steps.get() + 1;
        self.steps.set(n);
        if n.is_multiple_of(TICK_EVERY) {
            (self.alive)()?;
        }
        Ok(())
    }
}

/// Reads the upper directory `upper` of the overlay at `dest`. The overlay's own root is
/// compared too: its upper directory starts with the mode of the live one, so a difference is
/// something the program did.
pub fn collect(
    dest: &Path,
    upper: &Path,
    alive: &dyn Fn() -> Result<(), Stop>,
) -> Result<Collected, CollectError> {
    let mut out = Collected::default();
    let ticker = Ticker::new(alive);
    let top = fs::symlink_metadata(upper)?.mode() & KEEP_MODE;
    if fs::symlink_metadata(dest).is_ok_and(|m| m.is_dir() && m.mode() & KEEP_MODE != top) {
        out.changes.push(Change {
            path: dest.to_owned(),
            upper: upper.to_owned(),
            kind: Kind::Mode(top),
            replaces: false,
            inside: false,
        });
    }
    walk(dest, upper, Path::new(""), false, &mut out, &ticker)?;
    out.changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn walk(
    dest: &Path,
    upper: &Path,
    rel: &Path,
    inside: bool,
    out: &mut Collected,
    ticker: &Ticker<'_>,
) -> Result<(), CollectError> {
    for entry in read_sorted::<CollectError>(&upper.join(rel), ticker)? {
        ticker.tick()?;
        let rel = rel.join(entry.file_name());
        let (path, source) = (dest.join(&rel), upper.join(&rel));
        let meta = fs::symlink_metadata(&source)?;
        let kind = meta.file_type();
        if xattr(&source, "redirect")?.is_some() || xattr(&source, "metacopy")?.is_some() {
            out.unsupported.push((path, "renamed or copied up by the overlay (redirect or metacopy)".into()));
            continue;
        }
        let change = |kind: Kind, replaces: bool| Change {
            path: path.clone(),
            upper: source.clone(),
            kind,
            replaces,
            inside,
        };
        if is_whiteout(&meta, &source)? {
            // Below a replaced directory a whiteout hides nothing.
            if !inside {
                out.changes.push(change(Kind::Whiteout, false));
            }
        } else if kind.is_dir() {
            let live = fs::symlink_metadata(&path).ok();
            let opaque = xattr(&source, "opaque")?.is_some_and(|v| v == b"y");
            let replaces = opaque || live.as_ref().is_some_and(|m| !m.is_dir());
            let new = live.is_none();
            if !inside && (new || replaces) {
                out.changes.push(change(Kind::Dir, replaces));
            } else if inside {
                out.changes.push(change(Kind::Dir, false));
            } else {
                let mode = meta.mode() & KEEP_MODE;
                if live.is_some_and(|m| m.mode() & KEEP_MODE != mode) {
                    out.changes.push(change(Kind::Mode(mode), false));
                }
            }
            walk(dest, upper, &rel, inside || new || replaces, out, ticker)?;
        } else if kind.is_file() {
            out.changes.push(change(Kind::File, false));
        } else if kind.is_symlink() {
            let target = fs::read_link(&source)?;
            out.changes.push(change(Kind::Symlink(target), false));
        } else {
            out.unsupported.push((path, describe(kind)));
        }
    }
    Ok(())
}

fn describe(kind: FileType) -> String {
    let what = if kind.is_fifo() {
        "a named pipe"
    } else if kind.is_socket() {
        "a socket"
    } else {
        "a device file"
    };
    what.into()
}

/// Why validation or apply stopped before it was done: the call was cancelled or ran out of
/// time. Nothing has been changed in the project when this is returned before the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    /// The command's own timeout (`timeout_s`) passed.
    CommandTimeout,
    /// The script's time limit passed.
    ScriptDeadline,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "the call was cancelled",
            Self::CommandTimeout => "the command's time limit is over",
            Self::ScriptDeadline => "the script's time limit is over",
        })
    }
}

/// The protected-path policy applied to staged changes. Git configuration is read once per
/// directory.
pub struct Policy<'a> {
    sb: &'a Sandbox,
    write_roots: &'a [PathBuf],
    /// What the scan before the call found protected, wherever it is: a hooks directory that a
    /// repository beside the change names is not among the git configs of the change's own ancestors.
    protected: &'a [PathBuf],
    git: RefCell<HashMap<PathBuf, Rc<GitPaths>>>,
    alive: &'a dyn Fn() -> Result<(), Stop>,
    steps: Cell<usize>,
}

impl<'a> Policy<'a> {
    pub fn new(
        sb: &'a Sandbox,
        write_roots: &'a [PathBuf],
        protected: &'a [PathBuf],
        alive: &'a dyn Fn() -> Result<(), Stop>,
    ) -> Self {
        Self { sb, write_roots, protected, git: RefCell::new(HashMap::new()), alive, steps: Cell::new(0) }
    }

    fn git_paths(&self, path: &Path) -> Rc<GitPaths> {
        let key = path.parent().unwrap_or(path).to_owned();
        self.git
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| Rc::new(gitconfig::collect_for(self.sb, path, &|name| std::env::var_os(name))))
            .clone()
    }

    fn tick(&self) -> Result<(), Stop> {
        let n = self.steps.get() + 1;
        self.steps.set(n);
        if n.is_multiple_of(256) {
            (self.alive)()?;
        }
        Ok(())
    }

    /// Why `change` may not be applied, if it may not.
    pub fn refuse(&self, change: &Change) -> Result<Option<String>, Stop> {
        self.tick()?;
        let path = &change.path;
        if !self.write_roots.iter().any(|root| path.starts_with(root)) {
            return Ok(Some("outside allow.write".into()));
        }
        if self.sb.protected_by_name(path)
            || self.protected.iter().any(|p| path.starts_with(p))
            || self.git_paths(path).touches(path)
        {
            return Ok(Some("protected".into()));
        }
        if change.inside {
            return Ok(None);
        }
        // Whatever the change removes of an existing directory goes with it: removal, a new
        // opaque directory, a file or link in its place. Everything in it must be unprotected.
        let live_dir = fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
        let destroys = match change.kind {
            Kind::Whiteout | Kind::File | Kind::Symlink(_) => true,
            Kind::Dir => change.replaces,
            Kind::Mode(_) => false,
        };
        if destroys && live_dir {
            if let Some(inner) = self.protected.iter().find(|p| p.starts_with(path) && *p != path) {
                return Ok(Some(format!("it would remove the protected {}", self.sb.display(inner))));
            }
            if let Some(inner) = self.protected_inside(path)? {
                return Ok(Some(format!("it would remove the protected {}", self.sb.display(&inner))));
            }
        }
        // The parents must be the project's own directories, not links that lead elsewhere.
        for parent in path.ancestors().skip(1) {
            if !self.write_roots.iter().any(|root| parent.starts_with(root)) {
                break;
            }
            if fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
                return Ok(Some("its parent directory is a symbolic link".into()));
            }
        }
        Ok(None)
    }

    /// A protected entry somewhere below `dir`, found by looking at the whole subtree. A
    /// directory that cannot be read counts as protected: what cannot be examined is refused.
    fn protected_inside(&self, dir: &Path) -> Result<Option<PathBuf>, Stop> {
        let mut stack = vec![dir.to_owned()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { return Ok(Some(dir)) };
            for entry in entries {
                self.tick()?;
                let Ok(entry) = entry else { return Ok(Some(dir)) };
                let path = entry.path();
                if self.sb.protected_by_name(&path) || self.git_paths(&path).touches(&path) {
                    return Ok(Some(path));
                }
                match entry.file_type() {
                    Ok(t) if t.is_dir() => stack.push(path),
                    Ok(_) => {}
                    Err(_) => return Ok(Some(path)),
                }
            }
        }
        Ok(None)
    }
}

// ---- applying ----

/// An error of [`apply`]: what happened, whether the project is as before, and where the
/// originals are if something could not be put back.
#[derive(Debug)]
pub struct ApplyError {
    pub message: String,
    /// The project is as it was before the call (nothing was changed, or all was rolled back).
    pub restored: bool,
    /// The commit had started, so the project was changed for a while at least.
    pub began: bool,
    /// Directories that still hold moved-aside originals (only when `restored` is false).
    pub kept: Vec<PathBuf>,
    /// Set when the call was cancelled or ran out of time before the commit started.
    pub stopped: Option<Stop>,
    /// What somebody else did since the program was started, if that is the reason: their version stays,
    /// and as the changes of a program belong together, none of them is applied.
    pub theirs: Vec<(PathBuf, String)>,
}

impl ApplyError {
    fn clean(message: String) -> Self {
        Self { message, restored: true, began: false, kept: Vec::new(), stopped: None, theirs: Vec::new() }
    }
}

/// Where one write root's new content and replaced originals go: a directory on the root's own
/// file system. `base` is the trusted directory it is created in; everything between `base`
/// and `dir` is created, or checked, one component at a time without following links.
#[derive(Debug, Clone)]
pub struct Home {
    pub root: PathBuf,
    pub base: PathBuf,
    pub dir: PathBuf,
}

/// A created [`Home`]. The directory is held open and used through `/proc/self/fd`, so that a
/// path component that someone swaps for a link afterwards leads nowhere else.
struct Staging {
    real: PathBuf,
    parent: OwnedFd,
    name: OsString,
    dir: OwnedFd,
    work: PathBuf,
}

impl Staging {
    fn create(base: &Path, dir: &Path) -> io::Result<Self> {
        let names: Vec<OsString> = dir
            .strip_prefix(base)
            .map_err(|_| io::Error::other("not inside its base directory"))?
            .components()
            .map(|c| match c {
                std::path::Component::Normal(n) => Ok(n.to_owned()),
                _ => Err(io::Error::other("not a plain relative path")),
            })
            .collect::<io::Result<_>>()?;
        let mut cur = openat(CWD, base, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
        for (i, name) in names.iter().enumerate() {
            let last = i + 1 == names.len();
            match mkdirat(&cur, name, Mode::RWXU) {
                Ok(()) => {}
                // A parent may exist already; the directory of this call must not.
                Err(Errno::EXIST) if !last => {}
                Err(e) => return Err(e.into()),
            }
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let next = openat(&cur, name, flags, Mode::empty()).map_err(|e| match e {
                Errno::LOOP | Errno::NOTDIR => io::Error::other(format!(
                    "`{}` is a symbolic link or not a directory; it is not followed",
                    name.to_string_lossy()
                )),
                e => e.into(),
            })?;
            if last {
                let work = PathBuf::from(format!("/proc/self/fd/{}", next.as_raw_fd()));
                return Ok(Self { real: dir.to_owned(), parent: cur, name: name.clone(), dir: next, work });
            }
            cur = next;
        }
        Err(io::Error::other("no directory name"))
    }

    /// Removes the directory and what is left in it. Returns the first thing that could not be
    /// removed, with the reason; the rest is still tried.
    fn remove(&self) -> Option<String> {
        let _ = &self.dir;
        let mut first = None;
        let mut note = |what: &dyn fmt::Display, e: &dyn fmt::Display| {
            first.get_or_insert_with(|| format!("{what}: {e}"));
        };
        match fs::read_dir(&self.work) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let shown = self.real.join(entry.file_name());
                    #[cfg(test)]
                    if tests::FAIL_REMOVE.with(Cell::get) {
                        note(&shown.display(), &"injected removal failure");
                        continue;
                    }
                    let result = if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                        remove_tree(&path)
                    } else {
                        fs::remove_file(&path)
                    };
                    if let Err(e) = result {
                        note(&shown.display(), &e);
                    }
                }
            }
            Err(e) => note(&self.real.display(), &e),
        }
        if let Err(e) = unlinkat(&self.parent, &self.name, AtFlags::REMOVEDIR) {
            note(&self.real.display(), &io::Error::from(e));
        }
        first
    }
}

enum Undo {
    /// `from` was moved to `aside`; `mode` is its permission to restore after moving it back.
    Moved {
        from: PathBuf,
        aside: PathBuf,
        mode: Option<u32>,
    },
    Placed {
        path: PathBuf,
        trash: PathBuf,
        placed: Option<Placed>,
    },
    Chmod {
        path: PathBuf,
        mode: u32,
    },
}

fn nofollow() -> i32 {
    OFlags::NOFOLLOW.bits() as i32
}

/// What stops the preparation of new content.
enum PrepareError {
    Io(io::Error),
    Sync(PathBuf, io::Error),
    Stop(Stop),
}

impl From<io::Error> for PrepareError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Stop> for PrepareError {
    fn from(s: Stop) -> Self {
        Self::Stop(s)
    }
}

/// A write error that only shows up at fsync would otherwise be applied as a truncated file.
/// Sync the original descriptors (reopening could miss an earlier writeback error) and join
/// every worker before returning, even on failure. Only calls already in progress may finish
/// after a stop. The caller participates so even a failed thread creation leaves a worker.
fn sync_batch(
    files: &mut Vec<(&Path, File)>,
    alive: &(dyn Fn() -> Result<(), Stop> + Sync),
    sync: &(dyn Fn(&File) -> io::Result<()> + Sync),
) -> Result<(), PrepareError> {
    let next = AtomicUsize::new(0);
    let failed = OnceLock::new();
    let work = || {
        while failed.get().is_none() {
            let Some((path, file)) = files.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
            if let Err(stop) = alive() {
                let _ = failed.set(PrepareError::Stop(stop));
                break;
            }
            if let Err(e) = sync(file) {
                let _ = failed.set(PrepareError::Sync(path.to_path_buf(), e));
                break;
            }
        }
    };
    thread::scope(|scope| {
        for _ in 1..files.len().min(SYNC_WORKERS) {
            if failed.get().is_some() || thread::Builder::new().spawn_scoped(scope, work).is_err() {
                break;
            }
        }
        work();
    });
    files.clear();
    failed.into_inner().map_or(Ok(()), Err)
}

/// Copies `from` to the new file `to`, which must not exist, with its mode and modification
/// time set through the open descriptor (a read-only mode must not get in the way). The clock is
/// looked at between chunks, so that a large file does not outlast the call's deadline.
fn prepare_file(from: &Path, to: &Path, ticker: &Ticker<'_>) -> Result<File, PrepareError> {
    ticker.tick()?;
    let mut source = OpenOptions::new().read(true).custom_flags(nofollow()).open(from)?;
    let meta = source.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other(format!("{} is not a regular file any more", from.display())).into());
    }
    let mut target =
        OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(nofollow()).open(to)?;
    // The logical length is set first and only the data extents are written: a 4 GiB image with
    // one data block must not need 4 GiB of free space to be applied.
    target.set_len(meta.len())?;
    copy_data(&mut source, &mut target, meta.len(), from, ticker)?;
    target.set_permissions(fs::Permissions::from_mode(meta.mode() & KEEP_MODE))?;
    // Build tools compare modification times.
    target.set_times(FileTimes::new().set_modified(meta.modified()?))?;
    Ok(target)
}

/// Copies the data extents of `source` below `len` to the same offsets of `target`, found with
/// `SEEK_DATA` and `SEEK_HOLE`; a file system that does not track holes reports one extent.
fn copy_data(
    source: &mut File,
    target: &mut File,
    len: u64,
    name: &Path,
    ticker: &Ticker<'_>,
) -> Result<(), PrepareError> {
    let mut buf = vec![0u8; CHUNK];
    let mut pos = 0;
    while pos < len {
        let start = match seek(&*source, SeekFrom::Data(pos)) {
            Ok(start) => start,
            // Only a hole is left.
            Err(Errno::NXIO) => break,
            Err(e) => return Err(io::Error::from(e).into()),
        };
        if start >= len {
            break;
        }
        let end = seek(&*source, SeekFrom::Hole(start)).map_err(io::Error::from)?.min(len);
        source.seek(io::SeekFrom::Start(start))?;
        target.seek(io::SeekFrom::Start(start))?;
        let mut left = end - start;
        while left > 0 {
            let want = usize::try_from(left).map_or(CHUNK, |l| l.min(CHUNK));
            let n = source.read(&mut buf[..want])?;
            if n == 0 {
                return Err(io::Error::other(format!(
                    "{} became shorter while it was copied",
                    name.display()
                ))
                .into());
            }
            target.write_all(&buf[..n])?;
            left -= n as u64;
            ticker.tick()?;
        }
        // One tick per extent too: a file of many small extents has few chunks.
        ticker.tick()?;
        pos = end;
    }
    Ok(())
}

/// Builds a copy of the directory tree `from` at the new directory `to`. The top directory
/// stays 0700 (a directory can only be moved to another parent if it is writable); the caller
/// sets its final mode after the move. `links` makes a pair of files that were linked in the
/// program's tree a pair here.
fn prepare_tree(
    from: &Path,
    to: &Path,
    links: &mut HashMap<(u64, u64), PathBuf>,
    top: bool,
    ticker: &Ticker<'_>,
    ready: &mut dyn FnMut(&Path, File) -> Result<(), PrepareError>,
) -> Result<(), PrepareError> {
    DirBuilder::new().mode(0o700).create(to)?;
    for entry in read_sorted::<PrepareError>(from, ticker)? {
        ticker.tick()?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let meta = fs::symlink_metadata(&source)?;
        if is_whiteout(&meta, &source)? {
            continue;
        }
        let kind = meta.file_type();
        if kind.is_dir() {
            prepare_tree(&source, &target, links, false, ticker, ready)?;
        } else if kind.is_file() {
            prepare_linked(&source, &target, &meta, links, ticker, ready)?;
        } else if kind.is_symlink() {
            symlink(fs::read_link(&source)?, &target)?;
        }
    }
    if !top {
        fs::set_permissions(to, fs::Permissions::from_mode(fs::symlink_metadata(from)?.mode() & KEEP_MODE))?;
    }
    Ok(())
}

fn prepare_linked(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    links: &mut HashMap<(u64, u64), PathBuf>,
    ticker: &Ticker<'_>,
    ready: &mut dyn FnMut(&Path, File) -> Result<(), PrepareError>,
) -> Result<(), PrepareError> {
    if meta.nlink() > 1 {
        let id = (meta.dev(), meta.ino());
        if let Some(first) = links.get(&id) {
            if fs::hard_link(first, to).is_ok() {
                return Ok(());
            }
        }
        ready(to, prepare_file(from, to, ticker)?)?;
        links.entry(id).or_insert_with(|| to.to_owned());
        return Ok(());
    }
    ready(to, prepare_file(from, to, ticker)?)
}

/// Moves `path` to `aside`. A directory that is not writable is opened up for the move; that
/// change is journaled before the retry, so that no failure after it can leave the mode behind.
fn move_aside(path: &Path, aside: &Path, journal: &mut Vec<Undo>) -> io::Result<Option<u32>> {
    match fs::rename(path, aside) {
        Ok(()) => Ok(None),
        // A directory without write permission cannot be moved to another parent.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_dir() {
                return Err(e);
            }
            let mode = meta.mode() & ALL_MODE;
            fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))?;
            journal.push(Undo::Chmod { path: path.to_owned(), mode });
            fs::rename(path, aside)?;
            Ok(Some(mode))
        }
        Err(e) => Err(e),
    }
}

/// The directory in which entries are being renamed, locked as `fs.write` does it: two runs of ader can
/// end at the same moment. The last one is let go first, so that they never wait for each other.
#[derive(Default)]
struct Folder {
    dir: PathBuf,
    _lock: Option<File>,
}

impl Folder {
    fn enter(&mut self, path: &Path) {
        let dir = path.parent().unwrap_or(path);
        if self.dir != dir {
            self._lock = None;
            self._lock = lock_parent(path);
            self.dir = dir.to_owned();
        }
    }
}

/// Puts everything back. Returns what could not be restored. What somebody else has changed since the
/// commit put it there stays as it is, and the original stays aside.
fn roll_back(journal: Vec<Undo>, check: &mut Check<'_>) -> Vec<String> {
    let mut failed = Vec::new();
    let mut folder = Folder::default();
    let mut left = PathBuf::new();
    for undo in journal.into_iter().rev() {
        let (Undo::Moved { from: path, .. } | Undo::Placed { path, .. } | Undo::Chmod { path, .. }) = &undo;
        let path = path.clone();
        // One step for this place was not undone, so the ones before it cannot be either.
        if path == left {
            continue;
        }
        folder.enter(&path);
        let taken = fs::symlink_metadata(&path).is_ok();
        let theirs = match &undo {
            Undo::Placed { placed, .. } => taken && !check.untouched(&path, *placed),
            Undo::Moved { .. } => taken,
            Undo::Chmod { .. } => false,
        };
        let result = match undo {
            _ if theirs => Err(io::Error::other("somebody else changed it, and their version stays")),
            Undo::Placed { .. } if !taken => Ok(()),
            Undo::Placed { trash, .. } => fs::rename(&path, &trash).map(|()| {
                check.renamed(&trash);
            }),
            Undo::Moved { aside, mode, .. } => fs::rename(&aside, &path).and_then(|()| match mode {
                Some(mode) => fs::set_permissions(&path, fs::Permissions::from_mode(mode)),
                None => Ok(()),
            }),
            Undo::Chmod { mode, .. } => fs::set_permissions(&path, fs::Permissions::from_mode(mode)),
        };
        if let Err(e) = result {
            // Two builds at once write to the same output. The later one is right.
            if !(theirs && check.is_ignored(path.parent().unwrap_or(&path))) {
                failed.push(format!("{}: {e}", path.display()));
            }
            left = path;
        }
    }
    failed
}

fn depth(path: &Path) -> usize {
    path.components().count()
}

/// What [`apply`] did.
#[derive(Debug)]
pub struct Applied {
    /// How many changes were applied.
    pub count: usize,
    /// Directories with build output that somebody else removed. What the program changed in them is left out.
    pub gone: Vec<(PathBuf, String)>,
    /// Directories that could not be removed after the commit, with the reason. The changes are
    /// in the project all the same; these still hold the replaced originals and are the user's to
    /// delete.
    pub retained: Vec<(PathBuf, String)>,
}

/// Applies `changes`, which `Policy` has accepted, to the project. `homes` says, for each write
/// root, where its new content and the originals that are replaced go; roots that share a
/// directory share one. `alive` is asked often while content is prepared and before anything in
/// the project is touched; once the commit has started it is finished or rolled back, never
/// abandoned.
///
/// If somebody else worked in the same places since `before`, nothing is applied. One change can need
/// another: without the new name of a moved file, removing the old one would lose it.
///
/// On an error the project is as before unless [`ApplyError::restored`] is false. A directory
/// that cannot be removed after a successful commit is no error: it is reported in
/// [`Applied::retained`].
pub fn apply(
    changes: &[Change],
    homes: &[Home],
    before: &Before,
    alive: &(dyn Fn() -> Result<(), Stop> + Sync),
) -> Result<Applied, ApplyError> {
    apply_with_sync(changes, homes, before, alive, &File::sync_all)
}

fn apply_with_sync(
    changes: &[Change],
    homes: &[Home],
    before: &Before,
    alive: &(dyn Fn() -> Result<(), Stop> + Sync),
    sync: &(dyn Fn(&File) -> io::Result<()> + Sync),
) -> Result<Applied, ApplyError> {
    let mut stagings: Vec<Staging> = Vec::new();
    let mut by_root = Vec::new();
    let finish = |stagings: &[Staging]| {
        for staging in stagings {
            let _ = staging.remove();
        }
    };
    for home in homes {
        if let Some(i) = stagings.iter().position(|s| s.real == home.dir) {
            by_root.push((home, i));
            continue;
        }
        match Staging::create(&home.base, &home.dir) {
            Ok(s) => {
                by_root.push((home, stagings.len()));
                stagings.push(s);
            }
            Err(e) => {
                finish(&stagings);
                return Err(ApplyError::clean(format!("cannot create {}: {e}", home.dir.display())));
            }
        }
    }
    let home_of = |path: &Path| {
        by_root.iter().find(|(h, _)| path.starts_with(&h.root)).map(|(_, i)| &stagings[*i].work)
    };

    // Phase 1: prepare. Nothing in the project is touched.
    let ticker = Ticker::new(alive);
    let mut prepared: HashMap<usize, PathBuf> = HashMap::new();
    let mut links: HashMap<(u64, u64), PathBuf> = HashMap::new();
    let mut theirs = Vec::new();
    let prepare = (|| -> Result<(), PrepareError> {
        if let Some(change) = changes.iter().find(|c| home_of(&c.path).is_none()) {
            return Err(io::Error::other(format!("no staging home for {}", change.path.display())).into());
        }
        let mut check = Check::new(changes, homes, before);
        let (mut files, mut written) = (Vec::new(), Vec::new());
        for (i, change) in changes.iter().enumerate().filter(|(_, c)| !c.inside) {
            ticker.tick()?;
            let temp = home_of(&change.path).expect("checked above").join(format!("new-{i}"));
            let built = check.is_built(change);
            let mut ready = |new: &Path, file| {
                written.push((new.to_owned(), built));
                files.push((change.path.as_path(), file));
                if files.len() == SYNC_BATCH {
                    sync_batch(&mut files, alive, sync)?;
                }
                Ok(())
            };
            let made = match &change.kind {
                Kind::File => match fs::symlink_metadata(&change.upper) {
                    Ok(meta) => prepare_linked(&change.upper, &temp, &meta, &mut links, &ticker, &mut ready),
                    Err(e) => Err(e.into()),
                },
                Kind::Symlink(target) => symlink(target, &temp).map_err(Into::into),
                Kind::Dir => prepare_tree(&change.upper, &temp, &mut links, true, &ticker, &mut ready),
                Kind::Whiteout | Kind::Mode(_) => continue,
            };
            if let Err(PrepareError::Io(e)) = made {
                return Err(io::Error::other(format!("cannot prepare {}: {e}", change.path.display())).into());
            }
            made?;
            prepared.insert(i, temp);
        }
        sync_batch(&mut files, alive, sync)?;
        for change in changes.iter().filter(|c| !c.inside) {
            ticker.tick()?;
            if let Place::Taken(path, what) =
                check.look(change, fs::symlink_metadata(&change.path).ok().as_ref())
            {
                theirs.push((path, what));
            }
        }
        if theirs.is_empty() {
            // Not before the synchronization, which can take as long as the program did.
            let times = Times::new(&mut check, &ticker)?;
            for (new, built) in &written {
                ticker.tick()?;
                times.set(new, *built)?;
            }
        }
        Ok(alive()?)
    })();
    if let Err(error) = prepare {
        finish(&stagings);
        let (message, stopped) = match error {
            PrepareError::Io(e) => (e.to_string(), None),
            PrepareError::Sync(path, e) => (format!("cannot sync {}: {e}", path.display()), None),
            PrepareError::Stop(s) => (s.to_string(), Some(s)),
        };
        return Err(ApplyError {
            stopped,
            ..ApplyError::clean(format!("{message}; nothing was changed in the project"))
        });
    }
    if !theirs.is_empty() {
        finish(&stagings);
        theirs.dedup();
        return Err(ApplyError { theirs, ..ApplyError::clean("somebody else changed the project".into()) });
    }

    // Phase 2: commit, with a journal. Directory modes come around the content: a directory
    // that ends up read-only is made so after what is inside it is in place (deepest first), one
    // that gets more permissive before.
    let mut modes: Vec<(&Change, u32)> = changes
        .iter()
        .filter(|c| !c.inside)
        .filter_map(|c| match c.kind {
            Kind::Mode(mode) => Some((c, mode)),
            _ => None,
        })
        .collect();
    modes.sort_by_key(|(c, _)| (std::cmp::Reverse(depth(&c.path)), c.path.clone()));
    let (late, mut early): (Vec<_>, Vec<_>) = modes.into_iter().partition(|(_, mode)| mode & 0o700 != 0o700);
    early.reverse();
    let mut journal: Vec<Undo> = Vec::new();
    let mut final_modes: Vec<(PathBuf, u32)> = Vec::new();
    let mut count = 0;
    let mut gone = Vec::new();
    // They can still come in between until the last rename, so each place is looked at again.
    let mut check = Check::new(changes, homes, before);
    let commit = (|| -> io::Result<()> {
        let mut is_free = |check: &mut Check<'_>, change: &Change, live: Option<&fs::Metadata>| {
            match check.look(change, live) {
                Place::Free => return Ok(true),
                Place::Gone(path) => gone.push((path, "removed".to_owned())),
                Place::Taken(path, what) => {
                    theirs.push((path, what));
                    return Err(io::Error::other("somebody else changed the project at the same moment"));
                }
            }
            Ok(false)
        };
        let chmod = |change: &Change, mode: u32, journal: &mut Vec<Undo>| -> io::Result<()> {
            let old = fs::symlink_metadata(&change.path)?.mode() & ALL_MODE;
            fs::set_permissions(&change.path, fs::Permissions::from_mode(mode))?;
            journal.push(Undo::Chmod { path: change.path.clone(), mode: old });
            Ok(())
        };
        for (change, mode) in &early {
            if is_free(&mut check, change, None)? {
                chmod(change, *mode, &mut journal)?;
                count += 1;
            }
        }
        // A new .gitignore must not decide about an edit in this batch: such files come last, the inner
        // ones first.
        let targets =
            changes.iter().enumerate().filter(|(_, c)| !c.inside && !matches!(c.kind, Kind::Mode(_)));
        let ordinary = targets.clone().filter(|(_, c)| !c.path.ends_with(".gitignore"));
        let ignores = targets.rev().filter(|(_, c)| c.path.ends_with(".gitignore"));
        let mut folder = Folder::default();
        for (i, change) in ordinary.chain(ignores) {
            let home = home_of(&change.path).expect("checked before the preparation");
            folder.enter(&change.path);
            let live = match fs::symlink_metadata(&change.path) {
                Ok(live) => Some(live),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            if !is_free(&mut check, change, live.as_ref())? {
                continue;
            }
            if let Some(live) = live {
                let aside = home.join(format!("old-{i}"));
                match move_aside(&change.path, &aside, &mut journal) {
                    Ok(mode) => {
                        if live.nlink() > 1 {
                            check.renamed(&aside);
                        }
                        journal.push(Undo::Moved { from: change.path.clone(), aside, mode });
                    }
                    // It went away just now, as another build does it.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            match &change.kind {
                Kind::Mode(_) | Kind::Whiteout => {}
                Kind::File | Kind::Symlink(_) | Kind::Dir => {
                    let temp =
                        prepared.remove(&i).ok_or_else(|| io::Error::other("content was not prepared"))?;
                    fs::rename(&temp, &change.path)?;
                    journal.push(Undo::Placed {
                        path: change.path.clone(),
                        trash: home.join(format!("trash-{i}")),
                        placed: check.renamed(&change.path),
                    });
                    if change.kind == Kind::Dir {
                        let mode = fs::symlink_metadata(&change.upper)?.mode() & KEEP_MODE;
                        final_modes.push((change.path.clone(), mode));
                    }
                }
            }
            count += 1;
        }
        for (change, mode) in &late {
            if is_free(&mut check, change, None)? {
                chmod(change, *mode, &mut journal)?;
                count += 1;
            }
        }
        // A new directory is writable-to-us while it is filled; its real mode comes last.
        final_modes.sort_by_key(|(p, _)| std::cmp::Reverse(depth(p)));
        for (path, mode) in &final_modes {
            let old = fs::symlink_metadata(path)?.mode() & ALL_MODE;
            fs::set_permissions(path, fs::Permissions::from_mode(*mode))?;
            // Undone first, so that the directory can be moved out again.
            journal.push(Undo::Chmod { path: path.clone(), mode: old });
        }
        Ok(())
    })();
    match commit {
        Ok(()) => {
            // The commit is done and stays so, whatever the cleanup says.
            let retained =
                stagings.iter().filter_map(|s| s.remove().map(|why| (s.real.clone(), why))).collect();
            gone.sort();
            gone.dedup();
            Ok(Applied { count, gone, retained })
        }
        Err(e) => {
            let failed = roll_back(journal, &mut check);
            if failed.is_empty() {
                finish(&stagings);
                let message = format!("{e}; the project was restored to its state before the call");
                Err(ApplyError { began: true, theirs, ..ApplyError::clean(message) })
            } else {
                Err(ApplyError {
                    message: format!(
                        "{e}; rolling back failed ({}): the original files are in the directories named below",
                        failed.join("; ")
                    ),
                    restored: false,
                    began: true,
                    kept: stagings.iter().map(|s| s.real.clone()).collect(),
                    stopped: None,
                    theirs,
                })
            }
        }
    }
}

/// `remove_dir_all` that also takes directories whose mode forbids it.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    fn open_up(path: &Path) {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.is_dir() {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
                if let Ok(entries) = fs::read_dir(path) {
                    entries.flatten().for_each(|e| open_up(&e.path()));
                }
            }
        }
    }
    open_up(path);
    fs::remove_dir_all(path)
}

/// Short list of paths for a message, relative to the project.
pub fn list(sb: &Sandbox, items: &[(PathBuf, String)]) -> String {
    let mut text: Vec<String> =
        items.iter().take(10).map(|(p, why)| format!("`{}` ({why})", sb.display(p).escape_debug())).collect();
    if items.len() > 10 {
        text.push(format!("and {} more", items.len() - 10));
    }
    text.join(", ")
}

#[cfg(test)]
mod tests {
    mod concurrent;
    mod staged_sync;
    mod times;

    use std::os::unix::fs::MetadataExt;

    use ader_config::Allow;
    use rustix::fs::{setxattr, XattrFlags};
    use tempfile::TempDir;

    use super::*;

    thread_local! {
        pub(super) static FAIL_REMOVE: Cell<bool> = const { Cell::new(false) };
    }

    fn alive() -> Result<(), Stop> {
        Ok(())
    }

    struct Project {
        _dir: TempDir,
        root: PathBuf,
        upper: PathBuf,
        apply: PathBuf,
    }

    fn project() -> Project {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (root, upper, apply) =
            (base.join("project"), base.join("upper"), base.join("project/.ader/tmp/apply-1"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&upper).unwrap();
        Project { _dir: dir, root, upper, apply }
    }

    impl Project {
        fn homes(&self) -> Vec<Home> {
            vec![Home { root: self.root.clone(), base: self.root.clone(), dir: self.apply.clone() }]
        }
    }

    /// Nobody else can have done anything since.
    fn later() -> Before {
        Before { started: (i64::MAX, 0), dirs: HashMap::new(), complete: false }
    }

    fn put(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn apply_all(p: &Project) -> Result<Applied, ApplyError> {
        let found = collect(&p.root, &p.upper, &alive).unwrap();
        assert!(found.unsupported.is_empty(), "{:?}", found.unsupported);
        apply(&found.changes, &p.homes(), &later(), &alive)
    }

    fn count_files(dir: &Path) -> usize {
        fs::read_dir(dir)
            .map(|entries| {
                entries.flatten().map(|e| if e.path().is_dir() { count_files(&e.path()) } else { 1 }).sum()
            })
            .unwrap_or(0)
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_symbolic_link_in_the_staging_path_is_refused_and_not_followed() {
        for linked in [".ader", ".ader/tmp"] {
            let p = project();
            let elsewhere = p.root.parent().unwrap().join("elsewhere");
            fs::create_dir_all(&elsewhere).unwrap();
            put(&p.upper.join("a"), "new");
            if linked == ".ader" {
                symlink(&elsewhere, p.root.join(".ader")).unwrap();
            } else {
                fs::create_dir_all(p.root.join(".ader")).unwrap();
                symlink(&elsewhere, p.root.join(".ader/tmp")).unwrap();
            }
            let error = apply_all(&p).unwrap_err();
            assert!(error.restored && error.message.contains("symbolic link"), "{linked}: {error:?}");
            assert_eq!(
                fs::read_dir(&elsewhere).unwrap().count(),
                0,
                "{linked}: something was created in the link target"
            );
            assert!(!p.root.join("a").exists());
        }
    }

    #[test]
    fn a_failed_rollback_keeps_set_id_and_sticky_bits_of_directories() {
        if rustix::process::geteuid().is_root() {
            return eprintln!("SKIPPED: root ignores directory permissions");
        }
        // A directory that is moved aside although it is not writable, then put back.
        let p = project();
        put(&p.root.join("a/x"), "x");
        chmod(&p.root.join("a"), 0o2555);
        put(&p.root.join("ro/y"), "y-old");
        put(&p.upper.join("a"), "now a file");
        put(&p.upper.join("ro/y"), "y-new");
        chmod(&p.upper.join("ro"), 0o555);
        chmod(&p.root.join("ro"), 0o555);
        let error = apply_all(&p).unwrap_err();
        let moved = mode_of(&p.root.join("a"));
        chmod(&p.root.join("ro"), 0o755);
        chmod(&p.upper.join("ro"), 0o755);
        chmod(&p.root.join("a"), 0o755);
        assert!(error.restored, "{error:?}");
        assert_eq!(moved, 0o2555, "a directory moved aside and back");
    }

    #[test]
    fn a_failed_move_aside_of_a_read_only_directory_is_journaled_before_its_mode_is_opened() {
        if rustix::process::geteuid().is_root() {
            return eprintln!("SKIPPED: root ignores directory permissions");
        }
        let p = project();
        put(&p.root.join("a/x"), "x");
        chmod(&p.root.join("a"), 0o2555);
        fs::create_dir_all(p.root.join("locked")).unwrap();
        chmod(&p.root.join("locked"), 0o555);
        let mut journal = Vec::new();
        let moved = move_aside(&p.root.join("a"), &p.root.join("locked/aside"), &mut journal);
        // The directory was opened up for the retry; the journal is what puts it back.
        let failed = roll_back(journal, &mut Check::new(&[], &p.homes(), &later()));
        let mode = mode_of(&p.root.join("a"));
        chmod(&p.root.join("locked"), 0o755);
        chmod(&p.root.join("a"), 0o755);
        assert!(moved.is_err());
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(mode, 0o2555);
    }

    #[test]
    fn roots_that_share_a_staging_directory_create_it_once() {
        let p = project();
        put(&p.root.join("src/old"), "o");
        fs::create_dir_all(p.root.join("out")).unwrap();
        put(&p.upper.join("src/new"), "s");
        put(&p.upper.join("out/new"), "o");
        let home = |sub: &str| Home { root: p.root.join(sub), base: p.root.clone(), dir: p.apply.clone() };
        let upper = |sub: &str| p.upper.join(sub);
        let mut changes = Vec::new();
        for sub in ["src", "out"] {
            changes.extend(collect(&p.root.join(sub), &upper(sub), &alive).unwrap().changes);
        }
        assert_eq!(apply(&changes, &[home("src"), home("out")], &later(), &alive).unwrap().count, 2);
        assert!(p.root.join("src/new").exists() && p.root.join("out/new").exists());
        assert!(!p.apply.exists());
    }

    #[test]
    fn directories_that_end_read_only_are_made_so_after_their_content() {
        if rustix::process::geteuid().is_root() {
            return eprintln!("SKIPPED: root ignores directory permissions");
        }
        let p = project();
        put(&p.root.join("dist/doc/f"), "old");
        put(&p.upper.join("dist"), "");
        fs::remove_file(p.upper.join("dist")).unwrap();
        put(&p.upper.join("dist/doc"), "now a file");
        chmod(&p.upper.join("dist"), 0o555);
        let found = collect(&p.root, &p.upper, &alive).unwrap();
        let result = apply(&found.changes, &p.homes(), &later(), &alive);
        let mode = mode_of(&p.root.join("dist"));
        chmod(&p.root.join("dist"), 0o755);
        chmod(&p.upper.join("dist"), 0o755);
        result.unwrap();
        assert_eq!(mode, 0o555);
        assert_eq!(fs::read_to_string(p.root.join("dist/doc")).unwrap(), "now a file");
    }

    #[test]
    fn a_mode_change_of_the_overlay_root_is_collected_and_applied() {
        let p = project();
        chmod(&p.upper, 0o555);
        let found = collect(&p.root, &p.upper, &alive).unwrap();
        assert_eq!(found.changes.len(), 1, "{:?}", found.changes);
        assert_eq!((&found.changes[0].path, &found.changes[0].kind), (&p.root, &Kind::Mode(0o555)));
        let result = apply(&found.changes, &p.homes(), &later(), &alive);
        let mode = mode_of(&p.root);
        chmod(&p.root, 0o755);
        chmod(&p.upper, 0o755);
        assert_eq!(result.unwrap().count, 1);
        assert_eq!(mode, 0o555);
    }

    #[test]
    fn preparing_a_big_tree_looks_at_the_clock_and_stops_early() {
        let p = project();
        for i in 0..300 {
            put(&p.upper.join(format!("d/f{i}")), "x");
        }
        let found = collect(&p.root, &p.upper, &alive).unwrap();
        let calls = AtomicUsize::new(0);
        let seen = AtomicUsize::new(usize::MAX);
        let stop_at_third = || {
            if calls.fetch_add(1, Ordering::Relaxed) == 2 {
                seen.store(count_files(&p.apply), Ordering::Relaxed);
                return Err(Stop::Cancelled);
            }
            Ok(())
        };
        let error = apply(&found.changes, &p.homes(), &later(), &stop_at_third).unwrap_err();
        assert_eq!((error.restored, error.stopped), (true, Some(Stop::Cancelled)), "{error:?}");
        assert!(seen.into_inner() < 300, "all files were prepared before the clock was looked at");
        assert_eq!(calls.into_inner(), 3, "asked again after it said stop");
        assert!(!p.root.join("d").exists() && !p.apply.exists());
    }

    #[test]
    fn copying_a_large_file_looks_at_the_clock_between_chunks() {
        let p = project();
        // Real data: the holes of a sparse file are not copied, so there would be no chunks.
        fs::write(p.upper.join("big"), vec![7u8; 24 << 20]).unwrap();
        let found = collect(&p.root, &p.upper, &alive).unwrap();
        let copied = std::sync::atomic::AtomicU64::new(u64::MAX);
        let stop = || {
            // The length is set at once; what has been written is what is allocated.
            copied.store(
                fs::metadata(p.apply.join("new-0")).map_or(0, |m| m.blocks() * 512),
                Ordering::Relaxed,
            );
            Err(Stop::CommandTimeout)
        };
        let error = apply(&found.changes, &p.homes(), &later(), &stop).unwrap_err();
        assert_eq!(error.stopped, Some(Stop::CommandTimeout), "{error:?}");
        let copied = copied.into_inner();
        assert!(copied < 24 << 20, "the whole file was copied first: {copied}");
        assert!(!p.root.join("big").exists());
    }

    fn mark(path: &Path, name: &str, value: &[u8]) -> bool {
        setxattr(path, format!("user.overlay.{name}"), value, XattrFlags::empty()).is_ok()
    }

    #[test]
    fn an_opaque_directory_is_replaced_with_its_whole_new_content() {
        let p = project();
        put(&p.root.join("old/deep/before"), "b");
        put(&p.root.join("old/keep"), "k");
        // The program removed `old` and made `old/deep` again: with a new file, an empty
        // directory and a link.
        put(&p.upper.join("old/deep/after"), "a");
        fs::create_dir_all(p.upper.join("old/empty")).unwrap();
        symlink("deep/after", p.upper.join("old/link")).unwrap();
        if !mark(&p.upper.join("old"), "opaque", b"y") {
            return eprintln!("SKIPPED: no user xattrs here");
        }
        apply_all(&p).unwrap();
        assert_eq!(fs::read_to_string(p.root.join("old/deep/after")).unwrap(), "a");
        assert!(!p.root.join("old/deep/before").exists() && !p.root.join("old/keep").exists());
        assert!(p.root.join("old/empty").is_dir());
        assert!(fs::symlink_metadata(p.root.join("old/link")).unwrap().file_type().is_symlink());
        assert!(!p.apply.exists(), "the apply directory is removed");
    }

    #[test]
    fn a_read_only_file_moves_with_its_mode_and_time_and_leaves_no_leftovers() {
        let p = project();
        put(&p.root.join("a"), "old");
        put(&p.upper.join("z"), "content");
        fs::set_permissions(p.upper.join("z"), fs::Permissions::from_mode(0o444)).unwrap();
        let mtime = fs::metadata(p.upper.join("z")).unwrap().modified().unwrap();
        // `a` is gone, `z` is new.
        fs::write(p.upper.join("a"), "").unwrap();
        if !mark(&p.upper.join("a"), "whiteout", b"y") {
            return eprintln!("SKIPPED: no user xattrs here");
        }
        apply_all(&p).unwrap();
        assert!(!p.root.join("a").exists());
        let z = fs::metadata(p.root.join("z")).unwrap();
        assert_eq!((z.mode() & 0o777, z.modified().unwrap()), (0o444, mtime));
        assert_eq!(fs::read_to_string(p.root.join("z")).unwrap(), "content");
    }

    #[test]
    fn a_failure_halfway_puts_every_original_back() {
        if rustix::process::geteuid().is_root() {
            return eprintln!("SKIPPED: root ignores directory permissions");
        }
        let p = project();
        put(&p.root.join("a/x"), "x-old");
        put(&p.root.join("ro/y"), "y-old");
        put(&p.upper.join("a/x"), "x-new");
        put(&p.upper.join("ro/y"), "y-new");
        // The same mode in the upper directory, so that only the file under it is a change.
        fs::set_permissions(p.upper.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(p.root.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        let error = apply_all(&p).unwrap_err();
        fs::set_permissions(p.root.join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(p.upper.join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(error.restored, "{error:?}");
        assert_eq!(fs::read_to_string(p.root.join("a/x")).unwrap(), "x-old");
        assert_eq!(fs::read_to_string(p.root.join("ro/y")).unwrap(), "y-old");
        assert!(!p.apply.exists());
    }

    #[test]
    fn a_failure_while_preparing_changes_nothing() {
        let p = project();
        put(&p.root.join("a"), "old");
        put(&p.upper.join("a"), "new");
        put(&p.upper.join("b"), "new");
        let found = collect(&p.root, &p.upper, &alive).unwrap();
        // Someone put an entry where the first temporary file goes: it is not touched.
        let home = p.apply.clone();
        fs::create_dir_all(&home).unwrap();
        let error = apply(&found.changes, &p.homes(), &later(), &alive).unwrap_err();
        assert!(error.message.contains("cannot create"), "{error:?}");
        assert_eq!(fs::read_to_string(p.root.join("a")).unwrap(), "old");
        assert!(home.is_dir(), "a directory that was not created by apply is not removed");
    }

    #[test]
    fn cancel_before_the_commit_changes_nothing() {
        let p = project();
        put(&p.root.join("a"), "old");
        put(&p.upper.join("a"), "new");
        let found = collect(&p.root, &p.upper, &alive).unwrap();
        let cancelled = || Err(Stop::Cancelled);
        let error = apply(&found.changes, &p.homes(), &later(), &cancelled).unwrap_err();
        assert!(error.restored && error.message.contains("cancelled"), "{error:?}");
        assert_eq!(fs::read_to_string(p.root.join("a")).unwrap(), "old");
    }

    #[test]
    fn directory_modes_and_hard_link_pairs_survive() {
        let p = project();
        // A read-only directory blocks removal of its entries, so the temp dir could not be deleted;
        // restore the modes also when an assertion fails.
        struct Unlock(Vec<PathBuf>);
        impl Drop for Unlock {
            fn drop(&mut self) {
                for dir in &self.0 {
                    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
                }
            }
        }
        let _unlock = Unlock(vec![p.upper.join("d"), p.root.join("d")]);
        put(&p.upper.join("d/one"), "same");
        fs::hard_link(p.upper.join("d/one"), p.upper.join("d/two")).unwrap();
        fs::set_permissions(p.upper.join("d"), fs::Permissions::from_mode(0o1555)).unwrap();
        apply_all(&p).unwrap();
        let (one, two) =
            (fs::metadata(p.root.join("d/one")).unwrap(), fs::metadata(p.root.join("d/two")).unwrap());
        assert_eq!(one.ino(), two.ino());
        assert_eq!(fs::metadata(p.root.join("d")).unwrap().mode() & 0o7777, 0o1555);
    }

    #[test]
    fn redirects_and_metacopy_are_rejected() {
        let p = project();
        put(&p.root.join("a/f"), "x");
        fs::create_dir_all(p.upper.join("b")).unwrap();
        put(&p.upper.join("c"), "x");
        if !mark(&p.upper.join("b"), "redirect", b"/a") {
            return eprintln!("SKIPPED: no user xattrs here");
        }
        assert!(mark(&p.upper.join("c"), "metacopy", b""), "xattrs work, but not metacopy");
        let found = collect(&p.root, &p.upper, &alive).unwrap();
        let paths: Vec<_> = found.unsupported.iter().map(|(p, _)| p.clone()).collect();
        assert!(paths.contains(&p.root.join("b")), "{paths:?}");
        assert!(paths.contains(&p.root.join("c")), "{paths:?}");
    }

    #[test]
    fn replacing_a_directory_that_holds_a_protected_file_by_a_file_is_refused() {
        let p = project();
        put(&p.root.join("vendor/lib/ader.toml"), "[allow]");
        put(&p.upper.join("vendor"), "now a file");
        let sb = Sandbox::new(
            &p.root,
            &Allow { read: vec![".".into()], write: vec![".".into()], exec: vec![], net: vec![] },
        )
        .unwrap();
        let roots = vec![sb.root().to_owned()];
        let policy = Policy::new(&sb, &roots, &[], &alive);
        let found = collect(sb.root(), &p.upper, &alive).unwrap();
        // The collection sees a file where a directory is.
        let change = &found.changes[0];
        let why = policy.refuse(change).unwrap().expect("refused");
        assert!(why.contains("protected"), "{why}");
    }

    #[test]
    fn a_change_below_a_path_the_scan_found_protected_is_refused_wherever_it_lies() {
        let p = project();
        // Nothing in the change's own ancestors says so; the scan of the whole root did.
        put(&p.root.join("area/out/review.txt"), "original");
        put(&p.upper.join("area/out/review.txt"), "changed");
        let sb = Sandbox::new(
            &p.root,
            &Allow { read: vec![".".into()], write: vec![".".into()], exec: vec![], net: vec![] },
        )
        .unwrap();
        let roots = vec![sb.root().to_owned()];
        let found = collect(sb.root(), &p.upper, &alive).unwrap();
        let change = found.changes.iter().find(|c| c.path.ends_with("review.txt")).unwrap();
        assert_eq!(Policy::new(&sb, &roots, &[], &alive).refuse(change).unwrap(), None);
        let protected = [sb.root().join("area/out")];
        let why = Policy::new(&sb, &roots, &protected, &alive).refuse(change).unwrap();
        assert_eq!(why.as_deref(), Some("protected"));
    }

    #[test]
    fn a_symbolic_link_is_not_judged_by_the_markers_of_its_target() {
        let p = project();
        // The link's target carries an overlay marker; the link itself carries none.
        let target = p.root.parent().unwrap().join("target-file");
        put(&target, "x");
        if !mark(&target, "redirect", b"/a") {
            return eprintln!("SKIPPED: no user xattrs here");
        }
        fs::create_dir_all(&p.upper).unwrap();
        symlink(&target, p.upper.join("link")).unwrap();
        let found = collect(&p.root, &p.upper, &alive).unwrap();
        assert!(found.unsupported.is_empty(), "{:?}", found.unsupported);
        assert_eq!(found.changes.len(), 1);
        assert_eq!(found.changes[0].kind, Kind::Symlink(target));
    }

    #[test]
    fn a_marker_longer_than_the_first_buffer_is_read_in_full() {
        let p = project();
        put(&p.upper.join("link"), "x");
        let long = vec![b'r'; 3000];
        if !mark(&p.upper.join("link"), "redirect", &long) {
            return eprintln!("SKIPPED: this file system holds no user.overlay attributes");
        }
        let read = xattr(&p.upper.join("link"), "redirect").unwrap();
        assert_eq!(read.as_ref().map(Vec::len), Some(long.len()));
        assert!(read == Some(long));
    }

    #[test]
    fn staged_changes_next_to_the_global_config_are_allowed_and_inside_it_refused() {
        let p = project();
        put(&p.root.join("settings/other/old"), "o");
        fs::create_dir_all(p.root.join("settings/ader")).unwrap();
        put(&p.upper.join("settings/other/out"), "built");
        put(&p.upper.join("settings/ader/ader.toml"), "x");
        let mut sb = Sandbox::new(
            &p.root,
            &Allow { read: vec![".".into()], write: vec!["settings".into()], exec: vec![], net: vec![] },
        )
        .unwrap();
        sb.protect_global_config(&p.root.join("settings/ader/ader.toml")).unwrap();
        let roots = vec![sb.root().join("settings")];
        let policy = Policy::new(&sb, &roots, &[], &alive);
        let found = collect(&roots[0], &p.upper.join("settings"), &alive).unwrap();
        let verdict = |name: &str| {
            let change = found.changes.iter().find(|c| c.path.ends_with(name)).expect(name);
            policy.refuse(change).unwrap()
        };
        assert_eq!(verdict("out"), None);
        assert_eq!(verdict("ader.toml").as_deref(), Some("protected"));
    }

    #[test]
    fn only_a_missing_attribute_or_missing_support_means_no_marker() {
        for absent in [Errno::NODATA, Errno::NOTSUP] {
            assert!(marker_is_absent(absent), "{absent:?}");
        }
        for broken in [Errno::IO, Errno::ACCESS, Errno::NOENT, Errno::STALE, Errno::NOMEM] {
            assert!(!marker_is_absent(broken), "{broken:?}");
        }
        let p = project();
        put(&p.upper.join("plain"), "x");
        assert_eq!(xattr(&p.upper.join("plain"), "opaque").unwrap(), None);
    }

    #[test]
    fn a_marker_that_cannot_be_read_stops_the_collection() {
        if rustix::process::geteuid().is_root() {
            return eprintln!("SKIPPED: root can read every attribute");
        }
        let p = project();
        put(&p.upper.join("unreadable"), "x");
        chmod(&p.upper.join("unreadable"), 0o000);
        let result = collect(&p.root, &p.upper, &alive);
        chmod(&p.upper.join("unreadable"), 0o644);
        assert!(matches!(result, Err(CollectError::Io(_))), "{result:?}");
    }

    #[test]
    fn enumerating_a_wide_directory_looks_at_the_clock_before_the_scan_is_over() {
        let p = project();
        for i in 0..200 {
            put(&p.upper.join(format!("f{i:03}")), "x");
        }
        let cancelled = || Err(Stop::Cancelled);
        let ticker = Ticker::new(&cancelled);
        let mut out = Collected::default();
        let result = walk(&p.root, &p.upper, Path::new(""), false, &mut out, &ticker);
        assert!(matches!(result, Err(CollectError::Stop(Stop::Cancelled))), "{result:?}");
        assert!(out.changes.is_empty(), "{} entries were handled after the whole scan", out.changes.len());

        let copy = p.root.join("copy");
        let result = prepare_tree(&p.upper, &copy, &mut HashMap::new(), true, &ticker, &mut |_, _| Ok(()));
        assert!(matches!(result, Err(PrepareError::Stop(Stop::Cancelled))));
        assert_eq!(count_files(&copy), 0, "files were copied after the whole scan");
    }

    #[test]
    fn a_sparse_file_stays_sparse_with_its_length_and_content() {
        let p = project();
        let logical: u64 = 64 << 20;
        let mut file = fs::File::create(p.upper.join("image")).unwrap();
        file.set_len(logical).unwrap();
        for (offset, byte) in [(0u64, 1u8), (logical / 2, 2), (logical - 4096, 3)] {
            file.seek(io::SeekFrom::Start(offset)).unwrap();
            file.write_all(&vec![byte; 4096]).unwrap();
        }
        drop(file);
        let source = fs::metadata(p.upper.join("image")).unwrap();
        if source.blocks() * 512 > logical / 4 {
            return eprintln!("SKIPPED: this file system does not keep holes");
        }
        apply_all(&p).unwrap();
        let copy = fs::metadata(p.root.join("image")).unwrap();
        assert_eq!(copy.len(), logical);
        assert!(copy.blocks() * 512 <= logical / 4, "{} bytes are allocated", copy.blocks() * 512);
        let (a, b) = (fs::read(p.upper.join("image")).unwrap(), fs::read(p.root.join("image")).unwrap());
        assert!(a == b, "the content differs");
    }

    #[test]
    fn a_file_without_data_is_applied_with_its_length() {
        let p = project();
        fs::File::create(p.upper.join("hole")).unwrap().set_len(8 << 20).unwrap();
        fs::File::create(p.upper.join("empty")).unwrap();
        apply_all(&p).unwrap();
        assert_eq!(fs::metadata(p.root.join("hole")).unwrap().len(), 8 << 20);
        assert_eq!(fs::metadata(p.root.join("empty")).unwrap().len(), 0);
    }

    #[test]
    fn a_commit_whose_cleanup_fails_is_reported_with_the_directory_that_is_left() {
        let p = project();
        put(&p.root.join("a"), "old");
        put(&p.upper.join("a"), "new");
        FAIL_REMOVE.with(|f| f.set(true));
        let result = apply_all(&p);
        FAIL_REMOVE.with(|f| f.set(false));
        let applied = result.unwrap();
        assert_eq!(applied.count, 1);
        // Committed, not rolled back, and the leftover is named with the reason.
        assert_eq!(fs::read_to_string(p.root.join("a")).unwrap(), "new");
        let [(dir, why)] = &applied.retained[..] else { panic!("{:?}", applied.retained) };
        assert_eq!(dir, &p.apply);
        assert!(why.contains("old-0") && why.contains("injected removal failure"), "{why}");
        assert_eq!(fs::read_to_string(p.apply.join("old-0")).unwrap(), "old", "the original is still there");
    }

    #[test]
    fn a_clean_commit_leaves_nothing_behind_and_reports_nothing() {
        let p = project();
        put(&p.root.join("a"), "old");
        put(&p.upper.join("a"), "new");
        let applied = apply_all(&p).unwrap();
        assert!(applied.retained.is_empty(), "{:?}", applied.retained);
        assert!(!p.apply.exists());
    }
}
