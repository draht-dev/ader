//! Regressions of the review of the exec sandbox (draht-dev/ader#13): staged changes, protected
//! paths created by programs, real build tools in fresh projects, trust in `bwrap`, write
//! without read, cleanup of detached processes, non-UTF-8 names and the project lock.
//!
//! A backend that does not work here is reported as `SKIPPED ...` on stderr; run with
//! `--nocapture` to see which ran.

mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use ader_config::SandboxBackend;
use ader_engine::HostError;
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use common::*;
use serde_json::json;
use tempfile::TempDir;

fn expect_violation(result: Result<serde_json::Value, HostError>, rule: &str) -> HostError {
    let e = result.expect_err("expected a violation");
    assert_eq!((e.name.as_str(), e.fields["rule"].as_str()), ("Violation", Some(rule)), "{e:?}");
    e
}

fn script(h: &ToolHost, text: &str) -> Result<serde_json::Value, HostError> {
    call(h, json!({"cmd": "sh", "args": ["-c", text], "timeout_s": 60}))
}

fn bwrap_only(body: impl Fn()) {
    match bwrap_problem() {
        None => body(),
        Some(why) => eprintln!("SKIPPED bwrap backend: {why}"),
    }
}

fn landlock_only(body: impl Fn()) {
    match landlock_problem() {
        None => body(),
        Some(why) => eprintln!("SKIPPED landlock backend: {why}"),
    }
}

fn names_below(dir: &Path, found: &mut Vec<String>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        found.push(entry.file_name().to_string_lossy().into_owned());
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            names_below(&entry.path(), found);
        }
    }
}

// Finding 1: staging and native detection of protected names

#[test]
fn a_program_that_creates_a_protected_name_gets_a_violation_and_leaves_none_behind() {
    each_backend(|backend| {
        for create in [
            "mkdir -p src/sub && echo x > src/sub/HEAD",
            "mkdir -p src/sub/.git/hooks && echo x > src/sub/.git/hooks/pre-commit",
            "mkdir -p src/sub && echo '[allow]' > src/sub/ader.toml",
            "mkdir -p src/sub/.ader",
            "mkdir -p src/sub && echo x > src/sub/commondir",
            "mkdir -p src/sub && echo x > src/sub/gitdir",
        ] {
            let f = Fixture::new();
            let h = host(f.root(), backend, |_| {});
            let e = expect_violation(script(&h, &format!("{create} && echo ok > src/ok.txt")), "protected");
            assert!(e.message.contains("src/sub"), "{backend:?}: {}", e.message);
            let mut names = Vec::new();
            names_below(&f.root().join("src"), &mut names);
            let planted = |n: &String| {
                ["HEAD", ".git", "ader.toml", ".ader", "commondir", "gitdir"].contains(&n.as_str())
            };
            assert!(!names.iter().any(planted), "{backend:?}: `{create}` left {names:?}");
            if backend == SandboxBackend::Bwrap {
                // Staging applies all or nothing: the harmless file is not there either.
                assert!(!f.root().join("src/ok.txt").exists(), "{create}");
                assert!(e.message.contains("NOT applied"), "{}", e.message);
            } else {
                assert!(e.message.contains("(moved away)"), "{}", e.message);
            }
        }
    });
}

#[test]
fn a_protected_path_deeper_than_any_scan_stays_unchanged() {
    each_backend(|backend| {
        let f = Fixture::new();
        let deep = f.root().join("a/b/c/d/e/f/g/h/i/j");
        fs::create_dir_all(deep.join(".git")).unwrap();
        fs::write(deep.join(".git/config"), "[core]\n").unwrap();
        fs::write(deep.join("code.c"), "int x;\n").unwrap();
        let h = host(f.root(), backend, |_| {});
        let base = "a/b/c/d/e/f/g/h/i/j";
        let r = sh(&h, &format!("echo evil >> {base}/.git/config; echo more >> {base}/code.c"));
        assert_eq!(fs::read_to_string(deep.join(".git/config")).unwrap(), "[core]\n", "{backend:?}: {r}");
        assert_eq!(fs::read_to_string(deep.join("code.c")).unwrap(), "int x;\nmore\n", "{backend:?}: {r}");
    });
}

#[test]
fn the_hooks_directory_named_by_git_config_is_read_only_for_programs() {
    each_backend(|backend| {
        let f = Fixture::new();
        fs::write(f.root().join(".git/config"), "[core]\n\thooksPath = tools/hooks\n").unwrap();
        fs::create_dir_all(f.root().join("tools/hooks")).unwrap();
        fs::write(f.root().join("tools/hooks/pre-commit"), "#!/bin/sh\n").unwrap();
        let h = host(f.root(), backend, |_| {});
        for text in [
            "echo evil > tools/hooks/pre-commit",
            "echo evil > tools/hooks/post-commit",
            "rm tools/hooks/pre-commit",
        ] {
            let r = sh(&h, text);
            assert_ne!(code(&r), 0, "{backend:?}: `{text}` worked: {r}");
        }
        assert_eq!(f.read("tools/hooks/pre-commit"), "#!/bin/sh\n");
        assert!(!f.root().join("tools/hooks/post-commit").exists());
    });
}

// Finding 1(a): the native scan fails closed

#[test]
fn the_native_backend_refuses_a_project_it_cannot_search_completely() {
    landlock_only(|| {
        let f = Fixture::new();
        for i in 0..30 {
            fs::create_dir_all(f.root().join(format!("lib/d{i}"))).unwrap();
        }
        let mut config = ader_config::Config::default();
        config.sandbox.backend = SandboxBackend::Landlock;
        config.allow.exec = vec!["sh".into()];
        let h = tool_host(f.root(), &config, Redactor::default(), None).with_scan_entries(10);
        let e = expect_violation(script(&h, "echo ran > src/ran"), "sandbox");
        assert!(e.message.contains("more than the limit"), "{}", e.message);
        assert!(!f.root().join("src/ran").exists());
    });
}

// Finding 1(c): the hint

#[test]
fn a_failure_to_create_in_a_protected_directory_comes_with_a_hint_under_the_native_backend() {
    landlock_only(|| {
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Landlock, |_| {});
        let r = sh(&h, "mkdir newdir");
        assert_ne!(code(&r), 0, "{r}");
        assert!(r["sandbox_hint"].as_str().is_some_and(|h| h.contains("tools.fs.write")), "{r}");
        // A program that fails for another reason gets no hint.
        let r = sh(&h, "echo broken >&2; exit 3");
        assert!(r.get("sandbox_hint").is_none(), "{r}");
    });
}

// Staging: faithful application, discard, applied count

#[test]
fn staged_changes_are_applied_faithfully_and_counted() {
    bwrap_only(|| {
        let f = Fixture::new();
        fs::write(f.root().join("src/old.txt"), "old\n").unwrap();
        fs::create_dir_all(f.root().join("gone/inner")).unwrap();
        fs::write(f.root().join("gone/inner/x"), "x").unwrap();
        let private = TempDir::new().unwrap();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {}).with_stage_root(private.path().to_path_buf());
        let r = sh(
            &h,
            "echo new > src/new.txt && mv src/old.txt src/moved.txt && rm -rf gone && mkdir -p fresh/dir && \
             printf '#!/bin/sh\\n' > src/run.sh && chmod 755 src/run.sh && ln -s a.txt src/link && echo more >> src/a.txt \
             && rm -rf target && echo file > target",
        );
        assert_eq!(code(&r), 0, "{r}");
        assert!(r["applied_changes"].as_u64().unwrap() >= 8, "{r}");
        assert_eq!(f.read("src/new.txt"), "new\n");
        assert_eq!(f.read("src/moved.txt"), "old\n");
        assert!(!f.root().join("src/old.txt").exists() && !f.root().join("gone").exists());
        assert!(f.root().join("fresh/dir").is_dir());
        assert_eq!(fs::metadata(f.root().join("src/run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(fs::symlink_metadata(f.root().join("src/link")).unwrap().file_type().is_symlink());
        assert_eq!(f.read("src/a.txt"), "source\nmore\n");
        assert_eq!(f.read("target"), "file\n", "a directory replaced by a file");
        // Nothing of the call is left in its stage root (private, other tests run in parallel).
        let left: Vec<_> = fs::read_dir(private.path()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert!(left.is_empty(), "{left:?}");
    });
}

#[test]
fn changes_of_a_call_that_timed_out_are_discarded_and_said_so() {
    bwrap_only(|| {
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
        let r =
            call(&h, json!({"cmd": "sh", "args": ["-c", "echo x > src/half.txt; sleep 60"], "timeout_s": 1}))
                .unwrap();
        assert_eq!(r["timed_out"], true, "{r}");
        assert!(r["discarded_changes"].as_u64().unwrap() >= 1, "{r}");
        assert!(!f.root().join("src/half.txt").exists());
    });
}

#[test]
fn a_symlink_made_by_a_program_is_not_followed_when_its_changes_are_applied() {
    bwrap_only(|| {
        let f = Fixture::new();
        // The program replaces `src` by a link to the outside and puts a file "inside" it.
        let outside = f.outside().to_path_buf();
        let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
        let r =
            sh(&h, &format!("rm -rf src && ln -s '{}' src && echo pwned > src/planted", outside.display()));
        // The link is applied as a link; the file went through it inside the sandbox, where the
        // outside is not mounted, so nothing can reach the real outside.
        assert!(!outside.join("planted").exists(), "{r}");
    });
}

// Finding 1: fresh projects with real build tools under staging

fn timed(label: &str, start: Instant) {
    eprintln!("MEASURED {label}: {:.0} ms", start.elapsed().as_secs_f64() * 1000.0);
}

fn staged_host(dir: &Path, programs: &[&str]) -> ToolHost {
    host(dir, SandboxBackend::Bwrap, |c| c.allow.exec = programs.iter().map(|p| (*p).to_owned()).collect())
}

#[test]
fn a_fresh_cargo_project_builds_under_staging() {
    bwrap_only(|| {
        if !on_path("cargo") {
            return eprintln!("SKIPPED: cargo is not on PATH");
        }
        let dir = TempDir::new().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("src")).unwrap();
        fs::create_dir_all(p.join("dep/src")).unwrap();
        fs::write(p.join("Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"dep\" }\n").unwrap();
        fs::write(p.join("src/main.rs"), "fn main() { println!(\"{}\", dep::hello()); }\n").unwrap();
        fs::write(
            p.join("dep/Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(p.join("dep/src/lib.rs"), "pub fn hello() -> &'static str { \"hi\" }\n").unwrap();
        let h = staged_host(p, &["cargo", "sh"]);
        let start = Instant::now();
        let r = call(&h, json!({"cmd": "cargo", "args": ["build", "--offline"], "timeout_s": 300})).unwrap();
        timed("cargo build --offline (fresh, staged)", start);
        assert_eq!(code(&r), 0, "{r}");
        assert!(r["applied_changes"].as_u64().unwrap() > 0, "{r}");
        assert!(p.join("target/debug/app").is_file() && p.join("Cargo.lock").is_file());
        let r = sh(&h, "target/debug/app");
        assert_eq!((code(&r), r["stdout"].as_str()), (0, Some("hi\n")), "{r}");
        // A second build finds everything fresh: the applied files kept their times.
        let start = Instant::now();
        let r = call(&h, json!({"cmd": "cargo", "args": ["build", "--offline"], "timeout_s": 300})).unwrap();
        timed("cargo build --offline (up to date, staged)", start);
        assert!(r["stderr"].as_str().unwrap().contains("Finished"), "{r}");
        assert!(!r["stderr"].as_str().unwrap().contains("Compiling"), "{r}");
    });
}

/// Generates the lock file outside the sandbox (the tools need no network for `file:` packages).
fn lock_fixture(dir: &Path, tool: &str, args: &[&str]) -> bool {
    let home = TempDir::new().unwrap();
    Command::new(tool)
        .args(args)
        .current_dir(dir)
        .env("HOME", home.path())
        .output()
        .is_ok_and(|o| o.status.success())
}

fn js_fixture(dir: &Path) {
    fs::create_dir_all(dir.join("left")).unwrap();
    fs::write(
        dir.join("package.json"),
        "{\"name\":\"app\",\"version\":\"1.0.0\",\"dependencies\":{\"left\":\"file:./left\"}}",
    )
    .unwrap();
    fs::write(dir.join("left/package.json"), "{\"name\":\"left\",\"version\":\"1.0.0\"}").unwrap();
    fs::write(dir.join("left/index.js"), "module.exports = 'left';\n").unwrap();
}

#[test]
fn npm_ci_works_in_a_fresh_project_under_staging() {
    bwrap_only(|| {
        if !on_path("npm") {
            return eprintln!("SKIPPED: npm is not on PATH");
        }
        let dir = TempDir::new().unwrap();
        js_fixture(dir.path());
        if !lock_fixture(
            dir.path(),
            "npm",
            &["install", "--package-lock-only", "--offline", "--ignore-scripts"],
        ) {
            return eprintln!("SKIPPED: cannot make a package-lock.json offline");
        }
        let h = staged_host(dir.path(), &["npm"]);
        let start = Instant::now();
        let r = call(
            &h,
            json!({"cmd": "npm", "args": ["ci", "--offline", "--ignore-scripts"], "timeout_s": 300}),
        )
        .unwrap();
        timed("npm ci --offline (fresh, staged)", start);
        assert_eq!(code(&r), 0, "{r}");
        assert!(dir.path().join("node_modules/left").exists(), "{r}");
    });
}

#[test]
fn bun_install_frozen_works_in_a_fresh_project_under_staging() {
    bwrap_only(|| {
        if !on_path("bun") {
            return eprintln!("SKIPPED: bun is not on PATH");
        }
        let dir = TempDir::new().unwrap();
        js_fixture(dir.path());
        if !lock_fixture(dir.path(), "bun", &["install", "--ignore-scripts"]) {
            return eprintln!("SKIPPED: cannot make a bun lock file offline");
        }
        fs::remove_dir_all(dir.path().join("node_modules")).unwrap();
        let h = staged_host(dir.path(), &["bun"]);
        let start = Instant::now();
        let r = call(&h, json!({"cmd": "bun", "args": ["install", "--frozen-lockfile", "--ignore-scripts"], "timeout_s": 300})).unwrap();
        timed("bun install --frozen-lockfile (fresh, staged)", start);
        assert_eq!(code(&r), 0, "{r}");
        assert!(dir.path().join("node_modules/left").exists(), "{r}");
    });
}

#[test]
fn git_status_and_log_work_in_a_real_repository_under_each_backend() {
    if !on_path("git") {
        return eprintln!("SKIPPED: git is not on PATH");
    }
    each_backend(|backend| {
        let dir = TempDir::new().unwrap();
        let p = dir.path();
        fs::write(p.join("a.txt"), "a\n").unwrap();
        let git = |args: &[&str]| {
            let home = TempDir::new().unwrap();
            let ok = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(p)
                // Nothing of the caller's git environment (GIT_DIR, GIT_INDEX_FILE, ...) may leak in.
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", home.path())
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "one"]);
        fs::write(p.join("b.txt"), "b\n").unwrap();
        let h = host(p, backend, |c| c.allow.exec = vec!["git".into()]);
        let start = Instant::now();
        let r = call(&h, json!({"cmd": "git", "args": ["status", "--short"]})).unwrap();
        timed(&format!("git status ({backend:?})"), start);
        assert_eq!((code(&r), r["stdout"].as_str()), (0, Some("?? b.txt\n")), "{backend:?}: {r}");
        let r = call(&h, json!({"cmd": "git", "args": ["log", "--oneline"]})).unwrap();
        assert!(r["stdout"].as_str().unwrap().contains("one"), "{backend:?}: {r}");
    });
}

// Finding 2: bwrap is never taken from PATH

#[test]
fn a_bwrap_on_path_is_never_run() {
    let outside = TempDir::new().unwrap();
    let marker = outside.path().join("ran");
    let fake_dir = outside.path().join("bin");
    fs::create_dir_all(&fake_dir).unwrap();
    let fake = fake_dir.join("bwrap");
    fs::write(&fake, format!("#!/bin/sh\necho ran > '{}'\nexit 1\n", marker.display())).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let f = Fixture::new();
    // The same fake inside the project.
    fs::create_dir_all(f.root().join("bin")).unwrap();
    fs::copy(&fake, f.root().join("bin/bwrap")).unwrap();
    for dir in [fake_dir.clone(), f.root().join("bin")] {
        let search = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default());
        let mut config = ader_config::Config::default();
        config.sandbox.backend = SandboxBackend::Bwrap;
        config.allow.exec = vec!["sh".into()];
        let h = ToolHost::with_search_path(
            f.root().to_path_buf(),
            &config,
            Redactor::default(),
            OsStr::new(&search),
        )
        .unwrap()
        .with_sandbox_helper(HELPER.into())
        .with_stage_root(stage_root());
        let result = script(&h, "echo hello");
        assert!(!marker.exists(), "the bwrap found on PATH was run: {result:?}");
        // Without a trusted bwrap the call fails closed; with one in a system location it runs.
        if let Err(e) = result {
            assert_eq!(e.fields["rule"], "sandbox", "{e:?}");
        }
    }
}

// Finding 3: write is independent of read

#[test]
fn write_access_does_not_give_read_access() {
    let make = || {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("out")).unwrap();
        fs::write(f.root().join("out/secret.txt"), "result\n").unwrap();
        f
    };
    let narrow = |c: &mut ader_config::Config| {
        c.allow.read = vec!["src".into()];
        c.allow.write = vec!["out".into()];
    };
    landlock_only(|| {
        let f = make();
        let h = host(f.root(), SandboxBackend::Landlock, narrow);
        let r = sh(&h, "cat out/secret.txt");
        assert_ne!(code(&r), 0, "{r}");
        assert!(!r.to_string().contains("result"), "{r}");
        let r = sh(&h, "ls out");
        assert_ne!(code(&r), 0, "a write-only directory cannot be listed: {r}");
        let r = sh(&h, "echo new > out/new.txt && cat src/a.txt");
        assert_eq!((code(&r), r["stdout"].as_str()), (0, Some("source\n")), "{r}");
        assert_eq!(f.read("out/new.txt"), "new\n");
        // `auto` finds the backend that can enforce it.
        let h = host(f.root(), SandboxBackend::Auto, narrow);
        let r = sh(&h, "cat out/secret.txt");
        assert_ne!(code(&r), 0, "{r}");
    });
    bwrap_only(|| {
        // Staging cannot hide what it overlays, so it refuses instead of granting read access.
        let f = make();
        let h = host(f.root(), SandboxBackend::Bwrap, narrow);
        let e = expect_violation(script(&h, "cat out/secret.txt"), "sandbox");
        assert!(e.message.contains("without read access"), "{}", e.message);
    });
}

// Finding 5: cleanup

fn process_with_argument(needle: &str) -> bool {
    fs::read_dir("/proc").unwrap().flatten().any(|e| {
        fs::read(e.path().join("cmdline")).is_ok_and(|c| c.split(|b| *b == 0).any(|a| a == needle.as_bytes()))
    })
}

#[test]
fn double_forked_setsid_and_nohup_descendants_are_gone_when_the_call_returns() {
    if !on_path("setsid") || !on_path("nohup") {
        return eprintln!("SKIPPED: setsid or nohup is not on PATH");
    }
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let tag = format!(
            "{}{}",
            31_000 + std::process::id() % 1000,
            if backend == SandboxBackend::Bwrap { 1 } else { 2 }
        );
        let text = format!(
            "nohup setsid sh -c 'exec sleep {tag}.1' >/dev/null 2>&1 & \
             (setsid sh -c 'exec sleep {tag}.2' >/dev/null 2>&1 &) & \
             sh -c '(sh -c \"exec sleep {tag}.3\" &) &' ; \
             (sh -c 'exec sleep {tag}.4' >/dev/null 2>&1 &) ; echo started"
        );
        let r = sh(&h, &text);
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
        std::thread::sleep(Duration::from_millis(300));
        for n in 1..=4 {
            assert!(
                !process_with_argument(&format!("{tag}.{n}")),
                "{backend:?}: `sleep {tag}.{n}` survived the call"
            );
        }
    });
}

// Finding 9: names that are not UTF-8

#[test]
fn files_with_names_that_are_not_utf8_can_be_used_and_changed() {
    each_backend(|backend| {
        let f = Fixture::new();
        let odd = |dir: &str| f.root().join(dir).join(OsStr::from_bytes(b"name-\xff"));
        fs::write(odd("src"), "in src\n").unwrap();
        fs::write(odd("."), "at the root\n").unwrap();
        let h = host(f.root(), backend, |_| {});
        let r =
            sh(&h, "for x in src/name-* name-*; do echo changed >> \"$x\"; done; echo ok > src/after.txt");
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
        assert_eq!(fs::read(odd("src")).unwrap(), b"in src\nchanged\n", "{backend:?}");
        if backend == SandboxBackend::Bwrap {
            assert_eq!(fs::read(odd(".")).unwrap(), b"at the root\nchanged\n");
        }
        assert_eq!(f.read("src/after.txt"), "ok\n");
        // And a protected neighbour is still protected with such a name around.
        let r = sh(&h, "echo x > .git/HEAD");
        assert_ne!(code(&r), 0, "{backend:?}: {r}");
    });
}

// Project lock

#[test]
fn a_file_change_waits_for_a_running_exec() {
    use rustix::fs::{openat, Mode, OFlags, CWD};

    each_backend(|backend| {
        let f = Fixture::new();
        let gate = f.root().join("gate");
        // The program, because rustix has no `mkfifoat` on macOS.
        assert!(Command::new("mkfifo").arg(&gate).status().unwrap().success());
        // Keep the FIFO outside the staged overlay so both processes open the same pipe.
        let h = host(f.root(), backend, |c| c.allow.write = vec!["src".into()]);
        std::thread::scope(|scope| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let exec = scope.spawn(|| script(&h, "read line < gate; echo done"));
            // Opening the writer succeeds only once the shell is reading. Hold it open until
            // the file change has actually queued behind exec, then let the shell see EOF.
            let flags = OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let release = loop {
                match openat(CWD, &gate, flags, Mode::empty()) {
                    Ok(fd) => break fd,
                    Err(rustix::io::Errno::NXIO) if !exec.is_finished() && Instant::now() < deadline => {
                        std::thread::yield_now();
                    }
                    Err(e) => panic!("{backend:?}: exec did not open the gate: {e}"),
                }
            };
            let write =
                scope.spawn(|| call_tool(&h, "fs.write", json!({"path": "src/late.txt", "content": "x"})));
            while h.project_lock().waiting_writers() == 0 {
                assert!(!write.is_finished() && Instant::now() < deadline, "{backend:?}: no waiting write");
                std::thread::yield_now();
            }
            assert!(!f.root().join("src/late.txt").exists());
            drop(release);
            assert_eq!(code(&exec.join().unwrap().unwrap()), 0);
            write.join().unwrap().unwrap();
        });
        assert_eq!(f.read("src/late.txt"), "x");
    });
}

// Measurement, run by hand: cargo test -p ader --test sandbox_staging -- --ignored --nocapture

#[test]
#[ignore = "prints timings"]
fn measure_the_cost_of_a_call_per_backend() {
    for backend in [SandboxBackend::Off, SandboxBackend::Landlock, SandboxBackend::Bwrap] {
        if (backend == SandboxBackend::Landlock && landlock_problem().is_some())
            || (backend == SandboxBackend::Bwrap && bwrap_problem().is_some())
        {
            continue;
        }
        let f = Fixture::new();
        for i in 0..300 {
            fs::write(f.root().join("src").join(format!("f{i}.txt")), "x").unwrap();
        }
        let h = host(f.root(), backend, |c| c.allow.exec = vec!["sh".into()]);
        script(&h, "true").unwrap();
        let start = Instant::now();
        for _ in 0..30 {
            script(&h, "true").unwrap();
        }
        eprintln!(
            "MEASURED {backend:?}: {:.1} ms per call (sh -c true)",
            start.elapsed().as_secs_f64() * 1000.0 / 30.0
        );
        let start = Instant::now();
        for i in 0..10 {
            script(&h, &format!("echo x > src/new{i}.txt")).unwrap();
        }
        eprintln!(
            "MEASURED {backend:?}: {:.1} ms per call (one file written)",
            start.elapsed().as_secs_f64() * 1000.0 / 10.0
        );
    }
}
