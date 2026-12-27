//! Programs that commit (draht-dev/ader#53), with `[sandbox] git = "commit"` and under bubblewrap.
//!
//! A program changes the repository in an overlay of its own, next to the one of the project. What it left there is not
//! copied: a configuration, a hook or an index can make Git run something or hide a change outside the sandbox later.
//! ader refuses what is not a commit, a branch, a new tag, the index or an open merge, and lets Git take over the rest.

mod index;
mod look;
mod process;
mod repo;
mod settings;

use std::path::{Path, PathBuf};

pub use process::{Alive, Runner};
pub use repo::Repositories;
pub use settings::{environment, write, UserSettings};

use crate::stage::{self, Before, CollectError, Stop};
use process::Git;

/// Why nothing of a call is taken over. The repository is as it was.
#[derive(Debug)]
pub enum Halt {
    Stop(Stop),
    Refused(Vec<Refusal>),
    Failed(String),
}

impl Halt {
    /// A thread that asked Git something panicked.
    fn broken() -> Self {
        Self::Failed("cannot read the repository".into())
    }
}

impl From<Stop> for Halt {
    fn from(stop: Stop) -> Self {
        Self::Stop(stop)
    }
}

impl From<CollectError> for Halt {
    fn from(e: CollectError) -> Self {
        match e {
            CollectError::Stop(stop) => Self::Stop(stop),
            CollectError::Io(e) => {
                Self::Failed(format!("cannot read the staged changes of the repository: {e}"))
            }
        }
    }
}

/// A change that stays out of the repository.
#[derive(Debug, Clone)]
pub struct Refusal {
    /// A file, or the name of a reference.
    pub path: PathBuf,
    pub why: String,
    /// What can be done instead.
    pub instead: &'static str,
}

impl Refusal {
    fn new(path: &Path, why: &str, instead: &'static str) -> Self {
        Self { path: path.to_owned(), why: why.to_owned(), instead }
    }
}

/// The repository's part of a call.
pub struct Staged {
    pub repos: Repositories,
    /// What the program changed below [`Repositories::top`].
    pub upper: PathBuf,
    pub runner: Runner,
}

impl Staged {
    /// Whether the program changed anything in the repository.
    pub fn touched(&self) -> bool {
        self.upper.read_dir().map_or(true, |mut entries| entries.next().is_some())
    }

    /// Looks at what the program changed. An error if any of it is not to be taken over.
    pub fn check(&self, before: &Before, alive: Alive<'_>) -> Result<(), Halt> {
        if !self.touched() {
            return Ok(());
        }
        let found = stage::collect(&self.repos.top, &self.upper, before, alive)?;
        let git = Git::new(&self.runner, &self.repos.top, &self.upper, alive)
            .map_err(|e| Halt::Failed(format!("cannot run git: {e}")))?;
        let plans = self.look(&found, &git)?;
        if plans.is_empty() {
            return Ok(());
        }
        Err(Halt::Refused(vec![Refusal::new(
            &self.repos.top,
            "protected",
            "Leave the changes in the working tree.",
        )]))
    }
}

/// The settings of the repository and of every other one in its folder stay as they are, whatever the search for
/// protected paths says about them.
pub fn read_only<'a>(repos: &'a Repositories, protected: impl Iterator<Item = &'a Path>) -> Vec<PathBuf> {
    let settings = protected.filter(|path| !repos.holds_state(path)).map(Path::to_owned);
    settings.chain(repos.fixed.iter().cloned()).collect()
}
