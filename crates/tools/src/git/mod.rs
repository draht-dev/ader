//! Programs that commit (draht-dev/ader#53), with `[sandbox] git = "commit"` and under bubblewrap.
//!
//! A program changes the repository in an overlay of its own, next to the one of the project. What it left there is not
//! copied: a configuration, a hook or an index can make Git run something or hide a change outside the sandbox later.
//! ader refuses what is not a commit, a branch, a new tag, the index or an open merge, and lets Git take over the rest.

mod repo;
mod settings;

use std::path::{Path, PathBuf};

pub use repo::Repositories;
pub use settings::{environment, write, UserSettings};

use crate::stage::{self, Before, CollectError, Stop};

/// The repository's part of a call.
pub struct Staged {
    pub repos: Repositories,
    /// What the program changed below [`Repositories::top`].
    pub upper: PathBuf,
}

impl Staged {
    /// What the program changed that nothing takes over.
    pub fn refused(
        &self,
        before: &Before,
        alive: &dyn Fn() -> Result<(), Stop>,
    ) -> Result<Vec<(PathBuf, String)>, CollectError> {
        let found = stage::collect(&self.repos.top, &self.upper, before, alive)?;
        let changed = found.changes.into_iter().map(|change| (change.path, "protected".to_owned()));
        Ok(changed.chain(found.unsupported).collect())
    }

    /// Whether the program changed anything in the repository.
    pub fn touched(&self) -> bool {
        self.upper.read_dir().map_or(true, |mut entries| entries.next().is_some())
    }
}

/// The settings of the repository and of every other one in its folder stay as they are, whatever the search for
/// protected paths says about them.
pub fn read_only<'a>(repos: &'a Repositories, protected: impl Iterator<Item = &'a Path>) -> Vec<PathBuf> {
    protected
        .filter(|path| !repos.holds_state(path))
        .map(Path::to_owned)
        .chain(repos.fixed.iter().cloned())
        .collect()
}
