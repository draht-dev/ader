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
    warning: Option<String>,
}

impl Index {
    fn lock(&self) -> MutexGuard<'_, Option<Search>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn ensure(&self, sb: &Sandbox, ctx: &CallContext<'_>, function: &str) -> Result<(), HostError> {
        if sb.write_roots().is_empty() || self.lock().is_some() {
            return Ok(());
        }
        let check = || match lock_refusal(ctx) {
            Some(why) => Err(not_started(function, why)),
            None => Ok(()),
        };
        let found = search(sb, check)?;
        check()?;
        *self.lock() = Some(found);
        Ok(())
    }

    pub fn directories(&self) -> BTreeSet<PathBuf> {
        self.lock().as_ref().map(|s| s.dirs.clone()).unwrap_or_default()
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

// A concurrent build can remove entries. A denied lookup cannot yield a usable repository
// for this user, but a directory without list permission may still be searchable by name.
fn available<T>(result: io::Result<T>) -> Result<Option<T>, HostError> {
    use io::ErrorKind::{NotADirectory, NotFound, PermissionDenied};
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if matches!(e.kind(), NotFound | NotADirectory | PermissionDenied) => Ok(None),
        Err(_) => Err(gitconfig::refused("cannot examine a directory entry").into()),
    }
}

fn search(sb: &Sandbox, check: impl Fn() -> Result<(), HostError>) -> Result<Search, HostError> {
    let mut found = Search::default();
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
    // Start the project and every write root together, even deeply nested write roots.
    // Finish them breadth-first before spending any of the remaining budget on read roots.
    for batch in [roots, reads] {
        let mut queue = VecDeque::new();
        for root in batch {
            if seeded.insert(root) && available(fs::symlink_metadata(root))?.is_some_and(|m| m.is_dir()) {
                queue.push_back((root.to_owned(), root));
            }
        }
        while let Some((dir, root)) = queue.pop_front() {
            check()?;
            let Some(entries) = available(fs::read_dir(&dir))? else {
                if available(fs::symlink_metadata(dir.join(".git")))?.is_some() {
                    found.dirs.insert(dir);
                }
                continue;
            };
            for entry in entries {
                if left == 0 {
                    found.warning = Some(format!(
                        "Git repository search reached {} entries. Search incomplete under {}. \
                         Hooks or includes of unvisited repositories may be writable.",
                        sb.index_limit,
                        root.display()
                    ));
                    return Ok(found);
                }
                left -= 1;
                if left.is_multiple_of(128) {
                    check()?;
                }
                let Some(entry) = available(entry)? else { continue };
                let name = entry.file_name();
                if name.eq_ignore_ascii_case(".git") {
                    found.dirs.insert(dir.clone());
                } else if !name.eq_ignore_ascii_case(".ader")
                    && available(entry.file_type())?.is_some_and(|t| t.is_dir())
                {
                    let path = entry.path();
                    if !seeded.contains(path.as_path()) {
                        queue.push_back((path, root));
                    }
                }
            }
        }
    }
    Ok(found)
}
