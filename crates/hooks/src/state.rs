//! ader's own files inside a project: `<project>/.ader/`.

use std::collections::hash_map::RandomState;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{mkdirat, openat, statat, unlinkat, AtFlags, Mode, OFlags, CWD};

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
    /// The project root, opened when the task began and held until it ends: teardown starts from
    /// this descriptor, so a rename of the project and a link put in its place lead nowhere.
    root_fd: io::Result<OwnedFd>,
    dir: OnceLock<io::Result<TaskDir>>,
    cleaned: AtomicBool,
    /// Why a request for the spill directory was refused, until a cleanup reports it.
    refused: Mutex<Option<String>>,
    /// The user knows it already, see [`TaskSpills::refusal_is_told`].
    told: AtomicBool,
    budget: SpillBudget,
}

/// The task's directory: its name, and a descriptor of it opened when it was made, so files
/// are created in the directory the task made whatever happens to the names around it.
#[derive(Debug)]
struct TaskDir {
    path: PathBuf,
    fd: Arc<OwnedFd>,
}

impl TaskSpills {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            root_fd: openat(CWD, root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
                .map_err(|e| {
                    io::Error::new(
                        io::Error::from(e).kind(),
                        format!("cannot open the project root {}: {e}", root.display()),
                    )
                }),
            dir: OnceLock::new(),
            cleaned: AtomicBool::new(false),
            refused: Mutex::new(None),
            told: AtomicBool::new(false),
            budget: SpillBudget::new(DEFAULT_SPILL_BUDGET),
        }
    }

    /// Makes `.ader/tmp/run-<token>` relative to the held root descriptor, never by path, so the
    /// task's files are made where teardown will look even if the project was renamed and
    /// something else put in its place since the task began.
    fn create_dir(&self) -> io::Result<TaskDir> {
        let root = self.root_fd.as_ref().map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
        let name = format!("run-{}", unpredictable_token());
        // Another task may remove the empty parent between mkdir calls: once more from the top.
        let made = match self.make_task_dir(root, &name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.make_task_dir(root, &name)?,
            made => made?,
        };
        Ok(TaskDir { path: spill_dir(&self.root).join(&name), fd: Arc::new(made) })
    }

    fn make_task_dir(&self, root: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
        let ader = ensure_state_dir_at(root)?;
        let tmp = ensure_dir_at(&ader, "tmp")?;
        // Where teardown will not go, nothing is made: it would be left behind.
        let local = |fd: &OwnedFd| {
            crate::teardown::same_place(root, fd).then_some(()).ok_or_else(|| {
                io::Error::other(format!("{STATE_DIR}/tmp is on another file system or a mount point"))
            })
        };
        local(&tmp)?;
        mkdirat(&tmp, name, Mode::from_raw_mode(0o700))?;
        let task = openat(&tmp, name, dir_flags(), Mode::empty())?;
        if let Err(e) = local(&task) {
            let _ = unlinkat(&tmp, name, AtFlags::REMOVEDIR);
            return Err(e);
        }
        Ok(task)
    }

    pub fn path(&self) -> io::Result<&Path> {
        let dir = self
            .dir
            .get_or_init(|| self.create_dir())
            .as_ref()
            .map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
        for path in dir.path.ancestors().take(3) {
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid spill directory"));
            }
        }
        Ok(&dir.path)
    }

    /// The task's directory as a descriptor, for writers that create files in it.
    pub fn dir_fd(&self) -> io::Result<Arc<OwnedFd>> {
        Ok(self.target()?.1)
    }

    /// The directory's name and its descriptor from one look, for a writer that must make its
    /// files through the descriptor and show the name. A refusal is remembered and reported once
    /// by the next [`TaskSpills::cleanup`]: the writer then has nowhere to put its files, and
    /// that must not pass unseen.
    pub fn target(&self) -> io::Result<(PathBuf, Arc<OwnedFd>)> {
        let found = self.path().map(|path| path.to_owned()).and_then(|path| match self.dir.get() {
            Some(Ok(dir)) => {
                // The name must still lead to the directory the descriptor is of: a path that names
                // another one would be shown for files that went elsewhere.
                let named = fs::symlink_metadata(&path)?;
                let held = rustix::fs::fstat(&*dir.fd)?;
                #[allow(clippy::unnecessary_cast)]
                let same = named.dev() == held.st_dev as u64 && named.ino() == held.st_ino as u64;
                if same {
                    Ok((path, dir.fd.clone()))
                } else {
                    Err(io::Error::other("the spill directory was replaced"))
                }
            }
            _ => Err(io::Error::other("no spill directory")),
        });
        if let Err(e) = &found {
            let mut refused = self.refused.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            refused.get_or_insert_with(|| format!("no spill directory was available to this task: {e}"));
        }
        found
    }

    /// Whoever runs the task has said that `.ader` cannot be used: no cleanup says it again.
    pub fn refusal_is_told(&self) {
        self.told.store(true, Ordering::SeqCst);
    }

    /// The project root descriptor held since the task began.
    pub(crate) fn root_fd(&self) -> Option<&OwnedFd> {
        self.root_fd.as_ref().ok()
    }

    /// Return only project-relative names of files directly in this task's directory.
    pub fn relative_path(&self, path: &Path) -> Option<PathBuf> {
        let dir = &self.dir.get()?.as_ref().ok()?.path;
        if path.parent()? != dir {
            return None;
        }
        Some(path.strip_prefix(&self.root).ok()?.to_owned())
    }

    pub fn create_file(&self) -> io::Result<(File, String)> {
        let path = self.path()?.join(format!("out-{}.txt", unpredictable_token()));
        let dir = self.dir_fd()?;
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let name = path.file_name().ok_or_else(|| io::Error::other("invalid spill file path"))?;
        let file = File::from(openat(&*dir, name, flags | OFlags::NONBLOCK, Mode::from_raw_mode(0o600))?);
        let rel = self.relative_path(&path).ok_or_else(|| io::Error::other("invalid spill file path"))?;
        Ok((file, rel.to_string_lossy().into_owned()))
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
        let (Some(_), Some(Ok(dir)), Some(name)) =
            (self.relative_path(&path), self.dir.get(), path.file_name())
        else {
            return false;
        };
        let Ok(ours) = file.metadata() else { return false };
        // Through the task directory's descriptor: the name is looked up where the file was made.
        // The widths of `st_dev` and `st_ino` differ between systems.
        #[allow(clippy::unnecessary_cast)]
        let same =
            |named: &rustix::fs::Stat| named.st_dev as u64 == ours.dev() && named.st_ino as u64 == ours.ino();
        match statat(&*dir.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(named) if same(&named) => {}
            _ => return false,
        }
        unlinkat(&*dir.fd, name, AtFlags::empty()).is_ok()
            && file.metadata().is_ok_and(|after| after.nlink() == 0)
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

impl TaskSpills {
    /// Removes the task directory with everything in it, whatever a script put there; once, later
    /// calls return nothing. The directory is scratch space and nothing outside it is touched: the
    /// walk is anchored to directory descriptors (see [`crate::teardown`]), so a link swapped in
    /// for `.ader` or `.ader/tmp` while it runs leads nowhere, and links inside are removed as
    /// links. Directories without owner access are made accessible first. What still could not be
    /// removed is returned, one line each, for the caller to report.
    pub fn cleanup(&self) -> Vec<String> {
        self.cleanup_with(&|text| text.to_owned())
    }

    /// [`TaskSpills::cleanup`] with `redact` applied to every path in a diagnostic, before it is
    /// shortened.
    pub fn cleanup_with(&self, redact: &dyn Fn(&str) -> String) -> Vec<String> {
        let refused = self.refused.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        let refused = refused.filter(|_| !self.told.load(Ordering::SeqCst));
        let mut problems: Vec<String> = refused.into_iter().map(|why| redact(&why)).collect();
        problems.extend(self.remove_all(redact));
        problems
    }

    fn remove_all(&self, redact: &dyn Fn(&str) -> String) -> Vec<String> {
        // Not initialized for a task that never used it: nothing is done, and a later call, after
        // the first file, still removes it.
        let Some(Ok(dir)) = self.dir.get() else { return Vec::new() };
        if self.cleaned.swap(true, Ordering::SeqCst) {
            return Vec::new();
        }
        let Some(name) = dir.path.file_name() else { return Vec::new() };
        match &self.root_fd {
            Ok(root) => crate::teardown::remove_task_dir(root, name, &dir.fd, redact),
            Err(e) => vec![redact(&e.to_string())],
        }
    }
}

impl Drop for TaskSpills {
    fn drop(&mut self) {
        // The owner of the task reports what is left through `cleanup` before this; whoever does
        // not has stderr.
        for problem in self.cleanup() {
            // A failing stderr must not turn a warning into a panic out of `Drop`.
            let _ = writeln!(io::stderr(), "ader: cleaning up the task's output files: {problem}");
        }
    }
}

/// Opens (making it if need be) `.ader` relative to the project root descriptor, on the project's
/// own file system, with the `.gitignore` a fresh one gets so ader's files never show up as changes
/// in the user's repository. Nothing is resolved by path.
pub(crate) fn ensure_state_dir_at(root: &OwnedFd) -> io::Result<OwnedFd> {
    let home =
        crate::teardown::place_of(root).ok_or_else(|| io::Error::other("cannot look at the project root"))?;
    ensure_state_dir_in(root, home)
}

/// [`ensure_state_dir_at`] for a caller that knows the project root's place already.
pub(crate) fn ensure_state_dir_in(root: &OwnedFd, home: crate::teardown::Place) -> io::Result<OwnedFd> {
    let ader = ensure_dir_at(root, STATE_DIR)?;
    if crate::teardown::place_of(&ader) != Some(home) {
        return Err(io::Error::other(format!("{STATE_DIR} is on another file system or a mount point")));
    }
    let ignore = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(&ader, ".gitignore", ignore, Mode::from_raw_mode(0o666)) {
        Ok(fd) => File::from(fd).write_all(b"*\n")?,
        Err(rustix::io::Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(ader)
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Opens `name` in `parent` as a directory, making it (mode 0700) if it is missing; a link or a
/// file in its place is refused, so ader never writes through a link a script planted.
fn ensure_dir_at(parent: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    let open = || {
        openat(parent, name, dir_flags(), Mode::empty()).map_err(|e| match e {
            rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} exists but is a symlink or not a directory"),
            ),
            e => e.into(),
        })
    };
    // The common case is a directory that is there: one call, no attempt to make it.
    match open() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        result => return result,
    }
    match mkdirat(parent, name, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    open()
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

    /// rustix has no `mknodat` on macOS; the `mkfifo` program exists on every Unix we support.
    fn make_fifo(path: impl AsRef<Path>) -> std::io::Result<()> {
        let status = std::process::Command::new("mkfifo").arg("-m").arg("600").arg(path.as_ref()).status()?;
        status.success().then_some(()).ok_or_else(|| std::io::Error::other("mkfifo failed"))
    }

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
        make_fifo(&fifo).unwrap();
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
        make_fifo(dir.path().join(".ader/.gitignore")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let root = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(state_dir(&root).is_ok());
        });
        assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).expect("state_dir blocked"));
    }
}
