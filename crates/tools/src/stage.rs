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

mod commit;
mod conflict;
pub use conflict::{untouched, Before, Listed};

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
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

use crate::gitconfig::{self, covers, first_below, GitPaths};
use crate::leftovers::remove_tree;
use crate::paths::Sandbox;
use commit::Commit;
use conflict::{which, Check, Dir, Place, Theirs};

/// Mode bits that survive: permissions and sticky, never set-id.
const KEEP_MODE: u32 = 0o1777;
/// Every mode bit, for what somebody else did and what is put back after a failure: set-id and sticky bits included.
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

impl Change {
    /// The directory it is made in: for a new mode the directory itself.
    fn dir(&self) -> &Path {
        match self.kind {
            Kind::Mode(_) => &self.path,
            _ => self.path.parent().unwrap_or(&self.path),
        }
    }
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

    /// For the commit, which nothing stops.
    fn never() -> Self {
        Self::new(&|| Ok(()))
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
/// compared too: its upper directory starts with the mode of the live one.
pub fn collect(
    dest: &Path,
    upper: &Path,
    before: &Before,
    alive: &dyn Fn() -> Result<(), Stop>,
) -> Result<Collected, CollectError> {
    let mut out = Collected::default();
    let ticker = Ticker::new(alive);
    let top = fs::symlink_metadata(upper)?;
    let live = fs::symlink_metadata(dest).ok().filter(fs::Metadata::is_dir);
    if let Some(mode) = live.and_then(|live| new_mode(dest, &live, &top, before)) {
        out.changes.push(Change {
            path: dest.to_owned(),
            upper: upper.to_owned(),
            kind: Kind::Mode(mode),
            replaces: false,
            inside: false,
        });
    }
    walk(dest, upper, Path::new(""), false, before, &mut out, &ticker)?;
    out.changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// The mode that the program gave the directory `dir` of the project. If it left the one from the start, a
/// difference to the `live` one is somebody else's.
fn new_mode(dir: &Path, live: &fs::Metadata, upper: &fs::Metadata, before: &Before) -> Option<u32> {
    let mode = upper.mode() & KEEP_MODE;
    let kept = before.listed.mode(dir).is_some_and(|before| before & KEEP_MODE == mode);
    (live.mode() & KEEP_MODE != mode && !kept).then_some(mode)
}

fn walk(
    dest: &Path,
    upper: &Path,
    rel: &Path,
    inside: bool,
    before: &Before,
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
            } else if let Some(mode) = live.and_then(|live| new_mode(&path, &live, &meta, before)) {
                out.changes.push(change(Kind::Mode(mode), false));
            }
            walk(dest, upper, &rel, inside || new || replaces, before, out, ticker)?;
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
    protected: &'a BTreeSet<PathBuf>,
    /// The same for the directories that only keep their place, see [`GitPaths::crossed`].
    crossed: &'a BTreeSet<PathBuf>,
    git: RefCell<HashMap<PathBuf, Rc<GitPaths>>>,
    alive: &'a dyn Fn() -> Result<(), Stop>,
    steps: Cell<usize>,
}

impl<'a> Policy<'a> {
    pub fn new(
        sb: &'a Sandbox,
        write_roots: &'a [PathBuf],
        protected: &'a BTreeSet<PathBuf>,
        crossed: &'a BTreeSet<PathBuf>,
        alive: &'a dyn Fn() -> Result<(), Stop>,
    ) -> Self {
        let git = RefCell::new(HashMap::new());
        Self { sb, write_roots, protected, crossed, git, alive, steps: Cell::new(0) }
    }

    /// What the settings of the project's repository, and of each one between it and `path`, protect.
    fn git_paths(&self, path: &Path) -> Rc<GitPaths> {
        let root = self.sb.root();
        // A write root can lie elsewhere.
        let dir = path.parent().filter(|dir| dir.starts_with(root)).unwrap_or(root);
        if let Some(known) = self.git.borrow().get(dir) {
            return known.clone();
        }
        let found = if dir == root {
            Rc::new(gitconfig::collect_for(self.sb, path, &|name| std::env::var_os(name)))
        } else {
            let (mut found, own) = (self.git_paths(dir), gitconfig::repository(self.sb, dir));
            if own != GitPaths::default() {
                Rc::make_mut(&mut found).extend(own);
            }
            found
        };
        self.git.borrow_mut().insert(dir.to_owned(), found.clone());
        found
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
            || covers(self.protected, path)
            || self.crossed.contains(path)
            || first_below(self.crossed, path).is_some()
        {
            return Ok(Some("protected".into()));
        }
        let git = self.git_paths(path);
        if git.touches(path) {
            return Ok(Some(git.incomplete.clone().unwrap_or_else(|| "protected".into())));
        }
        if change.inside {
            return Ok(None);
        }
        // Whatever the change removes of an existing directory goes with it: removal, a new
        // opaque directory, a file or link in its place. And the next search would not find what
        // is in one that its owner may no longer list or enter. Everything in it must be unprotected.
        let live = fs::symlink_metadata(path).ok().filter(fs::Metadata::is_dir);
        let verb = live.and_then(|live| match change.kind {
            Kind::Whiteout | Kind::File | Kind::Symlink(_) => Some("remove"),
            Kind::Dir => change.replaces.then_some("remove"),
            Kind::Mode(mode) => (live.mode() & !mode & 0o500 != 0).then_some("hide"),
        });
        if let Some(verb) = verb {
            let inner = match first_below(self.protected, path) {
                Some(inner) => Some(inner.to_owned()),
                None => self.protected_inside(path)?,
            };
            if let Some(inner) = inner {
                return Ok(Some(format!("it would {verb} the protected {}", self.sb.display(&inner))));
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
    pub theirs: Vec<Theirs>,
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

impl From<PrepareError> for io::Error {
    fn from(e: PrepareError) -> Self {
        match e {
            PrepareError::Io(e) | PrepareError::Sync(_, e) => e,
            PrepareError::Stop(stop) => Self::other(stop.to_string()),
        }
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

/// Builds a copy of the directory tree `from` at the new directory `to`. Its owner has all
/// rights on the top directory, because a directory can only be moved to another parent if it
/// is writable; the caller sets the final mode after the move. `links` makes a pair of files
/// that were linked in the program's tree a pair here.
fn prepare_tree(
    from: &Path,
    to: &Path,
    links: &mut HashMap<(u64, u64), PathBuf>,
    top: bool,
    ticker: &Ticker<'_>,
    ready: &mut dyn FnMut(File) -> Result<(), PrepareError>,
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
    let mode = fs::symlink_metadata(from)?.mode() & KEEP_MODE | if top { 0o700 } else { 0 };
    Ok(fs::set_permissions(to, fs::Permissions::from_mode(mode))?)
}

fn prepare_linked(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    links: &mut HashMap<(u64, u64), PathBuf>,
    ticker: &Ticker<'_>,
    ready: &mut dyn FnMut(File) -> Result<(), PrepareError>,
) -> Result<(), PrepareError> {
    if meta.nlink() > 1 {
        let id = (meta.dev(), meta.ino());
        if let Some(first) = links.get(&id) {
            if fs::hard_link(first, to).is_ok() {
                return Ok(());
            }
        }
        ready(prepare_file(from, to, ticker)?)?;
        links.entry(id).or_insert_with(|| to.to_owned());
        return Ok(());
    }
    ready(prepare_file(from, to, ticker)?)
}

fn depth(path: &Path) -> usize {
    path.components().count()
}

/// Says in the error where it happened.
fn at<T>(path: &Path, done: io::Result<T>) -> io::Result<T> {
    done.map_err(|e| io::Error::other(format!("{}: {e}", path.display())))
}

/// What [`apply`] did.
#[derive(Debug)]
pub struct Applied {
    /// How many changes were applied.
    pub count: usize,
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
///
/// `last` runs once everything is in place and can still be put back. An error of it does that.
pub fn apply_and(
    changes: &[Change],
    homes: &[Home],
    before: &Before,
    alive: &(dyn Fn() -> Result<(), Stop> + Sync),
    last: &mut dyn FnMut() -> io::Result<()>,
) -> Result<Applied, ApplyError> {
    apply_with(changes, homes, before, alive, &File::sync_all, last)
}

#[cfg(test)]
fn apply(
    changes: &[Change],
    homes: &[Home],
    before: &Before,
    alive: &(dyn Fn() -> Result<(), Stop> + Sync),
) -> Result<Applied, ApplyError> {
    apply_and(changes, homes, before, alive, &mut || Ok(()))
}

#[cfg(test)]
fn apply_with_sync(
    changes: &[Change],
    homes: &[Home],
    before: &Before,
    alive: &(dyn Fn() -> Result<(), Stop> + Sync),
    sync: &(dyn Fn(&File) -> io::Result<()> + Sync),
) -> Result<Applied, ApplyError> {
    apply_with(changes, homes, before, alive, sync, &mut || Ok(()))
}

fn apply_with(
    changes: &[Change],
    homes: &[Home],
    before: &Before,
    alive: &(dyn Fn() -> Result<(), Stop> + Sync),
    sync: &(dyn Fn(&File) -> io::Result<()> + Sync),
    last: &mut dyn FnMut() -> io::Result<()>,
) -> Result<Applied, ApplyError> {
    let mut check = Check::new(before);
    let taken =
        |theirs| ApplyError { theirs, ..ApplyError::clean("somebody else changed the project".into()) };
    let homes = homes.iter().filter(|home| changes.iter().any(|c| c.path.starts_with(&home.root)));
    for home in homes.clone() {
        // In another place there may not even be room for the new content.
        if let Ok(Some(found)) = check.way(&home.root) {
            return Err(taken(vec![found]));
        }
    }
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
    let mut modes: Vec<(&Path, Dir, u32, u32)> = Vec::new();
    let mut theirs = Vec::new();
    let prepare = (|| -> Result<(), PrepareError> {
        if let Some(change) = changes.iter().find(|c| home_of(&c.path).is_none()) {
            return Err(io::Error::other(format!("no staging home for {}", change.path.display())).into());
        }
        let mut files = Vec::new();
        for (i, change) in changes.iter().enumerate().filter(|(_, c)| !c.inside) {
            ticker.tick()?;
            let temp = home_of(&change.path).expect("checked above").join(format!("new-{i}"));
            let mut ready = |file| {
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
        for first in links.values() {
            check.know(first)?;
        }
        let mut way = PathBuf::new();
        for change in changes.iter().filter(|c| !c.inside) {
            ticker.tick()?;
            let dir = change.dir();
            if way != dir {
                if let Some(found) = check.way(dir)? {
                    theirs.push(found);
                    continue;
                }
                way = dir.to_owned();
            }
            let path = &change.path;
            match (check.look(change, path, Some(&ticker))?, &change.kind) {
                (Place::Taken(found), _) => theirs.push(found),
                (Place::There(live), Kind::Mode(mode)) => {
                    modes.push((path, which(path, &live), live.mode() & ALL_MODE, *mode));
                }
                _ => {}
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
        return Err(taken(theirs));
    }

    // Phase 2: commit, with a journal. Directory modes come around the content: a directory
    // that ends up read-only is made so after what is inside it is in place (deepest first), one
    // that gets more permissive before.
    modes.sort_by_key(|(path, ..)| (std::cmp::Reverse(depth(path)), *path));
    let (late, mut early): (Vec<_>, Vec<_>) = modes.into_iter().partition(|(.., mode)| mode & 0o700 != 0o700);
    early.reverse();
    let mut closed: Vec<(&Path, fs::Metadata, u32)> = Vec::new();
    let mut count = 0;
    let mut commit = Commit::new(check);
    let done = (|| -> io::Result<()> {
        for &(path, dir, from, to) in &early {
            at(path, commit.chmod(path, dir, from, to))?;
            count += 1;
        }
        for (i, change) in changes.iter().enumerate().filter(|(_, c)| !c.inside) {
            if matches!(change.kind, Kind::Mode(_)) {
                continue;
            }
            let home = home_of(&change.path).expect("checked before the preparation");
            let new = prepared.remove(&i);
            if new.is_none() && change.kind != Kind::Whiteout {
                return Err(io::Error::other("content was not prepared"));
            }
            let (aside, trash) = (home.join(format!("old-{i}")), home.join(format!("trash-{i}")));
            let placed = at(&change.path, commit.replace(change, new, aside, trash))?;
            if let (Kind::Dir, Some(placed)) = (&change.kind, placed) {
                let mode = fs::symlink_metadata(&change.upper)?.mode() & KEEP_MODE;
                if mode & 0o700 != 0o700 {
                    closed.push((&change.path, placed, mode));
                }
            }
            count += 1;
        }
        for &(path, dir, from, to) in &late {
            at(path, commit.chmod(path, dir, from, to))?;
            count += 1;
        }
        last()
    })();
    match done {
        Ok(()) => {
            // The commit is done and stays so, whatever comes now.
            for (path, placed, mode) in closed {
                if fs::symlink_metadata(path).is_ok_and(|live| untouched(&placed, &live)) {
                    // If this fails, only the owner can do more there than the program wanted.
                    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
                }
            }
            let retained =
                stagings.iter().filter_map(|s| s.remove().map(|why| (s.real.clone(), why))).collect();
            Ok(Applied { count, retained })
        }
        Err(e) => {
            let failed = commit.roll_back();
            let theirs = commit.theirs;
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

/// Short list of paths for a message, relative to the project.
pub fn list(sb: &Sandbox, items: &[(PathBuf, String)]) -> String {
    list_first(sb, items, items.len())
}

/// The same for the first of `count` paths.
pub fn list_first(sb: &Sandbox, items: &[(PathBuf, String)], count: usize) -> String {
    let shown = |(path, why): &(PathBuf, String)| format!("`{}` ({why})", short(sb, path));
    let mut text: Vec<String> = items.iter().take(10).map(shown).collect();
    if count > text.len() {
        text.push(format!("and {} more", count - text.len()));
    }
    text.join(", ")
}

/// `path` for a message, relative to the project and on one line.
pub fn short(sb: &Sandbox, path: &Path) -> String {
    without_middle(&sb.display(path).escape_debug().to_string())
}

/// A program can make a path of any length. For a message the beginning and the end of a long one are enough.
pub fn without_middle(path: &str) -> String {
    let count = path.chars().count();
    if count <= 300 {
        return path.to_owned();
    }
    let first: String = path.chars().take(200).collect();
    first + "…" + &path.chars().skip(count - 50).collect::<String>()
}

#[cfg(test)]
mod tests {
    mod concurrent;
    mod staged_sync;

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
        Before { started: (i64::MAX, 0), listed: Listed::default() }
    }

    fn collect(
        dest: &Path,
        upper: &Path,
        alive: &dyn Fn() -> Result<(), Stop>,
    ) -> Result<Collected, CollectError> {
        super::collect(dest, upper, &later(), alive)
    }

    fn put(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn removal(path: PathBuf) -> Change {
        Change { path, upper: PathBuf::new(), kind: Kind::Whiteout, replaces: false, inside: false }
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
        let before = later();
        let mut commit = Commit::new(Check::new(&before));
        let live = fs::symlink_metadata(p.root.join("a")).unwrap();
        let moved = commit.move_aside(&p.root.join("a"), p.root.join("locked/aside"), &live);
        // The directory was opened up for the retry; the journal is what puts it back.
        let failed = commit.roll_back();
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
        assert!(error.restored && error.theirs.is_empty(), "{error:?}");
        let place = format!("{}: Permission denied", p.root.join("ro/y").display());
        assert!(error.message.starts_with(&place), "{error:?}");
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
        // Nothing has to be prepared for a removal.
        for changes in [found.changes, vec![removal(p.root.join("a"))]] {
            let cancelled = || Err(Stop::Cancelled);
            let error = apply(&changes, &p.homes(), &later(), &cancelled).unwrap_err();
            assert!(error.restored && error.message.contains("cancelled"), "{error:?}");
            assert_eq!(fs::read_to_string(p.root.join("a")).unwrap(), "old");
        }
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
            &Allow {
                read: vec![".".into()],
                write: vec![".".into()],
                exec: vec![],
                net: vec![],
                env_files: false,
            },
        )
        .unwrap();
        let roots = vec![sb.root().to_owned()];
        let none = BTreeSet::new();
        let policy = Policy::new(&sb, &roots, &none, &none, &alive);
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
            &Allow {
                read: vec![".".into()],
                write: vec![".".into()],
                exec: vec![],
                net: vec![],
                env_files: false,
            },
        )
        .unwrap();
        let roots = vec![sb.root().to_owned()];
        let found = collect(sb.root(), &p.upper, &alive).unwrap();
        let change = found.changes.iter().find(|c| c.path.ends_with("review.txt")).unwrap();
        let none = BTreeSet::new();
        assert_eq!(Policy::new(&sb, &roots, &none, &none, &alive).refuse(change).unwrap(), None);
        let protected = [sb.root().join("area/out")].into();
        let policy = Policy::new(&sb, &roots, &protected, &none, &alive);
        assert_eq!(policy.refuse(change).unwrap().as_deref(), Some("protected"));
        let why = policy.refuse(&removal(sb.root().join("area"))).unwrap();
        assert_eq!(why.as_deref(), Some("it would remove the protected area/out"));
    }

    /// The scan before the call finds them, too, but it can have stopped early, and somebody can have
    /// made a repository since.
    #[test]
    fn the_settings_of_each_repository_above_a_change_are_read_again() {
        let p = project();
        let elsewhere = p.root.parent().unwrap().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        symlink(&elsewhere, p.root.join("out")).unwrap();
        let include = elsewhere.join("settings").display().to_string();
        let settings = format!("[core]\nhooksPath = area/hooks\n[include]\npath = {include}\n");
        put(&p.root.join(".git/config"), &settings);
        put(&p.root.join("area/sub/.git/config"), "[core]\nhooksPath = tools/hooks\n");
        let write = vec![".".into(), "out".into()];
        let allow = Allow { read: vec![".".into()], write, exec: vec![], net: vec![], env_files: false };
        let sb = Sandbox::new(&p.root, &allow).unwrap();
        let none = BTreeSet::new();
        let policy = Policy::new(&sb, sb.write_roots(), &none, &none, &alive);
        for (path, protected) in [
            (p.root.join("area/hooks/pre-commit"), true),
            (p.root.join("area/free"), false),
            (p.root.join("area/sub/tools/hooks/pre-commit"), true),
            (p.root.join("area/sub/tools/free"), false),
            (elsewhere.join("settings"), true),
            (elsewhere.join("free"), false),
        ] {
            let why = policy.refuse(&removal(path.clone())).unwrap();
            assert_eq!(why.as_deref(), protected.then_some("protected"), "{}", path.display());
        }
    }

    /// Before the next call nobody would find it.
    #[test]
    fn a_directory_with_something_protected_in_it_stays_open_to_its_owner() {
        let p = project();
        put(&p.root.join("libs/theirs/.git"), "gitdir: ../../.git/modules/theirs\n");
        for dir in ["build", "other"] {
            fs::create_dir(p.root.join(dir)).unwrap();
        }
        // Nobody gets into this one as it is.
        let shut = p.root.join("shut");
        put(&shut.join("x"), "");
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o400)).unwrap();
        let allow = Allow {
            read: vec![".".into()],
            write: vec![".".into()],
            exec: vec![],
            net: vec![],
            env_files: false,
        };
        let sb = Sandbox::new(&p.root, &allow).unwrap();
        // The walk before the call can have stopped too early to know the submodule. The hooks are not there yet.
        let (protected, none) = ([p.root.join("build/hooks")].into(), BTreeSet::new());
        let policy = Policy::new(&sb, sb.write_roots(), &protected, &none, &alive);
        for (path, mode, hidden) in [
            ("libs", 0o000, Some("libs/theirs/.git")),
            ("libs", 0o600, Some("libs/theirs/.git")),
            ("libs", 0o300, Some("libs/theirs/.git")),
            ("libs", 0o500, None),
            ("libs", 0o2775, None),
            ("build", 0o600, Some("build/hooks")),
            ("other", 0o600, None),
            ("shut", 0o600, None),
        ] {
            let change = Change { kind: Kind::Mode(mode), ..removal(p.root.join(path)) };
            let expected = hidden.map(|inner| format!("it would hide the protected {inner}"));
            assert_eq!(policy.refuse(&change).unwrap(), expected, "{path} {mode:o}");
        }
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Nobody sees whether there is a repository in it. The program can have opened it in its own view.
    #[test]
    fn a_change_in_a_directory_that_is_closed_to_its_owner_is_refused_with_the_reason() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let p = project();
        put(&p.root.join("closed/x"), "");
        let allow = Allow {
            read: vec![".".into()],
            write: vec![".".into()],
            exec: vec![],
            net: vec![],
            env_files: false,
        };
        let sb = Sandbox::new(&p.root, &allow).unwrap();
        let none = BTreeSet::new();
        let policy = Policy::new(&sb, sb.write_roots(), &none, &none, &alive);
        fs::set_permissions(p.root.join("closed"), fs::Permissions::from_mode(0o600)).unwrap();
        let why = policy.refuse(&removal(p.root.join("closed/x"))).unwrap();
        fs::set_permissions(p.root.join("closed"), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(why.as_ref().is_some_and(|why| why.starts_with("closed is closed to its owner")), "{why:?}");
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
            &Allow {
                read: vec![".".into()],
                write: vec!["settings".into()],
                exec: vec![],
                net: vec![],
                env_files: false,
            },
        )
        .unwrap();
        sb.protect_global_config(&p.root.join("settings/ader/ader.toml")).unwrap();
        let roots = vec![sb.root().join("settings")];
        let none = BTreeSet::new();
        let policy = Policy::new(&sb, &roots, &none, &none, &alive);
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
        let result = walk(&p.root, &p.upper, Path::new(""), false, &later(), &mut out, &ticker);
        assert!(matches!(result, Err(CollectError::Stop(Stop::Cancelled))), "{result:?}");
        assert!(out.changes.is_empty(), "{} entries were handled after the whole scan", out.changes.len());

        let copy = p.root.join("copy");
        let result = prepare_tree(&p.upper, &copy, &mut HashMap::new(), true, &ticker, &mut |_| Ok(()));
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
