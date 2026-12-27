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
#[cfg(target_os = "linux")]
use rustix::fs::{statx, AtFlags, StatxFlags};
use rustix::io::Errno;

use super::{Change, Kind, PrepareError, Stop, Ticker, ALL_MODE, CHUNK};
use crate::seen::lock_parent;

type Time = (i64, i64);
/// Device and inode.
pub(super) type Id = (u64, u64);
/// Which directory it is, and when it was made: the inode number of a removed one goes to the next new one.
pub(super) type Dir = (Id, Option<Time>);
/// Where somebody else was at work, and in a word what they did.
pub(super) type Theirs = (PathBuf, String);

fn ctime(meta: &Metadata) -> Time {
    (meta.ctime(), meta.ctime_nsec())
}

pub(super) fn id(meta: &Metadata) -> Id {
    (meta.dev(), meta.ino())
}

pub(super) fn which(path: &Path, meta: &Metadata) -> Dir {
    (id(meta), born(path))
}

/// Not every file system knows this. `Metadata::created` does not work with musl, which releases are built with.
#[cfg(target_os = "linux")]
fn born(path: &Path) -> Option<Time> {
    let meta = statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::BTIME).ok()?;
    let known = meta.stx_mask & StatxFlags::BTIME.bits() != 0;
    known.then_some((meta.stx_btime.tv_sec, meta.stx_btime.tv_nsec.into()))
}

/// Without bubblewrap there is nothing to put into a project.
#[cfg(not(target_os = "linux"))]
fn born(_: &Path) -> Option<Time> {
    None
}

/// Whether nobody did anything to the file or directory between the two looks at it.
pub fn untouched(first: &Metadata, second: &Metadata) -> bool {
    (id(first), ctime(first)) == (id(second), ctime(second))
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
    /// The directories of which every entry is known, and their modes.
    dirs: HashMap<PathBuf, (Id, u32)>,
    /// Hashes of the paths of these entries. The paths themselves would take ten times as much.
    entries: HashSet<u64>,
    hasher: RandomState,
    /// The directories above the write roots.
    above: HashMap<PathBuf, Id>,
}

impl Listed {
    pub fn add(&mut self, dir: &Path, meta: &Metadata, entries: &[DirEntry]) {
        self.dirs.insert(dir.to_owned(), (id(meta), meta.mode() & ALL_MODE));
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

    /// The mode of the directory `dir`, if that is known.
    pub(super) fn mode(&self, dir: &Path) -> Option<u32> {
        self.dirs.get(dir).map(|(_, mode)| *mode)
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
    pub fn now(root: &Path, job: &Path, write_roots: &[PathBuf], mut listed: Listed) -> io::Result<Self> {
        for dir in write_roots.iter().flat_map(|root| root.ancestors().skip(1)) {
            if let Ok(meta) = fs::symlink_metadata(dir) {
                listed.above.insert(dir.to_owned(), id(&meta));
            }
        }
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

    /// Whether somebody made or changed the file at `path` since the program started. The program cannot: this is not
    /// the version it works on.
    pub fn changed_since(&self, path: &Path) -> io::Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(live) => Ok(ctime(&live) > self.started),
            Err(e) if is_gone(&e) => Ok(false),
            Err(e) => Err(io::Error::other(format!("cannot look at {}: {e}", path.display()))),
        }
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
    before: &'a Before,
    /// A rename gives a file a new time under all its names. This is the last one the commit caused. Also for a
    /// directory whose mode it changed.
    own: HashMap<Id, Time>,
    /// Where somebody else made the same as the program, and when.
    same: HashMap<PathBuf, Time>,
}

impl<'a> Check<'a> {
    pub fn new(before: &'a Before) -> Self {
        Self { before, own: HashMap::new(), same: HashMap::new() }
    }

    fn newer(&self, live: &Metadata, since: Time) -> bool {
        ctime(live) > since && self.own.get(&id(live)) != Some(&ctime(live))
    }

    /// Whether somebody else set the mode of the directory `live` after the commit did, even to the same one. What is
    /// done to its entries gives it two equal times instead.
    pub fn set_since(&self, live: &Metadata) -> bool {
        self.own.contains_key(&id(live)) && self.newer(live, (live.mtime(), live.mtime_nsec()))
    }

    /// The first directory on the way to `dir` that somebody else removed or replaced. The files in another one can
    /// be as old as the ones that were there. Or `dir` itself, if they closed it for writing.
    pub fn way(&self, dir: &Path) -> io::Result<Option<Theirs>> {
        let closed = |mode: u32| mode & 0o300 != 0o300;
        let was_open = self.before.listed.mode(dir).is_some_and(|mode| !closed(mode));
        let mut found = None;
        for at in dir.ancestors() {
            let what = match fs::symlink_metadata(at) {
                // Another number alone proves nothing: some network file systems give out new ones.
                Ok(live) if self.newer(&live, self.before.started) && self.is_other(at, &live) => "replaced",
                Ok(live) if at == dir && was_open && closed(live.mode()) => "changed",
                Ok(_) => continue,
                Err(e) if is_gone(&e) => "removed",
                Err(e) => return Err(io::Error::other(format!("cannot look at {}: {e}", at.display()))),
            };
            found = Some((at.to_owned(), what.to_owned()));
        }
        Ok(found)
    }

    /// Whether there was another directory at `dir`. One made since the start can have its number.
    fn is_other(&self, dir: &Path, live: &Metadata) -> bool {
        let Listed { dirs, above, .. } = &self.before.listed;
        let before = dirs.get(dir).map(|(id, _)| id).or_else(|| above.get(dir));
        before.is_some_and(|before| *before != id(live) || born(dir) > Some(self.before.started))
    }

    /// What is where `change` goes, and whether somebody else was there. `at` is the same place, reached through
    /// the open directory. The `first` look, when nothing is touched yet, can take its time: it also goes into a
    /// directory that goes away as a whole, and compares large files.
    pub fn look(
        &mut self,
        change: &Change,
        at: &Path,
        first: Option<&Ticker<'_>>,
    ) -> Result<Place, PrepareError> {
        let (path, since) = (&change.path, self.before.started);
        let taken = |path: PathBuf, what: &str| Ok(Place::Taken((path, what.to_owned())));
        let had = self.before.listed.had(path);
        // Two who removed the same thing are not in each other's way.
        let expected = had == Some(true) && change.kind != Kind::Whiteout;
        let mut live = fs::symlink_metadata(at);
        if expected && first.is_some() && live.as_ref().is_err_and(is_gone) {
            // Another run of ader may be replacing it just now. Then it holds the lock.
            let _lock = lock_parent(at);
            live = fs::symlink_metadata(at);
        }
        let live = match live {
            Ok(live) => live,
            Err(e) if is_gone(&e) && !expected => return Ok(Place::Free),
            Err(e) if is_gone(&e) => return taken(path.clone(), "removed"),
            Err(e) => return Err(e.into()),
        };
        let new = had == Some(false);
        let theirs = match change.kind {
            Kind::Mode(mode) => {
                let now = live.mode() & ALL_MODE;
                let before = self.before.listed.mode(path);
                now != mode && before.map_or_else(|| new || self.newer(&live, since), |before| before != now)
            }
            _ => {
                if let (Some(ticker), false, true) = (first, new, live.is_dir()) {
                    if let Some(found) = self.newer_inside(at, since, ticker)? {
                        return taken(path.join(found), "changed");
                    }
                }
                new || self.newer(&live, since)
            }
        };
        if !theirs || self.same.get(path) == Some(&ctime(&live)) {
            return Ok(Place::There(live));
        }
        if (first.is_some() || live.len() <= CHUNK as u64)
            && equal(change, at, &live, first.unwrap_or(&Ticker::never()))?
        {
            self.same.insert(path.clone(), ctime(&live));
            return Ok(Place::There(live));
        }
        taken(path.clone(), if new { "new" } else { "changed" })
    }

    /// Something in `dir` that is newer than `since`, a file rather than the directory it is in. Links are
    /// not followed. What cannot be read counts as newer.
    fn newer_inside(&self, dir: &Path, since: Time, ticker: &Ticker<'_>) -> Result<Option<PathBuf>, Stop> {
        let (mut pending, mut found) = (vec![PathBuf::new()], None);
        while let Some(rel) = pending.pop() {
            let Ok(entries) = fs::read_dir(dir.join(&rel)) else { return Ok(Some(rel)) };
            for entry in entries {
                ticker.tick()?;
                let Some((name, meta)) = entry.ok().and_then(|e| Some((e.file_name(), e.metadata().ok()?)))
                else {
                    return Ok(Some(rel));
                };
                let path = rel.join(name);
                match (self.newer(&meta, since), meta.is_dir()) {
                    (true, false) => return Ok(Some(path)),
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
        Ok(found)
    }

    /// What is at `path` is as the commit made it.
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
            let found = self.newer_inside(aside, since, &Ticker::never());
            return Ok(id(&now) == id(seen) && matches!(found, Ok(None)));
        }
        let unchanged = written(&now) == written(seen);
        if now.nlink() > 1 && ours && unchanged {
            self.own.insert(id(&now), ctime(&now));
        }
        Ok(unchanged)
    }

    /// Puts the prepared entry at `new` to `at`, unless there is something now. Returns how it is then. `None` if
    /// somebody has changed it: a prepared file can already have another name in the project.
    pub fn put(&mut self, new: &Path, at: &Path) -> io::Result<Option<Metadata>> {
        let before = fs::symlink_metadata(new)?;
        if self.changed_already(new, &before) {
            return Ok(None);
        }
        rename_new(new, at)?;
        let now = fs::symlink_metadata(at).ok();
        // Somebody can have changed, replaced or removed it right away.
        let Some(now) = now.filter(|now| written(now) == written(&before)) else { return Ok(Some(before)) };
        if let Some(last) = self.own.get_mut(&id(&now)) {
            *last = ctime(&now);
        }
        Ok(Some(now))
    }

    fn changed_already(&self, prepared: &Path, meta: &Metadata) -> bool {
        if meta.is_dir() && !self.own.is_empty() {
            let mut entries = fs::read_dir(prepared).into_iter().flatten().flatten();
            return entries
                .any(|entry| entry.metadata().is_ok_and(|meta| self.changed_already(&entry.path(), &meta)));
        }
        self.own.get(&id(meta)).is_some_and(|last| *last != ctime(meta))
    }

    /// Moves what [`Self::put`] left at `at` to `trash`. False if somebody else has changed it since: then it stays.
    pub fn take_back(&mut self, at: &Path, trash: &Path, placed: &Metadata) -> io::Result<bool> {
        let live = fs::symlink_metadata(at)?;
        if written(&live) != written(placed) || self.newer(&live, ctime(placed)) {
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

/// Whether the entry at `at` is what the program made as well, and was not touched while it was compared.
fn equal(change: &Change, at: &Path, live: &Metadata, ticker: &Ticker<'_>) -> Result<bool, Stop> {
    let same = match &change.kind {
        Kind::File if live.is_file() => match equal_files(&change.upper, at, live, ticker) {
            Err(PrepareError::Stop(stop)) => return Err(stop),
            same => same.unwrap_or(false),
        },
        // As text: a path is equal to the one with a slash at its end, which only leads to a directory.
        Kind::Symlink(to) if live.is_symlink() => {
            fs::read_link(at).is_ok_and(|live| live.as_os_str() == to.as_os_str())
        }
        _ => false,
    };
    Ok(same && fs::symlink_metadata(at).is_ok_and(|now| untouched(live, &now)))
}

// Compare only a suspected conflict, in bounded space even for build output.
fn equal_files(upper: &Path, at: &Path, meta: &Metadata, ticker: &Ticker<'_>) -> Result<bool, PrepareError> {
    let mut source = open_regular(OpenOptions::new().read(true), upper)?;
    let made = source.metadata()?;
    if made.len() != meta.len() || (made.mode() ^ meta.mode()) & ALL_MODE != 0 {
        return Ok(false);
    }
    let mut live = open_regular(OpenOptions::new().read(true), at)?;
    let (mut a, mut b) = ([0; 8192], [0; 8192]);
    loop {
        ticker.tick()?;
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
