//! Programs that may commit (#53) in a linked worktree and in submodules: each has a repository or a part of one with
//! what belongs to others next to it.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use common::repo::{cannot_run, git, git_command, git_in, in_every_format, listing, Repo};
use common::*;
use serde_json::Value;

/// `repo` with the worktrees `w` and `other` next to it, and the first of them as a project.
fn worktree(repo: &Repo) -> Repo {
    let base = tempfile::TempDir::new().unwrap();
    let at = base.path().canonicalize().unwrap();
    for name in ["w", "other"] {
        repo.git(&["worktree", "add", "-q", at.join(name).to_str().unwrap(), "-b", name]);
    }
    let root = at.join("w");
    Repo { base, root }
}

/// A submodule in `vendor/lib`, checked out as Git does it: without a branch. Together with the repository it is from.
fn with_submodule(repo: &Repo) -> (PathBuf, Repo) {
    let lib = Repo::new(&[]);
    let add = ["-c", "protocol.file.allow=always", "submodule", "--quiet", "add"];
    repo.git(&[&add[..], &[lib.root.to_str().unwrap(), "vendor/lib"]].concat());
    repo.git(&["commit", "-qm", "sub"]);
    (repo.root.join("vendor/lib"), lib)
}

#[test]
fn a_linked_worktree_gets_commits_of_its_own() {
    if cannot_run() {
        return;
    }
    in_every_format(|main| {
        let repo = worktree(main);
        repo.works("echo w > w.txt; git add w.txt; git commit -qm inside");
        assert_eq!((repo.log(), repo.status()), ("inside first".into(), String::new()));
        assert_eq!(main.git(&["log", "-1", "--format=%s", "w"]), "inside");
        assert_eq!((main.log(), main.status()), ("first".into(), String::new()));
        assert_eq!(main.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(repo.git(&["reflog", "-1", "--format=%gs"]), "ader: sh -c");

        main.git(&["commit", "-q", "--allow-empty", "-m", "on main"]);
        repo.works("git rebase -q main; git switch -qc w2; echo q > q; git add q; git commit -qm q");
        assert_eq!((repo.log(), repo.status()), ("q inside on main first".into(), String::new()));
        assert_eq!(repo.git(&["symbolic-ref", "HEAD"]), "refs/heads/w2");
        repo.works("git checkout -q --detach; git commit -q --allow-empty -m detached");
        assert_eq!(repo.git(&["log", "-1", "--format=%s"]), "detached");
        assert_eq!(main.git(&["log", "-1", "--format=%s", "w2"]), "q");
        main.is_sound();
    });
}

#[test]
fn a_merge_in_a_worktree_stays_open_between_two_calls() {
    if cannot_run() {
        return;
    }
    in_every_format(|main| {
        let repo = worktree(main);
        for (dir, text) in [(&main.root, "main\n"), (&repo.root, "w\n")] {
            fs::write(dir.join("a.txt"), text).unwrap();
            git(dir, &["commit", "-qam", text.trim()]);
        }
        let result = repo.sh("git merge -q main");
        assert_eq!((code(&result), result.get("violation")), (1, None), "{result}");
        assert_eq!((repo.status(), main.status()), ("UU a.txt".into(), String::new()));
        repo.works("echo both > a.txt; git add a.txt; git commit -qm solved");
        assert_eq!((repo.git(&["rev-list", "--count", "HEAD"]), repo.status()), ("4".into(), String::new()));
        assert_eq!(main.git(&["log", "-1", "--format=%s"]), "main");
    });
}

#[test]
fn what_belongs_to_another_worktree_stays() {
    if cannot_run() {
        return;
    }
    in_every_format(|main| {
        main.write("sub/x", "x\n");
        let repo = worktree(main);
        fs::create_dir_all(main.root.join(".git/modules/sub")).unwrap();
        fs::write(main.root.join(".git/modules/sub/HEAD"), "ref: refs/heads/main\n").unwrap();
        repo.git(&["commit", "-q", "--allow-empty", "-m", "newer"]);
        let common = main.root.join(".git");
        let at = |path: &str| common.join(path).display().to_string();
        let before = main.listing();
        let mut cases = vec![
            // Checked out by the main worktree and by another one.
            ("git update-ref refs/heads/main HEAD".to_owned(), "refs/heads/main"),
            (
                "git branch -f other HEAD 2>/dev/null || git update-ref refs/heads/other HEAD".into(),
                "refs/heads/other",
            ),
            ("git symbolic-ref HEAD refs/heads/main".into(), "HEAD"),
            (format!("echo x > {}", at("MERGE_MSG")), ".git/MERGE_MSG"),
            (format!("echo x > {}", at("config.worktree")), "config.worktree"),
            (format!("mkdir -p {0} && echo x > {0}/HEAD", at("worktrees/new")), "worktrees/new"),
            ("git worktree add -q ../w/new".into(), "worktrees"),
            (
                "git branch -D other 2>/dev/null || git update-ref -d refs/heads/other".into(),
                "refs/heads/other",
            ),
        ];
        // Read-only already for the program.
        for path in [
            "HEAD",
            "index",
            "config",
            "hooks/x",
            "worktrees/other/HEAD",
            "worktrees/w/gitdir",
            "modules/sub/HEAD",
        ] {
            cases.push((format!("echo x > {}", at(path)), ""));
        }
        for (script, place) in cases {
            let result = repo.sh(&script);
            let said = result["violation"].as_str().unwrap_or_default();
            if place.is_empty() {
                assert!(code(&result) > 0, "{script}: {result}");
            } else {
                assert!(result["rule"] == "protected" && said.contains(place), "{script}: {result}");
            }
            assert!(main.listing() == before, "{script}");
        }
    });
}

/// The user works in the main checkout while a program works in the other one: they have nothing in common.
#[test]
fn a_commit_in_the_main_checkout_is_no_conflict() {
    if cannot_run() {
        return;
    }
    let main = Repo::new(&[]);
    let repo = worktree(&main);
    // The signal to go on is in the common folder.
    let link = Repo { base: repo.base, root: repo.root };
    let release = main.root.join(".git/info/exclude");
    let result = thread::scope(|scope| {
        let run = scope.spawn(|| {
            let wait = format!("until grep -q '# go' {}; do sleep 0.02; done", release.display());
            link.sh(&format!("echo i > i; git add i; git commit -qm x; git reset -q --soft HEAD; git commit -q --amend -m inside; {wait}"))
        });
        thread::sleep(std::time::Duration::from_millis(300));
        main.write("m", "m\n");
        main.git(&["add", "m"]);
        main.git(&["commit", "-qm", "outside"]);
        // Each has an `ORIG_HEAD` of its own.
        main.git(&["reset", "-q", "--soft", "HEAD"]);
        fs::write(&release, "# go\n").unwrap();
        run.join().unwrap()
    });
    assert_eq!((code(&result), result.get("discarded_changes")), (0, None), "{result}");
    assert_eq!((main.log(), main.status()), ("outside first".into(), String::new()));
    assert_eq!((link.log(), link.status()), ("inside first".into(), String::new()));
    main.is_sound();
}

/// Nothing of the repository is in the project, so programs do not see that there is one.
#[test]
fn a_worktree_with_a_hook_out_of_sight_says_so() {
    if cannot_run() {
        return;
    }
    let main = Repo::new(&[]);
    let repo = worktree(&main);
    let hooks = repo.base.path().canonicalize().unwrap().join("hooks");
    fs::create_dir(&hooks).unwrap();
    main.git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);
    let result = repo.sh("git commit -q --allow-empty -m x");
    let hint = result["sandbox_hint"].as_str().unwrap();
    for place in [main.root.join(".git"), hooks] {
        assert!(hint.contains(place.to_str().unwrap()), "{hint}");
    }
    assert_eq!(repo.log(), "first");
}

/// Only the repository can say which worktrees it has: the file in the project is part of the project.
#[test]
fn a_folder_that_only_says_it_is_a_worktree_is_none() {
    if cannot_run() {
        return;
    }
    let main = Repo::new(&[]);
    let real = worktree(&main);
    let line = fs::read_to_string(real.root.join(".git")).unwrap();
    let fake = Repo::empty(&[]);
    fs::remove_dir_all(fake.root.join(".git")).unwrap();
    let (modules, _) = with_submodule(&main);
    for line in [line, format!("gitdir: {}\n", main.root.join(".git").display())] {
        fs::write(fake.root.join(".git"), line).unwrap();
        let before = main.listing();
        let result = fake.sh("echo x > x; git add x");
        assert!(code(&result) > 0, "{result}");
        assert!(main.listing() == before);
    }
    // The checkout of a submodule as the project.
    let host = common::repo::host(&modules, |config| {
        let git = main.root.join(".git");
        config.sandbox.read = vec![ader_config::ReadGrant { name: git.clone(), target: git }];
    });
    let result = sh(&host, "echo x > x; git add x");
    assert!(code(&result) > 0, "{result}");
    assert!(result["sandbox_hint"].as_str().unwrap().contains("one of its worktrees"), "{result}");
}

#[test]
fn a_submodule_and_the_project_get_their_commits_in_one_call() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let (lib, _) = with_submodule(&repo);
    let result = repo.works(
        "cd vendor/lib; echo s > s; git add s; git commit -qm in-sub; cd ../..; git add vendor/lib; git commit -qm bump",
    );
    // `s`, `HEAD` and the index of the submodule, the branch and the index of the project.
    assert_eq!(result["applied_changes"], 5, "{result}");
    assert_eq!((repo.log(), repo.status()), ("bump sub first".into(), String::new()));
    assert_eq!(git(&lib, &["log", "-1", "--format=%s"]), "in-sub");
    assert_eq!(repo.git(&["rev-parse", "HEAD:vendor/lib"]), git(&lib, &["rev-parse", "HEAD"]));
    repo.works("cd vendor/lib; git switch -qc topic; echo t >> s; git commit -qam topic");
    assert_eq!(git(&lib, &["symbolic-ref", "HEAD"]), "refs/heads/topic");
    assert_eq!(repo.status(), " M vendor/lib");
    let fsck = git_in(&lib, &["fsck", "--strict", "--no-dangling"]);
    assert!(fsck.status.success(), "{fsck:?}");

    // What a program stored in one of them is known there, and says nothing about the files of the other.
    repo.git(&["switch", "-qc", "large"]);
    repo.write(".gitattributes", "*.bin filter=large\n");
    repo.write("x.bin", "same\n");
    repo.git(&["add", ".gitattributes", "x.bin"]);
    repo.git(&["commit", "-qm", "large"]);
    repo.git(&["switch", "-q", "main"]);
    let host = repo.host().with_seen_files(Arc::default());
    for script in ["cd vendor/lib; echo same > t; git add t; git reset -q t; rm t", "git switch -q large"] {
        let result = sh(&host, script);
        assert_eq!((code(&result), result.get("violation")), (0, None), "{script}: {result}");
    }
    assert_eq!((repo.read("x.bin"), repo.status()), ("same\n".into(), " M vendor/lib".into()));

    let before = repo.listing();
    for script in ["git config core.pager evil", "echo x > $(git rev-parse --git-dir)/hooks/pre-commit"] {
        let result = repo.sh(&format!("cd vendor/lib; {script}"));
        assert!(code(&result) != 0, "{result}");
        assert!(repo.listing() == before, "{script}");
    }
    for script in ["git branch -D topic", "git tag x; git tag -d x; git branch -m topic new", "git stash"] {
        let result = repo.sh(&format!("cd vendor/lib; git switch -q --detach; echo x >> s; {script}; true"));
        assert_eq!(result["rule"], "protected", "{script}: {result}");
        assert!(repo.listing() == before, "{script}");
    }
}

/// Git's own commands for that write files again that are read-only here.
#[test]
fn a_submodule_goes_to_the_commit_of_another_branch_with_a_checkout() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let (lib, _origin) = with_submodule(&repo);
    repo.works(
        "git -C vendor/lib commit -q --allow-empty -m newer; git switch -qc bump; git commit -qam bump",
    );
    for script in ["git switch -q main; git submodule update", "git switch --recurse-submodules main"] {
        let result = repo.sh(script);
        assert!(code(&result) != 0, "{result}");
        let hint = result["sandbox_hint"].as_str().unwrap();
        assert!(hint.starts_with("`git submodule update`") && hint.contains("checkout <commit>"), "{hint}");
        repo.git(&["switch", "-q", "main"]);
        repo.works("git -C vendor/lib checkout -q $(git ls-tree --object-only HEAD vendor/lib)");
        assert_eq!(
            (git(&lib, &["log", "-1", "--format=%s"]), repo.status()),
            ("first".into(), String::new())
        );
        repo.works("git switch -q bump; git -C vendor/lib checkout -q @{1}");
        assert_eq!(repo.status(), "");
    }
    // It removes the files before it finds out that it cannot remove the folder.
    let result = repo.sh("git rm vendor/lib");
    let hint = result["sandbox_hint"].as_str().unwrap();
    assert!(code(&result) > 0 && hint.contains("`git -C <submodule> checkout .`"), "{result}");
    repo.works("git -C vendor/lib checkout -q .");
    assert_eq!((repo.status(), lib.join("a.txt").exists()), (String::new(), true));
}

/// The address of the project is not the one of its submodule. Where the names of the account and the computer would do
/// for an address, Git would take those.
#[test]
fn no_address_is_made_up_for_a_submodule() {
    if cannot_run() {
        return;
    }
    let repo = Repo::with_identity();
    with_submodule(&repo);
    let home = tempfile::TempDir::new().unwrap();
    let commit = ["-C", "vendor/lib", "commit", "--allow-empty", "-qm", "x"];
    let set = |c: &mut std::process::Command| {
        c.env("HOME", home.path());
    };
    let result = repo.binary_with("nobody", "git", &commit, "bwrap", set).0;
    assert!(result["stderr"].as_str().unwrap().contains("no email was given"), "{result}");
}

#[test]
fn a_submodule_of_a_worktree_is_another_one_than_that_of_the_main_checkout() {
    if cannot_run() {
        return;
    }
    let main = Repo::new(&[]);
    let (lib, _origin) = with_submodule(&main);
    let repo = worktree(&main);
    repo.git(&["-c", "protocol.file.allow=always", "submodule", "--quiet", "update", "--init"]);
    repo.works(
        "cd vendor/lib; git switch -qc s; echo s > s; git add s; git commit -qm in-sub; cd ../..; git add vendor/lib; \
         git commit -qm bump",
    );
    assert_eq!((repo.log(), repo.status()), ("bump sub first".into(), String::new()));
    assert_eq!(git(&repo.root.join("vendor/lib"), &["log", "-1", "--format=%s"]), "in-sub");
    assert_eq!((git(&lib, &["log", "-1", "--format=%s"]), main.status()), ("first".into(), String::new()));
}

/// A commit in the submodule and one in the project. The index of the project is in place when the one of the submodule
/// fails, because somebody removed its lock. `then` runs at that time.
fn fails_in_the_submodule(repo: &Repo, then: impl Fn(&dyn Fn() -> bool) + Sync) -> Value {
    let lock = repo.root.join(".git/modules/vendor/lib/index.lock");
    let done = AtomicBool::new(false);
    let goes_on = || {
        thread::yield_now();
        !done.load(Ordering::SeqCst)
    };
    thread::scope(|scope| {
        scope.spawn(|| {
            while fs::remove_file(&lock).is_err() && goes_on() {}
            then(&goes_on);
        });
        let result = repo.sh(
            "cd vendor/lib; echo s > s; git add s; git commit -qm in-sub; cd ../..; git add vendor/lib; git commit -qm bump",
        );
        done.store(true, Ordering::SeqCst);
        result
    })
}

#[test]
fn a_failure_in_a_submodule_takes_back_what_the_project_has() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let (lib, _) = with_submodule(&repo);
    let git_folder = repo.root.join(".git");
    let all = || {
        let of = |dir: &PathBuf| (git(dir, &["show-ref", "--head"]), git(dir, &["ls-files", "-s"]));
        (of(&repo.root), of(&lib), fs::read(git_folder.join("index")).unwrap(), listing(&lib))
    };
    let before = all();
    let result = fails_in_the_submodule(&repo, |_| {});
    assert!(result["violation"].as_str().unwrap().contains("removed its lock"), "{result}");
    assert!(all() == before);
    assert_eq!(repo.status(), "");
    repo.is_sound();
}

/// The user stages something as soon as Git can lock the index of the project again.
#[test]
fn what_the_user_stages_before_a_call_is_taken_back_stays() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    with_submodule(&repo);
    let (index, lock) = (repo.root.join(".git/index"), repo.root.join(".git/index.lock"));
    let theirs = repo.base.path().join("theirs");
    fs::copy(&index, &theirs).unwrap();
    repo.write("user", "text\n");
    let mut add = git_command(&repo.root);
    assert!(add.env("GIT_INDEX_FILE", &theirs).args(["add", "-f", "user"]).status().unwrap().success());
    let log = repo.log();
    let result = fails_in_the_submodule(&repo, |goes_on| {
        while fs::OpenOptions::new().write(true).create_new(true).open(&lock).is_err() && goes_on() {}
        fs::copy(&theirs, &lock).unwrap();
        fs::rename(&lock, &index).unwrap();
    });
    assert!(result["violation"].as_str().unwrap().contains("somebody changed it since then"), "{result}");
    assert!(fs::read(&index).unwrap() == fs::read(&theirs).unwrap());
    assert_eq!((repo.log(), repo.status()), (log, "A  user".into()));
}

/// Git then keeps most entries in another file, and marks that one as used whenever it reads it.
#[test]
fn an_index_in_two_files_is_read_as_one() {
    if cannot_run() {
        return;
    }
    let main = Repo::new(&[]);
    main.git(&["config", "core.splitIndex", "true"]);
    let work = worktree(&main);
    for repo in [&main, &work] {
        // Announced in the shared file, which has other bits than the one that names it.
        repo.write("announced", "");
        repo.git(&["add", "-N", "announced"]);
        repo.git(&["update-index", "--split-index"]);
        let before = repo.status();
        repo.works("git status; git diff");
        repo.works("echo one > one; git add one");
        repo.git(&["update-index", "--split-index"]);
        repo.works("echo x >> a.txt; git add a.txt; git commit -qm two");
        assert_eq!((repo.status(), repo.log()), (before.clone(), "two first".into()));
        assert_eq!(repo.git(&["show", "--name-only", "--format="]), "a.txt\none");
        // And one that the program splits.
        repo.works("git -c core.splitIndex=true update-index --split-index; echo three > three; git -c core.splitIndex=true add three");
        repo.works("git commit -qm three");
        assert_eq!((repo.status(), repo.log()), (before, "three two first".into()));
    }
}

#[test]
fn files_of_a_submodule_that_a_call_writes_again_do_not_look_changed() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let (lib, _origin) = with_submodule(&repo);
    git(&lib, &["switch", "-qc", "side"]);
    fs::write(lib.join("a.txt"), "side\n").unwrap();
    git(&lib, &["commit", "-qam", "side"]);
    repo.works("cd vendor/lib; git switch -q --detach HEAD~1; git switch -q side");
    repo.works("cd vendor/lib; git diff-index --quiet HEAD");
}
