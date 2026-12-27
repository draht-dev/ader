use super::*;

// Include both an individual replacement and a whole new subtree in the same commit.
fn changes(n: usize) -> (Project, Vec<Change>) {
    let p = project();
    put(&p.root.join("a"), "old");
    put(&p.upper.join("a"), "new");
    for i in 1..n {
        put(&p.upper.join(format!("dir/sub/{i}")), "content");
    }
    let found = collect(&p.root, &p.upper, &alive).unwrap();
    (p, found.changes)
}

fn unchanged(p: &Project, error: &ApplyError) {
    assert!(error.restored && error.kept.is_empty(), "{error:?}");
    assert_eq!(fs::read_to_string(p.root.join("a")).unwrap(), "old");
    assert!(!p.root.join("dir").exists() && !p.apply.exists());
}

#[test]
fn a_failing_sync_even_the_last_aborts_before_anything_is_committed() {
    for (n, fail_at) in [(1, 1), (259, 1), (259, 155), (259, 259)] {
        let (p, changes) = changes(n);
        let calls = AtomicUsize::new(0);
        let sync = |file: &File| {
            file.sync_all()?;
            if calls.fetch_add(1, Ordering::SeqCst) + 1 == fail_at {
                return Err(io::Error::other("injected sync failure"));
            }
            Ok(())
        };
        let error = apply_with_sync(&changes, &p.homes(), &later(), &alive, &sync).unwrap_err();
        assert!(error.stopped.is_none() && error.message.contains("injected sync failure"), "{error:?}");
        unchanged(&p, &error);
    }
}

#[test]
fn a_stop_while_syncing_discards_the_queue_and_the_whole_change() {
    let (p, changes) = changes(64);
    for reason in [Stop::Cancelled, Stop::CommandTimeout, Stop::ScriptDeadline] {
        let calls = AtomicUsize::new(0);
        let check = || if calls.load(Ordering::SeqCst) == 0 { Ok(()) } else { Err(reason) };
        let sync = |file: &File| {
            calls.fetch_add(1, Ordering::SeqCst);
            file.sync_all()
        };
        let error = apply_with_sync(&changes, &p.homes(), &later(), &check, &sync).unwrap_err();
        assert_eq!(error.stopped, Some(reason), "{error:?}");
        unchanged(&p, &error);
        let synced = calls.load(Ordering::SeqCst);
        assert!((1..=SYNC_WORKERS).contains(&synced), "synced {synced} files after {reason:?}");
    }
}

#[test]
fn several_files_are_written_before_the_first_sync() {
    let (p, changes) = changes(8);
    let seen = AtomicUsize::new(usize::MAX);
    let sync = |file: &File| {
        seen.fetch_min(count_files(&p.apply), Ordering::SeqCst);
        file.sync_all()
    };
    apply_with_sync(&changes, &p.homes(), &later(), &alive, &sync).unwrap();
    assert_eq!(seen.into_inner(), 8);
}

#[test]
fn more_files_than_the_open_file_limit_are_applied() {
    use rustix::process::{getrlimit, setrlimit, Resource};

    // The limit is process-wide. Lower it only in a copy running this one test.
    const CHILD: &str = "ADER_TEST_STAGED_NOFILE";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("stage::tests::staged_sync::more_files_than_the_open_file_limit_are_applied")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let mut limit = getrlimit(Resource::Nofile);
    limit.current = Some(limit.current.unwrap_or(256).min(256));
    setrlimit(Resource::Nofile, limit).unwrap();
    let (p, changes) = changes(513);
    apply(&changes, &p.homes(), &later(), &alive).unwrap();
    assert_eq!(count_files(&p.root), 513);
    assert_eq!(fs::read_to_string(p.root.join("a")).unwrap(), "new");
    assert_eq!(fs::read_to_string(p.root.join("dir/sub/512")).unwrap(), "content");
    assert!(!p.apply.exists());
}
