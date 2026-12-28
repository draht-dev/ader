//! Files that a filter changes before Git stores them: Git LFS keeps their content elsewhere, other tools encrypt it. The
//! command is mostly in the user's own settings, which programs do not get. Git would then store the content as it is and
//! say nothing.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::iter;
use std::path::Path;
use std::thread;

use super::index::Difference;
use super::look::{Head, Plan};
use super::process::{Ask, Git, Input, Sees};
use super::repo::Repository;
use super::settings::Raw;
use super::{Halt, Refusal};

/// How Git calls the staged version of a file, in the place of a commit.
const STAGED: &[u8] = b":0";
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
    // Links and submodules have none.
    let counts = |mode: &str, object: &str| mode.starts_with("100") && new.contains(object);
    let (mut paths, mut committed) = (BTreeSet::new(), BTreeSet::new());
    for entry in index.iter().flat_map(|index| index.text.split(|b| *b == 0)) {
        if let Some(tab) = entry.iter().position(|b| *b == b'\t') {
            let head = String::from_utf8_lossy(&entry[..tab]);
            let mut words = head.split(' ');
            if counts(words.next().unwrap_or(""), words.next().unwrap_or("")) {
                paths.insert(&entry[tab + 1..]);
            }
        }
    }
    let commits = commits(git, repo, plan, &new)?;
    let (mut commit, mut parts) = (&b""[..], commits.split(|b| *b == 0).filter(|part| !part.is_empty()));
    while let Some(part) = parts.next() {
        let part = part.strip_prefix(b"\n").unwrap_or(part);
        // The commit, and then for each file `:<old mode> <new mode> <old object> <new object> <what happened>` and its path.
        if !part.starts_with(b":") {
            commit = part;
            continue;
        }
        let head = String::from_utf8_lossy(part);
        let words: Vec<&str> = head.split(' ').collect();
        let (&[_, mode, _, object, _], Some(path)) = (&words[..], parts.next()) else {
            return Err(Halt::Failed("git log: its list cannot be read".into()));
        };
        if counts(mode, object) {
            paths.insert(path);
            committed.insert((commit, path));
        }
    }
    if paths.is_empty() {
        return Ok(());
    }

    // Programs have an empty home directory: what these files include from there, they do not get.
    let raw = Raw::of(None, &repo.own, &repo.settings());
    let has = |filter: &str| {
        ["clean", "process"].iter().any(|key| raw.last(&format!("filter \"{filter}\".{key}")).is_some())
    };
    let refused: Vec<Refusal> = filters(git, repo, plan, project, &paths, &committed)?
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
    let mut args = vec!["log", "--format=%H", "--raw", "-z", "--no-abbrev", "--no-renames", "--no-relative"];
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

/// A commit, or an object in it, and the file or folder it is about.
type Place<'a> = (&'a [u8], &'a [u8]);
/// Folders, and the `.gitattributes` that each one has.
type Files<'a> = BTreeMap<&'a [u8], Option<&'a [u8]>>;
/// Paths and the filter of each one. There can be more than one.
type Filters = BTreeSet<(Vec<u8>, String)>;

/// The filters of `paths`, by what the program staged, by the files it left in the project and by the commits that have
/// them. Nobody knows which of these counted when it stored the content.
fn filters(
    git: &Git<'_>,
    repo: &Repository,
    plan: &Plan,
    project: &Path,
    paths: &BTreeSet<&[u8]>,
    committed: &BTreeSet<Place<'_>>,
) -> Result<Filters, Halt> {
    let list: Vec<u8> = paths.iter().flat_map(|path| [*path, b"\0"].concat()).collect();
    let ask = |args: &[&str], project| {
        git.ask(&Ask { input: Input::Text(&list), project, ..Ask::new(&repo.own, Sees::Changed, args) })
    };
    let (staged, left, own) = thread::scope(|scope| {
        let left = scope.spawn(|| ask(&["check-attr", "--stdin", "-z", "filter"], Some(project)));
        let own = scope.spawn(|| of_commits(git, repo, plan, committed));
        let staged = ask(&["check-attr", "--cached", "--stdin", "-z", "filter"], None);
        (staged, left.join(), own.join())
    });
    let mut found = own.map_err(|_| Halt::broken())??;
    found.extend(named(&staged?));
    found.extend(named(&left.map_err(|_| Halt::broken())??));
    Ok(found)
}

/// By the `.gitattributes` of each commit itself, if they are not the staged ones: a program can have left its branch again.
fn of_commits(
    git: &Git<'_>,
    repo: &Repository,
    plan: &Plan,
    files: &BTreeSet<Place<'_>>,
) -> Result<Filters, Halt> {
    let mut asked = BTreeSet::new();
    for (commit, path) in files {
        // The top, and each folder on the way with its slash.
        let ends = path.iter().enumerate().filter(|(_, b)| **b == b'/').map(|(at, _)| at + 1);
        for folder in iter::once(0).chain(ends).map(|end| &path[..end]) {
            // Git reads one question per line.
            if !folder.contains(&b'\n') {
                asked.extend([(*commit, folder), (STAGED, folder)]);
            }
        }
    }
    if asked.is_empty() {
        return Ok(Filters::new());
    }
    let question = |(commit, folder): &Place<'_>| [commit, &b":"[..], folder, b".gitattributes\n"].concat();
    let questions: Vec<u8> = asked.iter().flat_map(question).collect();
    let args = ["cat-file", "--batch-check=%(objecttype) %(objectname)"];
    let input = Input::Text(&questions);
    let answers = git.ask(&Ask { input, ..Ask::new(&repo.own, Sees::Changed, &args) })?;
    let answers = answers.split(|b| *b == b'\n').map(|line| line.strip_prefix(b"blob "));
    let mut found: BTreeMap<&[u8], Files<'_>> = BTreeMap::new();
    for ((commit, folder), object) in asked.into_iter().zip(answers) {
        found.entry(commit).or_default().insert(folder, object);
    }
    let staged = found.remove(STAGED).unwrap_or_default();

    // Commits with the same files share an index. Each file has its own place there: only the one at the top can define
    // an attribute.
    let mut sets: BTreeMap<Vec<Place<'_>>, Vec<u8>> = BTreeMap::new();
    for (commit, own) in &found {
        if own.iter().any(|(folder, object)| staged.get(folder) != Some(object)) {
            let set = own.iter().filter_map(|(folder, object)| Some(((*object)?, *folder))).collect();
            let paths = files.range((*commit, &b""[..])..).take_while(|(of, _)| of == commit);
            sets.entry(set).or_default().extend(paths.flat_map(|(_, path)| [*path, b"\0"].concat()));
        }
    }
    let mut filters = Filters::new();
    for (at, (set, paths)) in sets.iter().enumerate() {
        let index = git.scratch().join(format!("attributes-{}-{at}", plan.repo));
        let ask = |args: &[&str], text: &[u8]| {
            let (index, input) = (Some(index.as_path()), Input::Text(text));
            git.ask(&Ask { index, input, ..Ask::new(&repo.own, Sees::Changed, args) })
        };
        let entry = |(object, folder): &Place<'_>| {
            [&b"100644 "[..], object, b"\t", folder, b".gitattributes\0"].concat()
        };
        ask(&["update-index", "-z", "--index-info"], &set.iter().flat_map(entry).collect::<Vec<u8>>())?;
        filters.extend(named(&ask(&["check-attr", "--cached", "--stdin", "-z", "filter"], paths)?));
    }
    Ok(filters)
}

/// What `git check-attr` says: path, name of the attribute, value.
fn named(list: &[u8]) -> Filters {
    let mut found = Filters::new();
    let mut words = list.split(|b| *b == 0);
    while let (Some(path), Some(_), Some(value)) = (words.next(), words.next(), words.next()) {
        let value = String::from_utf8_lossy(value);
        if !matches!(&*value, "unspecified" | "unset" | "set") {
            found.insert((path.to_vec(), value.into_owned()));
        }
    }
    found
}
