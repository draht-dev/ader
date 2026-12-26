//! Somebody else can change the project while a program runs. What the program writes waits in the overlay until the
//! commit. So what is not as it was at the start is somebody else's work, and it stays.
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::fs::{self, DirEntry, Metadata, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use ader_hooks::open_regular;
use rustix::fs::{futimens, renameat_with, OFlags, RenameFlags, Timespec, Timestamps, CWD, UTIME_NOW};
use rustix::io::Errno;

use super::{Change, Home, Kind};

type Time = (i64, i64);
/// Device and inode.
pub(super) type Id = (u64, u64);
/// Where somebody else was at work, and in a word what they did.
pub(super) type Theirs = (PathBuf, String);

fn ctime(meta: &Metadata) -> Time {
    (meta.ctime(), meta.ctime_nsec())
}

pub(super) fn id(meta: &Metadata) -> Id {
    (meta.dev(), meta.ino())
}

/// What a write changes, but a rename does not.
fn written(meta: &Metadata) -> (Id, Time, u64) {
    (id(meta), (meta.mtime(), meta.mtime_nsec()), meta.len())
}

pub(super) fn is_gone(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

/// What the scan before the program found in the write roots, as far as it got.
#[derive(Debug, Default)]
pub struct Listed {
    /// The directories of which every entry is known.
    dirs: HashMap<PathBuf, Id>,
    /// Hashes of the paths of these entries. The paths themselves would take ten times as much.
    entries: HashSet<u64>,
    hasher: RandomState,
}

impl Listed {
    pub fn add(&mut self, dir: &Path, meta: &Metadata, entries: &[DirEntry]) {
        self.dirs.insert(dir.to_owned(), id(meta));
        let hasher = &self.hasher;
        self.entries.extend(entries.iter().map(|entry| hasher.hash_one(entry.path().as_os_str())));
    }

    /// Whether there was something at `path`, if that is known.
    fn had(&self, path: &Path) -> Option<bool> {
        if self.entries.contains(&self.hasher.hash_one(path.as_os_str())) {
            return Some(true);
        }
        let dir = path.parent()?;
        (self.dirs.contains_key(dir) || self.had(dir) == Some(false)).then_some(false)
    }
}

/// The project at the start of the program.
#[derive(Debug)]
pub struct Before {
    pub(super) started: Time,
    pub(super) listed: Listed,
}

impl Before {
    /// Asks the file system for the time, as its clock can differ from this machine's. A project without
    /// logs may have no `.ader`.
    pub fn now(root: &Path, job: &Path, listed: Listed) -> io::Result<Self> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
            .open(root.join(".ader"));
        let stamp = dir.and_then(|file| {
            let now = Timespec { tv_sec: 0, tv_nsec: UTIME_NOW };
            futimens(&file, &Timestamps { last_access: now, last_modification: now })?;
            file.metadata()
        });
        Ok(Self { started: ctime(&stamp.or_else(|_| fs::symlink_metadata(job))?), listed })
    }
}

/// What is where a change goes.
pub(super) enum Place {
    Free,
    /// The program's version replaces this.
    There(Metadata),
    Taken(Theirs),
}

/// Compares the project with [`Before`], and makes the renames of the commit so that they are not taken for
/// somebody else's.
pub(super) struct Check<'a> {
    homes: &'a [Home],
    before: &'a Before,
    /// A rename gives a file a new time under all its names. This is the last one the commit caused.
    own: HashMap<Id, Time>,
}

impl<'a> Check<'a> {
    pub fn new(homes: &'a [Home], before: &'a Before) -> Self {
        Self { homes, before, own: HashMap::new() }
    }

    fn newer(&self, live: &Metadata, since: Time) -> bool {
        ctime(live) > since && self.own.get(&id(live)) != Some(&ctime(live))
    }

    /// The first directory on the way to `dir` that somebody else removed or replaced. The files in another one can
    /// be as old as the ones that were there.
    pub fn way(&self, dir: &Path) -> io::Result<Option<Theirs>> {
        let root = self.homes.iter().map(|home| &home.root).find(|root| dir.starts_with(root));
        let mut found = None;
        for at in dir.ancestors().take_while(|at| root.is_some_and(|root| at.starts_with(root))) {
            let what = match fs::symlink_metadata(at) {
                // Another number alone proves nothing: some network file systems give out new ones.
                Ok(live) if self.is_other(at, &live) && self.newer(&live, self.before.started) => "replaced",
                Ok(_) => continue,
                Err(e) if is_gone(&e) => "removed",
                Err(e) => return Err(io::Error::other(format!("cannot look at {}: {e}", at.display()))),
            };
            found = Some((at.to_owned(), what.to_owned()));
        }
        Ok(found)
    }

    fn is_other(&self, dir: &Path, live: &Metadata) -> bool {
        self.before.listed.dirs.get(dir).is_some_and(|before| *before != id(live))
    }

    /// What is where `change` goes, and whether somebody else was there. `at` is the same place, reached through
    /// the open directory. `inside`: also look into a directory that goes away as a whole.
    pub fn look(&self, change: &Change, at: &Path, inside: bool) -> io::Result<Place> {
        let (path, since) = (&change.path, self.before.started);
        let taken = |path: PathBuf, what: &str| Ok(Place::Taken((path, what.to_owned())));
        let had = self.before.listed.had(path);
        let live = match fs::symlink_metadata(at) {
            Ok(live) => live,
            // Two who removed the same thing are not in each other's way.
            Err(e) if is_gone(&e) && (had != Some(true) || change.kind == Kind::Whiteout) => {
                return Ok(Place::Free)
            }
            Err(e) if is_gone(&e) => return taken(path.clone(), "removed"),
            Err(e) => return Err(e),
        };
        if had == Some(false) {
            return if equal(change, at, &live) {
                Ok(Place::There(live))
            } else {
                taken(path.clone(), "new")
            };
        }
        let newer = self.newer(&live, since);
        if let Some(found) = (inside && live.is_dir()).then(|| self.newer_inside(at, since)).flatten() {
            return taken(path.join(found), "changed");
        }
        if newer && !equal(change, at, &live) {
            return taken(path.clone(), "changed");
        }
        Ok(Place::There(live))
    }

    /// Something in `dir` that is newer than `since`, a file rather than the directory it is in. Links are
    /// not followed. What cannot be read counts as newer.
    fn newer_inside(&self, dir: &Path, since: Time) -> Option<PathBuf> {
        let (mut pending, mut found) = (vec![PathBuf::new()], None);
        while let Some(rel) = pending.pop() {
            let Ok(entries) = fs::read_dir(dir.join(&rel)) else { return Some(rel) };
            for entry in entries {
                let Some((name, meta)) = entry.ok().and_then(|e| Some((e.file_name(), e.metadata().ok()?)))
                else {
                    return Some(rel);
                };
                let path = rel.join(name);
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

    /// The prepared file at `path` is not known to anybody else yet.
    pub fn know(&mut self, path: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        self.own.insert(id(&meta), ctime(&meta));
        Ok(())
    }

    /// Moves the entry at `at`, of which [`Self::look`] has seen `seen`, to `aside`. False if somebody else changed
    /// it in the last moment.
    pub fn take(&mut self, at: &Path, aside: &Path, seen: &Metadata) -> io::Result<bool> {
        self.take_since(at, aside, seen, self.before.started)
    }

    fn take_since(&mut self, at: &Path, aside: &Path, seen: &Metadata, since: Time) -> io::Result<bool> {
        let ours = !self.newer(seen, self.before.started);
        rename_new(at, aside)?;
        let Ok(now) = fs::symlink_metadata(aside) else { return Ok(false) };
        if now.is_dir() {
            // By now nobody finds the way into it any more.
            return Ok(id(&now) == id(seen) && self.newer_inside(aside, since).is_none());
        }
        let unchanged = written(&now) == written(seen);
        if now.nlink() > 1 && ours && unchanged {
            self.own.insert(id(&now), ctime(&now));
        }
        Ok(unchanged)
    }

    /// Puts the prepared entry at `new` to `at`, unless there is something now. Returns how it is then.
    pub fn put(&mut self, new: &Path, at: &Path) -> io::Result<Metadata> {
        let before = fs::symlink_metadata(new)?;
        let ours = self.own.get(&id(&before)) == Some(&ctime(&before));
        rename_new(new, at)?;
        let now = fs::symlink_metadata(at).ok();
        // Somebody can have changed, replaced or removed it already.
        let Some(now) = now.filter(|now| written(now) == written(&before)) else { return Ok(before) };
        if ours {
            self.own.insert(id(&now), ctime(&now));
        }
        Ok(now)
    }

    /// Moves what [`Self::put`] left at `at` to `trash`. False if somebody else has changed it since: then it stays.
    pub fn take_back(&mut self, at: &Path, trash: &Path, placed: &Metadata) -> io::Result<bool> {
        let live = fs::symlink_metadata(at)?;
        // Its own time says little about a directory: the commit sets its mode later.
        if id(&live) != id(placed) || !live.is_dir() && self.newer(&live, ctime(placed)) {
            return Ok(false);
        }
        let unchanged = self.take_since(at, trash, &live, ctime(placed))?;
        if !unchanged {
            rename_new(trash, at)?;
        }
        Ok(unchanged)
    }
}

/// Renames without replacing what somebody may have put at `to` just now. Not every file system can do that.
pub(super) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => fs::rename(from, to),
        done => Ok(done?),
    }
}

/// Whether the entry at `at` is what the program made as well.
fn equal(change: &Change, at: &Path, live: &Metadata) -> bool {
    match &change.kind {
        Kind::File if live.is_file() => equal_bytes(&change.upper, at, live.len()).unwrap_or(false),
        // As text: a path is equal to the one with a slash at its end, which only leads to a directory.
        Kind::Symlink(to) if live.is_symlink() => {
            fs::read_link(at).is_ok_and(|live| live.as_os_str() == to.as_os_str())
        }
        _ => false,
    }
}

// Compare only a suspected conflict, in bounded space even for build output.
fn equal_bytes(upper: &Path, at: &Path, len: u64) -> io::Result<bool> {
    let mut source = open_regular(OpenOptions::new().read(true), upper)?;
    if source.metadata()?.len() != len {
        return Ok(false);
    }
    let mut live = open_regular(OpenOptions::new().read(true), at)?;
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
