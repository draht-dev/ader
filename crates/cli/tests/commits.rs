//! `[sandbox] git = "commit"` (#53): what programs can do in the project's repository, and what stays as it is.

mod common;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

use ader_config::{Config, GitAccess, ReadGrant, SandboxBackend};
use ader_hooks::Redactor;
use common::repo::{cannot_run, git_in, host, in_every_format, Repo};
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
        ("info", "echo x >> .git/info/exclude"),
        ("objects/info", "echo /elsewhere > .git/objects/info/alternates"),
        ("objects/pack", "touch .git/objects/pack/pack-1.pack"),
        ("refs/remotes", "echo x > .git/refs/remotes/origin/main"),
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
        "touch .git/modules/sub/config",
        "git init -q --bare .git/modules/new",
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

fn hook(path: &Path, script: &str) {
    fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// bubblewrap mounts nothing over a link. Hooks often are one that leads to a folder of the project. ader's own Git needs
/// the settings, too: they say in which format the repository is.
#[test]
fn a_link_in_the_folder_of_the_repository_stays_and_does_not_keep_programs_from_starting() {
    if cannot_run() {
        return;
    }
    in_every_format(|repo| {
        fs::create_dir_all(repo.root.join("tools/hooks")).unwrap();
        hook(&repo.root.join("tools/hooks/pre-commit"), "echo hooked >> a.txt; git add a.txt");
        hook(&repo.root.join("tools/message"), "echo checked >> \"$1\"");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "tools"]);
        fs::remove_dir_all(repo.root.join(".git/hooks")).unwrap();
        symlink("../tools/hooks", repo.root.join(".git/hooks")).unwrap();
        symlink("../message", repo.root.join("tools/hooks/commit-msg")).unwrap();
        for name in ["config", "info/exclude"] {
            let (at, to) =
                (repo.root.join(".git").join(name), repo.root.join("tools").join(name.replace('/', "-")));
            fs::rename(&at, &to).unwrap();
            symlink(to, at).unwrap();
        }
        repo.works("echo x > x; git add x; git commit -qm x");
        assert_eq!(repo.git(&["log", "-1", "--format=%B"]), "x\nchecked");
        assert_eq!(repo.read("a.txt"), "one\nhooked\n");

        let before = repo.listing();
        for (change, place) in [
            ("rm .git/hooks; mkdir .git/hooks", ".git/hooks"),
            ("ln -sfn ../dir .git/hooks", ".git/hooks"),
            ("rm .git/config; echo x > .git/config", ".git/config"),
            ("mv .git/info/exclude .git/info/old", ".git/info/exclude"),
        ] {
            let result = repo.sh(change);
            assert_eq!(result["rule"], "protected", "{change}: {result}");
            assert!(
                result["violation"].as_str().unwrap().contains(&format!("`{place}`")),
                "{change}: {result}"
            );
            assert!(repo.listing() == before, "{change}");
        }
    });
}

/// Git commits without a hook that it does not find, and says nothing.
#[test]
fn hooks_that_programs_cannot_see_keep_the_repository_read_only_until_the_user_shows_them() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let hooks = repo.base.path().canonicalize().unwrap().join("hooks");
    fs::create_dir(&hooks).unwrap();
    hook(&hooks.join("pre-commit"), "echo said-no >&2; exit 3");
    repo.git(&["config", "core.hooksPath", "../hooks"]);
    let commit = "echo x >> a.txt; git commit -qam x";
    let before = repo.listing();
    let result = repo.sh("git log --oneline");
    assert_eq!(code(&result), 0, "{result}");
    let result = repo.sh(commit);
    let hint = result["sandbox_hint"].as_str().unwrap();
    assert!(hint.contains(hooks.to_str().unwrap()) && hint.contains("`sandbox.read`"), "{hint}");
    assert!(code(&result) > 0 && repo.listing() == before, "{result}");

    let seen = || {
        host(&repo.root, |c| c.sandbox.read = vec![ReadGrant { name: hooks.clone(), target: hooks.clone() }])
    };
    let result = sh(&seen(), commit);
    assert!(code(&result) > 0 && result["stderr"].as_str().unwrap().contains("said-no"), "{result}");
    assert_eq!(repo.log(), "first");
    hook(&hooks.join("pre-commit"), "echo ran > ran");
    let result = sh(&seen(), commit);
    assert_eq!(
        (code(&result), repo.log().as_str(), repo.read("ran").as_str()),
        (0, "x first", "ran\n"),
        "{result}"
    );
}

/// Those of the global configuration, and since Git 2.54 those that a configuration defines itself. Nobody would notice
/// that one did not run.
#[test]
fn hooks_from_the_settings_run_with_the_program_and_not_again() {
    if cannot_run() {
        return;
    }
    let repo = Repo::with_identity();
    let home = tempfile::TempDir::new().unwrap();
    let at = |name: &str| home.path().canonicalize().unwrap().join(name);
    fs::create_dir(at("hooks")).unwrap();
    hook(&at("check"), "echo global >> ran");
    symlink(at("check"), at("hooks/pre-commit")).unwrap();
    fs::write(
        at(".gitconfig"),
        "[core]\n hooksPath = ~/hooks\n[hook \"mine\"]\n event = pre-commit\n command = echo mine >> ran\n",
    )
    .unwrap();
    repo.git(&["config", "hook.ours.event", "reference-transaction"]);
    // ader's own Git does not have the files.
    repo.git(&["config", "hook.ours.command", "test -f a.txt && echo ours >> ran"]);
    let commit = |name: &str| {
        let args = ["commit", "-q", "--allow-empty", "-m", name];
        let set = |c: &mut std::process::Command| {
            c.env("HOME", home.path());
        };
        repo.binary_with("hooked", "git", &args, "bwrap", set).0
    };
    let result = commit("x");
    assert_eq!((code(&result), repo.log().as_str()), (0, "x first"), "{result}");
    let ran = repo.read("ran");
    let expected: &[&str] =
        if git_in(&repo.root, &["hook", "list", "reference-transaction"]).stdout.is_empty() {
            eprintln!("SKIPPED: this Git has no hooks in its settings");
            &["global"]
        } else {
            &["global", "mine", "ours"]
        };
    assert!(expected.iter().all(|name| ran.lines().any(|line| line.starts_with(name))), "{ran}");

    // The repository can say the same.
    repo.git(&["config", "core.hooksPath", at("hooks").to_str().unwrap()]);
    assert_eq!(code(&commit("y")), 0);
    assert!(repo.read("ran").matches("global").count() == 2);

    // Programs get the end of each link, but not another link on the way there.
    fs::rename(at("check"), at("moved")).unwrap();
    symlink(at("moved"), at("check")).unwrap();
    let result = commit("never");
    let hint = result["sandbox_hint"].as_str().unwrap();
    assert!(hint.contains(at("check").to_str().unwrap()) && hint.contains("`sandbox.read`"), "{hint}");
    assert_eq!(repo.log(), "y x first");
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

    // One in the project that does not belong to it.
    repo.git(&["init", "-q", "dir/nested"]);
    let result = repo.sh("cd dir/nested; echo x > new && git add new");
    let hint = result["sandbox_hint"].as_str().unwrap();
    assert!(code(&result) > 0 && hint.contains("the one that this is about is read-only"), "{result}");
}

/// With only Git's own words for it a model makes up a name and an address.
#[test]
fn without_an_author_the_model_is_told_to_ask_the_user() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    // Where the name of the machine will do for an address, Git takes that one.
    repo.git(&["config", "user.useConfigOnly", "true"]);
    let nobody = host(&repo.root, |config| {
        config.sandbox.env = vec![("GIT_CONFIG_GLOBAL".into(), "/dev/null".into())]
    });
    let before = repo.listing();
    let result = sh(&nobody, "git commit --allow-empty -qm x");
    assert!(code(&result) > 0 && repo.listing() == before, "{result}");
    let hint = result["sandbox_hint"].as_str().unwrap();
    assert!(hint.contains("user.email") && hint.contains("do not make up an author"), "{hint}");
}

/// With such a Git a call would only end at its deadline.
#[test]
fn an_old_git_leaves_the_repository_read_only() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let bin = tempfile::TempDir::new().unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&path).map(|dir| dir.join("git")).find(|git| git.is_file()).unwrap();
    let old = format!(
        "#!/bin/sh\ncase \"$*\" in *version) echo 'git version 2.31.1';; *) exec {} \"$@\";; esac\n",
        real.display()
    );
    fs::write(bin.path().join("git"), old).unwrap();
    fs::set_permissions(bin.path().join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = Config::default();
    config.sandbox.backend = SandboxBackend::Bwrap;
    config.sandbox.git = GitAccess::Commit;
    config.allow.exec = vec!["sh".into()];
    let dirs = std::iter::once(bin.path().to_owned()).chain(std::env::split_paths(&path));
    let search = std::env::join_paths(dirs).unwrap();
    let host = tool_host(&repo.root, &config, Redactor::default(), Some(&search));
    let before = repo.listing();
    let result = sh(&host, "echo n > n; git add n");
    assert!(code(&result) > 0, "{result}");
    let hint = result["sandbox_hint"].as_str().unwrap();
    assert!(hint.contains("2.31.1") && hint.contains("2.33.1"), "{result}");
    assert!(repo.listing() == before);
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

/// Whoever looks for what a task did finds it there, also after the branch is gone.
#[test]
fn the_audit_entry_of_a_call_names_what_moved() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    let (host, old) = (repo.host(), repo.git(&["rev-parse", "HEAD"]));
    sh(&host, "git commit -q --allow-empty -m x; git switch -qc new; git tag v1");
    sh(&host, "true");
    let new = repo.git(&["rev-parse", "HEAD"]);
    let log = fs::read_to_string(repo.root.join(".ader/audit.jsonl")).unwrap();
    let entries: Vec<serde_json::Value> =
        log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let refs = &entries[0]["args"]["git_refs"];
    let expected = [
        format!("refs/heads/main {old} {new}"),
        format!("refs/heads/new none {new}"),
        format!("refs/tags/v1 none {new}"),
        "HEAD refs/heads/main refs/heads/new".to_owned(),
    ];
    assert_eq!(refs, &json!(expected), "{log}");
    assert!(entries[0]["args"]["args"].is_array() && entries[1]["args"].get("git_refs").is_none(), "{log}");
}

/// Names are cut to fit into the log, and a key in one is masked before that.
#[test]
fn a_key_in_the_name_of_a_branch_is_masked_in_the_audit_log() {
    if cannot_run() {
        return;
    }
    let repo = Repo::with_identity();
    let long = format!("{}/sk-test-key-123456", "n".repeat(80));
    assert_eq!(repo.binary("key", "git", &["branch", &long])["applied_changes"], 1);
    let log = fs::read_to_string(repo.root.join(".ader/audit.jsonl")).unwrap();
    assert!(log.contains("git_refs") && !log.contains("sk-"), "{log}");
}

/// Programs have no key. The user would take the commits for signed ones.
#[test]
fn whoever_signs_commits_is_told_that_these_are_not_signed() {
    if cannot_run() {
        return;
    }
    let repo = Repo::with_identity();
    let home = tempfile::TempDir::new().unwrap();
    fs::write(home.path().join(".gitconfig"), "[commit]\n\tgpgSign = true\n").unwrap();
    let run = |args: &[&str]| {
        repo.binary_with("signed", "git", args, "bwrap", |c| {
            c.env("HOME", home.path());
        })
        .0
    };
    let mut log = "first".to_owned();
    for name in ["on-main", "detached"] {
        let result = run(&["commit", "-q", "--allow-empty", "-m", name]);
        log = format!("{name} {log}");
        assert_eq!((code(&result), repo.log()), (0, log.clone()), "{result}");
        assert!(result["sandbox_hint"].as_str().unwrap().contains("signatures"), "{result}");
        repo.git(&["checkout", "-q", "--detach"]);
    }
    // Not for a branch or a note, which are no commits.
    for args in [&["branch", "new"][..], &["tag", "-am", "note", "v1"]] {
        let result = run(args);
        assert_eq!((&result["applied_changes"], result.get("sandbox_hint")), (&json!(1), None), "{result}");
    }
}

/// Otherwise the program would use another line end or another name than the user, and Git would take each file for a
/// changed one until somebody asks for the status.
#[test]
fn how_lines_end_and_who_commits_is_as_the_user_has_it() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.write(".git/info/exclude", "said-*\n");
    let home = tempfile::TempDir::new().unwrap();
    let global = home.path().join(".gitconfig");
    let run = |script: &str| {
        let set = |c: &mut std::process::Command| {
            c.env("HOME", home.path());
        };
        repo.binary_with("global", "sh", &["-c", script], "bwrap", set).0
    };
    fs::write(
        &global,
        "[user]\n name = Me\n email = me@example.org\n[committer]\n name = Desk\n[core]\n autocrlf = input\n",
    )
    .unwrap();
    let result = run("printf 'x\\r\\n' > x; git add x; git commit -qm x");
    assert_eq!(code(&result), 0, "{result}");
    assert_eq!(repo.git(&["log", "-1", "--format=%an %cn %s"]), "Me Desk x");
    assert_eq!(repo.git(&["cat-file", "-s", "HEAD:x"]), "2");
    assert_eq!(repo.git(&["-c", "core.autocrlf=input", "diff-files", "--name-only"]), "");

    fs::write(&global, "[user]\n email = me@example.org\n useConfigOnly\n").unwrap();
    let result = run("git commit --allow-empty -qm nameless");
    assert!(
        code(&result) > 0 && result["stderr"].as_str().unwrap().contains("no name was given"),
        "{result}"
    );
}

/// Under Landlock a program writes in place, so nobody could look at what it did to the repository first.
#[test]
fn the_user_is_told_once_that_nobody_can_commit_without_bubblewrap() {
    if let Some(why) = landlock_problem() {
        return eprintln!("SKIPPED native backend: {why}");
    }
    let repo = Repo::with_identity();
    let before = repo.listing();
    let (result, out) =
        repo.binary_with("landlock", "git", &["commit", "--allow-empty", "-m", "x"], "landlock", |_| {});
    assert!(code(&result) > 0 && result["sandbox_hint"].as_str().unwrap().contains("bubblewrap"), "{result}");
    let told: Vec<_> = task::events(&out, "warning");
    assert_eq!(
        told.iter().filter(|w| w["message"].as_str().unwrap().contains("cannot commit")).count(),
        1,
        "{told:?}"
    );
    assert!(repo.listing() == before);
}

/// Prints how long calls take, with `sync` done before. Not a test: the numbers depend on the machine.
#[test]
#[ignore = "takes a minute and says nothing about right or wrong"]
fn measure_calls_in_a_small_and_a_large_repository() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    if cannot_run() {
        return;
    }
    let median = |mut times: Vec<Duration>| {
        times.sort();
        times[times.len() / 2]
    };
    for folders in [0, 200] {
        let repo = Repo::new(&[]);
        // Not in the background.
        repo.git(&["config", "gc.auto", "0"]);
        for file in (0..folders * 200).map(|i| format!("big/{}/{}", i / 200, i % 200)) {
            repo.write(&file, &file);
        }
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "big", "--allow-empty"]);
        repo.git(&["gc", "-q"]);
        repo.git(&["status"]);
        let (with, without) = (repo.host(), host(&repo.root, |config| config.sandbox.git = GitAccess::Read));
        let time = |host, script: &dyn Fn(usize) -> String| {
            assert!(Command::new("sync").arg("-f").arg(&repo.root).status().unwrap().success());
            let one = |i| {
                let start = Instant::now();
                let result = sh(host, &script(i));
                assert_eq!((code(&result), result.get("discarded_changes")), (0, None), "{result}");
                start.elapsed()
            };
            one(100);
            median((0..15).map(one).collect())
        };
        eprintln!("{} files", folders * 200 + 2);
        eprintln!("  true, without the setting: {:?}", time(&without, &|_| "true".into()));
        eprintln!("  true, with it:             {:?}", time(&with, &|_| "true".into()));
        eprintln!("  git status, without:       {:?}", time(&without, &|_| "git status".into()));
        eprintln!("  git status, with it:       {:?}", time(&with, &|_| "git status".into()));
        eprintln!(
            "  git add:                   {:?}",
            time(&with, &|i| format!("echo {i} > a.txt; git add a.txt"))
        );
        eprintln!(
            "  git commit -a:             {:?}",
            time(&with, &|i| format!("echo x{i} > a.txt; git commit -qam x"))
        );
        let outside = |i: usize| {
            let start = Instant::now();
            repo.write("a.txt", &format!("y{i}"));
            repo.git(&["commit", "-qam", "y"]);
            start.elapsed()
        };
        eprintln!("  the same by the user:      {:?}", median((0..15).map(outside).collect()));
    }
}
