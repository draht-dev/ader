//! Files that a filter changes before Git stores them: Git LFS keeps their content elsewhere, other tools encrypt it. The
//! command is mostly in the user's own settings, which programs do not get. Git would then store the content as it is and
//! say nothing.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::thread;

use super::index::Difference;
use super::look::{Head, Plan};
use super::process::{Ask, Git, Input, Sees};
use super::repo::Repository;
use super::settings::Raw;
use super::{Halt, Refusal};

const FILTER: &str =
    "Programs do not have the filters of the user's own Git settings, such as Git LFS. Leave the file \
                      in the working tree and say that the user has to add it.";

/// Refuses new content in the index or in a commit if a filter should have changed it that the program did not have.
/// `place`: where the files of `repo` are. `stored`: the objects of earlier calls, which nobody looked at as long as
/// nothing referred to them. `index`: what the program changed there.
pub fn check(
    git: &Git<'_>,
    repo: &Repository,
    project: &Path,
    place: &Path,
    plan: &Plan,
    stored: &HashSet<String>,
    index: Option<&Difference>,
) -> Result<(), Halt> {
    let new: HashSet<&str> = plan.objects.iter().chain(stored).map(String::as_str).collect();
    if new.is_empty() {
        return Ok(());
    }
    let mut paths = BTreeSet::new();
    let mut add = |mode: &str, object: &str, path: &[u8]| {
        // Links and submodules have none.
        if mode.starts_with("100") && new.contains(object) {
            paths.insert(path.to_vec());
        }
    };
    for entry in index.iter().flat_map(|index| index.text.split(|b| *b == 0)) {
        if let Some(tab) = entry.iter().position(|b| *b == b'\t') {
            let head = String::from_utf8_lossy(&entry[..tab]);
            let mut words = head.split(' ');
            add(words.next().unwrap_or(""), words.next().unwrap_or(""), &entry[tab + 1..]);
        }
    }
    let commits = commits(git, repo, plan, &new)?;
    let mut parts = commits.split(|b| *b == 0).filter(|part| !part.is_empty());
    while let (Some(head), Some(path)) = (parts.next(), parts.next()) {
        // `:<old mode> <new mode> <old object> <new object> <what happened>`
        let head = String::from_utf8_lossy(head);
        let words: Vec<&str> = head.split(' ').collect();
        let (true, [_, mode, _, object, _]) = (head.starts_with(':'), &words[..]) else {
            return Err(Halt::Failed("git log: its list cannot be read".into()));
        };
        add(mode, object, path);
    }
    if paths.is_empty() {
        return Ok(());
    }

    let list: Vec<u8> = paths.iter().flat_map(|path| path.iter().copied().chain([0])).collect();
    // Programs have an empty home directory: what these files include from there, they do not get.
    let raw = Raw::of(None, &repo.own, &repo.settings());
    let has = |filter: &str| {
        ["clean", "process"].iter().any(|key| raw.last(&format!("filter \"{filter}\".{key}")).is_some())
    };
    let refused: Vec<Refusal> = filters(git, repo, project, &list)?
        .into_iter()
        .filter(|(_, filter)| !has(filter))
        .map(|(path, filter)| {
            let path = place.join(&*String::from_utf8_lossy(&path));
            Refusal::new(&path, &format!("it has to go through the filter `{filter}`"), FILTER)
        })
        .collect();
    if refused.is_empty() {
        Ok(())
    } else {
        Err(Halt::Refused(refused))
    }
}

/// What the new commits change, as `git log --raw` lists it. One can be on a branch that the index has left again.
fn commits(git: &Git<'_>, repo: &Repository, plan: &Plan, new: &HashSet<&str>) -> Result<Vec<u8>, Halt> {
    let is_new = |object: &&String| new.contains(object.as_str());
    let mut tips: Vec<&str> =
        plan.refs.iter().filter_map(|c| c.new.as_ref()).filter(is_new).map(String::as_str).collect();
    let mut old: Vec<&str> = plan.refs.iter().filter_map(|c| c.old.as_deref()).collect();
    if let Some((from, to)) = &plan.head {
        tips.extend(match to {
            Head::Commit(to) if new.contains(to.as_str()) => Some(to.as_str()),
            _ => None,
        });
        old.extend(match from {
            Head::Commit(from) => Some(from.as_str()),
            Head::Branch(_) => None,
        });
    }
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["log", "--format=", "--raw", "-z", "--no-abbrev", "--no-renames", "--no-relative"];
    args.push("--diff-merges=separate");
    args.extend(tips);
    // Up to what was there before: every reference but the ones that moved, and where those were.
    let moved: Vec<String> = plan.refs.iter().map(|change| format!("--exclude={}", change.name)).collect();
    args.push("--not");
    args.extend(moved.iter().map(String::as_str));
    args.extend(["--exclude=HEAD", "--all"]);
    args.extend(old);
    git.ask(&Ask::new(&repo.own, Sees::Changed, &args))
}

/// The filters of each path in `list`, by what the program staged and by the files it left in the project. Nobody knows
/// which of the two counted when it stored the content.
fn filters(
    git: &Git<'_>,
    repo: &Repository,
    project: &Path,
    list: &[u8],
) -> Result<BTreeSet<(Vec<u8>, String)>, Halt> {
    let ask = |args: &[&str], project| {
        git.ask(&Ask { input: Input::Text(list), project, ..Ask::new(&repo.own, Sees::Changed, args) })
    };
    let (staged, left) = thread::scope(|scope| {
        let left = scope.spawn(|| ask(&["check-attr", "--stdin", "-z", "filter"], Some(project)));
        let staged = ask(&["check-attr", "--cached", "--stdin", "-z", "filter"], None);
        (staged, left.join().unwrap_or_else(|_| Err(Halt::broken())))
    });
    let mut found = BTreeSet::new();
    for list in [staged?, left?] {
        // Path, name of the attribute, value.
        let mut words = list.split(|b| *b == 0);
        while let (Some(path), Some(_), Some(value)) = (words.next(), words.next(), words.next()) {
            let value = String::from_utf8_lossy(value);
            if !matches!(&*value, "unspecified" | "unset" | "set") {
                found.insert((path.to_vec(), value.into_owned()));
            }
        }
    }
    Ok(found)
}
