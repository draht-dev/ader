//! What a second newcomer stumbled over (draht-dev/ader#64): programs without a network, a repository around the
//! project, and a `bwrap` ader cannot use. No network is needed: the programs here only say that there is none.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ader_config::{Config, SandboxBackend};
use ader_engine::CallContext;
use ader_hooks::Redactor;
use ader_tools::{ServiceProgram, ToolHost};
use common::{
    call, code, each_backend, landlock_problem, on_path, sh, task, tool_host, working_backends, Fixture,
};
use serde_json::{json, Value};
use tempfile::TempDir;

/// A host for `project` whose global file, in `place`, has this text.
fn with_global(project: &Path, place: &Path, backend: SandboxBackend, global: &str) -> ToolHost {
    let file = place.join("global.toml");
    fs::write(&file, global).unwrap();
    let mut config = Config::load_layered(Some(&file), project).unwrap();
    config.sandbox.backend = backend;
    config.allow.exec = vec!["sh".into(), "git".into()];
    tool_host(project, &config, Redactor::default(), None)
}

fn hint(result: &Value) -> &str {
    result["sandbox_hint"].as_str().unwrap_or_default()
}

const NET: &str = "[allow]\nnet = [\"registry.npmjs.org\"]\n";

#[test]
fn npm_is_told_not_to_wait_for_a_network_that_is_not_there() {
    let f = Fixture::new();
    let shown = |backend, global: &str| {
        let h = with_global(f.root(), f.outside(), backend, global);
        sh(&h, "env | grep -i 'npm_config_fetch' | sort")["stdout"].as_str().unwrap().to_owned()
    };
    let none = "npm_config_fetch_retries=0\npnpm_config_fetch_retries=0\n";
    each_backend(|backend| {
        assert_eq!(shown(backend, ""), none, "{backend:?}");
        // npm takes the name in either case, so the user's own entry is the only one.
        for own in ["npm_config_fetch_retries", "NPM_CONFIG_FETCH_RETRIES"] {
            let env = shown(backend, &format!("[sandbox.env]\n{own} = \"5\"\n"));
            let mut lines: Vec<&str> = env.lines().collect();
            lines.sort_unstable();
            let mut expected = [&format!("{own}=5"), "pnpm_config_fetch_retries=0"];
            expected.sort_unstable();
            assert_eq!(lines, expected, "{backend:?}");
        }
        if backend == SandboxBackend::Bwrap {
            assert_eq!(shown(backend, NET), "");
        }

        // An MCP server never has a network, and its own `env` counts most.
        let server = |env: Vec<(String, String)>, global: &str| {
            let script = "read -r line; echo \"got $npm_config_fetch_retries\"";
            let args = vec!["-c".to_owned(), script.to_owned()];
            let program = ServiceProgram { name: "sh".into(), args, env, global: true, sandbox: true };
            let (cancel, until) = (AtomicBool::new(false), Instant::now() + Duration::from_secs(60));
            let ctx = CallContext::new(until, &cancel);
            let h = with_global(f.root(), f.outside(), backend, global);
            let mut service = h.launcher().start(&program, &ctx).unwrap();
            service.send(b"go", until, &ctx).unwrap();
            String::from_utf8(service.receive(until, &ctx).unwrap()).unwrap()
        };
        assert_eq!(server(vec![], ""), "got 0", "{backend:?}");
        let own = vec![("npm_config_fetch_retries".to_owned(), "2".to_owned())];
        assert_eq!(server(own, ""), "got 2", "{backend:?}");
        if backend == SandboxBackend::Bwrap {
            assert_eq!(server(vec![], NET), "got 0");
        }
    });
    assert_eq!(shown(SandboxBackend::Off, ""), "");
}

/// Seen in both sandboxes: npm 11, pnpm 11, curl 8, wget 1, git 2, cargo 1.99, go 1.27 and uv 0.13; the last one is
/// what Python says of an address.
const NO_NETWORK: [&str; 9] = [
    "[ERR_PNPM_META_FETCH_FAIL] GET https://registry.npmjs.org/a: fetch failed",
    "npm error request to https://registry.npmjs.org/a failed, reason: getaddrinfo EAI_AGAIN registry.npmjs.org",
    "curl: (6) Could not resolve host: example.com",
    "wget: unable to resolve host address ‘example.com’",
    "fatal: unable to access 'https://github.com/a/b/': Could not resolve host: github.com",
    "  [6] Could not resolve hostname (Could not resolve host: index.crates.io)",
    "go: a.b/c@v1: Get \"https://p/a\": dial tcp: lookup p on [::1]:53: dial udp [::1]:53: socket: operation not permitted",
    "  cause: failed to lookup address information: Temporary failure in name resolution",
    "OSError: [Errno 101] Network is unreachable",
];

#[test]
fn a_program_that_misses_the_network_is_told_that_there_is_none_and_who_can_open_it() {
    let f = Fixture::new();
    let run = |h: &ToolHost, line: &str, rest: &str, timeout_s: u64| {
        // pnpm writes its errors to stdout.
        let to = if line.contains("PNPM") { 1 } else { 2 };
        let args = json!(["-c", format!("printf '%s\\n' \"$0\" >&{to}; {rest}"), line]);
        call(h, json!({"cmd": "sh", "args": args, "timeout_s": timeout_s})).unwrap()
    };
    each_backend(|backend| {
        let h = with_global(f.root(), f.outside(), backend, "");
        for line in NO_NETWORK {
            let r = run(&h, line, "exit 1", 60);
            for part in ["no network", "`net`", "[allow]", "global ader.toml", "Only the user"] {
                assert!(hint(&r).contains(part), "{backend:?}: {line}: no `{part}` in {r}");
            }
            // The refused socket of go is no refused file.
            assert!(!hint(&r).contains("tools.fs"), "{backend:?}: {r}");
        }
        let stopped = run(&h, NO_NETWORK[0], "sleep 60", 1);
        assert_eq!(stopped["timed_out"], true);
        assert!(hint(&stopped).contains("no network"), "{backend:?}: {stopped}");
        // It got over it, or failed for another reason. `enotfound` is in the names of two errors about files.
        assert_eq!(hint(&run(&h, NO_NETWORK[0], "exit 0", 60)), "", "{backend:?}");
        for other in ["assertion failed: network", "FileNotFoundError: [Errno 2] No such file: 'x'"] {
            assert_eq!(hint(&run(&h, other, "exit 1", 60)), "", "{backend:?}: {other}");
        }
        let refused = run(&h, "java.io.FileNotFoundException: a.yaml (Permission denied)", "exit 1", 60);
        assert_eq!(hint(&refused).contains("tools.fs"), backend == SandboxBackend::Landlock, "{refused}");
        assert!(!hint(&refused).contains("network"), "{backend:?}: {refused}");
        if backend == SandboxBackend::Bwrap {
            let open = with_global(f.root(), f.outside(), backend, NET);
            assert_eq!(hint(&run(&open, NO_NETWORK[1], "exit 1", 60)), "");
        }
    });
    let open = with_global(f.root(), f.outside(), SandboxBackend::Off, "");
    assert_eq!(hint(&run(&open, NO_NETWORK[1], "exit 1", 60)), "");
}

/// A repository with a project in a subfolder, and a worktree of it next to it.
struct Repository {
    _dir: TempDir,
    root: PathBuf,
}

impl Repository {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["repo/packages/app", "config", "elsewhere/app"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::write(root.join("repo/packages/app/a.txt"), "a\n").unwrap();
        let repository = Self { _dir: dir, root };
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "."],
            &["-c", "user.name=t", "-c", "user.email=t@example.org", "commit", "-qm", "the first one"],
            &["worktree", "add", "-q", "../wt", "-b", "side"],
        ] {
            let mut git = Command::new("git");
            git.current_dir(repository.at("repo")).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null");
            let out = git.env("GIT_CONFIG_SYSTEM", "/dev/null").output().unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        }
        repository
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    fn log(&self, project: &str, backend: SandboxBackend, global: &str) -> Value {
        let h = with_global(&self.at(project), &self.at("config"), backend, global);
        call(&h, json!({"cmd": "git", "args": ["log", "--oneline"]})).unwrap()
    }
}

const DISCOVERY: &str = "GIT_DISCOVERY_ACROSS_FILESYSTEM = \"1\"";

#[test]
fn a_repository_that_git_cannot_see_is_named_with_the_lines_that_open_it() {
    if !on_path("git") {
        eprintln!("SKIPPED: no git on PATH");
        return;
    }
    let m = Repository::new();
    each_backend(|backend| {
        for (project, folders, above) in [
            ("repo/packages/app", &["repo/.git"][..], true),
            ("wt", &["repo/.git"], false),
            ("wt/packages/app", &["repo/.git", "wt/.git"], true),
        ] {
            let r = m.log(project, backend, "");
            assert_ne!(code(&r), 0, "{backend:?}: {project}: {r}");
            let folders: Vec<PathBuf> = folders.iter().map(|folder| m.at(folder)).collect();
            let read = format!("read = {}", json!(folders));
            assert!(hint(&r).contains(&read), "{backend:?}: {project}: no `{read}` in {r}");
            assert_eq!(hint(&r).contains(DISCOVERY), above, "{backend:?}: {project}: {r}");
            assert!(hint(&r).contains("Only the user"), "{r}");
            assert!(!hint(&r).contains("read-only"), "{backend:?}: {project}: {r}");

            let env = if above { DISCOVERY } else { "" };
            let r = m.log(project, backend, &format!("[sandbox]\n{read}\n[sandbox.env]\n{env}\n"));
            assert_eq!(code(&r), 0, "{backend:?}: {project}: {r}");
            assert!(r["stdout"].as_str().unwrap().contains("the first one"), "{r}");
        }
        // Git versions differ in how they report a worktree whose common directory is inaccessible.
        let wt = with_global(&m.at("wt"), &m.at("config"), backend, "");
        let message = "fatal: gitfile does not point to a valid repository: .git";
        let r = sh(&wt, &format!("echo '{message}' >&2; exit 128"));
        assert!(hint(&r).contains(&m.at("repo/.git").display().to_string()), "{r}");
        // There is no repository.
        assert_eq!(hint(&m.log("elsewhere/app", backend, "")), "", "{backend:?}");
        // `git diff` says it in other words. What only speaks of it is no reason to name the folder above.
        let h = with_global(&m.at("repo/packages/app"), &m.at("config"), backend, "");
        let diff = call(&h, json!({"cmd": "git", "args": ["diff"]})).unwrap();
        assert!(hint(&diff).contains("read = "), "{backend:?}: {diff}");
        let spoken = sh(&h, "echo 'expected \"fatal: not a git repository\"' >&2; exit 1");
        assert_eq!(hint(&spoken), "", "{backend:?}: {spoken}");
        // A project that only claims to be a worktree of it must not have its history opened.
        let claim = format!("gitdir: {}\n", m.at("repo/.git/worktrees/wt").display());
        fs::write(m.at("elsewhere/app/.git"), claim).unwrap();
        let r = m.log("elsewhere/app", backend, "");
        fs::remove_file(m.at("elsewhere/app/.git")).unwrap();
        assert!(code(&r) != 0 && !hint(&r).contains("repo/.git"), "{backend:?}: {r}");
    });
}

/// The message comes from the real binary, because it looks its global file up in the environment.
#[test]
fn a_wrong_bwrap_path_is_to_be_corrected_in_the_file_that_sets_it() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (default, other) = (root.join("home/.config/ader"), root.join("other"));
    fs::create_dir_all(root.join("p")).unwrap();
    fs::write(root.join("p/ader.toml"), "[allow]\nexec = [\"true\"]\n").unwrap();
    // One that is on `PATH`, and a program that is no bubblewrap. Neither has to work for the message.
    let (on_path, wrong) = (root.join("bin/bwrap"), root.join("bin/other"));
    fs::create_dir_all(root.join("bin")).unwrap();
    for program in [&on_path, &wrong] {
        fs::write(program, "#!/bin/sh\nexit 7\n").unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(root.join("bin")).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    // What the refused script saw, or the warning.
    let run = |place: &Path, backend: &str, bwrap: &Path| {
        fs::create_dir_all(place).unwrap();
        let global = format!("[sandbox]\nbackend = \"{backend}\"\nbwrap_path = {}\n", json!(bwrap));
        fs::write(place.join("ader.toml"), global).unwrap();
        let script = "try { await tools.exec({ cmd: 'true' }) } \
                      catch (e) { await tools.fs.write({ path: 'said', content: e.message + '\\n' + e.hint }) }";
        let out = task::run(&root.join("p"), place, &[script], |c| {
            c.env("HOME", root.join("home")).env("PATH", &path);
            if place == default {
                c.env_remove("ADER_CONFIG_HOME");
            }
        });
        assert!(out.status.success(), "{out:?}");
        let warning =
            task::events(&out, "warning").first().map(|w| w["message"].as_str().unwrap().to_owned());
        warning.unwrap_or_else(|| fs::read_to_string(root.join("p/said")).unwrap())
    };
    let line = format!("`bwrap_path = {}`", json!(on_path));
    for (place, file, bwrap) in [
        (&default, "~/.config/ader/ader.toml".to_owned(), Path::new("/nonexistent/bwrap")),
        (&other, format!("{}/ader.toml", other.display()), &wrong),
    ] {
        let configured = bwrap.display().to_string();
        let refused = run(place, "bwrap", bwrap);
        let (message, hint) = refused.split_once('\n').unwrap();
        assert!(message.contains(&configured), "{message}");
        let correct = hint.find("correct `bwrap_path`").unwrap_or_else(|| panic!("{hint}"));
        assert!(correct < hint.find("backend = \"auto\"").unwrap(), "{hint}");
        assert!(hint.contains(&file) && hint.contains(&line), "no {file} or no {line} in {hint}");
        if landlock_problem().is_none() {
            let warning = run(place, "auto", bwrap);
            for part in [&configured, "correct `bwrap_path`", &file, &line] {
                assert!(warning.contains(part), "no {part} in {warning}");
            }
        }
    }
    // Where the line has been followed, there is nothing more to correct.
    let refused = run(&other, "bwrap", &on_path);
    assert!(refused.contains("backend = \"auto\"") && !refused.contains("bwrap_path"), "{refused}");
    assert!(!working_backends().is_empty() || landlock_problem().is_some());
}
