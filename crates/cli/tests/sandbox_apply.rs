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
use ader_sandbox::{Backend, Net, Os, Spec};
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

/// Has `wrapper` start `command`: it takes a program with its arguments.
fn through(mut wrapper: Command, command: &mut Command) {
    wrapper.arg(command.get_program()).args(command.get_args()).env_clear();
    wrapper.envs(command.get_envs().filter_map(|(name, value)| Some((name, value?))));
    wrapper.current_dir(command.get_current_dir().unwrap());
    *command = wrapper;
}

/// Calls `exec` and sets the cancel flag after `after`.
fn run_cancelled(h: &ToolHost, text: &str, after: Duration) -> Result<Value, HostError> {
    run_until(h, text, || std::thread::sleep(after))
}

/// Calls `exec` and sets the cancel flag when `wait` returns.
fn run_until(h: &ToolHost, text: &str, wait: impl FnOnce() + Send) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            wait();
            cancel.store(true, Ordering::SeqCst);
        });
        let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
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

// ---- directories nested very deep, and closed ones above the project ----

/// `levels` directories in each other. About 2,000 are the most a path can name.
fn nested(levels: usize) -> String {
    vec!["d"; levels].join("/")
}

/// More directories than are searched, and among them one that holds a protected name.
#[test]
fn planted_names_are_removed_however_deep_a_program_nests_directories() {
    landlock_only(|| {
        let long = vec!["n".repeat(250); 20].join("/");
        for (what, deep) in [
            ("in it", format!("src/sub/.git/{}", nested(5000))),
            ("beside it", format!("src/sub/{}", nested(1900))),
            ("beside it, longer than a path", format!("src/sub/{}", nested(5000))),
            ("beside it, with long names", format!("src/sub/{long}")),
            ("above another one", format!("src/{}/.git", nested(300))),
        ] {
            let f = Fixture::new();
            let h = host(f.root(), SandboxBackend::Landlock, |_| {});
            let script = format!("mkdir -p src/sub/.git && echo x > src/sub/.git/config && mkdir -p {deep}");
            let e = violation(run(&h, &script), "protected");
            assert!(!f.root().join("src/sub/.git").exists(), "{what}: {e:?}");
            assert!(!e.message.contains("NOT be removed"), "{what}: {}", e.message);
            if !what.starts_with("in it") {
                assert!(e.message.contains("(nested too deep, moved away)"), "{what}: {}", e.message);
            }
            assert!(e.message.len() < 1000, "{what}: {} characters", e.message.len());
            // What is left can be searched, so the next program starts.
            assert_eq!(run(&h, "echo ok").unwrap()["stdout"], "ok\n", "{what}");
        }
    });
}

#[test]
fn a_project_with_directories_too_deep_to_be_searched_needs_bubblewrap() {
    each_backend(|backend| {
        let f = Fixture::new();
        // `src` is the first level.
        fs::create_dir_all(f.root().join("src").join(nested(255))).unwrap();
        let h = host(f.root(), backend, |_| {});
        run(&h, "echo one > src/new").unwrap();
        fs::create_dir(f.root().join("src").join(nested(256))).unwrap();
        let result = run(&h, "echo two > src/new");
        if backend == SandboxBackend::Landlock {
            let e = violation(result, "sandbox");
            assert!(e.message.contains("nested too deep to be searched: `src/d/d/d/"), "{}", e.message);
            assert_eq!(f.read("src/new"), "one\n");
            assert!(f.root().join("src").join(nested(256)).exists(), "what was there before stays");
        } else {
            result.unwrap();
            assert_eq!(f.read("src/new"), "two\n");
        }
    });
}

/// Landlock does not forbid `chmod`, so no program may start there. With bubblewrap it works on a copy.
#[test]
fn no_program_opens_a_protected_name_that_ader_closed() {
    each_backend(|backend| {
        let f = Fixture::new();
        let git = f.root().join("src/sub/.git");
        fs::create_dir_all(&git).unwrap();
        fs::set_permissions(&git, fs::Permissions::from_mode(0o000)).unwrap();
        let h = host(f.root(), backend, |_| {});
        let result = run(&h, "chmod 755 src/sub/.git; echo ran > src/ran");
        let mode = fs::metadata(&git).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(mode, 0, "{backend:?}: {result:?}");
        if backend == SandboxBackend::Landlock {
            let e = violation(result, "sandbox");
            assert!(e.message.contains("src/sub/.git") && e.message.contains(" is closed "), "{}", e.message);
            assert!(!f.root().join("src/ran").exists());
            run(&h, "echo ran > src/ran").unwrap();
        }
    });
}

#[test]
fn a_closed_directory_above_the_project_does_not_keep_a_planted_name() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    landlock_only(|| {
        let dir = TempDir::new().unwrap();
        let above = dir.path().join("above");
        let root = above.join("project");
        fs::create_dir_all(root.join("src")).unwrap();
        let h = host(&root, SandboxBackend::Landlock, |_| {});
        let result = run(&h, "mkdir -p src/sub/.git && chmod 000 ..");
        let mode = fs::metadata(&above).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(&above, fs::Permissions::from_mode(0o700)).unwrap();
        delete_removed(&root);
        let e = violation(result, "protected");
        assert!(root.join("src/sub").exists() && !root.join("src/sub/.git").exists(), "{e:?}");
        assert_eq!(mode, 0, "the mode the program chose stays");
    });
}

#[test]
fn a_program_can_nest_directories_in_its_scratch_directory_as_deep_as_it_likes() {
    each_backend(|backend| {
        let f = Fixture::new();
        let stage = f.outside().join("stage");
        let h = host(f.root(), backend, |_| {}).with_stage_root(stage.clone());
        let r = run(&h, &format!("cd \"$TMPDIR\" && mkdir -p {} && echo ok", nested(5000))).unwrap();
        assert_eq!(r["stdout"], "ok\n", "{backend:?}: {r}");
        let left: Vec<_> = fs::read_dir(&stage).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(
            left.iter().all(|name| !name.to_string_lossy().starts_with("call-")),
            "{backend:?}: {left:?}"
        );
    });
}

/// A process may usually have 1,024 files open.
#[test]
fn the_depth_of_directories_costs_ader_no_open_files() {
    landlock_only(|| {
        let f = Fixture::new();
        fs::write(
            f.outside().join("ader.toml"),
            "[allow]\nexec = [\"sh\"]\n[sandbox]\nbackend = \"landlock\"\n",
        )
        .unwrap();
        let text = format!("mkdir -p src/sub/.git/{} && echo planted", nested(1100));
        let script = format!(
            "try {{ await tools.exec({}) }} catch (e) {{ await tools.fs.write({{path: 'src/said', content: e.message}}) }}",
            json!({"cmd": "sh", "args": ["-c", text]})
        );
        let out = task::run(f.root(), f.outside(), &[&script], |command| {
            let mut limited = Command::new("sh");
            limited.args(["-c", "ulimit -Sn 1024 && exec \"$0\" \"$@\""]);
            through(limited, command);
        });
        assert!(!f.root().join("src/sub/.git").exists(), "{out:?}");
        assert!(f.read("src/said").contains("`src/sub/.git` (moved away)"), "{}", f.read("src/said"));
    });
}

// ---- what a program is given ----

/// Between ader's look and the start of a program somebody can put something else in the place of what it is to get.
#[test]
fn a_program_gets_only_what_ader_looked_at() {
    landlock_only(|| {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in ["job/scratch", "outside", "project/open", "project/other", "project/shut/in"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        for name in ["outside/file", "project/file"] {
            fs::write(root.join(name), "before").unwrap();
        }
        for (target, link) in [("outside", "link"), ("outside/file", "to-file"), ("project", "up")] {
            std::os::unix::fs::symlink(root.join(target), root.join("project").join(link)).unwrap();
        }
        // Lets a program that was given `grant` write to `file`. `seen` is the directory ader looked at.
        let write = |grant: &str, seen: &str, file: &str| {
            let seen = fs::metadata(root.join(seen)).unwrap();
            let spec = Spec {
                backend: Backend::Landlock,
                bwrap: None,
                program: Os::new("/bin/sh"),
                argv0: "sh".into(),
                args: vec!["-c".into(), "echo after > \"$0\"".into(), root.join(file).display().to_string()],
                cwd: Os::new("/"),
                env: Vec::new(),
                read: Vec::new(),
                links: Vec::new(),
                write: vec![Os::new(root.join("project").join(grant))],
                write_dirs: [(seen.dev(), seen.ino())].into(),
                overlays: Vec::new(),
                views: Vec::new(),
                read_only: Vec::new(),
                hidden: Vec::new(),
                scratch: Os::new(root.join("job/scratch")),
                net: Net::None,
                landlock_abi_cap: None,
            };
            let job = root.join("job/job.json");
            fs::write(&job, serde_json::to_vec(&spec).unwrap()).unwrap();
            let out =
                Command::new(HELPER).arg(ader_sandbox::SUPERVISE).arg(&job).env_clear().output().unwrap();
            let written = fs::read_to_string(root.join(file)).is_ok_and(|text| text == "after\n");
            (out.status.code().unwrap(), written, String::from_utf8(out.stderr).unwrap())
        };
        assert_eq!(write("open", "project/open", "project/open/new"), (0, true, String::new()));
        assert_eq!(write("file", "project/open", "project/file"), (0, true, String::new()));
        for (grant, seen, file) in [
            ("open", "project/other", "project/open/another"),
            ("link", "outside", "outside/new"),
            ("to-file", "outside", "outside/file"),
            ("up/other", "project/other", "project/other/new"),
        ] {
            let (code, written, stderr) = write(grant, seen, file);
            assert_eq!((code, written), (125, false), "{grant}: {stderr}");
            let what = format!("`{}` was replaced while", root.join("project").join(grant).display());
            assert!(stderr.contains(&what), "{grant}: {stderr}");
        }
        // What is gone is no reason not to start.
        for grant in ["gone", "file/gone"] {
            let (code, written, stderr) = write(grant, "outside", "outside/new");
            assert!(code != 125 && !written, "{grant}: {code} {stderr}");
        }
        // Anything else is: nobody would know why the program may not write there.
        let shut = root.join("project/shut");
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o000)).unwrap();
        let closed = fs::metadata(shut.join("in")).is_err();
        let (code, written, stderr) = write("shut/in", "outside", "outside/new");
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
        if closed {
            let what = format!("cannot open {}: Permission denied", shut.join("in").display());
            assert!(code == 125 && !written && stderr.contains(&what), "{code} {stderr}");
        }
    });
}

/// A right of Landlock belongs to the directory, not to the place where the program finds it. bubblewrap makes the mounts
/// here, as somebody else does for a container.
#[test]
fn a_directory_that_is_mounted_twice_is_not_given_if_it_holds_a_repository_in_one_of_the_places() {
    bwrap_only(|| {
        landlock_only(|| {
            let f = Fixture::new();
            let (shared, repo) = (f.outside().join("shared"), f.outside().join("repo"));
            for dir in
                [f.root().join("one"), f.root().join("two"), shared.join("sub"), repo.join(".git/hooks")]
            {
                fs::create_dir_all(dir).unwrap();
            }
            let settings = "[allow]\nexec = [\"sh\"]\n[sandbox]\nbackend = \"landlock\"\n";
            fs::write(f.outside().join("ader.toml"), settings).unwrap();
            let run = |mounts: &[(&Path, &str)]| {
                let _ = fs::remove_file(f.root().join("src/said"));
                let script = "let said = 'nothing'; \
                    try { await tools.exec({cmd: 'sh', args: ['-c', 'echo x > one/file; echo x > two/sub/.git/hooks/pre-commit']}) } \
                    catch (e) { said = e.message } \
                    await tools.fs.write({path: 'src/said', content: said})";
                task::run(f.root(), f.outside(), &[script], |command| {
                    let mut mounted = Command::new(bwrap_path().unwrap());
                    mounted.args(["--dev-bind", "/", "/"]);
                    for (from, to) in mounts {
                        mounted.arg("--bind").arg(from).arg(f.root().join(to));
                    }
                    mounted.arg("--");
                    through(mounted, command);
                });
                f.read("src/said")
            };
            let said = run(&[(&shared, "one"), (&shared, "two"), (&repo, "two/sub")]);
            assert!(said.contains("`one` is mounted in another place as well"), "{said}");
            assert!(!shared.join("file").exists(), "{said}");
            assert_eq!(fs::read_dir(repo.join(".git/hooks")).unwrap().count(), 0, "{said}");
            // Twice the same, or a repository in it wherever it is, is no danger.
            assert_eq!(run(&[(&shared, "one"), (&shared, "two")]), "nothing");
            assert!(shared.join("file").exists());
            fs::create_dir(shared.join(".git")).unwrap();
            assert_eq!(run(&[(&shared, "one"), (&shared, "two"), (&repo, "two/sub")]), "nothing");
            assert_eq!(fs::read_dir(repo.join(".git/hooks")).unwrap().count(), 0);
            // It can also be a part of a repository in one of them.
            let hooks = f.outside().join("hooks");
            for dir in [f.root().join("bare/hooks"), hooks.clone()] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::write(f.root().join("bare/HEAD"), "ref: refs/heads/main\n").unwrap();
            let said = run(&[(&hooks, "one"), (&hooks, "bare/hooks")]);
            assert!(said.contains("`one` is mounted in another place as well"), "{said}");
            assert_eq!(fs::read_dir(&hooks).unwrap().count(), 0, "{said}");
        });
    });
}

// ---- what somebody else makes while a program runs ----

/// Runs `script` in the project. It has to make `src/started` and to end once `src/go` is there; `edit` comes between.
fn meanwhile(h: &ToolHost, f: &Fixture, script: &str, edit: impl FnOnce()) -> Result<Value, HostError> {
    let wait = ": > src/started; until [ -e src/go ]; do sleep 0.01; done";
    std::thread::scope(|s| {
        let program = s.spawn(|| run(h, &script.replace("WAIT", wait)));
        while !f.root().join("src/started").exists() {
            assert!(!program.is_finished(), "{:?}", program.join());
            std::thread::sleep(Duration::from_millis(5));
        }
        edit();
        fs::write(f.root().join("src/go"), "").unwrap();
        program.join().unwrap()
    })
}

/// What ader took out of the project: where it was, and what is in it if it is a file.
fn taken(root: &Path) -> Vec<(String, Option<String>)> {
    let Ok(calls) = fs::read_dir(root.join(".ader/removed")) else { return Vec::new() };
    let lists =
        calls.map(|call| call.unwrap().path()).filter(|path| path.extension() == Some("txt".as_ref()));
    let mut all = Vec::new();
    for list in lists {
        let dir = list.with_extension("");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        for line in fs::read_to_string(&list).unwrap().lines().filter(|line| line.contains('\t')) {
            let (number, path) = line.split_once('\t').unwrap();
            assert!(fs::symlink_metadata(dir.join(number)).is_ok(), "{line}");
            all.push((path.to_owned(), fs::read_to_string(dir.join(number)).ok()));
        }
    }
    all.sort();
    all
}

/// What ader has to tell the user.
fn told(h: &ToolHost) -> String {
    h.take_notices().join("\n")
}

/// Runs each of `scripts` in one task of the binary, and returns what that told its user.
fn warnings(f: &Fixture, scripts: &[&str]) -> Vec<String> {
    let settings = "[allow]\nexec = [\"sh\"]\n[sandbox]\nbackend = \"landlock\"\n";
    fs::write(f.outside().join("ader.toml"), settings).unwrap();
    let script = |text: &&str| {
        format!("try {{ await tools.exec({}) }} catch {{}}", json!({"cmd": "sh", "args": ["-c", text]}))
    };
    let scripts: Vec<String> = scripts.iter().map(script).collect();
    let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
    let out = task::run(f.root(), f.outside(), &scripts, |_| {});
    let warnings = task::events(&out, "warning");
    warnings.iter().map(|warning| warning["message"].as_str().unwrap().to_owned()).collect()
}

/// Waits for what another thread or a program does.
fn until(done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn what_somebody_else_makes_or_moves_while_a_program_runs_is_not_lost() {
    landlock_only(|| {
        let f = Fixture::new();
        let root = f.root();
        for dir in ["vendor/lib/.git", "packages"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("vendor/lib/.git/history"), "all of it").unwrap();
        let h = host(root, SandboxBackend::Landlock, |_| {});
        // Where the program cannot create anything: beside a protected name, and in what was made there since. Also not in
        // what came in the place of a directory and a file that it was given.
        let elsewhere = [
            "new/.git",
            "new/HEAD",
            "new/sub/ader.toml",
            "vendor/other/.git",
            "target/.git",
            "notes.txt/.git",
        ];
        // Where it could have made the same.
        let here = ["packages/clone/.git", "packages/clone/ader.toml", "packages/HEAD"];
        let result = meanwhile(&h, &f, "WAIT", || {
            fs::rename(root.join("target"), root.join("old")).unwrap();
            fs::remove_file(root.join("notes.txt")).unwrap();
            for path in elsewhere.iter().chain(&here) {
                fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
                fs::write(root.join(path), path).unwrap();
            }
            fs::rename(root.join("vendor/lib"), root.join("packages/lib")).unwrap();
        });
        let e = violation(result, "protected");
        for path in elsewhere {
            assert_eq!(f.read(path), path);
            assert!(!e.message.contains(path), "{path}: {}", e.message);
        }
        let mut expected: Vec<_> = here.iter().map(|p| ((*p).to_owned(), Some((*p).to_owned()))).collect();
        expected.push(("packages/lib/.git".into(), None));
        expected.sort();
        assert_eq!(taken(root), expected);
        let calls = fs::read_dir(root.join(".ader/removed")).unwrap().map(|entry| entry.unwrap().path());
        let calls: Vec<_> = calls.filter(|path| path.is_dir()).collect();
        let [call] = &calls[..] else { panic!("{calls:?}") };
        let moved = (1..=4).map(|n| call.join(n.to_string()).join("history")).find(|p| p.exists());
        assert_eq!(fs::read_to_string(moved.unwrap()).unwrap(), "all of it");
        // The user has to know, because the model cannot.
        let said = told(&h);
        assert!(said.contains("`packages/lib/.git` (moved away)"), "{said}");
        assert!(
            said.contains(&format!(".ader/removed/{}.txt`", call.file_name().unwrap().display())),
            "{said}"
        );
        assert_eq!(told(&h), "", "once is enough");
    });
}

#[test]
fn a_program_is_not_blamed_for_what_it_could_not_have_made() {
    landlock_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("trees/one/.git")).unwrap();
        let h = host(f.root(), SandboxBackend::Landlock, |_| {});
        let r = meanwhile(&h, &f, "WAIT; echo ok", || {
            fs::create_dir(f.root().join("trees/two")).unwrap();
            fs::write(f.root().join("trees/two/.git"), "gitdir: elsewhere").unwrap();
        });
        assert_eq!(r.unwrap()["stdout"], "ok\n");
        assert_eq!(f.read("trees/two/.git"), "gitdir: elsewhere");
        assert_eq!((taken(f.root()), told(&h)), (vec![], String::new()));
    });
}

/// Landlock gives rights to a directory, not to a path.
#[test]
fn a_program_can_still_write_in_a_directory_that_somebody_moves() {
    landlock_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("area/sub")).unwrap();
        let h = host(f.root(), SandboxBackend::Landlock, |_| {});
        let script = "top=$PWD; cd area/sub; : > \"$top/src/started\"; \
                      until [ -e \"$top/src/go\" ]; do sleep 0.01; done; mkdir .git && echo made";
        let result = meanwhile(&h, &f, script, || {
            fs::rename(f.root().join("area"), f.root().join("other")).unwrap();
        });
        let e = violation(result, "protected");
        assert!(!f.root().join("other/sub/.git").exists(), "{e:?}");
        assert_eq!(taken(f.root()), [("other/sub/.git".to_owned(), None)]);
    });
}

/// What was there before the program of one ader can be the work of the other one's.
#[test]
fn programs_of_two_aders_cannot_plant_a_name_together() {
    landlock_only(|| {
        let f = Fixture::new();
        let root = f.root();
        for dir in ["src/repo", "src/other"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let wait = |file: &str| format!("for i in $(seq 1000); do [ -e {file} ] && break; sleep 0.01; done");
        // It plants a repository and waits until the second one is there. That one may write in `src/other`, and goes on
        // doing so when the directory gets the place where its ader saw the repository.
        let plant = "mkdir src/repo/.git; : > src/planted";
        let one = format!("{plant}; {}; mv src/repo src/old; mv src/other src/repo", wait("src/other/runs"));
        let two = format!("cd src/other; : > runs; {}; mkdir .git", wait("go"));
        let said = std::thread::scope(|s| {
            let one = s.spawn(|| warnings(&f, &[&one]));
            until(|| root.join("src/planted").exists());
            let two = s.spawn(|| warnings(&f, &[&two]));
            let one = one.join().unwrap();
            fs::write(root.join("src/repo/go"), "").unwrap();
            [one, two.join().unwrap()].map(|said| said.join("\n"))
        });
        assert!(said[0].contains("`src/old/.git` (moved away)"), "{said:?}");
        assert!(said[1].contains("`src/repo/.git` (moved away)"), "{said:?}");
        assert!(!root.join("src/repo/.git").exists());
    });
}

#[test]
fn the_user_is_told_also_when_the_call_was_cancelled() {
    landlock_only(|| {
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Landlock, |_| {});
        let planted = f.root().join("src/sub/.git");
        let e = run_until(&h, "mkdir -p src/sub/.git; sleep 30", || until(|| planted.exists())).unwrap_err();
        assert!(e.message.contains("cancelled"), "{e:?}");
        let said = told(&h);
        assert!(said.contains("`src/sub/.git` (moved away)"), "{said:?}");
        assert_eq!(taken(f.root()), [("src/sub/.git".to_owned(), None)]);
    });
}

#[test]
fn the_warning_reaches_whoever_started_ader() {
    landlock_only(|| {
        let warnings = warnings(&Fixture::new(), &["true", "mkdir -p src/sub/.git", "true"]);
        let [text] = &warnings[..] else { panic!("{warnings:?}") };
        assert!(text.contains("`src/sub/.git` (moved away)") && text.contains(".ader/removed/"), "{text}");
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

/// What is mounted in there is not ader's. As above, bubblewrap makes the mount.
#[test]
fn what_is_mounted_in_the_directory_of_a_dead_call_is_not_deleted_with_it() {
    bwrap_only(|| {
        landlock_only(|| {
            let f = Fixture::new();
            let (dead, volume) =
                (f.outside().join("cache/ader/stage/call-1-0-0"), f.outside().join("volume"));
            for dir in [dead.join("scratch/old"), dead.join("scratch/volume"), volume.join("sub")] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::set_permissions(dead.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(dead.join("lock"), "").unwrap();
            fs::write(volume.join("sub/file"), "keep").unwrap();
            let settings = "[allow]\nexec = [\"sh\"]\n[sandbox]\nbackend = \"landlock\"\n";
            fs::write(f.outside().join("ader.toml"), settings).unwrap();
            let script = "await tools.exec({cmd: 'sh', args: ['-c', 'echo ran > src/ran']})";
            let out = task::run(f.root(), f.outside(), &[script], |command| {
                command.env("XDG_CACHE_HOME", f.outside().join("cache"));
                let mut mounted = Command::new(bwrap_path().unwrap());
                mounted
                    .args(["--dev-bind", "/", "/", "--bind"])
                    .arg(&volume)
                    .arg(dead.join("scratch/volume"));
                mounted.arg("--");
                through(mounted, command);
            });
            assert_eq!(f.read("src/ran"), "ran\n", "{out:?}");
            assert_eq!(fs::read_to_string(volume.join("sub/file")).unwrap(), "keep");
            assert!(!dead.join("scratch/old").exists(), "the rest goes");
            // The mount kept it there. Once that is gone, the next ader can remove it.
            assert!(dead.join("lock").exists());
        });
    });
}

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

// ---- review round 3: scan failures, reclaim, two roots, directory modes ----

/// A directory that can be listed but not searched hides the metadata of its entries: that is
/// "cannot tell", which must refuse the native backend, not skip the hard-link check.
#[test]
fn an_unsearchable_directory_does_not_hide_a_hard_link_from_the_native_scan() {
    if rustix::process::geteuid().is_root() {
        return eprintln!("SKIPPED: root ignores directory permissions");
    }
    landlock_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("src/docs")).unwrap();
        fs::hard_link(f.root().join("notes.txt"), f.root().join("src/docs/alias.txt")).unwrap();
        let h = host(f.root(), SandboxBackend::Landlock, |c| c.allow.write = vec!["src".into()]);
        for mode in [0o444, 0o555] {
            fs::set_permissions(f.root().join("src/docs"), fs::Permissions::from_mode(mode)).unwrap();
            let result = run(&h, "true");
            fs::set_permissions(f.root().join("src/docs"), fs::Permissions::from_mode(0o755)).unwrap();
            let e = violation(result, "sandbox");
            assert!(e.message.contains("refused"), "mode {mode:o}: {}", e.message);
        }
    });
}

fn age(path: &Path) {
    let old = std::time::SystemTime::now() - Duration::from_secs(3 * 3600);
    fs::File::open(path).unwrap().set_modified(old).unwrap();
}

#[test]
fn only_real_job_directories_with_a_free_lock_are_reclaimed() {
    each_backend(|backend| {
        let stage = TempDir::new().unwrap();
        let unrelated = stage.path().join("call-notes");
        fs::create_dir_all(&unrelated).unwrap();
        fs::write(unrelated.join("agenda.txt"), "keep").unwrap();
        // The right name but nothing that proves ader made it: no lock file.
        let unlocked = stage.path().join("call-1-0-0");
        fs::create_dir_all(unlocked.join("upper-0")).unwrap();
        // A lock file that is a link is no evidence either.
        let linked = stage.path().join("call-2-0-0");
        fs::create_dir_all(&linked).unwrap();
        fs::write(stage.path().join("elsewhere"), "").unwrap();
        std::os::unix::fs::symlink(stage.path().join("elsewhere"), linked.join("lock")).unwrap();
        let dead = stage.path().join("call-3-0-0");
        fs::create_dir_all(dead.join("upper-0")).unwrap();
        fs::write(dead.join("lock"), "").unwrap();
        for dir in [&unrelated, &unlocked, &linked, &dead] {
            age(dir);
        }
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {}).with_stage_root(stage.path().to_path_buf());
        let r = run(&h, "true").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        assert!(unrelated.join("agenda.txt").exists(), "{backend:?}: an unrelated directory was deleted");
        assert!(unlocked.exists() && linked.exists(), "{backend:?}: no proof of ownership, no deletion");
        assert!(!dead.exists(), "{backend:?}: the directory of a dead call was kept");
    });
}

#[test]
fn several_write_roots_can_be_staged_and_applied_together() {
    bwrap_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("out")).unwrap();
        let h = host(f.root(), SandboxBackend::Bwrap, |c| c.allow.write = vec!["src".into(), "out".into()]);
        let r = run(&h, "true").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        let r = run(&h, "echo x > out/f && echo y > src/g").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        assert_eq!((f.read("out/f"), f.read("src/g")), ("x\n".into(), "y\n".into()));
    });
}

#[test]
fn a_directory_that_ends_read_only_is_applied_after_what_is_inside_it() {
    bwrap_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("dist/doc")).unwrap();
        fs::write(f.root().join("dist/doc/f"), "old\n").unwrap();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
        let r = run(&h, "rm -rf dist/doc && mkdir dist/doc && echo new > dist/doc/f && chmod 555 dist");
        let mode = fs::metadata(f.root().join("dist")).unwrap().permissions().mode() & 0o7777;
        fs::set_permissions(f.root().join("dist"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(code(&r.unwrap()), 0);
        assert_eq!((f.read("dist/doc/f"), mode), ("new\n".into(), 0o555));
    });
}

#[test]
fn a_mode_change_of_the_write_root_itself_is_applied() {
    bwrap_only(|| {
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Bwrap, |c| c.allow.write = vec!["src".into()]);
        let r = run(&h, "chmod 555 src");
        let mode = fs::metadata(f.root().join("src")).unwrap().permissions().mode() & 0o7777;
        fs::set_permissions(f.root().join("src"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(code(&r.unwrap()), 0);
        assert_eq!(mode, 0o555, "the live mode of the write root");
        // A call that changes nothing leaves the root alone.
        let r = run(&h, "true").unwrap();
        assert_eq!(code(&r), 0, "{r}");
        assert_eq!(fs::metadata(f.root().join("src")).unwrap().permissions().mode() & 0o7777, 0o755);
    });
}

// ---- review round 4 ----

#[test]
fn a_write_root_with_a_protected_subtree_below_it_stays_writable_around_it() {
    each_backend(|backend| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("work/hooks")).unwrap();
        let config = format!("[core]\n\thooksPath = {}/work/hooks\n", f.root().display());
        fs::write(f.root().join(".git/config"), config).unwrap();
        fs::write(f.root().join("work/f.txt"), "old\n").unwrap();
        let h = host(f.root(), backend, |c| c.allow.write = vec!["work".into()]);
        let r = sh(&h, "echo ok > work/f.txt; echo bad > work/hooks/pre-commit");
        assert_eq!(f.read("work/f.txt"), "ok\n", "{backend:?}: the root was dropped: {r}");
        assert!(!f.root().join("work/hooks/pre-commit").exists(), "{backend:?}: {r}");
    });
}

#[test]
fn names_planted_in_a_tree_that_outgrew_the_preflight_budget_are_still_removed() {
    landlock_only(|| {
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Landlock, |_| {}).with_scan_entries(40);
        let script = "mkdir -p src/big src/sub/.git && i=0 && while [ $i -lt 120 ]; do : > src/big/f$i; i=$((i+1)); done";
        let e = violation(run(&h, script), "protected");
        assert!(!f.root().join("src/sub/.git").exists(), "{e:?}");
        assert!(e.message.contains("created protected paths"), "{}", e.message);
    });
}

#[test]
fn a_hard_link_to_a_name_inside_a_head_directory_does_not_count_as_a_link_inside_the_roots() {
    landlock_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("src/bare/objects")).unwrap();
        fs::write(f.root().join("src/bare/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(f.root().join("src/bare/objects/x"), "object\n").unwrap();
        fs::hard_link(f.root().join("src/bare/objects/x"), f.root().join("src/f")).unwrap();
        let h = host(f.root(), SandboxBackend::Landlock, |c| c.allow.write = vec!["src".into()]);
        let e = violation(run(&h, "echo changed > src/f"), "sandbox");
        assert!(e.message.contains("hard links"), "{}", e.message);
        assert_eq!(f.read("src/bare/objects/x"), "object\n");
    });
}

#[test]
fn a_hooks_directory_of_a_nested_repository_is_not_granted_because_a_sibling_came_first() {
    landlock_only(|| {
        let f = Fixture::new();
        // The order of a directory listing is not defined: with many pairs, some hooks
        // directory is visited before the nested repository that names it.
        let mut script = String::new();
        for i in 0..24 {
            let (hooks, repo) = (format!("src/s{i}/hooks"), format!("src/n{i}/.git"));
            fs::create_dir_all(f.root().join(&hooks)).unwrap();
            fs::create_dir_all(f.root().join(&repo)).unwrap();
            fs::write(f.root().join(&repo).join("HEAD"), "ref: refs/heads/main\n").unwrap();
            let config = format!("[core]\n\thooksPath = {}/{hooks}\n", f.root().display());
            fs::write(f.root().join(&repo).join("config"), config).unwrap();
            script.push_str(&format!("echo bad > {hooks}/pre-commit; "));
        }
        fs::write(f.root().join("src/ok.txt"), "old\n").unwrap();
        let h = host(f.root(), SandboxBackend::Landlock, |c| c.allow.write = vec!["src".into()]);
        let r = sh(&h, &format!("echo ok > src/ok.txt; {script}"));
        assert_eq!(f.read("src/ok.txt"), "ok\n", "{r}");
        for i in 0..24 {
            let planted = f.root().join(format!("src/s{i}/hooks/pre-commit"));
            assert!(!planted.exists(), "hooks directory {i} was writable: {r}");
        }
    });
}

#[test]
fn a_fifo_named_lock_does_not_block_the_reclaim() {
    each_backend(|backend| {
        let stage = TempDir::new().unwrap();
        let job = stage.path().join("call-7-0-0");
        fs::create_dir_all(&job).unwrap();
        let made = Command::new("mkfifo").arg(job.join("lock")).status().unwrap();
        assert!(made.success());
        let (root, stage_path) = (TempDir::new().unwrap(), stage.path().to_path_buf());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let h = host(root.path(), backend, |_| {}).with_stage_root(stage_path);
            let _ = tx.send(run(&h, "true").is_ok());
        });
        let done = rx.recv_timeout(Duration::from_secs(20));
        assert_eq!(done, Ok(true), "{backend:?}: the reclaim opened the FIFO and blocked");
        assert!(job.exists(), "a FIFO is no proof that the directory is ours");
    });
}

#[test]
fn a_staging_root_that_is_a_symbolic_link_is_not_used_and_not_changed() {
    bwrap_only(|| {
        let real = TempDir::new().unwrap();
        fs::set_permissions(real.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let holder = TempDir::new().unwrap();
        let link = holder.path().join("stage");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {}).with_stage_root(link);
        violation(run(&h, "true"), "sandbox");
        let mode = fs::metadata(real.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode, fs::read_dir(real.path()).unwrap().count()), (0o755, 0));
    });
}

// ---- review round 5: ancestor repositories, protected roots, order, planted sibling repos ----

#[test]
fn a_nested_repository_above_a_narrow_write_root_still_protects_its_hooks() {
    landlock_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("packages/app/.git")).unwrap();
        fs::create_dir_all(f.root().join("packages/app/work/hooks")).unwrap();
        fs::write(f.root().join("packages/app/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(f.root().join("packages/app/.git/config"), "[core]\n\thooksPath = work/hooks\n").unwrap();
        fs::write(f.root().join("packages/app/work/hooks/pre-commit"), "old\n").unwrap();
        fs::write(f.root().join("packages/app/work/f.txt"), "old\n").unwrap();
        let h =
            host(f.root(), SandboxBackend::Landlock, |c| c.allow.write = vec!["packages/app/work".into()]);
        let r = sh(&h, "echo ok > packages/app/work/f.txt; echo bad > packages/app/work/hooks/pre-commit");
        assert_eq!(f.read("packages/app/work/f.txt"), "ok\n", "{r}");
        assert_eq!(f.read("packages/app/work/hooks/pre-commit"), "old\n", "the hooks were writable: {r}");
    });
}

#[test]
fn an_empty_hooks_directory_that_is_a_write_root_of_its_own_is_not_granted() {
    landlock_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("src/tools/hooks")).unwrap();
        fs::create_dir_all(f.root().join("src/vendor/.git")).unwrap();
        fs::write(f.root().join("src/vendor/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(f.root().join("src/vendor/.git/config"), "[core]\n\thooksPath = ../tools/hooks\n").unwrap();
        let h = host(f.root(), SandboxBackend::Landlock, |c| {
            c.allow.write = vec!["src/tools/hooks".into(), "src/vendor".into()];
        });
        let r = sh(&h, "echo bad > src/tools/hooks/pre-commit");
        assert!(
            !f.root().join("src/tools/hooks/pre-commit").exists(),
            "the hooks directory was writable: {r}"
        );
    });
}

#[test]
fn a_symlinked_staging_root_is_refused_before_anything_in_it_is_reclaimed() {
    landlock_only(|| {
        let real = TempDir::new().unwrap();
        let job = real.path().join("call-1-0-0");
        fs::create_dir_all(job.join("upper-0")).unwrap();
        fs::write(job.join("lock"), "").unwrap();
        fs::set_permissions(&job, fs::Permissions::from_mode(0o755)).unwrap();
        let holder = TempDir::new().unwrap();
        let link = holder.path().join("stage");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Landlock, |_| {}).with_stage_root(link);
        assert!(run(&h, "true").is_err());
        assert!(job.join("lock").exists(), "a job was reclaimed through the link");
        assert_eq!(fs::metadata(&job).unwrap().permissions().mode() & 0o777, 0o755);
    });
}

/// A planted repository that names a sibling directory as its hooks directory must not hide
/// what is planted in that sibling. Listing order is undefined, so there are many pairs.
fn sibling_pairs() -> (String, usize) {
    let mut script = String::from("P=$(pwd); ");
    let n = 16;
    for i in 0..n {
        script.push_str(&format!(
            "mkdir -p src/hk{i} src/repo{i}/.git && echo x > src/repo{i}/.git/HEAD && \
             printf '[core]\\n\\thooksPath = %s/src/hk{i}\\n' \"$P\" > src/repo{i}/.git/config && \
             mkdir src/hk{i}/.git; "
        ));
    }
    (script, n)
}

fn siblings_clean(root: &Path, n: usize) -> bool {
    (0..n).all(|i| {
        !root.join(format!("src/hk{i}/.git")).exists() && !root.join(format!("src/repo{i}/.git")).exists()
    })
}

#[test]
fn protected_names_planted_in_a_hooks_directory_that_a_planted_repository_names_are_removed() {
    landlock_only(|| {
        let (script, n) = sibling_pairs();
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Landlock, |_| {});
        // Normal exit.
        let e = violation(run(&h, &script), "protected");
        assert!(siblings_clean(f.root(), n), "after an exit: {e:?}");
        // Timeout and cancel.
        let text = format!("{script} sleep 30");
        let r = call(&h, json!({"cmd": "sh", "args": ["-c", text.clone()], "timeout_s": 2}));
        assert!(r.is_err(), "{r:?}");
        assert!(siblings_clean(f.root(), n), "after a timeout");
        let e = run_cancelled(&h, &text, Duration::from_millis(1500)).unwrap_err();
        assert!(e.message.contains("cancelled"), "{e:?}");
        assert!(siblings_clean(f.root(), n), "after a cancel");
    });
}

#[test]
fn names_planted_in_a_protected_write_root_of_its_own_are_removed() {
    landlock_only(|| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("src/hooks")).unwrap();
        fs::create_dir_all(f.root().join("src/vendor")).unwrap();
        let h = host(f.root(), SandboxBackend::Landlock, |c| {
            c.allow.write = vec!["src/hooks".into(), "src/vendor".into()];
        });
        // The new repository names the sibling root as its hooks directory, and the program
        // plants every protected name there as well.
        let script = "P=$(pwd); mkdir -p src/vendor/.git && echo x > src/vendor/.git/HEAD && \
                      printf '[core]\\n\\thooksPath = ../hooks\\n' > src/vendor/.git/config; \
                      mkdir -p src/hooks/.git src/hooks/.ader && echo x > src/hooks/ader.toml; ";
        let clean = || {
            ["src/hooks/.git", "src/hooks/.ader", "src/hooks/ader.toml", "src/vendor/.git"]
                .iter()
                .all(|p| !f.root().join(p).exists())
        };
        let e = violation(run(&h, script), "protected");
        assert!(clean(), "after an exit: {e:?}");
        let text = format!("{script} sleep 30");
        let r = call(&h, json!({"cmd": "sh", "args": ["-c", text.clone()], "timeout_s": 2}));
        assert!(r.is_err(), "{r:?}");
        assert!(clean(), "after a timeout");
        let e = run_cancelled(&h, &text, Duration::from_millis(1500)).unwrap_err();
        assert!(e.message.contains("cancelled"), "{e:?}");
        assert!(clean(), "after a cancel");
    });
}
