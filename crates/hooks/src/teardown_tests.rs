//! Teardown of the task's output directory: what it must not touch and what it must report.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use rustix::fs::{mkdirat, openat, Mode, OFlags};

use crate::{AuditLog, Pipeline, Redactor, TaskSpills};

fn task_dir_of(root: &Path, rel: &str) -> PathBuf {
    root.join(rel).parent().unwrap().to_owned()
}

/// For a test that needs permissions to bind: false, with a marker in the log, when this user
/// bypasses them, so a skipped run is visible and not a silent pass.
pub(crate) fn skip_without_permissions(dir: &Path) -> bool {
    let applies = permissions_apply(dir);
    if !applies {
        eprintln!("SKIPPED: permissions do not apply to this user (it bypasses them)");
    }
    !applies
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
    if skip_without_permissions(dir.path()) {
        return;
    }
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    fs::set_permissions(&task_dir, fs::Permissions::from_mode(0o000)).unwrap();
    let problems = spills.cleanup();
    if crate::teardown::recovery_available() {
        assert_eq!(problems, Vec::<String>::new());
        assert!(!task_dir.exists());
    } else {
        // No pinned way to open it up here: reported, and left as it was.
        fs::set_permissions(&task_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(task_dir.exists());
    }
}

#[test]
fn a_project_root_that_cannot_be_opened_gets_no_spill_files_at_all() {
    let scratch = tempfile::tempdir().unwrap();
    if skip_without_permissions(scratch.path()) {
        return;
    }
    let root = scratch.path().join("project");
    fs::create_dir(&root).unwrap();
    // Write and search, but no read: the directory can be used by name and cannot be opened.
    fs::set_permissions(&root, fs::Permissions::from_mode(0o300)).unwrap();
    let spills = TaskSpills::new(&root);
    // Files are made relative to the held root descriptor only; with none, nothing is made.
    let created = spills.create_file();
    // What the script-output writer asks first.
    assert!(spills.target().is_err());
    let problems = spills.cleanup();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(created.is_err());
    // The refusal is not silent: it is reported once, with the root named.
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("cannot open the project root"), "{problems:?}");
    // Spilling being unavailable is said so; no output is claimed lost.
    assert!(
        problems[0].contains("no spill directory was available") && !problems[0].contains("kept"),
        "{problems:?}"
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn a_diagnostic_never_shows_a_registered_secret() {
    let dir = tempfile::tempdir().unwrap();
    if skip_without_permissions(dir.path()) {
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
fn a_state_directory_without_any_access_is_opened_up_and_the_task_removed() {
    let dir = tempfile::tempdir().unwrap();
    if skip_without_permissions(dir.path()) {
        return;
    }
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    let ader = dir.path().join(".ader");
    fs::set_permissions(&ader, fs::Permissions::from_mode(0o000)).unwrap();
    let problems = spills.cleanup();
    fs::set_permissions(&ader, fs::Permissions::from_mode(0o700)).unwrap();
    if crate::teardown::recovery_available() {
        assert_eq!(problems, Vec::<String>::new());
        assert!(!task_dir.exists());
    } else {
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(task_dir.exists());
    }
}

#[test]
fn a_state_directory_that_is_a_file_is_named_once_by_its_own_path() {
    let dir = tempfile::tempdir().unwrap();
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let tmp = task_dir_of(dir.path(), &rel).parent().unwrap().to_owned();
    fs::rename(&tmp, dir.path().join("away")).unwrap();
    fs::write(&tmp, "not a directory").unwrap();
    let problems = spills.cleanup();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].starts_with(".ader/tmp "), "{problems:?}");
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

/// Runs `body` in a private mount namespace (`unshare --user --map-root-user --mount`), where
/// an unprivileged user may mount. The test binary runs itself again under `unshare`; whatever
/// goes wrong there, before the marker or after, fails the test. Only an `unshare` that cannot
/// make the namespace at all skips it, and says so in the log.
fn in_namespace(test: &str, body: impl FnOnce()) {
    if std::env::var_os("ADER_TEARDOWN_NS").is_some() {
        println!("NS-TEST-RAN");
        body();
        return;
    }
    let unshare = || {
        let mut command = Command::new("unshare");
        command.args(["--user", "--map-root-user", "--mount"]).stdin(std::process::Stdio::null());
        command
    };
    let probe = unshare().arg("true").status();
    if !probe.is_ok_and(|status| status.success()) {
        eprintln!("SKIPPED: user namespaces");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let out = unshare()
        .arg(&exe)
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("ADER_TEARDOWN_NS", "1")
        .output()
        .unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && stdout.contains("NS-TEST-RAN"), "{stdout}{stderr}");
    // Whatever the run skipped inside is said in this log too.
    for line in stderr.lines().filter(|line| line.starts_with("SKIPPED")) {
        eprintln!("{line}");
    }
}

fn mount(args: &[&str]) {
    let status = Command::new("mount").args(args).status().unwrap();
    assert!(status.success(), "mount {args:?} failed");
}

/// An outside tree with a marker, a read-only subdirectory with one, and (when `nested` names a
/// path) the same task-like layout inside it.
fn outside_tree(nested: &str) -> tempfile::TempDir {
    let outside = tempfile::tempdir().unwrap();
    let base = outside.path().join(nested);
    fs::create_dir_all(base.join("sub")).unwrap();
    fs::write(base.join("marker"), "keep").unwrap();
    fs::write(base.join("sub/marker"), "keep").unwrap();
    fs::set_permissions(base.join("sub"), fs::Permissions::from_mode(0o500)).unwrap();
    outside
}

fn assert_untouched(base: &Path) {
    assert_eq!(fs::read_to_string(base.join("marker")).unwrap(), "keep");
    assert_eq!(fs::read_to_string(base.join("sub/marker")).unwrap(), "keep");
    let mode = fs::metadata(base.join("sub")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o500, "its mode was changed");
}

#[test]
fn a_mount_inside_the_task_directory_is_neither_entered_nor_changed() {
    in_namespace("teardown_tests::a_mount_inside_the_task_directory_is_neither_entered_nor_changed", || {
        let dir = tempfile::tempdir().unwrap();
        let outside = outside_tree("");
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let task_dir = task_dir_of(dir.path(), &rel);
        let (bound, tmpfs) = (task_dir.join("bound"), task_dir.join("tmpfs"));
        fs::create_dir(&bound).unwrap();
        fs::create_dir(&tmpfs).unwrap();
        mount(&["--bind", outside.path().to_str().unwrap(), bound.to_str().unwrap()]);
        mount(&["-t", "tmpfs", "tmpfs", tmpfs.to_str().unwrap()]);
        fs::write(tmpfs.join("marker"), "keep").unwrap();
        let problems = spills.cleanup();
        assert_untouched(outside.path());
        assert_eq!(fs::read_to_string(tmpfs.join("marker")).unwrap(), "keep");
        // Each of them is reported, and the ader file next to them is gone.
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems.iter().all(|p| p.contains("mount point")), "{problems:?}");
        assert!(!dir.path().join(&rel).exists());
    });
}

#[test]
fn a_task_directory_that_is_a_mount_point_without_access_is_left_alone() {
    in_namespace(
        "teardown_tests::a_task_directory_that_is_a_mount_point_without_access_is_left_alone",
        || {
            let dir = tempfile::tempdir().unwrap();
            let spills = TaskSpills::new(dir.path());
            let (_file, rel) = spills.create_file().unwrap();
            let task_dir = task_dir_of(dir.path(), &rel);
            mount(&["-t", "tmpfs", "tmpfs", task_dir.to_str().unwrap()]);
            fs::write(task_dir.join("marker"), "keep").unwrap();
            fs::set_permissions(&task_dir, fs::Permissions::from_mode(0o000)).unwrap();
            let problems = spills.cleanup();
            assert_eq!(
                fs::metadata(&task_dir).unwrap().permissions().mode() & 0o777,
                0,
                "its mode was changed"
            );
            fs::set_permissions(&task_dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(fs::read_to_string(task_dir.join("marker")).unwrap(), "keep");
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert!(problems[0].contains("mount point"), "{problems:?}");
        },
    );
}

#[test]
fn a_mount_at_the_spill_parent_or_the_state_directory_is_left_alone() {
    in_namespace("teardown_tests::a_mount_at_the_spill_parent_or_the_state_directory_is_left_alone", || {
        for at in ["tmp", ".ader"] {
            let dir = tempfile::tempdir().unwrap();
            let spills = TaskSpills::new(dir.path());
            let (_file, rel) = spills.create_file().unwrap();
            let task_dir = task_dir_of(dir.path(), &rel);
            let task_name = task_dir.file_name().unwrap().to_str().unwrap().to_owned();
            // Outside, the same layout as what is mounted over: the task's name is there too.
            let nested = if at == "tmp" { task_name.clone() } else { format!("tmp/{task_name}") };
            let outside = outside_tree(&nested);
            let target = if at == "tmp" { dir.path().join(".ader/tmp") } else { dir.path().join(".ader") };
            mount(&["--bind", outside.path().to_str().unwrap(), target.to_str().unwrap()]);
            let problems = spills.cleanup();
            assert_untouched(&outside.path().join(&nested));
            assert_eq!(problems.len(), 1, "{at}: {problems:?}");
            assert!(problems[0].contains("mount point"), "{at}: {problems:?}");
        }
    });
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

/// Makes `levels` nested directories called `name` in `dir`, the last one with `last_mode`,
/// through descriptors, so the tree can be deeper and its names longer than a path may be.
fn nest(dir: &Path, levels: usize, name: &str, last_mode: rustix::fs::RawMode) {
    nest_names(dir, &vec![name.to_owned(); levels], last_mode);
}

/// Nested directories with these names, the last with `last_mode`.
fn nest_names(dir: &Path, names: &[String], last_mode: rustix::fs::RawMode) {
    let levels = names.len();
    let open = |parent: &dyn rustix::fd::AsFd, name: &str| {
        openat(parent, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).unwrap()
    };
    let mut fd = open(&rustix::fs::CWD, &dir.to_string_lossy());
    for (level, name) in (1..=levels).zip(names) {
        let mode = if level == levels { last_mode } else { 0o700 };
        mkdirat(&fd, name.as_str(), Mode::from_raw_mode(mode)).unwrap();
        if level < levels {
            fd = open(&fd, name);
        }
    }
}

#[test]
fn the_depth_limit_is_exactly_256_levels_below_the_task_directory() {
    let dir = tempfile::tempdir().unwrap();
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    nest(&task_dir, 256, "d", 0o700);
    assert_eq!(spills.cleanup(), Vec::<String>::new());
    assert!(!task_dir.exists());
}

#[test]
fn a_directory_below_the_depth_limit_is_reported_once_and_not_changed() {
    let dir = tempfile::tempdir().unwrap();
    if skip_without_permissions(dir.path()) {
        return;
    }
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    nest(&task_dir, 257, "d", 0o000);
    let problems = spills.cleanup();
    let deepest = task_dir.join("d/".repeat(257));
    let mode = fs::metadata(&deepest).unwrap().permissions().mode() & 0o777;
    // The shared parent is not asked to give up a task directory that is still full.
    assert!(task_dir.exists() && dir.path().join(".ader/tmp").exists());
    assert_eq!(mode, 0, "its mode was changed");
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("256 levels"), "{problems:?}");
}

#[test]
fn long_diagnostics_are_shortened_to_fit_the_audit_log() {
    let dir = tempfile::tempdir().unwrap();
    let log = AuditLog::new(dir.path());
    let pipeline = Pipeline::new(dir.path(), Redactor::new(Vec::<String>::new()), Some(log), 1);
    let (_file, rel) = pipeline.spills().create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    // Two subtrees too deep to remove, with names far too long to show.
    nest(&task_dir, 257, &"a".repeat(200), 0o700);
    nest(&task_dir, 257, &"b".repeat(200), 0o700);
    drop(pipeline);
    let log = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    let lines: Vec<&str> = log.lines().filter(|l| l.contains("@cleanup")).collect();
    assert_eq!(lines.len(), 2, "{log}");
    for line in lines {
        assert!(line.len() < 1024, "{} bytes", line.len());
        assert!(line.contains("256 levels") && !line.contains("omitted"), "{line}");
    }
}

#[test]
fn cleanup_diagnostics_are_written_through_the_held_root_not_the_path() {
    let scratch = tempfile::tempdir().unwrap();
    if skip_without_permissions(scratch.path()) {
        return;
    }
    let root = scratch.path().join("project");
    fs::create_dir(&root).unwrap();
    let pipeline = Pipeline::new(&root, Redactor::new(Vec::<String>::new()), Some(AuditLog::new(&root)), 1);
    let (_file, rel) = pipeline.spills().create_file().unwrap();
    let tmp = task_dir_of(&root, &rel).parent().unwrap().to_owned();
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o500)).unwrap();
    // The project is moved away and an empty directory takes its name, behind a link.
    let replacement = scratch.path().join("replacement");
    fs::create_dir(&replacement).unwrap();
    let moved = scratch.path().join("moved");
    fs::rename(&root, &moved).unwrap();
    symlink(&replacement, &root).unwrap();
    drop(pipeline);
    fs::set_permissions(moved.join(".ader/tmp"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(fs::read_dir(&replacement).unwrap().count(), 0, "something was created in the replacement");
    let log = fs::read_to_string(moved.join(".ader/audit.jsonl")).unwrap();
    assert!(log.contains("@cleanup"), "{log}");
}

#[test]
fn spill_files_are_made_where_cleanup_will_look_even_if_the_project_was_replaced() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("project");
    fs::create_dir(&root).unwrap();
    let spills = TaskSpills::new(&root);
    let replacement = scratch.path().join("replacement");
    fs::create_dir(&replacement).unwrap();
    let moved = scratch.path().join("moved");
    fs::rename(&root, &moved).unwrap();
    symlink(&replacement, &root).unwrap();
    // Made in the project the task began in, or refused; never in what took its place.
    let created = spills.create_file();
    drop(spills);
    assert_eq!(fs::read_dir(&replacement).unwrap().count(), 0, "{created:?}");
}

#[test]
fn a_task_directory_that_cannot_be_reached_by_name_is_reported() {
    for how in ["link", "missing", "state link"] {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, _rel) = spills.create_file().unwrap();
        let ader = dir.path().join(".ader");
        let (swapped, away) = match how {
            "state link" => (ader.clone(), dir.path().join("ader-away")),
            _ => (ader.join("tmp"), dir.path().join("tmp-away")),
        };
        fs::rename(&swapped, &away).unwrap();
        if how != "missing" {
            symlink(elsewhere.path(), &swapped).unwrap();
        }
        let problems = spills.cleanup();
        assert_eq!(problems.len(), 1, "{how}: {problems:?}");
        assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0, "{how}");
    }
}

#[test]
fn a_secret_spanning_two_path_components_is_hidden_at_every_split() {
    let secret = "qjzx".repeat(5);
    let secret = secret.as_str();
    for split in 2..=secret.len() - 2 {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path());
        let redactor = Redactor::new([format!("{}/{}", &secret[..split], &secret[split..])]);
        let pipeline = Pipeline::new(dir.path(), redactor, Some(log), 1);
        let (_file, rel) = pipeline.spills().create_file().unwrap();
        let task_dir = task_dir_of(dir.path(), &rel);
        // Too deep to remove; the last two components together are the secret.
        let mut names = vec!["d".to_owned(); 255];
        names.extend([secret[..split].to_owned(), secret[split..].to_owned()]);
        nest_names(&task_dir, &names, 0o700);
        drop(pipeline);
        let log = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
        assert!(log.contains("256 levels"), "split {split}: {log}");
        assert!(!log.contains(&secret[split..]) && !log.contains(&secret[..split]), "split {split}: {log}");
    }
}

#[test]
fn a_spill_directory_that_was_renamed_is_refused_reported_and_never_made_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let tmp = task_dir_of(dir.path(), &rel).parent().unwrap().to_owned();
    fs::rename(&tmp, dir.path().join("tmp-away")).unwrap();
    // The path and the descriptor come from one look: either both or nothing.
    assert!(spills.target().is_err());
    assert!(!tmp.exists(), "a directory was made by name");
    let problems = spills.cleanup();
    assert!(problems[0].contains("no spill directory was available"), "{problems:?}");
}

#[test]
fn a_mount_at_the_state_directory_gets_no_cleanup_line() {
    in_namespace("teardown_tests::a_mount_at_the_state_directory_gets_no_cleanup_line", || {
        for how in ["bind", "tmpfs"] {
            let dir = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("audit.jsonl"), "").unwrap();
            fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o500)).unwrap();
            let pipeline = Pipeline::new(
                dir.path(),
                Redactor::new(Vec::<String>::new()),
                Some(AuditLog::new(dir.path())),
                1,
            );
            let (_file, _rel) = pipeline.spills().create_file().unwrap();
            let ader = dir.path().join(".ader");
            if how == "bind" {
                mount(&["--bind", outside.path().to_str().unwrap(), ader.to_str().unwrap()]);
            } else {
                mount(&["-t", "tmpfs", "tmpfs", ader.to_str().unwrap()]);
                fs::write(ader.join("audit.jsonl"), "").unwrap();
            }
            drop(pipeline);
            let log = fs::read_to_string(ader.join("audit.jsonl")).unwrap();
            assert_eq!(log, "", "{how}: a line went to the log on the mount");
        }
    });
}

#[test]
fn without_the_linux_recovery_a_task_directory_and_a_state_directory_without_access_are_reported() {
    crate::teardown::PORTABLE.with(|flag| flag.set(true));
    the_task_directory_without_any_access_is_removed();
    a_state_directory_without_any_access_is_opened_up_and_the_task_removed();
    crate::teardown::PORTABLE.with(|flag| flag.set(false));
}

#[test]
fn a_spill_path_that_names_another_directory_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    assert!(spills.target().is_ok());
    // The task directory moves away and a directory of the same name takes its place.
    fs::rename(&task_dir, dir.path().join("moved-task")).unwrap();
    fs::create_dir(&task_dir).unwrap();
    assert!(spills.target().is_err(), "the held directory is no longer at the path it would be shown at");
}

#[test]
fn ordinary_audit_lines_go_to_the_project_the_task_began_in() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("project");
    fs::create_dir(&root).unwrap();
    let pipeline = Pipeline::new(&root, Redactor::new(Vec::<String>::new()), Some(AuditLog::new(&root)), 1);
    let replacement = scratch.path().join("replacement");
    fs::create_dir(&replacement).unwrap();
    let moved = scratch.path().join("moved");
    fs::rename(&root, &moved).unwrap();
    symlink(&replacement, &root).unwrap();
    let call = crate::Call { function: "t.f", log_args: serde_json::json!({}), truncate: &[] };
    pipeline.run(&call, || Ok(()), |()| Ok(()), |()| Ok(serde_json::json!(1))).unwrap();
    drop(pipeline);
    assert_eq!(fs::read_dir(&replacement).unwrap().count(), 0, "a line went to the replacement");
    assert!(fs::read_to_string(moved.join(".ader/audit.jsonl")).unwrap().contains("t.f"));
}

#[test]
fn an_audit_file_mounted_from_elsewhere_gets_no_ordinary_line() {
    in_namespace("teardown_tests::an_audit_file_mounted_from_elsewhere_gets_no_ordinary_line", || {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let foreign = outside.path().join("foreign.jsonl");
        fs::write(&foreign, "").unwrap();
        let ader = dir.path().join(".ader");
        fs::create_dir(&ader).unwrap();
        fs::write(ader.join("audit.jsonl"), "").unwrap();
        mount(&["-t", "tmpfs", "tmpfs", outside.path().to_str().unwrap()]);
        fs::write(&foreign, "").unwrap();
        mount(&["--bind", foreign.to_str().unwrap(), ader.join("audit.jsonl").to_str().unwrap()]);
        let pipeline = Pipeline::new(
            dir.path(),
            Redactor::new(Vec::<String>::new()),
            Some(AuditLog::new(dir.path())),
            1,
        );
        let call = crate::Call { function: "t.f", log_args: serde_json::json!({}), truncate: &[] };
        pipeline.run(&call, || Ok(()), |()| Ok(()), |()| Ok(serde_json::json!(1))).unwrap();
        drop(pipeline);
        assert_eq!(fs::read_to_string(&foreign).unwrap(), "", "a line went to the file on the mount");
    });
}

#[test]
fn a_spill_parent_on_another_mount_gets_no_task_directory() {
    in_namespace("teardown_tests::a_spill_parent_on_another_mount_gets_no_task_directory", || {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(".ader/tmp");
        fs::create_dir_all(&tmp).unwrap();
        mount(&["-t", "tmpfs", "tmpfs", tmp.to_str().unwrap()]);
        let spills = TaskSpills::new(dir.path());
        assert!(spills.create_file().is_err());
        // Nothing was made where teardown would not go.
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
        // The caller got the error from create_file; nothing is left to report.
        assert_eq!(spills.cleanup(), Vec::<String>::new());
    });
}

#[test]
fn a_directory_that_took_the_task_directory_name_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let spills = TaskSpills::new(dir.path());
    let (_file, rel) = spills.create_file().unwrap();
    let task_dir = task_dir_of(dir.path(), &rel);
    // Another process of the same user moves the task directory and makes its own.
    fs::rename(&task_dir, dir.path().join("moved-task")).unwrap();
    fs::create_dir(&task_dir).unwrap();
    fs::write(task_dir.join("marker"), "keep").unwrap();
    let expected = if permissions_apply(dir.path()) { 0o500 } else { 0o700 };
    fs::set_permissions(&task_dir, fs::Permissions::from_mode(expected)).unwrap();
    let problems = spills.cleanup();
    let mode = fs::metadata(&task_dir).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(&task_dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(fs::read_to_string(task_dir.join("marker")).unwrap(), "keep");
    assert_eq!(mode, expected, "its mode was changed");
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("not the directory the task made"), "{problems:?}");
}
