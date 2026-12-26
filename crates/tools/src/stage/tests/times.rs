//! What time the program's files get in the project.
use std::time::{Duration, SystemTime};

use super::*;

/// The times, in seconds since the start of the program, that `files` have after a run of ten seconds. The program
/// wrote them at the given second. Somebody else wrote `edit` at the third. There are `more` old sources.
fn placed(files: &[(&str, i64)], edit: &str, more: usize) -> Vec<f64> {
    let p = project();
    let start = SystemTime::now() - Duration::from_secs(10);
    let at = |path: &Path, second: i64| {
        let distance = Duration::from_secs(second.unsigned_abs());
        let time = if second < 0 { start - distance } else { start + distance };
        File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    };
    for (name, text) in [(".gitignore", "/target/\n*.log\n"), ("src/old", ""), ("target/old", "")] {
        put(&p.root.join(name), text);
        at(&p.root.join(name), -9);
    }
    for i in 0..more {
        put(&p.root.join(format!("src/{i}")), "");
        at(&p.root.join(format!("src/{i}")), -9);
    }
    if !edit.is_empty() {
        put(&p.root.join(edit), "edit");
        at(&p.root.join(edit), 3);
    }
    for (name, second) in files {
        put(&p.upper.join(name), "program");
        at(&p.upper.join(name), *second);
    }
    let roots = ["src", "target"].map(|dir| p.root.join(dir));
    let homes = roots.clone().map(|root| Home { root, ..p.homes().remove(0) });
    let since = start.duration_since(SystemTime::UNIX_EPOCH).unwrap();
    let before = Before {
        started: (since.as_secs() as i64, since.subsec_nanos().into()),
        dirs: roots.map(|dir| (dir.clone(), id(&fs::symlink_metadata(dir).unwrap()))).into(),
        complete: true,
    };
    let found = collect(&p.root, &p.upper, &alive).unwrap();
    apply(&found.changes, &homes, &before, &alive).unwrap();
    let times = files.iter().map(|(name, _)| {
        let time = fs::metadata(p.root.join(name)).unwrap().modified().unwrap();
        time.duration_since(start).map_or_else(|e| -e.duration().as_secs_f64(), |d| d.as_secs_f64())
    });
    times.collect()
}

fn in_order(times: &[f64], from: f64, to: f64) {
    let ends = [&[from][..], times, &[to]].concat();
    assert!(ends.is_sorted_by(|a, b| a < b), "{ends:?}");
}

#[test]
fn output_alone_keeps_its_times() {
    for edit in ["", "target/other", "src/other.log", ".git/index", ".ader/log"] {
        assert_eq!(placed(&[("target/a", 2), ("target/b", 4)], edit, 0), [2.0, 4.0], "{edit}");
    }
}

#[test]
fn changed_sources_are_as_new_as_their_arrival_and_what_was_built_from_them_follows() {
    let times = placed(&[("target/a", 2), ("src/b", 4), ("target/c", 6), ("target/new/d", 8)], "", 0);
    in_order(&times, 9.999, 60.0);
}

#[test]
fn a_build_from_the_old_sources_during_the_synchronization_is_older_than_the_new_ones() {
    let p = project();
    for (name, text) in [(".gitignore", "/target/\n"), ("src/old", ""), ("target/theirs", "")] {
        put(&p.root.join(name), text);
    }
    put(&p.upper.join("src/a"), "new");
    let found = collect(&p.root, &p.upper, &alive).unwrap();
    let mut before = Before::now(&p.root, &p.upper, HashMap::new(), false).unwrap();
    before.started.0 -= 10;
    let build = |file: &File| {
        // Longer than a tick of the file system's clock.
        thread::sleep(Duration::from_millis(20));
        fs::write(p.root.join("target/theirs"), "old")?;
        file.sync_all()
    };
    apply_with_sync(&found.changes, &p.homes(), &before, &alive, &build).unwrap();
    let time = |name| fs::metadata(p.root.join(name)).unwrap().modified().unwrap();
    assert!(time("src/a") > time("target/theirs"));
}

#[test]
fn output_is_older_than_an_edit_that_the_program_may_not_have_seen() {
    let files = [("target/a", 2), ("target/c", 6), ("target/end", 9), ("src/b", 4), ("src/new/d", 5)];
    for edit in ["src/other", "other", "new/other"] {
        let times = placed(&files, edit, 0);
        in_order(&times[..3], 0.0, 3.0);
        in_order(&times[3..], 9.999, 60.0);
    }
    // Nobody looks for one everywhere in a very large project.
    in_order(&placed(&files, "", 1000)[..3], 0.0, 0.001);
    in_order(&placed(&files, "", 900)[..3], 9.999, 60.0);
}

#[test]
fn a_time_that_the_program_chose_itself_stays() {
    let files = [("target/archived", -1000), ("target/future", 1000), ("src/archived", -1000)];
    assert_eq!(placed(&files, "src/other", 0), [-1000.0, 1000.0, -1000.0]);
}
