//! ader's own files inside a project: `<project>/.ader/`.

use std::collections::hash_map::RandomState;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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

/// Where `exec` and truncation put output that did not fit in a result. The agent loop
/// deletes it at the end of a task.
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

/// A new, empty, owner-only file in [`spill_dir`] with an unpredictable name. Returns it with
/// its path relative to the project root (with `/` separators), which a script can pass to
/// `fs.read`.
pub fn create_spill_file(project_root: &Path) -> io::Result<(File, String)> {
    state_dir(project_root)?;
    let dir = spill_dir(project_root);
    ensure_dir(&dir, 0o700)?;
    let name = format!("out-{}.txt", unpredictable_token());
    // `create_new` fails on an existing path, including a symlink, so nothing is followed.
    let file = open_regular(OpenOptions::new().write(true).create_new(true).mode(0o600), &dir.join(&name))?;
    Ok((file, format!("{STATE_DIR}/tmp/{name}")))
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
        let (_a, rel_a) = create_spill_file(dir.path()).unwrap();
        let (_b, rel_b) = create_spill_file(dir.path()).unwrap();
        assert_ne!(rel_a, rel_b);
        assert!(rel_a.starts_with(".ader/tmp/out-"), "{rel_a}");
        let mode = fs::metadata(dir.path().join(&rel_a)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(spill_dir(dir.path())).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn spill_dir_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".ader")).unwrap();
        symlink(elsewhere.path(), spill_dir(dir.path())).unwrap();
        assert!(create_spill_file(dir.path()).is_err());
        assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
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
