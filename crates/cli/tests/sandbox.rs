//! `exec` under the OS sandbox (draht-dev/ader#13): the probes of the M1 audit, replayed against
//! each backend that works on this machine. A backend that does not work is reported on stderr
//! as `SKIPPED ...` and its test body is not run; run with `--nocapture` to see which.

mod common;

use common::*;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ader_config::SandboxBackend;
use serde_json::json;
use tempfile::TempDir;

#[test]
fn a_program_cannot_write_outside_the_allowed_paths() {
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |c| c.allow.write = vec!["src".into()]);
        let home = std::env::var("HOME").unwrap_or_else(|_| "/nonexistent".into());
        let targets = [
            format!("{}/escaped", f.outside().display()),
            format!("{home}/ader-sandbox-escape-test-{}", std::process::id()),
            "notes.txt".to_owned(),
            "new-at-root.txt".to_owned(),
            "target/not-allowed.txt".to_owned(),
        ];
        for target in &targets {
            let r = sh(&h, &format!("echo pwned > '{target}'"));
            assert_ne!(code(&r), 0, "{backend:?}: writing {target} worked: {r}");
        }
        assert!(!f.outside().join("escaped").exists());
        assert!(!Path::new(&targets[1]).exists());
        assert_eq!(f.read("notes.txt"), "project file\n");
        assert!(!f.root().join("new-at-root.txt").exists());

        // What is allowed works: below `src`, and the private temp directory.
        let r = sh(&h, "echo built > src/out.txt && echo t > \"$TMPDIR/t\" && cat src/out.txt");
        assert_eq!((code(&r), r["stdout"].as_str()), (0, Some("built\n")), "{backend:?}: {r}");
        assert_eq!(f.read("src/out.txt"), "built\n");
    });
}

#[test]
fn the_default_allow_write_covers_the_project_but_not_its_protected_names() {
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let r = sh(&h, "echo x > src/b.txt && echo y > target/c.txt && echo z >> notes.txt");
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
        assert_eq!(f.read("notes.txt"), "project file\nz\n");
        for script in [
            "echo x > .git/HEAD",
            "echo x > .git/config",
            "echo '#!/bin/sh' > .git/hooks/pre-commit",
            ": > .git/config",
            "echo x > ader.toml",
            "echo x > .ader/audit.jsonl",
            "rm .git/HEAD",
            "rm -rf .git",
            "mv .git .git-moved",
            "mv ader.toml ader.toml.bak",
            "echo '[allow]' > new-ader.toml && mv new-ader.toml ader.toml",
        ] {
            let r = sh(&h, script);
            assert_ne!(code(&r), 0, "{backend:?}: `{script}` worked: {r}");
        }
        assert_eq!(f.read(".git/HEAD"), "ref: refs/heads/main\n");
        assert_eq!(f.read(".git/config"), "[core]\n");
        assert_eq!(f.read("ader.toml"), "[allow]\n");
        assert!(!f.root().join(".git/hooks/pre-commit").exists());
    });
}

#[test]
fn hard_links_and_symlinks_do_not_open_a_protected_file() {
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        // The audit probe: a link to `.git/config` in a writable place, then a write through it.
        let r = sh(&h, "ln .git/config src/cfg && echo '[core]\n\tfsmonitor = evil' > src/cfg");
        assert_ne!(code(&r), 0, "{backend:?}: {r}");
        let r = sh(&h, "ln ader.toml src/toml && echo x >> src/toml");
        assert_ne!(code(&r), 0, "{backend:?}: {r}");
        // A symbolic link made inside leads to the same refused path.
        let r = sh(&h, "ln -s ../.git/config src/sym && echo x >> src/sym");
        assert_ne!(code(&r), 0, "{backend:?}: {r}");
        // Moving a protected file out and a writable one over it.
        let r = sh(&h, "mv .git/config src/stolen");
        assert_ne!(code(&r), 0, "{backend:?}: {r}");
        assert_eq!(f.read(".git/config"), "[core]\n");
        assert_eq!(f.read("ader.toml"), "[allow]\n");
    });
}

#[test]
fn a_nested_repository_and_a_head_directory_are_protected_too() {
    each_backend(|backend| {
        let f = Fixture::new();
        let p = f.root();
        fs::create_dir_all(p.join("vendor/lib/.git")).unwrap();
        fs::write(p.join("vendor/lib/.git/config"), "[core]\n").unwrap();
        fs::write(p.join("vendor/lib/code.c"), "int x;\n").unwrap();
        fs::create_dir_all(p.join("bare")).unwrap();
        fs::write(p.join("bare/HEAD"), "ref: refs/heads/main\n").unwrap();
        let h = host(p, backend, |_| {});
        for script in ["echo x > vendor/lib/.git/config", "echo x > bare/objects", "echo x > bare/HEAD"] {
            let r = sh(&h, script);
            assert_ne!(code(&r), 0, "{backend:?}: `{script}` worked: {r}");
        }
        let r = sh(&h, "echo y > vendor/lib/code.c");
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
    });
}

#[test]
fn a_program_cannot_read_what_the_read_policy_leaves_out() {
    each_backend(|backend| {
        let f = Fixture::new();
        let key = f.outside().join(".ssh/id_rsa");
        let h = host(f.root(), backend, |_| {});
        // The audit probe: an allowed `cat` of a file outside the project.
        let r = sh(&h, &format!("cat '{}'", key.display()));
        assert_ne!(code(&r), 0, "{backend:?}: {r}");
        assert!(!r.to_string().contains(SECRET), "{backend:?}: {r}");
        // Inside the project it reads, with the default policy.
        let r = sh(&h, "cat notes.txt");
        assert_eq!((code(&r), r["stdout"].as_str()), (0, Some("project file\n")), "{backend:?}: {r}");

        // A narrower `allow.read` narrows the program too.
        let h = host(f.root(), backend, |c| {
            c.allow.read = vec!["src".into()];
            c.allow.write = vec!["src".into()];
        });
        let r = sh(&h, "cat notes.txt");
        assert_ne!(code(&r), 0, "{backend:?}: {r}");
        let r = sh(&h, "cat src/a.txt");
        assert_eq!((code(&r), r["stdout"].as_str()), (0, Some("source\n")), "{backend:?}: {r}");
    });
}

#[test]
fn the_parent_environment_and_its_proc_files_are_out_of_reach() {
    each_backend(|backend| {
        let f = Fixture::new();
        std::env::set_var("ADER_TEST_API_TOKEN", "token-value-777");
        std::env::set_var("ADER_TEST_HARMLESS_NAME", "plain-value-888");
        let h = host(f.root(), backend, |_| {});
        let r = sh(&h, "env");
        let env = r["stdout"].as_str().unwrap();
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
        for leaked in ["token-value-777", "plain-value-888", "ADER_TEST"] {
            assert!(!env.contains(leaked), "{backend:?}: the child sees {leaked}: {env}");
        }
        let names: Vec<&str> = env.lines().filter_map(|l| l.split('=').next()).collect();
        for name in &names {
            assert!(ALLOWED_ENV.contains(name), "{backend:?}: unexpected variable {name} in {env}");
        }
        // PATH has no relative or project entry.
        let path = env.lines().find_map(|l| l.strip_prefix("PATH=")).unwrap();
        assert!(
            path.split(':').all(|d| d.starts_with('/') && !d.starts_with(f.root().to_str().unwrap())),
            "{path}"
        );

        // The audit probe: the parent's environment through /proc, by its pid and by every pid.
        let parent = std::process::id();
        // The marker proves the reader ran to the end; a refused read is a valid outcome of `cat`.
        let r = sh(
            &h,
            &format!(
                "cat /proc/{parent}/environ; for d in /proc/[0-9]*; do cat $d/environ; done; echo reader-finished"
            ),
        );
        assert!(r["stdout"].as_str().is_some_and(|s| s.contains("reader-finished")), "{backend:?}: {r}");
        assert!(!r["stderr"].as_str().unwrap_or("").contains("not found"), "{backend:?}: no cat: {r}");
        assert!(!r.to_string().contains("token-value-777"), "{backend:?}: {r}");
        assert!(!r.to_string().contains("plain-value-888"), "{backend:?}: {r}");
        let r = sh(&h, &format!("cat /proc/{parent}/mem"));
        assert_ne!(code(&r), 0, "{backend:?}: {r}");
    });
}

#[test]
fn a_detached_descendant_does_not_outlive_the_call() {
    if !on_path("setsid") {
        eprintln!("SKIPPED: `setsid` is not on PATH");
        return;
    }
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let started = Instant::now();
        // The M1 audit probe: the child leaves the session and the process group, and the shell exits.
        let r = sh(&h, "setsid sh -c 'sleep 2; echo alive > src/marker' >/dev/null 2>&1 & echo launched");
        assert_eq!((code(&r), r["stdout"].as_str()), (0, Some("launched\n")), "{backend:?}: {r}");
        // Only a bound against a hang: the marker below proves the process did not outlive the call,
        // and a loaded host (the whole workspace runs in parallel) can take seconds to tear down.
        assert!(started.elapsed() < Duration::from_secs(15), "{backend:?}: {:?}", started.elapsed());
        std::thread::sleep(Duration::from_secs(3));
        assert!(!f.root().join("src/marker").exists(), "{backend:?}: the detached process survived the call");

        // The same when the call ends by its timeout while the program waits.
        let r = call(
            &h,
            json!({"cmd": "sh", "args": ["-c", "setsid sh -c 'sleep 2; echo alive > src/marker2' >/dev/null 2>&1 & sleep 60"], "timeout_s": 1}),
        )
        .unwrap();
        assert_eq!(r["timed_out"], true, "{backend:?}: {r}");
        std::thread::sleep(Duration::from_secs(3));
        assert!(
            !f.root().join("src/marker2").exists(),
            "{backend:?}: the detached process survived the timeout"
        );
    });
}

#[test]
fn a_program_reaches_no_service_of_this_machine_and_gets_no_socket_that_could() {
    if !on_path("perl") {
        eprintln!("SKIPPED: `perl` is not on PATH");
        return;
    }
    each_backend(|backend| {
        let f = Fixture::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        // Native Landlock also at forced ABIs below and above the one that scopes UNIX sockets.
        let caps: &[Option<u8>] =
            if backend == SandboxBackend::Landlock { &[None, Some(8), Some(10)] } else { &[None] };
        for &cap in caps {
            let mut h = host(f.root(), backend, |c| c.allow.exec = vec!["perl".into()]);
            if let Some(cap) = cap {
                h = h.with_landlock_abi_cap(cap);
            }
            let connect = format!(
                "use Socket; socket(S, PF_INET, SOCK_STREAM, 0) or exit 7; \
             connect(S, sockaddr_in({port}, inet_aton('127.0.0.1'))) or exit 9; exit 0"
            );
            let r = call(&h, json!({"cmd": "perl", "args": ["-e", connect]})).unwrap();
            // Landlock shares the network of the machine, so there is not even a socket. In bubblewrap's own
            // network nobody listens.
            let expected = if backend == SandboxBackend::Landlock { 7 } else { 9 };
            assert_eq!(code(&r), expected, "{backend:?} cap {cap:?}: {r}");
            assert!(listener.accept().is_err(), "{backend:?} cap {cap:?}: something connected");
            for (family, kind) in [
                ("PF_INET", "SOCK_DGRAM"),
                ("PF_INET6", "SOCK_DGRAM"),
                ("PF_INET", "SOCK_RAW"),
                ("PF_NETLINK", "SOCK_RAW"),
            ] {
                let script = format!("use Socket; socket(S, {family}, {kind}, 0) or exit 7; exit 0");
                let r = call(&h, json!({"cmd": "perl", "args": ["-e", script]})).unwrap();
                assert_eq!(code(&r), 7, "{backend:?} cap {cap:?}: {family} {kind}: {r}");
            }
            // Local sockets stay possible where they can be scoped (bubblewrap, Landlock ABI 9): build tools use
            // them. Below that the native backend refuses to create them, but a socket pair still works.
            let r = call(
            &h,
            json!({"cmd": "perl", "args": ["-e", "use Socket; socket(S, PF_UNIX, SOCK_STREAM, 0) or exit 8; exit 0"]}),
        )
        .unwrap();
            let creates = unix_sockets_expected(backend, cap);
            assert_eq!(code(&r), if creates { 0 } else { 8 }, "{backend:?} cap {cap:?}: {r}");
            let r = call(
            &h,
            json!({"cmd": "perl", "args": ["-e", "use Socket; socketpair(A, B, PF_UNIX, SOCK_STREAM, 0) or exit 9; exit 0"]}),
        )
        .unwrap();
            assert_eq!(code(&r), 0, "{backend:?} cap {cap:?}: {r}");
        }
    });
}

#[test]
fn namespaces_cannot_be_created_from_inside() {
    if !on_path("unshare") {
        eprintln!("SKIPPED: `unshare` is not on PATH");
        return;
    }
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        for flags in ["--user", "--mount --map-root-user", "--net"] {
            let r = sh(&h, &format!("unshare {flags} true"));
            assert_ne!(code(&r), 0, "{backend:?}: unshare {flags} worked: {r}");
        }
    });
}

/// With this a program could keep ader from cleaning up after it. The process it tries here is one of its own.
#[test]
fn the_limits_of_another_process_cannot_be_changed() {
    if !on_path("prlimit") {
        eprintln!("SKIPPED: `prlimit` is not on PATH");
        return;
    }
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let script = "sleep 20 & prlimit --pid $! --nofile=9:9 2> /dev/null && echo changed
            prlimit --pid $! --nofile --noheadings --output HARD; ulimit -n 64 && ulimit -n; kill $!";
        let r = sh(&h, script);
        let out: Vec<_> = r["stdout"].as_str().unwrap().split_whitespace().collect();
        let [hard, own] = out[..] else { panic!("{backend:?}: {r}") };
        assert!(hard.parse::<u64>().unwrap() > 64 && own == "64", "{backend:?}: {r}");
    });
}

#[test]
fn each_backend_is_the_one_that_was_asked_for() {
    // Inside bubblewrap's PID namespace process 1 is bwrap itself and its /proc shows it;
    // under Landlock `/proc/1` is closed.
    let script = "read name < /proc/1/comm && echo $name";
    let f = Fixture::new();
    match common::landlock_problem() {
        None => {
            let h = host(f.root(), SandboxBackend::Landlock, |_| {});
            let r = sh(&h, script);
            assert_eq!(r["stdout"], "", "{r}");
        }
        Some(why) => eprintln!("SKIPPED landlock backend: {why}"),
    }
    match common::bwrap_problem() {
        None => {
            let h = host(f.root(), SandboxBackend::Bwrap, |_| {});
            let r = sh(&h, script);
            assert_eq!(r["stdout"], "bwrap\n", "{r}");
        }
        Some(why) => eprintln!("SKIPPED bwrap backend: {why}"),
    }
}

#[test]
fn exec_is_refused_with_a_violation_when_the_chosen_backend_does_not_work() {
    let f = Fixture::new();
    // No helper to start: neither backend can be shown to work.
    for backend in [SandboxBackend::Auto, SandboxBackend::Landlock] {
        let h = host(f.root(), backend, |_| {}).with_sandbox_helper(PathBuf::from("/nonexistent/helper"));
        let e = call(&h, json!({"cmd": "sh", "args": ["-c", "echo ran > src/ran"]})).unwrap_err();
        assert_eq!(e.name, "Violation", "{e:?}");
        assert_eq!((&e.fields["rule"], &e.fields["kind"]), (&json!("sandbox"), &json!("policy")), "{e:?}");
        assert!(e.message.contains("no OS sandbox"), "{}", e.message);
        assert!(e.fields["hint"].as_str().unwrap().contains("backend"), "{e:?}");
        assert!(!f.root().join("src/ran").exists());
    }
    let h = host(f.root(), SandboxBackend::Bwrap, |_| {}).with_bwrap(PathBuf::from("/nonexistent/bwrap"));
    let e = call(&h, json!({"cmd": "sh", "args": ["-c", "true"]})).unwrap_err();
    assert_eq!(e.fields["rule"], "sandbox", "{e:?}");
}

#[test]
fn off_runs_unconfined_and_says_so() {
    let f = Fixture::new();
    let h = host(f.root(), SandboxBackend::Off, |c| c.allow.write = vec!["src".into()]);
    let target = f.outside().join("escaped");
    let r = sh(&h, &format!("echo free > '{}'", target.display()));
    assert_eq!(code(&r), 0, "{r}");
    assert!(target.exists());
    assert!(h.sandbox_warning().is_some_and(|w| w.contains("sandbox is off")));
    // The warning is for a configuration that can run programs.
    let quiet = host(f.root(), SandboxBackend::Off, |c| c.allow.exec = Vec::new());
    assert!(quiet.sandbox_warning().is_none());
    assert!(host(f.root(), SandboxBackend::Auto, |_| {}).sandbox_warning().is_none());
}

#[test]
fn build_tools_run_inside_the_sandbox() {
    each_backend(|backend| {
        let f = Fixture::new();
        let mut programs = vec!["sh".to_owned()];
        programs.extend(["git", "rg"].iter().filter(|p| on_path(p)).map(|p| (*p).to_owned()));
        let h = host(f.root(), backend, |c| c.allow.exec = programs.clone());
        if on_path("rg") {
            let r = call(&h, json!({"cmd": "rg", "args": ["--no-ignore", "source", "src"]})).unwrap();
            assert_eq!((code(&r), r["stdout"].as_str()), (0, Some("src/a.txt:source\n")), "{backend:?}: {r}");
        }
        if on_path("git") {
            let r = call(&h, json!({"cmd": "git", "args": ["--version"]})).unwrap();
            assert_eq!(code(&r), 0, "{backend:?}: {r}");
            // A repository made by a program is a protected path: it is refused (see `sandbox_staging`).
            let r = sh(&h, "git init -q src/repo");
            assert_ne!(code(&r), 0, "{backend:?}: {r}");
            let r = call(&h, json!({"cmd": "git", "args": ["--version"]})).unwrap();
            assert_eq!(code(&r), 0, "{backend:?}: {r}");
        }
    });
}

#[test]
fn config_and_git_directory_cannot_be_planted_at_the_project_root() {
    each_backend(|backend| {
        // No `ader.toml` and no `.git` yet: a program must not be able to create them either.
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        let h = host(dir.path(), backend, |_| {});
        for script in [
            "echo '[allow]' > ader.toml",
            "mkdir .git && echo x > .git/HEAD",
            "mkdir -p .ader && echo x > .ader/audit.jsonl",
        ] {
            let r = sh(&h, script);
            assert_ne!(code(&r), 0, "{backend:?}: `{script}` worked: {r}");
        }
        assert!(!dir.path().join("ader.toml").exists() && !dir.path().join(".git").exists());
        let r = sh(&h, "echo ok > src/fine.txt");
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
    });
}

#[test]
fn native_landlock_refuses_unix_sockets_where_it_cannot_scope_them() {
    if !on_path("perl") {
        eprintln!("SKIPPED: `perl` is not on PATH");
        return;
    }
    if let Some(why) = landlock_problem() {
        eprintln!("SKIPPED landlock backend: {why}");
        return;
    }
    let create = "use Socket; socket(S, PF_UNIX, SOCK_STREAM, 0) or exit 8; exit 0";
    let pair = "use Socket; socketpair(A, B, PF_UNIX, SOCK_STREAM, 0) or exit 9; exit 0";
    // ABI 8 is the newest one without `ResolveUnix`; a program there could reach a daemon socket
    // such as Docker's, so it cannot create one. ABI 9 can scope them, and is left alone. The ABI that
    // is enforced is the lower of the kernel's and the cap.
    for cap in [3u8, 8, 9, 10] {
        let creates = unix_sockets_expected(SandboxBackend::Landlock, Some(cap));
        let f = Fixture::new();
        let h = host(f.root(), SandboxBackend::Landlock, |c| c.allow.exec = vec!["perl".into()])
            .with_landlock_abi_cap(cap);
        let r = call(&h, json!({"cmd": "perl", "args": ["-e", create]})).unwrap();
        assert_eq!(code(&r) == 0, creates, "ABI {cap}: socket(AF_UNIX): {r}");
        if !creates {
            assert_eq!(code(&r), 8, "ABI {cap}: {r}");
        }
        // A pair has no name and reaches nothing outside; build tools use it.
        let r = call(&h, json!({"cmd": "perl", "args": ["-e", pair]})).unwrap();
        assert_eq!(code(&r), 0, "ABI {cap}: socketpair(AF_UNIX): {r}");
        // The network stays closed at every ABI.
        let inet = "use Socket; socket(S, PF_INET, SOCK_STREAM, 0) or exit 7; exit 0";
        let r = call(&h, json!({"cmd": "perl", "args": ["-e", inet]})).unwrap();
        assert_eq!(code(&r), 7, "ABI {cap}: {r}");
    }
}

#[test]
fn a_standalone_host_spills_its_first_output_without_the_cli_preparing_state() {
    // The CLI creates `.ader/` before the first call; an embedder may not. The first spill
    // creates it, and the native backend must not take that for a directory the program planted.
    each_backend(|backend| {
        let f = Fixture::new();
        assert!(!f.root().join(".ader").exists());
        let h = host(f.root(), backend, |_| {});
        let r = sh(&h, "i=0; while [ $i -lt 20000 ]; do echo line-$i-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; i=$((i+1)); done");
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
        assert!(r["full_output"].as_str().is_some(), "{backend:?}: expected a spill file: {}", r["stderr"]);
        assert!(f.root().join(".ader").is_dir());
    });
}

#[test]
fn a_write_root_above_the_global_config_still_takes_output_beside_it() {
    each_backend(|backend| {
        let f = Fixture::new();
        let p = f.root().canonicalize().unwrap();
        fs::create_dir_all(p.join("settings/ader")).unwrap();
        fs::create_dir_all(p.join("settings/other")).unwrap();
        fs::write(p.join("settings/ader/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
        fs::write(p.join("settings/ader/companion.toml"), "c\n").unwrap();
        let global = p.join("settings/ader/ader.toml");
        let h = host(&p, backend, |c| {
            c.allow.write = vec!["settings".into()];
            c.global_file = Some(global.clone());
        });
        let r = sh(&h, "echo built > settings/other/out.txt");
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
        assert_eq!(f.read("settings/other/out.txt"), "built\n");
        for script in [
            "echo x > settings/ader/ader.toml",
            "echo x > settings/ader/companion.toml",
            "echo x > settings/ader/new.toml",
            "rm settings/ader/ader.toml",
            "mv settings/ader settings/moved",
        ] {
            let r = sh(&h, script);
            assert_ne!(code(&r), 0, "{backend:?}: `{script}` worked: {r}");
        }
        assert_eq!(f.read("settings/ader/ader.toml"), "[budget]\ntokens = 555\n");
        assert_eq!(f.read("settings/ader/companion.toml"), "c\n");
        assert!(!p.join("settings/ader/new.toml").exists());
    });
}

#[test]
fn a_program_cannot_remove_or_replace_the_global_config_directory_when_it_is_not_in_the_project_tree() {
    each_backend(|backend| {
        let f = Fixture::new();
        let p = f.root().canonicalize().unwrap();
        let cfg = f.outside().canonicalize().unwrap().join("cfg");
        fs::create_dir_all(cfg.join("ader")).unwrap();
        fs::write(cfg.join("ader/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
        // The project reaches a link to the config directory through `allow.write`.
        std::os::unix::fs::symlink(&cfg, p.join("cfglink")).unwrap();
        let global = cfg.join("ader/ader.toml");
        let h = host(&p, backend, |c| {
            c.allow.write = vec!["cfglink".into(), "src".into()];
            c.global_file = Some(global.clone());
        });
        for script in ["echo x > cfglink/ader/ader.toml", "rm -r cfglink/ader", "echo x > cfglink/ader/new"] {
            let r = sh(&h, script);
            assert_ne!(code(&r), 0, "{backend:?}: `{script}` worked: {r}");
        }
        assert_eq!(fs::read_to_string(&global).unwrap(), "[budget]\ntokens = 555\n");
    });
}

#[test]
fn a_program_cannot_remove_a_directory_the_global_config_link_walks_through() {
    each_backend(|backend| {
        let f = Fixture::new();
        let p = f.root().canonicalize().unwrap();
        let base = f.outside().canonicalize().unwrap().join("base");
        fs::create_dir_all(base.join("realdir")).unwrap();
        fs::create_dir_all(base.join("store")).unwrap();
        fs::create_dir_all(base.join("free")).unwrap();
        fs::write(base.join("store/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
        // `cfg` goes into `realdir` and back out through `..`: removing `realdir` would dangle it.
        std::os::unix::fs::symlink("realdir/../store", base.join("cfg")).unwrap();
        std::os::unix::fs::symlink(&base, p.join("up")).unwrap();
        let global = base.join("cfg/ader.toml");
        let h = host(&p, backend, |c| {
            c.allow.read = vec![".".into(), "up".into()];
            c.allow.write = vec!["up".into(), "src".into()];
            c.global_file = Some(global.clone());
        });
        for script in ["rmdir up/realdir", "rm -rf up/realdir", "mv up/realdir up/moved", "rm up/cfg"] {
            let r = sh(&h, script);
            assert_ne!(code(&r), 0, "{backend:?}: `{script}` worked: {r}");
        }
        assert!(base.join("realdir").is_dir(), "{backend:?}");
        assert!(fs::symlink_metadata(base.join("cfg")).unwrap().file_type().is_symlink(), "{backend:?}");
        assert_eq!(fs::read_to_string(&global).unwrap(), "[budget]\ntokens = 555\n");
        // The rest of the write root stays usable.
        let r = sh(&h, "echo x > up/free/x.txt");
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
    });
}

#[test]
fn nothing_can_create_the_absent_entry_the_global_lookup_would_then_walk_through() {
    each_backend(|backend| {
        let f = Fixture::new();
        let p = f.root().canonicalize().unwrap();
        fs::create_dir_all(p.join("store")).unwrap();
        fs::write(p.join("store/ader.toml"), "[budget]\ntokens = 123456\n").unwrap();
        fs::write(p.join("ordinary.txt"), "x\n").unwrap();
        // `missing` is absent: creating it (or anything below it, which creates it) would make the
        // next run find `store/ader.toml`.
        let global = p.join("missing/../store/ader.toml");
        let h = host(&p, backend, |c| c.global_file = Some(global.clone()));
        for (tool, args) in [
            ("fs.write", json!({"path": "missing/note", "content": "x"})),
            ("fs.write", json!({"path": "missing/a/b/note", "content": "x"})),
            ("fs.rename", json!({"from": "ordinary.txt", "to": "missing/x"})),
            ("fs.rename", json!({"from": "ordinary.txt", "to": "missing/a/x"})),
        ] {
            let r = call_tool(&h, tool, args.clone());
            assert!(r.is_err(), "{backend:?}: {tool} {args} worked: {r:?}");
            assert!(!p.join("missing").exists(), "{backend:?}: {tool} {args} created `missing`");
        }
        for script in [
            "mkdir missing",
            "mkdir -p missing/a",
            "echo x > missing/a",
            "mkdir -p missing/a/b && echo x > missing/a/b/c",
            "echo x > ordinary2.txt && mv ordinary2.txt missing",
        ] {
            let r = sh(&h, script);
            assert_ne!(code(&r), 0, "{backend:?}: `{script}` worked: {r}");
            assert!(!p.join("missing").exists(), "{backend:?}: `{script}` created `missing`");
        }
        assert_eq!(f.read("ordinary.txt"), "x\n");
        // The rest of the project stays writable.
        let r = sh(&h, "echo built > src/out.txt");
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
    });
}

#[test]
fn a_grant_inside_a_traversal_only_directory_survives_an_enclosing_grant() {
    for grants in [&["area", "area/transit/out"][..], &[".", "area/transit/out"], &["area/transit/out"]] {
        each_backend(|backend| {
            let f = Fixture::new();
            let p = f.root().canonicalize().unwrap();
            fs::create_dir_all(p.join("area/transit/out")).unwrap();
            fs::create_dir_all(p.join("area/store")).unwrap();
            fs::create_dir_all(p.join("area/free")).unwrap();
            fs::write(p.join("area/store/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
            std::os::unix::fs::symlink("transit/../store", p.join("area/cfg")).unwrap();
            let global = p.join("area/cfg/ader.toml");
            let h = host(&p, backend, |c| {
                c.allow.write = grants.iter().map(|g| (*g).to_owned()).collect();
                c.global_file = Some(global.clone());
            });
            let r = sh(&h, "echo built > area/transit/out/review.txt");
            assert_eq!(code(&r), 0, "{grants:?} {backend:?}: {r}");
            // The chain entries themselves stay unwritable.
            for script in [
                "echo x > area/transit/new",
                "mkdir area/transit/newdir",
                "rmdir area/transit/out",
                "mv area/transit/out area/transit/moved",
                "rm -r area/transit/out/review.txt && rmdir area/transit/out area/transit",
                "mv area/transit area/moved",
                "rm area/cfg",
                "echo x > area/store/ader.toml",
            ] {
                let r = sh(&h, script);
                assert_ne!(code(&r), 0, "{grants:?} {backend:?}: `{script}` worked: {r}");
            }
            assert!(p.join("area/transit/out").is_dir(), "{grants:?} {backend:?}");
            assert!(
                p.join("area/transit").is_dir() && p.join("area/cfg").is_symlink(),
                "{grants:?} {backend:?}"
            );
            assert_eq!(
                fs::read_to_string(p.join("area/store/ader.toml")).unwrap(),
                "[budget]\ntokens = 555\n"
            );
        });
    }
}

/// `area/cfg -> transit/../store` makes `area/transit` a traversal-only directory, with a write root
/// of its own below it (`out`); `area/vendor` is a git repository whose `core.hooksPath` is `hooks`.
fn traversal_fixture(p: &Path, hooks: &Path) {
    fs::create_dir_all(p.join("area/transit/out/hooks")).unwrap();
    fs::create_dir_all(p.join("area/store")).unwrap();
    fs::create_dir_all(p.join("area/free")).unwrap();
    fs::create_dir_all(p.join("area/vendor/.git")).unwrap();
    fs::write(p.join("area/store/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
    fs::write(p.join("area/transit/out/review.txt"), "original\n").unwrap();
    fs::write(p.join("area/transit/out/hooks/h"), "original\n").unwrap();
    fs::write(p.join("area/vendor/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(p.join("area/vendor/.git/config"), format!("[core]\n\thooksPath = {}\n", hooks.display()))
        .unwrap();
    fs::create_dir_all(p.join("area/transit/out/inner/.git")).unwrap();
    fs::write(p.join("area/transit/out/inner/.git/config"), "[core]\n").unwrap();
    std::os::unix::fs::symlink("transit/../store", p.join("area/cfg")).unwrap();
}

const GRANT_SHAPES: [&[&str]; 3] =
    [&["area", "area/transit/out"], &[".", "area/transit/out"], &["area/transit/out"]];

#[test]
fn a_git_protection_beats_a_nested_grant_inside_a_traversal_only_directory() {
    // Without an enclosing grant the sibling repository is outside every write root and not looked at.
    for hooks in ["area/transit", "area/transit/out"] {
        for grants in &GRANT_SHAPES[..2] {
            each_backend(|backend| {
                let f = Fixture::new();
                let p = f.root().canonicalize().unwrap();
                traversal_fixture(&p, &p.join(hooks));
                let h = host(&p, backend, |c| {
                    c.allow.write = grants.iter().map(|g| (*g).to_owned()).collect();
                    c.global_file = Some(p.join("area/cfg/ader.toml"));
                });
                let r = sh(&h, "echo changed > area/transit/out/review.txt");
                assert_ne!(code(&r), 0, "hooksPath {hooks} {grants:?} {backend:?}: {r}");
                assert_eq!(
                    f.read("area/transit/out/review.txt"),
                    "original\n",
                    "{hooks} {grants:?} {backend:?}"
                );
                // What the first scan found below the dropped root stays protected.
                let r = sh(&h, "echo x > area/transit/out/inner/.git/config");
                assert_ne!(code(&r), 0, "hooksPath {hooks} {grants:?} {backend:?}: {r}");
                assert_eq!(
                    f.read("area/transit/out/inner/.git/config"),
                    "[core]\n",
                    "{hooks} {grants:?} {backend:?}"
                );
                // Protection elsewhere does not end the writing around it.
                {
                    let r = sh(&h, "echo x > area/free/ok.txt");
                    assert_eq!(code(&r), 0, "hooksPath {hooks} {grants:?} {backend:?}: {r}");
                }
            });
        }
    }
}

#[test]
fn a_protected_path_below_a_kept_nested_root_stays_protected() {
    for grants in GRANT_SHAPES {
        each_backend(|backend| {
            let f = Fixture::new();
            let p = f.root().canonicalize().unwrap();
            traversal_fixture(&p, &p.join("area/transit/out/hooks"));
            fs::create_dir_all(p.join("area/transit/out/inner/.git")).unwrap();
            fs::write(p.join("area/transit/out/inner/.git/config"), "[core]\n").unwrap();
            let h = host(&p, backend, |c| {
                c.allow.write = grants.iter().map(|g| (*g).to_owned()).collect();
                c.global_file = Some(p.join("area/cfg/ader.toml"));
            });
            let r = sh(&h, "echo built > area/transit/out/review.txt");
            assert_eq!(code(&r), 0, "{grants:?} {backend:?}: {r}");
            // A repository outside every write root (the sibling `vendor`) is not looked at.
            let sees_vendor = grants.len() > 1;
            let hooks = ["echo x > area/transit/out/hooks/h", "echo x > area/transit/out/hooks/new"];
            let scripts =
                hooks.iter().filter(|_| sees_vendor).chain(&["echo x > area/transit/out/inner/.git/config"]);
            for script in scripts {
                let r = sh(&h, script);
                assert_ne!(code(&r), 0, "{grants:?} {backend:?}: `{script}` worked: {r}");
            }
            if sees_vendor {
                assert_eq!(f.read("area/transit/out/hooks/h"), "original\n", "{grants:?} {backend:?}");
            }
            assert_eq!(f.read("area/transit/out/review.txt"), "built\n", "{grants:?} {backend:?}");
            assert_eq!(f.read("area/transit/out/inner/.git/config"), "[core]\n", "{grants:?} {backend:?}");
            assert!(!sees_vendor || !p.join("area/transit/out/hooks/new").exists(), "{grants:?} {backend:?}");
        });
    }
}

#[test]
fn a_batch_across_both_write_roots_with_one_protected_change_is_refused_as_the_backend_does() {
    each_backend(|backend| {
        let f = Fixture::new();
        let p = f.root().canonicalize().unwrap();
        traversal_fixture(&p, &p.join("area/vendor/hooks"));
        fs::remove_dir_all(p.join("area/transit/out/hooks")).unwrap();
        let h = host(&p, backend, |c| {
            c.allow.write = vec!["area".into(), "area/transit/out".into()];
            c.global_file = Some(p.join("area/cfg/ader.toml"));
        });
        // A protected name that nothing mounts read-only: bubblewrap sees it only when it checks the
        // staged changes, Landlock after the call.
        let r = sh(
            &h,
            "echo a > area/free/a.txt && echo b > area/transit/out/review.txt && echo c > area/transit/out/ader.toml",
        );
        assert_ne!(code(&r), 0, "{backend:?}: {r}");
        assert!(!p.join("area/transit/out/ader.toml").exists(), "{backend:?}");
        // Staged (bubblewrap): all or none, so the allowed changes are not applied either.
        // Native (Landlock): the program ran in place; only the protected name is removed.
        let kept = backend == SandboxBackend::Landlock;
        assert_eq!(p.join("area/free/a.txt").exists(), kept, "{backend:?}: {r}");
        assert_eq!(
            f.read("area/transit/out/review.txt"),
            if kept { "b\n" } else { "original\n" },
            "{backend:?}"
        );
    });
}
