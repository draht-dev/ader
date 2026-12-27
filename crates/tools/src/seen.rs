//! File versions seen by one conversation, and the Git objects its programs stored. The project lock already serializes
//! changes in this host. A short directory lock also coordinates separate runs.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::hash::{DefaultHasher, Hasher};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ader_engine::HostError;
use ader_hooks::{open_regular, Violation, ViolationKind};
use rustix::fs::{flock, FlockOperation, OFlags};
use rustix::io::Errno;

#[derive(Debug, Default)]
pub struct SeenFiles {
    /// The versions scripts read or wrote, keyed by the paths resolved by the sandbox.
    files: Mutex<HashMap<PathBuf, Version>>,
    /// The names of all objects that ader stored for programs, by the folder of the user's repository.
    stored: Mutex<HashMap<PathBuf, HashSet<String>>>,
}

#[derive(Debug, Clone, Copy)]
struct Version {
    stamp: Option<Stamp>,
    whole: Option<(u64, u64)>, // byte count and hash before redaction
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

fn stamp(m: &Metadata) -> Stamp {
    Stamp {
        dev: m.dev(),
        ino: m.ino(),
        len: m.len(),
        mtime: (m.mtime(), m.mtime_nsec()),
        ctime: (m.ctime(), m.ctime_nsec()),
    }
}

fn fingerprint(bytes: &[u8]) -> (u64, u64) {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    (bytes.len() as u64, hasher.finish())
}

impl SeenFiles {
    fn files(&self) -> MutexGuard<'_, HashMap<PathBuf, Version>> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn stored(&self) -> MutexGuard<'_, HashMap<PathBuf, HashSet<String>>> {
        self.stored.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn whole(&self, path: &Path, meta: Option<&Metadata>, bytes: &[u8]) {
        let version = Version { stamp: meta.map(stamp), whole: Some(fingerprint(bytes)) };
        self.files().insert(path.to_owned(), version);
    }

    pub(crate) fn part(&self, path: &Path, meta: &Metadata, limit: u64) {
        let part = Version { stamp: Some(stamp(meta)), whole: None };
        // Keep a known hash. A glimpse of a different version only supersedes
        // what was seen when a whole read would be impossible.
        let mut files = self.files();
        let old = files.entry(path.to_owned()).or_insert(part);
        if meta.len() > limit && old.stamp != part.stamp {
            *old = part;
        }
    }

    pub(crate) fn check(
        &self,
        function: &str,
        path: &Path,
        shown: &str,
        meta: Option<&Metadata>,
    ) -> Result<(), HostError> {
        let Some(old) = self.files().get(path).copied() else { return Ok(()) };
        let current;
        let meta = if let Some(meta) = meta {
            meta
        } else {
            current = match fs::symlink_metadata(path) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(HostError::new(format!("{function}: cannot check `{shown}`: {e}"))),
            };
            &current
        };
        if !meta.is_file() || old.stamp == Some(stamp(meta)) {
            return Ok(());
        }
        if old
            .whole
            .is_some_and(|(len, hash)| len == meta.len() && same_bytes(path, len, hash).unwrap_or(false))
        {
            return Ok(());
        }
        Err(Violation {
            kind: ViolationKind::Changed,
            rule: function.into(),
            limit: None,
            used: None,
            message: format!("`{shown}` changed since the last read or write. {function} left it unchanged."),
            hint: "Someone else may be working on this file. Read the whole file again with \
                   tools.fs.read, a part is not enough, and apply your edit to what is there now."
                .into(),
        }
        .into())
    }

    pub(crate) fn removed(&self, path: &Path) {
        self.files().remove(path);
    }

    pub(crate) fn renamed(&self, from: &Path, to: &Path, source: &Metadata) {
        let mut files = self.files();
        if source.is_dir() {
            *files = std::mem::take(&mut *files)
                .into_iter()
                .filter_map(|(path, version)| {
                    if let Ok(rest) = path.strip_prefix(from) {
                        Some((to.join(rest), version))
                    } else if path.starts_with(to) {
                        None
                    } else {
                        Some((path, version))
                    }
                })
                .collect();
            return;
        }
        let Some(mut version) = files.remove(from) else {
            files.remove(to);
            return;
        };
        // A rename can change ctime. Only carry that change forward if
        // this was still the file we saw, including for a partial read.
        let before = stamp(source);
        if version.stamp == Some(before) {
            if let Ok(meta) = fs::symlink_metadata(to) {
                let now = stamp(&meta);
                if now == (Stamp { ctime: now.ctime, ..before }) {
                    version.stamp = Some(now);
                }
            }
        }
        files.insert(to.to_owned(), version);
    }
}

fn same_bytes(path: &Path, len: u64, hash: u64) -> io::Result<bool> {
    let file = open_regular(OpenOptions::new().read(true), path)?;
    let mut bytes = Vec::new();
    file.take(len + 1).read_to_end(&mut bytes)?;
    Ok(fingerprint(&bytes) == (len, hash))
}

/// Lock the destination directory even when two runs have different roots.
/// A program may hold the lock indefinitely, or the mount may lack flock.
pub fn lock_parent(path: &Path) -> Option<File> {
    open_parent(path).filter(lock)
}

pub fn open_parent(path: &Path) -> Option<File> {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW;
    OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(path.parent()?).ok()
}

/// Waits for the lock of the open directory `dir`. Says whether it has it.
pub fn lock(dir: &File) -> bool {
    let until = Instant::now() + Duration::from_millis(if cfg!(test) { 10_000 } else { 200 });
    loop {
        match flock(dir, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return true,
            Err(Errno::AGAIN) if Instant::now() < until => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => return false,
        }
    }
}
