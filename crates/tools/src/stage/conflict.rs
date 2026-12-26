//! Somebody else can change the project while a program runs. The overlay keeps what the program writes
//! until the commit, so an entry that is newer than the start of the program is not the program's work.
use std::collections::HashMap;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use ader_hooks::open_regular;
use rustix::fs::{futimens, OFlags, Timespec, Timestamps, UTIME_NOW};

use super::ignored::Ignored;
use super::{xattr, Change, Home, Kind};

pub(super) type Time = (i64, i64);
/// Device and inode.
pub type Id = (u64, u64);

fn ctime(meta: &Metadata) -> Time {
    (meta.ctime(), meta.ctime_nsec())
}

pub(super) fn mtime(meta: &Metadata) -> Time {
    (meta.mtime(), meta.mtime_nsec())
}

pub fn id(meta: &Metadata) -> Id {
    (meta.dev(), meta.ino())
}

/// The project at the start of the program.
#[derive(Debug)]
pub struct Before {
    pub started: Time,
    /// The directories in the write roots.
    pub dirs: HashMap<PathBuf, Id>,
    /// Whether these are all. The scan gives up in a very large project.
    pub complete: bool,
}

impl Before {
    /// Asks the file system for the time, as its clock can differ from this machine's. A project without
    /// logs may have no `.ader`.
    pub fn now(root: &Path, job: &Path, dirs: HashMap<PathBuf, Id>, complete: bool) -> io::Result<Self> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
            .open(root.join(".ader"));
        let stamp = dir.and_then(|file| {
            let now = Timespec { tv_sec: 0, tv_nsec: UTIME_NOW };
            futimens(&file, &Timestamps { last_access: now, last_modification: now })?;
            file.metadata()
        });
        Ok(Self { started: ctime(&stamp.or_else(|_| fs::symlink_metadata(job))?), dirs, complete })
    }
}

/// An entry the commit has put into the project, to know it again.
#[derive(Debug, Clone, Copy)]
pub(super) struct Placed {
    id: Id,
    ctime: Time,
    mtime: Time,
}

/// What became of the place a change goes to.
#[derive(Debug, PartialEq)]
pub(super) enum Place {
    Free,
    /// Somebody else removed this directory, and the program made nothing but build output. A compiler clears
    /// away what it no longer needs, and what is new in there is of no use without the rest.
    Gone(PathBuf),
    /// Somebody else has been there: the path, and in a word what they did.
    Taken(PathBuf, String),
}

/// Compares the places the changes go to with [`Before`].
pub(super) struct Check<'a> {
    pub changes: &'a [Change],
    pub homes: &'a [Home],
    pub before: &'a Before,
    /// The way to this directory has been checked.
    dir: PathBuf,
    /// A rename gives a file a new time under all its names. This is the last one the commit caused.
    renamed: HashMap<Id, Time>,
    pub ignored: Ignored,
    /// Whether Git ignores all that the program changed.
    only_output: Option<bool>,
}

impl<'a> Check<'a> {
    pub fn new(changes: &'a [Change], homes: &'a [Home], before: &'a Before) -> Self {
        let (dir, renamed, ignored) = Default::default();
        Self { changes, homes, before, dir, renamed, ignored, only_output: None }
    }

    fn home(&self, path: &Path) -> &'a Home {
        let mut homes = self.homes.iter();
        homes.find(|home| path.starts_with(&home.root)).expect("checked before the preparation")
    }

    pub fn is_ignored(&mut self, dir: &Path) -> bool {
        self.ignored.contains(&self.home(dir).base, dir)
    }

    /// Whether the program has probably made it out of something else.
    pub fn is_built(&mut self, change: &Change) -> bool {
        match change.kind {
            Kind::Dir => self.is_ignored(&change.path),
            _ => self.ignored.file(&self.home(&change.path).base, &change.path),
        }
    }

    /// Whether somebody else has been where `change` goes. `live` is what is there now.
    pub fn look(&mut self, change: &Change, live: Option<&Metadata>) -> Place {
        let mode = matches!(change.kind, Kind::Mode(_));
        let dir = if mode { &change.path } else { change.path.parent().unwrap_or(&change.path) };
        if self.dir != dir {
            match self.way(dir) {
                Place::Free => self.dir = dir.to_owned(),
                other => return other,
            }
        }
        if mode {
            return Place::Free;
        }
        let Some(live) = live else {
            // The overlay marks a directory it did not get from the program. It has only the changes in it, not
            // the rest. (Files keep that mark when they are moved.)
            let part = change.kind == Kind::Dir && xattr(&change.upper, "origin").is_ok_and(|v| v.is_some());
            return if part { self.removed(&change.path) } else { Place::Free };
        };
        let newer = self.newer(live, self.before.started);
        if !newer && !live.is_dir() {
            return Place::Free;
        }
        // Before the look inside: an ignored directory can hold a hundred thousand files.
        if self.is_ignored(if live.is_dir() { &change.path } else { dir }) {
            return Place::Free;
        }
        let inside = live.is_dir().then(|| self.newer_inside(&change.path, self.before.started)).flatten();
        let Some(path) = inside.or(newer.then(|| change.path.clone())) else { return Place::Free };
        let same = match &change.kind {
            Kind::File if live.is_file() => equal(change, live.len()).unwrap_or(false),
            // As text: a path is equal to the one with a slash at its end, which only leads to a directory.
            Kind::Symlink(to) if live.is_symlink() => {
                fs::read_link(&change.path).is_ok_and(|live| live.as_os_str() == to.as_os_str())
            }
            _ => false,
        };
        if same {
            Place::Free
        } else {
            Place::Taken(path, "changed".into())
        }
    }

    fn removed(&mut self, dir: &Path) -> Place {
        // Otherwise it could be the new place of a file that is about to be removed from the old one.
        let changes = self.changes;
        let only_output = self
            .only_output
            .unwrap_or_else(|| changes.iter().filter(|c| !c.inside).all(|change| self.is_built(change)));
        self.only_output = Some(only_output);
        if only_output && self.is_ignored(dir) {
            Place::Gone(dir.to_owned())
        } else {
            Place::Taken(dir.to_owned(), "removed".into())
        }
    }

    /// The first directory on the way to `dir` that is not the one from the start. If somebody moved another
    /// one there, the files in it are as old as before.
    fn way(&mut self, dir: &Path) -> Place {
        let root = &self.home(dir).root;
        let mut found = Place::Free;
        for at in dir.ancestors().take_while(|at| at.starts_with(root)) {
            let what = match fs::symlink_metadata(at) {
                // Another number alone proves nothing: some network file systems give out new ones.
                Ok(live) if self.newer(&live, self.before.started) => match self.before.dirs.get(at) {
                    Some(before) if *before != id(&live) => "replaced",
                    None if self.before.complete => "new",
                    _ => continue,
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    found = self.removed(at);
                    continue;
                }
                _ => continue,
            };
            if !self.is_ignored(at) {
                found = Place::Taken(at.to_owned(), what.into());
            }
        }
        found
    }

    fn newer(&self, live: &Metadata, since: Time) -> bool {
        ctime(live) > since && self.renamed.get(&id(live)) != Some(&ctime(live))
    }

    /// Something in `dir` that is newer than `since`, a file rather than the directory it is in. Links are
    /// not followed. What cannot be read counts as newer.
    fn newer_inside(&self, dir: &Path, since: Time) -> Option<PathBuf> {
        let (mut pending, mut found) = (vec![dir.to_owned()], None);
        while let Some(dir) = pending.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { return Some(dir) };
            for entry in entries {
                let Some((path, meta)) = entry.ok().and_then(|e| Some((e.path(), e.metadata().ok()?))) else {
                    return Some(dir);
                };
                match (self.newer(&meta, since), meta.is_dir()) {
                    (true, false) => return Some(path),
                    (false, false) => {}
                    (newer, true) => {
                        if newer {
                            found.get_or_insert_with(|| path.clone());
                        }
                        pending.push(path);
                    }
                }
            }
        }
        found
    }

    /// To be told of every rename the commit makes, with the new path.
    pub fn renamed(&mut self, path: &Path) -> Option<Placed> {
        let meta = fs::symlink_metadata(path).ok()?;
        let placed = Placed { id: id(&meta), ctime: ctime(&meta), mtime: mtime(&meta) };
        if meta.nlink() > 1 && !meta.is_dir() {
            self.renamed.insert(placed.id, placed.ctime);
        }
        Some(placed)
    }

    /// Whether what the commit put at `path` is as it was then.
    pub fn untouched(&self, path: &Path, placed: Option<Placed>) -> bool {
        let (Some(placed), Ok(live)) = (placed, fs::symlink_metadata(path)) else { return false };
        // The commit sets the mode of a directory later, which gives it a new time.
        let newer = if live.is_dir() {
            self.newer_inside(path, placed.ctime).is_some()
        } else {
            self.newer(&live, placed.ctime)
        };
        (id(&live), mtime(&live)) == (placed.id, placed.mtime) && !newer
    }
}

// Compare only a suspected conflict, in bounded space even for build output.
fn equal(change: &Change, len: u64) -> io::Result<bool> {
    let mut source = open_regular(OpenOptions::new().read(true), &change.upper)?;
    if source.metadata()?.len() != len {
        return Ok(false);
    }
    let mut live = open_regular(OpenOptions::new().read(true), &change.path)?;
    let (mut a, mut b) = ([0; 8192], [0; 8192]);
    loop {
        let n = source.read(&mut a)?;
        if n == 0 {
            return Ok(live.read(&mut b[..1])? == 0);
        }
        live.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}
