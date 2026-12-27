//! What a program changed in the repository: which of it is taken over, and why the rest refuses the call.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirEntry};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::thread;

use ader_hooks::open_regular;

use super::index::{self, Entries, Snapshot};
use super::process::{Ask, Git, Input, Sees};
use super::{Halt, Refusal, Staged};
use crate::stage::{Before, Change, Collected, Kind};

/// References of a checkout that are not below `refs/`. In a repository with the `reftable` format they are no files.
pub const ROOTS: [&str; 4] = ["ORIG_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "AUTO_MERGE"];
/// The files of an open merge.
pub const STATE: [&str; 4] = ["MERGE_HEAD", "MERGE_MODE", "MERGE_MSG", "SQUASH_MSG"];
/// One of these is text that somebody wrote.
const MAX_STATE_BYTES: u64 = 1 << 20;

const REBASE: &str =
    "A rebase, `git am`, or a cherry-pick of several commits has to finish within one call: solve its \
                      conflicts in the same script, or abort it there and use a merge. One that was open before is \
                      for the user to continue or abort: stage the solved files.";
const BISECT: &str =
    "A `git bisect` has to end within one call: `git bisect run <command>` and `git bisect reset` in the \
                      same script.";
const STASH: &str =
    "A stash does not last longer than the call: commit on a branch of its own or copy the files. The ones that \
                     were there before stay: use `git stash apply`, not `pop`, and leave a merge that has one to the user.";
const NAMES: &str =
    "Programs can create and move branches and create tags. Removing, renaming and moving a tag are for \
                     the user.";
const SPELLING: &str =
    "In the name of a new branch or tag use letters, digits and `. _ / - + @ = , #`, and no name \
                        that Git uses itself, such as `HEAD`.";
const PACKS: &str =
    "Git writes files over 512 MB and imported commits as a pack, which only the user can add.";
const SPARSE: &str =
    "Programs can only change files that are in the project. The user has to make this merge or switch.";
const REST: &str =
    "Programs can stage, commit, merge, tag and work on branches. The settings, hooks, remotes, notes \
                    and other worktrees stay as they are: say what the user should change there.";

/// Where `HEAD` leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Head {
    Branch(String),
    Commit(String),
}

impl Head {
    /// As a user writes it.
    pub fn short(&self) -> &str {
        match self {
            Self::Branch(name) => name.strip_prefix("refs/heads/").unwrap_or(name),
            Self::Commit(object) => object,
        }
    }
}

/// A reference and the objects it named and names, `None` where it does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefChange {
    pub name: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

/// What one repository takes over.
#[derive(Debug, Default)]
pub struct Plan {
    /// Its place in [`super::Repositories::all`].
    pub repo: usize,
    pub refs: Vec<RefChange>,
    /// Before and after.
    pub head: Option<(Head, Head)>,
    /// `HEAD` leads from one commit to another, and the program checked one out on the way.
    pub went: bool,
    /// The branch that `HEAD` goes to, if the call does not change it, and the commit it named for the program. `None` for
    /// one that has none yet.
    pub onto: Option<(String, Option<String>)>,
    /// The user's index and the entries of the program's, if it wrote one.
    pub index: Option<(Snapshot, Entries)>,
    /// The files of a merge with their text, `None` for one that is gone.
    pub state: Vec<(&'static str, Option<Vec<u8>>)>,
    /// New objects. Nothing says yet that they are what their name says.
    pub objects: Vec<String>,
}

impl Plan {
    /// Whether `HEAD` moves together with the references. Otherwise it follows them.
    pub fn head_goes_along(&self) -> bool {
        !self.went && matches!(self.head, Some((Head::Commit(_), Head::Commit(_))))
    }
}

/// What a path in the folder of a repository is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Object,
    Refs,
    Index,
    State(&'static str),
    Stash,
    /// Of no use to anybody after the call.
    Nothing,
    Other,
}

/// `shared`: in a folder that several worktrees share, which has a `HEAD` and an index of another one.
fn part(path: &str, shared: bool) -> Part {
    let hex = |name: &str, lengths: &[usize]| {
        lengths.contains(&name.len()) && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let parts: Vec<&str> = path.split('/').collect();
    match parts[..] {
        [.., last] if last.ends_with(".lock") => Part::Nothing,
        ["objects", .., last] if last.starts_with("tmp_obj_") => Part::Nothing,
        ["objects", folder, name] if hex(folder, &[2]) && hex(name, &[38, 62]) => Part::Object,
        ["refs", "stash"] | ["logs", "refs", "stash"] => Part::Stash,
        ["refs"] | ["refs", "heads" | "tags", ..] | ["packed-refs"] | ["reftable", ..] => Part::Refs,
        ["logs", ..] | ["FETCH_HEAD" | "gc.log" | "gc.pid"] => Part::Nothing,
        // Texts for an editor, where a rebase stopped that is finished now, and the cache of `git subtree`.
        ["COMMIT_EDITMSG" | "TAG_EDITMSG" | "EDIT_DESCRIPTION" | "REBASE_HEAD"] | ["subtree-cache", ..] => {
            Part::Nothing
        }
        // The other half of an index in two files. The one that ader writes has everything in it.
        [name] if name.strip_prefix("sharedindex.").is_some_and(|name| hex(name, &[40, 64])) => Part::Nothing,
        [_] if shared => Part::Other,
        ["index"] => Part::Index,
        ["HEAD"] => Part::Refs,
        [name] if ROOTS.contains(&name) => Part::Refs,
        [name] => STATE.iter().find(|state| **state == name).map_or(Part::Other, |state| Part::State(state)),
        _ => Part::Other,
    }
}

/// Why nothing can take over the change at `path`, and what to do instead.
fn why(path: &str) -> (&'static str, &'static str) {
    let parts: Vec<&str> = path.split('/').collect();
    match parts[..] {
        ["rebase-merge" | "rebase-apply" | "sequencer", ..] => ("unfinished", REBASE),
        [name] if name.starts_with("BISECT_") => ("unfinished", BISECT),
        ["refs", "stash"] | ["logs", "refs", "stash"] | ["MERGE_AUTOSTASH"] => ("a stash", STASH),
        ["objects", "pack", ..] => ("a pack", PACKS),
        _ => ("protected", REST),
    }
}

/// Whether shells and prompts can print `name`, and no command takes it for an option or for what Git keeps under the same
/// name next to `HEAD`.
fn is_plain(name: &str) -> bool {
    let short = name.splitn(3, '/').nth(2).unwrap_or(name);
    // Without the ones that a terminal shows in another order or not at all.
    let shown = |c: char| {
        !c.is_control()
            && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || !c.is_ascii() && shown(c) || "._/-+@=,#".contains(c);
    let special =
        short == "HEAD" || short.ends_with("_HEAD") && !short.contains('/') || ROOTS.contains(&short);
    !short.starts_with('-') && !special && name.chars().all(plain)
}

impl Staged {
    /// Sorts what the program changed. An error if any of it cannot be taken over.
    pub fn look(&self, found: &Collected, before: &Before, git: &Git<'_>) -> Result<Vec<Plan>, Halt> {
        let mut theirs = Vec::new();
        let mut refused: Vec<Refusal> =
            found.unsupported.iter().map(|(path, why)| Refusal::new(path, why, REST)).collect();
        let mut plans: BTreeMap<usize, (Plan, BTreeSet<Part>)> = BTreeMap::new();
        for change in &found.changes {
            if refused.last().is_some_and(|last| change.path.starts_with(&last.path)) {
                continue;
            }
            let (repo, shared, rest) = self.repos.owner(&change.path);
            let what = rest.to_str().map_or(Part::Other, |rest| part(rest, shared));
            let gone = change.kind == Kind::Whiteout || change.replaces;
            let known = match &change.kind {
                // A link can lead anywhere, and modes are not taken over.
                Kind::Symlink(_) | Kind::Mode(_) => false,
                // What is in a new folder is looked at by itself. Git and other tools leave empty ones, such as lint-staged.
                Kind::Dir if !gone => {
                    what != Part::Other || is_for_objects(&rest) || holds_no_file(&change.upper)
                }
                _ if what == Part::Object => !gone,
                _ => what != Part::Other,
            };
            let stays = what != Part::Stash || same(&change.path, change);
            if !known || !stays {
                let (why, instead) = why(rest.to_str().unwrap_or_default());
                refused.push(Refusal::new(&change.path, why, instead));
                continue;
            }
            if matches!(what, Part::Nothing | Part::Stash | Part::Other)
                || what == Part::Object && exists(change)
            {
                continue;
            }
            // With what somebody else did there, the two versions would not say what the program did.
            if what != Part::Index && change.kind != Kind::Dir && !matches!(what, Part::Object) {
                match before.changed_since(&change.path) {
                    Ok(false) => {}
                    Ok(true) => theirs.push((change.path.clone(), "changed".to_owned())),
                    Err(e) => return Err(Halt::Failed(e.to_string())),
                }
            }
            let (plan, parts) = plans.entry(repo).or_default();
            plan.repo = repo;
            parts.insert(what);
            match (what, rest.to_str()) {
                (Part::Object, Some(rest)) if change.kind == Kind::File => {
                    plan.objects.push(rest["objects/".len()..].replace('/', ""));
                }
                (Part::State(name), _) if gone => plan.state.push((name, None)),
                (Part::State(name), _) => plan.state.push((name, Some(state(change, name)?))),
                _ => {}
            }
        }
        if !refused.is_empty() {
            return Err(Halt::Refused(refused));
        }
        if !theirs.is_empty() {
            return Err(Halt::Theirs(theirs));
        }
        let mut wanted = Vec::new();
        for (mut plan, parts) in plans.into_values() {
            let repo = &self.repos.all[plan.repo];
            thread::scope(|scope| -> Result<(), Halt> {
                let list = parts.contains(&Part::Index).then(|| {
                    let changed = self.changed(&repo.own.join("index"));
                    scope.spawn(move || index::list(git, &repo.own, Sees::Changed, &changed, true))
                });
                let place = plan.repo;
                let now = parts
                    .contains(&Part::Index)
                    .then(|| scope.spawn(move || Snapshot::take(git, repo, &format!("index-{place}"))));
                if parts.contains(&Part::Refs) {
                    let was = scope.spawn(|| References::read(git, &repo.own, Sees::Live));
                    let is = References::read(git, &repo.own, Sees::Changed)?;
                    compare(&was.join().map_err(|_| Halt::broken())??, &is, &mut plan)?;
                    if let Some((Head::Commit(_), Head::Commit(_))) = &plan.head {
                        // One line for each time.
                        let log =
                            ["log", "-g", "--format=%gs", "--grep-reflog=^checkout: moving from ", "HEAD"];
                        let times = |sees| git.run(&Ask::new(&repo.own, sees, &log)).map(|log| log.out);
                        plan.went = times(Sees::Changed)? != times(Sees::Live)?;
                    }
                    if let Some((branch, None)) = &plan.onto {
                        not_removed(&repo.common, branch, before)?;
                    }
                }
                if let (Some(now), Some(list)) = (now, list) {
                    let list = list.join().map_err(|_| Halt::broken())??;
                    let now = now.join().map_err(|_| Halt::broken())??;
                    // Taken over they would look like files that the user removed.
                    let new = |path: &&Vec<u8>| now.entries.get(*path) != list.entries.get(*path);
                    let missing = list.outside.iter().filter(new).map(|path| {
                        let path = self.repos.project.join(&*String::from_utf8_lossy(path));
                        Refusal::new(
                            &path,
                            "not checked out: a sparse checkout, or marked with `--skip-worktree`",
                            SPARSE,
                        )
                    });
                    let missing: Vec<_> = missing.collect();
                    if !missing.is_empty() {
                        return Err(Halt::Refused(missing));
                    }
                    plan.index = Some((now, list.entries));
                }
                Ok(())
            })?;
            // Nothing may refer to a new object yet: a later call can, by the name that Git said.
            if !plan.refs.is_empty()
                || plan.head.is_some()
                || plan.index.is_some()
                || !plan.state.is_empty()
                || !plan.objects.is_empty()
            {
                wanted.push(plan);
            }
        }
        Ok(wanted)
    }

    /// Where the program's version of `path` is: the live one, if it did not change it.
    fn changed(&self, path: &Path) -> PathBuf {
        let upper = path.strip_prefix(&self.repos.top).map(|rest| self.upper.join(rest));
        upper.ok().filter(|upper| upper.is_file()).unwrap_or_else(|| path.to_owned())
    }
}

/// An error if the user may have removed `branch` since the program went to it. That one is not there for the program
/// either, and looks like one that has no commit yet. But where it was, something changed.
fn not_removed(common: &Path, branch: &str, before: &Before) -> Result<(), Halt> {
    let path = common.join(branch);
    let folder = path.ancestors().skip(1).find(|folder| super::repo::exists(folder));
    let packed = common.join("packed-refs");
    for place in folder.into_iter().chain([packed.as_path()]) {
        if before.changed_since(place).map_err(|e| Halt::Failed(e.to_string()))? {
            return Err(Halt::Theirs(vec![(path.clone(), "removed".into())]));
        }
    }
    Ok(())
}

/// Such as `objects/ab`.
fn is_for_objects(folder: &Path) -> bool {
    folder.starts_with("objects") && folder.components().count() == 2
}

fn holds_no_file(folder: &Path) -> bool {
    let is_dir =
        |entry: io::Result<DirEntry>| entry.and_then(|e| e.file_type()).is_ok_and(|kind| kind.is_dir());
    fs::read_dir(folder).is_ok_and(|mut entries| entries.all(is_dir))
}

fn exists(change: &Change) -> bool {
    super::repo::exists(&change.path)
}

/// Whether the file of a stash is what it was: a hook can make one and drop it within the call.
fn same(live: &Path, change: &Change) -> bool {
    change.kind == Kind::File
        && fs::read(live).is_ok_and(|live| fs::read(&change.upper).is_ok_and(|now| now == live))
}

/// The text of the file `name` of an open merge.
fn state(change: &Change, name: &str) -> Result<Vec<u8>, Halt> {
    let mut text = Vec::new();
    let read = open_regular(fs::OpenOptions::new().read(true), &change.upper)
        .and_then(|file| file.take(MAX_STATE_BYTES + 1).read_to_end(&mut text));
    read.map_err(|e| Halt::Failed(format!("cannot read {name}: {e}")))?;
    let is_name = |line: &[u8]| matches!(line.len(), 40 | 64) && line.iter().all(u8::is_ascii_hexdigit);
    let named = || text.split(|b| *b == b'\n').filter(|line| !line.is_empty()).all(is_name);
    if text.len() as u64 > MAX_STATE_BYTES || text.contains(&0) || name == "MERGE_HEAD" && !named() {
        return Err(Halt::Refused(vec![Refusal::new(&change.path, "not what Git writes there", REST)]));
    }
    Ok(text)
}

/// The objects that the file `MERGE_HEAD` names.
pub fn merged(state: &[(&'static str, Option<Vec<u8>>)]) -> Vec<String> {
    let text = state.iter().find(|(name, _)| *name == "MERGE_HEAD").and_then(|(_, text)| text.as_deref());
    String::from_utf8_lossy(text.unwrap_or_default())
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Every reference of a repository in one of its versions.
pub struct References {
    /// By name. What is behind it: the object, the reference it leads to, and whether a worktree has it checked out.
    all: BTreeMap<Vec<u8>, (String, String, bool)>,
    /// What Git said about broken ones.
    warnings: Vec<u8>,
    pub head: Option<Head>,
    roots: Vec<Option<String>>,
}

impl References {
    /// The object that the reference `name` leads to.
    pub fn object(&self, name: &str) -> Option<&str> {
        if let Some(i) = ROOTS.iter().position(|root| *root == name) {
            return self.roots[i].as_deref();
        }
        self.all.get(name.as_bytes()).map(|(object, ..)| object.as_str())
    }

    pub fn read(git: &Git<'_>, repo: &Path, sees: Sees) -> Result<Self, Halt> {
        const LIST: &str =
            "--format=%(objectname) %(refname) %(symref)%(if)%(worktreepath)%(then) checked-out%(end)";
        thread::scope(|scope| {
            let list = scope.spawn(|| git.run(&Ask::new(repo, sees, &["for-each-ref", LIST])));
            let branch = scope.spawn(|| git.run(&Ask::new(repo, sees, &["symbolic-ref", "-q", "HEAD"])));
            let names = format!("HEAD\n{}\n", ROOTS.join("\n"));
            let args = ["cat-file", "--batch-check=%(objectname)"];
            let roots =
                git.ask(&Ask { input: Input::Text(names.as_bytes()), ..Ask::new(repo, sees, &args) })?;
            let object =
                |line: &str| Some(line.to_owned()).filter(|l| l.bytes().all(|b| b.is_ascii_hexdigit()));
            let mut roots: Vec<_> = String::from_utf8_lossy(&roots).lines().map(object).collect();
            if roots.len() != ROOTS.len() + 1 {
                return Err(Halt::Failed("git cat-file: its answer cannot be read".into()));
            }
            let detached = roots.remove(0).map(Head::Commit);
            let list = list.join().map_err(|_| Halt::broken())??;
            if !list.ok {
                return Err(Halt::Failed(super::process::message(&["for-each-ref"], &list.err)));
            }
            let branch = branch.join().map_err(|_| Halt::broken())??;
            let name = String::from_utf8(branch.out).ok().map(|name| name.trim_end().to_owned());
            let head = if branch.ok { name.map(Head::Branch) } else { detached };
            let all = list.out.split(|b| *b == b'\n').filter(|line| !line.is_empty()).map(reference);
            let all = all
                .collect::<Option<_>>()
                .ok_or_else(|| Halt::Failed("git for-each-ref: its list cannot be read".into()))?;
            Ok(Self { all, warnings: list.err, head, roots })
        })
    }
}

fn reference(line: &[u8]) -> Option<(Vec<u8>, (String, String, bool))> {
    let mut words = line.split(|b| *b == b' ');
    let object = String::from_utf8(words.next()?.to_vec()).ok()?;
    let name = words.next()?.to_vec();
    let to = String::from_utf8_lossy(words.next()?).into_owned();
    Some((name, (object, to, words.next().is_some())))
}

/// Adds to `plan` what changed between the two versions.
fn compare(was: &References, is: &References, plan: &mut Plan) -> Result<(), Halt> {
    let mut refused = Vec::new();
    let mut refuse = |name: &[u8], why: &str, instead| {
        refused.push(Refusal::new(Path::new(&*String::from_utf8_lossy(name)), why, instead));
    };
    let current = match &was.head {
        Some(Head::Branch(name)) => name.as_bytes(),
        _ => b"",
    };
    for name in was.all.keys().filter(|name| !is.all.contains_key(*name)) {
        refuse(name, "removed", if name.as_slice() == b"refs/stash" { STASH } else { NAMES });
    }
    for (name, (object, to, _)) in &is.all {
        let old = was.all.get(name);
        if old.is_some_and(|(before, led_to, _)| to == led_to && (before == object || !to.is_empty())) {
            // Where one leads to another, the other one is what changed.
            continue;
        }
        // The user has the old ones already, whatever their names are.
        let text = std::str::from_utf8(name).ok().filter(|name| old.is_some() || is_plain(name));
        let (branch, tag) = (name.starts_with(b"refs/heads/"), name.starts_with(b"refs/tags/"));
        match (text, old) {
            _ if name == b"refs/stash" => refuse(name, "a stash", STASH),
            _ if !branch && !tag => refuse(name, "protected", REST),
            // Git changes the one it leads to, unless it is told not to.
            _ if !to.is_empty() || old.is_some_and(|(_, led_to, _)| !led_to.is_empty()) => {
                refuse(name, "it leads to another branch", REST);
            }
            (None, _) => refuse(name, "its name", SPELLING),
            (_, Some(_)) if tag => refuse(name, "the tag exists", NAMES),
            (_, Some((.., true))) if name != current => {
                refuse(name, "checked out in another worktree", REST);
            }
            (Some(name), old) => plan.refs.push(RefChange {
                name: name.to_owned(),
                old: old.map(|(object, ..)| object.clone()),
                new: Some(object.clone()),
            }),
        }
    }
    if was.warnings != is.warnings {
        refuse(b"refs", "one of them is broken", REST);
    }
    for (name, (old, new)) in ROOTS.iter().zip(was.roots.iter().zip(&is.roots)) {
        if old != new {
            plan.refs.push(RefChange { name: (*name).to_owned(), old: old.clone(), new: new.clone() });
        }
    }
    if was.head != is.head {
        match (&was.head, &is.head) {
            (_, Some(Head::Branch(to)))
                if !to.starts_with("refs/heads/")
                    || !was.all.contains_key(to.as_bytes()) && !is_plain(to) =>
            {
                refuse(b"HEAD", "it leads to no branch", SPELLING);
            }
            // The next commit would move that branch.
            (_, Some(Head::Branch(to))) if was.all.get(to.as_bytes()).is_some_and(|(.., held)| *held) => {
                refuse(b"HEAD", "its branch is checked out in another worktree", REST);
            }
            (Some(old), Some(new)) => {
                plan.head = Some((old.clone(), new.clone()));
                plan.onto = match new {
                    Head::Branch(to) if plan.refs.iter().all(|change| change.name != *to) => {
                        Some((to.clone(), is.object(to).map(str::to_owned)))
                    }
                    _ => None,
                };
            }
            _ => refuse(b"HEAD", "it cannot be read", REST),
        }
    }
    if refused.is_empty() {
        Ok(())
    } else {
        Err(Halt::Refused(refused))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_git_keeps_for_commits_is_known() {
        let object = format!("objects/ab/{}", "0".repeat(38));
        for (path, expected) in [
            (object.as_str(), Part::Object),
            (&format!("objects/ab/{}", "0".repeat(62)), Part::Object),
            (&format!("objects/ab/{}", "0".repeat(39)), Part::Other),
            (&format!("objects/AB/{}", "0".repeat(38)), Part::Other),
            ("objects/ab/tmp_obj_x", Part::Nothing),
            ("objects/pack/pack-1.pack", Part::Other),
            ("objects/info/alternates", Part::Other),
            ("refs/heads/a/b", Part::Refs),
            ("refs/headsx", Part::Other),
            ("refs/notes/commits", Part::Other),
            ("refs/stash", Part::Stash),
            ("logs/refs/heads/a", Part::Nothing),
            ("HEAD", Part::Refs),
            ("HEAD.lock", Part::Nothing),
            ("index", Part::Index),
            ("MERGE_MSG", Part::State("MERGE_MSG")),
            ("config", Part::Other),
            ("config.worktree", Part::Other),
            ("commondir", Part::Other),
            ("rebase-merge/git-rebase-todo", Part::Other),
            ("REBASE_HEAD", Part::Nothing),
            ("refs/bisect/bad", Part::Other),
            ("", Part::Other),
        ] {
            assert_eq!(part(path, false), expected, "{path}");
        }
        // Of the main worktree, while the project is a linked one.
        for path in ["HEAD", "index", "ORIG_HEAD", "MERGE_MSG"] {
            assert_eq!(part(path, true), Part::Other, "{path}");
        }
        assert_eq!(part("refs/heads/a", true), Part::Refs);
    }

    #[test]
    fn a_name_that_a_shell_or_git_reads_in_another_way_is_refused() {
        for name in [
            "refs/heads/main",
            "refs/heads/feat/über-1.2_x+y@z=#4,",
            "refs/heads/fix/OLD_HEAD",
            "refs/tags/v1",
        ] {
            assert!(is_plain(name), "{name}");
        }
        for name in [
            "refs/heads/x$(id)",
            "refs/heads/a b",
            "refs/heads/a;b",
            "refs/heads/`a`",
            "refs/heads/'a",
            "refs/heads/a\u{1b}[2J",
            "refs/heads/a\u{85}",
            "refs/heads/a\u{202e}b",
            "refs/heads/-f",
            "refs/heads/HEAD",
            "refs/heads/CHERRY_PICK_HEAD",
            "refs/tags/AUTO_MERGE",
        ] {
            assert!(!is_plain(name), "{name:?}");
        }
    }
}
