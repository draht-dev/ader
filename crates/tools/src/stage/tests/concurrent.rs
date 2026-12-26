//! Somebody else is at work while the changes are being put into the project.
use std::time::{Duration, Instant};

use super::*;

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// Applies `a/x`, whatever else is in `a`, and `z/end`. The commit has to wait before `z`, because another run
/// holds its lock. Then `meanwhile` is called.
fn during_the_commit(p: &Project, meanwhile: impl FnOnce()) -> Result<Applied, ApplyError> {
    put(&p.upper.join("a/x"), "program");
    put(&p.upper.join("z/end"), "program");
    let found = collect(&p.root, &p.upper, &alive).unwrap();
    let before = Before::now(&p.root, &p.upper, HashMap::new(), false).unwrap();
    let held = lock_parent(&p.root.join("z/end")).unwrap();
    thread::scope(|scope| {
        let commit = scope.spawn(|| apply(&found.changes, &p.homes(), &before, &alive));
        let since = Instant::now();
        while fs::read_to_string(p.root.join("a/x")).ok().as_deref() != Some("program") {
            assert!(since.elapsed() < Duration::from_secs(60) && !commit.is_finished());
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
fn an_edit_during_the_commit_undoes_it_and_stays() {
    let p = old(&["a/x", "z/end"]);
    // Not in force yet.
    put(&p.upper.join(".gitignore"), "/z/\n");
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
fn undoing_the_commit_leaves_the_output_of_a_later_build_without_a_word() {
    let p = old(&["a/x", "z/end"]);
    put(&p.root.join(".gitignore"), "/a/\n");
    let error = during_the_commit(&p, || {
        fs::write(p.root.join("a/x"), "later build").unwrap();
        fs::write(p.root.join("z/end"), "edit").unwrap();
    })
    .unwrap_err();
    assert!(error.restored, "{error:?}");
    assert_eq!(read(&p.root.join("a/x")), "later build");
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

#[test]
fn an_edit_with_the_old_size_and_time_is_seen_behind_the_commits_own_rename() {
    let p = old(&["a/x"]);
    fs::create_dir(p.root.join("z")).unwrap();
    let end = p.root.join("z/end");
    fs::hard_link(p.root.join("a/x"), &end).unwrap();
    let error = during_the_commit(&p, || {
        let time = fs::metadata(&end).unwrap().modified().unwrap();
        fs::write(&end, "new").unwrap();
        File::options().write(true).open(&end).unwrap().set_modified(time).unwrap();
    })
    .unwrap_err();
    assert_eq!(error.theirs, [(end.clone(), "changed".to_owned())]);
    assert_eq!(read(&end), "new");
}

#[test]
fn a_mode_change_is_undone_with_every_mode_bit() {
    let p = old(&["a/x", "z/end", "d/e/f", "gone/f"]);
    chmod(&p.root.join("d/e"), 0o2775);
    let closed = ["d/e", "gone"].map(|dir| p.upper.join(dir));
    for dir in &closed {
        fs::create_dir_all(dir).unwrap();
        chmod(dir, 0o555);
    }
    // The change of the first directory is done when the second one turns out to be gone.
    let error = during_the_commit(&p, || fs::remove_dir_all(p.root.join("gone")).unwrap()).unwrap_err();
    closed.iter().for_each(|dir| chmod(dir, 0o755));
    assert!(error.restored && error.began, "{error:?}");
    assert_eq!(mode_of(&p.root.join("d/e")), 0o2775);
}

#[test]
fn a_folder_removed_during_the_commit_is_left_out_if_all_is_build_output_and_a_conflict_if_not() {
    for (rules, mode, left_out) in
        [("/a/\n/z/", false, true), ("/a/\n/z/", true, true), ("/z/", false, false), ("", true, false)]
    {
        let p = old(&["a/x", "z/end", "z/closed/file"]);
        put(&p.root.join(".gitignore"), rules);
        if mode {
            fs::create_dir_all(p.upper.join("z/closed")).unwrap();
            chmod(&p.upper.join("z/closed"), 0o555);
        }
        let result = during_the_commit(&p, || fs::remove_dir_all(p.root.join("z")).unwrap());
        let z = [(p.root.join("z"), "removed".to_owned())];
        match result {
            Ok(applied) if left_out => assert_eq!((applied.count, &applied.gone[..]), (1, &z[..])),
            Err(error) if !left_out => assert_eq!((error.restored, &error.theirs[..]), (true, &z[..])),
            other => panic!("{rules:?} {mode}: {other:?}"),
        }
        assert_eq!(read(&p.root.join("a/x")), if left_out { "program" } else { "old" });
        assert!(!p.root.join("z").exists());
    }
}
