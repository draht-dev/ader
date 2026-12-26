//! The second phase of the apply. It only renames and sets modes, and every step can be undone. Each place is looked
//! at once more, because somebody can come in between until the last rename.
use std::collections::HashSet;
use std::fs::{self, File, Metadata, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::conflict::{is_gone, rename_new, which, Check, Dir, Place, Theirs};
use super::{Change, ALL_MODE};
use crate::seen::{lock, open_parent};

/// One step. `dir` is the directory it was made in, whatever its path leads to later.
enum Undo {
    /// `path` was moved to `aside`.
    Moved { path: PathBuf, dir: Option<Dir>, aside: PathBuf },
    /// `placed` was put at `path`.
    Placed { path: PathBuf, dir: Option<Dir>, trash: PathBuf, placed: Metadata },
    /// The mode of the directory at `path`, `dir` itself, was changed.
    Chmod { path: PathBuf, dir: Dir, from: u32, to: u32 },
}

/// The directory in which entries are being renamed, locked as `fs.write` does it: two runs of ader can
/// end at the same moment. The last one is let go first, so that they never wait for each other.
#[derive(Default)]
struct Folder {
    path: PathBuf,
    /// Its entries are reached through the open directory, wherever somebody moves it now.
    open: Option<File>,
    id: Option<Dir>,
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
        self.id = meta.ok().map(|meta| which(dir, &meta));
        self.path = dir.to_owned();
        true
    }

    /// Whether its path leads to another one by now.
    fn is_elsewhere(&self) -> bool {
        fs::symlink_metadata(&self.path).ok().map(|meta| which(&self.path, &meta)) != self.id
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
    /// Directories whose mode somebody else has set after the commit did.
    set: HashSet<PathBuf>,
    /// What somebody else did, if that is why it ended.
    pub theirs: Vec<Theirs>,
}

impl<'a> Commit<'a> {
    pub fn new(check: Check<'a>) -> Self {
        Self {
            check,
            folder: Folder::default(),
            journal: Vec::new(),
            set: HashSet::new(),
            theirs: Vec::new(),
        }
    }

    fn taken(&mut self, found: Theirs) -> io::Error {
        self.theirs.push(found);
        io::Error::other("somebody else changed the project at the same moment")
    }

    /// Changes the mode of the directory at `path`, if that is still `dir` with the mode `from`.
    pub fn chmod(&mut self, path: &Path, dir: Dir, from: u32, to: u32) -> io::Result<()> {
        let what = match fs::symlink_metadata(path) {
            Ok(live) if which(path, &live) != dir => "replaced",
            Ok(live) if live.mode() & ALL_MODE != from => "changed",
            Ok(_) => {
                fs::set_permissions(path, Permissions::from_mode(to))?;
                self.journal.push(Undo::Chmod { path: path.to_owned(), dir, from, to });
                let _ = self.check.know(path);
                return Ok(());
            }
            Err(e) if is_gone(&e) => "removed",
            Err(e) => return Err(e),
        };
        Err(self.taken((path.to_owned(), what.into())))
    }

    /// Notes in `set` if somebody else set the mode of `dir`. Renames in it hide that, so this has to come first.
    fn look_at_mode(&mut self, dir: &Path) {
        if fs::symlink_metadata(dir).is_ok_and(|live| self.check.set_since(&live)) {
            self.set.insert(dir.to_owned());
        }
    }

    /// Makes `change`: what is there goes to `aside`, and what was prepared at `new` takes its place. Undone, it goes
    /// to `trash`. Returns what is there now.
    pub fn replace(
        &mut self,
        change: &Change,
        new: Option<PathBuf>,
        aside: PathBuf,
        trash: PathBuf,
    ) -> io::Result<Option<Metadata>> {
        let path = &change.path;
        if self.folder.enter(path) {
            let dir = self.folder.path.clone();
            self.look_at_mode(&dir);
            let found = match self.check.way(&dir)? {
                None if self.folder.is_elsewhere() => Some((dir, "replaced".into())),
                found => found,
            };
            if let Some(found) = found {
                return Err(self.taken(found));
            }
        }
        let seen = match self.check.look(change, &self.folder.at(path), None)? {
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
    ) -> io::Result<Option<Metadata>> {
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
            Ok(Some(placed)) => {
                let (path, dir) = (path.to_owned(), self.folder.id);
                self.journal.push(Undo::Placed { path, dir, trash, placed: placed.clone() });
                Ok(Some(placed))
            }
            Ok(None) => Err(self.taken((path.to_owned(), "changed".into()))),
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
        let unchanged = match self.check.take(&at, &aside, live) {
            // A directory without write permission cannot be moved to another parent.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && live.is_dir() => {
                let mode = live.mode() & ALL_MODE;
                self.chmod(path, which(path, live), mode, mode | 0o700)?;
                self.check.take(&at, &aside, live)?
            }
            done => done?,
        };
        self.journal.push(Undo::Moved { path: path.to_owned(), dir: self.folder.id, aside });
        Ok(unchanged)
    }

    /// Puts everything back. Returns what could not be restored. What somebody else has changed or removed since it was
    /// put there stays so, and the original stays aside.
    pub fn roll_back(&mut self) -> Vec<String> {
        let mut failed = Vec::new();
        let (mut left, mut gone, mut original) = (PathBuf::new(), PathBuf::new(), PathBuf::new());
        let theirs = || io::Error::other("somebody else changed it, and their version stays");
        let removed = || io::Error::other("somebody else removed it, and it stays so");
        let moved = || io::Error::other("somebody else moved the directory");
        let journal = std::mem::take(&mut self.journal);
        for undo in &journal {
            if let Undo::Chmod { path, .. } = undo {
                self.look_at_mode(path);
            }
        }
        for undo in journal.into_iter().rev() {
            let (Undo::Moved { path, .. } | Undo::Placed { path, .. } | Undo::Chmod { path, .. }) = &undo;
            let path = path.clone();
            if let Undo::Moved { aside, .. } = &undo {
                original.clone_from(aside);
            }
            // One step for this place was not undone, so the ones before it cannot be either.
            if path == left {
                if let Undo::Chmod { from, .. } = undo {
                    // The original was opened up to be moved aside, and stays there.
                    let _ = fs::set_permissions(&original, Permissions::from_mode(from));
                }
                continue;
            }
            self.folder.enter(&path);
            let at = self.folder.at(&path);
            let result = match undo {
                Undo::Chmod { dir, from, to, .. } => match fs::symlink_metadata(&at) {
                    Ok(live) if which(&at, &live) != dir => Err(moved()),
                    // Nothing of ours is left.
                    Ok(live) if live.mode() & ALL_MODE != to => Ok(()),
                    Ok(_) if self.set.contains(&path) => Err(theirs()),
                    Ok(_) => fs::set_permissions(&at, Permissions::from_mode(from)),
                    Err(e) if is_gone(&e) => Ok(()),
                    Err(e) => Err(e),
                },
                Undo::Placed { dir, .. } | Undo::Moved { dir, .. } if self.folder.id != dir => Err(moved()),
                Undo::Placed { trash, placed, .. } => match self.check.take_back(&at, &trash, &placed) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(theirs()),
                    Err(e) if is_gone(&e) => {
                        gone = path.clone();
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                Undo::Moved { .. } if path == gone => Err(removed()),
                Undo::Moved { aside, .. } => rename_new(&aside, &at).map_err(|e| match e.kind() {
                    io::ErrorKind::AlreadyExists => theirs(),
                    _ => e,
                }),
            };
            if let Err(e) = result {
                failed.push(format!("{}: {e}", path.display()));
                left = path;
            }
        }
        failed
    }
}
