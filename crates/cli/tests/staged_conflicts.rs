//! Edits made outside a running bubblewrap overlay must survive its commit.
mod common;

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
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
    if let Some(why) = bwrap_problem() {
        return eprintln!("SKIPPED bwrap backend: {why}");
    }
    let f = Fixture::new();
    let h = host(f.root(), Bwrap, |c| c.allow.write = vec!["src".into(), "target".into()])
        .with_stage_root(f.outside().join("stage"));
    test(&f, &h);
}

// Wait for the program's marker in its private overlay. The program waits for
// the editor's signal in the read-only part of the project.
fn during(f: &Fixture, h: &ToolHost, program: &str, edit: impl FnOnce()) -> Result<Value, HostError> {
    between(f, h, program, edit, ":")
}

fn between(
    f: &Fixture,
    h: &ToolHost,
    program: &str,
    edit: impl FnOnce(),
    rest: &str,
) -> Result<Value, HostError> {
    let release = f.root().join("notes.txt");
    fs::write(&release, "").unwrap();
    let script = format!(
        "set -e; {program}; touch src/ready; while [ ! -s notes.txt ]; do sleep 0.02; done; \
         rm src/ready; {rest}; printf 'tests passed'"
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
        ("mkdir -p src/made/deep; echo program > src/made/deep/a", &[("next", "made")], "new"),
    ] {
        staged(|f, h| {
            write(f, &["src/current/deep/a", "src/next/deep/a"], "old");
            let at = |name: &str| f.root().join("src").join(name);
            let r = during(f, h, program, || {
                moves.iter().for_each(|(from, to)| fs::rename(at(from), at(to)).unwrap());
            })
            .unwrap();
            let name = if what == "new" { "made" } else { "current" };
            check(&r, if what == "new" { 1 } else { 2 }, &[&format!("`src/{name}` ({what})")]);
            assert_eq!(
                fs::read_to_string(at(name).join("deep/a")).ok().as_deref(),
                (what != "removed").then_some("old")
            );
            assert!(!at("b").exists());
        });
    }
    // A new file changes the directory as well, but it is the same one.
    staged(|f, h| {
        write(f, &["src/current/a"], "old");
        let program = "echo program > src/current/a";
        let r = during(f, h, program, || write(f, &["src/current/b"], "user")).unwrap();
        check(&r, 1, &[]);
        assert_eq!((f.read("src/current/a"), f.read("src/current/b")), ("program\n".into(), "user".into()));
    });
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
fn identical_bytes_do_not_create_a_conflict() {
    staged(|f, h| {
        let r = during(f, h, "printf same > src/a.txt; chmod 755 src/a.txt", || {
            fs::write(f.root().join("src/a.txt"), "same").unwrap();
        })
        .unwrap();
        check(&r, 1, &[]);
        assert_eq!(fs::metadata(f.root().join("src/a.txt")).unwrap().mode() & 0o777, 0o755);
    });
}

#[test]
fn the_program_wins_only_in_a_directory_that_git_ignores() {
    let program = "echo build > target/sub/result; echo test > src/.env; echo test > target/tree/file";
    // A single ignored file can be written by hand, and so can a repository in an ignored directory.
    for (edited, theirs) in
        [("target/sub/result", None), ("src/.env", Some(3)), ("target/tree/file", Some(3))]
    {
        staged(|f, h| {
            fs::write(f.root().join(".gitignore"), "/target/\n.env\n").unwrap();
            fs::create_dir_all(f.root().join("target/tree/.git")).unwrap();
            fs::create_dir(f.root().join("target/sub")).unwrap();
            let r = during(f, h, program, || write(f, &[edited], "mine")).unwrap();
            check(&r, 3, theirs.map(|_| edited).as_slice());
            assert_eq!(f.read(edited), if theirs.is_some() { "mine" } else { "build\n" });
            assert_eq!(f.root().join("target/sub/result").exists(), theirs.is_none());
        });
    }
}

#[test]
fn output_that_another_build_cleared_away_stays_away_unless_it_could_be_more_than_output() {
    // As rustc does it with the directory of its last run. The link makes a copy of the original as well.
    let program = "mkdir target/new; ln target/old/part target/new/part; echo more > target/last/deep/more";
    for (rest, changed) in [(":", 0), ("mv src/a.txt target/old/", 2)] {
        staged(|f, h| {
            fs::write(f.root().join(".gitignore"), "/target/\n").unwrap();
            write(f, &["target/old/part", "target/last/deep/part"], "old");
            let r = during(f, h, &format!("{program}; {rest}"), || {
                for dir in ["target/old", "target/last"] {
                    fs::remove_dir_all(f.root().join(dir)).unwrap();
                }
            })
            .unwrap();
            assert!(["target/old", "target/last"].iter().all(|dir| !f.root().join(dir).exists()));
            assert_eq!(f.read("src/a.txt"), "source\n");
            if changed > 0 {
                assert!(!f.root().join("target/new").exists());
                return check(&r, 2 + changed, &["`target/last` (removed)", "`target/old` (removed)"]);
            }
            assert_eq!((code(&r), &r["applied_changes"]), (0, &1.into()), "{r}");
            assert!(r.get("discarded_changes").is_none(), "{r}");
            let hint = r["sandbox_hint"].as_str().unwrap();
            assert!(hint.contains("left out: `target/last` (removed), `target/old` (removed)"), "{hint}");
            assert_eq!(f.read("target/new/part"), "old");
        });
    }
}

#[test]
fn a_build_tool_sees_an_edit_the_program_missed_and_a_change_that_arrived_late() {
    staged(|f, h| {
        fs::write(f.root().join(".gitignore"), "/target/\n").unwrap();
        // The program has looked at the file, and goes on with the old one when an editor puts another in its place.
        let program = "cat src/a.txt > /dev/null; echo late > src/late";
        let edit = || {
            write(f, &["src/temp"], "edit");
            fs::rename(f.root().join("src/temp"), f.root().join("src/a.txt")).unwrap();
            write(f, &["target/outside"], "built without src/late");
        };
        let r = between(f, h, program, edit, "cp src/a.txt target/inside").unwrap();
        check(&r, 2, &[]);
        let time = |name: &str| fs::metadata(f.root().join(name)).unwrap().modified().unwrap();
        assert!(time("target/inside") < time("src/a.txt"), "built from {:?}", f.read("target/inside"));
        assert!(time("target/outside") < time("src/late"));
    });
}

#[test]
fn staged_ignore_rules_cannot_discard_an_edit_in_the_same_batch() {
    staged(|f, h| {
        fs::create_dir(f.root().join("src/sub")).unwrap();
        let r = during(f, h, "echo sub/ > src/.gitignore; echo build > src/sub/file", || {
            fs::write(f.root().join("src/sub/file"), "mine").unwrap();
        })
        .unwrap();
        assert_eq!(f.read("src/sub/file"), "mine");
        check(&r, 2, &["src/sub/file"]);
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
    type Case<'a> = (&'a str, &'a dyn Fn(&Fixture), &'a str);
    let edit = |f: &Fixture| write(f, &["src/a.txt"], "mine");
    let clear = |f: &Fixture| fs::remove_dir_all(f.root().join("target/old")).unwrap();
    let cases: [Case<'_>; 2] = [
        ("echo server > ../../src/a.txt", &edit, "`src/a.txt` (changed)"),
        ("echo server > part", &clear, "left out: `target/old` (removed)"),
    ];
    for (changes, somebody, expected) in cases {
        staged(|f, h| {
            fs::write(f.root().join(".gitignore"), "/target/\n").unwrap();
            write(f, &["target/old/part"], "old");
            let program = ServiceProgram {
                name: "sh".into(),
                args: vec![
                    "-c".into(),
                    format!(
                        "cd target/old; echo ready; read -r line; {changes}; echo ok > ../other; echo done"
                    ),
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
            somebody(f);
            server.send(b"write", until, &ctx).unwrap();
            assert_eq!(server.receive(until, &ctx).unwrap(), b"done");
            let error = server.settle(&ctx).err().expect("the server silently lost something");
            assert!(error.message.contains(expected), "{error:?}");
            assert_eq!(f.read("src/a.txt"), if expected.contains("src") { "mine" } else { "source\n" });
            assert_eq!(f.root().join("target/other").exists(), expected.contains("left out"));
        });
    }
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
