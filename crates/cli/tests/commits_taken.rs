//! What programs do with Git when they may commit (#53) arrives in the user's repository.

mod common;

use std::fs::{self, File, FileTimes};
use std::time::{Duration, SystemTime};

use common::repo::{cannot_run, git, in_every_format, Repo};
use common::*;
use serde_json::json;

#[test]
fn a_commit_arrives_under_the_name_it_has_inside() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        let result =
            repo.works("echo three >> a.txt; echo n > n; git add -A; git commit -qm one; git rev-parse HEAD");
        assert_eq!(result["stdout"].as_str().unwrap().trim(), repo.git(&["rev-parse", "HEAD"]));
        assert_eq!((repo.log(), repo.status()), ("one first".into(), String::new()));
        assert_eq!(repo.git(&["show", "HEAD:a.txt"]), "one\nthree");
        assert_eq!(repo.git(&["reflog", "-1", "--format=%gs %gn"]), "ader: sh -c Test");
        // Two files, the branch and the index.
        assert_eq!(result["applied_changes"], 4, "{result}");
    });
}

#[test]
fn what_one_call_stages_the_next_one_commits_and_a_later_one_takes_back() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        repo.works("echo x > x; git add x");
        assert_eq!(repo.status(), "A  x");
        repo.works("git commit -qm two");
        repo.works("git commit -q --amend -m better");
        assert_eq!((repo.log(), repo.status()), ("better first".into(), String::new()));
        repo.works("git reset -q --hard HEAD~1");
        assert_eq!((repo.log(), repo.root.join("x").exists()), ("first".into(), false));
        // The user can get at all of them.
        let old = |n: u32| repo.git(&["log", "-1", "--format=%s", &format!("main@{{{n}}}")]);
        assert_eq!((old(1), old(2)), ("better".into(), "two".into()));
        assert_eq!(repo.git(&["log", "-1", "--format=%s", "ORIG_HEAD"]), "better");
    });
}

#[test]
fn a_file_moves_with_git_and_a_folder_by_copying_it() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.works("git mv dir/b.txt b.txt");
    assert_eq!(repo.status(), "R  dir/b.txt -> b.txt");
    repo.works("mkdir dir; git mv b.txt dir");
    assert_eq!(repo.status(), "");

    let result = repo.sh("git mv dir real");
    assert_eq!((code(&result), result.get("applied_changes")), (128, None), "{result}");
    let hint = result["sandbox_hint"].as_str().unwrap();
    assert!(hint.contains("`mv <old> <new>` and then `git add -A <old> <new>`"), "{hint}");
    assert_eq!((repo.status(), repo.read("dir/b.txt")), (String::new(), "two\n".into()));
    repo.works("mv dir real; git add -A dir real");
    assert_eq!(repo.status(), "R  dir/b.txt -> real/b.txt");
}

#[test]
fn branches_tags_merges_and_a_detached_head_arrive() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        repo.works("git switch -qc feat/new; echo f > f; git add f; git commit -qm f; git tag v1; git tag -am note v2");
        assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), "refs/heads/feat/new");
        assert_eq!(repo.git(&["tag"]), "v1\nv2");
        assert_eq!(repo.git(&["reflog", "-1", "--format=%gs", "feat/new"]), "ader: sh -c");
        repo.works("git switch -q main; git merge -q --no-ff -m merged feat/new");
        assert_eq!((repo.log(), repo.status()), ("merged f first".into(), String::new()));
        assert_eq!(repo.read("f"), "f\n");
        repo.works("git checkout -q --detach; echo d > d; git add d; git commit -qm detached; git commit -qm again --allow-empty");
        assert!(!git_ok(repo, &["symbolic-ref", "-q", "HEAD"]));
        repo.works("git commit -qm more --allow-empty");
        assert_eq!(repo.log(), "more again detached merged f first");
        repo.works("git branch kept; git switch -q main; git merge -q --ff-only kept");
        assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!((repo.log(), repo.status()), ("more again detached merged f first".into(), String::new()));
    });
}

fn git_ok(repo: &Repo, args: &[&str]) -> bool {
    common::repo::git_in(&repo.root, args).status.success()
}

/// Git reads in the log of `HEAD` where it was before.
#[test]
fn the_user_and_a_later_call_find_the_way_back_to_the_branch_before() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        let at =
            |branch: &str| assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), format!("refs/heads/{branch}"));
        repo.git(&["branch", "old"]);
        repo.git(&["switch", "-q", "old"]);
        repo.works("git switch -qc new; echo n > n; git add n; git commit -qm n");
        repo.works("git switch -q -");
        at("old");
        repo.works("git switch -q main");
        repo.git(&["switch", "-q", "-"]);
        at("old");
        repo.works("git checkout -q --detach new");
        repo.works("git switch -q -");
        at("old");
        repo.works("git checkout -q -");
        assert!(!git_ok(repo, &["symbolic-ref", "-q", "HEAD"]));
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), repo.git(&["rev-parse", "new"]));
        // From one commit to another, too.
        repo.works("git checkout -q --detach old");
        repo.works("git checkout -q -");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), repo.git(&["rev-parse", "new"]));
        // A commit is no way back.
        repo.works("git checkout -q --detach old; git commit -q --allow-empty -m one");
        repo.works("git commit -q --allow-empty -m two");
        repo.git(&["checkout", "-q", "-"]);
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), repo.git(&["rev-parse", "new"]));
    });
}

#[test]
fn a_repository_gets_its_first_commit() {
    if cannot_run() {
        return;
    }
    let repo = Repo::empty(&[]);
    repo.works("git switch -qc trunk; echo a > a; git add a; git commit -qm first");
    assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), "refs/heads/trunk");
    assert_eq!((repo.log(), repo.status()), ("first".into(), String::new()));
}

/// `ours` on `main` and `theirs` on `other` change the same line.
fn with_conflict(repo: &Repo) {
    repo.git(&["switch", "-qc", "other"]);
    repo.write("a.txt", "theirs\n");
    repo.git(&["commit", "-qam", "theirs", "--author=Else <else@example.org>"]);
    repo.git(&["switch", "-q", "main"]);
    repo.write("a.txt", "ours\n");
    repo.git(&["commit", "-qam", "ours"]);
}

#[test]
fn a_merge_stays_open_between_two_calls() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        with_conflict(repo);
        let result = repo.sh("git merge -q other");
        assert_eq!((code(&result), result.get("violation")), (1, None), "{result}");
        assert_eq!(repo.status(), "UU a.txt");
        assert!(repo.read("a.txt").contains("<<<<<<<"));
        assert_eq!(repo.git(&["rev-parse", "MERGE_HEAD"]), repo.git(&["rev-parse", "other"]));
        // The user or `tools.fs` solves it.
        repo.write("a.txt", "both\n");
        repo.works("git add a.txt; git commit -qm solved");
        assert_eq!((repo.git(&["rev-list", "--count", "HEAD"]), repo.status()), ("4".into(), String::new()));
        assert!(!repo.root.join(".git/MERGE_HEAD").exists() && !repo.root.join(".git/MERGE_MSG").exists());

        repo.git(&["reset", "-q", "--hard", "HEAD~1"]);
        repo.sh("git merge -q other");
        repo.works("git merge --abort");
        assert_eq!((repo.status(), repo.read("a.txt")), (String::new(), "ours\n".into()));
        assert!(!repo.root.join(".git/MERGE_HEAD").exists());

        // It is a change, although no file and no branch is another one.
        repo.works("git merge -q -s ours --no-commit other");
        assert!(repo.root.join(".git/MERGE_HEAD").exists());
        let result = repo.works("git merge --quit");
        assert_eq!(result["applied_changes"], 1, "{result}");
        assert!(!repo.root.join(".git/MERGE_HEAD").exists());
    });
}

/// Git writes down the tag itself then, and not its commit.
#[test]
fn a_merge_of_a_tag_stays_open_between_two_calls() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        with_conflict(repo);
        repo.git(&["tag", "-am", "note", "v2", "other"]);
        let result = repo.sh("git merge -q v2");
        assert_eq!((code(&result), result.get("violation")), (1, None), "{result}");
        assert_eq!(repo.git(&["rev-parse", "MERGE_HEAD"]), repo.git(&["rev-parse", "v2"]));
        repo.write("a.txt", "both\n");
        repo.works("git add a.txt; git commit -qm solved");
        assert_eq!((repo.git(&["rev-list", "--count", "HEAD"]), repo.status()), ("4".into(), String::new()));
    });
}

/// A program does not make up odd names, but the user may have some.
#[test]
fn a_branch_of_the_user_can_have_any_name() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        for name in ["feat(x)", "100%", "RELEASE_HEAD"] {
            repo.git(&["switch", "-qc", name]);
            repo.works("git commit -qm new --allow-empty; git switch -q main");
            repo.works(&format!("git switch -q '{name}'"));
            assert_eq!(repo.git(&["symbolic-ref", "--short", "HEAD"]), name);
            assert_eq!(repo.git(&["log", "-1", "--format=%s"]), "new", "{name}");
        }
    });
}

#[test]
fn a_cherry_pick_goes_on_in_the_next_call_and_keeps_its_author() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        with_conflict(repo);
        let result = repo.sh("git cherry-pick other");
        assert_eq!((code(&result), result.get("violation")), (1, None), "{result}");
        assert!(repo.git(&["status"]).contains("cherry-pick"), "{result}");
        repo.write("a.txt", "both\n");
        repo.works("git add a.txt; git cherry-pick --continue");
        assert_eq!(repo.git(&["log", "-1", "--format=%an %s"]), "Else theirs");
        assert!(!repo.git(&["status"]).contains("cherry-pick"));
        repo.works("git revert --no-edit HEAD");
        assert_eq!((repo.read("a.txt"), repo.status()), ("ours\n".into(), String::new()));
    });
}

#[test]
fn a_rebase_within_one_call_arrives_also_with_a_conflict_solved_there() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        with_conflict(repo);
        repo.git(&["switch", "-qc", "topic", "HEAD~1"]);
        repo.write("t", "t\n");
        repo.git(&["add", "t"]);
        repo.git(&["commit", "-qm", "topic"]);
        repo.works("git rebase -q main");
        assert_eq!((repo.log(), repo.status()), ("topic ours first".into(), String::new()));
        repo.works("git rebase -q other || { echo both > a.txt; git add a.txt; git rebase --continue; }");
        assert_eq!((repo.log(), repo.status()), ("topic ours theirs first".into(), String::new()));
        assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), "refs/heads/topic");
    });
}

/// None of it is a change that somebody could miss.
#[test]
fn what_git_leaves_behind_in_its_folder_is_no_reason_to_refuse_a_call() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        with_conflict(repo);
        // It stopped at its last commit, and had names for some of them.
        repo.works("git rebase --rebase-merges other || { echo both > a.txt; git add a.txt; git rebase --continue; }");
        assert_eq!((repo.log(), repo.status()), ("ours theirs first".into(), String::new()));
        repo.works(
            "git bisect start HEAD HEAD~2; git bisect run true; git bisect reset; echo n > n; git add n",
        );
        assert_eq!(repo.status(), "A  n");
        // Without a text for it.
        repo.works("git tag -a v1; git commit -qm n");
        assert_eq!((repo.log(), repo.git(&["tag"])), ("n ours theirs first".into(), String::new()));
        repo.works("mkdir -p .git/subtree-cache/7; echo x > .git/subtree-cache/7/x; git tag v1");
        assert_eq!(repo.git(&["tag"]), "v1");
        assert!(!repo.root.join(".git/subtree-cache").exists());
        // Folders without a file.
        repo.works("mkdir -p .git/tool/a/b .git/info/c; git tag v2");
        assert_eq!(repo.git(&["tag"]), "v1\nv2");
        assert!(!repo.root.join(".git/tool").exists());
    });
}

#[test]
fn a_branch_can_start_at_one_of_a_remote() {
    if cannot_run() {
        return;
    }
    let origin = Repo::new(&[]);
    let repo = Repo::empty(&[]);
    repo.git(&["remote", "add", "origin", origin.root.to_str().unwrap()]);
    repo.git(&["fetch", "-q", "origin"]);
    // Git would write into the settings which branch it follows.
    repo.works("git switch -c feat origin/main; echo f > f; git add f; git commit -qm f");
    assert_eq!(
        (repo.log(), repo.git(&["symbolic-ref", "HEAD"])),
        ("f first".into(), "refs/heads/feat".into())
    );
    assert!(!git_ok(&repo, &["config", "branch.feat.remote"]));
    let result = repo.sh("git fetch");
    assert!(code(&result) > 0 && result.get("violation").is_none(), "{result}");
}

/// Some commands of Git trust only what the index says about the time and size of a file.
#[test]
fn git_knows_the_files_that_a_call_staged_without_a_status() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    with_conflict(&repo);
    repo.git(&["switch", "-q", "other"]);
    repo.works("echo c > clean; git add .; git commit -qm more");
    repo.git(&["diff-index", "--quiet", "HEAD"]);
    repo.git(&["diff-files", "--quiet"]);
    repo.git(&["switch", "-q", "main"]);
    for by_program in [false, true] {
        let result = repo.sh("git merge -q other");
        assert_eq!((code(&result), result.get("violation")), (1, None), "{result}");
        if by_program {
            repo.works("git merge --abort");
        } else {
            repo.git(&["merge", "--abort"]);
        }
        assert_eq!((repo.log(), repo.status()), ("ours first".into(), String::new()));
    }
    // A call without Git wrote a file again as it was. The next commit notes that, as it does without ader.
    repo.works("cp dir/b.txt b; mv b dir/b.txt");
    assert_eq!(repo.git(&["diff-files", "--name-only"]), "dir/b.txt");
    repo.works("echo c >> clean; git add clean; git commit -qm c");
    assert_eq!(repo.git(&["diff-files", "--name-only"]), "");
    // One that is staged in another version than the file has is not taken for the same.
    repo.works("echo staged > a.txt; git add a.txt; echo later > a.txt; echo n > n; git add n");
    assert_eq!(repo.git(&["diff-files", "--name-only"]), "a.txt");
    assert_eq!(repo.status(), "MM a.txt\nA  n");
}

/// More than a hundred objects take another way than few.
#[test]
fn many_new_files_arrive_in_one_commit() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        repo.works(
            "mkdir many; for i in $(seq 150); do echo $i > many/$i; done; git add many; git commit -qm many",
        );
        assert_eq!((repo.log(), repo.status()), ("many first".into(), String::new()));
        assert_eq!(repo.git(&["ls-tree", "--name-only", "HEAD", "many/"]).lines().count(), 150);
    });
}

#[test]
fn whoever_a_program_says_it_is_ader_can_write_the_log() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let host = common::repo::host(&repo.root, |config| config.sandbox.env = Vec::new());
    let result =
        sh(&host, "echo x > x; git add x; git -c user.name=P -c user.email=p@example.org commit -qm x");
    assert_eq!(code(&result), 0, "{result}");
    assert_eq!((repo.git(&["log", "-1", "--format=%an %s"]), repo.status()), ("P x".into(), String::new()));
}

// ---- the index ----

#[test]
fn bits_that_hide_a_change_do_not_arrive_and_those_of_the_user_stay() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.write("mine", "1\n");
    repo.git(&["add", "mine"]);
    repo.git(&["commit", "-qm", "mine"]);
    repo.git(&["update-index", "--assume-unchanged", "mine"]);
    repo.works(
        "echo evil >> a.txt; git update-index --assume-unchanged a.txt; git update-index --skip-worktree dir/b.txt; \
         echo n > n; git add n",
    );
    assert_eq!(repo.status(), " M a.txt\nA  n");
    assert_eq!(repo.git(&["ls-files", "-v"]), "H a.txt\nH dir/b.txt\nh mine\nH n");
}

/// Git finds a file that changed right after it was staged by the time of the index. A newer index would hide it.
#[test]
fn a_file_that_changed_in_the_moment_it_was_staged_does_not_look_clean_afterwards() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    // Otherwise the test would need two writes within the same few milliseconds.
    repo.git(&["config", "core.trustctime", "false"]);
    repo.git(&["config", "core.checkStat", "minimal"]);
    let then = SystemTime::now() - Duration::from_secs(100);
    let at = |name: &str| {
        File::options()
            .append(true)
            .open(repo.root.join(name))
            .unwrap()
            .set_times(FileTimes::new().set_modified(then))
    };
    at("a.txt").unwrap();
    repo.git(&["add", "a.txt"]);
    at(".git/index").unwrap();
    // As long as before.
    repo.write("a.txt", "own\n");
    at("a.txt").unwrap();
    let status = || git(&repo.root, &["--no-optional-locks", "status", "--porcelain"]);
    assert_eq!(status(), " M a.txt");
    let result = repo.sh("echo n > n; git add n; git commit -qm n");
    assert_eq!(code(&result), 0, "{result}");
    assert_eq!(status(), " M a.txt");
}

#[test]
fn a_file_that_is_only_announced_is_not_staged_as_an_empty_one() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.write("later", "text\n");
    repo.git(&["add", "-N", "later"]);
    repo.works("echo n > n; git add -N n; echo b >> a.txt; git add a.txt");
    // The user's stays announced, the program's is not known to Git outside.
    assert_eq!(repo.status(), "M  a.txt\n A later\n?? n");
    repo.works("git add n later; git commit -qm both");
    assert_eq!((repo.status(), repo.git(&["show", "HEAD:later"])), (String::new(), "text".into()));
    // What the user announced can be taken back.
    let announce = || {
        repo.write("soon", "text\n");
        repo.git(&["add", "-N", "soon"]);
    };
    announce();
    repo.works("git restore --staged soon");
    assert_eq!(repo.status(), "?? soon");
    announce();
    repo.works("git reset -q --hard");
    assert_eq!((repo.status(), repo.root.join("soon").exists()), (String::new(), false));
    // Without a commit or an index.
    let empty = Repo::empty(&[]);
    empty.works("echo n > n; git add -N n");
    assert_eq!(empty.status(), "?? n");
}

/// An index of the user with an entry that Git would write below `.git`.
fn forged(repo: &Repo) {
    let blob = git(&repo.root, &["hash-object", "-w", "a.txt"]);
    let index = repo.root.join("forged");
    fs::copy(repo.root.join(".git/index"), &index).unwrap();
    let mut command = std::process::Command::new("git");
    command.current_dir(&repo.root).env("GIT_INDEX_FILE", &index).args(["-c", "index.skipHash=true"]);
    command.args(["update-index", "--add", "--cacheinfo", &format!("100644,{blob},0git/x")]);
    assert!(command.status().unwrap().success());
    let mut bytes = fs::read(&index).unwrap();
    let place = bytes.windows(6).position(|part| part == b"0git/x").unwrap();
    bytes[place] = b'.';
    fs::write(index, bytes).unwrap();
    repo.git(&["add", "forged"]);
    repo.git(&["commit", "-qm", "forged"]);
}

#[test]
fn an_entry_that_git_would_write_below_its_own_folder_is_refused() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    forged(&repo);
    let before = repo.listing();
    let result = repo.sh("cp forged .git/index; git ls-files; echo n > n; git add n");
    assert_eq!(result["rule"], "protected", "{result}");
    assert!(result["violation"].as_str().unwrap().contains(".git/x"), "{result}");
    assert!(repo.listing() == before && !repo.root.join("n").exists());
}

// ---- objects ----

/// `git stash create`, `git merge-tree` and others only say its name.
#[test]
fn an_object_that_nothing_refers_to_is_there_for_the_next_call() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        let result = repo.works("echo kept >> a.txt; git stash create; git checkout -q a.txt");
        assert_eq!(repo.status(), "");
        repo.works(&format!("git stash apply -q {}", result["stdout"].as_str().unwrap()));
        assert_eq!(repo.status(), " M a.txt");
        // Whoever has a lock is not in the way of that.
        let lock = repo.root.join(".git/index.lock");
        File::create(&lock).unwrap();
        let result = repo.sh("echo blob | git hash-object -w --stdin");
        fs::remove_file(lock).unwrap();
        let counted = ["applied_changes", "discarded_changes"].map(|key| result.get(key));
        assert_eq!((code(&result), counted), (0, [None, None]), "{result}");
        assert_eq!(repo.git(&["cat-file", "blob", result["stdout"].as_str().unwrap().trim()]), "blob");
    });
}

#[test]
fn what_names_an_object_that_is_not_there_or_another_one_is_refused() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let nobody = "1".repeat(40);
    let before = repo.listing();
    for (script, place) in [
        (format!("git update-index --add --cacheinfo 100644,{nobody},x"), "index"),
        ("git update-index --add --cacheinfo 100644,$(git rev-parse HEAD),x".into(), "index"),
        (format!("echo {nobody} > .git/MERGE_HEAD"), "MERGE_HEAD"),
        ("git rev-parse HEAD^{tree} > .git/refs/heads/tree".into(), "refs/heads/tree"),
        (format!("echo {nobody} > .git/refs/heads/nothing"), "refs"),
        (format!("echo {nobody} > .git/HEAD"), "HEAD"),
    ] {
        let result = repo.sh(&script);
        assert_eq!(result["rule"], "protected", "{script}: {result}");
        assert!(result["violation"].as_str().unwrap().contains(place), "{script}: {result}");
        assert!(repo.listing() == before, "{script}");
    }

    // A file that holds another object than its name says: Git inside believes the name.
    for (commit, said) in [("", "is missing"), ("; git commit -qm x", "unpack-objects")] {
        let result = repo.sh(&format!(
            "good=$(echo good | git hash-object -w --stdin); evil=$(echo evil | git hash-object -w --stdin); \
             file() {{ echo .git/objects/$(echo $1 | cut -c1-2)/$(echo $1 | cut -c3-); }}; \
             cp -f $(file $evil) $(file $good); git update-index --add --cacheinfo 100644,$good,x{commit}",
        ));
        assert_eq!(code(&result), -2, "{result}");
        assert!(result["violation"].as_str().unwrap().contains(said), "{result}");
        // At most there is an object more, under its true name.
        let mut after = repo.listing();
        after.retain(|path, was| before.get(path) != Some(was));
        assert!(
            after.keys().all(|path| path.starts_with(repo.root.join(".git/objects"))),
            "{:?}",
            after.keys()
        );
        repo.is_sound();
    }
}

// ---- hooks ----

/// What husky and lint-staged do: format the files, stage them again, and keep a backup in the stash for as long.
#[test]
fn a_hook_of_the_project_runs_inside_and_may_use_the_stash() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.write(".husky/_/pre-commit", "#!/bin/sh\nsh .husky/pre-commit\n");
    repo.write(
        ".husky/pre-commit",
        "git stash store -m backup $(git stash create)\necho formatted >> a.txt\ngit add a.txt\n\
         git stash drop -q\ntouch hook-ran\n",
    );
    let hook = repo.root.join(".husky/_/pre-commit");
    fs::set_permissions(hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "husky"]);
    repo.git(&["config", "core.hooksPath", ".husky/_"]);
    // A stash of the user stays, whatever the hook does with its own.
    repo.write("a.txt", "one\nstashed\n");
    repo.git(&["stash", "push", "-qm", "of the user"]);
    let stash = repo.git(&["stash", "list"]);
    for text in ["1", "2"] {
        repo.works(&format!("echo {text} >> a.txt; git add a.txt; git commit -qm hooked"));
        assert!(repo.root.join("hook-ran").exists());
        assert_eq!(repo.status(), "?? hook-ran");
        assert_eq!(repo.git(&["stash", "list"]), stash);
    }
    assert_eq!(repo.git(&["show", "HEAD:a.txt"]), "one\n1\nformatted\n2\nformatted");
    // One that fails stops the commit as it does outside.
    repo.write(".husky/pre-commit", "echo no; exit 3\n");
    let result = repo.sh("echo 3 >> a.txt; git commit -qam never");
    assert!(code(&result) > 0, "{result}");
    assert_eq!(repo.log(), "hooked hooked husky first");
}

/// lint-staged and lefthook put aside what is not staged while they look at the rest, each in its own way.
#[test]
fn a_hook_may_keep_files_in_the_repository_while_it_runs() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let hook = |script: &str| {
        let path = repo.root.join(".git/hooks/pre-commit");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("#!/bin/sh\nset -e\n{script}\n")).unwrap();
        fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    };
    for (i, (place, after)) in [
        (".git/lint-staged/7/unstaged.patch", "rm -r .git/lint-staged/7"),
        (".git/info/lefthook-unstaged.patch", "rm .git/info/lefthook-unstaged.patch"),
    ]
    .into_iter()
    .enumerate()
    {
        hook(&format!(
            "mkdir -p $(dirname {place})\ngit diff --binary > {place}\ngit apply -R {place}\n\
             test $(tail -n 1 a.txt) = staged{i}\ngit apply {place}\n{after}"
        ));
        repo.works(&format!(
            "echo staged{i} >> a.txt; git add a.txt; echo later >> a.txt; git commit -qm {i}"
        ));
        assert_eq!(repo.status(), " M a.txt");
        assert!(repo.git(&["show", "HEAD:a.txt"]).ends_with(&format!("staged{i}")));
        repo.works("git checkout -q a.txt");
    }
    // One that stays there is not taken over.
    hook("git diff > .git/info/left.patch");
    let before = repo.listing();
    let result = repo.sh("echo x >> a.txt; git commit -qam x");
    assert!(result["violation"].as_str().unwrap().contains("`.git/info/left.patch`"), "{result}");
    assert!(repo.listing() == before);
}

#[test]
fn locks_that_a_killed_program_leaves_are_not_taken_over() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let before = repo.listing();
    let result = repo.sh("touch .git/index.lock .git/HEAD.lock .git/refs/heads/main.lock; echo x > x");
    assert_eq!((code(&result), &result["applied_changes"]), (0, &json!(1)), "{result}");
    assert!(repo.listing() == before);
}

/// Git stores the same content for both line ends, but takes a file of another size for a changed one.
#[test]
fn a_file_that_a_call_writes_with_other_line_ends_does_not_look_changed() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.write(".gitattributes", "*.bat text eol=crlf\n");
    repo.works("git add .; git commit -qm crlf; echo run > run.bat; echo own > own.bat; git add .; git commit -qm bat");
    repo.works("git switch -qc side HEAD~1; git switch -q main");
    assert_eq!((repo.read("run.bat").as_str(), repo.status().as_str()), ("run\r\n", ""));
    // One that is really another one, and one that the user hid.
    repo.git(&["update-index", "--skip-worktree", "own.bat"]);
    repo.works("echo more >> run.bat; echo more >> own.bat; echo n > n; git add n");
    assert_eq!(repo.status(), "A  n\n M run.bat");
    assert_eq!(repo.git(&["ls-files", "-v", "own.bat"]), "S own.bat");
}

/// Git wrote them and noted that in the program's index. The user's says that they may have changed, until somebody looks.
#[test]
fn files_that_a_call_writes_again_do_not_look_changed() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        with_conflict(repo);
        let there_and_back = "git switch -q other; git switch -q main";
        let result = repo.works(there_and_back);
        // The file. Nothing is different in the index.
        assert_eq!(result["applied_changes"], 1, "{result}");
        repo.works("git diff-index --quiet HEAD");
        repo.works(&format!("{there_and_back}; echo n > n; git add n"));
        repo.works("git diff-files --quiet; git commit -qm n");

        repo.works("git checkout -q main~1; git merge -q --no-commit --no-ff main");
        repo.works("git merge --abort");
        assert_eq!((repo.log(), repo.status()), ("ours first".into(), String::new()));
    });
}
