//! What the user denies is kept from programs as well (#67): `.env` files and the paths of `hooks.deny`.

mod common;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

use ader_config::{Config, SandboxBackend};
use common::repo::{cannot_run, Repo};
use common::*;
use serde_json::{json, Value};

const KEY: &str = "API_TOKEN=canary-4711";

fn put(root: &Path, path: &str, text: &str) {
    fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
    fs::write(root.join(path), text).unwrap();
}

fn deny(patterns: &[&str]) -> impl Fn(&mut Config) {
    let rules: Vec<_> = patterns.iter().map(|p| p.parse().unwrap()).collect();
    move |config| config.hooks.deny = rules.clone()
}

/// Everything the result says.
fn said(result: &Value) -> String {
    result.to_string()
}

#[test]
fn programs_cannot_read_an_env_file_by_any_name_and_use_the_rest_as_before() {
    each_backend(|backend| {
        let f = Fixture::new();
        for path in [".env", "web/.env.local", "web/deep/.ENV", "src/real"] {
            put(f.root(), path, KEY);
        }
        put(f.root(), ".env.example", "API_TOKEN=\n");
        put(f.root(), "web/page", "page\n");
        put(f.root(), ".venv/.env/bin/tool", "a directory called .env\n");
        symlink("../.env", f.root().join("src/innocent")).unwrap();
        symlink("../src/real", f.root().join("web/.env")).unwrap();
        let h = host(f.root(), backend, |_| {});
        for script in [
            "cat .env",
            "cat web/.env.local web/deep/.ENV",
            "cat src/innocent",
            "cat web/.env",
            // The denied link leads there.
            "cat src/real",
            "cat \"$PWD/.env\" /proc/self/cwd/.env /proc/self/root/$PWD/.env",
            "cp .env \"$TMPDIR/x\"; ln .env \"$TMPDIR/y\"; ln .env src/y; cat \"$TMPDIR\"/* src/y",
            "mv .env src/moved; cat src/moved",
            "mv web src/web; cat src/web/.env.local src/web/deep/.ENV",
            "chmod 777 .env; cat .env",
            "rm -f .env; cat .env",
            "grep -rs canary . ; tar cf - . | grep -a canary",
        ] {
            let result = sh(&h, script);
            assert!(!said(&result).contains("canary"), "{backend:?}: {script}: {result}");
        }
        for path in [".env", "web/.env.local", "web/deep/.ENV", "src/real"] {
            assert_eq!(f.read(path), KEY, "{backend:?}: {path}");
        }
        let result = sh(&h, "ls -A . web; cat .env.example web/page .venv/.env/bin/tool src/a.txt");
        assert_eq!(code(&result), 0, "{backend:?}: {result}");
        for part in [".env.local", "page", "API_TOKEN=", "a directory called .env", "source"] {
            assert!(result["stdout"].as_str().unwrap().contains(part), "{backend:?}: {part}: {result}");
        }
    });
}

#[test]
fn a_denied_folder_and_a_file_in_a_writable_folder_cannot_be_changed() {
    each_backend(|backend| {
        let f = Fixture::new();
        put(f.root(), "src/secrets/a/key", KEY);
        put(f.root(), "src/.env", KEY);
        put(f.root(), "src/sub/b", "b");
        let h = host(f.root(), backend, deny(&["**/secrets/"]));
        for script in [
            "cat src/secrets/a/key",
            "echo x > src/.env",
            "echo x > src/secrets/new",
            "rm src/.env",
            "rm -r src/secrets",
            "mv src/secrets src/sub/open",
            "echo x > src/new && mv src/new src/.env",
        ] {
            let result = sh(&h, script);
            assert_ne!(code(&result), 0, "{backend:?}: {script}: {result}");
            assert!(!said(&result).contains("canary"), "{backend:?}: {script}: {result}");
        }
        assert_eq!((f.read("src/.env"), f.read("src/secrets/a/key")), (KEY.into(), KEY.into()));
        assert!(!f.root().join("src/secrets/new").exists());
        // Folders beside them stay usable.
        let result = sh(&h, "echo c > src/sub/c && cat src/sub/b src/sub/c");
        assert_eq!((code(&result), f.read("src/sub/c").as_str()), (0, "c\n"), "{backend:?}: {result}");
    });
}

#[test]
fn a_denied_link_stays_what_it_is() {
    each_backend(|backend| {
        let f = Fixture::new();
        put(f.root(), "src/shared", KEY);
        symlink("shared", f.root().join("src/.env")).unwrap();
        symlink("nowhere", f.root().join("src/.env.local")).unwrap();
        fs::create_dir(f.root().join("src/only")).unwrap();
        symlink("../shared", f.root().join("src/only/.env")).unwrap();
        let h = host(f.root(), backend, |_| {});
        for script in [
            "rm src/.env",
            "rm -f src/.env && echo x > src/.env",
            "ln -sfn a.txt src/.env.local",
            "rm -r src/only",
        ] {
            let result = sh(&h, script);
            assert_ne!(code(&result), 0, "{backend:?}: {script}: {result}");
        }
        for (link, target) in [(".env", "shared"), (".env.local", "nowhere"), ("only/.env", "../shared")] {
            let real = fs::read_link(f.root().join("src").join(link)).unwrap();
            assert_eq!(real, Path::new(target), "{backend:?}");
        }
        assert_eq!(f.read("src/shared"), KEY);
    });
}

#[test]
fn a_folder_that_cannot_be_searched_is_hidden_as_a_whole() {
    if rustix::process::geteuid().is_root() {
        eprintln!("SKIPPED: nothing is closed for root");
        return;
    }
    if bwrap_problem().is_some() {
        return;
    }
    let f = Fixture::new();
    put(f.root(), "src/closed/.env", KEY);
    let closed = f.root().join("src/closed");
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
    let result = sh(&h, "chmod 700 src/closed; cat src/closed/.env; cat src/a.txt");
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!said(&result).contains("canary") && said(&result).contains("source"), "{result}");
}

#[test]
fn the_user_can_open_env_files_and_patterns_still_count_then() {
    each_backend(|backend| {
        let f = Fixture::new();
        put(f.root(), ".env", KEY);
        put(f.root(), "src/key.pem", KEY);
        let h = host(f.root(), backend, |config| {
            config.allow.env_files = true;
            deny(&["**/*.pem"])(config);
        });
        assert!(said(&sh(&h, "cat .env")).contains("canary"), "{backend:?}");
        assert!(!said(&sh(&h, "cat src/key.pem")).contains("canary"), "{backend:?}");
    });
}

#[test]
fn a_program_that_fails_over_a_denied_file_is_told_and_another_one_is_not() {
    each_backend(|backend| {
        let f = Fixture::new();
        put(f.root(), "src/.env", KEY);
        let h = host(f.root(), backend, |_| {});
        let hint = |script: &str| sh(&h, script)["sandbox_hint"].as_str().unwrap_or_default().to_owned();
        for script in
            ["echo x > src/.env", "cd src; echo x > ./.env", "echo \"$PWD/src/.env: no\" >&2; exit 1"]
        {
            assert!(hint(script).contains("`src/.env` is denied"), "{backend:?}: {script}");
        }
        for other in [
            "cat missing",
            "echo src/.env.example >&2; exit 1",
            "echo src/.env >&2",
            "echo 'TypeError: process.env is undefined' >&2; exit 1",
            "echo other/.env >&2; exit 1",
        ] {
            assert!(!hint(other).contains("is denied"), "{backend:?}: {other}");
        }
    });
}

#[test]
fn a_program_does_not_start_inside_a_denied_folder() {
    each_backend(|backend| {
        let f = Fixture::new();
        put(f.root(), "src/secrets/a/key", KEY);
        let h = host(f.root(), backend, deny(&["src/secrets"]));
        let e = call(&h, json!({"cmd": "sh", "args": ["-c", "ls"], "cwd": "src/secrets/a"})).unwrap_err();
        assert_eq!(
            (e.fields["rule"].as_str(), e.fields["kind"].as_str()),
            (Some("hooks.deny"), Some("deny"))
        );
    });
}

#[test]
fn a_new_file_with_a_denied_name_can_be_made_and_is_hidden_from_the_next_program() {
    each_backend(|backend| {
        let f = Fixture::new();
        put(f.root(), "src/.env.example", "canary\n");
        let h = host(f.root(), backend, |_| {});
        let result = sh(&h, "cp src/.env.example src/.env");
        assert_eq!((code(&result), f.read("src/.env").as_str()), (0, "canary\n"), "{backend:?}: {result}");
        assert!(!said(&sh(&h, "cat src/.env")).contains("canary"), "{backend:?}");
    });
}

#[test]
fn commits_never_take_a_denied_file_for_an_empty_one() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.write(".gitignore", "ignored/\n.env.local\n");
    repo.write("tracked/.env", KEY);
    repo.write("secrets/key", KEY);
    repo.git(&["add", "."]);
    repo.git(&["commit", "-q", "-m", "with a secret"]);
    repo.write(".env", KEY);
    repo.write(".env.local", KEY);
    repo.write("ignored/.env", KEY);
    repo.write("a.txt", "changed\n");
    let h = common::repo::host(&repo.root, deny(&["secrets/"]));
    let result = sh(&h, "git commit -q -m change a.txt");
    assert_eq!(code(&result), 0, "{result}");
    // What is ignored can change while the program runs, or be written where Git does not look for it.
    sh(&h, "rm .gitignore; git add .env.local ignored; git commit -q -m ignored");
    assert_eq!(repo.git(&["ls-files", ".env.local", "ignored"]), "");
    for script in
        ["cat .env", "cat tracked/.env", "git add -A && git commit -q -m all", "git commit -q -a -m all"]
    {
        let result = sh(&h, script);
        assert!(!said(&result).contains("canary"), "{script}: {result}");
    }
    assert_eq!(repo.git(&["show", "HEAD:tracked/.env"]), KEY);
    assert_eq!(repo.git(&["show", "HEAD:secrets/key"]), KEY);
    assert!(!repo.git(&["ls-files"]).lines().any(|file| file == ".env"), "{}", repo.git(&["ls-files"]));
    for file in [".env", ".env.local", "tracked/.env", "secrets/key"] {
        assert_eq!(fs::read_to_string(repo.root.join(file)).unwrap(), KEY, "{file}");
    }
}

#[test]
fn a_program_cannot_leave_an_empty_copy_of_what_is_denied() {
    if bwrap_problem().is_some() {
        return;
    }
    let f = Fixture::new();
    for path in ["src/old/.env", "src/old/secrets/key"] {
        put(f.root(), path, KEY);
    }
    put(f.root(), "src/old/b.txt", "b");
    let h = host(f.root(), SandboxBackend::Bwrap, deny(&["**/secrets/"]));
    for script in ["mv src/old src/new", "cp -r src/old/. src/new", "cp src/old/.env src/.env.bak"] {
        let e = call(&h, json!({"cmd": "sh", "args": ["-c", script]})).unwrap_err();
        assert!(e.message.contains("an empty copy of something denied"), "{script}: {}", e.message);
        assert!(!f.root().join("src/new").exists() && !f.root().join("src/.env.bak").exists(), "{script}");
        assert_eq!(f.read("src/old/b.txt"), "b", "{script}");
    }
    // Empty files of its own are no copies.
    let result =
        sh(&h, "touch src/.env.local src/old/c.txt; mkdir src/secrets; cp src/old/b.txt src/.env.bak");
    assert_eq!(code(&result), 0, "{result}");
}

#[test]
fn an_env_link_to_a_device_does_not_take_the_device_away() {
    each_backend(|backend| {
        let f = Fixture::new();
        symlink("/dev/null", f.root().join("src/.env")).unwrap();
        let h = host(f.root(), backend, |_| {});
        let result = sh(&h, "echo x > /dev/null && cat /dev/null");
        assert_eq!(code(&result), 0, "{backend:?}: {result}");
    });
}
