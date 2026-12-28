//! Somebody else works in the repository while a program commits (#53): their work stays, and a call is taken over as a
//! whole or not at all.

mod common;

use std::fs;
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ader_engine::{CallContext, Host};
use common::repo::{cannot_run, git_in, in_every_format, Repo};
use common::*;
use serde_json::{json, Value};

/// Nothing was taken over, and the hint names `place`.
fn conflict(result: &Value, place: &str) {
    assert_eq!((code(result), result.get("applied_changes")), (0, None), "{result}");
    assert!(result["discarded_changes"].as_u64().unwrap() > 0, "{result}");
    let hint = result["sandbox_hint"].as_str().unwrap();
    assert!(hint.contains("Somebody else") && hint.contains(place), "{hint}");
}

const COMMIT: &str = "echo i > i; git add i; git commit -qm inside";

#[test]
fn a_commit_of_the_user_stays_and_the_one_of_the_program_does_not_come() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        let mut after = Default::default();
        let result = repo.during(COMMIT, || {
            repo.write("u", "u\n");
            repo.git(&["add", "u"]);
            repo.git(&["commit", "-qm", "user"]);
            after = repo.listing();
        });
        conflict(&result, ".git/");
        assert_eq!((repo.log(), repo.status()), ("user first".into(), String::new()));
        assert!(!repo.root.join("i").exists());
        after.remove(&repo.root.join(".git/info/exclude"));
        let mut now = repo.listing();
        now.remove(&repo.root.join(".git/info/exclude"));
        assert!(now == after);
        repo.works(COMMIT);
        assert_eq!(repo.log(), "inside user first");
    });
}

#[test]
fn what_the_user_stages_meanwhile_stays() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let result = repo.during("echo i > i; git add i", || {
        repo.write("u", "u\n");
        repo.git(&["add", "u"]);
    });
    conflict(&result, ".git/index");
    assert_eq!(repo.status(), "A  u");
}

/// Editors ask for the status all the time, and Git writes the index again then.
#[test]
fn a_status_and_another_branch_are_no_conflict() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.git(&["branch", "theirs"]);
    let index = || fs::read(repo.root.join(".git/index")).unwrap();
    let result = repo.during(COMMIT, || {
        let before = index();
        fs::File::open(repo.root.join("a.txt")).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        repo.git(&["status"]);
        assert!(index() != before);
        let moved = repo.git(&["commit-tree", "-m", "moved", "HEAD^{tree}"]);
        repo.git(&["branch", "-f", "theirs", &moved]);
        repo.git(&["tag", "during"]);
    });
    assert_eq!((code(&result), result.get("discarded_changes")), (0, None), "{result}");
    assert_eq!((repo.log(), repo.status()), ("inside first".into(), String::new()));
    assert_eq!(repo.git(&["log", "-1", "--format=%s", "theirs"]), "moved");
    assert_eq!(repo.git(&["tag"]), "during");
}

/// The program did not see what is on the branch now, and the user would stand on another one without it.
#[test]
fn a_branch_that_moves_while_a_program_leaves_it_or_goes_to_it_is_a_conflict() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        repo.git(&["branch", "theirs"]);
        // Staged before, so that the commit changes no entry of the index.
        repo.write("u", "u\n");
        repo.git(&["add", "u"]);
        let result = repo.during("git switch -qc new", || {
            repo.git(&["commit", "-qm", "user"]);
        });
        conflict(&result, ".git/");
        assert_eq!((repo.log(), repo.status()), ("user first".into(), String::new()));
        assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(repo.git(&["branch", "--list", "new"]), "");

        let result = repo.during("git switch -q theirs", || {
            repo.git(&["branch", "-qf", "theirs", "main"]);
        });
        conflict(&result, ".git/");
        assert_eq!(
            (repo.git(&["symbolic-ref", "HEAD"]), repo.status()),
            ("refs/heads/main".into(), String::new())
        );
        repo.works("git switch -q theirs");
        assert_eq!((repo.log(), repo.status()), ("user first".into(), String::new()));
    });
}

/// `HEAD` would lead to nothing then, and all files would look new.
#[test]
fn a_branch_that_the_user_removes_while_a_program_goes_to_it_is_a_conflict() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        for name in ["gone", "folder/gone", "packed"] {
            repo.git(&["branch", name]);
            if name == "packed" {
                repo.git(&["pack-refs", "--all"]);
            }
            let result = repo.during(&format!("git switch -q {name}"), || {
                repo.git(&["branch", "-qD", name]);
            });
            conflict(&result, ".git/");
            assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
            assert_eq!((repo.log(), repo.status()), ("first".into(), String::new()));
        }
        // One without a commit is no other one.
        repo.works("git switch -q --orphan fresh");
        assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), "refs/heads/fresh");
    });
}

/// Goes from `main` to `side` with the Git command `how`. The user runs `git` when the files are in place and all locks are
/// taken: Git has to look at the content of the new file then, and waits for the user here.
fn late(repo: &Repo, how: &[&str], git: &[&str]) -> (Value, Output) {
    repo.git(&["switch", "-qc", "side"]);
    repo.write("a.txt", "side\n");
    repo.write(".gitattributes", "a.txt filter=slow\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "side"]);
    repo.git(&[how, &["main"]].concat());
    repo.git(&["config", "filter.slow.clean", "until test -e .git/done; do sleep 0.02; done; cat"]);
    let (host, script) = (repo.host(), format!("git -c filter.slow.clean=cat {} side", how.join(" ")));
    thread::scope(|scope| {
        let run = scope.spawn(|| sh(&host, &script));
        let start = Instant::now();
        // For a moment there is neither the old file nor the new one.
        while !fs::read(repo.root.join("a.txt")).is_ok_and(|text| text == b"side\n") {
            assert!(!run.is_finished() && start.elapsed() < Duration::from_secs(60));
            thread::sleep(Duration::from_millis(2));
        }
        let theirs = git_in(&repo.root, git);
        assert!(!run.is_finished());
        fs::write(repo.root.join(".git/done"), "").unwrap();
        (run.join().unwrap(), theirs)
    })
}

/// From the moment ader looked at it until its last step.
#[test]
fn nobody_can_remove_the_branch_that_a_call_is_about_to_go_to() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let (result, removed) = late(&repo, &["switch", "-q"], &["branch", "-D", "side"]);
    assert!(!removed.status.success(), "{removed:?}");
    assert_eq!((code(&result), result.get("discarded_changes")), (0, None), "{result}");
    assert_eq!((repo.log(), repo.status()), ("side first".into(), String::new()));
}

/// Git does not lock the index for that, which is all that ader holds here.
#[test]
fn a_head_without_a_branch_that_moves_at_the_last_moment_is_a_conflict() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        repo.git(&["checkout", "-q", "--detach"]);
        repo.git(&["commit", "-q", "--allow-empty", "-m", "user"]);
        repo.git(&["branch", "theirs"]);
        repo.git(&["switch", "-q", "main"]);
        let (result, moved) = late(repo, &["checkout", "-q", "--detach"], &["reset", "--soft", "theirs"]);
        assert!(moved.status.success(), "{moved:?}");
        conflict(&result, ".git/");
        assert_eq!((repo.log(), repo.status()), ("user first".into(), String::new()));
        assert_eq!(repo.read("a.txt"), "one\n");
    });
}

/// What a program stages or takes back is meant for the commit it saw. The next commit would undo the user's.
#[test]
fn a_commit_of_what_was_staged_before_is_a_conflict_with_a_program_that_stages() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        repo.write("a.txt", "mine\n");
        repo.git(&["add", "a.txt"]);
        let result = repo.during("git restore --staged a.txt", || {
            repo.git(&["commit", "-qm", "user"]);
        });
        conflict(&result, ".git/");
        assert_eq!((repo.log(), repo.status()), ("user first".into(), String::new()));
    });
}

#[test]
fn a_merge_that_the_user_ends_meanwhile_stays_ended() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.git(&["switch", "-qc", "other"]);
    repo.git(&["commit", "-qm", "other", "--allow-empty"]);
    repo.git(&["switch", "-q", "main"]);
    // It changes no file, so the index is the same without it.
    repo.git(&["merge", "-q", "--no-ff", "--no-commit", "other"]);
    let result = repo.during("git commit -qm merged", || {
        repo.git(&["merge", "--quit"]);
    });
    conflict(&result, ".git/MERGE_HEAD");
    assert_eq!((repo.log(), repo.status()), ("first".into(), String::new()));
}

#[test]
fn a_packed_branch_that_moves_meanwhile_stays_where_the_user_put_it() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.git(&["pack-refs", "--all"]);
    let result = repo.during(COMMIT, || {
        // Nothing but the reference changes.
        let moved = repo.git(&["commit-tree", "-p", "main", "-m", "user", "main^{tree}"]);
        repo.git(&["update-ref", "refs/heads/main", &moved]);
    });
    conflict(&result, ".git/refs/heads/main");
    assert_eq!(repo.log(), "user first");
}

/// Another Git process of the user that is not done yet.
#[test]
fn a_lock_of_somebody_else_stops_the_call_and_stays() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    for name in ["index.lock", "refs/heads/main.lock", "HEAD.lock"] {
        let lock = repo.root.join(".git").join(name);
        let before = repo.listing();
        let result = repo.during(COMMIT, || fs::write(&lock, "").unwrap());
        conflict(&result, ".lock");
        fs::remove_file(&lock).unwrap();
        let mut after = repo.listing();
        // The commit itself is there, but nothing leads to it.
        after.retain(|path, _| before.contains_key(path));
        assert!(after == before && !repo.root.join("i").exists(), "{name}");
        assert_eq!((repo.log(), repo.status()), ("first".into(), String::new()));
    }
    // One that is gone in a moment does no harm.
    let lock = repo.root.join(".git/index.lock");
    thread::scope(|scope| {
        let result = repo.during(COMMIT, || {
            fs::write(&lock, "").unwrap();
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(300));
                fs::remove_file(&lock).unwrap();
            });
        });
        assert_eq!((code(&result), result.get("discarded_changes")), (0, None), "{result}");
    });
    assert_eq!(repo.log(), "inside first");
}

/// The files of the project come after the locks. If one of them cannot be put in place, the repository did not change.
#[test]
fn a_conflict_in_the_project_leaves_the_repository_alone() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        let result =
            repo.during("echo program > a.txt; git commit -qam inside", || repo.write("a.txt", "user\n"));
        conflict(&result, "a.txt");
        assert_eq!((repo.log(), repo.read("a.txt")), ("first".into(), "user\n".into()));
        repo.is_sound();
    });
}

/// Each step after the branches moved can fail: `HEAD`, the files of the merge, and the index as the last one.
#[test]
fn a_failure_after_the_branches_moved_takes_everything_back() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        repo.git(&["switch", "-qc", "other"]);
        repo.write("other", "o\n");
        repo.git(&["add", "other"]);
        repo.git(&["commit", "-qm", "other"]);
        repo.git(&["switch", "-q", "main"]);
        let git = repo.root.join(".git");
        // References are files only in one of the formats.
        let all = || {
            let state = ["MERGE_HEAD", "MERGE_MODE", "MERGE_MSG"].map(|name| git.join(name).exists());
            (
                repo.git(&["for-each-ref"]),
                repo.git(&["symbolic-ref", "HEAD"]),
                repo.git(&["ls-files", "-s"]),
                state,
            )
        };
        let before = (all(), fs::read(git.join("index")).unwrap());
        let script =
            "git switch -qc new; echo i > i; git add i; git commit -qm inside; git tag v1; git branch more; \
                      git merge -q --no-ff --no-commit other";
        for lock in ["HEAD.lock", "MERGE_MSG.lock", "index.lock"] {
            let (path, done) = (git.join(lock), AtomicBool::new(false));
            let result = thread::scope(|scope| {
                let result = repo.during(script, || match lock {
                    // The user takes it for a leftover and removes it while the call goes on.
                    "index.lock" => drop(scope.spawn(|| {
                        while !done.load(Ordering::SeqCst) && fs::remove_file(&path).is_err() {
                            thread::yield_now();
                        }
                    })),
                    // In the other format this one is not used.
                    _ => fs::write(&path, "").unwrap(),
                });
                done.store(true, Ordering::SeqCst);
                result
            });
            let _ = fs::remove_file(&path);
            if lock == "HEAD.lock" && result.get("violation").is_none() {
                assert!(git.join("reftable").exists(), "{result}");
                repo.git(&["merge", "--abort"]);
                repo.git(&["switch", "-q", "main"]);
                repo.git(&["branch", "-qD", "new", "more"]);
                repo.git(&["tag", "-d", "v1"]);
                continue;
            }
            assert!(
                result["violation"].as_str().unwrap().contains("nothing was changed"),
                "{lock}: {result}"
            );
            assert_eq!(all(), before.0, "{lock}");
            assert_eq!(repo.status(), "", "{lock}");
            assert!(!repo.root.join("i").exists() && !repo.root.join("other").exists());
            repo.is_sound();
        }
    });
}

/// `git reset --soft` of the user is on its way to the commit that the program checks out, too, and ends when the branches
/// of the program are there already.
#[test]
fn what_the_user_did_in_the_last_moment_is_not_taken_back() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    for name in ["side", "other"] {
        repo.git(&["switch", "-qc", name, "main"]);
        repo.write(name, "x\n");
        repo.git(&["add", name]);
        repo.git(&["commit", "-qm", name]);
    }
    repo.git(&["checkout", "-q", "--detach", "main"]);
    let git = repo.root.join(".git");
    let (lock, side) = (git.join("HEAD.lock"), repo.git(&["rev-parse", "side"]));
    let done = AtomicBool::new(false);
    let script = "git branch mark; git checkout -q --detach side; git merge -q --no-ff --no-commit other";
    let result = thread::scope(|scope| {
        let result = repo.during(script, || {
            fs::write(&lock, format!("{side}\n")).unwrap();
            scope.spawn(|| {
                while !done.load(Ordering::SeqCst) && !git.join("refs/heads/mark").exists() {
                    thread::yield_now();
                }
                fs::write(git.join("MERGE_MSG"), "of the user\n").unwrap();
                fs::rename(&lock, git.join("HEAD")).unwrap();
            });
        });
        done.store(true, Ordering::SeqCst);
        result
    });
    assert!(result["violation"].as_str().unwrap().contains("nothing was changed"), "{result}");
    assert_eq!(
        (repo.git(&["rev-parse", "HEAD"]), repo.read(".git/MERGE_MSG")),
        (side, "of the user\n".into())
    );
    assert_eq!(repo.git(&["branch", "--list", "mark"]), "");
    assert!(!git.join("MERGE_HEAD").exists() && !repo.root.join("other").exists());
    repo.is_sound();
}

/// Git can end badly after its work, for example when the system runs out of memory. The new branch goes again, and `HEAD`
/// is not to lead to it then.
#[test]
fn a_head_on_a_new_branch_goes_back_when_the_branch_goes() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        let bin = tempfile::TempDir::new().unwrap();
        let git = "real \"$@\" || exit\ncase \"$*\" in *symbolic-ref*refs/heads/new) exit 1;; esac";
        let host = repo.host_with_git(bin.path(), git);
        let result = sh(&host, "git switch -qc new; echo i > i; git add i; git commit -qm inside");
        let said = result["violation"].as_str().unwrap();
        assert!(said.contains("git symbolic-ref") && said.contains("nothing was changed"), "{result}");
        assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!((repo.git(&["branch", "--list", "new"]), repo.status()), (String::new(), String::new()));
        repo.is_sound();
    });
}

/// Whenever the user stops a call, it is taken over as a whole or not at all, and no lock stays.
#[test]
fn a_cancelled_call_leaves_no_lock_and_no_half_of_a_commit() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let host = repo.host();
    let (mut whole, mut none) = (0, 0);
    let run = |after: Duration, name: &str| {
        let cancel = AtomicBool::new(false);
        let script = format!("echo {name} > {name}; git add {name}; git commit -qm {name}");
        let result = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(after);
                cancel.store(true, Ordering::SeqCst);
            });
            let context = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
            host.call("exec", json!({"cmd": "sh", "args": ["-c", script], "timeout_s": 60}), &context)
        });
        result.is_ok()
    };
    for i in 0..24 {
        let (log, name) = (repo.log(), format!("n{i}"));
        // From the start of the program to a while after a call usually ends.
        let ok = run(Duration::from_millis(15 * i), &name);
        let there = repo.log() == format!("{name} {log}");
        assert!(there || repo.log() == log, "{}", repo.log());
        assert_eq!((repo.root.join(&name).exists(), repo.status()), (there, String::new()));
        // A call that was too late to be stopped says that it was taken over.
        assert!(there || !ok, "{name}");
        *(if there { &mut whole } else { &mut none }) += 1;
        repo.is_sound();
    }
    eprintln!("{whole} taken over, {none} not");
    assert!(none > 0);
}

/// The whole program with a model that asks for a commit.
#[test]
fn the_binary_commits_what_the_model_asks_for() {
    if cannot_run() {
        return;
    }
    let repo = Repo::with_identity();
    repo.write("n", "n\n");
    let result = repo.binary("add", "git", &["add", "n"]);
    assert_eq!((code(&result), &result["applied_changes"]), (0, &json!(1)), "{result}");
    let result = repo.binary("commit", "git", &["commit", "-m", "by the model"]);
    assert_eq!((code(&result), &result["applied_changes"]), (0, &json!(1)), "{result}");
    assert_eq!(repo.git(&["log", "-1", "--format=%an %cn %s"]), "Someone Someone by the model");
    assert_eq!(repo.git(&["reflog", "-1", "--format=%gs %gn"]), "ader: git commit Someone");
    assert_eq!(repo.status(), "");
    repo.is_sound();
}

#[test]
fn of_two_commits_at_the_same_time_one_is_taken_over_and_the_other_says_why_not() {
    if cannot_run() {
        return;
    }
    let repo = Repo::with_identity();
    let commit = |name: &str| format!("echo {name} > {name}; git add {name}; git commit -qm {name}");
    let result = repo.during(&commit("one"), || {
        let result = repo.binary("two", "sh", &["-c", &commit("two")]);
        assert_eq!(result["applied_changes"], 3, "{result}");
    });
    conflict(&result, ".git/");
    assert_eq!((repo.log(), repo.status()), ("two first".into(), String::new()));

    // Truly at the same time, whoever is first.
    for round in 0..3 {
        let before: usize = repo.git(&["rev-list", "--count", "HEAD"]).parse().unwrap();
        let names = ["a", "b"].map(|name| format!("{name}{round}"));
        let results: Vec<Value> = thread::scope(|scope| {
            let all = names.each_ref().map(|name| {
                let (repo, script) = (&repo, format!("{}; sleep 0.3", commit(name)));
                scope.spawn(move || repo.binary(name, "sh", &["-c", &script]))
            });
            all.into_iter().map(|run| run.join().unwrap()).collect()
        });
        // On a busy machine one can start while the other one is taken over. Then it meets the lock, as with two `git`
        // commands, and only its file can arrive.
        let is_late =
            |result: &Value| result["stderr"].as_str().is_some_and(|text| text.contains("index.lock"));
        let (mut applied, mut late) = (0, "");
        for (name, result) in names.iter().zip(&results) {
            if is_late(result) {
                late = name;
            } else if result.get("applied_changes").is_some() {
                applied += 1;
            } else {
                conflict(result, ".git/");
            }
        }
        assert!(applied > 0, "{results:?}");
        assert_eq!(repo.git(&["rev-list", "--count", "HEAD"]), (before + applied).to_string(), "{results:?}");
        repo.is_sound();
        if !late.is_empty() {
            repo.git(&["rm", "-qf", "--cached", "--ignore-unmatch", late]);
            repo.git(&["clean", "-fq", late]);
        }
        assert_eq!(repo.status(), "", "{results:?}");
    }
}
