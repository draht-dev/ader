//! Which repository programs may commit to, and what in its folder stays read-only.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::paths::Sandbox;

/// What programs never change in the folder of a repository: what Git runs, reads its settings from or takes objects
/// from, what belongs to a remote, and other checkouts. Git also marks a pack as used when it finds an object there, and
/// that alone would copy the whole pack into the overlay.
const FIXED: [&str; 14] = [
    "config",
    "config.worktree",
    "hooks",
    "info",
    "commondir",
    "gitdir",
    "objects/info",
    "objects/pack",
    "shallow",
    "refs/replace",
    "refs/remotes",
    "refs/notes",
    "rr-cache",
    "lfs",
];

/// One repository a program may commit to.
#[derive(Debug, Clone)]
pub struct Repository {
    /// The folder with its `HEAD` and index.
    pub own: PathBuf,
    /// The one with its objects and branches, which is another one for a linked worktree.
    pub common: PathBuf,
    /// The index as it was before the program, `None` if there was none.
    pub kept: Option<PathBuf>,
}

/// The project's repository, with everything in its folder.
#[derive(Debug, Clone)]
pub struct Repositories {
    pub project: PathBuf,
    /// The folder that is staged.
    pub top: PathBuf,
    pub all: Vec<Repository>,
    /// What stays read-only below `top`.
    pub fixed: Vec<PathBuf>,
}

/// Why programs cannot commit in this project although the user allows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    /// The project is not the top folder of a repository.
    NoRepository,
    /// `allow.read` leaves the repository out.
    Unreadable,
    /// Its `.git` is not a folder that is all there is of the repository.
    Unusual,
}

impl Unusable {
    pub fn why(self) -> &'static str {
        match self {
            Self::NoRepository => "the project is not the top folder of a Git repository",
            Self::Unreadable => "allow.read does not cover `.git`",
            Self::Unusual => "the project's repository is not in a `.git` folder of its own",
        }
    }
}

impl Repositories {
    pub fn find(sb: &Sandbox) -> Result<Self, Unusable> {
        let git = sb.root().join(".git");
        let meta = fs::symlink_metadata(&git).map_err(|_| Unusable::NoRepository)?;
        if !sb.read_roots().iter().any(|root| git.starts_with(root)) {
            return Err(Unusable::Unreadable);
        }
        // With a `commondir` the branches are in another folder, which nobody has looked at.
        if !meta.is_dir() || !exists(&git.join("HEAD")) || exists(&git.join("commondir")) {
            return Err(Unusable::Unusual);
        }
        let mut fixed = settings(&git);
        fixed.extend(
            ["modules", "worktrees"].map(|name| git.join(name)).into_iter().filter(|path| exists(path)),
        );
        let all = vec![Repository { own: git.clone(), common: git.clone(), kept: None }];
        Ok(Self { project: sb.root().to_owned(), top: git, all, fixed })
    }

    /// Keeps every index as it is now, in the call's own folder `dir`. Git replaces an index and never writes into one,
    /// so another name for it is enough.
    pub fn keep(&mut self, dir: &Path) -> io::Result<()> {
        for (i, repo) in self.all.iter_mut().enumerate() {
            let (index, kept) = (repo.own.join("index"), dir.join(format!("index-{i}")));
            match fs::symlink_metadata(&index) {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => return Err(io::Error::other(format!("{} is not a file", index.display()))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
            fs::hard_link(&index, &kept).or_else(|_| fs::copy(&index, &kept).map(drop))?;
            repo.kept = Some(kept);
        }
        Ok(())
    }

    /// The repository that `path` below `top` belongs to, by its place in `all`, whether it is in a folder that repository
    /// shares with other worktrees, and the rest of the path.
    pub fn owner(&self, path: &Path) -> (usize, bool, PathBuf) {
        let folders = self
            .all
            .iter()
            .enumerate()
            .flat_map(|(i, repo)| [(i, false, &repo.own), (i, repo.own != repo.common, &repo.common)]);
        let nearest = folders
            .filter_map(|(i, shared, dir)| Some((i, shared, path.strip_prefix(dir).ok()?)))
            .min_by_key(|(.., rest)| rest.components().count());
        nearest.map_or((0, false, path.to_owned()), |(i, shared, rest)| (i, shared, rest.to_owned()))
    }

    /// Whether `path` is the folder of one of the repositories, or above it. The search for protected paths names those,
    /// too, but programs change what is in them.
    pub fn holds_state(&self, path: &Path) -> bool {
        path.starts_with(&self.top) && self.all.iter().any(|repo| repo.own.starts_with(path))
    }
}

pub fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn settings(repo: &Path) -> Vec<PathBuf> {
    FIXED.iter().map(|name| repo.join(name)).filter(|path| exists(path)).collect()
}
