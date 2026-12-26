//! Edits made outside a running bubblewrap overlay must survive its commit.
mod common;

use std::fs::{self, File, OpenOptions};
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
    let release = f.root().join("notes.txt");
    fs::write(&release, "").unwrap();
    let script = format!(
        "set -e; {program}; touch src/ready; while [ ! -s notes.txt ]; do sleep 0.02; done; \
         rm src/ready; printf 'tests passed'"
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

fn check(result: &Value, applied: u64, skipped: &[&str]) {
    assert_eq!(code(result), 0, "{result}");
    assert_eq!(result["stdout"], "tests passed", "{result}");
    assert_eq!(result["applied_changes"].as_u64().unwrap_or_default(), applied, "{result}");
    assert_eq!(result.get("sandbox_hint").is_none(), skipped.is_empty(), "{result}");
    for name in skipped {
        assert!(result["sandbox_hint"].as_str().unwrap().contains(name), "{result}");
    }
}

#[test]
fn formatting_then_testing_keeps_a_users_line_and_applies_other_files() {
    staged(|f, h| {
        let r = during(f, h, "sed -i s/source/formatted/ src/a.txt; echo ok > src/b", || {
            writeln!(OpenOptions::new().append(true).open(f.root().join("src/a.txt")).unwrap(), "added")
                .unwrap();
        })
        .unwrap();
        assert_eq!(f.read("src/a.txt"), "source\nadded\n");
        assert_eq!(f.read("src/b"), "ok\n");
        check(&r, 1, &["src/a.txt"]);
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
        check(&r, 0, &["src/a.txt"]);
    });
}

#[test]
fn removing_moving_and_creating_preserve_concurrent_edits() {
    staged(|f, h| {
        fs::write(f.root().join("src/b"), "old").unwrap();
        let files = ["src/a.txt", "src/b", "src/c"];
        let r = during(f, h, "rm src/a.txt; mv src/b src/moved; echo new > src/c", || {
            for name in files {
                fs::write(f.root().join(name), "user").unwrap();
            }
        })
        .unwrap();
        for name in files {
            assert_eq!(f.read(name), "user");
        }
        assert_eq!(f.read("src/moved"), "old");
        check(&r, 1, &["`src/a.txt` (not removed)", "`src/b` (not removed)", "`src/c` (not written)"]);
    });
}

#[test]
fn changing_a_descendant_prevents_removal_or_replacement_of_the_whole_directory() {
    staged(|f, h| {
        for name in ["src/one", "src/two"] {
            fs::create_dir_all(f.root().join(name).join("nested")).unwrap();
            fs::write(f.root().join(name).join("nested/file"), "old").unwrap();
        }
        let program = "rm -rf src/one src/two; mkdir src/two; echo new > src/two/file";
        let r = during(f, h, program, || {
            for name in ["src/one", "src/two"] {
                fs::write(f.root().join(name).join("nested/file"), "edited").unwrap();
            }
        })
        .unwrap();
        check(&r, 0, &["src/one", "src/two"]);
        assert_eq!(f.read("src/one/nested/file"), "edited");
        assert_eq!(f.read("src/two/nested/file"), "edited");
        assert!(!f.root().join("src/two/file").exists());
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
fn only_ignored_directories_give_precedence_to_the_program() {
    staged(|f, h| {
        fs::write(f.root().join(".gitignore"), "/target/\n.env\n").unwrap();
        fs::create_dir(f.root().join("target/sub")).unwrap();
        let r = during(f, h, "printf build > target/sub/result; printf test > src/.env", || {
            for name in ["target/sub/result", "src/.env"] {
                fs::write(f.root().join(name), "mine").unwrap();
            }
        })
        .unwrap();
        assert_eq!(f.read("target/sub/result"), "build");
        assert_eq!(f.read("src/.env"), "mine");
        check(&r, 1, &["src/.env"]);
        assert!(!r["sandbox_hint"].as_str().unwrap().contains("target/"));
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
        check(&r, 1, &["src/sub/file"]);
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
fn a_later_commit_failure_rolls_back_the_batch_without_touching_a_skipped_file() {
    if rustix::process::geteuid().is_root() {
        return eprintln!("SKIPPED: root ignores directory permissions");
    }
    staged(|f, h| {
        let blocked = f.root().join("src/z");
        let edited = f.root().join("src/b");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("end"), "original").unwrap();
        let mut before = None;
        let script =
            "echo update > src/a.txt; echo program > src/b; echo update > src/z/end; chmod 555 src/z";
        let error = during(f, h, script, || {
            fs::write(&edited, "user").unwrap();
            before = Some(fs::metadata(&edited).unwrap());
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o555)).unwrap();
            thread::sleep(Duration::from_millis(20)); // let ctime advance before the commit
        })
        .unwrap_err();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(error.name, "Error", "{error:?}");
        assert_eq!(f.read("src/a.txt"), "source\n");
        assert_eq!(f.read("src/z/end"), "original");
        assert_eq!(f.read("src/b"), "user");
        let stamp = |m: fs::Metadata| (m.ctime(), m.ctime_nsec());
        assert_eq!(stamp(fs::metadata(edited).unwrap()), stamp(before.unwrap()));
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
        check(&r, 0, &["src/a.txt"]);
    });
}

#[test]
fn a_server_reports_the_conflict_since_start_even_after_an_earlier_exchange() {
    staged(|f, h| {
        let cmd = "echo ready; read -r line; echo server > src/a.txt; echo ok > src/other; echo done";
        let program = ServiceProgram {
            name: "sh".into(),
            args: vec!["-c".into(), cmd.into()],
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
        fs::write(f.root().join("src/a.txt"), "mine").unwrap();
        server.send(b"write", until, &ctx).unwrap();
        assert_eq!(server.receive(until, &ctx).unwrap(), b"done");
        let error = server.settle(&ctx).err().expect("the server silently lost an edit");
        assert!(error.message.contains("src/a.txt"), "{error:?}");
        assert_eq!(f.read("src/a.txt"), "mine");
        assert_eq!(f.read("src/other"), "ok\n");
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
