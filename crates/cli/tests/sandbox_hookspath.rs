//! A repository outside allow.write can put its hooks or an included config inside it (#28).

mod common;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::process::Command;

use ader_config::SandboxBackend;
use ader_tools::ToolHost;
use common::*;
use serde_json::{json, Value};

const OUT: &str = "area/transit/out";

/// The host checks the whole project even when the program cannot read the repository.
fn sibling_host(f: &Fixture, backend: SandboxBackend) -> ToolHost {
    host(f.root(), backend, |c| {
        c.allow.read = vec![OUT.into(), "src".into()];
        c.allow.write = c.allow.read.clone();
    })
}

fn sibling(backend: SandboxBackend, hooks: &str) -> (Fixture, ToolHost) {
    let f = Fixture::new();
    fs::create_dir_all(f.root().join(OUT)).unwrap();
    fs::create_dir_all(f.root().join("area/vendor/.git")).unwrap();
    fs::write(f.root().join("area/vendor/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(f.root().join("area/vendor/.git/config"), format!("[core]\n\thooksPath = {hooks}\n")).unwrap();
    let h = sibling_host(&f, backend);
    (f, h)
}

fn protected(h: &ToolHost, tool: &str, args: Value) {
    let e = call_tool(h, tool, args).unwrap_err();
    assert_eq!(e.name, "Violation", "{e:?}");
    assert_eq!(e.fields["rule"], "protected", "{e:?}");
}

#[test]
fn a_sibling_can_name_the_entire_write_root_as_its_hooks_directory() {
    each_backend(|backend| {
        let (f, h) = sibling(backend, "../transit/out");
        let r = sh(&h, "echo ok > src/ok");
        assert_eq!(code(&r), 0, "{r}");
        let r = sh(&h, "echo bad > area/transit/out/pre-commit");
        if backend == SandboxBackend::Bwrap {
            assert_eq!(r["rule"], "protected", "{r}");
        } else {
            assert!(code(&r) > 0, "{r}");
        }
        assert!(!f.root().join(OUT).join("pre-commit").exists());
    });
}

/// Git follows them when the user commits, outside the sandbox.
#[test]
fn a_link_in_the_folder_of_a_repository_opens_no_way_to_its_hooks_and_settings() {
    each_backend(|backend| {
        let f = Fixture::new();
        fs::remove_dir_all(f.root().join(".git")).unwrap();
        for dir in ["tools/hooks", "tools/folder", "later", ".git"] {
            fs::create_dir_all(f.root().join(dir)).unwrap();
        }
        for (name, text) in [("settings", "[user]\n name = x\n"), ("check", "#!/bin/sh\n"), ("free", "")] {
            fs::write(f.root().join("tools").join(name), text).unwrap();
        }
        for (at, to) in [(".git/hooks", "../tools/hooks"), (".git/config", "../tools/settings")] {
            symlink(to, f.root().join(at)).unwrap();
        }
        symlink("../check", f.root().join("tools/hooks/commit-msg")).unwrap();
        symlink("../../later/push", f.root().join("tools/hooks/pre-push")).unwrap();
        symlink("../folder", f.root().join("tools/hooks/post-merge")).unwrap();
        let h = host(f.root(), backend, |c| c.allow.write = vec![".".into()]);
        for path in ["tools/hooks/pre-commit", "tools/settings", "tools/check", "later/push"] {
            protected(&h, "fs.write", json!({"path": path, "content": "bad"}));
            let r = sh(&h, &format!("echo bad > {path}"));
            assert!(r["rule"] == "protected" || code(&r) > 0, "{path}: {r}");
        }
        assert!(!f.root().join("tools/hooks/pre-commit").exists() && !f.root().join("later/push").exists());
        assert!(!f.read("tools/settings").contains("bad") && !f.read("tools/check").contains("bad"));
        // Git would run a file in the place of a directory.
        protected(&h, "fs.rename", json!({"from": "tools/folder", "to": "tools/away"}));
        let r = sh(&h, "rm -r tools/folder && echo bad > tools/folder");
        assert!(r["rule"] == "protected" || code(&r) > 0, "{r}");
        assert!(f.root().join("tools/folder").is_dir());
        // What is in that one or next to the others is free.
        for path in ["tools/folder/free", "tools/free"] {
            call_tool(&h, "fs.write", json!({"path": path, "content": "ok"})).unwrap();
            let r = sh(&h, &format!("echo ran > {path}"));
            assert_eq!((code(&r), f.read(path).as_str()), (0, "ran\n"), "{path}: {r}");
        }
    });
}

/// Git finds nothing behind a file, until a directory is in its place.
#[test]
fn no_directory_takes_the_place_of_a_file_that_is_in_the_way_of_hooks() {
    type Put = fn(&std::path::Path);
    let ways: [Put; 3] = [
        |git| symlink("../../tools/file/run", git.join("hooks/pre-commit")).unwrap(),
        |git| fs::write(git.join("config"), "[core]\n hooksPath = tools/file/run\n").unwrap(),
        |git| fs::write(git.join("config"), "[include]\n path = ../tools/file/run\n").unwrap(),
    ];
    each_backend(|backend| {
        for (way, put) in ways.iter().enumerate() {
            let f = Fixture::new();
            for dir in ["tools", "src/new"] {
                fs::create_dir_all(f.root().join(dir)).unwrap();
            }
            for file in ["tools/file", "src/new/run"] {
                fs::write(f.root().join(file), "").unwrap();
            }
            put(&f.root().join(".git"));
            let h = host(f.root(), backend, |c| c.allow.write = vec![".".into()]);
            for change in [
                "mkdir tools/file && echo bad > tools/file/run",
                "ln -s ../src/new tools/file",
                "mv src/new tools/file",
            ] {
                let r = sh(&h, &format!("rm tools/file && {change}"));
                assert!(r["rule"] == "protected" || code(&r) > 0, "{way}, {change}: {r}");
                let there = fs::symlink_metadata(f.root().join("tools/file")).unwrap();
                assert!(there.is_file(), "{way}, {change}");
            }
            protected(&h, "fs.remove", json!({"path": "tools/file"}));
            protected(&h, "fs.rename", json!({"from": "tools/file", "to": "src/file"}));
            let r = sh(&h, "echo ran > src/new/run");
            assert_eq!((code(&r), f.read("src/new/run").as_str()), (0, "ran\n"), "{way}: {r}");
        }
    });
}

#[test]
fn missing_hooks_stop_creation_and_staged_apply() {
    each_backend(|backend| {
        let (f, h) = sibling(backend, "../transit/out/hooks");
        let r = sh(
            &h,
            "echo ok > src/ok && mkdir area/transit/out/hooks && echo bad > area/transit/out/hooks/pre-commit",
        );
        if backend == SandboxBackend::Bwrap {
            assert_eq!(r["rule"], "protected", "{r}");
            assert!(!f.root().join("src/ok").exists());
        } else {
            assert!(code(&r) > 0, "{r}");
            assert_eq!(f.read("src/ok"), "ok\n");
        }
        assert!(!f.root().join(OUT).join("hooks").exists());
    });
}

#[test]
fn a_staged_link_cannot_redirect_a_missing_parent_of_sibling_hooks() {
    if let Some(why) = bwrap_problem() {
        return eprintln!("SKIPPED bwrap backend: {why}");
    }
    let (f, h) = sibling(SandboxBackend::Bwrap, "../transit/out/new/hooks");
    let r = sh(
        &h,
        "mkdir src/hooks && echo bad > src/hooks/pre-commit && ln -s ../../../src area/transit/out/new",
    );
    assert_eq!(r["rule"], "protected", "{r}");
    assert!(!f.root().join(OUT).join("new").is_symlink());
    assert!(!f.root().join("src/hooks").exists());
}

#[test]
fn sibling_hooks_are_protected_from_all_fs_mutations() {
    for backend in [SandboxBackend::Landlock, SandboxBackend::Bwrap] {
        let (f, h) = sibling(backend, "../transit/out");
        let hook = "area/transit/out/pre-commit";
        fs::write(f.root().join(hook), "original").unwrap();
        protected(&h, "fs.write", json!({"path": hook, "content": "bad"}));
        protected(&h, "fs.rename", json!({"from": "src/a.txt", "to": hook}));
        protected(&h, "fs.rename", json!({"from": hook, "to": "src/stolen"}));
        protected(&h, "fs.remove", json!({"path": hook}));
        assert_eq!(f.read(hook), "original");
        assert_eq!(f.read("src/a.txt"), "source\n");
    }
}

#[test]
fn a_worktree_in_an_external_read_root_protects_includes_and_their_hooks() {
    each_backend(|backend| {
        let f = Fixture::new();
        symlink(f.outside(), f.root().join("deps")).unwrap();
        fs::create_dir_all(f.outside().join("vendor")).unwrap();
        fs::create_dir_all(f.outside().join("main/worktrees/w")).unwrap();
        fs::write(f.outside().join("vendor/.git"), "gitdir: ../main/worktrees/w\n").unwrap();
        fs::write(f.outside().join("main/worktrees/w/commondir"), "../..\n").unwrap();
        let h = host(f.root(), backend, |c| {
            c.allow.read = vec![".".into(), "deps".into()];
            c.allow.write = vec!["src".into()];
        });
        let cfg = f.root().join("src/included");
        call_tool(&h, "fs.write", json!({"path": "src/included", "content": "[core]\n"})).unwrap();
        // The user adds an include between calls.
        fs::write(f.outside().join("main/config"), format!("[include]\n path = {}\n", cfg.display()))
            .unwrap();
        fs::write(&cfg, format!("[core]\n hooksPath = {}/src/hooks\n", f.root().display())).unwrap();
        protected(&h, "fs.remove", json!({"path": "src/included"}));
        protected(&h, "fs.write", json!({"path": "src/hooks/pre-commit", "content": "bad"}));
        for script in ["echo bad > src/included", "mkdir src/hooks"] {
            let r = sh(&h, script);
            assert_ne!(code(&r), 0, "{r}");
        }
        assert!(f.read("src/included").starts_with("[core]"));
        assert!(!f.root().join("src/hooks").exists());
    });
}

#[test]
fn the_search_limit_reports_once_and_keeps_nearby_repositories() {
    let f = Fixture::new();
    fs::create_dir(f.root().join("vendor")).unwrap();
    fs::create_dir(f.root().join("vendor/.git")).unwrap();
    fs::write(f.root().join("vendor/.git/config"), "[core]\n hooksPath = ../src/hooks\n").unwrap();
    for i in 0..50 {
        fs::create_dir(f.outside().join(format!("d{i}"))).unwrap();
    }
    let available = working_backends();
    for backend in [SandboxBackend::Bwrap, SandboxBackend::Landlock] {
        let h = host(f.root(), backend, |c| {
            c.allow.read.push(f.outside().to_string_lossy().into_owned());
            c.allow.write = vec!["src".into()];
        })
        .with_scan_entries(20);
        assert!(h.take_git_warning().is_none());
        call_tool(&h, "fs.write", json!({"path":"src/a.txt","content":"changed"})).unwrap();
        let warning = h.take_git_warning().expect("a notice at the limit");
        assert!(warning.contains(f.outside().to_str().unwrap()), "{warning}");
        protected(&h, "fs.write", json!({"path":"src/hooks/pre-commit","content":"bad"}));
        if available.contains(&backend) {
            // Landlock can write an existing file in a directory that also holds protected paths.
            let r = sh(&h, "echo ran > src/a.txt");
            assert_eq!(code(&r), 0, "{r}");
            assert_eq!(f.read("src/a.txt"), "ran\n");
        }
        assert!(h.take_git_warning().is_none());
    }
}

/// Both are a reason to look for oneself.
#[test]
fn the_search_limit_does_not_hide_a_closed_directory() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let f = Fixture::new();
    for i in 0..50 {
        fs::create_dir(f.outside().join(format!("d{i}"))).unwrap();
    }
    let locked = f.root().join("locked");
    fs::create_dir(&locked).unwrap();
    set_mode(&locked, 0o000);
    let outside = f.outside().to_string_lossy().into_owned();
    let h = host(f.root(), SandboxBackend::Bwrap, |c| c.allow.read.push(outside)).with_scan_entries(20);
    let result = call_tool(&h, "fs.write", json!({"path":"src/a.txt","content":"changed"}));
    set_mode(&locked, 0o755);
    result.unwrap();
    let notice = h.take_git_warning().unwrap();
    assert!(notice.contains("reached 20 entries") && notice.contains("locked"), "{notice}");
}

fn set_mode(path: &std::path::Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn an_unreadable_directory_does_not_stop_writes() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let f = Fixture::new();
    fs::create_dir_all(f.root().join("data/pg")).unwrap();
    let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
    let locked = f.root().join("data/pg");
    set_mode(&locked, 0o000);
    let result = call_tool(&h, "fs.write", json!({"path":"src/a.txt","content":"changed"}));
    let ran = bwrap_problem().is_none().then(|| sh(&h, "echo ran > src/ran"));
    set_mode(&locked, 0o755);
    result.unwrap();
    assert!(h.take_git_warning().is_some_and(|notice| notice.contains("data/pg")));
    assert_eq!(f.read("src/a.txt"), "changed");
    if let Some(r) = ran {
        assert_eq!(code(&r), 0, "{r}");
        assert_eq!(f.read("src/ran"), "ran\n");
    }
}

/// In a home directory, for one, there are many of them.
#[test]
fn a_closed_directory_outside_the_project_is_not_reported() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    each_backend(|backend| {
        let f = Fixture::new();
        let locked = f.outside().join("locked");
        fs::create_dir(&locked).unwrap();
        set_mode(&locked, 0o000);
        let outside = f.outside().to_string_lossy().into_owned();
        let h = host(f.root(), backend, |c| c.allow.read.push(outside.clone()));
        let r = sh(&h, "echo ran > src/ran");
        set_mode(&locked, 0o755);
        assert_eq!(code(&r), 0, "{r}");
        assert_eq!(h.take_git_warning(), None);
    });
}

/// Its owner can open it while the task goes on. The repository in it was not known before.
#[test]
fn a_directory_that_is_open_again_is_searched() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    each_backend(|backend| {
        let f = Fixture::new();
        for dir in ["libs/theirs/.git", "tools/theirs"] {
            fs::create_dir_all(f.root().join(dir)).unwrap();
        }
        let settings = "[core]\n hooksPath = ../../tools/theirs\n";
        fs::write(f.root().join("libs/theirs/.git/config"), settings).unwrap();
        let libs = f.root().join("libs");
        for closed in [0o000, 0o600, 0o300] {
            let h = host(f.root(), backend, |c| c.allow.write = vec!["src".into(), "tools".into()]);
            set_mode(&libs, closed);
            let r = sh(&h, "echo ran > src/ran");
            let notice = h.take_git_warning();
            sh(&h, "true");
            let again = h.take_git_warning();
            set_mode(&libs, 0o755);
            assert_eq!(code(&r) == 0, backend == SandboxBackend::Bwrap, "{closed:o}: {r}");
            assert!(notice.as_ref().is_some_and(|notice| notice.contains("libs")), "{closed:o}: {notice:?}");
            assert_eq!(again, None, "{closed:o}");
            let r = sh(&h, "echo ran > src/ran");
            assert_eq!(code(&r), 0, "{closed:o}: {r}");
            protected(&h, "fs.write", json!({"path":"tools/theirs/pre-commit","content":"bad"}));
            assert_eq!(h.take_git_warning(), None);
        }
    });
}

/// Each of them can hide a repository. The file system decides which one the search meets first.
#[test]
fn one_directory_that_is_open_again_is_enough_for_a_new_search() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let f = Fixture::new();
    let names = ["one", "two"];
    for name in names {
        fs::create_dir_all(f.root().join(name).join("repo/.git")).unwrap();
        fs::create_dir_all(f.root().join("tools").join(name)).unwrap();
        let settings = format!("[core]\n hooksPath = ../../tools/{name}\n");
        fs::write(f.root().join(name).join("repo/.git/config"), settings).unwrap();
    }
    let mode = |name: &str, mode: u32| set_mode(&f.root().join(name), mode);
    for open in names {
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
        for name in names {
            mode(name, 0o000);
        }
        let first = call_tool(&h, "fs.write", json!({"path":"src/a.txt","content":"free"}));
        mode(open, 0o755);
        let hook = format!("tools/{open}/pre-commit");
        let planted = call_tool(&h, "fs.write", json!({"path":hook,"content":"bad"}));
        for name in names {
            mode(name, 0o755);
        }
        first.unwrap();
        assert!(planted.is_err() && !f.root().join(&hook).exists(), "{open}: {planted:?}");
    }
}

/// The one that is open again can hold so much that the new search stops before it gets to the other.
#[test]
fn a_new_search_that_stops_early_forgets_no_closed_directory() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    each_backend(|backend| {
        let f = Fixture::new();
        for dir in ["big", "deep/down/libs/theirs/.git", "tools/theirs"] {
            fs::create_dir_all(f.root().join(dir)).unwrap();
        }
        for i in 0..100 {
            fs::write(f.root().join(format!("big/{i}")), "").unwrap();
        }
        let settings = "[core]\n hooksPath = ../../../../tools/theirs\n";
        fs::write(f.root().join("deep/down/libs/theirs/.git/config"), settings).unwrap();
        let (big, libs) = (f.root().join("big"), f.root().join("deep/down/libs"));
        let h = host(f.root(), backend, |c| c.allow.write = vec!["src".into(), "tools".into()])
            .with_scan_entries(50);
        set_mode(&big, 0o000);
        set_mode(&libs, 0o000);
        sh(&h, "true");
        let first = h.take_git_warning();
        set_mode(&big, 0o755);
        let r = sh(&h, "true");
        let second = h.take_git_warning();
        set_mode(&libs, 0o755);
        assert!(first.as_ref().is_some_and(|notice| !notice.contains("reached")), "{first:?}");
        assert!(second.as_ref().is_some_and(|notice| notice.contains("reached 50 entries")), "{second:?}");
        assert!(second.as_ref().is_some_and(|notice| notice.contains("libs")), "{second:?}");
        assert_eq!(code(&r) == 0, backend == SandboxBackend::Bwrap, "{r}");
        protected(&h, "fs.write", json!({"path":"tools/theirs/pre-commit","content":"bad"}));
    });
}

/// Another directory can have been closed since the first search.
#[test]
fn a_new_search_forgets_no_repository() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let f = Fixture::new();
    for dir in ["libs/theirs/.git", "tools/theirs", "shut"] {
        fs::create_dir_all(f.root().join(dir)).unwrap();
    }
    let settings = "[core]\n hooksPath = ../../tools/theirs\n";
    fs::write(f.root().join("libs/theirs/.git/config"), settings).unwrap();
    let (libs, shut) = (f.root().join("libs"), f.root().join("shut"));
    let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
    set_mode(&shut, 0o000);
    let first = call_tool(&h, "fs.write", json!({"path":"src/a.txt","content":"free"}));
    set_mode(&shut, 0o755);
    set_mode(&libs, 0o000);
    let planted = call_tool(&h, "fs.write", json!({"path":"tools/theirs/pre-commit","content":"bad"}));
    set_mode(&libs, 0o755);
    first.unwrap();
    assert!(format!("{planted:?}").contains("libs is closed to its owner"), "{planted:?}");
}

/// The link leads in a circle now. After the move it would lead into a directory that a program can open.
#[test]
fn a_repository_cannot_move_to_where_its_hook_leads_into_a_closed_directory() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let f = Fixture::new();
    for dir in ["a/repo/.git/hooks", "a/tools", "b/tools"] {
        fs::create_dir_all(f.root().join(dir)).unwrap();
    }
    symlink("../../../tools/check", f.root().join("a/repo/.git/hooks/pre-commit")).unwrap();
    symlink("check", f.root().join("a/tools/check")).unwrap();
    let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
    let tools = f.root().join("b/tools");
    set_mode(&tools, 0o600);
    let moved = call_tool(&h, "fs.rename", json!({"from":"a/repo","to":"b/repo"}));
    set_mode(&tools, 0o755);
    assert!(format!("{moved:?}").contains("would change an external path"), "{moved:?}");
    call_tool(&h, "fs.rename", json!({"from":"a/repo","to":"a/moved"})).unwrap();
}

/// Landlock does not keep a program from changing the mode of what belongs to the user. It could close what
/// ader has to read, plant a hook in the next call and open it again.
#[test]
fn a_program_cannot_hide_from_ader_where_the_hooks_are() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    // With 600 its names can be read, but nobody gets into a directory.
    let cases = [
        (".git", "000", "."),
        (".git", "600", "."),
        (".git/config", "000", "."),
        ("conf/git", "000", "."),
        ("libs", "000", "."),
        ("libs", "600", "."),
        ("libs", "600", "tools"),
        ("libs/theirs", "600", "."),
        ("libs/theirs/.git/config", "000", "."),
    ];
    each_backend(|backend| {
        for (closed, shut, write) in cases {
            let f = Fixture::new();
            for dir in ["conf", "libs/theirs/.git", "tools/ours", "tools/theirs"] {
                fs::create_dir_all(f.root().join(dir)).unwrap();
            }
            fs::write(f.root().join(".git/config"), "[include]\n path = ../conf/git\n").unwrap();
            fs::write(f.root().join("conf/git"), "[core]\n hooksPath = tools/ours\n").unwrap();
            let theirs = "[core]\n hooksPath = ../../tools/theirs\n";
            fs::write(f.root().join("libs/theirs/.git/config"), theirs).unwrap();
            let theirs = closed.starts_with("libs");
            let hook = if theirs { "tools/theirs/pre-commit" } else { "tools/ours/pre-commit" };
            // Each prompt has a host of its own, which looks for the repositories again.
            let new = || host(f.root(), backend, |c| c.allow.write = vec![write.into()]);
            let h = new();
            let mode = fs::metadata(f.root().join(closed)).unwrap().permissions();
            let r = sh(&h, &format!("chmod {shut} {closed}"));
            let now = fs::metadata(f.root().join(closed)).unwrap().permissions();
            assert_eq!(now != mode, backend == SandboxBackend::Landlock, "{closed} {shut} {write}: {r}");
            for h in [h, new()] {
                let r = sh(&h, &format!("chmod 755 {closed}; echo bad > {hook}"));
                assert_ne!(code(&r), 0, "{closed} {shut} {write}: {r}");
                if backend == SandboxBackend::Landlock {
                    assert!(r["violation"].as_str().is_some_and(|why| why.contains(closed)), "{closed}: {r}");
                }
                assert!(!f.root().join(hook).exists(), "{closed} {shut} {write}: {r}");
            }
            fs::set_permissions(f.root().join(closed), mode).unwrap();
            protected(&new(), "fs.write", json!({"path":hook,"content":"bad"}));
        }
    });
}

/// The search for repositories does not know this one. The walk before each program finds it.
#[test]
fn closed_settings_of_a_repository_that_came_later_stop_a_program() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    each_backend(|backend| {
        let f = Fixture::new();
        fs::create_dir(f.root().join("tools")).unwrap();
        let h = host(f.root(), backend, |_| {});
        let r = sh(&h, "echo ran > tools/ran");
        assert_eq!(code(&r), 0, "{r}");
        let config = f.root().join("late/.git/config");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "[core]\n hooksPath = ../tools\n").unwrap();
        set_mode(&config, 0o000);
        let r = sh(&h, "echo bad > tools/pre-commit");
        set_mode(&config, 0o644);
        assert_eq!(r["rule"], "sandbox", "{r}");
        assert!(r["violation"].as_str().unwrap().contains("late/.git/config"), "{r}");
        assert!(!f.root().join("tools/pre-commit").exists());
    });
}

/// The message says what to open.
#[test]
fn settings_of_git_that_their_owner_cannot_read_stop_every_change() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let (f, h) = sibling(SandboxBackend::Auto, "../transit/out");
    let config = f.root().join("area/vendor/.git/config");
    set_mode(&config, 0o000);
    let write = json!({"path":"src/a.txt","content":"changed"});
    let e = call_tool(&h, "fs.write", write.clone()).unwrap_err();
    assert_eq!(e.fields["rule"], "sandbox", "{e:?}");
    assert!(e.message.contains("area/vendor/.git/config"), "{e:?}");
    set_mode(&config, 0o644);
    call_tool(&h, "fs.write", write).unwrap();
}

#[test]
fn a_searchable_directory_without_list_permission_still_protects_its_hooks() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let (f, h) = sibling(SandboxBackend::Auto, "../transit/out");
    let dir = f.root().join("area/vendor");
    let mode = fs::metadata(&dir).unwrap().permissions();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o100)).unwrap();
    let result = call_tool(&h, "fs.write", json!({"path":"area/transit/out/pre-commit","content":"bad"}));
    fs::set_permissions(&dir, mode).unwrap();
    assert_eq!(result.unwrap_err().fields["rule"], "protected");
}

#[test]
fn a_known_hooks_path_is_reread_and_a_new_ancestor_repository_is_checked() {
    let (f, h) = sibling(SandboxBackend::Auto, "../transit/out");
    let write = json!({"path":"src/dir/hook","content":"allowed"});
    call_tool(&h, "fs.write", write.clone()).unwrap();
    let cfg = f.root().join("area/vendor/.git/config");
    fs::write(&cfg, "[core]\n hooksPath = ../../src/dir\n").unwrap();
    protected(&h, "fs.write", write.clone());
    fs::write(&cfg, "[core]\n").unwrap();
    call_tool(&h, "fs.write", write.clone()).unwrap();
    fs::create_dir(f.root().join("src/.git")).unwrap();
    fs::write(f.root().join("src/.git/config"), "[core]\n hooksPath = dir\n").unwrap();
    protected(&h, "fs.write", write);
}

#[test]
fn a_large_config_is_still_checked_past_one_mib() {
    let (f, h) = sibling(SandboxBackend::Auto, "../transit/out");
    let config = format!("#{}\n[core]\n hooksPath = ../transit/out\n", "x".repeat(1 << 20));
    fs::write(f.root().join("area/vendor/.git/config"), config).unwrap();
    protected(&h, "fs.write", json!({"path": "area/transit/out/pre-commit", "content":"bad"}));
}

#[test]
fn a_git_config_over_the_text_limit_cannot_hide_a_hook_setting() {
    let (f, h) = sibling(SandboxBackend::Auto, "../transit/out");
    let config = format!("#{}\n[core]\n hooksPath = ../transit/out\n", "x".repeat(16 << 20));
    fs::write(f.root().join("area/vendor/.git/config"), config).unwrap();
    let args = json!({"path": "area/transit/out/pre-commit", "content": "bad"});
    let e = call_tool(&h, "fs.write", args).unwrap_err();
    assert_eq!(e.name, "Violation", "{e:?}");
    assert_eq!(e.fields["rule"], "sandbox", "{e:?}");
    assert!(!f.root().join(OUT).join("pre-commit").exists());
}

#[test]
fn a_repository_cannot_move_to_different_external_hooks_or_includes() {
    for setting in ["[core]\n hooksPath = ../hooks", "[include]\n path = ../../config"] {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("vendor/.git")).unwrap();
        fs::write(f.root().join("vendor/.git/config"), setting).unwrap();
        let h = host(f.root(), SandboxBackend::Auto, |_| {});
        call_tool(&h, "fs.write", json!({"path":"out/hooks/pre-commit","content":"bad"})).unwrap();
        protected(&h, "fs.rename", json!({"from":"vendor","to":"out/vendor"}));
        assert!(f.root().join("vendor/.git").is_dir());
    }
}

#[test]
fn a_safe_repository_move_updates_which_config_is_read_next() {
    let f = Fixture::new();
    fs::create_dir_all(f.root().join("vendor/.git")).unwrap();
    fs::write(f.root().join("vendor/.git/config"), "[core]\n").unwrap();
    let h = host(f.root(), SandboxBackend::Auto, |_| {});
    call_tool(&h, "fs.rename", json!({"from":"vendor","to":"out/vendor"})).unwrap();
    fs::write(f.root().join("out/vendor/.git/config"), "[core]\n hooksPath = hooks\n").unwrap();
    protected(&h, "fs.write", json!({"path":"out/vendor/hooks/pre-commit","content":"bad"}));
    fs::write(f.root().join("out/vendor/.git/config"), "[core]\n hooksPath = ../../src/dir\n").unwrap();
    protected(&h, "fs.write", json!({"path":"src/dir/hook","content":"bad"}));
}

#[test]
fn a_move_checks_links_that_travel_with_the_repository() {
    let f = Fixture::new();
    fs::create_dir_all(f.root().join("vendor/.git")).unwrap();
    fs::write(f.root().join("vendor/.git/config"), "[core]\n hooksPath = link/hooks\n").unwrap();
    symlink("../src", f.root().join("vendor/link")).unwrap();
    let h = host(f.root(), SandboxBackend::Auto, |_| {});
    call_tool(&h, "fs.rename", json!({"from":"vendor","to":"renamed"})).unwrap();
    protected(&h, "fs.rename", json!({"from":"renamed","to":"out/renamed"}));
    protected(&h, "fs.remove", json!({"path":"renamed/link"}));
}

/// Also one to a directory: it can lead to a file afterwards.
#[test]
fn a_move_counts_the_links_in_the_hooks_of_the_repository() {
    for to in ["../../../src/a.txt", "../../../src"] {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("vendor/.git/hooks")).unwrap();
        symlink(to, f.root().join("vendor/.git/hooks/check")).unwrap();
        let h = host(f.root(), SandboxBackend::Auto, |_| {});
        protected(&h, "fs.rename", json!({"from":"vendor","to":"out/vendor"}));
    }
}

#[test]
fn moving_a_repository_cannot_leave_its_absolute_hooks_path_behind() {
    // The second one only leads through the repository.
    for hooks in ["vendor/hooks", "vendor/../hooks"] {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("vendor/.git")).unwrap();
        let hooks = f.root().join(hooks);
        fs::write(f.root().join("vendor/.git/config"), format!("[core]\n hooksPath = {}\n", hooks.display()))
            .unwrap();
        let h = host(f.root(), SandboxBackend::Auto, |_| {});
        protected(&h, "fs.rename", json!({"from":"vendor","to":"renamed"}));
    }
}

fn link_fixture(backend: SandboxBackend, prefix: &str, include: bool) -> (Fixture, ToolHost) {
    let f = Fixture::new();
    fs::create_dir_all(f.root().join("real/free")).unwrap();
    fs::create_dir_all(f.root().join("real/hooks")).unwrap();
    fs::create_dir_all(f.root().join("sub")).unwrap();
    symlink("real", f.root().join("middle")).unwrap();
    let dest = if prefix.is_empty() { "middle" } else { "../middle" };
    symlink(dest, f.root().join(format!("{prefix}link"))).unwrap();
    let setting = if include {
        format!("[include]\n path = ../{prefix}link/settings\n")
    } else {
        format!("[core]\n hooksPath = {prefix}link/hooks\n")
    };
    fs::write(f.root().join(".git/config"), setting).unwrap();
    let h = host(f.root(), backend, |_| {});
    (f, h)
}

#[test]
fn fs_protects_every_link_to_hooks_and_includes() {
    for include in [false, true] {
        let (_f, h) = link_fixture(SandboxBackend::Auto, "sub/", include);
        for link in ["sub/link", "middle"] {
            protected(&h, "fs.rename", json!({"from":link, "to":"moved"}));
            protected(&h, "fs.remove", json!({"path":link}));
        }
        protected(&h, "fs.rename", json!({"from":"sub","to":"moved"}));
        call_tool(&h, "fs.write", json!({"path":"sub/link/free/ok","content":"ok"})).unwrap();
    }
}

fn protected_links(backend: SandboxBackend) {
    for prefix in ["sub/", ""] {
        for include in [false, true] {
            let (f, h) = link_fixture(backend, prefix, include);
            let r = sh(&h, "echo ok > real/free/file");
            assert_eq!(code(&r), 0, "{r}");
            assert_eq!(f.read("real/free/file"), "ok\n");
            let cd = if prefix.is_empty() { "" } else { "cd sub && " };
            let r =
                sh(&h, &format!("{cd}rm link && mkdir -p link/hooks && echo bad > link/hooks/pre-commit"));
            assert_ne!(code(&r), 0, "{r}");
            assert!(f.root().join(format!("{prefix}link")).is_symlink(), "{r}");
            assert!(!f.root().join("real/hooks/pre-commit").exists());
        }
    }
}

#[test]
fn landlock_protects_hook_and_include_links() {
    if landlock_problem().is_none() {
        protected_links(SandboxBackend::Landlock);
    }
}

#[test]
fn bwrap_protects_hook_and_include_links() {
    if bwrap_problem().is_none() {
        protected_links(SandboxBackend::Bwrap);
    }
}

/// `out/step/../hooks` is wherever the parent of `out/step` is, so a link in its place would send Git to other
/// hooks (#84).
#[test]
fn a_directory_that_a_git_path_only_leads_through_keeps_its_place_and_stays_writable() {
    let all = &["."][..];
    let some = &["out", "src"][..];
    let settings = [
        (".git/config", "[core]\n hooksPath = out/step/../hooks\n", all),
        (".git/config", "[include]\n path = ../out/step/../settings\n", all),
        ("vendor/.git/config", "[core]\n hooksPath = ../out/step/../hooks\n", all),
        // Nobody can write in the repository or in the hooks: only the way there can be changed.
        ("vendor/.git/config", "[core]\n hooksPath = ../out/step/../../.git/hooks\n", some),
        (".git/config", "[core]\n hooksPath = out/step/../../.git/hooks\n", some),
    ];
    each_backend(|backend| {
        for (config, setting, write) in settings {
            let f = Fixture::new();
            for dir in ["out/step", "src/x", "vendor/.git"] {
                fs::create_dir_all(f.root().join(dir)).unwrap();
            }
            fs::write(f.root().join("vendor/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
            fs::write(f.root().join(config), setting).unwrap();
            symlink("x", f.root().join("src/link")).unwrap();
            let h =
                host(f.root(), backend, |c| c.allow.write = write.iter().map(ToString::to_string).collect());
            let step = f.root().join("out/step");

            let r = sh(&h, "echo ok > out/step/file");
            assert_eq!(code(&r), 0, "{setting}: {r}");
            assert_eq!(f.read("out/step/file"), "ok\n");
            for script in
                ["rm -r out/step", "mv out/step src/old", "rm -r out/step && ln -s ../src/x out/step"]
            {
                let r = sh(&h, script);
                assert_ne!(code(&r), 0, "{setting}, {script}: {r}");
                assert!(step.is_dir() && !step.is_symlink(), "{setting}, {script}");
            }
            protected(&h, "fs.remove", json!({"path": "out/step"}));
            protected(&h, "fs.rename", json!({"from": "out/step", "to": "src/old"}));

            // Where there is none yet, a link would do the same.
            fs::remove_dir_all(&step).unwrap();
            let r = sh(&h, "ln -s ../src/x out/step");
            assert_ne!(code(&r), 0, "{setting}: {r}");
            protected(&h, "fs.rename", json!({"from": "src/link", "to": "out/step"}));
            assert!(!step.is_symlink(), "{setting}");
        }
    });
}

/// The user's global configuration counts for every repository.
#[test]
fn what_the_global_git_configuration_leads_through_is_kept_too() {
    let f = Fixture::new();
    fs::create_dir_all(f.root().join("out/step")).unwrap();
    let global = f.outside().join("gitconfig");
    fs::write(&global, format!("[include]\n path = {}/out/step/../settings\n", f.root().display())).unwrap();
    let script = "
        await tools.fs.write({path: 'out/step/file', content: 'ok'});
        const refused = [() => tools.fs.rename({from: 'out/step', to: 'out/other'}),
                         () => tools.fs.write({path: 'out/settings', content: '[core]'})];
        for (const change of refused) try { await change() } catch (e) {}";
    let out = task::run(f.root(), f.outside(), &[script], |cmd| {
        cmd.env("GIT_CONFIG_GLOBAL", &global);
    });
    assert_eq!(task::events(&out, "script_end")[0]["ok"], true, "{out:?}");
    assert_eq!(f.read("out/step/file"), "ok");
    assert!(!f.root().join("out/settings").exists(), "{out:?}");
}

/// The usual settings lead out of the repository itself. Its `.git` keeps it in its place already.
#[test]
fn a_repository_whose_git_paths_lead_out_of_it_can_change_like_any_other() {
    each_backend(|backend| {
        let f = Fixture::new();
        // Hooks and settings beside `.git`, a submodule, and a worktree beside the main one.
        for dir in
            ["vendor/.git", ".git/modules/sub", "libs/sub/src", "main/.git/worktrees/topic", "topic/src"]
        {
            fs::create_dir_all(f.root().join(dir)).unwrap();
        }
        for (file, text) in [
            ("vendor/.git/HEAD", "ref: refs/heads/main\n"),
            ("vendor/.git/config", "[core]\n hooksPath = ../.githooks\n[include]\n path = ../.gitconfig\n"),
            ("libs/sub/.git", "gitdir: ../../.git/modules/sub\n"),
            ("main/.git/worktrees/topic/commondir", "../..\n"),
            ("topic/.git", "gitdir: ../main/.git/worktrees/topic\n"),
        ] {
            fs::write(f.root().join(file), text).unwrap();
        }
        let h = host(f.root(), backend, |_| {});
        for dir in ["vendor", "libs", "libs/sub", "main", "topic"] {
            let r = sh(&h, &format!("chmod 750 {dir}"));
            assert_eq!(code(&r), 0, "{dir}: {r}");
            let mode = fs::metadata(f.root().join(dir)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o750, "{dir}");
        }
        let r = sh(&h, "for d in libs/sub topic; do echo ok > $d/src/file; done");
        assert_eq!(code(&r), 0, "{r}");
        assert_eq!(f.read("libs/sub/src/file") + &f.read("topic/src/file"), "ok\nok\n");
    });
}

#[cfg(target_os = "linux")]
mod searches {
    use std::mem::MaybeUninit;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use ader_engine::{CallContext, Host};
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};

    use super::*;

    #[test]
    fn three_hundred_writes_open_an_unrelated_directory_once() {
        let f = Fixture::new();
        let fd = inotify::init(CreateFlags::NONBLOCK).unwrap();
        // Alternate open/close events so that the kernel cannot coalesce repeated opens.
        inotify::add_watch(&fd, f.root().join("target"), WatchFlags::OPEN | WatchFlags::CLOSE_NOWRITE)
            .unwrap();
        let mut buf = [MaybeUninit::uninit(); 512];
        let mut events = inotify::Reader::new(fd, &mut buf);
        let h = host(f.root(), SandboxBackend::Auto, |_| {});
        call_tool(&h, "fs.read", json!({"path":"src/a.txt"})).unwrap();
        assert_eq!(events.next().unwrap_err(), rustix::io::Errno::AGAIN);
        for i in 0..300 {
            call_tool(&h, "fs.write", json!({"path":format!("src/f{i}"),"content":"x"})).unwrap();
        }
        let mut count = 0;
        while let Ok(event) = events.next() {
            if event.events().contains(ReadFlags::OPEN) {
                count += 1;
            }
        }
        assert_eq!(count, 1);
    }

    #[test]
    fn a_cancel_during_search_stops_before_the_last_directory_and_allows_a_retry() {
        // On a busy machine this thread may get to cancel only when the search is over. That says nothing.
        assert!((0..20).any(|_| cancel_stops_the_search()), "each search went on to the last directory");
    }

    fn cancel_stops_the_search() -> bool {
        let f = Fixture::new();
        let start = f.root().join("target");
        let end = start.join("deep/repo");
        fs::create_dir_all(&end).unwrap();
        for i in 0..2000 {
            fs::create_dir(start.join(format!("d{i}"))).unwrap();
        }
        let fd = inotify::init(CreateFlags::NONBLOCK).unwrap();
        let first = inotify::add_watch(&fd, &start, WatchFlags::OPEN).unwrap();
        let last = inotify::add_watch(&fd, &end, WatchFlags::OPEN).unwrap();
        let mut buf = [MaybeUninit::uninit(); 512];
        let mut events = inotify::Reader::new(fd, &mut buf);
        let h = host(f.root(), SandboxBackend::Auto, |_| {});
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(30);
        let write = json!({"path":"src/dir/a","content":"bad"});
        let stopped = std::thread::scope(|s| {
            let call = s.spawn(|| h.call("fs.write", write.clone(), &CallContext::new(deadline, &cancel)));
            let event = loop {
                if let Ok(e) = events.next() {
                    break e;
                }
                if call.is_finished() {
                    return false;
                }
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            };
            assert_eq!(event.wd(), first);
            cancel.store(true, Ordering::SeqCst);
            call.join().unwrap().is_err()
        });
        while let Ok(event) = events.next() {
            if event.wd() == last {
                return false;
            }
        }
        if !stopped {
            return false;
        }
        assert!(!f.root().join("src/dir/a").exists());
        fs::create_dir(end.join(".git")).unwrap();
        fs::write(end.join(".git/config"), "[core]\n hooksPath = ../../../src/dir\n").unwrap();
        protected(&h, "fs.write", write);
        true
    }
}

/// Keep all writes (including audit and state) in a temporary project. Only search the given
/// tree through an additional read root.
#[test]
#[ignore = "set ADER_SCAN_TREE to a large checkout to measure the cost of discovery"]
fn measure_repository_search() {
    use std::time::Instant;

    let tree = std::env::var("ADER_SCAN_TREE").unwrap();
    let project = tempfile::tempdir().unwrap();
    let task = || host(project.path(), SandboxBackend::Auto, |c| c.allow.read.push(tree.clone()));
    let start = Instant::now();
    let h = task();
    eprintln!("host setup {:?}", start.elapsed());
    let write = |h: &ToolHost| {
        let start = Instant::now();
        call_tool(h, "fs.write", json!({"path": "out", "content": "ok"})).unwrap();
        assert!(h.take_git_warning().is_none());
        start.elapsed()
    };
    eprintln!("first write {:?}", write(&h));
    let mut warm = (0..9).map(|_| write(&task())).collect::<Vec<_>>();
    warm.sort();
    eprintln!("warm new task median {:?} of {warm:?}", warm[4]);
    let mut subsequent = (0..9).map(|_| write(&h)).collect::<Vec<_>>();
    subsequent.sort();
    eprintln!("same task median {:?} of {subsequent:?}", subsequent[4]);
}

#[test]
fn all_of_this_holds_when_programs_may_commit() {
    if std::env::var_os("ADER_TEST_COMMITS").is_some() {
        return;
    }
    let again =
        Command::new(std::env::current_exe().unwrap()).env("ADER_TEST_COMMITS", "1").output().unwrap();
    assert!(again.status.success(), "{}", String::from_utf8_lossy(&again.stdout));
}
