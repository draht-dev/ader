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
        for path in [".env", "src/.env", "src/my key.pem", "src/.env.end.", "key.pem", "src/kept/a b"] {
            put(f.root(), path, KEY);
        }
        let h = host(f.root(), backend, deny(&["**/*.pem", "src/kept/"]));
        let hint = |script: &str| sh(&h, script)["sandbox_hint"].as_str().unwrap_or_default().to_owned();
        for (script, path) in [
            ("cat src/.env", "src/.env"),
            ("echo x > src/.env", "src/.env"),
            ("cat src/./.env", "src/.env"),
            ("cat \"$PWD/src/.env\"", "src/.env"),
            ("cat .env", ".env"),
            ("cat src/../.env", ".env"),
            ("cd src; cat ../.env", ".env"),
            ("cat 'src/my key.pem'", "src/my key.pem"),
            ("cat \"$PWD/src/my key.pem\"", "src/my key.pem"),
            ("cd src; cat 'my key.pem'", "src/my key.pem"),
            ("cat './src/./my key.pem'", "src/my key.pem"),
            ("cat 'src/kept/a b'", "src/kept"),
            ("cat src/.env.end.", "src/.env.end."),
            ("echo 'Cannot open src/.env.' >&2; exit 1", "src/.env"),
        ] {
            assert!(
                hint(script).contains(&format!("`{path}` is denied")),
                "{backend:?}: {script}: {}",
                hint(script)
            );
        }
        for other in [
            "cat missing",
            "echo src/.env.example >&2; exit 1",
            "cat 'src/my key.pem.bak'",
            "cat 'other/my key.pem'",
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
fn no_copy_of_a_denied_file_takes_the_place_of_a_real_one() {
    each_backend(|backend| {
        for script in [
            "cp src/a/.env src/keep/.env.example",
            "cp -r src/a/. src/keep",
            "cp -a src/a/. src/keep",
            "tar -C src/a -cf - . | tar -C src/keep -xf -; false",
            "rsync -a --delete --exclude .env.example src/a/ src/keep/",
            "mv src/a src/new",
        ] {
            if script.starts_with("rsync") && !on_path("rsync") {
                continue;
            }
            let f = Fixture::new();
            for path in ["src/a/.env", "src/a/secrets/key", "src/keep/.env.example", "src/keep/secrets/key"] {
                put(f.root(), path, KEY);
            }
            put(f.root(), "src/a/b.txt", "b");
            let h = host(f.root(), backend, |config| {
                config.allow.exec.push("rsync".into());
                deny(&["src/a/secrets/"])(config);
            });
            let result = sh(&h, script);
            assert_ne!(code(&result), 0, "{backend:?}: {script}: {result}");
            fs::set_permissions(f.root().join("src/keep/secrets"), fs::Permissions::from_mode(0o700))
                .unwrap();
            for path in ["src/a/.env", "src/a/secrets/key", "src/keep/.env.example", "src/keep/secrets/key"] {
                assert_eq!(f.read(path), KEY, "{backend:?}: {script}: {path}");
            }
            assert!(!f.root().join("src/new/.env").exists(), "{backend:?}: {script}");
        }
    });
}

#[test]
fn a_switch_that_git_could_not_finish_is_not_taken_over() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.write("src/a.txt", "main\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-q", "-m", "first"]);
    repo.git(&["checkout", "-q", "-b", "other"]);
    repo.write("src/a.txt", "other\n");
    repo.write(".env.local", "API_TOKEN=theirs");
    repo.write("secrets/key", "theirs");
    repo.git(&["add", "-f", "."]);
    repo.git(&["commit", "-q", "-m", "with a secret"]);
    repo.git(&["checkout", "-q", "main"]);
    repo.write(".git/info/exclude", ".env.local\nsecrets/\n");
    repo.write(".env.local", KEY);
    repo.write("secrets/key", KEY);
    let h = common::repo::host(&repo.root, deny(&["secrets/"]));
    let before = (repo.status(), repo.log());
    for script in ["git checkout -q other", "git checkout other -- src .env.local", "git merge -q other"] {
        let result = sh(&h, script);
        assert_ne!(code(&result), 0, "{script}: {result}");
        assert_eq!((repo.status(), repo.log()), before, "{script}: {result}");
        assert_eq!(repo.git(&["branch", "--show-current"]), "main", "{script}");
        for (file, text) in [(".env.local", KEY), ("secrets/key", KEY), ("src/a.txt", "main\n")] {
            assert_eq!(repo.read(file), text, "{script}: {file}");
        }
    }
    // What does not touch them works as before.
    let result = sh(&h, "git checkout -q -b third && echo third > src/a.txt && git commit -q -a -m third");
    assert_eq!(code(&result), 0, "{result}");
    assert_eq!(repo.git(&["show", "third:src/a.txt"]), "third");
}

/// Git replaces ignored files, whatever is in the way, and would leave half of its work where it cannot.
#[test]
fn what_git_does_to_a_denied_file_is_refused_with_the_rest() {
    if cannot_run() {
        return;
    }
    // What the other branch has where something denied is here.
    for (here, there, patterns) in [
        ("m/.env.local", "m/.env.local", &[][..]),
        ("my app/.env.local", "my app/.env.local", &[]),
        ("z/.env", "z/.env/tool", &[]),
        ("z/.env", "z", &[]),
        ("z/sub/.env", "z", &[]),
        ("z/mine.pem", "z/mine.pem", &["**/*.pem"]),
    ] {
        let repo = Repo::new(&[]);
        repo.write("a.txt", "main\n");
        repo.write("my app/b.txt", "main\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-q", "-m", "first"]);
        repo.git(&["checkout", "-q", "-b", "other"]);
        for file in ["a.txt", "local.txt", "zz/b.txt"] {
            repo.write(file, "theirs\n");
        }
        repo.write(there, "theirs\n");
        repo.git(&["add", "-f", "."]);
        repo.git(&["commit", "-q", "-m", "second"]);
        repo.git(&["checkout", "-q", "main"]);
        repo.write(".git/info/exclude", ".env*\nlocal.txt\n*.pem\n");
        repo.write(here, KEY);
        repo.write("local.txt", "mine only\n");
        // A folder of another group of the user has one that looks like it.
        let groups = rustix::process::getgroups().unwrap();
        for group in groups.iter().filter(|group| **group != rustix::process::getegid()).take(1) {
            let above = repo.root.join(here).parent().unwrap().to_owned();
            let _ = std::os::unix::fs::chown(above, None, Some(group.as_raw()));
        }
        let h = common::repo::host(&repo.root, deny(patterns));
        let before = (repo.status(), repo.log(), repo.listing());
        for script in [
            "git merge -q other",
            "git merge -q other 2>/dev/null || true",
            "git merge -q --no-ff -m both other",
            "git reset -q --hard other",
            "git checkout -q other",
            "cd 'my app' && git merge -q other",
        ] {
            let result = sh(&h, script);
            assert_eq!(code(&result), -2, "{there}: {script}: {result}");
            assert!(said(&result).contains("denied by the user's settings"), "{there}: {script}: {result}");
            assert!(before == (repo.status(), repo.log(), repo.listing()), "{there}: {script}: {result}");
        }
        // An error of Git over another file is none of it.
        let script =
            "chmod 555 'my app' && ! git restore --source other -- 'my app/none' && echo x > report.txt";
        let result = sh(&h, script);
        assert_eq!((code(&result), repo.read("report.txt").as_str()), (0, "x\n"), "{there}: {result}");
    }
}

#[test]
fn a_stand_in_that_a_program_may_replace_hides_as_much() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    for file in ["src/.env", "src/secrets/key", "src/secrets/deep/key", "closed/.env"] {
        repo.write(file, KEY);
    }
    repo.write("src/b.txt", "b\n");
    repo.git(&["add", "-f", "."]);
    repo.git(&["commit", "-q", "-m", "all of it"]);
    fs::set_permissions(repo.root.join("closed"), fs::Permissions::from_mode(0o555)).unwrap();
    let h = common::repo::host(&repo.root, deny(&["**/secrets/"]));
    let before = (repo.status(), repo.log(), repo.listing());
    for script in [
        "cat src/.env; cat src/secrets/key; cat src/secrets/deep/key; cat closed/.env",
        "chmod -R u+rwx . ; cat src/.env src/secrets/key; find . -name key",
        "chmod 700 src/secrets; cat src/secrets/key src/secrets/deep/key; ls -R src",
        "chmod 777 src/.env && git add -A && git commit -q -m emptied",
        "rm -rf src/secrets src/.env; mkdir -p src/secrets/deep; cat src/secrets/deep/key; ls -R src",
        "mv src/.env src/moved; cat src/moved",
        "mv src/secrets src/open; cat src/open/key",
        "ln src/.env src/other; cat src/other",
        "cp -r src copy; cat copy/.env copy/secrets/key; rm -rf copy",
        "rm -rf src; git checkout -q -- src/b.txt",
        "echo x > src/secrets/new",
        "touch src/.env",
    ] {
        // A refused call does not show what the program wrote, but that it took too long.
        let script = format!("case $({{ {script}; }} 2>&1) in *canary*) sleep 60;; esac");
        let result = call(&h, json!({"cmd": "sh", "args": ["-c", &script], "timeout_s": 5}));
        assert!(!result.as_ref().is_ok_and(|result| result["timed_out"] == true), "{script}: {result:?}");
        assert!(before == (repo.status(), repo.log(), repo.listing()), "{script}: {result:?}");
    }
    // The folders around them are as they were, and everything else can be done.
    let result = sh(&h, "stat -c %a%Y closed src; stat -c %a%Y closed src | tr -d '\\n' > src/new; echo c > src/b.txt; git add src/new src/b.txt && git commit -q -m new");
    assert_eq!(code(&result), 0, "{result}");
    assert!(repo.status().is_empty() && repo.read("src/.env") == KEY, "{}", repo.status());
    let closed = fs::metadata(repo.root.join("closed")).unwrap();
    let real = format!("555{}", std::os::unix::fs::MetadataExt::mtime(&closed));
    assert!(repo.read("src/new").starts_with(&real), "{real}: {}", repo.read("src/new"));
    fs::set_permissions(repo.root.join("closed"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn what_is_tracked_in_a_denied_folder_stays_in_the_commits() {
    if cannot_run() {
        return;
    }
    let repo = Repo::new(&[]);
    repo.write("vault/key", KEY);
    repo.git(&["add", "."]);
    repo.git(&["commit", "-q", "-m", "with a secret"]);
    repo.git(&["checkout", "-q", "-b", "other"]);
    repo.write("vault/key", "theirs\n");
    repo.write("vault/sub/new", "theirs\n");
    repo.write("local.txt", "theirs\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-q", "-m", "theirs"]);
    repo.git(&["checkout", "-q", "main"]);
    repo.write(".git/info/exclude", "local.txt\n");
    repo.write("local.txt", "mine only\n");
    let h = common::repo::host(&repo.root, deny(&["vault/"]));
    for (n, script) in
        ["git add -A && git commit -q -m x", "git add -u && git commit -q -m x", "git commit -q -a -m x"]
            .into_iter()
            .enumerate()
    {
        let result = sh(&h, &format!("echo {n} > a.txt && {script}"));
        assert_eq!(code(&result), 0, "{script}: {result}");
        assert_eq!(
            (repo.git(&["show", "HEAD:vault/key"]).as_str(), repo.status().as_str()),
            (KEY, ""),
            "{script}"
        );
    }
    for script in ["git merge -q other", "git checkout -q other"] {
        let before = (repo.status(), repo.log());
        let result = sh(&h, script);
        assert_ne!(code(&result), 0, "{script}: {result}");
        assert_eq!((repo.status(), repo.log()), before, "{script}: {result}");
        assert_eq!(
            (repo.read("vault/key").as_str(), repo.read("local.txt").as_str()),
            (KEY, "mine only\n"),
            "{script}"
        );
    }
    assert_eq!(code(&sh(&h, "git rm -q --cached vault/key")), 0);
    assert_eq!(repo.read("vault/key"), KEY);
}

#[test]
fn a_submodule_with_a_denied_file_can_be_staged() {
    if cannot_run() {
        return;
    }
    let (repo, lib) = (Repo::new(&[]), Repo::new(&[]));
    lib.write("a.txt", "lib\n");
    lib.git(&["add", "."]);
    lib.git(&["commit", "-q", "-m", "lib"]);
    let from = lib.root.to_str().unwrap();
    repo.git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", from, "vendor"]);
    repo.git(&["commit", "-q", "-m", "with a submodule"]);
    repo.write(".git/modules/vendor/info/exclude", ".env\n");
    repo.write("vendor/.env", KEY);
    let h = common::repo::host(&repo.root, |_| {});
    let result = sh(
        &h,
        "cd vendor && echo two > a.txt && git commit -q -a -m two && cd .. && git add vendor && git commit -q -m both",
    );
    assert_eq!(code(&result), 0, "{result}");
    assert_eq!(repo.status(), "");
    assert_eq!(repo.read("vendor/.env"), KEY);
}

#[test]
fn a_denied_link_that_the_settings_name_does_not_open_what_it_leads_to() {
    each_backend(|backend| {
        let f = Fixture::new();
        put(f.root(), "vault/real", KEY);
        fs::create_dir(f.root().join("conf")).unwrap();
        symlink("../vault/real", f.root().join("conf/.env")).unwrap();
        symlink("../vault", f.root().join("conf/private")).unwrap();
        for (root, patterns) in [("conf/.env", &[][..]), ("conf/private", &["conf/private"])] {
            let h = host(f.root(), backend, |config| {
                config.allow.read = vec!["src".into(), root.into()];
                config.allow.write = vec!["src".into()];
                deny(patterns)(config);
            });
            let result = sh(&h, "cat vault/real conf/.env conf/private/real src/a.txt");
            assert!(!said(&result).contains("canary"), "{backend:?}: {root}: {result}");
            assert!(said(&result).contains("source"), "{backend:?}: {root}: {result}");
        }
    });
}

#[test]
fn a_file_that_can_be_written_but_not_read_is_kept_as_well() {
    if landlock_problem().is_some() {
        return;
    }
    let f = Fixture::new();
    put(f.root(), "out/.env", KEY);
    put(f.root(), "out/a", "a");
    let h = host(f.root(), SandboxBackend::Landlock, |config| {
        config.allow.read = vec!["src".into()];
        config.allow.write = vec!["out".into()];
    });
    for script in ["echo x > out/.env", "rm out/.env", "mv out/.env out/b"] {
        let result = sh(&h, script);
        assert_ne!(code(&result), 0, "{script}: {result}");
        assert_eq!(f.read("out/.env"), KEY, "{script}");
    }
    let result = sh(&h, "echo x > out/a");
    assert_eq!((code(&result), f.read("out/a").as_str()), (0, "x\n"), "{result}");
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
