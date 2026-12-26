//! Somebody else is at work while the changes are being put into the project.
use std::time::{Duration, Instant};

use super::*;
use crate::seen::lock_parent;

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// The project as it is now. What the test does next gets a later time, also from a slow clock.
fn now(p: &Project) -> Before {
    let (mut listed, mut dirs) = (Listed::default(), vec![p.root.clone()]);
    while let Some(dir) = dirs.pop() {
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().map(Result::unwrap).collect();
        listed.add(&dir, &fs::symlink_metadata(&dir).unwrap(), &entries);
        dirs.extend(entries.iter().map(fs::DirEntry::path).filter(|path| path.is_dir()));
    }
    let before = Before::now(&p.root, tempfile::tempdir().unwrap().path(), listed).unwrap();
    thread::sleep(Duration::from_millis(20));
    before
}

/// Applies what else is in `a`, then `a/x`, then `z/end`. The commit has to wait before `z`, because another run
/// holds its lock. Then `meanwhile` is called.
fn during_the_commit(p: &Project, meanwhile: impl FnOnce()) -> Result<Applied, ApplyError> {
    since(p, &now(p), meanwhile)
}

fn since(p: &Project, before: &Before, meanwhile: impl FnOnce()) -> Result<Applied, ApplyError> {
    put(&p.upper.join("a/x"), "program");
    put(&p.upper.join("z/end"), "program");
    let found = collect(&p.root, &p.upper, &alive).unwrap();
    let held = lock_parent(&p.root.join("z/end")).unwrap();
    thread::scope(|scope| {
        let commit = scope.spawn(|| apply(&found.changes, &p.homes(), before, &alive));
        let start = Instant::now();
        while fs::read_to_string(p.root.join("a/x")).ok().as_deref() != Some("program") {
            assert!(start.elapsed() < Duration::from_secs(60) && !commit.is_finished());
            thread::sleep(Duration::from_millis(1));
        }
        meanwhile();
        drop(held);
        commit.join().unwrap()
    })
}

fn old(files: &[&str]) -> Project {
    let p = project();
    files.iter().for_each(|file| put(&p.root.join(file), "old"));
    p
}

#[test]
fn everything_that_happened_before_the_commit_is_named_and_nothing_is_touched() {
    let p = old(&["a/x", "b/x", "c/x", "d/x", "e/deep/x", "e/deep/y", "other/x"]);
    ["a/x", "b/x", "c/x", "d/x", "e"].iter().for_each(|file| put(&p.upper.join(file), "program"));
    let (found, before) = (collect(&p.root, &p.upper, &alive).unwrap(), now(&p));
    fs::rename(p.root.join("a"), p.root.join("moved")).unwrap();
    fs::rename(p.root.join("b"), p.root.join("before")).unwrap();
    fs::rename(p.root.join("other"), p.root.join("b")).unwrap();
    fs::write(p.root.join("c/x"), "edit").unwrap();
    fs::remove_file(p.root.join("e/deep/x")).unwrap();
    let error = apply(&found.changes, &p.homes(), &before, &alive).unwrap_err();
    let expected = [("a", "removed"), ("b", "replaced"), ("c/x", "changed"), ("e/deep", "changed")];
    assert_eq!(error.theirs, expected.map(|(path, what)| (p.root.join(path), what.to_owned())));
    assert!(error.restored && !error.began, "{error:?}");
}

#[test]
fn a_directory_with_another_number_but_the_old_time_is_the_same_one() {
    // Some network file systems give out new numbers.
    let p = old(&["a/x", "other/x"]);
    put(&p.upper.join("a/x"), "program");
    let mut before = now(&p);
    before.listed.add(&p.root.join("a"), &fs::metadata(p.root.join("other")).unwrap(), &[]);
    let found = collect(&p.root, &p.upper, &alive).unwrap();
    assert_eq!(apply(&found.changes, &p.homes(), &before, &alive).unwrap().count, 1);
}

#[test]
fn an_edit_during_the_commit_undoes_it_and_stays() {
    let p = old(&["a/x", "z/end"]);
    let error = during_the_commit(&p, || fs::write(p.root.join("z/end"), "edit").unwrap()).unwrap_err();
    assert!(error.restored && error.began, "{error:?}");
    assert_eq!(error.theirs, [(p.root.join("z/end"), "changed".to_owned())]);
    assert_eq!((read(&p.root.join("a/x")), read(&p.root.join("z/end"))), ("old".into(), "edit".into()));
    assert!(!p.apply.exists());
}

#[test]
fn undoing_the_commit_leaves_what_somebody_else_wrote_over_its_files() {
    let p = old(&["a/x", "a/removed", "a/other", "z/end"]);
    for file in ["a/new", "a/dir/deep/file", "a/other"] {
        put(&p.upper.join(file), "program");
    }
    put(&p.upper.join("a/removed"), "");
    if !mark(&p.upper.join("a/removed"), "whiteout", b"y") {
        return eprintln!("SKIPPED: no user xattrs here");
    }
    let edited = ["a/x", "a/removed", "a/new", "a/dir/deep/file", "z/end"];
    let error = during_the_commit(&p, || {
        edited.iter().for_each(|file| fs::write(p.root.join(file), "edit").unwrap());
    })
    .unwrap_err();
    assert!(!error.restored, "{error:?}");
    for file in edited {
        assert_eq!(read(&p.root.join(file)), "edit", "{file}");
    }
    assert_eq!(read(&p.root.join("a/other")), "old");
    for (path, times) in [("a/x", 1), ("a/removed", 1), ("a/new", 1), ("a/dir", 1), ("a/other", 0)] {
        let said = error.message.matches(&format!("{}: ", p.root.join(path).display())).count();
        assert_eq!(said, times, "{path}: {error:?}");
    }
    // The two originals under an edit are still there.
    let kept = fs::read_dir(&error.kept[0])
        .unwrap()
        .filter(|e| fs::read_to_string(e.as_ref().unwrap().path()).is_ok_and(|text| text == "old"));
    assert_eq!(kept.count(), 2, "{error:?}");
}

#[test]
fn renames_of_the_commit_itself_are_not_taken_for_an_edit() {
    // One file with three names before, and another one with three names from the program.
    let p = old(&["a/x"]);
    for path in ["a/y", "a/z", "z/end"] {
        fs::create_dir_all(p.root.join("z")).unwrap();
        fs::hard_link(p.root.join("a/x"), p.root.join(path)).unwrap();
    }
    put(&p.upper.join("a/x"), "program");
    fs::hard_link(p.upper.join("a/x"), p.upper.join("a/y")).unwrap();
    fs::create_dir_all(p.upper.join("a/new")).unwrap();
    fs::hard_link(p.upper.join("a/x"), p.upper.join("a/new/z")).unwrap();
    let applied = during_the_commit(&p, || ()).unwrap();
    assert_eq!(applied.count, 4);
    assert_eq!((read(&p.root.join("a/z")), read(&p.root.join("z/end"))), ("old".into(), "program".into()));

    // And back again: every file is known to be the commit's own.
    let p = old(&["a/x", "a/y", "z/end"]);
    put(&p.upper.join("a/x"), "program");
    fs::hard_link(p.upper.join("a/x"), p.upper.join("a/y")).unwrap();
    fs::create_dir_all(p.upper.join("a/new")).unwrap();
    fs::hard_link(p.upper.join("a/x"), p.upper.join("a/new/z")).unwrap();
    let error = during_the_commit(&p, || fs::write(p.root.join("z/end"), "edit").unwrap()).unwrap_err();
    assert!(error.restored, "{error:?}");
    assert_eq!((read(&p.root.join("a/x")), read(&p.root.join("a/y"))), ("old".into(), "old".into()));
    assert!(!p.root.join("a/new").exists());
}

/// Another text of the same length, and the time from before.
fn edit_unnoticed(path: &Path, text: &str) {
    let before = fs::metadata(path).unwrap();
    assert_eq!(before.len(), text.len() as u64);
    fs::write(path, text).unwrap();
    File::options().write(true).open(path).unwrap().set_modified(before.modified().unwrap()).unwrap();
}

#[test]
fn an_edit_with_the_old_size_and_time_is_seen_behind_the_commits_own_rename() {
    // In a file from before, and in one that the program made.
    let p = old(&["a/x"]);
    fs::create_dir(p.root.join("z")).unwrap();
    let end = p.root.join("z/end");
    fs::hard_link(p.root.join("a/x"), &end).unwrap();
    let error = during_the_commit(&p, || edit_unnoticed(&end, "new")).unwrap_err();
    assert_eq!(error.theirs, [(end.clone(), "changed".to_owned())]);
    assert_eq!(read(&end), "new");

    let p = old(&["a/b", "a/x", "z/end"]);
    put(&p.upper.join("a/x"), "program");
    fs::hard_link(p.upper.join("a/x"), p.upper.join("a/b")).unwrap();
    let error = during_the_commit(&p, || {
        edit_unnoticed(&p.root.join("a/b"), "my edit");
        fs::write(p.root.join("z/end"), "edit").unwrap();
    })
    .unwrap_err();
    assert!(!error.restored, "{error:?}");
    assert_eq!(["a/b", "a/x"].map(|file| read(&p.root.join(file))), ["my edit"; 2]);
}

#[test]
fn a_mode_change_is_undone_with_every_mode_bit() {
    for what in ["removed", "replaced"] {
        let p = old(&["a/x", "z/end", "d/e/f", "gone/f", "next/f"]);
        chmod(&p.root.join("d/e"), 0o2775);
        let closed = ["d/e", "gone"].map(|dir| p.upper.join(dir));
        for dir in &closed {
            fs::create_dir_all(dir).unwrap();
            chmod(dir, 0o555);
        }
        // The change of the first directory is done when the second one turns out to be gone.
        let gone = p.root.join("gone");
        let error = during_the_commit(&p, || {
            fs::remove_dir_all(&gone).unwrap();
            if what == "replaced" {
                fs::rename(p.root.join("next"), &gone).unwrap();
            }
        })
        .unwrap_err();
        closed.iter().for_each(|dir| chmod(dir, 0o755));
        assert!(error.restored && error.began, "{error:?}");
        assert_eq!(error.theirs, [(gone, what.to_owned())]);
        assert_eq!(mode_of(&p.root.join("d/e")), 0o2775);
    }
}

#[test]
fn a_directory_removed_or_replaced_during_the_commit_is_a_conflict() {
    for (what, mode, listed) in [
        ("removed", false, true),
        ("removed", true, true),
        ("replaced", false, true),
        ("replaced", true, true),
        // Beyond the limit of the walk before the program.
        ("removed", false, false),
        ("replaced", false, false),
    ] {
        let p = old(&["a/x", "z/end", "z/closed/file", "next/end", "next/closed/file"]);
        if mode {
            fs::create_dir_all(p.upper.join("z/closed")).unwrap();
            chmod(&p.upper.join("z/closed"), 0o555);
        }
        let mut before = now(&p);
        if !listed {
            before.listed = Listed::default();
        }
        let error = since(&p, &before, || {
            fs::rename(p.root.join("z"), p.root.join("before")).unwrap();
            if what == "replaced" {
                fs::rename(p.root.join("next"), p.root.join("z")).unwrap();
            }
        })
        .unwrap_err();
        assert!(error.restored, "{error:?}");
        assert_eq!(error.theirs, [(p.root.join("z"), what.to_owned())]);
        for file in ["a/x", "before/end", if what == "replaced" { "z/end" } else { "next/end" }] {
            assert_eq!(read(&p.root.join(file)), "old", "{what}: {file}");
        }
    }
}

/// Makes the changes one by one. `prepared` are the files that take the places.
struct Steps {
    p: Project,
    found: Vec<Change>,
}

impl Steps {
    fn new(old_files: &[&str], changed: &[&str]) -> Self {
        let p = old(old_files);
        changed.iter().for_each(|file| put(&p.upper.join(file), "program"));
        let found = collect(&p.root, &p.upper, &alive).unwrap().changes;
        fs::create_dir_all(&p.apply).unwrap();
        Self { p, found }
    }

    fn make(&self, commit: &mut Commit<'_>, i: usize) -> io::Result<Option<Id>> {
        let at = |name: &str| self.p.apply.join(format!("{name}-{i}"));
        fs::write(at("new"), "program").unwrap();
        commit.replace(&self.found[i], Some(at("new")), at("old"), at("trash"))
    }

    /// Puts what was prepared as `new` to `path`, where nothing is.
    fn place(&self, commit: &mut Commit<'_>, path: &str, new: &str) {
        let [new, aside, trash] = [new.into(), format!("old-{new}"), format!("trash-{new}")]
            .map(|name: String| self.p.apply.join(name));
        commit.exchange(&self.p.root.join(path), None, Some(new), aside, trash).unwrap();
    }
}

#[test]
fn a_directory_exchanged_between_two_changes_keeps_them_together() {
    for undo in [false, true] {
        let steps = Steps::new(&["z/a", "z/b", "next/b"], &["z/a", "z/b"]);
        let (root, homes, before) = (&steps.p.root, steps.p.homes(), now(&steps.p));
        let mut commit = Commit::new(Check::new(&homes, &before));
        steps.make(&mut commit, 0).unwrap();
        fs::rename(root.join("z"), root.join("moved")).unwrap();
        fs::rename(root.join("next"), root.join("z")).unwrap();
        steps.make(&mut commit, 1).unwrap();
        if undo {
            assert_eq!(commit.roll_back(), [""; 0]);
        }
        let expected = if undo { "old" } else { "program" };
        assert_eq!(["moved/a", "moved/b"].map(|file| read(&root.join(file))), [expected; 2]);
        assert_eq!(read(&root.join("z/b")), "old");
        assert!(!root.join("z/a").exists());
    }
}

#[test]
fn what_happens_right_before_or_after_a_rename_is_seen() {
    let steps = Steps::new(&["a", "b", "dir/deep/file", "gone"], &["a"]);
    let (root, homes, before) = (&steps.p.root, steps.p.homes(), now(&steps.p));
    let commit = || Commit::new(Check::new(&homes, &before));
    let aside = |name: &str| steps.p.apply.join(name);
    let seen = ["b", "dir", "gone"].map(|path| Some(fs::symlink_metadata(root.join(path)).unwrap()));
    fs::write(root.join("b"), "edit").unwrap();
    fs::write(root.join("dir/deep/file"), "edit").unwrap();
    fs::remove_file(root.join("gone")).unwrap();
    // `None`: nothing was there.
    let last_moment = seen.into_iter().chain([None]).zip(["b", "dir", "gone", "b"]);
    for ((seen, path), what) in last_moment.zip(["changed", "changed", "removed", "new"]) {
        let mut commit = commit();
        fs::write(aside("new"), "program").unwrap();
        commit
            .exchange(&root.join(path), seen, Some(aside("new")), aside("old"), aside("trash"))
            .unwrap_err();
        assert_eq!(commit.theirs, [(root.join(path), what.to_owned())]);
        assert_eq!(commit.roll_back(), [""; 0]);
        assert_eq!(
            (read(&root.join("b")), read(&root.join("dir/deep/file"))),
            ("edit".into(), "edit".into())
        );
    }
    let mut other = commit();
    other.chmod(&root.join("dir"), conflict::id(&fs::metadata(root).unwrap()), 0o700).unwrap_err();
    assert_eq!(other.theirs, [(root.join("dir"), "replaced".to_owned())]);
    // Changed after it was put there.
    let mut commit = commit();
    steps.make(&mut commit, 0).unwrap();
    fs::write(root.join("a"), "edit").unwrap();
    let failed = commit.roll_back();
    assert!(failed.len() == 1 && failed[0].contains("their version stays"), "{failed:?}");
    assert_eq!((read(&root.join("a")), read(&aside("old-0"))), ("edit".into(), "old".into()));
}

#[test]
fn undoing_the_commit_leaves_another_directory_in_the_same_place_alone() {
    let files = ["in/a", "in/gone", "mode/a", "next/in/a", "next/mode/a", "next/made/a"];
    let steps = Steps::new(&files, &["in/a"]);
    let (root, homes, before) = (&steps.p.root, steps.p.homes(), now(&steps.p));
    let mut commit = Commit::new(Check::new(&homes, &before));
    steps.make(&mut commit, 0).unwrap();
    // The program removed this one.
    let (gone, kept) = (root.join("in/gone"), steps.p.apply.join("kept"));
    let seen = fs::metadata(&gone).unwrap();
    commit.exchange(&gone, Some(seen), None, kept.clone(), steps.p.apply.join("unused")).unwrap();
    commit.set_mode(&root.join("mode"), 0o700).unwrap();
    fs::create_dir(steps.p.apply.join("empty")).unwrap();
    steps.place(&mut commit, "made", "empty");
    chmod(&root.join("next/mode"), 0o750);
    for dir in ["in", "mode", "made"] {
        fs::rename(root.join(dir), root.join(format!("moved-{dir}"))).unwrap();
        fs::rename(root.join("next").join(dir), root.join(dir)).unwrap();
    }
    let failed = commit.roll_back();
    assert_eq!(failed.len(), 4, "{failed:?}");
    assert!(kept.exists() && !gone.exists());
    assert_eq!(["in/a", "mode/a", "made/a"].map(|file| read(&root.join(file))), ["old"; 3]);
    assert_eq!(mode_of(&root.join("mode")), 0o750);
}

#[test]
fn the_commits_own_rename_does_not_hide_an_edit_under_another_name() {
    // In a file from before: under the first name the program wrote the same.
    let steps = Steps::new(&["a"], &["a", "b"]);
    let (root, homes) = (&steps.p.root, steps.p.homes());
    fs::hard_link(root.join("a"), root.join("b")).unwrap();
    put(&steps.p.upper.join("b"), "other");
    let before = now(&steps.p);
    let mut commit = Commit::new(Check::new(&homes, &before));
    fs::write(root.join("a"), "program").unwrap();
    steps.make(&mut commit, 0).unwrap();
    steps.make(&mut commit, 1).unwrap_err();
    assert_eq!(commit.theirs, [(root.join("b"), "changed".to_owned())]);

    // In a file from the program: the edit comes before its second name is there.
    let steps = Steps::new(&[], &["a", "b"]);
    let (root, homes, before) = (&steps.p.root, steps.p.homes(), now(&steps.p));
    let [first, second] = ["first", "second"].map(|name| steps.p.apply.join(name));
    fs::write(&first, "program").unwrap();
    fs::hard_link(&first, second).unwrap();
    let mut check = Check::new(&homes, &before);
    check.know(&first).unwrap();
    let mut commit = Commit::new(check);
    steps.place(&mut commit, "a", "first");
    edit_unnoticed(&root.join("a"), "my edit");
    steps.place(&mut commit, "b", "second");
    assert_eq!(commit.roll_back().len(), 1);
    assert_eq!(read(&root.join("a")), "my edit");
}
