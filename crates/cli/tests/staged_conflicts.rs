//! Edits made outside a running bubblewrap overlay must survive its commit.
mod common;

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use ader_config::SandboxBackend::Bwrap;
use ader_engine::{CallContext, HostError};
use ader_tools::{ServiceProgram, ToolHost};
use common::*;
use serde_json::{json, Value};

fn staged(test: impl FnOnce(&Fixture, &ToolHost)) {
    staged_in(&["src", "target"], test);
}

fn staged_in(write_roots: &[&str], test: impl FnOnce(&Fixture, &ToolHost)) {
    if let Some(why) = bwrap_problem() {
        return eprintln!("SKIPPED bwrap backend: {why}");
    }
    let f = Fixture::new();
    let h = host(f.root(), Bwrap, |c| c.allow.write = write_roots.iter().map(ToString::to_string).collect())
        .with_stage_root(f.outside().join("stage"));
    test(&f, &h);
}

// Wait for the program's marker in its private overlay. The program waits for
// the editor's signal in the read-only part of the project.
fn during(f: &Fixture, h: &ToolHost, program: &str, edit: impl FnOnce()) -> Result<Value, HostError> {
    during_in("src", f, h, program, edit)
}

fn during_in(
    write_root: &str,
    f: &Fixture,
    h: &ToolHost,
    program: &str,
    edit: impl FnOnce(),
) -> Result<Value, HostError> {
    let release = f.root().join("notes.txt");
    fs::write(&release, "").unwrap();
    let script = format!(
        "set -e; {program}; cd {write_root}; touch ready; while [ ! -s \"$OLDPWD/notes.txt\" ]; do sleep 0.02; done; \
         rm ready; printf 'tests passed'"
    );
    thread::scope(|scope| {
        let run = scope.spawn(|| call(h, json!({"cmd":"sh","args":["-c",script],"timeout_s":60})));
        let start = Instant::now();
        while !fs::read_dir(f.outside().join("stage"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().join("upper-0/ready").is_file())
        {
            if run.is_finished() {
                panic!("program exited before it was ready: {:?}", run.join().unwrap());
            }
            assert!(start.elapsed() < Duration::from_secs(60), "program never became ready");
            thread::sleep(Duration::from_millis(2));
        }
        edit();
        fs::write(release, "done").unwrap();
        run.join().unwrap()
    })
}

// All of the program's changes are applied, or none because of these paths. Its output is there either way.
fn check(result: &Value, changes: u64, theirs: &[&str]) {
    assert_eq!(code(result), 0, "{result}");
    assert_eq!(result["stdout"], "tests passed", "{result}");
    let (done, not) = match theirs {
        [] => ("applied_changes", "discarded_changes"),
        _ => ("discarded_changes", "applied_changes"),
    };
    assert_eq!((&result[done], &result[not]), (&changes.into(), &Value::Null), "{result}");
    let hint = result["sandbox_hint"].as_str().unwrap_or_default();
    assert_eq!(hint.matches('`').count(), 2 * theirs.len(), "{result}");
    assert!(theirs.iter().all(|path| hint.contains(path)), "{result}");
}

fn write(f: &Fixture, files: &[&str], text: &str) {
    for name in files {
        let path = f.root().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

#[test]
fn a_line_added_while_the_program_ran_stays_and_nothing_is_applied() {
    staged(|f, h| {
        let r = during(f, h, "sed -i s/source/formatted/ src/a.txt; echo ok > src/b", || {
            writeln!(OpenOptions::new().append(true).open(f.root().join("src/a.txt")).unwrap(), "added")
                .unwrap();
        })
        .unwrap();
        assert_eq!(f.read("src/a.txt"), "source\nadded\n");
        assert!(!f.root().join("src/b").exists());
        check(&r, 2, &["`src/a.txt` (changed)"]);
    });
}

#[test]
fn a_new_inode_with_an_old_mtime_survives() {
    staged(|f, h| {
        let r = during(f, h, "printf program > src/a.txt", || {
            let other = f.root().join("src/temp");
            fs::write(&other, "my edit").unwrap();
            File::open(&other).unwrap().set_modified(UNIX_EPOCH).unwrap();
            fs::rename(other, f.root().join("src/a.txt")).unwrap();
        })
        .unwrap();
        assert_eq!(f.read("src/a.txt"), "my edit");
        check(&r, 1, &["src/a.txt"]);
    });
}

#[test]
fn what_the_program_removed_moved_away_or_created_stays_as_somebody_else_wrote_it() {
    staged(|f, h| {
        let files = ["src/a.txt", "src/b", "src/c"];
        write(f, &files[1..2], "old");
        let r = during(f, h, "rm src/a.txt; mv src/b src/moved; echo new > src/c", || {
            write(f, &files, "user");
        })
        .unwrap();
        files.iter().for_each(|name| assert_eq!(f.read(name), "user"));
        assert!(!f.root().join("src/moved").exists());
        check(&r, 4, &files);
    });
}

#[test]
fn a_move_to_a_name_that_somebody_else_took_loses_nothing() {
    // The order of the names decides which of the two changes comes first.
    for (from, to) in [("src/draft", "src/final"), ("src/draft", "src/archive")] {
        for inner in ["", "/deep/notes"] {
            staged(|f, h| {
                let (source, target) = (format!("{from}{inner}"), format!("{to}{inner}"));
                write(f, &[&source], "the only copy");
                let r = during(f, h, &format!("mv {from} {to}"), || write(f, &[&target], "user")).unwrap();
                assert_eq!((f.read(&source), f.read(&target)), ("the only copy".into(), "user".into()));
                check(&r, 2, &[to]);
            });
        }
    }
}

#[test]
fn an_edit_deep_in_a_directory_prevents_its_removal_and_its_replacement() {
    staged(|f, h| {
        let files = ["src/one/nested/file", "src/two/nested/file"];
        write(f, &files, "old");
        let program = "rm -rf src/one src/two; mkdir src/two; echo new > src/two/file";
        let r = during(f, h, program, || write(f, &files, "edited")).unwrap();
        check(&r, 2, &files);
        files.iter().for_each(|name| assert_eq!(f.read(name), "edited"));
        assert!(!f.root().join("src/two/file").exists());
    });
}

#[test]
fn another_directory_in_the_same_place_or_none_is_a_conflict() {
    let edit = "echo program > src/current/deep/a; echo program > src/b";
    // The files in the directory that somebody moves there are older than the start of the program.
    for (program, moves, what) in [
        (edit, &[("current", "previous"), ("next", "current")][..], "replaced"),
        (edit, &[("current", "previous")], "removed"),
        ("mkdir -p src/made/deep; echo b > src/b; echo a > src/made/deep/a", &[("next", "made")], "new"),
    ] {
        staged(|f, h| {
            write(f, &["src/current/deep/a", "src/next/deep/a"], "old");
            let at = |name: &str| f.root().join("src").join(name);
            let r = during(f, h, program, || {
                moves.iter().for_each(|(from, to)| fs::rename(at(from), at(to)).unwrap());
            })
            .unwrap();
            let (name, taken) = if what == "new" { ("made", "made/deep/a") } else { ("current", "current") };
            check(&r, 2, &[&format!("`src/{taken}` ({what})")]);
            assert_eq!(
                fs::read_to_string(at(name).join("deep/a")).ok().as_deref(),
                (what != "removed").then_some("old")
            );
            assert!(!at("b").exists());
        });
    }
}

#[test]
fn another_directory_above_the_write_root_is_a_conflict() {
    // The write root in it has another number, but no newer time.
    let root = "pkg/src";
    staged_in(&[root], |f, h| {
        write(f, &["pkg/src/a", "other/src/a"], "old");
        let r = during_in(root, f, h, "echo program | tee pkg/src/a > pkg/src/b", || {
            fs::rename(f.root().join("pkg"), f.root().join("was")).unwrap();
            fs::rename(f.root().join("other"), f.root().join("pkg")).unwrap();
        })
        .unwrap();
        check(&r, 2, &["`pkg` (replaced)"]);
        assert_eq!((f.read("pkg/src/a"), f.read("was/src/a")), ("old".into(), "old".into()));
        assert!(!f.root().join("pkg/src/b").exists());
    });
}

#[test]
fn permissions_that_somebody_else_set_stay() {
    for (program, path, what) in [
        // The program left them as they were.
        ("echo program > src/b", "src", None),
        ("echo program > src/dir/b", "src/dir", None),
        ("chmod 775 src", "src", Some("changed")),
        ("chmod 775 src/dir", "src/dir", Some("changed")),
        ("chmod 775 src/dir", "src/dir", Some("replaced")),
        ("chmod 775 src/a.txt", "src/a.txt", Some("changed")),
        ("mkdir -m 755 src/made; echo program > src/made/b", "src/made", Some("new")),
    ] {
        staged(|f, h| {
            write(f, &["src/dir/file"], "old");
            let at = f.root().join(path);
            let r = during(f, h, program, || {
                if what == Some("replaced") {
                    fs::remove_dir_all(&at).unwrap();
                }
                if matches!(what, Some("new" | "replaced")) {
                    fs::create_dir(&at).unwrap();
                }
                fs::set_permissions(&at, Permissions::from_mode(0o700)).unwrap();
            })
            .unwrap();
            let theirs = what.map(|what| format!("`{path}` ({what})"));
            let theirs: Vec<&str> = theirs.iter().map(String::as_str).collect();
            check(&r, if what == Some("new") { 2 } else { 1 }, &theirs);
            assert_eq!(fs::metadata(&at).unwrap().mode() & 0o777, 0o700, "{program}");
            fs::set_permissions(&at, Permissions::from_mode(0o755)).unwrap();
        });
    }
}

#[test]
fn a_directory_that_both_changed_or_created_holds_the_files_of_both() {
    staged(|f, h| {
        let theirs = ["src/there/b", "src/new/b"];
        write(f, &["src/there/a"], "old");
        let program = "mkdir src/new; echo program > src/new/a; echo program > src/there/a";
        let r = during(f, h, program, || write(f, &theirs, "user")).unwrap();
        check(&r, 2, &[]);
        assert_eq!((f.read("src/new/a"), f.read("src/there/a")), ("program\n".into(), "program\n".into()));
        theirs.iter().for_each(|name| assert_eq!(f.read(name), "user"));
    });
}

#[test]
fn what_somebody_else_moved_away_does_not_come_back() {
    // For the program it is still in the old place. If it removes it, both want the same.
    for (program, name, conflict) in [
        ("echo program > src/a.txt", "src/a.txt", true),
        ("rm src/a.txt", "src/a.txt", false),
        ("echo program > src/dir/new", "src/dir", true),
        ("rm -r src/dir; mkdir src/dir", "src/dir", true),
        ("rm -r src/dir; echo program > src/dir", "src/dir", true),
        ("rm -r src/dir; ln -s a.txt src/dir", "src/dir", true),
        ("rm -r src/dir", "src/dir", false),
    ] {
        staged(|f, h| {
            write(f, &["src/a.txt", "src/dir/file"], "old");
            let moved = f.root().join("src/moved");
            let program = format!("echo program > src/b; {program}");
            let r = during(f, h, &program, || fs::rename(f.root().join(name), &moved).unwrap()).unwrap();
            let theirs = format!("`{name}` (removed)");
            check(&r, 2, &[&*theirs][..usize::from(conflict)]);
            assert!(!f.root().join(name).exists(), "{program}");
            assert_eq!(f.root().join("src/b").exists(), !conflict, "{program}");
            let file = if moved.is_dir() { moved.join("file") } else { moved };
            assert_eq!(fs::read_to_string(file).unwrap(), "old", "{program}");
        });
    }
}

#[test]
fn a_link_that_leads_nowhere_does_not_replace_one_that_works() {
    staged(|f, h| {
        write(f, &["src/doc"], "value");
        std::os::unix::fs::symlink("other", f.root().join("src/link")).unwrap();
        let r = during(f, h, "ln -sfn doc/ src/link", || {
            fs::remove_file(f.root().join("src/link")).unwrap();
            std::os::unix::fs::symlink("doc", f.root().join("src/link")).unwrap();
        })
        .unwrap();
        check(&r, 1, &["src/link"]);
        assert_eq!(f.read("src/link"), "value");
    });
}

#[test]
fn identical_bytes_and_permissions_do_not_create_a_conflict() {
    staged(|f, h| {
        // In a file from before, and in one that both created.
        let program = "printf same | tee src/a.txt > src/new; chmod 755 src/a.txt; ln -s a.txt src/link";
        let r = during(f, h, program, || {
            write(f, &["src/a.txt", "src/new"], "same");
            let file = f.root().join("src/a.txt");
            fs::set_permissions(&file, Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("a.txt", f.root().join("src/link")).unwrap();
        })
        .unwrap();
        check(&r, 3, &[]);
        assert_eq!(fs::metadata(f.root().join("src/a.txt")).unwrap().mode() & 0o777, 0o755);
    });
}

#[test]
fn moving_an_original_aside_does_not_invalidate_its_other_name() {
    staged(|f, h| {
        fs::create_dir(f.root().join("src/old")).unwrap();
        for other in ["src/b", "src/old/c"] {
            fs::hard_link(f.root().join("src/a.txt"), f.root().join(other)).unwrap();
        }
        let r = sh(h, "echo one > src/a.txt; echo two > src/b; rm -r src/old");
        assert_eq!(code(&r), 0, "{r}");
        assert_eq!(r["applied_changes"], 3, "{r}");
        assert!(!f.root().join("src/old").exists());
        assert_eq!(f.read("src/a.txt"), "one\n");
        assert_eq!(f.read("src/b"), "two\n");
        assert!(r.get("sandbox_hint").is_none(), "{r}");
    });
}

#[test]
fn the_write_of_another_ader_process_survives() {
    const CHILD: &str = "ADER_TEST_STAGED_PROJECT";
    if let Some(root) = std::env::var_os(CHILD) {
        let h = host(root.as_ref(), Bwrap, |_| {});
        call_tool(&h, "fs.write", json!({"path":"src/a.txt","content":"second"})).unwrap();
        return;
    }
    staged(|f, h| {
        let r = during(f, h, "printf first > src/a.txt", || {
            let other = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "the_write_of_another_ader_process_survives"])
                .env(CHILD, f.root())
                .output()
                .unwrap();
            assert!(other.status.success(), "{other:?}");
        })
        .unwrap();
        assert_eq!(f.read("src/a.txt"), "second");
        check(&r, 1, &["src/a.txt"]);
    });
}

#[test]
fn a_server_reports_what_was_not_applied_since_its_start_even_after_an_earlier_exchange() {
    staged(|f, h| {
        let program = ServiceProgram {
            name: "sh".into(),
            args: vec![
                "-c".into(),
                "echo ready; read -r line; echo server | tee src/a.txt > src/other; echo done".into(),
            ],
            env: vec![],
            global: false,
            sandbox: true,
        };
        let stop = AtomicBool::new(false);
        let until = Instant::now() + Duration::from_secs(60);
        let ctx = CallContext::new(until, &stop);
        let mut server = h.launcher().start(&program, &ctx).unwrap();
        assert_eq!(server.receive(until, &ctx).unwrap(), b"ready");
        let mut server = server.settle(&ctx).unwrap().unwrap();
        write(f, &["src/a.txt"], "mine");
        server.send(b"write", until, &ctx).unwrap();
        assert_eq!(server.receive(until, &ctx).unwrap(), b"done");
        let error = server.settle(&ctx).err().expect("the server silently lost something");
        assert!(error.message.contains("`src/a.txt` (changed)"), "{error:?}");
        assert_eq!(f.read("src/a.txt"), "mine");
        assert!(!f.root().join("src/other").exists());
    });
}

#[test]
fn an_immediately_preceding_write_is_never_a_conflict() {
    staged(|f, h| {
        for i in 0..200 {
            call_tool(h, "fs.read", json!({"path":"src/a.txt"})).unwrap();
            call_tool(h, "fs.write", json!({"path":"src/a.txt", "content":i.to_string()})).unwrap();
            let r = sh(h, "printf updated > src/a.txt");
            assert_eq!(code(&r), 0, "{i}: {r}");
            assert!(r.get("sandbox_hint").is_none(), "{i}: {r}");
            assert_eq!(f.read("src/a.txt"), "updated");
        }
    });
}
