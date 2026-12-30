//! A project in a folder of a larger repository, or in a worktree: `git` cannot see the `.git` folder, because that is
//! outside the project. The user may open it; nothing here does, as its history may not be meant for the model.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use ader_hooks::open_regular;
use serde_json::json;

use crate::gitconfig::gitdir_line;
use crate::paths::Sandbox;
use crate::toolchain::Toolchains;

const ACROSS: &str = "GIT_DISCOVERY_ACROSS_FILESYSTEM";
/// How the lines begin in which git says that it found no repository or cannot read it. The second is of `git diff`.
const SIGNS: [&str; 4] = [
    "fatal: not a git repository",
    "warning: Not a git repository",
    "fatal: error opening '",
    "fatal: gitfile does not point to a valid repository:",
];
/// More than the longest path.
const MAX_LINE_BYTES: u64 = 8192;

/// For a program that failed. Looks around the project only when git was the one that found no repository: what
/// others print about it is no reason to name the folders above the project.
pub fn hint(sb: &Sandbox, toolchains: &Toolchains, stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    if !text.lines().any(|line| SIGNS.iter().any(|sign| line.starts_with(sign))) {
        return None;
    }
    let (folders, above) = outside(sb.root())?;
    let looks_up = !above || toolchains.env().iter().any(|(name, _)| name == ACROSS);
    if looks_up && folders.iter().all(|dir| toolchains.shows(sb, dir)) {
        return None;
    }
    let names: Vec<&str> = folders.iter().map(|dir| dir.to_str()).collect::<Option<_>>()?;
    let variable = if above { format!(" and `{ACROSS} = \"1\"` under [sandbox.env]") } else { String::new() };
    Some(format!(
        "The project belongs to a repository whose `.git` is outside it, where programs cannot read. Only the user \
         can open that, in the global ader.toml: `read = {}` under [sandbox]{variable}. Programs can then read the \
         whole history. Without it, work without git and say so.",
        json!(names)
    ))
}

/// What git needs to read of the repository around `root`, and whether its `.git` is in a folder above `root`.
fn outside(root: &Path) -> Option<(Vec<PathBuf>, bool)> {
    let git = |dir: &Path| Some(dir.join(".git")).filter(|git| git.is_file() || git.join("HEAD").exists());
    let git = root.ancestors().find_map(git)?;
    let above = git.parent() != Some(root);
    if git.is_dir() {
        return above.then(|| Some((vec![git.canonicalize().ok()?], true)))?;
    }
    let (own, common) = worktree(&git)?;
    if own.starts_with(root) {
        return None;
    }
    let mut folders = vec![common];
    folders.extend(above.then_some(git));
    Some((folders, above))
}

/// For the `.git` file of a worktree: the folder with what only the worktree has, and the one of the whole repository.
/// `None` if only the file says so: the repository has to name it, too.
pub fn worktree(git: &Path) -> Option<(PathBuf, PathBuf)> {
    let own = git.parent()?.join(gitdir_line(&line(git)?)?).canonicalize().ok()?;
    let named = own.join(line(&own.join("gitdir"))?.trim()).canonicalize().ok()?;
    if named != git {
        return None;
    }
    let common = own.join(line(&own.join("commondir"))?.trim()).canonicalize().ok()?;
    Some((own, common))
}

fn line(path: &Path) -> Option<String> {
    let file: File = open_regular(OpenOptions::new().read(true), path).ok()?;
    let mut text = String::new();
    file.take(MAX_LINE_BYTES).read_to_string(&mut text).ok()?;
    Some(text)
}
