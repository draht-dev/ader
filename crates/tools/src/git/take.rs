//! Takes over what a program committed. Git does each step itself: it stores the objects, moves the references and builds
//! the index from a list of entries. All of it happens together with the project's files or not at all: every lock is held
//! before the first file changes, and the references move after the last one.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use ader_hooks::Redactor;

use super::filters;
use super::index::{self, Difference, Entries, Snapshot};
use super::look::{merged, Head, Plan, RefChange, References, ROOTS, STATE};
use super::process::{Alive, Ask, Git, Input, Sees, Transaction};
use super::repo::Repository;
use super::{Halt, Refusal, Staged};
use crate::gitconfig::{covers, first_below};
use crate::stage::{self, untouched, Before, Change, Kind};

/// How long another process may still hold a lock: `git status` has the one of the index for a moment.
const PATIENCE: Duration = Duration::from_secs(1);
/// Up to so many objects become files of their own, as if the user had made the commit.
const FEW: usize = 100;
/// Characters of the name of a reference in the audit log, whose lines have a limit.
const MAX_NAME: usize = 100;
/// How Git says that it could not write, on a full disk for example. It says so of a lock, too, as if somebody else held it.
const FAILURES: [&str; 6] = [
    "No space left on device",
    "Disk quota exceeded",
    "Input/output error",
    "I/O error",
    "couldn't write '",
    "couldn't close '",
];
/// The mode of a submodule in an index.
const SUBMODULE: &str = "160000";
const INDEX: &str = "Stage the files again by their names in the project, with `git add`.";
/// For a denied file that Git wanted to replace.
pub const DENIED: &str =
    "Git could not write a file that is denied, so this switch, merge or reset is for the user. Say so in your answer.";
const MISSING: &str = "Make the commit with Git's own commands and without changing its files by hand.";

/// A reference that moved: its name, and what it named before and names now.
#[derive(Debug)]
pub struct Moved([String; 3]);

impl Moved {
    /// For the audit log. Masked before it is cut: half a secret is one that nobody recognises.
    pub fn masked(&self, redactor: &Redactor) -> String {
        let cut = |text: &String| redactor.redact_str(text).chars().take(MAX_NAME).collect::<String>();
        self.0.each_ref().map(cut).join(" ")
    }
}

/// What a call changes in the repositories, on its way there. Every lock goes with it.
pub struct Take<'a> {
    staged: &'a Staged,
    before: &'a Before,
    git: Git<'a>,
    parts: Vec<Part>,
    broken: Option<String>,
    theirs: Vec<(PathBuf, String)>,
}

/// What it does in one repository.
struct Part {
    plan: Plan,
    index: Option<Index>,
    lock: Option<Lock>,
    refs: Option<Transaction>,
    /// The merge files that change, as they were.
    state: Vec<(&'static str, Option<Vec<u8>>)>,
    /// Something changed, or may have.
    began: bool,
    /// So may `HEAD`.
    moved: bool,
    /// How many of the merge files did.
    written: usize,
}

impl Part {
    /// Whether anything in the repository leads somewhere else than before.
    fn changes(&self) -> bool {
        let Plan { refs, head, state, .. } = &self.plan;
        !refs.is_empty() || head.is_some() || !state.is_empty() || self.index.is_some()
    }
}

/// A new index, and the user's one that it was made from.
struct Index {
    new: PathBuf,
    /// What is different in it. Nothing, if the program only wrote files again that are in it.
    difference: Difference,
    /// The files in it that this call puts into the project.
    files: BTreeSet<Vec<u8>>,
    old: Option<(Vec<u8>, Metadata)>,
    /// All its entries, for the case that the user's index changes on the way.
    after: Entries,
    placed: bool,
}

impl Index {
    /// `None` if the program changed no entry and none of the files.
    fn new(snapshot: Snapshot, after: Entries, files: BTreeSet<Vec<u8>>) -> Option<Self> {
        let difference = index::difference(&snapshot.entries, &after);
        // Without an index there is none that Git could look through again.
        let needed = difference.is_some() || !files.is_empty() && snapshot.live.is_some();
        let difference = difference.unwrap_or_default();
        needed.then_some(Self {
            new: snapshot.file,
            difference,
            files,
            old: snapshot.live,
            after,
            placed: false,
        })
    }

    fn differs(&self) -> bool {
        !self.difference.text.is_empty()
    }

    /// The entries of files that this call wrote and Git still `lists` as changed, for `git update-index -z --index-info`.
    /// Another size than before is a change for Git, also if only the line ends are others. An entry that is new again has
    /// no size, and Git looks into the file. A file that the user marked is not in the list.
    fn again(&self, lists: &[u8]) -> Vec<u8> {
        let mut text = Vec::new();
        for path in lists.split(|b| *b == b'\n').filter_map(|line| line.strip_suffix(b": needs update")) {
            let entry = self.files.get(path).and_then(|path| self.after.get(path));
            match entry.map(Vec::as_slice) {
                Some([(mode, object, stage)]) if stage == "0" => {
                    text.extend_from_slice(format!("{mode} {object} {stage}\t").as_bytes());
                    text.extend_from_slice(path);
                    text.push(0);
                }
                _ => {}
            }
        }
        text
    }

    /// Whether the file at `live` is still the one it was made from.
    fn is_from(&self, live: &Path) -> bool {
        match (fs::symlink_metadata(live), &self.old) {
            (Ok(live), Some((_, old))) => untouched(&live, old),
            (live, old) => live.is_err() && old.is_none(),
        }
    }
}

impl Staged {
    /// Looks at what the program changed. `None` if there is nothing to take over.
    pub fn take<'a>(&'a self, before: &'a Before, alive: Alive<'a>) -> Result<Option<Take<'a>>, Halt> {
        if !self.touched() {
            return Ok(None);
        }
        let found = stage::collect(&self.repos.top, &self.upper, before, alive)?;
        // New objects can come as a pack.
        let fixed = self.repos.fixed.iter().filter(|path| !path.ends_with("objects/pack")).cloned().collect();
        let git = Git::new(&self.runner, &self.repos.top, &self.upper, &self.files, fixed, alive)
            .map_err(|e| Halt::Failed(format!("cannot run git: {e}")))?;
        let plans = self.look(&found, before, &git)?;
        let part = |plan| Part {
            plan,
            index: None,
            lock: None,
            refs: None,
            state: Vec::new(),
            began: false,
            moved: false,
            written: 0,
        };
        let parts: Vec<Part> = plans.into_iter().map(part).collect();
        let take = Take { staged: self, before, git, parts, broken: None, theirs: Vec::new() };
        Ok((!take.parts.is_empty()).then_some(take))
    }
}

impl Take<'_> {
    /// Stores the objects and takes every lock. After an error nothing changed but for objects that nothing refers to.
    /// `changes`: what the call does in the project. `hidden`: what the program could not see or change there.
    pub fn lock(&mut self, changes: &[Change], hidden: &BTreeSet<PathBuf>) -> Result<(), Halt> {
        let repos = &self.staged.repos;
        let mut kept = Vec::new();
        for part in &mut self.parts {
            let Some((snapshot, after)) = part.plan.index.take() else { continue };
            let place = repos.files(&repos.all[part.plan.repo]);
            // Git goes on when it cannot write a file. The index and the file would then tell different stories.
            for (path, entry) in place.iter().filter(|_| !hidden.is_empty()).flat_map(|_| &after) {
                if snapshot.entries.get(path) == Some(entry) {
                    continue;
                }
                let path = place.iter().map(|place| place.join(OsStr::from_bytes(path)));
                // A submodule is a folder whose files this entry does not change.
                let file = entry.iter().any(|(mode, ..)| mode != SUBMODULE);
                let denied =
                    path.filter(|path| covers(hidden, path) || (file && first_below(hidden, path).is_some()));
                kept.extend(denied.map(|path| Refusal::new(&path, "denied by the user's settings", DENIED)));
            }
            let written =
                changes.iter().filter(|change| matches!(change.kind, Kind::File | Kind::Symlink(_)));
            let below = written.filter_map(|change| change.path.strip_prefix(place.as_ref()?).ok());
            let below = below.map(|path| path.as_os_str().as_bytes());
            let files = below.filter(|path| after.contains_key(*path)).map(<[u8]>::to_vec).collect();
            part.index = Index::new(snapshot, after, files);
        }
        if !kept.is_empty() {
            return Err(Halt::Refused(kept));
        }
        for part in &self.parts {
            // The next steps wait for the slowest of these only.
            thread::scope(|scope| {
                let pack = (!part.plan.objects.is_empty()).then(|| scope.spawn(|| self.pack(&part.plan)));
                let index = part.index.as_ref().filter(|index| index.differs());
                let index = index.map(|index| scope.spawn(|| self.update(&part.plan, index)));
                let filtered = scope.spawn(|| self.filtered(part));
                let known = self.known(part, Sees::Changed);
                index.map_or(Ok(()), |index| index.join().map_err(|_| Halt::broken())?)?;
                known?;
                filtered.join().map_err(|_| Halt::broken())??;
                pack.map_or(Ok(()), |pack| pack.join().map_err(|_| Halt::broken())?)
            })?;
        }
        for part in self.parts.iter().filter(|part| !part.plan.objects.is_empty()) {
            self.store(&part.plan)?;
        }
        for i in 0..self.parts.len() {
            // New objects alone are in nobody's way.
            if self.parts[i].changes() {
                self.lock_part(i)?;
            }
        }
        Ok(())
    }

    /// Changes the repositories. After an error they are as before, or [`Take::broken`] says what is not.
    pub fn commit(&mut self) -> io::Result<()> {
        let done = self.fill().and_then(|()| {
            self.git.finish();
            self.look_again()?;
            self.steps()
        });
        if done.is_err() {
            let failed: Vec<String> = self.parts.iter().rev().flat_map(|part| self.undo(part)).collect();
            self.broken = (!failed.is_empty()).then(|| failed.join("; "));
        }
        done.map_err(io::Error::other)
    }

    /// Why a repository could not be put back to where it was.
    pub fn broken(&self) -> Option<&str> {
        self.broken.as_deref()
    }

    /// What somebody else did after every lock was taken, if [`Take::commit`] failed because of that.
    pub fn theirs(&self) -> &[(PathBuf, String)] {
        &self.theirs
    }

    /// How many things change: each reference, `HEAD` and the index.
    pub fn count(&self) -> usize {
        let one = |part: &Part| {
            let index = part.index.as_ref().is_some_and(Index::differs);
            let counted = part.plan.refs.len() + usize::from(part.plan.head.is_some()) + usize::from(index);
            // A merge that began or ended and changed nothing else.
            counted.max(usize::from(!part.plan.state.is_empty()))
        };
        self.parts.iter().map(one).sum()
    }

    /// For the audit log: each reference that moved.
    pub fn moved(&self) -> Vec<Moved> {
        let mut moved = Vec::new();
        for Part { plan, .. } in &self.parts {
            // Which submodule, if it is one.
            let of = Some(plan.repo).filter(|repo| *repo > 0).and_then(|_| {
                let own = self.repo(plan).own.strip_prefix(&self.staged.repos.top).ok()?;
                Some(format!("{}: ", own.display()))
            });
            let mut add = |name: &str, old: Option<&str>, new: Option<&str>| {
                let name = format!("{}{name}", of.as_deref().unwrap_or(""));
                moved.push(Moved([name, old.unwrap_or("none").into(), new.unwrap_or("none").into()]));
            };
            for change in &plan.refs {
                add(&change.name, change.old.as_deref(), change.new.as_deref());
            }
            if let Some((from, to)) = &plan.head {
                let (Head::Branch(from) | Head::Commit(from), Head::Branch(to) | Head::Commit(to)) =
                    (from, to);
                add("HEAD", Some(from), Some(to));
            }
        }
        moved
    }

    /// What the user has to know of commits that worked.
    pub fn hint(&self) -> Option<String> {
        let new = |Part { plan, .. }: &Part| {
            let branches = plan.refs.iter().filter(|change| change.name.starts_with("refs/heads/"));
            let head = plan.head.iter().filter_map(|(_, to)| match to {
                Head::Commit(to) => Some(to),
                Head::Branch(_) => None,
            });
            let mut names = branches.filter_map(|change| change.new.as_ref()).chain(head);
            names.any(|name| plan.objects.contains(name))
        };
        (self.staged.signs && self.parts.iter().any(new)).then(|| {
            "The user's Git settings ask for signatures, but programs cannot sign: these commits have none. Say so."
                .to_owned()
        })
    }

    fn repo(&self, plan: &Plan) -> &Repository {
        &self.staged.repos.all[plan.repo]
    }

    /// Changes the copy of the user's index: only what differs is replaced, so what Git knows about the other files, and
    /// what the user hid on purpose, stays.
    fn update(&self, plan: &Plan, index: &Index) -> Result<(), Halt> {
        let own = &self.repo(plan).own;
        let args = ["update-index", "-z", "--index-info"];
        let input = Input::Text(&index.difference.text);
        let ask = Ask { input, index: Some(&index.new), ..Ask::new(own, Sees::Live, &args) };
        let done = self.git.run(&ask)?;
        // It goes on after an entry that it does not take, such as a file below `.git`.
        if done.ok && done.err.is_empty() {
            return Ok(());
        }
        let why = super::process::message(&args, &done.err);
        Err(Halt::Refused(vec![Refusal::new(&own.join("index"), &why, INDEX)]))
    }

    /// Whether every object that something names is there, and of the right type.
    fn known(&self, part: &Part, sees: Sees) -> Result<(), Halt> {
        let (plan, repo) = (&part.plan, self.repo(&part.plan));
        let mut wanted: Vec<(PathBuf, String, &str)> = Vec::new();
        for change in &plan.refs {
            let of = match change.name.as_str() {
                "AUTO_MERGE" => "tree",
                name if name.starts_with("refs/tags/") => "",
                _ => "commit",
            };
            wanted.extend(change.new.iter().map(|new| (PathBuf::from(&change.name), new.clone(), of)));
        }
        if let Some((_, Head::Commit(to))) = &plan.head {
            wanted.push(("HEAD".into(), to.clone(), "commit"));
        }
        // For a merge of a tag, Git writes down the tag.
        let merge = repo.own.join("MERGE_HEAD");
        let commits = merged(&plan.state).into_iter().map(|object| format!("{object}^{{commit}}"));
        wanted.extend(commits.map(|object| (merge.clone(), object, "commit")));
        let index = repo.own.join("index");
        let blobs = part.index.iter().flat_map(|index| &index.difference.objects);
        wanted.extend(blobs.map(|object| (index.clone(), object.clone(), "blob")));
        if wanted.is_empty() {
            return Ok(());
        }
        let names: String = wanted.iter().map(|(_, object, _)| format!("{object}\n")).collect();
        let args = ["cat-file", "--batch-check=%(objecttype)"];
        let input = Input::Text(names.as_bytes());
        let types = self.git.ask(&Ask { input, ..Ask::new(&repo.own, sees, &args) })?;
        let types = String::from_utf8_lossy(&types);
        if types.lines().count() != wanted.len() {
            return Err(Halt::Failed("git cat-file: its answer cannot be read".into()));
        }
        let mut refused: Vec<Refusal> = Vec::new();
        for ((path, object, of), is) in wanted.iter().zip(types.lines()) {
            let right = if of.is_empty() { !is.ends_with(" missing") } else { is == *of };
            if !right && refused.last().is_none_or(|last| last.path != *path) {
                let why = if is.contains(' ') { "is missing".into() } else { format!("is a {is}") };
                refused.push(Refusal::new(path, &format!("the object {object} {why}"), MISSING));
            }
        }
        if refused.is_empty() {
            Ok(())
        } else {
            Err(Halt::Refused(refused))
        }
    }

    /// Whether a filter should have changed something that the program stored as it was.
    fn filtered(&self, part: &Part) -> Result<(), Halt> {
        let (repo, project) = (self.repo(&part.plan), &self.staged.repos.project);
        let place = self.staged.repos.files(repo).unwrap_or_else(|| project.clone());
        let index = part.index.as_ref().map(|index| &index.difference);
        let stored = self.staged.seen.stored().get(&repo.common).cloned().unwrap_or_default();
        filters::check(&self.git, repo, project, &place, &part.plan, &stored, index)
    }

    fn pack_file(&self, plan: &Plan) -> PathBuf {
        self.git.scratch().join(format!("pack-{}", plan.repo))
    }

    /// Lets Git pack the new objects as the program left them.
    fn pack(&self, plan: &Plan) -> Result<(), Halt> {
        let names: String = plan.objects.iter().map(|name| format!("{name}\n")).collect();
        let (input, pack) = (Input::Text(names.as_bytes()), self.pack_file(plan));
        let args = ["pack-objects", "-q", "--stdout"];
        let ask = Ask { input, out: Some(&pack), ..Ask::new(&self.repo(plan).own, Sees::Changed, &args) };
        self.git.ask(&ask).map(drop)
    }

    /// Lets Git check what is in the pack and store it in the user's repository.
    fn store(&self, plan: &Plan) -> Result<(), Halt> {
        let args: &[&str] = if plan.objects.len() <= FEW {
            &["unpack-objects", "-q", "--strict"]
        } else {
            &["index-pack", "--strict", "--stdin"]
        };
        // Before that: some of them can be there after a failure.
        let mut stored = self.staged.seen.stored();
        stored.entry(self.repo(plan).common.clone()).or_default().extend(plan.objects.iter().cloned());
        drop(stored);
        let pack = self.pack_file(plan);
        let ask = Ask { input: Input::File(&pack), ..Ask::new(&self.repo(plan).own, Sees::Writable, args) };
        self.git.ask(&ask).map(drop)
    }

    /// Takes the locks of one repository, the one of the index first, as Git does. Under them nobody else changes it.
    fn lock_part(&mut self, i: usize) -> Result<(), Halt> {
        let repo = self.staged.repos.all[self.parts[i].plan.repo].clone();
        let own = &repo.own;
        let lock = Lock::take(own.join("index.lock"), &self.git)?;
        if let Some(index) = self.parts[i].index.take_if(|index| !index.is_from(&own.join("index"))) {
            let snapshot = Snapshot::take(&self.git, &repo, &format!("again-{i}"))?;
            let index = Index::new(snapshot, index.after, index.files);
            if let Some(index) = index.as_ref().filter(|index| index.differs()) {
                self.update(&self.parts[i].plan, index)?;
            }
            self.parts[i].index = index;
        }
        let part = &self.parts[i];
        let mut lines = transaction(&part.plan.refs);
        if let Some((Head::Commit(from), Head::Commit(to))) =
            part.plan.head.as_ref().filter(|_| part.plan.head_goes_along())
        {
            lines.push_str(&format!("option no-deref\nupdate HEAD {to} {from}\n"));
        }
        if let Some((name, object)) = &part.plan.onto {
            // Without an object it must not exist.
            lines.push_str(&format!("verify {name} {}\n", object.as_deref().unwrap_or_default()));
        }
        let refs = thread::scope(|scope| {
            // A file can hold another object than its name says. It was stored under its true name.
            let known = (!part.plan.objects.is_empty()).then(|| scope.spawn(|| self.known(part, Sees::Live)));
            let refs = (!lines.is_empty()).then(|| self.prepare(own, &lines)).transpose();
            known.map_or(Ok(()), |known| known.join().map_err(|_| Halt::broken())?)?;
            refs
        })?;
        self.nobody_else(part)?;
        let old = |(name, _): &(&'static str, _)| {
            let old = index::read(&own.join(name));
            let old = old.map_err(|e| Halt::Failed(format!("cannot read {name}: {e}")))?;
            Ok((*name, old.map(|(text, _)| text)))
        };
        let state = part.plan.state.iter().map(old).collect::<Result<_, Halt>>()?;
        let part = &mut self.parts[i];
        (part.lock, part.refs, part.state) = (Some(lock), refs, state);
        Ok(())
    }

    /// Lets Git lock the references that `lines` change, and compare them with what they were.
    fn prepare(&self, own: &Path, lines: &str) -> Result<Transaction, Halt> {
        let mut refs = Transaction::start(&self.git, own, &self.staged.why)?;
        match refs.say(&self.git, &format!("start\n{lines}prepare\n"), "prepare")? {
            Ok(()) => Ok(refs),
            Err(why) if is_failure(&why) => Err(Halt::Failed(why)),
            Err(why) => Err(Halt::Theirs(vec![(self.staged.repos.top.clone(), why)])),
        }
    }

    /// Whether the references and the merge are as they were when the program started. The program did not see what somebody
    /// else did since then, and would undo it.
    fn nobody_else(&self, Part { plan, index, .. }: &Part) -> Result<(), Halt> {
        let repo = self.repo(plan);
        let mut paths: Vec<PathBuf> =
            ["HEAD"].iter().chain(&ROOTS).chain(&STATE).map(|name| repo.own.join(name)).collect();
        let moves = !plan.refs.is_empty() || plan.head.is_some();
        let staged = index.as_ref().is_some_and(Index::differs);
        if moves {
            paths.push(repo.common.join("packed-refs"));
        }
        if moves || staged {
            let list = "reftable/tables.list";
            paths.extend([repo.common.join(list), repo.own.join(list)]);
        }
        if staged {
            // What the program staged or took back is meant for the commit it saw.
            let head = fs::read_to_string(repo.own.join("HEAD")).unwrap_or_default();
            paths.extend(head.strip_prefix("ref: ").map(|name| repo.common.join(name.trim_end())));
        }
        // Others, such as `ORIG_HEAD`, belong to one worktree. They are in the list.
        let shared = plan.refs.iter().filter(|change| change.name.starts_with("refs/"));
        paths.extend(shared.map(|change| repo.common.join(&change.name)));
        // The files and the index are what is between these two.
        for head in plan.head.iter().flat_map(|(from, to)| [from, to]) {
            if let Head::Branch(name) = head {
                paths.push(repo.common.join(name));
            }
        }
        paths.sort();
        paths.dedup();
        let ended = repo.open.iter().filter(|path| !super::repo::exists(path));
        let mut theirs: Vec<_> = ended.map(|path| (path.clone(), "removed".to_owned())).collect();
        for path in paths {
            if self.before.changed_since(&path).map_err(|e| Halt::Failed(e.to_string()))? {
                theirs.push((path, "changed".to_owned()));
            }
        }
        if theirs.is_empty() {
            Ok(())
        } else {
            Err(Halt::Theirs(theirs))
        }
    }

    /// Putting the files in place took a while, and no lock keeps somebody from moving a `HEAD` that leads to a commit, as
    /// `git reset --soft` does.
    fn look_again(&mut self) -> Result<(), String> {
        for part in self.parts.iter().filter(|part| part.changes()) {
            match self.nobody_else(part) {
                Ok(()) => {}
                Err(Halt::Theirs(theirs)) => {
                    self.theirs = theirs;
                    return Err("somebody else changed the repository".into());
                }
                Err(halt) => return Err(said(halt)),
            }
        }
        Ok(())
    }

    /// Writes the new indexes into their locks. The files of the project are in place now, so Git can note which of them are
    /// what the entries say. Without that some of its commands refuse to work, such as `git merge --abort`, or take them for
    /// changed ones, such as `git diff-index`. Files that this call or an earlier one only wrote again are other ones for Git,
    /// too. Git looks at all files here, as it does for each `git commit`.
    fn fill(&mut self) -> Result<(), String> {
        for part in &mut self.parts {
            let (Some(index), Some(lock)) = (&part.index, &mut part.lock) else { continue };
            let own = &self.staged.repos.all[part.plan.repo].own;
            let project = Some(self.staged.repos.project.as_path());
            let ask = |args, input| {
                self.git.run(&Ask {
                    index: Some(&index.new),
                    project,
                    input,
                    ..Ask::new(own, Sees::Live, args)
                })
            };
            // It complains about files that are not staged as they are. Without a time Git compares the content itself.
            let refresh = &["update-index", "--refresh"];
            let again = ask(refresh, Input::None).map(|done| index.again(&done.out)).unwrap_or_default();
            if !again.is_empty() {
                let _ = ask(&["update-index", "-z", "--index-info"], Input::Text(&again));
                let _ = ask(refresh, Input::None);
            }
            let written =
                fs::read(&index.new).and_then(|new| lock.fill(&new, index.old.as_ref().map(|(_, old)| old)));
            written.map_err(|e| format!("cannot write {}: {e}", lock.path.display()))?;
        }
        Ok(())
    }

    fn steps(&mut self) -> Result<(), String> {
        let Self { staged, git, parts, .. } = self;
        let own = |plan: &Plan| &staged.repos.all[plan.repo].own;
        for part in parts.iter_mut() {
            if let Some(mut refs) = part.refs.take() {
                part.began = true;
                part.moved = part.plan.head_goes_along();
                refs.say(git, "commit\n", "commit").map_err(said)??;
                refs.end();
            }
        }
        for part in parts.iter_mut() {
            if let Some((from, to)) = part.plan.head.as_ref().filter(|_| !part.moved) {
                part.began = true;
                move_head(git, own(&part.plan), from, to)?;
                part.moved = true;
            }
        }
        for part in parts.iter_mut() {
            for (name, text) in &part.plan.state {
                part.began = true;
                replace(&own(&part.plan).join(name), text.as_deref())?;
                part.written += 1;
            }
        }
        for part in parts.iter_mut() {
            if let (Some(index), Some(lock)) = (&mut part.index, &mut part.lock) {
                let path = own(&part.plan).join("index");
                part.began = true;
                lock.place(&path).map_err(|e| format!("cannot replace {}: {e}", path.display()))?;
                index.placed = true;
            }
        }
        Ok(())
    }

    /// Puts back what [`Take::steps`] changed, all that can be. What could not is in the result.
    fn undo(&self, part: &Part) -> Vec<String> {
        if !part.began {
            return Vec::new();
        }
        let own = &self.repo(&part.plan).own;
        let index = part.index.iter().filter(|index| index.placed).map(|index| {
            let path = own.join("index");
            let lock = Lock::take(own.join("index.lock"), &self.git);
            let back = lock.map_err(|_| io::Error::other("it is locked")).and_then(|mut lock| {
                if !part.lock.as_ref().is_some_and(|ours| ours.is_at(&path)) {
                    return Err(io::Error::other("somebody changed it since then"));
                }
                match &index.old {
                    None => fs::remove_file(&path),
                    Some((bytes, old)) => lock.fill(bytes, Some(old)).and_then(|()| lock.place(&path)),
                }
            });
            back.map_err(|e| format!("cannot restore {}: {e}", path.display()))
        });
        let state = part.state.iter().take(part.written);
        let state = state.map(|(name, text)| replace(&own.join(name), text.as_deref()));
        let refs = std::iter::once_with(|| self.undo_refs(part, own));
        index.chain(state).chain(refs).filter_map(Result::err).collect()
    }

    /// It asks Git how far the changes got. Somebody else can have moved `HEAD` to the same place just before, and then it
    /// is not for ader to move it back, unless it leads to a new branch, which goes now.
    fn undo_refs(&self, Part { plan, moved, .. }: &Part, own: &Path) -> Result<(), String> {
        let now = References::read(&self.git, own, Sees::Live).map_err(said)?;
        let goes = |to: &Head| {
            let is = |change: &RefChange| matches!(to, Head::Branch(name) if *name == change.name);
            plan.refs.iter().any(|change| change.old.is_none() && is(change))
        };
        let there = |(_, to): &&(Head, Head)| now.head.as_ref() == Some(to) && (*moved || goes(to));
        if let Some((from, to)) = plan.head.as_ref().filter(there) {
            move_head(&self.git, own, to, from)?;
        }
        let moved = plan.refs.iter().filter(|change| now.object(&change.name) == change.new.as_deref());
        let back: Vec<RefChange> = moved
            .map(|RefChange { name, old, new }| RefChange {
                name: name.clone(),
                old: new.clone(),
                new: old.clone(),
            })
            .collect();
        if !back.is_empty() {
            let mut refs = Transaction::start(&self.git, own, &self.staged.why).map_err(said)?;
            let commands = format!("start\n{}prepare\ncommit\n", transaction(&back));
            refs.say(&self.git, &commands, "commit").map_err(said)??;
            refs.end();
        }
        Ok(())
    }
}

/// Whether Git could not write, or somebody else was there: it says both in the same way.
fn is_failure(why: &str) -> bool {
    FAILURES.iter().any(|failure| why.contains(failure))
}

/// What to say of an error where nothing can stop the call any more.
fn said(halt: Halt) -> String {
    match halt {
        Halt::Failed(why) => why,
        other => format!("{other:?}"),
    }
}

/// The lines for `git update-ref --stdin`. Every one says what is there now.
fn transaction(refs: &[RefChange]) -> String {
    let line = |RefChange { name, old, new }: &RefChange| match (old, new) {
        (old, Some(new)) => {
            // Zeros: it must not exist.
            let old = old.clone().unwrap_or_else(|| "0".repeat(new.len()));
            format!("update {name} {new} {old}\n")
        }
        (Some(old), None) => format!("delete {name} {old}\n"),
        (None, None) => String::new(),
    };
    refs.iter().map(line).collect()
}

/// Git does not move `HEAD` and the branch it leads to in one transaction. `git switch -` reads in the log where `HEAD` was
/// before, and only in these words.
fn move_head(git: &Git<'_>, own: &Path, from: &Head, to: &Head) -> Result<(), String> {
    let why = format!("checkout: moving from {} to {}", from.short(), to.short());
    let mut args = match to {
        Head::Branch(name) => ["symbolic-ref", "-m", &why, "HEAD", name].to_vec(),
        Head::Commit(object) => ["update-ref", "--no-deref", "-m", &why, "HEAD", object].to_vec(),
    };
    if let (Head::Commit(old), Head::Commit(_)) = (from, to) {
        args.push(old);
    }
    git.ask(&Ask::new(own, Sees::Writable, &args)).map(drop).map_err(said)
}

/// Writes a file of the user's repository, or removes it. Nobody sees half of it.
fn replace(path: &Path, text: Option<&[u8]>) -> Result<(), String> {
    let Some(text) = text else {
        return index::put(path, None).map_err(|e| format!("cannot remove {}: {e}", path.display()));
    };
    let mut new = path.as_os_str().to_owned();
    new.push(".lock");
    let new = Path::new(&new);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(new)
        .map_err(|e| format!("cannot create {}: {e}", new.display()))?;
    file.write_all(text).and_then(|()| fs::rename(new, path)).map_err(|e| {
        let _ = fs::remove_file(new);
        format!("cannot write {}: {e}", path.display())
    })
}

/// The lock of an index, which is also where the next one is written. It goes when this does.
struct Lock {
    path: PathBuf,
    file: File,
    placed: bool,
}

impl Lock {
    fn take(path: PathBuf, git: &Git<'_>) -> Result<Self, Halt> {
        let until = Instant::now() + PATIENCE;
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok(Self { path, file, placed: false }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(Halt::Failed(format!("cannot create {}: {e}", path.display()))),
            }
            if Instant::now() >= until {
                let why = "another Git process holds it, or ended without removing it";
                return Err(Halt::Theirs(vec![(path, why.into())]));
            }
            git.alive()?;
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// `old`: the index that it takes the place of. A file that changed in the same moment as that one was written is found
    /// by the time of the index alone, so the new one keeps it.
    fn fill(&mut self, index: &[u8], old: Option<&Metadata>) -> io::Result<()> {
        self.file.write_all(index)?;
        if let Some(old) = old {
            self.file.set_permissions(old.permissions())?;
            self.file.set_times(FileTimes::new().set_modified(old.modified()?))?;
        }
        Ok(())
    }

    /// Whether what this wrote is at `path`, and nothing else.
    fn is_at(&self, path: &Path) -> bool {
        let there = fs::symlink_metadata(path);
        there.is_ok_and(|there| self.file.metadata().is_ok_and(|ours| untouched(&there, &ours)))
    }

    fn place(&mut self, index: &Path) -> io::Result<()> {
        // Somebody can take it for a leftover.
        if !self.is_at(&self.path) {
            return Err(io::Error::other("somebody removed its lock"));
        }
        fs::rename(&self.path, index)?;
        self.placed = true;
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if !self.placed && self.is_at(&self.path) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::process::message;
    use super::*;

    #[test]
    fn a_full_disk_is_nobody_elses_work() {
        // Git names the reason last.
        let (name, folder) = ("n".repeat(250), "folder/".repeat(100));
        let long = format!(
            "fatal: prepare: cannot lock ref 'refs/heads/{name}': Unable to create '/{folder}.git/refs/heads/{name}.lock': \
             No space left on device"
        );
        assert!(is_failure(&message(&["update-ref"], long.as_bytes())));
        for why in [
            "fatal: prepare: cannot lock ref 'refs/heads/a': Unable to create '/p/.git/refs/heads/a.lock': No space left on device",
            "fatal: prepare: cannot update ref 'refs/heads/a': couldn't write '/p/.git/refs/heads/a.lock'",
            "fatal: prepare: reftable: transaction prepare: I/O error",
        ] {
            assert!(is_failure(why), "{why}");
        }
        for why in [
            "fatal: prepare: cannot lock ref 'refs/heads/a': Unable to create '/p/.git/refs/heads/a.lock': File exists.",
            "fatal: prepare: cannot lock ref 'refs/heads/a': is at 1111 but expected 2222",
            "fatal: prepare: cannot lock ref 'refs/heads/a/b': 'refs/heads/a' exists; cannot create 'refs/heads/a/b'",
            "fatal: prepare: reftable: transaction prepare: data concurrently modified",
        ] {
            assert!(!is_failure(why), "{why}");
        }
    }
}
