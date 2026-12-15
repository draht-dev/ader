//! Undoing what a native-backend program did to directory permissions before the post-call
//! cleanup runs. A program that planted protected names can `chmod 000` the directory that holds
//! them (or a parent); the cleanup could then neither list nor empty it.
//!
//! Only directories inside the write roots that belong to the running user are touched, and only
//! their owner bits. Every step is relative to a descriptor opened with `O_NOFOLLOW`: a symlink
//! is never followed, and the mode is changed through the descriptor (`/proc/self/fd`), not
//! through a path that could be swapped in between.

use std::fs;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{fstat, openat, Dir, Mode, OFlags, CWD};
use rustix::process::geteuid;

/// An `O_PATH` descriptor needs no permission on the directory itself, only search on its parent.
fn path_flags() -> OFlags {
    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// A directory whose owner bits were missing, with the mode it had.
pub struct Closed {
    path: PathBuf,
    mode: u32,
}

fn set_mode(dir: &impl AsFd, mode: u32) -> std::io::Result<()> {
    let magic = format!("/proc/self/fd/{}", dir.as_fd().as_raw_fd());
    fs::set_permissions(magic, fs::Permissions::from_mode(mode))
}

/// Gives the owner read, write and search permission on every directory below `roots` (and the
/// roots themselves) that lacks it, looking at no more than `budget` entries. Returns what it
/// changed, for [`close_again`]. What cannot be opened up is left to the caller's search, which
/// fails on it.
pub fn open_up(roots: &[PathBuf], budget: usize) -> Vec<Closed> {
    let mut closed = Vec::new();
    let mut left = budget;
    for root in roots {
        if let Ok(fd) = openat(CWD, root, path_flags(), Mode::empty()) {
            descend(&fd, root, &mut closed, &mut left);
        }
    }
    closed
}

fn descend(dir: &OwnedFd, path: &Path, closed: &mut Vec<Closed>, left: &mut usize) {
    let Ok(stat) = fstat(dir) else { return };
    if stat.st_uid != geteuid().as_raw() {
        return;
    }
    let mode = stat.st_mode & 0o7777;
    if mode & 0o700 != 0o700 {
        if set_mode(dir, mode | 0o700).is_err() {
            return;
        }
        closed.push(Closed { path: path.to_owned(), mode });
    }
    let Ok(listing) = openat(dir, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
    else {
        return;
    };
    // Names first, so that one descriptor per level stays open, not two.
    let names: Vec<Vec<u8>> = Dir::new(listing)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_bytes().to_vec())
                .filter(|n| n != b"." && n != b"..")
                .collect()
        })
        .unwrap_or_default();
    for name in names {
        if *left == 0 {
            return;
        }
        *left -= 1;
        let child = std::ffi::OsStr::from_bytes(&name);
        // Not a directory, or a symlink: the open fails and nothing happens.
        if let Ok(fd) = openat(dir, child, path_flags(), Mode::empty()) {
            descend(&fd, &path.join(child), closed, left);
        }
    }
}

/// Puts back the modes [`open_up`] changed, children before parents, so that the program's own
/// permission changes (and any read-only directory the project had) are what the user is left with.
pub fn close_again(closed: Vec<Closed>) {
    for Closed { path, mode } in closed.into_iter().rev() {
        if let Ok(fd) = openat(CWD, &path, path_flags(), Mode::empty()) {
            if fstat(&fd).is_ok_and(|s| s.st_uid == geteuid().as_raw()) {
                let _ = set_mode(&fd, mode);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn set(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn closed_directories_are_opened_for_the_search_and_put_back_afterwards() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        fs::create_dir(root.join("a/d")).unwrap();
        fs::write(root.join("a/b/c/HEAD"), "x").unwrap();
        set(&root.join("a/b/c"), 0o000);
        set(&root.join("a/b"), 0o500);
        set(&root.join("a/d"), 0o044);
        let closed = open_up(std::slice::from_ref(&root), 1000);
        assert_eq!(closed.len(), 3);
        assert!(root.join("a/b/c/HEAD").exists(), "everything is reachable now");
        close_again(closed);
        assert_eq!(
            [mode(&root.join("a/d")), mode(&root.join("a/b")), mode(&root.join("a/b/c"))],
            [0o044, 0o500, 0o000]
        );
        // Let the temporary directory be deleted.
        set(&root.join("a/d"), 0o700);
        set(&root.join("a/b"), 0o700);
        set(&root.join("a/b/c"), 0o700);
    }

    #[test]
    fn a_symlink_is_never_followed_and_directories_outside_the_roots_are_left_alone() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        fs::create_dir(outside.path().join("closed")).unwrap();
        set(&outside.path().join("closed"), 0o000);
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        symlink(outside.path().join("closed"), root.join("link")).unwrap();
        symlink(outside.path(), root.join("up")).unwrap();
        assert!(open_up(std::slice::from_ref(&root), 1000).is_empty());
        assert_eq!(mode(&outside.path().join("closed")), 0o000);
        set(&outside.path().join("closed"), 0o700);
    }
}
