//! Somebody else is at work while the changes are being put into the project.
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use super::*;
use crate::seen::lock_parent;

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// The project as it is now. What the test does next gets a later time, also from a slow clock.
fn now(p: &Project) -> Before {
    now_in(p, &p.root)
}

/// The same for a program that may only write in `root`.
fn now_in(p: &Project, root: &Path) -> Before {
    let (mut listed, mut dirs) = (Listed::default(), vec![root.to_owned()]);
    while let Some(dir) = dirs.pop() {
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().map(Result::unwrap).collect();
        listed.add(&dir, &fs::symlink_metadata(&dir).unwrap(), &entries);
        dirs.extend(entries.iter().map(fs::DirEntry::path).filter(|path| path.is_dir()));
    }
    let job = tempfile::tempdir().unwrap();
    let before = Before::now(&p.root, job.path(), &[root.to_owned()], listed).unwrap();
    thread::sleep(Duration::from_millis(20));
    before
}

fn changes(p: &Project, before: &Before) -> Vec<Change> {
    crate::stage::collect(&p.root, &p.upper, before, &alive).unwrap().changes
}

/// Applies what else is in `a`, then `a/x`, then `z/end`. The commit has to wait before `z`, because another run
/// holds its lock. Then `meanwhile` is called.
fn during_the_commit(p: &Project, meanwhile: impl FnOnce()) -> Result<Applied, ApplyError> {
    since(p, &now(p), meanwhile)
}

fn since(p: &Project, before: &Before, meanwhile: impl FnOnce()) -> Result<Applied, ApplyError> {
    put(&p.upper.join("a/x"), "program");
    put(&p.upper.join("z/end"), "program");
    let found = changes(p, before);
    let held = lock_parent(&p.root.join("z/end")).unwrap();
    thread::scope(|scope| {
        let commit = scope.spawn(|| apply(&found, &p.homes(), before, &alive));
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

/// Removes the directory `dir` and makes another one there. Whether that one got the number of the old one.
fn make_anew(dir: &Path, mode: u32) -> bool {
    let number = |dir: &Path| fs::metadata(dir).unwrap().ino();
    let old = number(dir);
    fs::remove_dir_all(dir).unwrap();
    fs::create_dir(dir).unwrap();
    chmod(dir, mode);
    number(dir) == old
}

/// Repeats `once` until [`make_anew`] has made one with the old number.
fn with_the_old_number(once: impl Fn() -> bool) {
    if !(0..10).any(|_| once()) {
        eprintln!("SKIPPED: this file system gave no number to two directories");
    }
}

#[test]
fn everything_that_happened_before_the_commit_is_named_and_nothing_is_touched() {
    let p = old(&["a/x", "b/x", "c/x", "d/x", "e/deep/x", "e/deep/y", "other/x"]);
    ["a/x", "b/x", "c/x", "d/x", "e"].iter().for_each(|file| put(&p.upper.join(file), "program"));
    let before = now(&p);
    let found = changes(&p, &before);
    fs::rename(p.root.join("a"), p.root.join("moved")).unwrap();
    fs::rename(p.root.join("b"), p.root.join("before")).unwrap();
    fs::rename(p.root.join("other"), p.root.join("b")).unwrap();
    fs::write(p.root.join("c/x"), "edit").unwrap();
    fs::remove_file(p.root.join("e/deep/x")).unwrap();
    let error = apply(&found, &p.homes(), &before, &alive).unwrap_err();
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
    assert_eq!(apply(&changes(&p, &before), &p.homes(), &before, &alive).unwrap().count, 1);
}

#[test]
fn another_directory_above_a_write_root_is_a_conflict() {
    for (what, outside) in [("replaced", false), ("removed", false), ("removed", true)] {
        let p = old(&["pkg/src/a", "other/src/a"]);
        let root = p.root.join("pkg/src");
        put(&p.upper.join("a"), "program");
        let before = now_in(&p, &root);
        fs::rename(p.root.join("pkg"), p.root.join("was")).unwrap();
        if what == "replaced" {
            fs::rename(p.root.join("other"), p.root.join("pkg")).unwrap();
        }
        // What is prepared for a write root outside the project waits in that root.
        let home = match outside {
            true => Home { root: root.clone(), base: root.clone(), dir: root.join("apply") },
            false => Home { root: root.clone(), ..p.homes().remove(0) },
        };
        let found = crate::stage::collect(&root, &p.upper, &before, &alive).unwrap().changes;
        let error = apply(&found, &[home], &before, &alive).unwrap_err();
        assert_eq!(error.theirs, [(p.root.join("pkg"), what.to_owned())]);
        assert!(error.restored && !p.apply.exists(), "{error:?}");
        let file = if what == "replaced" { "pkg/src/a" } else { "was/src/a" };
        assert_eq!(read(&p.root.join(file)), "old");
    }
}

#[test]
fn a_write_root_in_which_the_program_changed_nothing_can_go_away() {
    let p = old(&["src/file", "out/file"]);
    let homes = ["out", "src"].map(|name| Home { root: p.root.join(name), ..p.homes().remove(0) });
    put(&p.upper.join("src/file"), "program");
    let before = now(&p);
    fs::rename(p.root.join("out"), p.root.join("moved")).unwrap();
    assert_eq!(apply(&changes(&p, &before), &homes, &before, &alive).unwrap().count, 1);
}

/// Applies the same 4 MiB that somebody else wrote as well. `tenth` is called while the two are compared.
fn both_the_same(p: &Project, tenth: &(dyn Fn() -> Result<(), Stop> + Sync)) -> Result<Applied, ApplyError> {
    let (text, calls) = ("program ".repeat(1 << 19), AtomicUsize::new(0));
    put(&p.upper.join("a"), &text);
    let before = now(p);
    put(&p.root.join("a"), &text);
    let done = apply(&changes(p, &before), &p.homes(), &before, &|| {
        // The first call is for the file that is ready.
        let ready = fs::metadata(p.apply.join("new-0")).is_ok_and(|file| file.len() == text.len() as u64);
        if ready && calls.fetch_add(1, Ordering::Relaxed) == 10 {
            tenth()?;
        }
        Ok(())
    });
    assert!(calls.into_inner() > 10);
    done
}

#[test]
fn a_file_that_is_written_while_it_is_compared_is_a_conflict() {
    let p = old(&["a"]);
    let error = both_the_same(&p, &|| {
        // The time from before, in a part that was read already.
        let time = fs::metadata(p.root.join("a")).unwrap().modified().unwrap();
        let mut file = File::options().write(true).open(p.root.join("a")).unwrap();
        file.write_all(b"my edit").unwrap();
        file.set_modified(time).unwrap();
        Ok(())
    })
    .unwrap_err();
    assert_eq!((error.began, error.theirs), (false, vec![(p.root.join("a"), "changed".to_owned())]));
    assert!(read(&p.root.join("a")).starts_with("my edit"));

    let p = old(&["a"]);
    assert_eq!(both_the_same(&p, &alive).unwrap().count, 1);
}

#[test]
fn the_look_before_the_commit_ends_with_the_call() {
    let p = old(&["a"]);
    let error = both_the_same(&p, &|| Err(Stop::ScriptDeadline)).unwrap_err();
    assert_eq!(error.stopped, Some(Stop::ScriptDeadline));

    // In a directory that goes away, the clock is looked at as well.
    let calls = |files: usize| {
        let p = old(&["dir/file"]);
        (0..files).for_each(|i| put(&p.root.join(format!("dir/deep/{i}")), "old"));
        put(&p.upper.join("dir"), "program");
        let (before, calls) = (now(&p), AtomicUsize::new(0));
        let count = || {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        };
        apply(&changes(&p, &before), &p.homes(), &before, &count).unwrap();
        calls.into_inner()
    };
    assert_eq!(calls(10 * TICK_EVERY), calls(0) + 10);
}

#[test]
fn an_edit_during_the_commit_undoes_it_and_stays() {
    // Also if they had written the same as the program before.
    for same in [false, true] {
        let p = old(&["a/x", "z/end"]);
        let before = now(&p);
        if same {
            put(&p.root.join("z/end"), "program");
        }
        let error = since(&p, &before, || fs::write(p.root.join("z/end"), "edit").unwrap()).unwrap_err();
        assert!(error.restored && error.began, "{error:?}");
        assert_eq!(error.theirs, [(p.root.join("z/end"), "changed".to_owned())]);
        assert_eq!((read(&p.root.join("a/x")), read(&p.root.join("z/end"))), ("old".into(), "edit".into()));
        assert!(!p.apply.exists());
    }
}

#[test]
fn the_same_text_during_the_commit_is_no_conflict_unless_comparing_it_takes_long() {
    for (size, conflict) in [(CHUNK, false), (CHUNK + 1, true)] {
        let p = old(&["a/x", "z/a", "z/end"]);
        let text = "x".repeat(size);
        put(&p.upper.join("z/a"), &text);
        let done = during_the_commit(&p, || fs::write(p.root.join("z/a"), &text).unwrap());
        assert_eq!(done.map_or_else(|e| e.theirs, |_| Vec::new()).len(), usize::from(conflict), "{size}");
        assert_eq!(read(&p.root.join("a/x")), if conflict { "old" } else { "program" });
    }
}

#[test]
fn a_file_that_another_run_is_replacing_is_not_removed() {
    let p = old(&["a/x"]);
    put(&p.upper.join("a/x"), "program");
    let (file, before) = (p.root.join("a/x"), now(&p));
    let found = changes(&p, &before);
    let held = lock_parent(&file).unwrap();
    fs::rename(&file, p.root.join("aside")).unwrap();
    let done = thread::scope(|scope| {
        let apply = scope.spawn(|| apply(&found, &p.homes(), &before, &alive));
        while !p.apply.join("new-0").exists() {
            assert!(!apply.is_finished());
        }
        thread::sleep(Duration::from_millis(50));
        fs::write(&file, "program").unwrap();
        drop(held);
        apply.join().unwrap()
    });
    assert_eq!(done.unwrap().count, 1);
}

#[test]
fn a_directory_that_somebody_else_closed_is_a_conflict() {
    for during in [false, true] {
        let p = old(&["a/x", "z/end"]);
        let (dir, before) = (p.root.join("z"), now(&p));
        let close = || chmod(&dir, 0o555);
        let error = if during {
            since(&p, &before, close).unwrap_err()
        } else {
            put(&p.upper.join("z/end"), "program");
            close();
            apply(&changes(&p, &before), &p.homes(), &before, &alive).unwrap_err()
        };
        assert_eq!(mode_of(&dir), 0o555);
        chmod(&dir, 0o755);
        assert!(error.restored && error.began == during, "{error:?}");
        assert_eq!(error.theirs, [(dir, "changed".to_owned())]);
        assert_eq!(["a/x", "z/end"].map(|file| read(&p.root.join(file))), ["old"; 2]);
    }
}

#[test]
fn a_directory_that_nobody_can_look_into_does_not_go_away() {
    let p = old(&["a/closed/x"]);
    let closed = p.root.join("a/closed");
    chmod(&closed, 0o000);
    let done = apply(&[removal(p.root.join("a"))], &p.homes(), &later(), &alive);
    chmod(&closed, 0o755);
    assert_eq!(done.unwrap_err().theirs, [(closed.clone(), "changed".to_owned())]);
    assert_eq!(read(&closed.join("x")), "old");
}

#[test]
fn a_closed_directory_further_up_is_no_obstacle() {
    let p = old(&["a/b/x"]);
    let before = now(&p);
    put(&p.upper.join("a/b/x"), "program");
    chmod(&p.root.join("a"), 0o555);
    let done = apply(&changes(&p, &before), &p.homes(), &before, &alive);
    let mode = mode_of(&p.root.join("a"));
    chmod(&p.root.join("a"), 0o755);
    done.unwrap();
    assert_eq!((mode, read(&p.root.join("a/b/x"))), (0o555, "program".into()));
}

#[test]
fn an_edit_of_a_new_file_does_not_go_to_its_other_names() {
    // The program made one file with two names. Somebody writes to the first one before the second one is there.
    for (second, theirs) in [("z/b", None), ("z/b", Some("program")), ("z/dir/deep/b", None)] {
        let p = old(&["a/x", "z/end"]);
        put(&p.upper.join("a/x"), "program");
        fs::create_dir_all(p.upper.join(second).parent().unwrap()).unwrap();
        fs::hard_link(p.upper.join("a/x"), p.upper.join(second)).unwrap();
        let error = during_the_commit(&p, || {
            fs::write(p.root.join("a/x"), "my edit").unwrap();
            theirs.iter().for_each(|text| fs::write(p.root.join(second), text).unwrap());
        })
        .unwrap_err();
        assert!(!error.restored, "{error:?}");
        assert_eq!(read(&p.root.join("a/x")), "my edit");
        assert_eq!(fs::read_to_string(p.root.join(second)).ok().as_deref(), theirs);
        assert_eq!(count_files(&error.kept[0]), 3, "the original, and what the program made: {error:?}");
    }
}

#[test]
fn undoing_the_commit_does_not_bring_back_what_somebody_else_removed() {
    let p = old(&["a/removed", "a/moved", "a/dir/file", "a/x", "z/end"]);
    ["a/removed", "a/moved", "a/new", "a/dir/file"]
        .iter()
        .for_each(|file| put(&p.upper.join(file), "program"));
    if !mark(&p.upper.join("a/dir"), "opaque", b"y") {
        return eprintln!("SKIPPED: no user xattrs here");
    }
    let at = |file: &str| p.root.join(file);
    let error = during_the_commit(&p, || {
        ["a/removed", "a/new"].iter().for_each(|file| fs::remove_file(at(file)).unwrap());
        fs::rename(at("a/moved"), at("a/elsewhere")).unwrap();
        // The time of the directory tells nothing: some programs set it back.
        let time = fs::metadata(at("a/dir")).unwrap().modified().unwrap();
        thread::sleep(Duration::from_millis(20));
        fs::rename(at("a/dir/file"), at("a/saved")).unwrap();
        File::open(at("a/dir")).unwrap().set_modified(time).unwrap();
        fs::write(at("z/end"), "edit").unwrap();
    })
    .unwrap_err();
    assert_eq!(error.theirs, [(at("z/end"), "changed".to_owned())]);
    for (path, times) in [("a/removed", 1), ("a/moved", 1), ("a/dir", 1), ("a/new", 0), ("a/x", 0)] {
        let said = error.message.matches(&format!("{}: somebody else ", at(path).display())).count();
        assert_eq!(said, times, "{path}: {error:?}");
    }
    ["a/removed", "a/moved", "a/dir/file", "a/new"]
        .iter()
        .for_each(|file| assert!(!at(file).exists(), "{file}"));
    assert_eq!(["a/elsewhere", "a/saved", "a/x"].map(|file| read(&at(file))), ["program", "program", "old"]);
    // The three originals are not lost.
    let kept = &error.kept[0];
    let files = fs::read_dir(kept).unwrap().flatten().map(|e| e.path());
    let old = files.map(|path| if path.is_dir() { path.join("file") } else { path });
    assert_eq!(old.filter(|path| fs::read_to_string(path).is_ok_and(|text| text == "old")).count(), 3);
}

#[test]
fn a_directory_can_only_get_one_mode() {
    // The one from before and somebody else's, whether the walk before the program got there, and whether the
    // program's 700 is in conflict with it.
    for (first, theirs, listed, conflict) in [
        (0o755, 0o700, true, false),
        (0o755, 0o750, true, true),
        (0o755, 0o2755, true, true),
        (0o2755, 0o2755, true, false),
        (0o755, 0o750, false, true),
    ] {
        let p = old(&["dir/x"]);
        let (live, upper) = (p.root.join("dir"), p.upper.join("dir"));
        chmod(&live, first);
        let mut before = now(&p);
        if !listed {
            before.listed = Listed::default();
        }
        fs::create_dir(&upper).unwrap();
        chmod(&upper, 0o700);
        let found = changes(&p, &before);
        chmod(&live, theirs);
        let done = apply(&found, &p.homes(), &before, &alive);
        assert_eq!(done.is_err_and(|e| e.theirs == [(live.clone(), "changed".to_owned())]), conflict);
        assert_eq!(mode_of(&live), if conflict { theirs } else { 0o700 });
    }
}

#[test]
fn a_directory_moved_to_where_the_program_made_one_keeps_its_modes() {
    // Its own time and those of the directories in it are older than the program.
    for (mode, conflict) in [(0o755, true), (0o700, false)] {
        let p = old(&["other/private/mine", "x"]);
        chmod(&p.root.join("other/private"), 0o700);
        let before = now(&p);
        ["made/private/new", "x"].iter().for_each(|file| put(&p.upper.join(file), "program"));
        chmod(&p.upper.join("made/private"), mode);
        fs::rename(p.root.join("other"), p.root.join("made")).unwrap();
        let done = apply(&changes(&p, &before), &p.homes(), &before, &alive);
        let private = p.root.join("made/private");
        let theirs = if conflict { vec![(private.clone(), "new".to_owned())] } else { Vec::new() };
        assert_eq!(done.map_or_else(|e| e.theirs, |_| Vec::new()), theirs);
        assert_eq!((mode_of(&private), read(&private.join("mine"))), (0o700, "old".into()));
        assert_eq!(private.join("new").exists(), !conflict);
        assert_eq!(read(&p.root.join("x")), if conflict { "old" } else { "program" });
    }
}

#[test]
fn a_directory_made_during_the_commit_keeps_its_mode_also_with_the_number_of_the_old_one() {
    // The program's mode is set before the files, and undone at the end, or it is set after them.
    for (program, theirs, what) in [(0o700, 0o700, "undone"), (0o555, 0o755, "late")] {
        with_the_old_number(|| {
            let p = old(&["a/x", "dir/file", "z/end"]);
            let (dir, upper) = (p.root.join("dir"), p.upper.join("dir"));
            chmod(&dir, 0o755);
            fs::create_dir(&upper).unwrap();
            chmod(&upper, program);
            let mut same_number = false;
            let done = during_the_commit(&p, || {
                same_number = make_anew(&dir, theirs);
                if what == "undone" {
                    fs::write(p.root.join("z/end"), "edit").unwrap();
                }
            });
            let mode = mode_of(&dir);
            [&dir, &upper].iter().for_each(|dir| chmod(dir, 0o755));
            assert_eq!(mode, theirs, "{what}: {done:?}");
            let place = if what == "undone" { "z/end".into() } else { dir.clone() };
            let word = if what == "undone" { "changed" } else { "replaced" };
            assert_eq!(done.unwrap_err().theirs, [(p.root.join(place), word.to_owned())]);
            same_number
        });
    }
}

#[test]
fn a_directory_made_anew_before_the_commit_is_another_one_also_with_the_number_of_the_old_one() {
    // What the program did with the old one: it opened it for everybody, or made a file in it.
    for mode in [0o755, 0o700] {
        with_the_old_number(|| {
            let p = old(&["dir/file", "else"]);
            let (dir, upper) = (p.root.join("dir"), p.upper.join("dir"));
            chmod(&dir, 0o700);
            put(&p.upper.join("else"), "program");
            fs::create_dir(&upper).unwrap();
            chmod(&upper, mode);
            if mode == 0o700 {
                put(&upper.join("new"), "program");
            }
            let before = now(&p);
            let same_number = make_anew(&dir, 0o700);
            let error = apply(&changes(&p, &before), &p.homes(), &before, &alive).unwrap_err();
            assert_eq!(error.theirs, [(dir.clone(), "replaced".to_owned())], "{mode:o}");
            assert_eq!((mode_of(&dir), count_files(&dir)), (0o700, 0));
            assert_eq!(read(&p.root.join("else")), "old");
            same_number
        });
    }
}

#[test]
fn the_set_group_id_bit_of_somebody_else_is_not_lost() {
    // The program wrote the same text, and left the directory as it was.
    let p = old(&["dir/file"]);
    let (dir, file) = (p.root.join("dir"), p.root.join("dir/file"));
    chmod(&file, 0o755);
    chmod(&dir, 0o2755);
    put(&p.upper.join("dir/file"), "old");
    chmod(&p.upper.join("dir/file"), 0o755);
    chmod(&p.upper.join("dir"), 0o2755);
    let before = now(&p);
    chmod(&dir, 0o750);
    assert_eq!(apply(&changes(&p, &before), &p.homes(), &before, &alive).unwrap().count, 1);
    assert_eq!(mode_of(&dir), 0o750);

    let before = now(&p);
    chmod(&file, 0o2755);
    let error = apply(&changes(&p, &before), &p.homes(), &before, &alive).unwrap_err();
    assert_eq!((error.theirs, mode_of(&file)), (vec![(file, "changed".to_owned())], 0o2755));
}

#[test]
fn a_mode_set_by_somebody_else_during_the_commit_stays() {
    // What the program did to a directory, whose mode somebody else sets after the first file is in place, and
    // whether that is in the way of the program.
    for (mode, conflict) in [(0o777, false), (0o555, true)] {
        let p = old(&["a/x", "dir/file", "z/end"]);
        let (dir, upper) = (p.root.join("dir"), p.upper.join("dir"));
        fs::create_dir(&upper).unwrap();
        chmod(&upper, mode);
        let error = during_the_commit(&p, || {
            chmod(&dir, 0o750);
            if !conflict {
                fs::write(p.root.join("z/end"), "edit").unwrap();
            }
        })
        .unwrap_err();
        chmod(&upper, 0o755);
        assert!(error.restored && error.began, "{error:?}");
        let place = if conflict { dir.clone() } else { p.root.join("z/end") };
        assert_eq!(error.theirs, [(place, "changed".to_owned())]);
        assert_eq!(mode_of(&dir), 0o750);
    }
}

#[test]
fn a_mode_change_is_undone_unless_somebody_else_set_the_mode_since() {
    // Before or after the program's file is put into the directory that it closed for others.
    for name in ["z", "a/dir"] {
        for (theirs, mode) in [("nothing", 0o755), ("a file", 0o755), ("the same mode", 0o700)] {
            let p = old(&["a/dir/end", "a/x", "z/end", "zz/file"]);
            let dir = p.root.join(name);
            chmod(&dir, 0o755);
            ["a/dir/end", "zz/file"].iter().for_each(|file| put(&p.upper.join(file), "program"));
            fs::create_dir_all(p.upper.join(name)).unwrap();
            chmod(&p.upper.join(name), 0o700);
            let error = during_the_commit(&p, || {
                let done = if name == "z" { "old" } else { "program" };
                assert_eq!((mode_of(&dir), read(&dir.join("end"))), (0o700, done.to_owned()));
                thread::sleep(Duration::from_millis(20));
                match theirs {
                    "a file" => put(&dir.join("mine"), "mine"),
                    "the same mode" => [0o750, 0o700].iter().for_each(|mode| chmod(&dir, *mode)),
                    _ => {}
                }
                fs::write(p.root.join("zz/file"), "edit").unwrap();
            })
            .unwrap_err();
            assert_eq!(error.theirs, [(p.root.join("zz/file"), "changed".to_owned())]);
            assert_eq!((mode_of(&dir), error.restored), (mode, mode == 0o755), "{theirs}: {error:?}");
            assert_eq!(read(&dir.join("end")), "old");
            assert_eq!(count_files(&dir), if theirs == "a file" { 2 } else { 1 });
        }
    }
}

#[test]
fn an_original_that_stays_aside_has_its_own_mode_there() {
    // It is opened up to be moved.
    let p = old(&["a/dir/file", "a/x", "z/end"]);
    let dir = p.root.join("a/dir");
    chmod(&dir, 0o1555);
    put(&p.upper.join("a/dir/new"), "program");
    if !mark(&p.upper.join("a/dir"), "opaque", b"y") {
        return eprintln!("SKIPPED: no user xattrs here");
    }
    let error = during_the_commit(&p, || {
        put(&dir.join("mine"), "mine");
        fs::write(p.root.join("z/end"), "edit").unwrap();
    })
    .unwrap_err();
    let original = error.kept[0].join("old-0");
    let mode = mode_of(&original);
    chmod(&original, 0o755);
    assert_eq!((mode, read(&original.join("file"))), (0o1555, "old".into()), "{error:?}");
    assert_eq!((read(&dir.join("mine")), read(&dir.join("new"))), ("mine".into(), "program".into()));
}

#[test]
fn what_somebody_else_does_with_a_new_directory_during_the_commit_stays() {
    // A directory that its owner cannot write gets its mode after the commit, all others have it from the start.
    let p = old(&["a/x", "a/swapped/file", "z/end"]);
    let made = ["a/closed", "a/gone", "a/kept", "a/swapped", "a/touched", "a/open"];
    let at = |path: &str| p.root.join(path);
    let modes = |mode: u32| made.iter().for_each(|dir| chmod(&p.upper.join(dir), mode));
    made.iter().for_each(|dir| put(&p.upper.join(dir).join("file"), "program"));
    if !mark(&p.upper.join("a/swapped"), "opaque", b"y") {
        return eprintln!("SKIPPED: no user xattrs here");
    }
    modes(0o555);
    chmod(&p.upper.join("a/open"), 0o775);
    let done = during_the_commit(&p, || {
        assert_eq!(["a/kept", "a/open"].map(|dir| mode_of(&at(dir))), [0o755, 0o775]);
        thread::sleep(Duration::from_millis(20));
        chmod(&at("a/closed"), 0o750);
        fs::remove_dir_all(at("a/gone")).unwrap();
        fs::rename(at("a/swapped"), at("a/moved")).unwrap();
        fs::create_dir(at("a/swapped")).unwrap();
        chmod(&at("a/swapped"), 0o755);
        chmod(&at("a/touched"), 0o755);
        chmod(&at("a/open"), 0o700);
    });
    let mode = mode_of(&at("a/kept"));
    chmod(&at("a/kept"), 0o755);
    modes(0o755);
    assert_eq!((done.unwrap().count, mode), (8, 0o555));
    let theirs = ["a/closed", "a/moved", "a/swapped", "a/touched", "a/open"];
    assert_eq!(theirs.map(|dir| mode_of(&at(dir))), [0o750, 0o755, 0o755, 0o755, 0o700]);
    assert_eq!(["a/closed", "a/kept", "a/moved"].map(|dir| read(&at(dir).join("file"))), ["program"; 3]);
    assert!(!at("a/gone").exists() && count_files(&at("a/swapped")) == 0);
}

#[test]
fn undoing_the_commit_brings_nothing_back_into_a_directory_with_the_number_of_the_old_one() {
    with_the_old_number(|| {
        let p = old(&["a/gone", "a/x", "z/end"]);
        put(&p.upper.join("a/gone"), "");
        if !mark(&p.upper.join("a/gone"), "whiteout", b"y") {
            return true;
        }
        let (dir, mut same_number) = (p.root.join("a"), false);
        let error = during_the_commit(&p, || {
            same_number = make_anew(&dir, 0o755);
            fs::write(p.root.join("z/end"), "edit").unwrap();
        })
        .unwrap_err();
        assert_eq!((count_files(&dir), error.restored), (0, false), "{error:?}");
        same_number
    });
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

    fn make(&self, commit: &mut Commit<'_>, i: usize) -> io::Result<Option<fs::Metadata>> {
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

/// Sets the mode of the directory at `path` to 700, if it is the one at `seen`.
fn close(commit: &mut Commit<'_>, path: &Path, seen: &Path) -> io::Result<()> {
    let meta = fs::metadata(seen).unwrap();
    commit.chmod(path, which(seen, &meta), meta.mode() & ALL_MODE, 0o700)
}

#[test]
fn a_directory_exchanged_between_two_changes_keeps_them_together() {
    for undo in [false, true] {
        let steps = Steps::new(&["z/a", "z/b", "next/b"], &["z/a", "z/b"]);
        let (root, before) = (&steps.p.root, now(&steps.p));
        let mut commit = Commit::new(Check::new(&before));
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
    let steps = Steps::new(&["a", "b", "dir/deep/file", "swapped/x", "other/x", "gone"], &["a"]);
    let (root, before) = (&steps.p.root, now(&steps.p));
    let commit = || Commit::new(Check::new(&before));
    let aside = |name: &str| steps.p.apply.join(name);
    let places = ["b", "dir", "swapped", "gone"];
    let seen = places.map(|path| Some(fs::symlink_metadata(root.join(path)).unwrap()));
    fs::write(root.join("b"), "edit").unwrap();
    fs::write(root.join("dir/deep/file"), "edit").unwrap();
    fs::rename(root.join("swapped"), root.join("before")).unwrap();
    fs::rename(root.join("other"), root.join("swapped")).unwrap();
    fs::remove_file(root.join("gone")).unwrap();
    // The program removed it as well.
    commit().exchange(&root.join("gone"), seen[3].clone(), None, aside("old"), aside("trash")).unwrap();
    // `None`: nothing was there.
    let last_moment = seen.into_iter().chain([None]).zip(places.into_iter().chain(["b"]));
    for ((seen, path), what) in last_moment.zip(["changed", "changed", "changed", "removed", "new"]) {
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
    // The whole directory went away.
    let mut last = commit();
    let place = root.join("away/x");
    last.exchange(&place, None, Some(aside("new")), aside("old"), aside("trash")).unwrap_err();
    assert_eq!(last.theirs, [(root.join("away"), "removed".to_owned())]);
    for (path, seen, what) in [("dir", root.clone(), "replaced"), ("gone", root.join("dir"), "removed")] {
        let mut commit = commit();
        close(&mut commit, &root.join(path), &seen).unwrap_err();
        assert_eq!(commit.theirs, [(root.join(path), what.to_owned())]);
    }
    // In a directory that is gone, there is nothing to undo.
    let (swapped, mut last) = (root.join("swapped"), commit());
    close(&mut last, &swapped, &swapped).unwrap();
    fs::remove_dir_all(&swapped).unwrap();
    assert_eq!(last.roll_back(), [""; 0]);
    // It holds the lock that the next one takes.
    drop(last);
    // Changed after it was put there.
    let mut commit = commit();
    steps.make(&mut commit, 0).unwrap();
    fs::write(root.join("a"), "edit").unwrap();
    let failed = commit.roll_back();
    assert!(failed.len() == 1 && failed[0].contains("their version stays"), "{failed:?}");
    assert_eq!((read(&root.join("a")), read(&aside("old-0"))), ("edit".into(), "old".into()));
}

#[test]
fn undoing_the_commit_leaves_another_file_with_an_older_time_alone() {
    // Some file systems do not give a file a new time when it is renamed.
    let p = old(&["theirs"]);
    let before = now(&p);
    put(&p.root.join("ours"), "program");
    let placed = fs::metadata(p.root.join("ours")).unwrap();
    let theirs = p.root.join("theirs");
    assert!(!Check::new(&before).take_back(&theirs, &p.root.join("trash"), &placed).unwrap());
    assert!(theirs.exists());
}

#[test]
fn undoing_the_commit_leaves_another_directory_in_the_same_place_alone() {
    let files = ["in/a", "in/gone", "mode/a", "next/in/a", "next/mode/a", "next/made/a"];
    let steps = Steps::new(&files, &["in/a"]);
    let (root, before) = (&steps.p.root, now(&steps.p));
    let mut commit = Commit::new(Check::new(&before));
    steps.make(&mut commit, 0).unwrap();
    // The program removed this one.
    let (gone, kept) = (root.join("in/gone"), steps.p.apply.join("kept"));
    let seen = fs::metadata(&gone).unwrap();
    commit.exchange(&gone, Some(seen), None, kept.clone(), steps.p.apply.join("unused")).unwrap();
    close(&mut commit, &root.join("mode"), &root.join("mode")).unwrap();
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
    let root = &steps.p.root;
    fs::hard_link(root.join("a"), root.join("b")).unwrap();
    put(&steps.p.upper.join("b"), "other");
    let before = now(&steps.p);
    let mut check = Check::new(&before);
    fs::write(root.join("a"), "program").unwrap();
    let first = &steps.found[0];
    assert!(matches!(check.look(first, &first.path, Some(&Ticker::new(&alive))), Ok(Place::There(_))));
    let mut commit = Commit::new(check);
    steps.make(&mut commit, 0).unwrap();
    steps.make(&mut commit, 1).unwrap_err();
    assert_eq!(commit.theirs, [(root.join("b"), "changed".to_owned())]);

    // In a file from the program: the edit comes before its second name is there.
    let steps = Steps::new(&[], &["a", "b"]);
    let (root, before) = (&steps.p.root, now(&steps.p));
    let [first, second] = ["first", "second"].map(|name| steps.p.apply.join(name));
    fs::write(&first, "program").unwrap();
    fs::hard_link(&first, &second).unwrap();
    let mut check = Check::new(&before);
    check.know(&first).unwrap();
    let mut commit = Commit::new(check);
    steps.place(&mut commit, "a", "first");
    edit_unnoticed(&root.join("a"), "my edit");
    let aside = ["aside", "trash"].map(|name| steps.p.apply.join(name));
    let [aside, trash] = aside;
    commit.exchange(&root.join("b"), None, Some(second), aside, trash).unwrap_err();
    assert_eq!(commit.theirs, [(root.join("b"), "changed".to_owned())]);
    assert_eq!(commit.roll_back().len(), 1);
    assert_eq!(read(&root.join("a")), "my edit");
}
