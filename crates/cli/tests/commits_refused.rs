//! What a program that may commit (#53) cannot do to the repository. The whole call is refused, and `.git` stays as it is to
//! the byte.

mod common;

use common::repo::{cannot_run, Repo};
use common::*;

/// Two commits on `main`, a branch `gone`, a branch `other` that has a conflict with both of them, and a tag.
fn repo(options: &[&str]) -> Repo {
    let repo = Repo::new(options);
    repo.git(&["branch", "gone"]);
    repo.git(&["tag", "v1"]);
    repo.git(&["switch", "-qc", "other"]);
    for (branch, texts) in [("other", ["o1\n", "o2\n"]), ("main", ["m1\n", "m2\n"])] {
        repo.git(&["switch", "-q", branch]);
        for text in texts {
            repo.write("a.txt", text);
            repo.git(&["commit", "-qam", text.trim()]);
        }
    }
    repo
}

/// Runs each script and expects a refusal that names the place.
fn refuses(repo: &Repo, cases: &[(&str, &str)]) {
    let host = repo.host();
    let before = repo.listing();
    for (script, place) in cases {
        let result = sh(&host, &format!("{script}\ntrue"));
        assert_eq!(result["rule"], "protected", "{script}: {result}");
        assert!(result["violation"].as_str().unwrap().contains(&format!("`{place}")), "{script}: {result}");
        assert!(repo.listing() == before, "{script} changed the repository");
        assert_eq!(repo.git(&["status", "--porcelain"]), "", "{script}");
    }
}

const REFERENCES: [(&str, &str); 13] = [
    ("git branch -D gone", "refs/heads/gone"),
    ("git branch -m gone renamed", "refs/heads/gone"),
    ("git tag -f v1 HEAD", "refs/tags/v1"),
    ("git tag -d v1", "refs/tags/v1"),
    ("git update-ref refs/remotes/origin/main HEAD", ".git/refs/remotes"),
    ("git replace HEAD HEAD~1", ".git/refs/replace"),
    ("git notes add -m note", ".git/refs/notes"),
    ("git branch 'x$(id)'", "refs/heads/x$(id)"),
    ("git update-ref refs/heads/-f HEAD", "refs/heads/-f"),
    ("git update-ref refs/heads/HEAD HEAD", "refs/heads/HEAD"),
    ("git symbolic-ref refs/heads/alias refs/heads/main", "refs/heads/alias"),
    ("git symbolic-ref HEAD refs/elsewhere/x", "HEAD"),
    ("echo z >> a.txt; git stash -q", ".git/"),
];

#[test]
fn references_are_not_removed_renamed_or_made_up() {
    if cannot_run() {
        return;
    }
    refuses(&repo(&[]), &REFERENCES);
}

/// There they are in one file, so only Git can tell what changed.
#[test]
fn references_are_not_removed_renamed_or_made_up_in_another_format() {
    if cannot_run() {
        return;
    }
    let repo = repo(&["--ref-format=reftable"]);
    let cases: Vec<(&str, String)> = REFERENCES
        .iter()
        .map(|(script, place)| (*script, place.trim_start_matches(".git/").to_owned()))
        .map(|(script, place)| (script, if place.is_empty() { "refs/stash".to_owned() } else { place }))
        .collect();
    refuses(&repo, &cases.iter().map(|(script, place)| (*script, place.as_str())).collect::<Vec<_>>());

    let packed = Repo::new(&[]);
    packed.git(&["pack-refs", "--all"]);
    refuses(
        &packed,
        &[(
            "echo \"$(git rev-parse HEAD) refs/remotes/origin/x\" >> .git/packed-refs",
            "refs/remotes/origin/x",
        )],
    );
}

#[test]
fn files_that_are_no_part_of_a_commit_are_refused() {
    if cannot_run() {
        return;
    }
    refuses(
        &repo(&[]),
        &[
            ("rm -f .git/objects/??/*", ".git/objects/"),
            ("rm -rf .git/objects/$(git rev-parse HEAD | cut -c1-2)", ".git/objects/"),
            ("ln -sf /etc/passwd .git/MERGE_MSG", ".git/MERGE_MSG"),
            ("ln -s ../../config .git/refs/heads/linked", ".git/refs/heads/linked"),
            ("mkfifo .git/refs/heads/pipe", ".git/refs/heads/pipe"),
            ("echo garbage > .git/refs/heads/broken", "refs"),
            ("echo evil > .git/MERGE_HEAD", ".git/MERGE_HEAD"),
            ("printf 'a\\0b' > .git/MERGE_MSG", ".git/MERGE_MSG"),
            ("head -c 1100000 /dev/zero | tr '\\0' x > .git/SQUASH_MSG", ".git/SQUASH_MSG"),
            ("echo x > .git/config.worktree", ".git/config.worktree"),
            ("echo /elsewhere > .git/commondir", ".git/commondir"),
            ("mkdir -p .git/modules/new && echo x > .git/modules/new/HEAD", ".git/modules"),
            ("git worktree add -q sub/w", ".git/worktrees"),
            ("git bisect start", ".git/BISECT"),
            ("chmod 700 .git/refs/heads", ".git/refs/heads"),
        ],
    );
}

/// Its list can hold `exec` lines, which would run outside.
#[test]
fn a_rebase_that_stops_is_refused_and_everything_is_as_before() {
    if cannot_run() {
        return;
    }
    refuses(
        &repo(&[]),
        &[
            ("git rebase other", ".git/rebase-merge"),
            ("git rebase --apply other", ".git/rebase-apply"),
            ("git cherry-pick other~1 other", ".git/sequencer"),
        ],
    );
}
