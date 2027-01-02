//! What ader says to somebody who does not know it yet: a message names what is wrong (the path, the variable, the
//! provider, the number) and never a credential. No network.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;

use ader_config::SandboxBackend;
use common::{call, each_backend, host, landlock_problem, sh, working_backends, Fixture};
use serde_json::{json, Value};
use tempfile::TempDir;

const KEY: &str = "sk-test-key-123456";
/// Parts of a base URL and of a proxy URL that can be credentials.
const PATH_SECRET: &str = "tenant-9f3a77c1e5";
const PROXY_SECRET: &str = "hunter2-hunter2";

/// Status, headers and body.
type Reply = (u16, &'static str, String);

/// Answers one request per reply.
fn mock(replies: Vec<Reply>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for (status, headers, body) in replies {
            let Ok((mut conn, _)) = listener.accept() else { return };
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let head = format!("HTTP/1.1 {status} X\r\nconnection: close\r\n{headers}\r\n\r\n");
            let _ = conn.write_all(head.as_bytes()).and_then(|()| conn.write_all(body.as_bytes()));
        }
    });
    url
}

/// An answer: text, or one script per entry of `scripts`.
fn answer(scripts: &[&str]) -> Reply {
    let mut events = vec![json!({"type": "message_start", "message": {"id": "m", "model": "x",
        "usage": {"input_tokens": 5, "output_tokens": 1}}})];
    for (index, code) in scripts.iter().enumerate() {
        events.extend([
            json!({"type": "content_block_start", "index": index, "content_block":
                {"type": "tool_use", "id": format!("toolu_{index}"), "name": "codemode", "input": {}}}),
            json!({"type": "content_block_delta", "index": index, "delta":
                {"type": "input_json_delta", "partial_json": json!({"code": code}).to_string()}}),
            json!({"type": "content_block_stop", "index": index}),
        ]);
    }
    if scripts.is_empty() {
        events.push(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "ok"}}));
        events.push(json!({"type": "content_block_stop", "index": 0}));
    }
    let stop = if scripts.is_empty() { "end_turn" } else { "tool_use" };
    events.push(
        json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 2}}),
    );
    events.push(json!({"type": "message_stop"}));
    let body = events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()));
    (200, "content-type: text/event-stream", body.collect())
}

/// ader in a project of its own, with a home of its own and no variables but the ones given.
fn ader(dir: &TempDir, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ader"));
    cmd.current_dir(dir.path()).env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default());
    cmd.env("HOME", dir.path().join("home")).envs(env.iter().copied()).args(args);
    cmd.stdin(Stdio::null()).output().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn events(out: &Output, kind: &str) -> Vec<Value> {
    let text = String::from_utf8(out.stdout.clone()).unwrap();
    let all = text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap());
    all.filter(|e| e["type"] == kind).collect()
}

fn assert_names(text: &str, names: &[&str]) {
    for name in names {
        assert!(text.contains(name), "`{name}` is missing: {text}");
    }
}

#[test]
fn landlock_in_place_of_bubblewrap_is_said_once_with_the_reason() {
    if let Some(why) = landlock_problem() {
        eprintln!("SKIPPED: {why}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("home/.config/ader");
    fs::create_dir_all(&global).unwrap();
    let settings = "[allow]\nexec = [\"true\"]\n[sandbox]\nbwrap_path = \"/nonexistent/bwrap\"\n";
    fs::write(global.join("ader.toml"), settings).unwrap();
    let run = |project: &str, mode: &str| {
        fs::write(dir.path().join("ader.toml"), project).unwrap();
        let exec = "await tools.exec({cmd: 'true'}); await tools.exec({cmd: 'true'})";
        let url = mock(vec![answer(&["return 1"]), answer(&[exec, exec]), answer(&[])]);
        let out = ader(
            &dir,
            &[("ANTHROPIC_API_KEY", KEY), ("ANTHROPIC_BASE_URL", &url)],
            &["--mode", mode, "-p", "t"],
        );
        assert!(out.status.success(), "{}", stderr(&out));
        out
    };
    let said = |out: &Output| -> Vec<String> {
        stderr(out).lines().filter(|l| l.contains("Landlock")).map(str::to_owned).collect()
    };
    let auto = "[allow]\nexec = [\"true\"]\n";
    let lines = said(&run(auto, "text"));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_names(&lines[0], &["/nonexistent/bwrap", "docs/sandbox.md"]);

    let out = run(auto, "json");
    let warnings = events(&out, "warning");
    assert_eq!((warnings.len(), said(&out).len()), (1, 1), "{warnings:?}");
    assert_names(warnings[0]["message"].as_str().unwrap(), &["Landlock", "/nonexistent/bwrap"]);

    // Nor is a program that a rule kept from starting worth a line: none ran under Landlock.
    let denied = said(&run(&format!("{auto}[hooks]\ndeny = [\"exec:true\"]\n"), "text"));
    assert_eq!(denied, Vec::<String>::new());

    // Who asked for Landlock is told nothing.
    let chosen = said(&run(&format!("{auto}[sandbox]\nbackend = \"landlock\"\n"), "text"));
    assert_eq!(chosen, Vec::<String>::new());
}

#[test]
fn a_refused_write_in_git_says_so_and_a_refused_removal_names_the_tool_that_removes() {
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let hint = |script: &str| sh(&h, script)["sandbox_hint"].as_str().unwrap_or_default().to_owned();
        let git = hint("echo x > .git/index.lock");
        assert!(git.contains("`.git`") && !git.contains("tools.fs"), "{backend:?}: {git}");
        // A folder with a similar name is no repository.
        assert!(!hint("echo '/x/.gitignore: Permission denied' >&2; exit 1").contains("`.git`"));
        assert_eq!(hint("echo '.git/x: Permission denied' >&2"), "", "it succeeded");
        if backend == SandboxBackend::Landlock {
            let remove = hint("rm notes.txt");
            assert!(remove.contains("tools.fs.remove") && !remove.contains("tools.fs.write"), "{remove}");
            for create in ["mkdir dist", "mkdir remove-me", "touch deleted.txt", "echo x > delete"] {
                assert_names(&hint(create), &["tools.fs.write"]);
            }
        }
    });
}

#[test]
fn a_program_that_ader_stopped_has_no_code_and_a_signal_counts_from_128() {
    for backend in working_backends().into_iter().chain([SandboxBackend::Off]) {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let run = |script: &str, timeout_s: u64| {
            call(&h, json!({"cmd": "sh", "args": ["-c", script], "timeout_s": timeout_s})).unwrap()
        };
        let stopped = run("sleep 20", 1);
        assert_eq!((&stopped["timed_out"], &stopped["code"]), (&json!(true), &Value::Null), "{backend:?}");
        let codes = ["kill -9 $$", "kill -TERM $$", "exit 3"].map(|s| run(s, 20)["code"].clone());
        assert_eq!(codes, [json!(137), json!(143), json!(3)], "{backend:?}");
    }
}

#[test]
fn a_missing_key_names_the_model_its_variables_and_the_provider_that_has_one() {
    let dir = tempfile::tempdir().unwrap();
    let error = |env: &[(&str, &str)], args: &[&str]| {
        let out = ader(&dir, env, &[&["-p", "t"][..], args].concat());
        assert_eq!(out.status.code(), Some(1));
        stderr(&out).lines().next().unwrap().to_owned()
    };
    let e = error(&[("OPENROUTER_API_KEY", KEY)], &[]);
    assert_names(&e, &["anthropic/claude-haiku-5-5", "default", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]);
    assert_names(&e, &["--model", "openrouter"]);
    assert!(!e.contains("openai") && !e.contains(KEY), "{e}");

    let e = error(&[("ANTHROPIC_API_KEY", KEY)], &["--model", "openai/gpt-4o"]);
    assert_names(&e, &["openai/gpt-4o", "OPENAI_API_KEY", "--model", "anthropic"]);
    assert!(!e.contains("default"), "{e}");
    assert!(!error(&[], &[]).contains("openrouter"), "no other provider has a key");
}

#[test]
fn a_project_folder_that_cannot_be_used_is_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("file.md"), "x").unwrap();
    // Neither can be entered; the second one can be listed.
    for (name, mode) in [("shut", 0o000), ("listed", 0o400)] {
        fs::create_dir(dir.path().join(name)).unwrap();
        fs::set_permissions(dir.path().join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    // Root enters them all the same.
    let closed = fs::read_dir(dir.path().join("shut")).is_err();
    for (path, what) in [
        ("nope", "does not exist"),
        ("file.md", "not a directory"),
        ("shut", "cannot be opened"),
        ("listed", "cannot be opened"),
    ] {
        if what == "cannot be opened" && !closed {
            continue;
        }
        let env = [("ANTHROPIC_API_KEY", KEY), ("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")];
        // Before the task is read: this one is empty, which is an error of its own.
        let out = ader(&dir, &env, &["-C", path, "--mode", "json", "-p", "-"]);
        assert_eq!(out.status.code(), Some(2), "{path}: {}", stderr(&out));
        let errors = events(&out, "error");
        assert_eq!((errors.len(), &errors[0]["exit_code"]), (1, &json!(2)), "{path}");
        assert_names(stderr(&out).lines().next().unwrap(), &[path, what]);
    }
    for name in ["shut", "listed"] {
        fs::set_permissions(dir.path().join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn a_project_folder_that_can_only_be_entered_is_used() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("p");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("notes.txt"), "draft").unwrap();
    fs::write(project.join("ader.toml"), "[allow]\nread = [\"notes.txt\"]\nwrite = []\n").unwrap();
    fs::set_permissions(&project, fs::Permissions::from_mode(0o100)).unwrap();
    let url = mock(vec![answer(&["return (await tools.fs.read({path: 'notes.txt'})).content"]), answer(&[])]);
    let env = [("ANTHROPIC_API_KEY", KEY), ("ANTHROPIC_BASE_URL", url.as_str())];
    let out = ader(&dir, &env, &["-C", "p", "--no-session", "--mode", "json", "-p", "t"]);
    fs::set_permissions(&project, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let ends = events(&out, "script_end");
    assert_eq!((ends.len(), &ends[0]["ok"]), (1, &json!(true)), "{ends:?}");
}

#[test]
fn a_model_without_a_provider_is_told_what_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let error = || stderr(&ader(&dir, &[("ANTHROPIC_API_KEY", KEY)], &["-p", "t", "--model", "claude-x-9"]));
    let without = error();
    let first = without.lines().next().unwrap();
    assert_names(first, &["claude-x-9", "provider", "anthropic/claude-haiku-5-5", ".draht/router.json"]);
    assert!(first.starts_with("ader: "), "the file is not what is wrong: {first}");
    // A link is refused as one, whether or not the file is there where it leads.
    fs::create_dir(dir.path().join("elsewhere")).unwrap();
    std::os::unix::fs::symlink("elsewhere", dir.path().join(".draht")).unwrap();
    assert_names(&error(), &["symbolic link"]);
    fs::remove_file(dir.path().join(".draht")).unwrap();
    fs::create_dir(dir.path().join(".draht")).unwrap();
    let role = json!({"primary": {"provider": "anthropic", "model": "m"}});
    fs::write(dir.path().join(".draht/router.json"), json!({"plan": role, "implement": role}).to_string())
        .unwrap();
    assert_names(&error(), &["claude-x-9", "`plan`", "`implement`"]);
}

/// Everything a run wrote: both streams and the session log.
fn written(dir: &Path, out: &Output) -> String {
    let mut all = stderr(out) + &String::from_utf8_lossy(&out.stdout);
    for file in fs::read_dir(dir.join(".ader/sessions")).into_iter().flatten().flatten() {
        all += &fs::read_to_string(file.path()).unwrap();
    }
    all
}

#[test]
fn a_network_error_names_provider_address_variable_and_proxy_and_nothing_secret() {
    let page = || (200, "content-type: text/html; charset=utf-8", "<p>please log in</p>".to_owned());
    let run = |base: (&str, &str), model: &str, proxy: Option<&str>| {
        let dir = tempfile::tempdir().unwrap();
        let mut env = vec![("ANTHROPIC_API_KEY", KEY), ("OPENROUTER_API_KEY", KEY), base];
        env.extend(proxy.map(|url| ("HTTP_PROXY", url)));
        let out = ader(&dir, &env, &["--mode", "json", "-p", "t", "--model", model]);
        assert_eq!(out.status.code(), Some(1));
        let all = written(dir.path(), &out);
        for secret in [KEY, PATH_SECRET, PROXY_SECRET, "proxy-user"] {
            assert!(!all.contains(secret), "{secret}: {all}");
        }
        events(&out, "error")[0]["message"].as_str().unwrap().to_owned()
    };
    for (var, model, provider) in [
        ("ANTHROPIC_BASE_URL", "anthropic/m", "anthropic"),
        ("OPENROUTER_BASE_URL", "openrouter/a/m", "openrouter"),
        ("OPENAI_COMPAT_BASE_URL", "openai-compat/m", "openai-compat"),
    ] {
        let e = run((var, &format!("http://127.0.0.1:1/{PATH_SECRET}/v1")), model, None);
        assert_names(&e, &[provider, "http://127.0.0.1:1", var]);
        assert!(!e.contains("proxy"), "{e}");

        let url = mock(vec![page()]);
        let e = run((var, &format!("{url}/{PATH_SECRET}")), model, None);
        assert_names(&e, &[provider, &url, var, "text/html"]);
    }
    let proxy = format!("http://proxy-user:{PROXY_SECRET}@127.0.0.1:2/{PATH_SECRET}");
    let base = ("ANTHROPIC_BASE_URL", "http://127.0.0.1:1");
    let e = run(base, "anthropic/m", Some(&proxy));
    assert_names(&e, &["proxy", "127.0.0.1:2", "http://127.0.0.1:1"]);
}

/// The provider's own words stay, without the part of the address that may be a credential.
#[test]
fn an_error_of_the_provider_names_the_variable_the_attempts_or_the_option_to_look_at() {
    let run = |auth: &str, base: &str, model: &str, status: u16, kind: &str, text: &str, times: usize| {
        let body =
            json!({"error": {"type": kind, "message": format!("{text} (POST /{PATH_SECRET}/v1/x, {KEY})")}});
        let reply = (status, "content-type: application/json\r\nretry-after: 0", body.to_string());
        let url = format!("{}/{PATH_SECRET}", mock(vec![reply; times]));
        let dir = tempfile::tempdir().unwrap();
        let out = ader(&dir, &[(auth, KEY), (base, &url)], &["--mode", "json", "-p", "t", "--model", model]);
        assert_eq!(out.status.code(), Some(1));
        let all = written(dir.path(), &out);
        assert!(!all.contains(KEY) && !all.contains(PATH_SECRET), "{all}");
        let error = events(&out, "error")[0]["message"].as_str().unwrap().to_owned();
        assert_names(&error, &[text]);
        assert!(!error.contains('\n'), "{error}");
        error
    };
    for (auth, base, model) in [
        ("ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "anthropic/claude-x-9"),
        ("ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", "anthropic/claude-x-9"),
        ("OPENAI_API_KEY", "OPENAI_BASE_URL", "openai/claude-x-9"),
        ("OPENROUTER_API_KEY", "OPENROUTER_BASE_URL", "openrouter/claude-x-9"),
        ("OPENAI_COMPAT_API_KEY", "OPENAI_COMPAT_BASE_URL", "openai-compat/claude-x-9"),
    ] {
        let run = |status, kind, text, times| run(auth, base, model, status, kind, text, times);
        assert_names(&run(401, "authentication_error", "invalid key", 1), &[auth]);
        let busy = run(429, "rate_limit_error", "You exceeded your current quota", 3);
        assert_names(&busy, &["429", "3 attempts"]);
        let unknown = run(404, "not_found_error", "model: claude-x-9 not found", 1);
        assert_names(&unknown, &["404", "`--model`"]);
        assert!(!run(404, "not_found_error", "no such page", 1).contains("--model"));
    }
}

#[test]
fn a_provider_ader_does_not_know_is_named_once_with_the_ones_there_are() {
    let dir = tempfile::tempdir().unwrap();
    let out = ader(&dir, &[("ANTHROPIC_API_KEY", KEY)], &["-p", "t", "--model", "google/gemini"]);
    let error = stderr(&out);
    let first = error.lines().next().unwrap();
    assert_names(first, &["`google`", "anthropic", "openrouter"]);
    assert_eq!(first.matches("google/gemini").count(), 1, "{first}");
}

#[test]
fn a_project_that_cannot_be_written_to_is_one_warning_that_names_the_folder() {
    for args in [&["-p", "t"][..], &["-p", "t", "--no-session"]] {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::set_permissions(&project, fs::Permissions::from_mode(0o555)).unwrap();
        let url = mock(vec![answer(&["return 1"]), answer(&[])]);
        let env = [("ANTHROPIC_API_KEY", KEY), ("ANTHROPIC_BASE_URL", url.as_str())];
        let out = ader(&dir, &env, &[args, &["-C", "project"]].concat());
        assert!(out.status.success(), "{}", stderr(&out));
        let said = stderr(&out);
        let lines: Vec<&str> = said.lines().filter(|l| l.contains("Permission denied")).collect();
        assert_eq!(lines.len(), 1, "{args:?}: {said}");
        assert_names(lines[0], &[".ader"]);
    }
}

#[test]
fn a_long_wait_for_another_attempt_is_said_with_its_reason_and_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let busy =
        |headers| (429, headers, json!({"error": {"type": "rate_limit_error", "message": "m"}}).to_string());
    // The second attempt waits ader's own short time and is not worth a line.
    let url = mock(vec![
        busy("content-type: application/json\r\nretry-after: 2"),
        busy("content-type: application/json"),
        answer(&[]),
    ]);
    let env = [("ANTHROPIC_API_KEY", KEY), ("ANTHROPIC_BASE_URL", url.as_str())];
    let out = ader(&dir, &env, &["--mode", "json", "-p", "t"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let retries = events(&out, "retry");
    assert_eq!(retries.len(), 1, "{retries:?}");
    let field = |name: &str| retries[0][name].clone();
    assert_eq!(
        (field("turn"), field("reason"), field("wait_ms"), field("attempt"), field("attempts")),
        (json!(1), json!("rate_limited"), json!(2000), json!(2), json!(3))
    );
    assert_eq!(field("model"), "anthropic/claude-haiku-5-5");
    let lines: Vec<String> =
        stderr(&out).lines().filter(|l| l.contains("attempt")).map(str::to_owned).collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_names(&lines[0], &["anthropic/claude-haiku-5-5", "rate limited", "2 s", "2 of 3"]);
}

#[test]
fn the_summary_counts_in_words_that_fit_and_says_what_it_does_not_know() {
    let dir = tempfile::tempdir().unwrap();
    let summary = |model: &str| {
        let url = mock(vec![answer(&[])]);
        let env = [("ANTHROPIC_API_KEY", KEY), ("ANTHROPIC_BASE_URL", url.as_str())];
        let out = ader(&dir, &env, &["-p", "t", "--model", model]);
        stderr(&out).lines().find(|l| l.contains("tokens:")).unwrap().to_owned()
    };
    let cheap = summary("anthropic/claude-haiku-5-5");
    assert!(cheap.starts_with("1 turn, 0 scripts") && cheap.contains("<$0.0001"), "{cheap}");
    assert_names(&summary("anthropic/nobody-knows-the-price"), &["cost unknown"]);
    // Nothing was sent, so nothing was spent: a zero that is one.
    let out =
        ader(&dir, &[("ANTHROPIC_API_KEY", KEY), ("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")], &["-p", "t"]);
    assert_names(&stderr(&out), &["$0.0000"]);
}

#[test]
fn the_help_lists_every_exit_code_and_the_address_of_the_documents() {
    let out = ader(&tempfile::tempdir().unwrap(), &[], &["--help"]);
    let help = String::from_utf8(out.stdout).unwrap();
    let codes = |text: &str| -> Vec<u32> {
        text.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect()
    };
    let page = include_str!("../../../docs/events.md");
    let documented = page.split("exit codes\n(").nth(1).unwrap().split(')').next().unwrap();
    let listed = help.split("Exit codes:").nth(1).unwrap().split("Documents:").next().unwrap();
    assert_eq!(codes(listed), codes(documented));
    assert_names(&help, &["https://github.com/draht-dev/ader/tree/main/docs"]);
}
