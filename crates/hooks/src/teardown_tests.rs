//! Teardown of the task's output directory: what it must not touch and what it must report.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{AuditLog, Pipeline, Redactor, TaskSpills};

fn task_dir_of(root: &Path, rel: &str) -> PathBuf {
    root.join(rel).parent().unwrap().to_owned()
}

/// Whether permissions mean something to this user (they do not for root).
fn permissions_apply(dir: &Path) -> bool {
    let probe = dir.join("permission-probe");
    fs::create_dir(&probe).unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o000)).unwrap();
    let applies = fs::read_dir(&probe).is_err();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir(&probe).unwrap();
    applies
}

#[test]
fn a_project_root_replaced_by_a_link_after_the_task_began_is_not_followed() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("project");
    fs::create_dir(&root).unwrap();
    let spills = TaskSpills::new(&root);
    let (_file, rel) = spills.create_file().unwrap();
    let task_name = task_dir_of(&root, &rel).file_name().unwrap().to_owned();
    // Another tree with the same names, and a marker where the task directory is.
    let lookalike = scratch.path().join("lookalike");
    let victim = lookalike.join(".ader/tmp").join(&task_name);
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("marker"), "keep").unwrap();
    // The project is moved away and a link to the other tree takes its name.
    let moved = scratch.path().join("moved");
    fs::rename(&root, &moved).unwrap();
    symlink(&lookalike, &root).unwrap();
    drop(spills);
    assert_eq!(fs::read_to_string(victim.join("marker")).unwrap(), "keep");
    // What was removed is the task directory the task made, wherever it is now.
    assert!(!moved.join(".ader/tmp").join(&task_name).exists());
}

#[test]
fn the_task_directory_without_any_access_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    if !permissions_apply(dir.path()) {
        return;
    }
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    fs::set_permissions(&task_dir, fs::Permissions::from_mode(0o000)).unwrap();
    let problems = spills.cleanup();
    assert_eq!(problems, Vec::<String>::new());
    assert!(!task_dir.exists());
}

#[test]
fn a_project_root_that_cannot_be_opened_is_reported() {
    let scratch = tempfile::tempdir().unwrap();
    if !permissions_apply(scratch.path()) {
        return;
    }
    let root = scratch.path().join("project");
    fs::create_dir(&root).unwrap();
    // Write and search, but no read: the directory can be used by name and cannot be opened.
    fs::set_permissions(&root, fs::Permissions::from_mode(0o300)).unwrap();
    let spills = TaskSpills::new(&root);
    let created = spills.create_file();
    let problems = spills.cleanup();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(created.is_ok());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("project"), "{problems:?}");
}

#[test]
fn a_diagnostic_never_shows_a_registered_secret() {
    let dir = tempfile::tempdir().unwrap();
    if !permissions_apply(dir.path()) {
        return;
    }
    // The secret is a phrase of the system's own error message.
    let redactor = Redactor::new(["Permission denied".to_owned()]);
    let pipeline = Pipeline::new(dir.path(), redactor, Some(AuditLog::new(dir.path())), 1);
    let (_file, rel) = pipeline.spills().create_file().unwrap();
    let tmp = task_dir_of(dir.path(), &rel).parent().unwrap().to_owned();
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o500)).unwrap();
    drop(pipeline);
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700)).unwrap();
    let log = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(log.contains("@cleanup"), "{log}");
    assert!(!log.contains("Permission denied"), "{log}");
}

#[test]
fn a_diagnostic_about_the_state_directory_names_it_once() {
    let dir = tempfile::tempdir().unwrap();
    if !permissions_apply(dir.path()) {
        return;
    }
    let spills = TaskSpills::new(dir.path());
    let (_file, _rel) = spills.create_file().unwrap();
    let ader = dir.path().join(".ader");
    fs::set_permissions(&ader, fs::Permissions::from_mode(0o000)).unwrap();
    let problems = spills.cleanup();
    fs::set_permissions(&ader, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(!problems[0].contains(".ader/.ader"), "{problems:?}");
}

#[test]
fn a_tree_nested_past_the_depth_limit_is_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    fs::create_dir_all(task_dir.join("d/".repeat(300))).unwrap();
    let problems = spills.cleanup();
    assert_eq!(problems.len(), 1, "{} problems: {:?}", problems.len(), problems.first());
    assert!(problems[0].contains("deep"), "{problems:?}");
}

#[test]
fn cleaning_up_before_the_first_spill_does_not_stop_the_teardown() {
    let dir = tempfile::tempdir().unwrap();
    let spills = TaskSpills::new(dir.path());
    assert!(spills.cleanup().is_empty());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    drop(spills);
    assert!(!task_dir.exists());
}

const THIS_TEST: &str = "teardown_tests::a_mount_inside_the_task_directory_is_neither_entered_nor_changed";

/// Runs the body in a private mount namespace (`unshare --user --map-root-user --mount`), where
/// an unprivileged user may mount: a bind mount of a directory elsewhere, and a tmpfs.
#[test]
fn a_mount_inside_the_task_directory_is_neither_entered_nor_changed() {
    if std::env::var_os("ADER_TEARDOWN_NS").is_none() {
        let exe = std::env::current_exe().unwrap();
        let out = Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount"])
            .arg(&exe)
            .args(["--exact", THIS_TEST, "--nocapture", "--test-threads=1"])
            .env("ADER_TEARDOWN_NS", "1")
            .output();
        match out {
            Ok(out) if String::from_utf8_lossy(&out.stdout).contains("NS-TEST-SKIPPED") => {
                eprintln!("SKIPPED: no private mount namespace here");
            }
            Ok(out) if String::from_utf8_lossy(&out.stdout).contains("NS-TEST-RAN") => {
                assert!(
                    out.status.success(),
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            _ => eprintln!("SKIPPED: `unshare` cannot make a user and mount namespace here"),
        }
        return;
    }
    let mount = |args: &[&str]| Command::new("mount").args(args).status().is_ok_and(|s| s.success());
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("marker"), "keep").unwrap();
    fs::create_dir(outside.path().join("sub")).unwrap();
    fs::write(outside.path().join("sub/marker"), "keep").unwrap();
    fs::set_permissions(outside.path().join("sub"), fs::Permissions::from_mode(0o500)).unwrap();
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    let (bound, tmpfs) = (task_dir.join("bound"), task_dir.join("tmpfs"));
    fs::create_dir(&bound).unwrap();
    fs::create_dir(&tmpfs).unwrap();
    if !mount(&["--bind", outside.path().to_str().unwrap(), bound.to_str().unwrap()])
        || !mount(&["-t", "tmpfs", "tmpfs", tmpfs.to_str().unwrap()])
    {
        println!("NS-TEST-SKIPPED");
        return;
    }
    println!("NS-TEST-RAN");
    fs::write(tmpfs.join("marker"), "keep").unwrap();
    let problems = spills.cleanup();
    // Nothing behind a mount point was entered, changed or removed.
    assert_eq!(fs::read_to_string(outside.path().join("marker")).unwrap(), "keep");
    assert_eq!(fs::read_to_string(outside.path().join("sub/marker")).unwrap(), "keep");
    let mode = fs::metadata(outside.path().join("sub")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o500, "its mode was changed");
    assert_eq!(fs::read_to_string(tmpfs.join("marker")).unwrap(), "keep");
    // Each of them is reported, and the ader file next to them is gone.
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems.iter().all(|p| p.contains("mount") || p.contains("file system")), "{problems:?}");
    assert!(!dir.path().join(&rel).exists());
}

#[test]
fn a_log_that_cannot_take_a_line_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let log = AuditLog::new(dir.path());
    // Something that is not a file where the log belongs: the line cannot be written.
    fs::create_dir_all(dir.path().join(".ader/audit.jsonl")).unwrap();
    let entry = crate::AuditEntry {
        time: crate::now_rfc3339(),
        seq: 1,
        function: "@cleanup".into(),
        args: serde_json::json!({}),
        outcome: crate::Outcome::Error,
        rule: None,
        duration_ms: 0,
        result_bytes: 0,
    };
    assert!(!log.record_with(&entry, &Redactor::new(Vec::<String>::new())));
}
