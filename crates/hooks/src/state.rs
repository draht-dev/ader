//! ader's own files inside a project: `<project>/.ader/`.

use std::collections::hash_map::RandomState;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::OFlags;

const STATE_DIR: &str = ".ader";

/// Opens `path` without blocking and without following a final symlink. A FIFO would
/// otherwise block `open` until a peer shows up. The caller checks the file type on the
/// descriptor, or uses [`open_regular`].
pub fn open_nonblocking(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    options.custom_flags((OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32).open(path)
}

/// [`open_nonblocking`], then refuses anything but a regular file (checked on the descriptor,
/// so a swap between check and use cannot get past it). Use it for every file ader opens on its
/// own account, where a script may have put a FIFO, device or socket.
pub fn open_regular(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    let file = open_nonblocking(options, path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(not_regular(path))
    }
}

fn not_regular(path: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a regular file", path.display()))
}

/// Shared parent of all tasks' temporary output. Never recursively delete this directory.
pub fn spill_dir(project_root: &Path) -> PathBuf {
    project_root.join(STATE_DIR).join("tmp")
}

/// `<project>/.ader/`, created if missing (mode 0700). Refuses a symlink or a non-directory in
/// its place, so ader never writes through a link a script planted. A fresh directory gets a
/// `.gitignore` with `*`, so ader's files never show up as changes in the user's repository.
pub fn state_dir(project_root: &Path) -> io::Result<PathBuf> {
    let dir = project_root.join(STATE_DIR);
    ensure_dir(&dir, 0o700)?;
    match open_regular(OpenOptions::new().write(true).create_new(true), &dir.join(".gitignore")) {
        Ok(mut file) => file.write_all(b"*\n")?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    Ok(dir)
}

/// Bytes all spill files of one task may use together, whoever wrote them (`exec` output,
/// provider results).
pub const DEFAULT_SPILL_BUDGET: u64 = 256 << 20;

/// What is left of the disk space a task may use for spilled output.
#[derive(Debug)]
pub struct SpillBudget {
    left: AtomicU64,
}

impl SpillBudget {
    pub fn new(bytes: u64) -> Self {
        Self { left: AtomicU64::new(bytes) }
    }

    /// Takes `bytes` if that many are left; all or nothing.
    pub fn reserve(&self, bytes: u64) -> bool {
        self.left.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(bytes)).is_ok()
    }

    /// Gives back bytes of a file that no longer exists.
    pub fn release(&self, bytes: u64) {
        let _ = self
            .left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| Some(left.saturating_add(bytes)));
    }

    fn set(&self, bytes: u64) {
        self.left.store(bytes, Ordering::Relaxed);
    }
}

/// One directory per task, shared by script, exec and hook output. Independent of session logging.
#[derive(Debug)]
pub struct TaskSpills {
    root: PathBuf,
    dir: OnceLock<io::Result<PathBuf>>,
    /// (device, inode) of the directory this task created.
    dir_id: OnceLock<(u64, u64)>,
    /// Every file ader made in the directory and has not deleted: the only ones teardown deletes.
    owned: Mutex<Vec<Owned>>,
    budget: SpillBudget,
}

/// A file ader made, by name and identity: a name alone can be taken over by a program.
#[derive(Debug)]
struct Owned {
    path: PathBuf,
    id: (u64, u64),
}

fn identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

impl TaskSpills {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            dir: OnceLock::new(),
            dir_id: OnceLock::new(),
            owned: Mutex::new(Vec::new()),
            budget: SpillBudget::new(DEFAULT_SPILL_BUDGET),
        }
    }

    fn create_dir(&self) -> io::Result<PathBuf> {
        state_dir(&self.root)?;
        let parent = spill_dir(&self.root);
        let dir = parent.join(format!("run-{}", unpredictable_token()));
        // Another task may remove the empty parent between mkdir calls. Only claim a
        // directory we created ourselves, never an existing entry.
        let create = || {
            ensure_dir(&parent, 0o700)?;
            DirBuilder::new().mode(0o700).create(&dir)
        };
        match create() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => create()?,
            result => result?,
        }
        let _ = self.dir_id.set(identity(&fs::symlink_metadata(&dir)?));
        Ok(dir)
    }

    pub fn path(&self) -> io::Result<&Path> {
        let dir = self
            .dir
            .get_or_init(|| self.create_dir())
            .as_ref()
            .map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
        for path in dir.ancestors().take(3) {
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid spill directory"));
            }
        }
        Ok(dir)
    }

    /// Return only project-relative names of files directly in this task's directory.
    pub fn relative_path(&self, path: &Path) -> Option<PathBuf> {
        let dir = self.dir.get()?.as_ref().ok()?;
        if path.parent()? != dir {
            return None;
        }
        Some(path.strip_prefix(&self.root).ok()?.to_owned())
    }

    pub fn create_file(&self) -> io::Result<(File, String)> {
        let path = self.path()?.join(format!("out-{}.txt", unpredictable_token()));
        let file = open_regular(OpenOptions::new().write(true).create_new(true).mode(0o600), &path)?;
        let rel = self.relative_path(&path).ok_or_else(|| io::Error::other("invalid spill file path"))?;
        self.own(path, identity(&file.metadata()?));
        Ok((file, rel.to_string_lossy().into_owned()))
    }

    fn own(&self, path: PathBuf, id: (u64, u64)) {
        self.owned.lock().unwrap_or_else(PoisonError::into_inner).push(Owned { path, id });
    }

    /// Takes over a file a trusted writer of this task (the engine's output spill) just made in the
    /// task directory, so teardown deletes it. Anything else at `path` is not adopted. The name is
    /// read once: a program that swapped it in the instant between the write and this call is
    /// outside what ader can tell apart.
    pub fn adopt(&self, path: &Path) {
        if self.relative_path(path).is_none() {
            return;
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.is_file() {
                self.own(path.to_owned(), identity(&meta));
            }
        }
    }

    /// Deletes the spill `file` (opened by `create_file`) that `relative` named; true only when its
    /// bytes are provably gone, so a caller refunds its budget only then.
    ///
    /// The name is unlinked only while it still refers to `file`'s inode: a program may have renamed
    /// the spill and put a file of its own there, which is not ours to delete. After the unlink the
    /// descriptor must report no link left; a hard link, a rename, a move or a failed deletion keeps
    /// the bytes on disk, so the reservation stays.
    pub fn remove_file(&self, relative: &str, file: &File) -> bool {
        let path = self.root.join(relative);
        if self.relative_path(&path).is_none() || self.path().is_err() {
            return false;
        }
        let Ok(ours) = file.metadata() else { return false };
        match fs::symlink_metadata(&path) {
            Ok(named) if named.dev() == ours.dev() && named.ino() == ours.ino() => {}
            _ => return false,
        }
        let gone = fs::remove_file(&path).is_ok() && file.metadata().is_ok_and(|after| after.nlink() == 0);
        if gone {
            let id = identity(&ours);
            self.owned.lock().unwrap_or_else(PoisonError::into_inner).retain(|o| o.id != id);
        }
        gone
    }

    /// The space all spill files of this task share.
    pub fn budget(&self) -> &SpillBudget {
        &self.budget
    }

    /// Replaces what is left of the budget (before any file is written).
    pub fn set_budget(&self, bytes: u64) {
        self.budget.set(bytes);
    }
}

impl Drop for TaskSpills {
    /// Deletes only what ader made: each owned file whose name still refers to it, then the task
    /// directory if it is empty and still the one ader created. A file a program put in the
    /// directory, or a directory it put in its place, stays.
    ///
    /// The identity check and the unlink are two steps; a same-user process that swaps the name
    /// between them can still have its file deleted. ader does not isolate itself from processes of
    /// the same user with access to the project.
    fn drop(&mut self) {
        // Don't initialize the directory for a task that never used it.
        let Some(Ok(dir)) = self.dir.get() else { return };
        let Some(dir_id) = self.dir_id.get() else { return };
        let owned = std::mem::take(&mut *self.owned.lock().unwrap_or_else(PoisonError::into_inner));
        // Neither the directory nor its two parents may have been swapped for a link: the names
        // would lead somewhere else.
        let same_dir = || {
            dir.ancestors().take(3).all(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))
                && fs::symlink_metadata(dir).is_ok_and(|m| identity(&m) == *dir_id)
        };
        if !same_dir() {
            return;
        }
        for file in owned {
            if fs::symlink_metadata(&file.path).is_ok_and(|m| identity(&m) == file.id) {
                let _ = fs::remove_file(&file.path);
            }
        }
        // Non-recursive: fails while anything else is in the directory.
        if same_dir() && fs::remove_dir(dir).is_ok() {
            // Likewise: succeeds only when no other task or unrelated file remains.
            let _ = fs::remove_dir(spill_dir(&self.root));
        }
    }
}

fn ensure_dir(dir: &Path, mode: u32) -> io::Result<()> {
    let not_a_dir = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} exists but is a symlink or not a directory", dir.display()),
        )
    };
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(not_a_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match DirBuilder::new().mode(mode).create(dir) {
            Ok(()) => Ok(()),
            // Lost a race with another creator: accept it if it is a real directory now.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match fs::symlink_metadata(dir) {
                Ok(meta) if meta.file_type().is_dir() => Ok(()),
                _ => Err(not_a_dir()),
            },
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// 128 bits from `RandomState`, which the standard library seeds from the OS.
fn unpredictable_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let word = |salt: u64| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(salt);
        hasher.write_u128(nanos);
        hasher.finish()
    };
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:016x}{:016x}", word(count), word(!count))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;

    #[test]
    fn creates_the_directory_and_a_gitignore_once() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_dir(dir.path()).unwrap();
        assert_eq!(state, dir.path().join(".ader"));
        assert_eq!(fs::read_to_string(state.join(".gitignore")).unwrap(), "*\n");
        // An existing .gitignore is the user's now.
        fs::write(state.join(".gitignore"), "custom\n").unwrap();
        state_dir(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(state.join(".gitignore")).unwrap(), "custom\n");
    }

    #[test]
    fn refuses_a_symlink_or_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        symlink(elsewhere.path(), dir.path().join(".ader")).unwrap();
        assert!(state_dir(dir.path()).is_err());
        assert!(!elsewhere.path().join(".gitignore").exists());
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join(".ader"), "x").unwrap();
        assert!(state_dir(other.path()).is_err());
    }

    #[test]
    fn spill_files_are_private_unique_and_relative() {
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_a, rel_a) = spills.create_file().unwrap();
        let (_b, rel_b) = spills.create_file().unwrap();
        assert_ne!(rel_a, rel_b);
        assert!(rel_a.starts_with(".ader/tmp/run-"), "{rel_a}");
        let mode = fs::metadata(dir.path().join(&rel_a)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(spills.path().unwrap()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn spill_dir_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".ader")).unwrap();
        symlink(elsewhere.path(), spill_dir(dir.path())).unwrap();
        assert!(TaskSpills::new(dir.path()).create_file().is_err());
        assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[test]
    fn cleanup_skips_a_replaced_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_, rel) = spills.create_file().unwrap();
        let parent = spill_dir(dir.path());
        let moved = dir.path().join("moved");
        fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        assert!(spills.create_file().is_err());
        drop(spills);
        assert!(dir.path().join(rel).is_file());
    }

    #[test]
    fn open_regular_refuses_fifos_and_links_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let plain = dir.path().join("plain");
        fs::write(&plain, "x").unwrap();
        symlink(&plain, dir.path().join("link")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (fifo2, link) = (fifo.clone(), dir.path().join("link"));
        std::thread::spawn(move || {
            let read = |p: &Path| open_regular(OpenOptions::new().read(true), p).is_err();
            let write = open_regular(OpenOptions::new().write(true), &fifo2).is_err();
            let _ = tx.send((read(&fifo2), write, read(&link)));
        });
        let refused = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("open blocked");
        assert_eq!(refused, (true, true, true));
        assert!(open_regular(OpenOptions::new().read(true), &plain).is_ok());
    }

    #[test]
    fn a_fifo_named_gitignore_does_not_block_state_dir() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".ader")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            dir.path().join(".ader/.gitignore"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let root = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(state_dir(&root).is_ok());
        });
        assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).expect("state_dir blocked"));
    }
}
