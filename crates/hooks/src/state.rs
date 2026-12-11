//! ader's own files inside a project: `<project>/.ader/`.

use std::collections::hash_map::RandomState;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const STATE_DIR: &str = ".ader";

/// Where `exec` and truncation put output that did not fit in a result. The agent loop
/// deletes it at the end of a task.
pub fn spill_dir(project_root: &Path) -> PathBuf {
    project_root.join(STATE_DIR).join("tmp")
}

/// `<project>/.ader/`, created if missing. Refuses a symlink or a non-directory in its place,
/// so ader never writes through a link a script planted. A fresh directory gets a `.gitignore`
/// with `*`, so ader's files never show up as changes in the user's repository.
pub fn state_dir(project_root: &Path) -> io::Result<PathBuf> {
    let dir = project_root.join(STATE_DIR);
    ensure_dir(&dir, 0o755)?;
    match OpenOptions::new().write(true).create_new(true).open(dir.join(".gitignore")) {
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
    let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(&name))?;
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
}
