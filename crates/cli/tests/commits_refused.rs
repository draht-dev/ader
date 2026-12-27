//! What a program that may commit (#53) cannot do to the repository. The whole call is refused, and `.git` stays as it is to
//! the byte.

mod common;

use std::sync::Arc;

use ader_tools::SeenFiles;
use common::repo::{cannot_run, is_known, Repo};
use common::*;

/// Two commits on `main`, a branch `gone`, a branch `other` that has a conflict with both of them, a tag, and a branch
/// that leads to `other`.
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
    repo.git(&["symbolic-ref", "refs/heads/link", "refs/heads/other"]);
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

const REFERENCES: [(&str, &str); 16] = [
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
    ("git branch CHERRY_PICK_HEAD", "refs/heads/CHERRY_PICK_HEAD"),
    ("git symbolic-ref refs/heads/alias refs/heads/main", "refs/heads/alias"),
    ("git symbolic-ref HEAD refs/elsewhere/x", "HEAD"),
    ("git symbolic-ref refs/heads/link refs/heads/main", "refs/heads/link"),
    // Without the option it moves `other`.
    ("git update-ref --no-deref refs/heads/link HEAD", "refs/heads/link"),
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
    let reftable = &["--ref-format=reftable"];
    if is_known(reftable) {
        let cases: Vec<(&str, String)> = REFERENCES
            .iter()
            .map(|(script, place)| (*script, place.trim_start_matches(".git/").to_owned()))
            .map(|(script, place)| (script, if place.is_empty() { "refs/stash".to_owned() } else { place }))
            .collect();
        let cases: Vec<_> = cases.iter().map(|(script, place)| (*script, place.as_str())).collect();
        refuses(&repo(reftable), &cases);
    }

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
            ("echo '* filter=evil' > .git/info/attributes", ".git/info/attributes"),
            ("rm -rf .git/hooks || mkdir -p .git/kept; echo x > .git/kept/x", ".git/kept"),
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

/// Git LFS and tools that encrypt are such filters. The user's own settings name the command, and Git adds the content as
/// it is where it knows none.
#[test]
fn content_that_a_filter_of_the_user_should_have_changed_is_refused() {
    if cannot_run() {
        return;
    }
    let repo = repo(&[]);
    repo.write(".gitattributes", "*.bin filter=large\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "attributes"]);
    refuses(
        &repo,
        &[
            ("echo raw > x.bin; git add x.bin", "x.bin"),
            ("mkdir d; echo raw > d/x.bin; git add .; git commit -qm x", "d/x.bin"),
            (
                "git switch -qc side; echo raw > x.bin; git add .; git commit -qm x; git switch -q main",
                "x.bin",
            ),
            (
                "git switch -q --detach; echo raw > x.bin; git add .; git commit -qm x; git rm -q x.bin",
                "x.bin",
            ),
            ("echo '*.big filter=large' >> .gitattributes; echo raw > x.big; git add .", "x.big"),
            ("echo '*.big filter=large' >> .gitattributes; echo raw > x.big; git add x.big", "x.big"),
        ],
    );
    // A filter that the program has does not stand in for another one.
    repo.git(&["config", "filter.own.clean", "cat"]);
    let other = "echo raw > x.bin; git add x.bin; echo '*.bin filter=own' > .gitattributes";
    refuses(&repo, &[(other, "x.bin")]);
    // The user is about to start with it.
    repo.write(".gitattributes", "*.bin filter=large\n*.big filter=large\n");
    let before = repo.listing();
    let result = repo.sh("echo raw > x.big; git add x.big");
    assert!(result["violation"].as_str().unwrap().contains("`large`"), "{result}");
    assert!(repo.listing() == before);

    // Alone the object says nothing about a file, but it is there for the next prompt of the conversation.
    let seen = Arc::new(SeenFiles::default());
    let sh = |script| sh(&repo.host().with_seen_files(seen.clone()), script);
    let result = sh("echo raw > x.bin; git add x.bin; git reset -q x.bin");
    assert_eq!((code(&result), result.get("discarded_changes")), (0, None), "{result}");
    let result = sh("git add x.bin");
    assert!(result["violation"].as_str().unwrap().contains("`large`"), "{result}");
    // So it is when the call failed after that.
    let bin = tempfile::TempDir::new().unwrap();
    let git = "real \"$@\" || exit\ncase \"$*\" in *unpack-objects*) exit 1;; esac";
    let host = repo.host_with_git(bin.path(), git);
    let result = common::sh(&host, "echo raw2 > x.bin; git add x.bin; git reset -q x.bin");
    assert!(result["violation"].as_str().unwrap().contains("git unpack-objects"), "{result}");
    let result = common::sh(&host, "echo raw2 > x.bin; git add x.bin");
    assert!(result["violation"].as_str().unwrap().contains("`large`"), "{result}");
}

/// A commit has its own attributes, also when the program ends on another branch or takes them back.
#[test]
fn a_filter_counts_for_the_commit_that_has_it() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.git(&["switch", "-qc", "large"]);
    repo.write("dir/.gitattributes", "*.bin filter=large\n");
    // Git lets only the file at the top define an attribute.
    repo.write(".gitattributes", "[attr]kept filter=large\n*.raw kept\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "attributes"]);
    repo.git(&["switch", "-q", "main"]);
    let commit = |file: &str| {
        format!("git switch -q large; echo raw > {file}; git add .; git commit -qm x; git switch -q main")
    };
    let taken_back =
        "echo '*.big filter=large' > .gitattributes; echo raw > dir/x.big; git add .; git commit -qm x; \
                      git rm -q .gitattributes; git commit -qm y";
    refuses(
        &repo,
        &[
            (&commit("dir/x.bin"), "dir/x.bin"),
            (&commit("dir/x.raw"), "dir/x.raw"),
            (taken_back, "dir/x.big"),
        ],
    );
    repo.works(&commit("x.bin"));
    assert_eq!(repo.git(&["show", "large:x.bin"]), "raw");
    // One without any attributes.
    repo.works("echo y > y; git add y; git commit -qm y; git switch -q large");
    assert_eq!(repo.git(&["log", "-1", "--format=%s", "main"]), "y");
}

/// What is stored already and only moves, and a filter that is in the repository's settings.
#[test]
fn files_with_a_filter_are_no_problem_when_nothing_is_missing() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.write(".gitattributes", "*.bin filter=large\n");
    repo.write("x.bin", "stored\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "files"]);
    repo.works(
        "git mv x.bin y.bin; echo x > text; git add .; git commit -qm moved; git switch -qc side HEAD~1",
    );
    repo.git(&["config", "filter.large.clean", "tr a-z A-Z"]);
    repo.works("echo raw > z.bin; git add .; git commit -qm z");
    assert_eq!(repo.git(&["show", "HEAD:z.bin"]), "RAW");
    // Also one of this worktree only.
    repo.git(&["config", "--unset", "filter.large.clean"]);
    repo.git(&["config", "extensions.worktreeConfig", "true"]);
    repo.git(&["config", "--worktree", "filter.large.clean", "tr a-z A-Z"]);
    repo.works("echo raw2 > z.bin; git commit -qam z2");
    assert_eq!(repo.git(&["show", "HEAD:z.bin"]), "RAW2");
}

/// Only what the program left in the project counts, not what was there before.
#[test]
fn a_filter_that_a_program_takes_back_or_leaves_behind_is_none() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.git(&["switch", "-qc", "large"]);
    repo.write(".gitattributes", "*.bin filter=large\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "attributes"]);
    let seen = Arc::new(SeenFiles::default());
    let works = |script| {
        let result = sh(&repo.host().with_seen_files(seen.clone()), script);
        assert_eq!((code(&result), result.get("discarded_changes")), (0, None), "{script}: {result}");
    };
    works("git switch -q main; echo raw > x.bin; git add .; git commit -qm raw");
    works("git switch -q large");
    works("git switch -q main");
    assert_eq!((repo.status(), repo.read("x.bin")), (String::new(), "raw\n".into()));
    works("git switch -q large; git rm -q .gitattributes; echo other > y.bin; git add .; git commit -qm y");
    assert_eq!((repo.status(), repo.git(&["show", "HEAD:y.bin"])), (String::new(), "other".into()));
}

/// `nbstripout --install --global` and others put the names of the files there.
#[test]
fn a_filter_of_the_users_own_list_of_attributes_counts() {
    if cannot_run() {
        return;
    }
    let repo = Repo::with_identity();
    let home = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(home.path().join(".config/git")).unwrap();
    let list = home.path().join(".config/git/attributes");
    std::fs::write(&list, "*.bin filter=large\n").unwrap();
    let is_refused = || {
        let before = repo.listing();
        let (result, _) =
            repo.binary_with("add", "sh", &["-c", "echo raw > x.bin; git add ."], "bwrap", |c| {
                c.env("HOME", home.path()).env_remove("XDG_CONFIG_HOME");
            });
        assert!(result["violation"].as_str().unwrap().contains("`large`"), "{result}");
        assert!(repo.listing() == before && !repo.root.join("x.bin").exists());
    };
    is_refused();
    // The repository can name another file that programs see, here in the folder with the user's hooks.
    let hooks = home.path().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    std::fs::rename(&list, hooks.join("list")).unwrap();
    std::fs::write(home.path().join(".gitconfig"), "[core]\n\thooksPath = ~/hooks\n").unwrap();
    repo.git(&["config", "core.attributesFile", hooks.join("list").to_str().unwrap()]);
    is_refused();
}

/// They would look removed, and the next `git commit -a` would remove them.
#[test]
fn files_that_a_sparse_checkout_leaves_out_do_not_change() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.git(&["switch", "-qc", "side"]);
    repo.write("dir/b.txt", "side\n");
    repo.write("out/new", "new\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "side"]);
    repo.git(&["switch", "-q", "main"]);
    repo.git(&["sparse-checkout", "set", "in"]);
    assert!(!repo.root.join("dir").exists());
    refuses(&repo, &[("git merge -q side", "dir/b.txt"), ("git switch -q side", "dir/b.txt")]);
    repo.works("echo x > a.txt; mkdir -p in; echo x > in/x; git add .; git commit -qm in");
    assert_eq!((repo.status(), repo.git(&["ls-files", "-t", "dir"])), (String::new(), "S dir/b.txt".into()));
}
