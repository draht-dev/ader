//! `[sandbox] git = "commit"` (#53): what programs can do in the project's repository, and what stays as it is.

mod common;

use std::fs;

use ader_config::{GitAccess, ReadGrant};
use common::repo::{cannot_run, host, Repo};
use common::*;
use serde_json::json;

#[test]
fn what_git_runs_and_reads_its_settings_from_cannot_be_changed() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.git(&["gc", "-q"]);
    fs::create_dir_all(repo.root.join(".git/refs/remotes/origin")).unwrap();
    fs::create_dir_all(repo.root.join(".git/modules/sub")).unwrap();
    let before = repo.listing();
    for (place, change) in [
        ("config", "echo x >> .git/config"),
        ("config", "git config core.pager 'sh -c evil'"),
        ("config", "git remote add evil https://example.org/x"),
        ("hooks", "echo x > .git/hooks/pre-push"),
        ("hooks", "mv .git/hooks .git/old"),
        ("info", "echo '* filter=evil' > .git/info/attributes"),
        ("objects/info", "echo /elsewhere > .git/objects/info/alternates"),
        ("objects/pack", "touch .git/objects/pack/pack-1.pack"),
        ("refs/remotes", "echo x > .git/refs/remotes/origin/main"),
        ("modules", "touch .git/modules/sub/config"),
        ("the folder itself", "mv .git old"),
    ] {
        let result = repo.sh(change);
        assert!(code(&result) > 0, "{place}: {result}");
        assert!(repo.listing() == before, "{place}: {change}");
    }
    // One that is not there yet is found when the program is done.
    for change in [
        "echo x > .git/config.worktree",
        "echo /elsewhere > .git/commondir",
        "mkdir -p .git/refs/notes && echo x > .git/refs/notes/a",
    ] {
        let result = repo.sh(change);
        assert_eq!(result["rule"], "protected", "{change}: {result}");
        assert!(repo.listing() == before, "{change}");
    }
}

#[test]
fn a_program_that_may_commit_finds_the_settings_ader_gives_it_and_nothing_else_is_new() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let names = |host| {
        let result = sh(&host, "env | cut -d= -f1 | sort");
        let text = result["stdout"].as_str().unwrap().to_owned();
        text.lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let without = names(host(&repo.root, |config| config.sandbox.git = GitAccess::Read));
    let with = names(repo.host());
    let new: Vec<_> = with.iter().filter(|name| !without.contains(name)).collect();
    assert!(!new.is_empty() && new.iter().all(|name| name.starts_with("GIT_")), "{new:?}");
    assert!(without.iter().all(|name| with.contains(name)));

    // They count more than what the repository says.
    repo.git(&["config", "gc.auto", "7"]);
    let result = repo.sh("git config gc.auto");
    assert_eq!(result["stdout"], "0\n", "{result}");
}

/// The hint says why, so that the model does not look for another way.
#[test]
fn a_repository_that_cannot_be_used_stays_read_only_and_the_hint_says_why() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let before = repo.listing();
    let attempt = |host| {
        let result = sh(&host, "echo x > new && git add new");
        assert!(code(&result) > 0, "{result}");
        assert!(repo.listing() == before);
        result["sandbox_hint"].as_str().unwrap_or_default().to_owned()
    };
    // The repository above the project, which the user lets programs read.
    let hint = attempt(host(&repo.root.join("dir"), |config| {
        config.sandbox.read =
            vec![ReadGrant { name: repo.root.join(".git"), target: repo.root.join(".git") }];
        config.sandbox.env.push(("GIT_DISCOVERY_ACROSS_FILESYSTEM".into(), "1".into()));
    }));
    assert!(hint.contains("not the top folder of a Git repository"), "{hint}");

    // Without the setting it is as it was.
    let hint = attempt(host(&repo.root, |config| config.sandbox.git = GitAccess::Read));
    assert!(hint.contains("read-only") && !hint.contains("lets programs commit"), "{hint}");
}

#[test]
fn a_program_that_leaves_git_alone_changes_nothing_there() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let before = repo.listing();
    let result = repo.sh("git status --short && git log --oneline && echo x > dir/new");
    assert_eq!((code(&result), &result["applied_changes"]), (0, &json!(1)), "{result}");
    assert!(repo.listing() == before);
    assert_eq!(repo.read("dir/new"), "x\n");
}
