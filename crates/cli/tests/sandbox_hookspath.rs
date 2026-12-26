//! A repository outside allow.write can put its hooks or an included config inside it (#28).

mod common;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

use ader_config::SandboxBackend;
use ader_tools::ToolHost;
use common::*;
use serde_json::{json, Value};

const OUT: &str = "area/transit/out";

fn sibling(backend: SandboxBackend, hooks: &str) -> (Fixture, ToolHost) {
    let f = Fixture::new();
    fs::create_dir_all(f.root().join(OUT)).unwrap();
    fs::create_dir_all(f.root().join("area/vendor/.git")).unwrap();
    fs::write(f.root().join("area/vendor/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(f.root().join("area/vendor/.git/config"), format!("[core]\n\thooksPath = {hooks}\n")).unwrap();
    // The host checks the whole project even when the program cannot read the repository.
    let h = host(f.root(), backend, |c| {
        c.allow.read = vec![OUT.into(), "src".into()];
        c.allow.write = c.allow.read.clone();
    });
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
fn an_incomplete_repository_search_refuses_exec_before_the_program_runs() {
    each_backend(|backend| {
        let (f, h) = sibling(backend, "../transit/out");
        for i in 0..30 {
            fs::create_dir(f.root().join(format!("area/d{i}"))).unwrap();
        }
        let h = h.with_scan_entries(10);
        let r = sh(&h, "echo ran > src/ran");
        assert_eq!(r["rule"], "sandbox", "{r}");
        assert!(!f.root().join("src/ran").exists());
    });
}

#[test]
fn an_unreadable_sibling_refuses_fs_mutations_until_the_search_can_finish() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let (f, h) = sibling(SandboxBackend::Auto, "../transit/out");
    let vendor = f.root().join("area/vendor");
    fs::set_permissions(&vendor, fs::Permissions::from_mode(0o000)).unwrap();
    let args = json!({"path": "src/a.txt", "content": "changed"});
    let result = call_tool(&h, "fs.write", args.clone());
    fs::set_permissions(&vendor, fs::Permissions::from_mode(0o755)).unwrap();
    let e = result.unwrap_err();
    assert_eq!(e.name, "Violation", "{e:?}");
    assert_eq!(e.fields["rule"], "sandbox", "{e:?}");
    assert_eq!(f.read("src/a.txt"), "source\n");
    call_tool(&h, "fs.write", args).unwrap();
    assert_eq!(f.read("src/a.txt"), "changed");
}

#[test]
fn a_git_config_over_the_text_limit_cannot_hide_a_hook_setting() {
    let (f, h) = sibling(SandboxBackend::Auto, "../transit/out");
    let config = format!("#{}\n[core]\n hooksPath = ../transit/out\n", "x".repeat(1 << 20));
    fs::write(f.root().join("area/vendor/.git/config"), config).unwrap();
    let args = json!({"path": "area/transit/out/pre-commit", "content": "bad"});
    let e = call_tool(&h, "fs.write", args).unwrap_err();
    assert_eq!(e.name, "Violation", "{e:?}");
    assert_eq!(e.fields["rule"], "sandbox", "{e:?}");
    assert!(!f.root().join(OUT).join("pre-commit").exists());
}

/// Keep all writes (including audit and state) in a temporary project. Only search the given
/// tree through an additional read root.
#[test]
#[ignore = "set ADER_SCAN_TREE to a large checkout to measure the cost of discovery"]
fn measure_repository_search() {
    use std::time::Instant;

    let tree = std::env::var("ADER_SCAN_TREE").unwrap();
    let project = tempfile::tempdir().unwrap();
    let start = Instant::now();
    let h = host(project.path(), SandboxBackend::Auto, |c| c.allow.read.push(tree));
    eprintln!("host setup {:?}", start.elapsed());
    let write = || {
        let start = Instant::now();
        call_tool(&h, "fs.write", json!({"path": "out", "content": "ok"})).unwrap();
        start.elapsed()
    };
    eprintln!("first write {:?}", write());
    let mut warm = (0..9).map(|_| write()).collect::<Vec<_>>();
    warm.sort();
    eprintln!("warm median {:?} of {warm:?}", warm[4]);
}
