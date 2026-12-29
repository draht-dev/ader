//! Once per task, find the directories whose Git settings a change must check.
//! The exclusive project lock serializes discovery, use and successful renames.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use ader_engine::{CallContext, HostError};

use crate::paths::Sandbox;
use crate::{gitconfig, lock_refusal, not_started};

#[derive(Default)]
pub struct Index(Mutex<Option<Search>>);

#[derive(Default)]
struct Search {
    dirs: BTreeSet<PathBuf>,
    /// The directories in the project or a write root that could not be searched, because they are closed to their owner.
    closed: BTreeSet<PathBuf>,
    warning: Option<String>,
}

impl Index {
    fn lock(&self) -> MutexGuard<'_, Option<Search>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn ensure(&self, sb: &Sandbox, ctx: &CallContext<'_>, function: &str) -> Result<(), HostError> {
        // What was closed can be open now, and nobody knows the repositories in it.
        let done = |search: &Search| search.closed.iter().all(|dir| gitconfig::is_closed(dir));
        if sb.write_roots().is_empty() || self.lock().as_ref().is_some_and(done) {
            return Ok(());
        }
        let check = || match lock_refusal(ctx) {
            Some(why) => Err(not_started(function, why)),
            None => Ok(()),
        };
        let closed = self.lock().as_ref().map(|search| search.closed.clone()).unwrap_or_default();
        let mut found = search(sb, &closed, check)?;
        check()?;
        let mut known = self.lock();
        // Another directory can have been closed since the last search.
        found.dirs.extend(known.take().into_iter().flat_map(|before| before.dirs));
        *known = Some(found);
        Ok(())
    }

    pub fn directories(&self) -> BTreeSet<PathBuf> {
        self.lock().as_ref().map(|s| s.dirs.clone()).unwrap_or_default()
    }

    /// A directory that a program can have closed, so that nobody sees the repositories in it.
    pub fn closed(&self) -> Option<PathBuf> {
        self.lock().as_ref()?.closed.first().cloned()
    }

    pub fn renamed(&self, from: &Path, to: &Path) {
        if let Some(search) = self.lock().as_mut() {
            search.dirs = std::mem::take(&mut search.dirs)
                .into_iter()
                .map(|dir| match dir.strip_prefix(from) {
                    Ok(suffix) => to.join(suffix),
                    Err(_) => dir,
                })
                .collect();
        }
    }

    pub fn take_warning(&self) -> Option<String> {
        self.lock().as_mut()?.warning.take()
    }
}

impl Search {
    // A concurrent build can remove entries. What this user may not look into is passed over, and
    // the directories that a program can have closed are remembered. A directory without list
    // permission may still be searchable by name.
    fn available<T>(
        &mut self,
        sb: &Sandbox,
        dir: &Path,
        result: io::Result<T>,
    ) -> Result<Option<T>, HostError> {
        use io::ErrorKind::{NotADirectory, NotFound, PermissionDenied};
        match result {
            Ok(value) => Ok(Some(value)),
            Err(e) if matches!(e.kind(), NotFound | NotADirectory | PermissionDenied) => {
                // In a home directory, for one, they are common.
                if dir.starts_with(sb.root()) || sb.write_roots().iter().any(|root| dir.starts_with(root)) {
                    self.closed.extend(gitconfig::closed_to_owner(&e, dir));
                }
                Ok(None)
            }
            Err(_) => Err(gitconfig::refused("cannot examine a directory entry").into()),
        }
    }
}

/// `closed` is what the last search could not look into.
fn search(
    sb: &Sandbox,
    closed: &BTreeSet<PathBuf>,
    check: impl Fn() -> Result<(), HostError>,
) -> Result<Search, HostError> {
    // This search can reach its limit before it gets to them.
    let still = closed.iter().filter(|dir| gitconfig::is_closed(dir)).cloned().collect();
    let mut found = Search { closed: still, ..Search::default() };
    let mut notices = Vec::new();
    let mut left = sb.index_limit;
    let mut roots = vec![sb.root()];
    roots.extend(sb.write_roots().iter().map(PathBuf::as_path));
    let reads = sb
        .read_roots()
        .iter()
        .map(PathBuf::as_path)
        .filter(|read| !roots.iter().any(|root| read.starts_with(root)))
        .collect();
    let mut seeded = BTreeSet::new();
    // Nobody has seen what was closed, while the rest is known from the last search.
    let unseen = closed.iter().map(PathBuf::as_path).collect();
    // Start the project and every write root together, even deeply nested write roots.
    // Finish them breadth-first before spending any of the remaining budget on read roots.
    'all: for batch in [unseen, roots, reads] {
        let mut queue = VecDeque::new();
        for root in batch {
            if seeded.insert(root)
                && found.available(sb, root, fs::symlink_metadata(root))?.is_some_and(|m| m.is_dir())
            {
                queue.push_back((root.to_owned(), root));
            }
        }
        while let Some((dir, root)) = queue.pop_front() {
            check()?;
            let Some(entries) = found.available(sb, &dir, fs::read_dir(&dir))? else {
                if found.available(sb, &dir, fs::symlink_metadata(dir.join(".git")))?.is_some() {
                    found.dirs.insert(dir);
                }
                continue;
            };
            for entry in entries {
                if left == 0 {
                    notices.push(format!(
                        "Git repository search reached {} entries. Search incomplete under {}. \
                         Hooks or includes of unvisited repositories may be writable.",
                        sb.index_limit,
                        root.display()
                    ));
                    break 'all;
                }
                left -= 1;
                if left.is_multiple_of(128) {
                    check()?;
                }
                let Some(entry) = found.available(sb, &dir, entry)? else { continue };
                let name = entry.file_name();
                if name.eq_ignore_ascii_case(".git") {
                    found.dirs.insert(dir.clone());
                } else if !name.eq_ignore_ascii_case(".ader")
                    && found.available(sb, &dir, entry.file_type())?.is_some_and(|t| t.is_dir())
                {
                    let path = entry.path();
                    if !seeded.contains(path.as_path()) {
                        queue.push_back((path, root));
                    }
                }
            }
        }
    }
    if let Some(dir) = found.closed.first() {
        notices.push(format!(
            "Git repository search could not look into {}, which is closed to its owner. \
             Hooks or includes of repositories in it may be writable.",
            dir.display()
        ));
    }
    found.warning = (!notices.is_empty()).then(|| notices.join(" "));
    Ok(found)
}
