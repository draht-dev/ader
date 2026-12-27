//! Which repository programs may commit to, and what in its folder stays read-only.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::look::{ROOTS, STATE};
use super::settings::{is_true, unquoted, Raw};
use crate::gitconfig::assignments;
use crate::outer_repository;
use crate::paths::Sandbox;

/// What programs never change in the folder of a repository: what Git runs, reads its settings from or takes objects
/// from, what belongs to a remote, and other checkouts. Git also marks a pack as used when it finds an object there, and
/// that alone would copy the whole pack into the overlay.
const FIXED: [&str; 13] = [
    "config",
    "config.worktree",
    "hooks",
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

/// Git has four. With more files, the whole folder `info` is read-only.
const MAX_INFO: usize = 20;

/// Each one adds some mounts to the sandbox, which has a limit for them. With more, all submodules stay read-only.
const MAX_SUBMODULES: usize = 100;

/// One repository a program may commit to.
#[derive(Debug, Clone)]
pub struct Repository {
    /// The folder with its `HEAD` and index.
    pub own: PathBuf,
    /// The one with its objects and branches, which is another one for a linked worktree.
    pub common: PathBuf,
    /// The index as it was before the program, `None` if there was none.
    pub kept: Option<PathBuf>,
    /// The files of a merge or cherry-pick that was open then.
    pub open: Vec<PathBuf>,
}

impl Repository {
    /// The files with its settings. Git reads the second one only if the first one says so.
    pub fn settings(&self) -> Vec<PathBuf> {
        let config = self.common.join("config");
        let text = fs::read(&config).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        let set =
            assignments(&text).filter(|(section, key, _)| section == "extensions" && key == "worktreeconfig");
        let own = set.last().is_some_and(|(.., value)| is_true(&unquoted(value)));
        [Some(config), own.then(|| self.own.join("config.worktree"))].into_iter().flatten().collect()
    }
}

/// The project's repository and those of its submodules, which are in the same folder.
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
    /// Its `.git` is neither a folder that is all there is of the repository, nor the file of a worktree.
    Unusual,
}

impl Unusable {
    pub fn why(self) -> &'static str {
        match self {
            Self::NoRepository => "the project is not the top folder of a Git repository",
            Self::Unreadable => "allow.read does not cover `.git`",
            Self::Unusual => "the project's repository is not in its `.git` folder and does not name the project as one of its worktrees",
        }
    }
}

impl Repositories {
    pub fn find(sb: &Sandbox) -> Result<Self, Unusable> {
        let project = sb.root().to_owned();
        let git = project.join(".git");
        let meta = fs::symlink_metadata(&git).map_err(|_| Unusable::NoRepository)?;
        if !sb.read_roots().iter().any(|root| git.starts_with(root)) {
            return Err(Unusable::Unreadable);
        }
        let (own, top) = if meta.is_dir() {
            (git.clone(), git)
        } else {
            let worktree = meta.is_file().then(|| outer_repository::worktree(&git)).flatten();
            let outside = |(own, common): &(PathBuf, PathBuf)| {
                own.parent() == Some(&common.join("worktrees")) && !common.starts_with(&project)
            };
            worktree.filter(outside).ok_or(Unusable::Unusual)?
        };
        // With a `commondir` the branches are in another folder, which nobody has looked at.
        if !exists(&top.join("HEAD")) || exists(&top.join("commondir")) {
            return Err(Unusable::Unusual);
        }
        let mut fixed = fixed_in(&top);
        if own == top {
            fixed.extend(existing(&top, &["worktrees"]));
        } else {
            // What belongs to the main checkout, and the other worktrees.
            fixed.extend(existing(&top, &["HEAD", "index", "logs/HEAD", "modules"]));
            fixed.extend(existing(&top, &ROOTS).into_iter().chain(existing(&top, &STATE)));
            fixed.extend(fixed_in(&own).into_iter().chain(existing(&own, &["locked"])));
            let others = folders(&top.join("worktrees")).map_err(|_| Unusable::Unusual)?;
            fixed.extend(others.into_iter().filter(|other| *other != own));
        }
        let modules = own.join("modules");
        let main = Repository { own, common: top.clone(), kept: None, open: Vec::new() };
        let mut repos = Self { project, all: vec![main], top, fixed };
        repos.add_submodules(modules);
        // Nothing can be mounted over a link. A call that changes one is refused when it ends, like for all that is not known.
        repos.fixed.retain(|path| !path.is_symlink());
        Ok(repos)
    }

    /// Looks below `modules` for the repositories of submodules, whose names can have several parts, and of theirs.
    fn add_submodules(&mut self, modules: PathBuf) {
        let (mut found, mut pending) = (Vec::new(), vec![modules.clone()]);
        while let Some(dir) = pending.pop() {
            for path in folders(&dir).unwrap_or_default() {
                if exists(&path.join("commondir")) {
                    self.fixed.push(path);
                } else if exists(&path.join("HEAD")) {
                    pending.push(path.join("modules"));
                    found.push(path);
                } else {
                    pending.push(path);
                }
            }
        }
        if found.len() > MAX_SUBMODULES {
            return self.fixed.push(modules);
        }
        for own in found {
            self.fixed.extend(fixed_in(&own).into_iter().chain(existing(&own, &["worktrees"])));
            self.all.push(Repository { common: own.clone(), own, kept: None, open: Vec::new() });
        }
    }

    /// Keeps every index as it is now, in the call's own folder `dir`. Git replaces an index and never writes into one,
    /// so another name for it is enough. A merge only has to be open still when the call ends.
    pub fn keep(&mut self, dir: &Path) -> io::Result<()> {
        for (i, repo) in self.all.iter_mut().enumerate() {
            repo.open = [existing(&repo.own, &STATE), existing(&repo.own, &ROOTS)].concat();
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

    /// Where the files of `repo` are. `None` for a submodule without any, or with some elsewhere.
    pub fn files(&self, repo: &Repository) -> Option<PathBuf> {
        if repo.own == self.all[0].own {
            return Some(self.project.clone());
        }
        let read = |name| fs::read(repo.own.join(name)).unwrap_or_default();
        let text = [read("config"), read("config.worktree")].concat();
        let text = String::from_utf8_lossy(&text);
        let named = assignments(&text).filter(|(section, key, _)| section == "core" && key == "worktree");
        let dir = repo.own.join(unquoted(named.last()?.2)).canonicalize().ok()?;
        dir.starts_with(&self.project).then_some(dir)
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

    /// The names of the hooks that the settings define themselves.
    pub fn hooks(&self) -> BTreeSet<String> {
        let names = |repo: &Repository| Raw::of(None, &repo.own, &repo.settings()).hook_names();
        self.all.iter().flat_map(names).collect()
    }

    /// The files with settings that are links, by where they lead.
    pub fn linked(&self) -> Vec<PathBuf> {
        const SETTINGS: [&str; 4] = ["config", "config.worktree", "info", "info/attributes"];
        let dirs = self.all.iter().flat_map(|repo| [&repo.own, &repo.common]);
        let files = dirs.flat_map(|dir| SETTINGS.map(|name| dir.join(name)));
        files.filter(|path| path.is_symlink()).filter_map(|path| path.canonicalize().ok()).collect()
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

/// What stays as it is in the folder `dir` of a repository. Of `info` that is each file in it: a hook can keep one of its
/// own there for a moment, as the ones of lefthook do. One that stays is refused.
fn fixed_in(dir: &Path) -> Vec<PathBuf> {
    let mut fixed = existing(dir, &FIXED);
    let info = dir.join("info");
    let files = fs::read_dir(&info)
        .and_then(|entries| entries.map(|entry| Ok(entry?.path())).collect::<io::Result<Vec<_>>>());
    match files {
        Ok(files) if files.len() <= MAX_INFO && !info.is_symlink() => fixed.extend(files),
        _ => fixed.extend(existing(dir, &["info"])),
    }
    fixed
}

/// Those of `names` that are in `dir`.
fn existing(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(|name| dir.join(name)).filter(|path| exists(path)).collect()
}

/// The folders in `dir`, none if there is no `dir`.
fn folders(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            found.push(entry.path());
        }
    }
    Ok(found)
}
