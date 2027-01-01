//! Which files Git leaves alone.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::process::{Ask, Git, Input, Runner, Sees};
use super::Repositories;
use crate::stage::Stop;

/// It takes a few milliseconds.
const PATIENCE: Duration = Duration::from_secs(5);

/// Those of `files` that are ignored in the project's repository and not tracked, so that no command adds them to a commit
/// by itself. `None` if Git does not say.
pub fn ignored(
    runner: &Runner,
    repos: &Repositories,
    files: &BTreeSet<PathBuf>,
) -> Option<BTreeSet<PathBuf>> {
    let project = &repos.project;
    let asked: Vec<&Path> = files.iter().filter_map(|file| file.strip_prefix(project).ok()).collect();
    // Nobody commits what is not in the project.
    let mut found: BTreeSet<PathBuf> =
        files.iter().filter(|file| !file.starts_with(project)).cloned().collect();
    if asked.is_empty() {
        return Some(found);
    }
    let mut runner = Runner { dir: runner.dir.join("ignored"), ..runner.clone() };
    // This command refuses to run with it.
    runner.env.push(("GIT_LITERAL_PATHSPECS".into(), "0".into()));
    let until = Instant::now() + PATIENCE;
    let alive = || if Instant::now() < until { Ok(()) } else { Err(Stop::CommandTimeout) };
    let git = Git::new(&runner, &repos.top, &repos.top, &[], Vec::new(), &alive).ok()?;
    // With `./` a name that starts with a colon is still a name.
    let input: Vec<u8> =
        asked.iter().flat_map(|file| [b"./", file.as_os_str().as_bytes(), b"\0"].concat()).collect();
    let repo = &repos.all.first()?.own;
    let args = ["check-ignore", "-z", "--stdin"];
    let ask = Ask { input: Input::Text(&input), project: Some(project), ..Ask::new(repo, Sees::Live, &args) };
    let said = git.run(&ask).ok()?;
    // It also ends with an error if none is ignored, but then it says nothing.
    if !said.ok && !said.err.is_empty() {
        return None;
    }
    let names = said.out.split(|b| *b == 0).filter(|name| !name.is_empty());
    found.extend(names.map(|name| project.join(OsStr::from_bytes(name))));
    Some(found)
}
