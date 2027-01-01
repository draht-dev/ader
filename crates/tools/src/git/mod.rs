//! Programs that commit (draht-dev/ader#53), with `[sandbox] git = "commit"` and under bubblewrap.
//!
//! A program changes the repository in an overlay of its own, next to the one of the project. What it left there is not
//! copied: a configuration, a hook or an index can make Git run something or hide a change outside the sandbox later.
//! ader refuses what is not a commit, a branch, a new tag, the index or an open merge, and lets Git take over the rest.

mod filters;
mod ignored;
mod index;
mod look;
mod process;
mod repo;
mod settings;
mod take;
mod unseen;
pub mod version;

use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use ignored::ignored;
pub use process::Runner;
pub use repo::Repositories;
pub use settings::{environment, write, UserSettings};
pub use take::{Moved, Take};
pub use unseen::unseen;

use crate::seen::SeenFiles;
use crate::stage::{CollectError, Stop};

/// Of a word of the command, in the log of the references.
const MAX_WORD: usize = 40;

/// Why nothing of a call is taken over. The repository is as it was.
#[derive(Debug)]
pub enum Halt {
    Stop(Stop),
    Refused(Vec<Refusal>),
    /// Somebody else was at work in the repository: where, and what they did.
    Theirs(Vec<(PathBuf, String)>),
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
    /// Each folder of the project that is staged, and what the program changed in it.
    pub files: Vec<(PathBuf, PathBuf)>,
    pub runner: Runner,
    /// What the log of the references says about the call.
    pub why: String,
    /// The user signs commits.
    pub signs: bool,
    /// With the objects that earlier calls stored.
    pub seen: Arc<SeenFiles>,
}

impl Staged {
    /// Whether the program changed anything in the repository.
    pub fn touched(&self) -> bool {
        self.upper.read_dir().map_or(true, |mut entries| entries.next().is_some())
    }
}

/// What to write into the log of the references about a call of `program`.
pub fn log_message(program: &str, args: &[String]) -> String {
    let words = [program].into_iter().chain(args.first().map(String::as_str)).map(|word| {
        let shown = word.chars().map(|c| if c.is_control() { ' ' } else { c });
        shown.take(MAX_WORD).collect::<String>()
    });
    format!("ader: {}", words.collect::<Vec<_>>().join(" "))
}

/// The settings of the repository and of every other one in its folder stay as they are, whatever the search for
/// protected paths says about them.
pub fn read_only<'a>(repos: &'a Repositories, protected: impl Iterator<Item = &'a Path>) -> Vec<PathBuf> {
    let settings = protected.filter(|path| !repos.holds_state(path)).map(Path::to_owned);
    settings.chain(repos.fixed.iter().cloned()).collect()
}
