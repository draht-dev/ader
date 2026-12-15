//! Second review round of the exec sandbox (draht-dev/ader#13): applying staged changes safely,
//! what staging may read, native-backend gaps (hard links, all planted names, cancellation),
//! the supervisor's status channel and reclaiming dead jobs.
//!
//! Unit tests of the apply machinery itself (rollback, opaque replacement, overlay xattrs,
//! protected content of replaced directories) are in `crates/tools/src/stage.rs`.

mod common;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ader_config::SandboxBackend;
use ader_engine::{CallContext, Host, HostError};
use ader_tools::ToolHost;
use common::*;
use serde_json::{json, Value};
use tempfile::TempDir;

fn bwrap_only(body: impl Fn()) {
    match bwrap_problem() {
        None => body(),
        Some(why) => eprintln!("SKIPPED bwrap backend: {why}"),
    }
}

fn landlock_only(body: impl Fn()) {
    match landlock_problem() {
        None => body(),
        Some(why) => eprintln!("SKIPPED landlock backend: {why}"),
    }
}

fn violation(result: Result<Value, HostError>, rule: &str) -> HostError {
    let e = result.expect_err("expected a violation");
    assert_eq!((e.name.as_str(), e.fields["rule"].as_str()), ("Violation", Some(rule)), "{e:?}");
    e
}

fn run(h: &ToolHost, text: &str) -> Result<Value, HostError> {
    call(h, json!({"cmd": "sh", "args": ["-c", text], "timeout_s": 60}))
}

/// Calls `exec` and sets the cancel flag after `after`.
fn run_cancelled(h: &ToolHost, text: &str, after: Duration) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(after);
            cancel.store(true, Ordering::SeqCst);
        });
        let ctx = CallContext { deadline: Instant::now() + Duration::from_secs(60), cancel: &cancel };
        h.call("exec", json!({"cmd": "sh", "args": ["-c", text], "timeout_s": 60}), &ctx)
    })
}

// ---- staging: what is applied, and how ----

#[test]
fn an_opaque_replacement_keeps_the_whole_new_tree_and_an_empty_child() {
    bwrap_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("old/deep")).unwrap();
        fs::write(f.root().join("old/deep/before"), "b").unwrap();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
        let r = run(&h, "rm -rf old && mkdir -p old/deep old/empty && echo n > old/deep/after").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        assert_eq!(f.read("old/deep/after"), "n\n");
        assert!(!f.root().join("old/deep/before").exists());
        assert!(f.root().join("old/empty").is_dir());
    });
}

#[test]
fn a_read_only_file_can_be_moved_when_staging_is_on_another_file_system() {
    bwrap_only(|| {
        let shm = Path::new("/dev/shm");
        if !shm.is_dir() {
            return eprintln!("SKIPPED: no /dev/shm for a second file system");
        }
        let stage = TempDir::new_in(shm).unwrap();
        let f = Fixture::new();
        fs::write(f.root().join("src/a"), "locked\n").unwrap();
        fs::set_permissions(f.root().join("src/a"), fs::Permissions::from_mode(0o444)).unwrap();
        fs::write(f.root().join("src/other"), "o\n").unwrap();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {}).with_stage_root(stage.path().to_path_buf());
        let r = run(&h, "mv src/a src/z && echo changed >> src/other").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        assert!(!f.root().join("src/a").exists());
        assert_eq!(f.read("src/z"), "locked\n");
        assert_eq!(fs::metadata(f.root().join("src/z")).unwrap().mode() & 0o777, 0o444);
        assert_eq!(f.read("src/other"), "o\nchanged\n");
    });
}

#[test]
fn directory_modes_and_hard_link_pairs_made_by_a_program_survive_staging() {
    bwrap_only(|| {
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
        let r =
            run(&h, "mkdir d && echo x > d/one && ln d/one d/two && chmod 1555 d && chmod 750 src").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        let (one, two) =
            (fs::metadata(f.root().join("d/one")).unwrap(), fs::metadata(f.root().join("d/two")).unwrap());
        assert_eq!(one.ino(), two.ino());
        assert_eq!(fs::metadata(f.root().join("d")).unwrap().mode() & 0o7777, 0o1555);
        assert_eq!(fs::metadata(f.root().join("src")).unwrap().mode() & 0o7777, 0o750);
        fs::set_permissions(f.root().join("d"), fs::Permissions::from_mode(0o755)).unwrap();
    });
}

#[test]
fn a_cancelled_staged_call_applies_nothing_and_creates_nothing_in_the_project() {
    bwrap_only(|| {
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
        let e = run_cancelled(&h, "echo x > src/half.txt; sleep 30", Duration::from_millis(700)).unwrap_err();
        assert!(e.message.contains("cancelled"), "{e:?}");
        assert!(!f.root().join("src/half.txt").exists());
        let left: Vec<_> = fs::read_dir(f.root().join(".ader")).into_iter().flatten().flatten().collect();
        assert!(
            left.iter().all(|e| e.file_name() != "tmp")
                || fs::read_dir(f.root().join(".ader/tmp")).unwrap().count() == 0
        );
    });
}

#[test]
fn a_missing_write_root_is_not_created_in_the_project_by_a_refused_staged_call() {
    bwrap_only(|| {
        let f = Fixture::new();
        let narrow = |c: &mut ader_config::Config| c.allow.write = vec!["out".into()];
        let h = host(f.root(), SandboxBackend::Bwrap, narrow);
        let e = violation(run(&h, "echo x > out/a"), "sandbox");
        assert!(e.message.contains("does not exist"), "{}", e.message);
        assert!(!f.root().join("out").exists(), "the root was created before anything was validated");
    });
}

// ---- staging may not read more than allow.read ----

#[test]
fn staging_does_not_show_git_config_outside_the_read_paths() {
    bwrap_only(|| {
        let f = Fixture::new();
        fs::write(f.root().join(".git/config"), "[core]\n\thooksPath = src/hooks\n# SECRET-GIT-CONFIG\n")
            .unwrap();
        let narrow = |c: &mut ader_config::Config| {
            c.allow.read = vec!["src".into()];
            c.allow.write = vec!["src".into()];
        };
        let h = host(f.root(), SandboxBackend::Bwrap, narrow);
        let r = run(&h, "cat .git/config 2>&1; ls -a . 2>&1; cat src/a.txt").unwrap();
        let text = r.to_string();
        assert!(!text.contains("SECRET-GIT-CONFIG"), "{text}");
        assert!(text.contains("source"), "the allowed path is readable: {text}");
    });
}

// ---- native: hard links, all planted names, cancel ----

#[test]
fn the_native_backend_refuses_files_that_have_links_outside_the_write_roots() {
    landlock_only(|| {
        let f = Fixture::new();
        fs::hard_link(f.root().join("notes.txt"), f.root().join("src/alias.txt")).unwrap();
        let narrow = |c: &mut ader_config::Config| c.allow.write = vec!["src".into()];
        let h = host(f.root(), SandboxBackend::Landlock, narrow);
        let e = violation(run(&h, "echo changed > src/alias.txt"), "sandbox");
        assert!(e.message.contains("hard links"), "{}", e.message);
        assert_eq!(f.read("notes.txt"), "project file\n");
        // With the link gone the same call works; links that stay inside the roots are fine.
        fs::remove_file(f.root().join("src/alias.txt")).unwrap();
        fs::hard_link(f.root().join("src/a.txt"), f.root().join("src/b.txt")).unwrap();
        let r = run(&h, "echo changed > src/b.txt").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        // `auto` uses staging for the same project, where the link is harmless.
        fs::hard_link(f.root().join("notes.txt"), f.root().join("src/alias.txt")).unwrap();
        if bwrap_problem().is_none() {
            let h = host(f.root(), SandboxBackend::Auto, narrow);
            let r = run(&h, "echo changed > src/alias.txt").unwrap();
            assert_eq!(code(&r), 0, "{r}");
            assert_eq!(
                f.read("notes.txt"),
                "project file\n",
                "the outside link is a different file after staging"
            );
        }
    });
}

/// A grant for exactly one file, which is a hard link to a file outside every write root: the
/// other name must not be changeable through the granted one. Bubblewrap cannot stage a lone
/// file, so `auto` lands on the native backend, which has to refuse.
#[test]
fn a_single_file_write_grant_cannot_change_another_hard_link_of_the_file() {
    landlock_only(|| {
        for backend in [SandboxBackend::Landlock, SandboxBackend::Auto] {
            for outside_project in [false, true] {
                let f = Fixture::new();
                let other = if outside_project { f.outside().join("b") } else { f.root().join("notes.txt") };
                fs::write(&other, "original\n").unwrap();
                fs::hard_link(&other, f.root().join("a")).unwrap();
                let h = host(f.root(), backend, |c| c.allow.write = vec!["a".into()]);
                let e = violation(run(&h, "echo changed > a"), "sandbox");
                assert!(e.message.contains("hard links"), "{backend:?}: {}", e.message);
                assert_eq!(
                    fs::read_to_string(&other).unwrap(),
                    "original\n",
                    "{backend:?} outside={outside_project}"
                );
            }
        }
        // A lone granted file with no other name is fine.
        let f = Fixture::new();
        fs::write(f.root().join("a"), "original\n").unwrap();
        let h = host(f.root(), SandboxBackend::Landlock, |c| c.allow.write = vec!["a".into()]);
        let r = run(&h, "echo changed > a").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        assert_eq!(f.read("a"), "changed\n");
    });
}

/// Committing a staged file replaces the path; the other names of the old inode keep their content.
#[test]
fn applying_a_staged_file_replaces_the_path_and_leaves_its_other_hard_links_alone() {
    bwrap_only(|| {
        let f = Fixture::new();
        let outside = f.outside().join("b");
        fs::write(&outside, "original\n").unwrap();
        fs::hard_link(&outside, f.root().join("src/a")).unwrap();
        fs::write(f.root().join("src/c"), "original\n").unwrap();
        fs::hard_link(f.root().join("src/c"), f.root().join("src/d")).unwrap();
        let h = host(f.root(), SandboxBackend::Bwrap, |c| c.allow.write = vec!["src".into()]);
        let r = run(&h, "echo changed > src/a && echo changed > src/c").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        assert_eq!(f.read("src/a"), "changed\n");
        assert_eq!(f.read("src/c"), "changed\n");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "original\n", "the outside link");
        assert_eq!(f.read("src/d"), "original\n", "the link inside the root");
        assert_ne!(
            fs::metadata(f.root().join("src/a")).unwrap().ino(),
            fs::metadata(&outside).unwrap().ino()
        );
    });
}

const ALL_NAMES: &str = "mkdir -p sub/.git/hooks sub/.ader && echo x > sub/HEAD && echo x > sub/ader.toml \
                         && echo x > sub/gitdir && echo x > sub/commondir";

fn nothing_planted(root: &Path) -> bool {
    ["HEAD", ".git", "ader.toml", "gitdir", "commondir", ".ader"]
        .iter()
        .all(|n| !root.join("sub").join(n).exists())
}

#[test]
fn every_planted_protected_name_is_removed_not_only_the_first() {
    each_backend(|backend| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("src")).unwrap();
        let h = host(f.root(), backend, |_| {});
        let e = violation(run(&h, &ALL_NAMES.replace("sub/", "src/sub/")), "protected");
        assert!(nothing_planted(&f.root().join("src")), "{backend:?}: {e:?}");
    });
}

#[test]
fn protected_names_are_removed_when_the_call_ends_by_timeout_or_cancel() {
    landlock_only(|| {
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Landlock, |_| {});
        let text = format!("{} ; sleep 30", ALL_NAMES.replace("sub/", "src/sub/"));
        // Timeout.
        let r = call(&h, json!({"cmd": "sh", "args": ["-c", text.clone()], "timeout_s": 1}));
        assert!(r.is_err(), "{r:?}");
        assert!(nothing_planted(&f.root().join("src")), "after a timeout");
        // Cancel.
        let e = run_cancelled(&h, &text, Duration::from_millis(800)).unwrap_err();
        assert!(e.message.contains("cancelled"), "{e:?}");
        assert!(nothing_planted(&f.root().join("src")), "after a cancel");
    });
}

/// Plants protected names, then takes the access away from the directory that holds them (or
/// from a parent): the cleanup has to get them anyway.
const PERMISSION_CASES: &[(&str, &str)] = &[
    ("000", "mkdir src/d && echo x > src/d/HEAD && mkdir src/d/.git && chmod 000 src/d"),
    ("0500", "mkdir src/d && echo x > src/d/HEAD && mkdir src/d/.git && chmod 500 src/d"),
    ("0444", "mkdir src/d && echo x > src/d/HEAD && mkdir src/d/.git && chmod 444 src/d"),
    ("0100", "mkdir src/d && echo x > src/d/HEAD && chmod 100 src/d"),
    (
        "nested parent 000",
        "mkdir -p src/p/q/r && echo x > src/p/q/r/HEAD && mkdir src/p/q/.git && chmod 000 src/p/q/r src/p",
    ),
    ("protected dir itself 000", "mkdir src/.git && echo x > src/.git/config && chmod 000 src/.git"),
];

fn planted_anywhere(root: &Path) -> bool {
    fn walk(dir: &Path, found: &mut bool) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            if matches!(e.file_name().to_str(), Some("HEAD" | ".git")) {
                *found = true;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&e.path(), found);
            }
        }
    }
    let mut found = false;
    walk(&root.join("src"), &mut found);
    found
}

/// Gives a leftover tree its permissions back so that the temporary directory can be deleted.
fn reopen(dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(dir) else { return };
    if meta.is_dir() {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        if let Ok(entries) = fs::read_dir(dir) {
            entries.flatten().for_each(|e| reopen(&e.path()));
        }
    }
}

#[test]
fn protected_names_are_removed_although_the_program_closed_the_directory_that_holds_them() {
    landlock_only(|| {
        for (what, script) in PERMISSION_CASES {
            let f = Fixture::new();
            let h = host(f.root(), SandboxBackend::Landlock, |_| {});
            let e = violation(run(&h, script), "protected");
            let left = planted_anywhere(f.root());
            reopen(f.root());
            assert!(!left, "{what}: protected names were left behind: {e:?}");
            assert!(e.message.contains("created protected paths"), "{what}: {}", e.message);
            assert!(!e.message.contains("NOT be removed"), "{what}: {}", e.message);
        }
    });
}

#[test]
fn closed_directories_are_cleaned_when_the_call_ends_by_timeout_or_cancel() {
    landlock_only(|| {
        for (what, script) in PERMISSION_CASES {
            let f = Fixture::new();
            let h = host(f.root(), SandboxBackend::Landlock, |_| {});
            let text = format!("{script} ; sleep 30");
            let r = call(&h, json!({"cmd": "sh", "args": ["-c", text.clone()], "timeout_s": 1}));
            assert!(r.is_err(), "{what}: {r:?}");
            let left = planted_anywhere(f.root());
            reopen(f.root());
            assert!(!left, "{what}: after a timeout");
            let e = run_cancelled(&h, &text, Duration::from_millis(800)).unwrap_err();
            assert!(e.message.contains("cancelled"), "{what}: {e:?}");
            let left = planted_anywhere(f.root());
            reopen(f.root());
            assert!(!left, "{what}: after a cancel");
        }
    });
}

// ---- the supervisor's status channel ----

#[test]
fn a_failing_supervisor_reports_through_the_status_file_whatever_is_on_stderr() {
    let dir = TempDir::new().unwrap();
    let job = dir.path().join("job.json");
    fs::write(&job, "this is not a job").unwrap();
    let out = Command::new(HELPER).arg(ader_sandbox::SUPERVISE).arg(&job).env_clear().output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    let status = fs::read_to_string(dir.path().join(ader_sandbox::STATUS_FILE)).unwrap();
    assert!(status.contains("invalid job description"), "{status}");
}

// ---- stale jobs ----

#[test]
fn staging_directories_of_dead_calls_are_reclaimed_and_live_ones_are_kept() {
    bwrap_only(|| {
        let stage = TempDir::new().unwrap();
        let dead = stage.path().join("call-1-0-0");
        let live = stage.path().join("call-2-0-0");
        for dir in [&dead, &live] {
            fs::create_dir_all(dir.join("upper-0/sub")).unwrap();
            fs::write(dir.join("lock"), "").unwrap();
        }
        // A running call holds its lock; a killed one released it.
        let held = fs::File::open(live.join("lock")).unwrap();
        held.lock().unwrap();
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {}).with_stage_root(stage.path().to_path_buf());
        let r = run(&h, "true").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        assert!(!dead.exists(), "the directory of a dead call was kept");
        assert!(live.exists(), "the directory of a live call was removed");
        drop(held);
    });
}

// ---- packaging ----

#[test]
fn auto_finds_the_compiled_in_bubblewrap_and_stages_without_any_path_help() {
    let f = Fixture::new();
    if ader_sandbox::find_bwrap(None, f.root()).is_err() {
        return eprintln!("SKIPPED: no bubblewrap in a trusted location or compiled in (ADER_BWRAP_PATH)");
    }
    let mut config = ader_config::Config::default();
    config.allow.exec = vec!["sh".into()];
    // Neither `with_bwrap` nor a PATH entry: only what ader itself would know.
    let h = ToolHost::new(f.root().to_path_buf(), &config, ader_hooks::Redactor::default())
        .unwrap()
        .with_sandbox_helper(HELPER.into())
        .with_stage_root(stage_root());
    match run(&h, "echo staged > src/new.txt") {
        Ok(r) => assert!(r["applied_changes"].as_u64().is_some_and(|n| n >= 1), "not staged: {r}"),
        Err(e) => panic!("auto did not pick a working backend: {e:?}"),
    }
}
