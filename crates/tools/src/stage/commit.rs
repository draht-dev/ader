//! The second phase of the apply. It only renames and sets modes, and every step can be undone. Each place is looked
//! at once more, because somebody can come in between until the last rename.
use std::fs::{self, File, Metadata, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::conflict::{id, is_gone, rename_new, Check, Id, Place, Theirs};
use super::Change;
use crate::seen::{lock, open_parent};

/// Every mode bit, for what is put back after a failure: set-id and sticky bits included.
const ALL_MODE: u32 = 0o7777;

/// One step. `dir` is the directory it was made in, whatever its path leads to later.
enum Undo {
    /// `path` was moved to `aside`; `mode` is its permission to restore after moving it back.
    Moved { path: PathBuf, dir: Option<Id>, aside: PathBuf, mode: Option<u32> },
    /// `placed` was put at `path`.
    Placed { path: PathBuf, dir: Option<Id>, trash: PathBuf, placed: Metadata },
    /// The directory at `path`, `dir` itself, had this `mode`.
    Chmod { path: PathBuf, dir: Id, mode: u32 },
}

/// The directory in which entries are being renamed, locked as `fs.write` does it: two runs of ader can
/// end at the same moment. The last one is let go first, so that they never wait for each other.
#[derive(Default)]
struct Folder {
    path: PathBuf,
    /// Its entries are reached through the open directory, wherever somebody moves it now.
    open: Option<File>,
    id: Option<Id>,
}

impl Folder {
    /// Whether this is another one than before.
    fn enter(&mut self, path: &Path) -> bool {
        let dir = path.parent().unwrap_or(path);
        if self.path == dir {
            return false;
        }
        self.open = None;
        self.open = open_parent(path);
        if let Some(dir) = &self.open {
            lock(dir);
        }
        let meta = self.open.as_ref().map_or_else(|| fs::symlink_metadata(dir), File::metadata);
        self.id = meta.ok().as_ref().map(id);
        self.path = dir.to_owned();
        true
    }

    /// Whether its path leads to another one by now.
    fn is_elsewhere(&self) -> bool {
        fs::symlink_metadata(&self.path).ok().as_ref().map(id) != self.id
    }

    fn at(&self, path: &Path) -> PathBuf {
        match (&self.open, path.file_name()) {
            (Some(dir), Some(name)) => PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name),
            _ => path.to_owned(),
        }
    }
}

pub(super) struct Commit<'a> {
    check: Check<'a>,
    folder: Folder,
    journal: Vec<Undo>,
    /// What somebody else did, if that is why it ended.
    pub theirs: Vec<Theirs>,
}

impl<'a> Commit<'a> {
    pub fn new(check: Check<'a>) -> Self {
        Self { check, folder: Folder::default(), journal: Vec::new(), theirs: Vec::new() }
    }

    fn taken(&mut self, found: Theirs) -> io::Error {
        self.theirs.push(found);
        io::Error::other("somebody else changed the project at the same moment")
    }

    /// Sets the mode of a directory of the project.
    pub fn set_mode(&mut self, dir: &Path, mode: u32) -> io::Result<()> {
        if let Some(found) = self.check.way(dir)? {
            return Err(self.taken(found));
        }
        self.chmod(dir, id(&fs::symlink_metadata(dir)?), mode)
    }

    /// Sets the mode of the directory at `path`, if that is still `dir`.
    pub fn chmod(&mut self, path: &Path, dir: Id, mode: u32) -> io::Result<()> {
        let live = fs::symlink_metadata(path)?;
        if id(&live) != dir {
            return Err(self.taken((path.to_owned(), "replaced".into())));
        }
        fs::set_permissions(path, Permissions::from_mode(mode))?;
        self.journal.push(Undo::Chmod { path: path.to_owned(), dir, mode: live.mode() & ALL_MODE });
        Ok(())
    }

    /// Makes `change`: what is there goes to `aside`, and what was prepared at `new` takes its place. Undone, it goes
    /// to `trash`. Returns what is there now.
    pub fn replace(
        &mut self,
        change: &Change,
        new: Option<PathBuf>,
        aside: PathBuf,
        trash: PathBuf,
    ) -> io::Result<Option<Id>> {
        let path = &change.path;
        if self.folder.enter(path) {
            let dir = self.folder.path.clone();
            let found = match self.check.way(&dir)? {
                None if self.folder.is_elsewhere() => Some((dir, "replaced".into())),
                found => found,
            };
            if let Some(found) = found {
                return Err(self.taken(found));
            }
        }
        let seen = match self.check.look(change, &self.folder.at(path), false)? {
            Place::Free => None,
            Place::There(live) => Some(live),
            Place::Taken(found) => return Err(self.taken(found)),
        };
        self.exchange(path, seen, new, aside, trash)
    }

    /// `seen`: what was at `path` a moment ago.
    pub fn exchange(
        &mut self,
        path: &Path,
        seen: Option<Metadata>,
        new: Option<PathBuf>,
        aside: PathBuf,
        trash: PathBuf,
    ) -> io::Result<Option<Id>> {
        if let Some(seen) = seen {
            match self.move_aside(path, aside, &seen) {
                Ok(true) => {}
                Ok(false) => return Err(self.taken((path.to_owned(), "changed".into()))),
                Err(e) if is_gone(&e) && new.is_none() => {}
                Err(e) if is_gone(&e) => return Err(self.taken((path.to_owned(), "removed".into()))),
                Err(e) => return Err(e),
            }
        }
        let Some(new) = new else { return Ok(None) };
        self.folder.enter(path);
        match self.check.put(&new, &self.folder.at(path)) {
            Ok(placed) => {
                let now = id(&placed);
                self.journal.push(Undo::Placed { path: path.to_owned(), dir: self.folder.id, trash, placed });
                Ok(Some(now))
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                Err(self.taken((path.to_owned(), "new".into())))
            }
            Err(e) if is_gone(&e) => Err(self.taken((self.folder.path.clone(), "removed".into()))),
            Err(e) => Err(e),
        }
    }

    /// Moves what is at `path`, seen as `live`, to `aside`. False if somebody else changed it in the last moment. A
    /// directory that is not writable is opened up for the move; that change is journaled before the retry, so
    /// that no failure after it can leave the mode behind.
    pub fn move_aside(&mut self, path: &Path, aside: PathBuf, live: &Metadata) -> io::Result<bool> {
        self.folder.enter(path);
        let at = self.folder.at(path);
        let mut mode = None;
        let unchanged = match self.check.take(&at, &aside, live) {
            // A directory without write permission cannot be moved to another parent.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && live.is_dir() => {
                mode = Some(live.mode() & ALL_MODE);
                self.chmod(path, id(live), live.mode() & ALL_MODE | 0o700)?;
                self.check.take(&at, &aside, live)?
            }
            done => done?,
        };
        self.journal.push(Undo::Moved { path: path.to_owned(), dir: self.folder.id, aside, mode });
        Ok(unchanged)
    }

    /// Puts everything back. Returns what could not be restored. What somebody else has changed since it was put there
    /// stays as it is, and the original stays aside.
    pub fn roll_back(&mut self) -> Vec<String> {
        let mut failed = Vec::new();
        let mut left = PathBuf::new();
        let set_mode = |path: &Path, mode| fs::set_permissions(path, Permissions::from_mode(mode));
        let theirs = || io::Error::other("somebody else changed it, and their version stays");
        let moved = || io::Error::other("somebody else moved the directory");
        for undo in std::mem::take(&mut self.journal).into_iter().rev() {
            let (Undo::Moved { path, .. } | Undo::Placed { path, .. } | Undo::Chmod { path, .. }) = &undo;
            let path = path.clone();
            // One step for this place was not undone, so the ones before it cannot be either.
            if path == left {
                continue;
            }
            self.folder.enter(&path);
            let at = self.folder.at(&path);
            let result = match undo {
                Undo::Chmod { dir, mode, .. } => match fs::symlink_metadata(&at) {
                    Ok(live) if id(&live) != dir => Err(moved()),
                    Ok(_) => set_mode(&at, mode),
                    Err(e) => Err(e),
                },
                Undo::Placed { dir, .. } | Undo::Moved { dir, .. } if self.folder.id != dir => Err(moved()),
                Undo::Placed { trash, placed, .. } => match self.check.take_back(&at, &trash, &placed) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(theirs()),
                    Err(e) if is_gone(&e) => Ok(()),
                    Err(e) => Err(e),
                },
                Undo::Moved { aside, mode, .. } => match rename_new(&aside, &at) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(theirs()),
                    Err(e) => Err(e),
                    Ok(()) => mode.map_or(Ok(()), |mode| set_mode(&at, mode)),
                },
            };
            if let Err(e) = result {
                failed.push(format!("{}: {e}", path.display()));
                left = path;
            }
        }
        failed
    }
}
