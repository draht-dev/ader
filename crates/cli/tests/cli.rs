//! The built binary: argument handling, exit codes and end-to-end runs against a local mock
//! of the Anthropic API. No network.

#[path = "cli/changed_files.rs"]
mod changed_files;

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};

const KEY: &str = "sk-test-key-123456";

fn ader(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ader"));
    cmd.current_dir(dir).env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default());
    cmd
}

/// A folder for the user's own `ader.toml`, for `ADER_CONFIG_HOME`. A project cannot allow programs by itself.
fn global(text: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("ader.toml"), text).unwrap();
    home
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn version_and_help_exit_zero() {
    let dir = tempfile::tempdir().unwrap();
    for flag in ["--version", "-V"] {
        let out = ader(dir.path()).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(stdout(&out), format!("ader {}\n", env!("CARGO_PKG_VERSION")));
    }
    for flag in ["--help", "-h"] {
        let out = ader(dir.path()).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        let text = stdout(&out);
        assert!(text.starts_with("Usage: ader -p <task>"), "{text}");
        assert!(text.contains("--no-session") && text.contains("130"));
    }
}

#[test]
fn usage_errors_exit_two_with_one_line_that_names_the_help() {
    let dir = tempfile::tempdir().unwrap();
    let cases: [&[&str]; 5] =
        [&["--bogus"], &[], &["-p"], &["-p", "t", "extra"], &["-p", "t", "--effort", "wild"]];
    for args in cases {
        let out = ader(dir.path()).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = stderr(&out);
        assert!(err.starts_with("ader: "), "{err}");
        assert!(err.lines().count() == 1 && err.contains("ader --help"), "{err}");
        assert!(stdout(&out).is_empty());
    }
}

#[test]
fn a_broken_config_prints_its_location_and_exits_one() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[budget]\nscript_s = \"fast\"\n").unwrap();
    let out = ader(dir.path()).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).starts_with("ader.toml:2: budget.script_s: "), "{}", stderr(&out));
}

#[test]
fn a_missing_credential_names_the_variables() {
    let dir = tempfile::tempdir().unwrap();
    let out = ader(dir.path()).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("ANTHROPIC_API_KEY") && err.contains("ANTHROPIC_AUTH_TOKEN"), "{err}");
}

#[test]
fn another_provider_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let out = ader(dir.path()).args(["-p", "task", "--model", "bogus/gpt"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("unknown provider `bogus`"), "{}", stderr(&out));
}

type Reply = (u16, String, Vec<u8>);

struct Mock {
    url: String,
    bodies: Arc<Mutex<Vec<Value>>>,
}

/// Serves the given replies, one per connection, and records the request bodies.
fn mock(replies: Vec<Reply>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    thread::spawn(move || {
        for (status, content_type, body) in replies {
            let Ok((mut conn, _)) = listener.accept() else { return };
            let request = read_body(&mut conn);
            seen.lock().unwrap().push(request);
            let head =
                format!("HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-type: {content_type}\r\n\r\n");
            let _ = conn.write_all(head.as_bytes()).and_then(|()| conn.write_all(&body));
        }
    });
    Mock { url, bodies }
}

fn read_body(conn: &mut TcpStream) -> Value {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if conn.read(&mut byte).unwrap_or(0) == 0 {
            break;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    conn.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap_or(Value::Null)
}

fn sse(events: &[Value]) -> Reply {
    let text: String =
        events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect();
    (200, "text/event-stream".into(), text.into_bytes())
}

fn start(input: u64) -> Value {
    json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant",
        "model": "claude-haiku-5-5", "content": [], "usage": {"input_tokens": input, "output_tokens": 1,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}})
}

fn end(stop: &str, output: u64) -> [Value; 2] {
    [
        json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": output}}),
        json!({"type": "message_stop"}),
    ]
}

fn script_reply(code: &str, input: u64) -> Reply {
    let mut events = vec![
        start(input),
        json!({"type": "content_block_start", "index": 0, "content_block":
            {"type": "tool_use", "id": "toolu_1", "name": "codemode", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta":
            {"type": "input_json_delta", "partial_json": json!({"code": code}).to_string()}}),
        json!({"type": "content_block_stop", "index": 0}),
    ];
    events.extend(end("tool_use", 20));
    sse(&events)
}

fn text_reply(text: &str, input: u64) -> Reply {
    let mut events = vec![
        start(input),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
    ];
    events.extend(end("end_turn", 7));
    sse(&events)
}

fn with_mock(dir: &Path, mock: &Mock) -> Command {
    let mut cmd = ader(dir);
    cmd.env("ANTHROPIC_BASE_URL", &mock.url).env("ANTHROPIC_API_KEY", KEY);
    cmd
}

/// The script memory limit of the real task (256 MiB) ends an unbounded promise chain as a memory
/// error, not as a script that never finished.
#[test]
fn a_script_that_exhausts_memory_in_a_promise_chain_is_reported_as_the_memory_limit() {
    let dir = tempfile::tempdir().unwrap();
    let code = "const f = () => Promise.resolve().then(f); f(); await new Promise(() => {});";
    let api = mock(vec![script_reply(code, 120), text_reply("done", 150)]);
    let out = with_mock(dir.path(), &api).args(["--mode", "json", "-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let bodies = api.bodies.lock().unwrap();
    let result = bodies[1]["messages"][2]["content"][0].to_string();
    assert!(result.contains("MemoryLimit") || result.contains("memory limit"), "{result}");
    assert!(!result.contains("never finished"), "{result}");
}

#[test]
fn end_to_end_one_script_against_a_mock_api() {
    let dir = tempfile::tempdir().unwrap();
    let code = format!(
        "await tools.fs.write({{ path: 'out.txt', content: 'written' }}); text('{KEY}'); return 'ok'"
    );
    let api = mock(vec![script_reply(&code, 120), text_reply("All done.", 150)]);
    let out = with_mock(dir.path(), &api).args(["-p", "write out.txt"]).output().unwrap();

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "All done.\n");
    assert_eq!(fs::read_to_string(dir.path().join("out.txt")).unwrap(), "written");
    let err = stderr(&out);
    assert!(err.contains("script 1 ok "), "{err}");
    let summary = err.lines().last().unwrap();
    for needle in
        ["2 turns", "1 script (0 failed)", "input 270", "output 27", "cache hit", "cost <$0.0001", ".jsonl"]
    {
        assert!(summary.contains(needle), "missing `{needle}` in: {summary}");
    }

    let bodies = api.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(bodies[0]["tools"][0]["name"], "codemode");
    assert_eq!(bodies[0]["model"], "claude-haiku-5-5");
    let result = &bodies[1]["messages"][2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert!(result["content"].to_string().contains("Script completed"), "{result}");

    let sessions: Vec<_> = fs::read_dir(dir.path().join(".ader/sessions")).unwrap().collect();
    assert_eq!(sessions.len(), 1);
    let log = fs::read_to_string(sessions[0].as_ref().unwrap().path()).unwrap();
    assert!(!log.contains(KEY), "the API key leaked into the session log");
    assert!(log.lines().all(|l| serde_json::from_str::<Value>(l).is_ok()));
}

#[test]
fn the_task_can_come_from_stdin_and_no_session_skips_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![text_reply("hi", 10)]);
    let mut child = with_mock(dir.path(), &api)
        .args(["-p", "-", "--no-session"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"task from stdin\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "hi\n");
    assert!(!dir.path().join(".ader/sessions").exists());
    assert_eq!(api.bodies.lock().unwrap()[0]["messages"][0]["content"][0]["text"], "task from stdin\n");
}

#[test]
fn an_exhausted_token_budget_exits_three() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[budget]\ntokens = 10\n").unwrap();
    let api = mock(vec![script_reply("await tools.fs.write({ path: 'late.txt', content: 'x' })", 50)]);
    let out = with_mock(dir.path(), &api).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(stdout(&out).contains("budget of 10 tokens"), "{}", stdout(&out));
    assert!(!dir.path().join("late.txt").exists());
}

#[test]
fn an_api_error_exits_one() {
    let dir = tempfile::tempdir().unwrap();
    let body = json!({"type": "error", "error": {"type": "authentication_error", "message": "bad key"}});
    let api = mock(vec![(401, "application/json".into(), body.to_string().into_bytes())]);
    let out = with_mock(dir.path(), &api).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("authentication failed: bad key"), "{}", stderr(&out));
}

/// An allowed program can read the files of its parent through `/proc`: `environ` holds every
/// variable ader was started with. Making ader non-dumpable makes the kernel refuse that.
#[cfg(target_os = "linux")]
#[test]
fn a_child_process_cannot_read_the_environment_of_ader() {
    const MARKER: &str = "marker-7c1e5a9d-visible";
    let dir = tempfile::tempdir().unwrap();
    let home = global("[allow]\nexec = [\"sh\"]\n");
    // Every process environment this user can open, not only the parent's; the outcome (the marker
    // is not readable) does not depend on a backend or on the wording of a diagnostic. A host
    // without a working sandbox refuses the call, which the script reports as UNAVAILABLE.
    let code = "try { const r = await tools.exec({ cmd: 'sh', args: ['-c', \
                'cat /proc/$PPID/environ /proc/[0-9]*/environ 2>/dev/null; echo end'] }); \
                return r.stdout; } catch (e) { return 'UNAVAILABLE ' + e.message; }";
    let api = mock(vec![script_reply(code, 50), text_reply("done", 50)]);
    let out = with_mock(dir.path(), &api)
        .env("ADER_CONFIG_HOME", home.path())
        .env("ADER_TEST_MARKER", MARKER)
        .args(["-p", "task"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let bodies = api.bodies.lock().unwrap();
    let result = bodies[1]["messages"][2]["content"][0]["content"].to_string();
    assert!(!result.contains(MARKER), "a child read ader's environment: {result}");
    if result.contains("UNAVAILABLE") {
        // Only a host that has no usable sandbox may skip; any other failure is a failure.
        assert!(result.contains("no OS sandbox can be used here"), "unexpected failure: {result}");
        return eprintln!("SKIPPED: no sandbox available here, the program did not run: {result}");
    }
    assert!(result.contains("end"), "the script did not run: {result}");
}

#[test]
fn a_final_answer_over_the_token_budget_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[budget]\ntokens = 10\n").unwrap();
    let api = mock(vec![text_reply("the answer", 50)]);
    let out = with_mock(dir.path(), &api).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "the answer\n");
}

#[test]
fn a_spend_limit_exits_one_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let body = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "monthly cap",
        "details": {"error_code": "enforced_spend_limit_reached"}}});
    let api = mock(vec![(429, "application/json".into(), body.to_string().into_bytes())]);
    let out = with_mock(dir.path(), &api).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("the provider's spend limit was reached"), "{}", stderr(&out));
}

#[test]
fn a_symlinked_state_directory_is_reported_once_and_the_task_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), dir.path().join(".ader")).unwrap();
    let api = mock(vec![text_reply("hi", 10)]);
    let out = with_mock(dir.path(), &api).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stderr(&out).matches("warning").count(), 1, "{}", stderr(&out));
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

const OSC52: &str = "\u{1b}]52;c;aGVsbG8=\u{7}";

#[test]
fn control_sequences_are_stripped_from_stderr_and_pass_a_pipe_on_stdout_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    // The script error carries a clipboard write, a cursor-up and an erase line, then a very long tail.
    let code =
        r"throw new Error('\u001b]52;c;aGVsbG8=\u0007\u001b[1A\u001b[2Kscript ok\r' + 'x'.repeat(1000))";
    let final_text = format!("done {OSC52}\u{1b}[1A\u{1b}[2K\r\u{85}end");
    let api = mock(vec![script_reply(code, 50), text_reply(&final_text, 50)]);
    let out = with_mock(dir.path(), &api).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    // A pipe consumer gets the exact bytes.
    assert_eq!(stdout(&out), format!("{final_text}\n"));

    let err = stderr(&out);
    assert!(!err.chars().any(|c| c.is_control() && c != '\n' && c != '\t'), "control characters: {err:?}");
    let failed = err.lines().find(|l| l.starts_with("script 1 failed")).unwrap();
    assert!(failed.contains("Error: script ok"), "{failed}");
    let message = failed.split_once("s: ").unwrap().1;
    assert_eq!(message.chars().count(), 300, "{failed}");
    assert!(message.ends_with('…'));
}

#[test]
fn control_sequences_in_a_provider_error_are_stripped_from_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let body = json!({"type": "error", "error": {"type": "authentication_error",
        "message": "bad key \u{1b}]52;c;aGVsbG8=\u{7}\u{1b}[2K\rfake: all fine"}});
    let api = mock(vec![(401, "application/json".into(), body.to_string().into_bytes())]);
    let out = with_mock(dir.path(), &api).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("bad key fake: all fine"), "{err:?}");
    assert!(!err.chars().any(|c| c.is_control() && c != '\n' && c != '\t'), "{err:?}");
}

/// Starts a run whose first script never ends and returns once the script is running.
fn start_endless_script(dir: &Path, api: &Mock, args: &[&str]) -> std::process::Child {
    let child = with_mock(dir, api)
        .args(["-p", "task"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while api.bodies.lock().unwrap().is_empty() {
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "the request never arrived");
        thread::sleep(std::time::Duration::from_millis(20));
    }
    // The reply is written right after the request; give the script time to start.
    thread::sleep(std::time::Duration::from_millis(700));
    child
}

fn signal_run(signal: &str) -> (Output, std::path::PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let code = "text('x'.repeat(200000)); while (true) {}";
    let api = mock(vec![script_reply(code, 50)]);
    let child = start_endless_script(dir.path(), &api, &[]);
    let kill = Command::new("kill").arg(format!("-{signal}")).arg(child.id().to_string()).status().unwrap();
    assert!(kill.success());
    let began = std::time::Instant::now();
    let out = child.wait_with_output().unwrap();
    assert!(began.elapsed() < std::time::Duration::from_secs(10), "the run did not stop");
    let sessions: Vec<_> = fs::read_dir(dir.path().join(".ader/sessions")).unwrap().collect();
    assert_eq!(sessions.len(), 1);
    let session = sessions[0].as_ref().unwrap().path();
    (out, session, dir)
}

fn assert_clean_shutdown(out: &Output, session: &Path, dir: &Path) {
    assert!(!dir.join(".ader/tmp").exists(), "temp files stay behind");
    let log = fs::read_to_string(session).unwrap();
    let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "summary", "{log}");
    assert_eq!(last["exit"], "cancelled");
    assert!(stderr(out).lines().last().unwrap().contains("session "), "{}", stderr(out));
}

#[test]
fn sighup_stops_the_run_cleanly_and_exits_129() {
    let (out, session, dir) = signal_run("HUP");
    assert_eq!(out.status.code(), Some(129), "{}", stderr(&out));
    assert_clean_shutdown(&out, &session, dir.path());
}

/// The last event and the session log say what the shell sees.
#[test]
fn the_exit_code_of_a_hangup_is_the_same_everywhere() {
    for (signal, code) in [("HUP", 129), ("TERM", 130)] {
        let dir = tempfile::tempdir().unwrap();
        let api = mock(vec![script_reply("while (true) {}", 50)]);
        let child = start_endless_script(dir.path(), &api, &["--mode", "json"]);
        let kill =
            Command::new("kill").arg(format!("-{signal}")).arg(child.id().to_string()).status().unwrap();
        assert!(kill.success());
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{}", stderr(&out));
        let session = fs::read_dir(dir.path().join(".ader/sessions")).unwrap().next().unwrap().unwrap();
        let log = fs::read_to_string(session.path()).unwrap();
        let summary: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        for last in [events(&out).last().unwrap(), &summary] {
            assert_eq!((&last["exit"], &last["exit_code"]), (&json!("cancelled"), &json!(code)), "{last}");
        }
    }
}

#[test]
fn sigterm_keeps_exiting_130() {
    let (out, session, dir) = signal_run("TERM");
    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    assert_clean_shutdown(&out, &session, dir.path());
}

fn chat(events: &[Value]) -> Reply {
    let mut text: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    text.push_str("data: [DONE]\n\n");
    (200, "text/event-stream".into(), text.into_bytes())
}

fn chat_chunk(delta: Value, finish: Option<&str>) -> Value {
    json!({"id": "chatcmpl-1", "model": "x", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

/// A turn in which the model calls `codemode` with `arguments` (raw text, split in two
/// fragments), reported with OpenRouter-style usage.
fn chat_script(arguments: &str, prompt: u64) -> Reply {
    let (a, b) = arguments.split_at(arguments.len() / 2);
    let fragment = |id: Option<&str>, args: &str| {
        let mut call = json!({"index": 0, "function": {"arguments": args}});
        if let Some(id) = id {
            call["id"] = json!(id);
            call["function"]["name"] = json!("codemode");
        }
        json!({"tool_calls": [call]})
    };
    chat(&[
        chat_chunk(fragment(Some("call_1"), a), None),
        chat_chunk(fragment(None, b), None),
        chat_chunk(json!({}), Some("tool_calls")),
        json!({"id": "chatcmpl-1", "choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": 20,
            "cost": 0.001, "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 50}}}),
    ])
}

fn chat_text(text: &str, prompt: u64, cached: u64) -> Reply {
    chat(&[
        chat_chunk(json!({"content": text}), None),
        chat_chunk(json!({}), Some("stop")),
        json!({"id": "chatcmpl-1", "choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": 7,
            "cost": 0.002, "prompt_tokens_details": {"cached_tokens": cached, "cache_write_tokens": 0}}}),
    ])
}

fn with_openrouter(dir: &Path, mock: &Mock) -> Command {
    let mut cmd = ader(dir);
    cmd.env("OPENROUTER_BASE_URL", &mock.url).env("OPENROUTER_API_KEY", KEY);
    cmd
}

fn session_lines(dir: &Path) -> Vec<Value> {
    let sessions = dir.join(".ader/sessions");
    let file = fs::read_dir(sessions).unwrap().next().unwrap().unwrap().path();
    fs::read_to_string(file).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn end_to_end_with_an_openai_compatible_provider() {
    let dir = tempfile::tempdir().unwrap();
    let code = "await tools.fs.write({ path: 'out.txt', content: 'written' }); return 'ok'";
    let api =
        mock(vec![chat_script(&json!({"code": code}).to_string(), 150), chat_text("All done.", 220, 150)]);
    let out = with_openrouter(dir.path(), &api)
        .args(["-p", "write out.txt", "--model", "openrouter/vendor/some-model", "--effort", "high"])
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "All done.\n");
    assert_eq!(fs::read_to_string(dir.path().join("out.txt")).unwrap(), "written");
    // input = prompt - cached - written: 100 + 70, cache read 150, write 50, output 27.
    let summary = stderr(&out).lines().last().unwrap().to_owned();
    for needle in ["2 turns", "input 170", "cache read 150", "cache write 50", "output 27", "cost $0.0030"] {
        assert!(summary.contains(needle), "missing `{needle}` in: {summary}");
    }

    let bodies = api.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    // The model name is the part after `openrouter/`; one tool; effort in OpenRouter's form.
    assert_eq!(bodies[0]["model"], "vendor/some-model");
    assert_eq!(bodies[0]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(bodies[0]["tools"][0]["function"]["name"], "codemode");
    assert_eq!(bodies[0]["reasoning"], json!({"effort": "high"}));
    assert_eq!(bodies[0]["stream_options"], json!({"include_usage": true}));
    // The second request replays the call and answers it under the same id.
    let msgs = bodies[1]["messages"].as_array().unwrap();
    let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
    assert_eq!(msgs[2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(msgs[3]["tool_call_id"], "call_1");
    assert_eq!(&bodies[0]["messages"].as_array().unwrap()[..2], &msgs[..2]);

    let lines = session_lines(dir.path());
    assert_eq!(lines[0]["provider"], "openrouter");
    assert_eq!(lines[0]["model"], "vendor/some-model");
    let turns: Vec<&Value> = lines.iter().filter(|l| l["type"] == "assistant").collect();
    assert_eq!(turns[0]["usage"], json!({"input": 100, "output": 20, "cache_read": 0, "cache_write": 50}));
    assert_eq!(turns[1]["usage"], json!({"input": 70, "output": 7, "cache_read": 150, "cache_write": 0}));
    assert_eq!(turns[0]["cost_usd"], 0.001);
    assert_eq!(turns[0]["prefix_hash"], turns[1]["prefix_hash"]);
}

#[test]
fn malformed_arguments_reach_the_model_as_a_failed_script() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![chat_script("{\"code\": \"return 1", 100), chat_text("Sorry.", 120, 0)]);
    let out =
        with_openrouter(dir.path(), &api).args(["-p", "go", "--model", "openrouter/a/b"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stderr(&out).contains("script 1 failed"), "{}", stderr(&out));
    assert!(stderr(&out).contains("1 script (1 failed)"), "{}", stderr(&out));
    let bodies = api.bodies.lock().unwrap();
    let tool = &bodies[1]["messages"].as_array().unwrap()[3];
    assert_eq!(tool["role"], "tool");
    assert_eq!(tool["tool_call_id"], "call_1");
    let content = tool["content"].as_str().unwrap();
    assert!(content.contains("not valid JSON") && content.contains("return 1"), "{content}");
}

#[test]
fn missing_usage_is_shown_as_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let api =
        mock(vec![chat(&[chat_chunk(json!({"content": "hi"}), None), chat_chunk(json!({}), Some("stop"))])]);
    let out = ader(dir.path())
        .env("OPENAI_COMPAT_BASE_URL", &api.url)
        .args(["-p", "go", "--model", "openai-compat/local"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let summary = stderr(&out).lines().last().unwrap().to_owned();
    assert!(summary.contains("input ? cache read ? cache write ? output ?"), "{summary}");
    assert!(!summary.contains("cost $"), "{summary}");
    let turn = session_lines(dir.path()).into_iter().find(|l| l["type"] == "assistant").unwrap();
    assert_eq!(
        turn["usage"],
        json!({"input": null, "output": null, "cache_read": null, "cache_write": null})
    );
}

#[test]
fn credentials_come_from_the_environment_of_the_chosen_provider() {
    let dir = tempfile::tempdir().unwrap();
    for (model, var) in [
        ("openai/gpt-4o", "OPENAI_API_KEY"),
        ("openrouter/a/b", "OPENROUTER_API_KEY"),
        ("openai-compat/m", "OPENAI_COMPAT_BASE_URL"),
    ] {
        // Another provider's key must not be picked up.
        let out = ader(dir.path())
            .env("ANTHROPIC_API_KEY", KEY)
            .args(["-p", "task", "--model", model])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{model}");
        assert!(stderr(&out).contains(var), "{model}: {}", stderr(&out));
    }
}

#[test]
fn a_base_url_in_ader_toml_is_not_a_setting() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[model]\nbase_url = \"http://127.0.0.1:1\"\n").unwrap();
    let out = ader(dir.path()).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("base_url"), "{}", stderr(&out));
}

#[test]
fn a_provider_error_echoing_the_key_does_not_reach_stderr_or_the_session_log() {
    let spaced = format!(" {KEY}\n");
    let body = |what: &str| format!("{{\"error\":{{\"message\":\"{what} Authorization: Bearer {KEY}\"}}}}");
    for (status, model, key_var, base_var) in [
        (401, "openai/gpt-4o-mini", "OPENAI_API_KEY", "OPENAI_BASE_URL"),
        (400, "openrouter/a/b", "OPENROUTER_API_KEY", "OPENROUTER_BASE_URL"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let api = mock(vec![(status, "application/json".into(), body("bad").into_bytes())]);
        let out = ader(dir.path())
            .env(base_var, &api.url)
            .env(key_var, &spaced)
            .args(["-p", "task", "--model", model])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{model}");
        let mut everything = stderr(&out) + &stdout(&out);
        for entry in fs::read_dir(dir.path().join(".ader/sessions")).unwrap() {
            everything += &fs::read_to_string(entry.unwrap().path()).unwrap();
        }
        assert!(!everything.contains(KEY), "{model}: {everything}");
        assert!(everything.contains("[redacted]"), "{model}: {everything}");
    }
}

fn events(out: &Output) -> Vec<Value> {
    stdout(out)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {l}")))
        .collect()
}

fn types(events: &[Value]) -> Vec<&str> {
    events.iter().map(|e| e["type"].as_str().unwrap()).collect()
}

#[test]
fn json_mode_streams_one_versioned_event_per_line_and_nothing_else_on_stdout() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[allow]\nwrite = [\"out\"]\n").unwrap();
    // One call that works, one that breaks the write allowlist, one whose path carries a secret.
    let code = format!(
        "await tools.fs.list({{ path: '.' }});\n\
         try {{ await tools.fs.write({{ path: 'elsewhere.txt', content: 'x' }}) }} catch (e) {{}}\n\
         try {{ await tools.fs.read({{ path: '{KEY}.txt' }}) }} catch (e) {{}}\n\
         return 'ok'"
    );
    let api = mock(vec![script_reply(&code, 120), text_reply("All done.", 150)]);
    let out = with_mock(dir.path(), &api).args(["--mode", "json", "-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let all = events(&out);
    assert!(all.iter().all(|e| e["v"] == 2 && e["time"].is_string()), "{all:?}");
    let kinds = types(&all);
    assert_eq!(kinds.first(), Some(&"task_start"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"task_end"), "{kinds:?}");
    let position = |kind: &str| kinds.iter().position(|k| *k == kind).unwrap();
    assert!(position("turn") < position("script_start"));
    assert!(position("script_start") < position("host_call"));
    assert!(position("host_call") < position("script_end"));
    assert!(position("script_end") < position("final_answer"));

    let start = &all[0];
    assert_eq!(
        (start["model"].as_str(), start["budget"]["tokens"].as_u64()),
        (Some("claude-haiku-5-5"), Some(200_000))
    );
    let turn = all.iter().find(|e| e["type"] == "turn").unwrap();
    assert_eq!((turn["turn"].as_u64(), turn["usage"]["input"].as_u64()), (Some(1), Some(120)));

    let calls: Vec<&Value> = all.iter().filter(|e| e["type"] == "host_call").collect();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!((calls[0]["function"].as_str(), calls[0]["outcome"].as_str()), (Some("fs.list"), Some("ok")));
    assert_eq!(calls[0]["script"], 1);
    assert_eq!(
        (
            calls[1]["function"].as_str(),
            calls[1]["outcome"].as_str(),
            calls[1]["violation"].as_str(),
            calls[1]["rule"].as_str()
        ),
        (Some("fs.write"), Some("violation"), Some("policy"), Some("allow.write"))
    );
    assert_eq!(calls[2]["outcome"], "error");
    assert!(!stdout(&out).contains(KEY), "the API key leaked into an event");
    assert!(calls[2]["args"].to_string().contains("[redacted]"), "{}", calls[2]);

    let end = all.iter().find(|e| e["type"] == "script_end").unwrap();
    assert_eq!((end["index"].as_u64(), end["ok"].as_bool()), (Some(1), Some(true)));
    let answer = all.iter().find(|e| e["type"] == "final_answer").unwrap();
    assert_eq!(answer["text"], "All done.");
    let last = all.last().unwrap();
    assert_eq!(
        (last["exit"].as_str(), last["exit_code"].as_i64(), last["turns"].as_u64(), last["scripts"].as_u64()),
        (Some("ok"), Some(0), Some(2), Some(1))
    );
    assert_eq!(last["usage"]["input"], 270);
    // Human output stays on stderr.
    assert!(stderr(&out).contains("script 1 ok "), "{}", stderr(&out));
}

#[test]
fn json_mode_reports_a_failed_task_as_error_events_and_keeps_the_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let body = json!({"type": "error", "error": {"type": "authentication_error", "message": "bad key"}});
    let api = mock(vec![(401, "application/json".into(), body.to_string().into_bytes())]);
    let out = with_mock(dir.path(), &api).args(["--mode", "json", "-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let all = events(&out);
    let kinds = types(&all);
    assert_eq!(kinds, ["task_start", "error", "task_end"], "{all:?}");
    assert!(all[1]["message"].as_str().unwrap().contains("authentication failed: bad key"));
    assert_eq!((all[2]["exit"].as_str(), all[2]["exit_code"].as_i64()), (Some("error"), Some(1)));
}

#[test]
fn json_mode_reports_a_startup_failure_as_an_error_event() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[budget]\nscript_s = \"fast\"\n").unwrap();
    let out = ader(dir.path()).args(["--mode", "json", "-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).starts_with("ader.toml:2: budget.script_s: "), "{}", stderr(&out));
    let all = events(&out);
    assert_eq!((types(&all), all[0]["exit_code"].as_i64()), (vec!["error"], Some(1)));
    assert!(all[0]["message"].as_str().unwrap().contains("budget.script_s"));
}

#[test]
fn a_bad_mode_is_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    for args in [&["--mode", "tui", "-p", "t"][..], &["--mode", "rpc", "-p", "t"][..]] {
        let out = ader(dir.path()).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(stdout(&out).is_empty());
    }
}

#[test]
fn a_project_file_that_loosens_the_global_one_exits_two_naming_both_files() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("ader.toml"), "[budget]\ntokens = 1000\n").unwrap();
    fs::write(dir.path().join("ader.toml"), "[budget]\n\ntokens = 5000\n").unwrap();
    let out = ader(dir.path()).env("ADER_CONFIG_HOME", home.path()).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.starts_with("ader.toml:3: budget.tokens: loosens the global rule"), "{err}");
    assert!(err.contains(&format!("{}/ader.toml:2", home.path().display())), "{err}");

    let json = ader(dir.path())
        .env("ADER_CONFIG_HOME", home.path())
        .args(["--mode", "json", "-p", "t"])
        .output()
        .unwrap();
    assert_eq!(json.status.code(), Some(2));
    assert_eq!(events(&json)[0]["exit_code"], 2);
}

#[test]
fn a_project_cannot_raise_the_declaration_budget_of_the_global_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("ader.toml"), "[budget]\ndeclaration_tokens = 0\n").unwrap();
    fs::write(dir.path().join("ader.toml"), "[budget]\ndeclaration_tokens = 1\n").unwrap();
    let out = ader(dir.path()).env("ADER_CONFIG_HOME", home.path()).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("budget.declaration_tokens"), "{}", stderr(&out));
}

#[test]
fn a_global_path_that_dangles_exits_two_naming_it_and_a_plain_absence_runs() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().canonicalize().unwrap().join("cfg");
    std::os::unix::fs::symlink("gone", &cfg).unwrap();
    let out = ader(dir.path()).env("ADER_CONFIG_HOME", &cfg).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains(&format!("{}/ader.toml", cfg.display())), "{}", stderr(&out));
    assert!(stderr(&out).contains("dangling"), "{}", stderr(&out));
    let json =
        ader(dir.path()).env("ADER_CONFIG_HOME", &cfg).args(["--mode", "json", "-p", "t"]).output().unwrap();
    assert_eq!(json.status.code(), Some(2), "{}", stderr(&json));
    assert_eq!(events(&json)[0]["type"], "error");
    // Nothing at all there (the user never made the directory) is no global file.
    let api = mock(vec![text_reply("hi", 10)]);
    let absent = home.path().join("never/made");
    let ok = with_mock(dir.path(), &api).env("ADER_CONFIG_HOME", &absent).args(["-p", "t"]).output().unwrap();
    assert_eq!(ok.status.code(), Some(0), "{}", stderr(&ok));
}

#[test]
fn the_global_file_applies_and_a_narrower_project_file_wins() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("ader.toml"), "[budget]\ntokens = 5000\nscript_s = 30\n").unwrap();
    fs::write(dir.path().join("ader.toml"), "[budget]\nscript_s = 10\n").unwrap();
    let api = mock(vec![text_reply("hi", 10)]);
    let out = with_mock(dir.path(), &api)
        .env("ADER_CONFIG_HOME", home.path())
        .args(["--mode", "json", "-p", "t"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let start = &events(&out)[0];
    assert_eq!(
        (start["budget"]["tokens"].as_u64(), start["budget"]["script_s"].as_u64()),
        (Some(5000), Some(10))
    );
}

/// A running `--mode rpc` process whose stdout is parsed line by line on a thread.
struct Rpc {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<Value>,
    seen: Vec<Value>,
}

impl Rpc {
    fn start(dir: &Path, api: &Mock) -> Rpc {
        let mut cmd = with_mock(dir, api);
        cmd.args(["--mode", "rpc", "--no-session"]);
        Rpc::spawn(cmd)
    }

    fn spawn(mut cmd: Command) -> Rpc {
        let mut child =
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for line in std::io::BufRead::lines(std::io::BufReader::new(stdout)) {
                let line = line.unwrap();
                let value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
                if tx.send(value).is_err() {
                    return;
                }
            }
        });
        let stdin = child.stdin.take();
        Rpc { child, stdin, lines, seen: Vec::new() }
    }

    fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    /// The next line that satisfies `pred`; everything before it is kept in `seen`.
    fn until(&mut self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        loop {
            let line = self
                .lines
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap_or_else(|_| panic!("timed out waiting for {what}; seen: {:?}", self.seen));
            self.seen.push(line.clone());
            if pred(&line) {
                return line;
            }
        }
    }

    fn response(&mut self, id: &str) -> Value {
        self.until(&format!("the response to {id}"), |v| v["type"] == "response" && v["id"] == id)
    }

    fn finish(mut self) -> Output {
        drop(self.stdin.take());
        let mut rest = String::new();
        let _ = self.child.stderr.take().map(|mut e| e.read_to_string(&mut rest));
        let status = self.child.wait().unwrap();
        Output { status, stdout: Vec::new(), stderr: rest.into_bytes() }
    }
}

#[test]
fn rpc_runs_a_prompt_streams_tagged_events_and_answers_get_state() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![text_reply("first", 10), text_reply("second", 10), text_reply("third", 10)]);
    let mut rpc = Rpc::start(dir.path(), &api);

    rpc.send(r#"{"id":"s0","type":"get_state"}"#);
    let state = rpc.response("s0");
    assert_eq!(state["success"], true);
    assert_eq!(state["data"]["isStreaming"], false);
    assert_eq!(state["data"]["model"], "anthropic/claude-haiku-5-5");

    rpc.send(r#"{"id":"p1","type":"prompt","message":"one"}"#);
    let accepted = rpc.response("p1");
    assert_eq!(
        (accepted["command"].as_str(), accepted["data"]["disposition"].as_str()),
        (Some("prompt"), Some("started"))
    );
    let end = rpc.until("task_end", |v| v["type"] == "task_end");
    assert_eq!((end["id"].as_str(), end["exit_code"].as_i64()), (Some("p1"), Some(0)));
    let events: Vec<&Value> = rpc.seen.iter().filter(|v| v["type"] != "response").collect();
    assert!(events.iter().all(|e| e["id"] == "p1" && e["v"] == 2), "{events:?}");
    assert_eq!(events[0]["type"], "task_start");
    assert!(events.iter().any(|e| e["type"] == "final_answer" && e["text"] == "first"));

    // A second task runs after the first one ended, in the same conversation.
    rpc.send(r#"{"id":"p2","type":"prompt","message":"two"}"#);
    let second = rpc.until("the second final answer", |v| v["type"] == "final_answer");
    assert_eq!((second["id"].as_str(), second["text"].as_str()), (Some("p2"), Some("second")));
    rpc.until("the second task_end", |v| v["type"] == "task_end" && v["id"] == "p2");
    rpc.send(r#"{"id":"s1","type":"get_state"}"#);
    assert_eq!(rpc.response("s1")["data"]["tasksRun"], 2);

    // `new_session` starts a fresh conversation.
    rpc.send(r#"{"id":"n","type":"new_session"}"#);
    let fresh = rpc.response("n");
    assert_eq!((fresh["success"].as_bool(), fresh["data"]["cancelled"].as_bool()), (Some(true), Some(false)));
    rpc.send(r#"{"id":"p3","type":"prompt","message":"three"}"#);
    rpc.until("the third task_end", |v| v["type"] == "task_end" && v["id"] == "p3");
    {
        let bodies = api.bodies.lock().unwrap();
        let sent = |i: usize| bodies[i]["messages"].to_string();
        assert!(sent(1).contains("\"one\"") && sent(1).contains("first"), "{}", sent(1));
        assert!(!sent(2).contains("\"one\"") && !sent(2).contains("first"), "{}", sent(2));
    }

    rpc.send(r#"{"id":"bye","type":"shutdown"}"#);
    assert_eq!(rpc.response("bye")["success"], true);
    let out = rpc.finish();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

#[test]
fn rpc_refuses_a_second_prompt_while_one_runs_and_abort_stops_only_the_task() {
    let dir = tempfile::tempdir().unwrap();
    let endless = script_reply("while (true) {}", 50);
    let api = mock(vec![endless, text_reply("after the abort", 10)]);
    let mut rpc = Rpc::start(dir.path(), &api);

    rpc.send(r#"{"id":"p1","type":"prompt","message":"spin"}"#);
    rpc.until("script_start", |v| v["type"] == "script_start");
    rpc.send(r#"{"id":"p2","type":"prompt","message":"parallel"}"#);
    let busy = rpc.response("p2");
    assert_eq!((busy["success"].as_bool(), busy["code"].as_str()), (Some(false), Some("busy")), "{busy}");
    rpc.send(r#"{"id":"s","type":"get_state"}"#);
    let state = rpc.response("s");
    assert_eq!(
        (state["data"]["isStreaming"].as_bool(), state["data"]["promptId"].as_str()),
        (Some(true), Some("p1"))
    );

    rpc.send(r#"{"id":"a","type":"abort"}"#);
    let aborted = rpc.response("a");
    assert_eq!(
        (aborted["success"].as_bool(), aborted["data"]["aborted"].as_bool()),
        (Some(true), Some(true))
    );
    // The abort is answered after the task ended.
    let end = rpc.seen.iter().find(|v| v["type"] == "task_end").expect("task_end before the abort response");
    assert_eq!(
        (end["id"].as_str(), end["exit"].as_str(), end["exit_code"].as_i64()),
        (Some("p1"), Some("cancelled"), Some(130))
    );

    // The process is still alive and takes the next task.
    rpc.send(r#"{"id":"p3","type":"prompt","message":"again"}"#);
    let answer = rpc.until("final_answer", |v| v["type"] == "final_answer");
    assert_eq!((answer["id"].as_str(), answer["text"].as_str()), (Some("p3"), Some("after the abort")));
    let out = rpc.finish();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

#[test]
fn rpc_answers_bad_input_with_typed_failures_and_ends_on_eof() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![]);
    let mut rpc = Rpc::start(dir.path(), &api);

    rpc.send("not json");
    let parse = rpc.until("a parse response", |v| v["command"] == "parse");
    assert_eq!((parse["success"].as_bool(), parse["code"].as_str()), (Some(false), Some("parse_error")));
    assert!(parse.get("id").is_none());

    rpc.send(r#"{"id":"x","type":"steer","message":"m"}"#);
    let unsupported = rpc.response("x");
    assert_eq!(
        (unsupported["success"].as_bool(), unsupported["code"].as_str()),
        (Some(false), Some("unsupported"))
    );

    rpc.send(r#"{"id":"e","type":"prompt","message":"  "}"#);
    assert_eq!(rpc.response("e")["code"], "invalid_request");
    rpc.send(r#"{"id":"n","type":"prompt"}"#);
    assert_eq!(rpc.response("n")["code"], "invalid_request");
    rpc.send(r#"{"id":"idle","type":"abort"}"#);
    assert_eq!(rpc.response("idle")["data"]["aborted"], false);

    // Closing stdin is an orderly shutdown.
    let out = rpc.finish();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(api.bodies.lock().unwrap().is_empty());
}

#[test]
fn rpc_stops_a_running_task_on_sigterm_and_exits_130() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![script_reply("while (true) {}", 50)]);
    let mut rpc = Rpc::start(dir.path(), &api);
    rpc.send(r#"{"id":"p1","type":"prompt","message":"spin"}"#);
    rpc.until("script_start", |v| v["type"] == "script_start");
    let kill = Command::new("kill").arg("-TERM").arg(rpc.child.id().to_string()).status().unwrap();
    assert!(kill.success());
    let end = rpc.until("task_end", |v| v["type"] == "task_end");
    assert_eq!(end["exit"], "cancelled");
    let out = rpc.finish();
    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
}

fn rpc_with(dir: &Path, api: &Mock, args: &[&std::ffi::OsStr]) -> Rpc {
    let mut cmd = with_mock(dir, api);
    cmd.args(["--mode", "rpc"]).args(args);
    Rpc::spawn(cmd)
}

#[test]
fn a_project_symlink_cannot_widen_a_global_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::create_dir_all(dir.path().join("other")).unwrap();
    fs::write(dir.path().join("other/secret.txt"), "hidden").unwrap();
    std::os::unix::fs::symlink("../other", dir.path().join("src/link")).unwrap();
    fs::write(home.path().join("ader.toml"), "[allow]\nread = [\"src\"]\nwrite = [\"src\"]\n").unwrap();
    for field in ["read", "write"] {
        fs::write(dir.path().join("ader.toml"), format!("[allow]\n{field} = [\"src/link\"]\n")).unwrap();
        let out =
            ader(dir.path()).env("ADER_CONFIG_HOME", home.path()).args(["-p", "task"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{field}: {}", stderr(&out));
        let err = stderr(&out);
        assert!(err.contains(&format!("allow.{field}")) && err.contains("src/link"), "{err}");
        assert!(err.contains(&home.path().display().to_string()), "{err}");
    }
}

#[test]
fn swapping_a_directory_for_a_symlink_between_prompts_does_not_widen_access() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src/sub")).unwrap();
    fs::create_dir_all(dir.path().join("other")).unwrap();
    fs::write(dir.path().join("other/secret.txt"), "hidden").unwrap();
    fs::write(home.path().join("ader.toml"), "[allow]\nread = [\"src\"]\n").unwrap();
    fs::write(dir.path().join("ader.toml"), "[allow]\nread = [\"src/sub\"]\n").unwrap();
    let api = mock(vec![text_reply("fine", 10)]);
    let mut cmd = with_mock(dir.path(), &api);
    cmd.env("ADER_CONFIG_HOME", home.path()).args(["--mode", "rpc", "--no-session"]);
    let mut rpc = Rpc::spawn(cmd);

    rpc.send(r#"{"id":"p1","type":"prompt","message":"one"}"#);
    let end = rpc.until("task_end", |v| v["type"] == "task_end");
    assert_eq!(end["exit"], "ok");

    fs::remove_dir(dir.path().join("src/sub")).unwrap();
    std::os::unix::fs::symlink("../other", dir.path().join("src/sub")).unwrap();
    rpc.send(r#"{"id":"p2","type":"prompt","message":"two"}"#);
    let end = rpc.until("second task_end", |v| v["type"] == "task_end" && v["id"] == "p2");
    assert_eq!(end["exit"], "error", "{end}");
    assert!(end["error"].as_str().unwrap().contains("allow.read"), "{end}");
    assert_eq!(api.bodies.lock().unwrap().len(), 1, "the second task reached the model");
    let _ = rpc.finish();
}

#[test]
fn a_non_utf8_project_path_does_not_break_the_event_streams() {
    use std::os::unix::ffi::OsStrExt;
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join(std::ffi::OsStr::from_bytes(b"proj-\xff"));
    fs::create_dir(&root).unwrap();
    let api = mock(vec![text_reply("hi", 10), text_reply("again", 10)]);
    let out =
        with_mock(parent.path(), &api).args(["--mode", "json", "-p", "t", "-C"]).arg(&root).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = events(&out);
    assert_eq!(all.last().unwrap()["type"], "task_end", "{all:?}");

    let mut rpc = rpc_with(parent.path(), &api, &[std::ffi::OsStr::new("-C"), root.as_os_str()]);
    rpc.send(r#"{"id":"s","type":"get_state"}"#);
    assert!(rpc.response("s")["data"]["projectRoot"].as_str().unwrap().contains("proj-"));
    rpc.send(r#"{"id":"p","type":"prompt","message":"x"}"#);
    rpc.until("task_end", |v| v["type"] == "task_end");
    let out = rpc.finish();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

#[test]
fn a_task_end_is_never_published_before_the_task_is_over() {
    let dir = tempfile::tempdir().unwrap();
    let big = "x".repeat(256 * 1024);
    let rounds = 8u64;
    let api = mock((0..rounds).map(|_| text_reply(&big, 10)).collect());
    let mut rpc = Rpc::start(dir.path(), &api);
    for round in 0..rounds {
        rpc.send(&format!(r#"{{"id":"p{round}","type":"prompt","message":"go"}}"#));
        rpc.until("task_end", |v| v["type"] == "task_end");
        rpc.send(r#"{"id":"s","type":"get_state"}"#);
        rpc.send(r#"{"id":"a","type":"abort"}"#);
        let state = rpc.response("s");
        assert_eq!(state["data"]["isStreaming"], false, "round {round}: {state}");
        assert_eq!(state["data"]["tasksRun"], round + 1, "round {round}: {state}");
        let abort = rpc.response("a");
        assert_eq!(abort["data"]["aborted"], false, "round {round}: {abort}");
    }
    let _ = rpc.finish();
}

#[test]
fn a_multiline_secret_does_not_reach_script_end() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![
        script_reply(r"throw new Error('aaaaaaaa-first\nsecond-bbbbbbbb')", 10),
        text_reply("done", 10),
    ]);
    let out = with_mock(dir.path(), &api)
        .env("ADER_TEST_TOKEN", "aaaaaaaa-first\nsecond-bbbbbbbb")
        .args(["--mode", "json", "-p", "t"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!stdout(&out).contains("aaaaaaaa-first"), "{}", stdout(&out));
    assert!(!stderr(&out).contains("aaaaaaaa-first"), "{}", stderr(&out));
}

#[test]
fn an_oversized_rpc_line_is_dropped_with_one_error_and_the_next_command_works() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![]);
    let mut rpc = Rpc::start(dir.path(), &api);
    let stdin = rpc.stdin.as_mut().unwrap();
    for _ in 0..4 {
        stdin.write_all(&vec![b'x'; 1024 * 1024]).unwrap();
    }
    stdin.write_all(b"\n").unwrap();
    rpc.send(r#"{"id":"s","type":"get_state"}"#);
    let error = rpc.until("a parse response", |v| v["command"] == "parse");
    assert_eq!((error["success"].as_bool(), error["code"].as_str()), (Some(false), Some("line_too_long")));
    assert_eq!(rpc.response("s")["success"], true);
    assert_eq!(rpc.seen.iter().filter(|v| v["command"] == "parse").count(), 1);
    let _ = rpc.finish();
}

#[test]
fn every_shutdown_request_is_answered() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![script_reply("while (true) {}", 50)]);
    let mut rpc = Rpc::start(dir.path(), &api);
    rpc.send(r#"{"id":"p","type":"prompt","message":"spin"}"#);
    rpc.until("script_start", |v| v["type"] == "script_start");
    rpc.send(r#"{"id":"s1","type":"shutdown"}"#);
    rpc.send(r#"{"id":"s2","type":"shutdown"}"#);
    assert_eq!(rpc.response("s1")["success"], true);
    assert_eq!(rpc.response("s2")["success"], true);
    let out = rpc.finish();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

#[test]
fn invalid_ids_are_parse_errors_and_blank_lines_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![]);
    let mut rpc = Rpc::start(dir.path(), &api);
    rpc.send("");
    rpc.send("   ");
    for bad in [r#"{"id":null,"type":"prompt","message":"x"}"#, r#"{"id":7,"type":"get_state"}"#] {
        rpc.send(bad);
        let parse = rpc.until("a parse response", |v| v["command"] == "parse");
        assert_eq!(parse["code"], "parse_error", "{bad}");
    }
    rpc.send(r#"{"id":"s","type":"get_state"}"#);
    rpc.response("s");
    // Two bad records, and nothing for the blank lines.
    assert_eq!(rpc.seen.iter().filter(|v| v["command"] == "parse").count(), 2, "{:?}", rpc.seen);
    assert!(api.bodies.lock().unwrap().is_empty());
    let _ = rpc.finish();
}

#[test]
fn a_whitespace_only_answer_sends_no_final_answer_event() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![text_reply(" \n\t", 10)]);
    let out = with_mock(dir.path(), &api).args(["--mode", "json", "-p", "t"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!types(&events(&out)).contains(&"final_answer"));
}

#[test]
fn a_request_id_over_the_limit_is_a_parse_error() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![]);
    let mut rpc = Rpc::start(dir.path(), &api);
    let long = "i".repeat(1025);
    rpc.send(&format!(r#"{{"id":"{long}","type":"abort"}}"#));
    assert_eq!(rpc.until("a parse response", |v| v["command"] == "parse")["code"], "parse_error");
    let fits = "i".repeat(1024);
    rpc.send(&format!(r#"{{"id":"{fits}","type":"abort"}}"#));
    assert_eq!(rpc.response(&fits)["success"], true);
    let _ = rpc.finish();
}

#[test]
fn many_pending_aborts_are_all_answered_once_the_task_ends() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![script_reply("while (true) {}", 50)]);
    let mut rpc = Rpc::start(dir.path(), &api);
    rpc.send(r#"{"id":"p","type":"prompt","message":"spin"}"#);
    rpc.until("script_start", |v| v["type"] == "script_start");
    for n in 0..200 {
        rpc.send(&format!(r#"{{"id":"a{n}","type":"abort"}}"#));
    }
    let answered = |rpc: &Rpc| rpc.seen.iter().filter(|v| v["command"] == "abort").count();
    while answered(&rpc) < 200 {
        rpc.until("an abort response", |v| v["command"] == "abort");
    }
    let first = rpc.seen.iter().find(|v| v["id"] == "a0" && v["command"] == "abort").unwrap();
    assert_eq!(first["data"]["aborted"], true);
    let _ = rpc.finish();
}

#[test]
fn shutdowns_queued_behind_a_blocked_write_are_all_answered() {
    use std::io::BufRead;
    // A deep path makes every get_state response about 4 KB, so a few fill the stdout pipe.
    let parent = tempfile::tempdir().unwrap();
    let mut root = parent.path().to_path_buf();
    for n in 0..18 {
        root.push(format!("{n:02}{}", "d".repeat(200)));
    }
    fs::create_dir_all(&root).unwrap();
    let api = mock(vec![]);
    let mut child = with_mock(parent.path(), &api)
        .args(["--mode", "rpc", "--no-session", "-C"])
        .arg(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for n in 0..20 {
        writeln!(stdin, r#"{{"id":"g{n}","type":"get_state"}}"#).unwrap();
    }
    writeln!(stdin, r#"{{"id":"s1","type":"shutdown"}}"#).unwrap();
    writeln!(stdin, r#"{{"id":"s2","type":"shutdown"}}"#).unwrap();
    stdin.flush().unwrap();
    // Nobody reads stdout yet: ader is stuck writing while both shutdowns sit in its queue.
    thread::sleep(std::time::Duration::from_millis(700));
    let lines: Vec<Value> = std::io::BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    let status = child.wait().unwrap();
    let acked: Vec<&str> =
        lines.iter().filter(|v| v["command"] == "shutdown").map(|v| v["id"].as_str().unwrap()).collect();
    assert_eq!(acked, ["s1", "s2"], "{} lines", lines.len());
    assert_eq!(status.code(), Some(0));
}

#[test]
fn the_line_limit_ignores_the_line_end_and_covers_an_unterminated_last_line() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![]);
    let mut rpc = Rpc::start(dir.path(), &api);
    // Exactly 1 MiB of payload, then CRLF: accepted.
    let head = r#"{"id":"x","type":"get_state","pad":""#;
    let tail = r#""}"#;
    let pad = "p".repeat(1024 * 1024 - head.len() - tail.len());
    let payload = format!("{head}{pad}{tail}");
    assert_eq!(payload.len(), 1024 * 1024);
    let stdin = rpc.stdin.as_mut().unwrap();
    stdin.write_all(payload.as_bytes()).unwrap();
    stdin.write_all(b"\r\n").unwrap();
    assert_eq!(rpc.response("x")["success"], true);
    // Over the limit and never terminated: answered at EOF.
    let stdin = rpc.stdin.as_mut().unwrap();
    stdin.write_all(&vec![b'y'; 2 * 1024 * 1024]).unwrap();
    drop(rpc.stdin.take());
    let error = rpc.until("line_too_long", |v| v["command"] == "parse");
    assert_eq!(error["code"], "line_too_long");
    let out = rpc.finish();
    assert_eq!(out.status.code(), Some(0));
}

/// A rpc process whose stdout nobody reads until `drain`, so that it blocks on a full pipe.
fn rpc_unread(
    dir: &Path,
    api: &Mock,
    root: Option<&Path>,
) -> (std::process::Child, std::process::ChildStdin) {
    let mut cmd = with_mock(dir, api);
    cmd.args(["--mode", "rpc", "--no-session"]);
    if let Some(root) = root {
        cmd.arg("-C").arg(root);
    }
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let stdin = child.stdin.take().unwrap();
    (child, stdin)
}

fn drain(mut child: std::process::Child) -> (Vec<Value>, Option<i32>) {
    use std::io::BufRead;
    let lines = std::io::BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    (lines, child.wait().unwrap().code())
}

fn deep_root(parent: &Path) -> std::path::PathBuf {
    let mut root = parent.to_path_buf();
    for n in 0..18 {
        root.push(format!("{n:02}{}", "d".repeat(200)));
    }
    fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn shutdowns_in_one_write_behind_a_blocked_main_loop_are_all_answered() {
    let parent = tempfile::tempdir().unwrap();
    let root = deep_root(parent.path());
    let api = mock(vec![]);
    let (child, mut stdin) = rpc_unread(parent.path(), &api, Some(&root));
    // Everything arrives in one read of ader's input buffer; each get_state answer is about 4 KB.
    let mut batch = String::new();
    for n in 0..20 {
        batch.push_str(&format!("{{\"id\":\"g{n}\",\"type\":\"get_state\"}}\n"));
    }
    batch.push_str("{\"id\":\"s1\",\"type\":\"shutdown\"}\n");
    for n in 0..20 {
        batch.push_str(&format!("{{\"id\":\"h{n}\",\"type\":\"get_state\"}}\n"));
    }
    batch.push_str("{\"id\":\"s2\",\"type\":\"shutdown\"}\n");
    stdin.write_all(batch.as_bytes()).unwrap();
    stdin.flush().unwrap();
    thread::sleep(std::time::Duration::from_millis(700));
    let (lines, code) = drain(child);
    let acked: Vec<&str> =
        lines.iter().filter(|v| v["command"] == "shutdown").map(|v| v["id"].as_str().unwrap()).collect();
    assert_eq!(acked, ["s1", "s2"], "{} lines", lines.len());
    assert_eq!(lines.iter().filter(|v| v["command"] == "get_state").count(), 40);
    assert_eq!(code, Some(0));
}

#[test]
fn many_short_shutdowns_behind_a_blocked_task_are_all_answered() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![text_reply(&"x".repeat(256 * 1024), 10)]);
    let (child, mut stdin) = rpc_unread(dir.path(), &api, None);
    writeln!(stdin, r#"{{"id":"p","type":"prompt","message":"go"}}"#).unwrap();
    stdin.flush().unwrap();
    // The task now blocks writing its 256 KiB answer.
    thread::sleep(std::time::Duration::from_millis(700));
    let mut batch = String::new();
    for n in 0..192 {
        batch.push_str(&format!("{{\"id\":\"s{n}\",\"type\":\"shutdown\"}}\n"));
    }
    stdin.write_all(batch.as_bytes()).unwrap();
    stdin.flush().unwrap();
    thread::sleep(std::time::Duration::from_millis(700));
    let (lines, code) = drain(child);
    let acked = lines.iter().filter(|v| v["command"] == "shutdown").count();
    assert_eq!(acked, 192);
    assert_eq!(code, Some(0));
}

/// One run of the blocked-output fixture: `get_state` answers (about 4 KB each) fill the stdout
/// pipe while nobody reads it, `input` is then written in one go, and everything is drained.
/// `None` if `input` does not fit into the pipe: who has many pipes open gets new ones of only 8 KiB
/// from Linux, and the write would wait for ever.
fn blocked_round(parent: &Path, root: &Path, input: &[u8]) -> Option<(Vec<Value>, Option<i32>)> {
    let api = mock(vec![]);
    let (child, mut stdin) = rpc_unread(parent, &api, Some(root));
    #[cfg(target_os = "linux")]
    if rustix::pipe::fcntl_getpipe_size(&stdin).unwrap() < input.len() {
        drop(stdin);
        drain(child);
        return None;
    }
    let mut first = String::new();
    for n in 0..20 {
        first.push_str(&format!("{{\"id\":\"g{n}\",\"type\":\"get_state\"}}\n"));
    }
    stdin.write_all(first.as_bytes()).unwrap();
    stdin.flush().unwrap();
    thread::sleep(std::time::Duration::from_millis(100));
    stdin.write_all(input).unwrap();
    stdin.flush().unwrap();
    thread::sleep(std::time::Duration::from_millis(100));
    Some(drain(child))
}

fn acked(lines: &[Value]) -> Vec<&str> {
    lines.iter().filter(|v| v["command"] == "shutdown").map(|v| v["id"].as_str().unwrap()).collect()
}

#[test]
fn shutdowns_inside_one_buffer_are_never_lost_across_many_runs() {
    let parent = tempfile::tempdir().unwrap();
    let root = deep_root(parent.path());
    let mut batch = String::from("{\"id\":\"s1\",\"type\":\"shutdown\"}\n");
    for n in 0..20 {
        batch.push_str(&format!("{{\"id\":\"h{n}\",\"type\":\"get_state\"}}\n"));
    }
    batch.push_str("{\"id\":\"s2\",\"type\":\"shutdown\"}\n");
    for round in 0..25 {
        let (lines, code) = blocked_round(parent.path(), &root, batch.as_bytes()).unwrap();
        assert_eq!((acked(&lines), code), (vec!["s1", "s2"], Some(0)), "round {round}");
    }
}

#[test]
fn a_shutdown_behind_thousands_of_blank_lines_in_the_next_buffer_is_never_lost() {
    let parent = tempfile::tempdir().unwrap();
    let root = deep_root(parent.path());
    // 16 KiB in one write: the first 8 KiB holds s1 padded with spaces, the second s2 and blank lines.
    let s1 = "{\"id\":\"s1\",\"type\":\"shutdown\"}";
    let s2 = "{\"id\":\"s2\",\"type\":\"shutdown\"}\n";
    let mut input = format!("{}{s1}\n", " ".repeat(8192 - s1.len() - 1));
    input.push_str(s2);
    while input.len() < 16384 {
        input.push_str(" \n");
    }
    assert_eq!(input.len(), 16384);
    for round in 0..25 {
        let Some((lines, code)) = blocked_round(parent.path(), &root, input.as_bytes()) else {
            eprintln!("round {round} skipped: the pipe is too small");
            continue;
        };
        assert_eq!((acked(&lines), code), (vec!["s1", "s2"], Some(0)), "round {round}");
    }
}

#[test]
fn a_last_command_without_a_line_end_is_answered_when_stdin_is_already_closed() {
    let parent = tempfile::tempdir().unwrap();
    let root = deep_root(parent.path());
    let api = mock(vec![]);
    for round in 0..10 {
        // The writer is gone before ader starts, so its first poll reports POLLHUP.
        let (reader, mut writer) = std::io::pipe().unwrap();
        let mut input = String::new();
        for n in 0..20 {
            input.push_str(&format!("{{\"id\":\"g{n}\",\"type\":\"get_state\"}}\n"));
        }
        input.push_str("{\"id\":\"s1\",\"type\":\"shutdown\"}\n");
        for n in 0..24 {
            input.push_str(&format!("{{\"id\":\"h{n}\",\"type\":\"get_state\"}}\n"));
        }
        input.push_str("{\"id\":\"s2\",\"type\":\"shutdown\"}");
        writer.write_all(input.as_bytes()).unwrap();
        drop(writer);
        let mut child = with_mock(parent.path(), &api)
            .args(["--mode", "rpc", "--no-session", "-C"])
            .arg(&root)
            .stdin(Stdio::from(reader))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Nobody reads stdout yet, so ader blocks on a full pipe with everything read.
        thread::sleep(std::time::Duration::from_millis(300));
        let (lines, code) = {
            use std::io::BufRead;
            let lines: Vec<Value> = std::io::BufReader::new(child.stdout.take().unwrap())
                .lines()
                .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
                .collect();
            (lines, child.wait().unwrap().code())
        };
        assert_eq!((acked(&lines), code), (vec!["s1", "s2"], Some(0)), "round {round}");
    }
}

/// Runs one text turn against an openai-compat mock whose final chunk carries `usage` (none when
/// null) and returns the `turn` and `task_end` usage of `--mode json` plus the session's usage.
fn usage_of_a_compat_run(usage: Value) -> (Value, Value, Value) {
    let dir = tempfile::tempdir().unwrap();
    let mut chunks = vec![chat_chunk(json!({"content": "hi"}), None), chat_chunk(json!({}), Some("stop"))];
    if !usage.is_null() {
        chunks.push(json!({"id": "chatcmpl-1", "choices": [], "usage": usage}));
    }
    let api = mock(vec![chat(&chunks)]);
    let out = ader(dir.path())
        .env("OPENAI_COMPAT_BASE_URL", &api.url)
        .args(["--mode", "json", "-p", "go", "--model", "openai-compat/local"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = events(&out);
    let turn = all.iter().find(|e| e["type"] == "turn").unwrap()["usage"].clone();
    let end = all.iter().find(|e| e["type"] == "task_end").unwrap()["usage"].clone();
    let logged =
        session_lines(dir.path()).into_iter().find(|l| l["type"] == "assistant").unwrap()["usage"].clone();
    (turn, end, logged)
}

#[test]
fn json_events_keep_unknown_usage_null_and_measured_zero_zero() {
    // OpenAI shape: no cache writes are reported, the cached count is measured (0).
    let (turn, end, logged) = usage_of_a_compat_run(
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 0}}),
    );
    let want = json!({"input": 100, "output": 5, "cache_read": 0, "cache_write": null});
    assert_eq!((&turn, &end, &logged), (&want, &want, &want));

    // No usage at all, and a total without the split: nothing is known.
    let none = json!({"input": null, "output": null, "cache_read": null, "cache_write": null});
    for usage in [Value::Null, json!({"total_tokens": 120})] {
        let (turn, end, logged) = usage_of_a_compat_run(usage.clone());
        assert_eq!((&turn, &end, &logged), (&none, &none, &none), "{usage}");
    }
}

/// Everything ader wrote or sent in a run: stdout, stderr, the requests and the session logs.
fn everything_of(out: &Output, dir: &Path, api: &Mock) -> String {
    let mut all = stdout(out) + &stderr(out) + &serde_json::to_string(&*api.bodies.lock().unwrap()).unwrap();
    for entry in fs::read_dir(dir.join(".ader/sessions")).unwrap() {
        all += &fs::read_to_string(entry.unwrap().path()).unwrap();
    }
    if let Ok(audit) = fs::read_to_string(dir.join(".ader/audit.jsonl")) {
        all += &audit;
    }
    all
}

#[test]
fn a_sixteen_byte_key_is_masked_everywhere_and_a_shorter_one_is_refused() {
    // Exactly the minimum: ader_llm's limit and the redactor's must agree on it.
    const LONG: &str = "zq7!wX9#kL2$mN4%";
    assert_eq!(LONG.len(), ader_hooks::MIN_CREDENTIAL_BYTES);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("note.txt"), format!("the key is {LONG} ok")).unwrap();
    let code =
        "const t = await tools.fs.read({ path: 'note.txt' }); throw new Error('boom ' + JSON.stringify(t))";
    // The final text carries the key split over two stream chunks.
    let (head, tail) = LONG.split_at(7);
    let answer = chat(&[
        chat_chunk(json!({"content": format!("done {head}")}), None),
        chat_chunk(json!({"content": format!("{tail} bye")}), None),
        chat_chunk(json!({}), Some("stop")),
        json!({"id": "chatcmpl-1", "choices": [], "usage": {"prompt_tokens": 60, "completion_tokens": 7,
            "cost": 0.002, "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0}}}),
    ]);
    let api = mock(vec![chat_script(&json!({"code": code}).to_string(), 50), answer]);
    let out = with_openrouter(dir.path(), &api)
        .env("OPENROUTER_API_KEY", LONG)
        .args(["--mode", "json", "-p", &format!("go, my key is {LONG}"), "--model", "openrouter/vendor/m"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = everything_of(&out, dir.path(), &api);
    assert!(!all.contains(LONG) && !all.contains(head) && !all.contains(tail), "{all}");
    let bodies = api.bodies.lock().unwrap().clone();
    assert!(bodies[0].to_string().contains("go, my key is [redacted]"), "{}", bodies[0]);
    assert!(bodies[1].to_string().contains("the key is [redacted] ok"), "{}", bodies[1]);
    let all_events = events(&out);
    let end = all_events.iter().find(|e| e["type"] == "script_end").unwrap();
    assert!(end["error"].to_string().contains("[redacted]"), "{end}");
    let streamed: String = all_events
        .iter()
        .filter(|e| e["type"] == "text_delta")
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert_eq!(streamed, "done [redacted] bye");
    let final_answer = all_events.iter().find(|e| e["type"] == "final_answer").unwrap();
    assert_eq!(final_answer["text"], "done [redacted] bye");

    // One byte less is refused with a way out, and the value is not echoed.
    for short in [&LONG[..15], "type"] {
        let api = mock(vec![]);
        let out = with_openrouter(dir.path(), &api)
            .env("OPENROUTER_API_KEY", short)
            .args(["-p", "go", "--model", "openrouter/a/b"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{short}");
        let err = stderr(&out);
        assert!(err.contains("OPENROUTER_API_KEY must be at least 16 bytes"), "{err}");
        assert!(err.contains("leave OPENROUTER_API_KEY unset"), "{err}");
        assert!(!err.contains(short), "{err}");
        // The kit reads this line to know that nothing was billed when no session log exists.
        assert_eq!(err.lines().last(), Some("ader: the task did not start, so no request was sent"), "{err}");
        assert!(api.bodies.lock().unwrap().is_empty());
    }
}

/// A key equal to a name in every session record used to rename that field in the log, so the
/// metrics reader found no billed call. Such a key is refused now; a value of a configured
/// heuristic secret (8 bytes or more) that equals a field name is masked as a value only.
#[test]
fn a_secret_that_equals_a_field_name_cannot_corrupt_the_session_log() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![chat_text("fine", 60, 0)]);
    let out = with_openrouter(dir.path(), &api)
        .env("OPENROUTER_API_KEY", "type")
        .args(["--mode", "json", "-p", "go", "--model", "openrouter/vendor/m"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!dir.path().join(".ader/sessions").exists());

    // A secret-named variable with a field name as its value (8 bytes or more).
    let api = mock(vec![chat_text("fine", 60, 0)]);
    let out = with_openrouter(dir.path(), &api)
        .env("MY_SERVICE_TOKEN", "tool_use_id")
        .args(["--mode", "json", "-p", "go", "--model", "openrouter/vendor/m"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let lines = session_lines(dir.path());
    let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["session", "user", "assistant", "summary"]);
    assert!(lines[2]["billed_tokens"].is_number() && lines[2]["usage"]["input"] == 60, "{}", lines[2]);
}

#[test]
fn an_unrelated_provider_key_is_masked_too() {
    const OTHER: &str = "oai-k9-0123456789";
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("note.txt"), format!("x {OTHER} y")).unwrap();
    let code = "return await tools.fs.read({ path: 'note.txt' })";
    let api = mock(vec![chat_script(&json!({"code": code}).to_string(), 50), chat_text("done", 60, 0)]);
    let out = ader(dir.path())
        .env("OPENAI_COMPAT_BASE_URL", &api.url)
        .env("OPENAI_API_KEY", OTHER)
        .args(["-p", "go", "--model", "openai-compat/local"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let second = api.bodies.lock().unwrap()[1].to_string();
    assert!(second.contains("x [redacted] y") && !second.contains(OTHER), "{second}");
}

/// One Anthropic text turn whose `message_start` carries exactly `usage`.
fn text_reply_with_usage(usage: Value) -> Reply {
    let events = vec![
        json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant",
            "model": "claude-haiku-5-5", "content": [], "usage": usage}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}}),
        json!({"type": "message_stop"}),
    ];
    sse(&events)
}

/// (usage of message_start, the usage ader must report). A cache count the API did not send is null.
fn anthropic_cache_cases() -> [(Value, Value); 4] {
    let base = json!({"input_tokens": 10});
    let with = |extra: Value| {
        let mut u = base.clone();
        u.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        u
    };
    let want = |read: Value, write: Value| json!({"input": 10, "output": 7, "cache_read": read, "cache_write": write});
    [
        (base.clone(), want(Value::Null, Value::Null)),
        (with(json!({"cache_creation_input_tokens": 12})), want(Value::Null, json!(12))),
        (with(json!({"cache_read_input_tokens": 9})), want(json!(9), Value::Null)),
        (
            with(json!({"cache_read_input_tokens": 8, "cache_creation_input_tokens": 0})),
            want(json!(8), json!(0)),
        ),
    ]
}

#[test]
fn anthropic_cache_counts_the_api_did_not_send_are_null_in_json_events_and_the_session() {
    for (sent, want) in anthropic_cache_cases() {
        let dir = tempfile::tempdir().unwrap();
        let api = mock(vec![text_reply_with_usage(sent.clone())]);
        let out = with_mock(dir.path(), &api).args(["--mode", "json", "-p", "go"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        let all = events(&out);
        let usage_of = |kind: &str| all.iter().find(|e| e["type"] == kind).unwrap()["usage"].clone();
        let logged = |kind: &str| {
            session_lines(dir.path()).into_iter().find(|l| l["type"] == kind).unwrap()["usage"].clone()
        };
        for (what, got) in [
            ("turn", usage_of("turn")),
            ("task_end", usage_of("task_end")),
            ("session assistant", logged("assistant")),
            ("session summary", logged("summary")),
        ] {
            assert_eq!(got, want, "{what} for {sent}");
        }
    }
}

#[test]
fn anthropic_cache_counts_the_api_did_not_send_are_null_in_rpc_events() {
    let [(sent, want), ..] = anthropic_cache_cases();
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![text_reply_with_usage(sent)]);
    let mut rpc = Rpc::start(dir.path(), &api);
    rpc.send(r#"{"id":"p1","type":"prompt","message":"go"}"#);
    let end = rpc.until("task_end", |v| v["type"] == "task_end");
    let turn = rpc.seen.iter().find(|v| v["type"] == "turn").unwrap();
    assert_eq!((&turn["usage"], &end["usage"]), (&want, &want));
    drop(rpc.finish());
}

#[test]
fn a_turn_without_cache_counts_makes_the_sum_of_a_mixed_run_null() {
    // Turn 1 reports both cache counts, turn 2 none: the total of either is unknown.
    let dir = tempfile::tempdir().unwrap();
    let first = json!({"input_tokens": 10, "cache_read_input_tokens": 8, "cache_creation_input_tokens": 0});
    let code = "return 1";
    let script = {
        let mut events = vec![
            json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant",
                "model": "claude-haiku-5-5", "content": [], "usage": first}}),
            json!({"type": "content_block_start", "index": 0, "content_block":
                {"type": "tool_use", "id": "toolu_1", "name": "codemode", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta":
                {"type": "input_json_delta", "partial_json": json!({"code": code}).to_string()}}),
            json!({"type": "content_block_stop", "index": 0}),
        ];
        events.extend(end("tool_use", 20));
        sse(&events)
    };
    let api = mock(vec![script, text_reply_with_usage(json!({"input_tokens": 10}))]);
    let out = with_mock(dir.path(), &api).args(["--mode", "json", "-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = events(&out);
    let turns: Vec<&Value> = all.iter().filter(|e| e["type"] == "turn").collect();
    assert_eq!(turns[0]["usage"], json!({"input": 10, "output": 20, "cache_read": 8, "cache_write": 0}));
    assert_eq!(turns[1]["usage"], json!({"input": 10, "output": 7, "cache_read": null, "cache_write": null}));
    let end = all.iter().find(|e| e["type"] == "task_end").unwrap();
    assert_eq!(end["usage"], json!({"input": 20, "output": 27, "cache_read": null, "cache_write": null}));
}

// ---- the sinks: every byte ader writes is masked where it leaves the process ----

const SINK_KEY: &str = "sk-sink-key-0123456789";

#[test]
fn an_unknown_model_error_never_quotes_a_credential() {
    let dir = tempfile::tempdir().unwrap();
    for mode in ["text", "json"] {
        let out = with_mock(dir.path(), &mock(vec![]))
            .env("ANTHROPIC_API_KEY", SINK_KEY)
            .args(["--mode", mode, "-p", "go", "--model", &format!("bogus/{SINK_KEY}")])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{mode}");
        let all = stdout(&out) + &stderr(&out);
        assert!(all.contains("unknown provider `bogus`") && all.contains("[redacted]"), "{mode}: {all}");
        assert!(!all.contains(SINK_KEY), "{mode}: {all}");
    }
}

#[test]
fn a_usage_error_never_quotes_a_credential() {
    let dir = tempfile::tempdir().unwrap();
    let out = ader(dir.path()).env("OPENAI_API_KEY", SINK_KEY).args(["--bogus", SINK_KEY]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(!stderr(&out).contains(SINK_KEY), "{}", stderr(&out));
}

#[test]
fn a_credential_in_the_project_directory_name_is_masked_in_task_end_and_on_stderr() {
    let parent = tempfile::tempdir().unwrap();
    let dir = parent.path().join(format!("proj-{SINK_KEY}"));
    fs::create_dir(&dir).unwrap();
    let api = mock(vec![text_reply("done", 10)]);
    let out = with_mock(&dir, &api)
        .env("ANTHROPIC_API_KEY", SINK_KEY)
        .args(["--mode", "json", "-p", "go"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = stdout(&out) + &stderr(&out);
    assert!(!all.contains(SINK_KEY), "{all}");
    let end = events(&out).into_iter().find(|e| e["type"] == "task_end").unwrap();
    assert!(end["session"].as_str().unwrap().contains("proj-[redacted]"), "{end}");
}

#[test]
fn an_rpc_request_id_holding_a_credential_is_masked_in_every_line_that_echoes_it() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![text_reply("done", 10)]);
    let mut cmd = with_mock(dir.path(), &api);
    cmd.env("ANTHROPIC_API_KEY", SINK_KEY).args(["--mode", "rpc", "--no-session"]);
    let mut rpc = Rpc::spawn(cmd);
    let id = format!("req-{SINK_KEY}");
    rpc.send(&json!({"id": id, "type": "prompt", "message": "go"}).to_string());
    rpc.until("task_end", |v| v["type"] == "task_end");
    rpc.send(&json!({"id": "bye", "type": "shutdown"}).to_string());
    rpc.response("bye");
    let seen = serde_json::to_string(&rpc.seen).unwrap();
    assert!(!seen.contains(SINK_KEY), "{seen}");
    assert!(seen.contains("req-[redacted]"), "{seen}");
    let out = rpc.finish();
    assert!(!stderr(&out).contains(SINK_KEY), "{}", stderr(&out));
}

/// Every write to stdout or stderr is in `sink.rs`; a source that prints on its own bypasses the
/// masking, however carefully it masks what it knows.
#[test]
fn nothing_but_the_sink_writes_to_stdout_or_stderr() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut checked = 0;
    for entry in fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap() == "sink.rs" || path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        // Doc and line comments may name them.
        let code: String =
            text.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        for needle in ["println!", "print!", "eprintln!", "eprint!", "stdout()", "stderr()", "libc::write"] {
            assert!(!code.contains(needle), "{} writes with `{needle}` outside sink.rs", path.display());
        }
        checked += 1;
    }
    assert!(checked >= 4, "the sources were not found");
}

#[test]
fn the_first_thing_main_does_is_to_make_the_process_non_dumpable() {
    let main = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs")).unwrap();
    let body = main.split_once("fn main() -> ExitCode {").expect("fn main").1;
    let first = body.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("//")).unwrap();
    assert_eq!(first, "make_non_dumpable();");
}

// ---- credentials on an inherited descriptor: ader's own environment never holds them ----

/// Runs ader with `entries` (the bytes of the handover) on descriptor 3 and `ADER_CREDENTIALS_FD=3`
/// as the only mention of them in the environment, and returns what a same-user observer could
/// read from `/proc/<pid>/environ` while it ran.
#[cfg(target_os = "linux")]
fn run_with_descriptor(
    dir: &Path,
    entries: &[u8],
    args: &[&str],
    envs: &[(&str, &str)],
) -> (Output, Vec<String>) {
    run_with_handover(dir, "handover", entries, args, envs)
}

/// As `run_with_descriptor`; a `name` ending in `.file` hands the entries over as a regular file
/// on descriptor 3 (which a program could read again from the start), any other as a pipe.
#[cfg(target_os = "linux")]
fn run_with_handover(
    dir: &Path,
    name: &str,
    entries: &[u8],
    args: &[&str],
    envs: &[(&str, &str)],
) -> (Output, Vec<String>) {
    let file = dir.join(name);
    fs::write(&file, entries).unwrap();
    let mut cmd = Command::new("bash");
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs(envs.iter().copied())
        .args(["-c", r#"case $1 in *.file) exec 3<"$1";; *) exec 3< <(cat "$1");; esac; shift; ADER_CREDENTIALS_FD=3 exec "$@""#, "bash", name])
        .arg(env!("CARGO_BIN_EXE_ader"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn().unwrap();
    let pid = child.id();
    let samples = Arc::new(Mutex::new(Vec::new()));
    let (stop, seen) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), samples.clone());
    let flag = stop.clone();
    let sampler = thread::spawn(move || {
        while !flag.load(std::sync::atomic::Ordering::Relaxed) {
            if let Ok(bytes) = fs::read(format!("/proc/{pid}/environ")) {
                seen.lock().unwrap().push(String::from_utf8_lossy(&bytes).into_owned());
            }
        }
    });
    let out = child.wait_with_output().unwrap();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sampler.join().unwrap();
    let samples = samples.lock().unwrap().clone();
    (out, samples)
}

#[cfg(target_os = "linux")]
#[test]
fn a_credential_on_the_descriptor_works_and_is_never_in_the_environment_of_ader() {
    let dir = tempfile::tempdir().unwrap();
    let entries = format!("ANTHROPIC_API_KEY={SINK_KEY}\0ANTHROPIC_BASE_URL=");
    for (mode, args) in
        [("version", &["--version"][..]), ("json", &["--mode", "json", "-p", "key is KEY"][..])]
    {
        let api = mock(vec![text_reply("done", 10)]);
        let mut bytes = entries.clone().into_bytes();
        bytes.extend_from_slice(api.url.as_bytes());
        bytes.push(0);
        let args: Vec<String> = args.iter().map(|a| a.replace("KEY", SINK_KEY)).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (out, samples) = run_with_descriptor(dir.path(), &bytes, &args, &[]);
        assert_eq!(out.status.code(), Some(0), "{mode}: {}", stderr(&out));
        for sample in &samples {
            assert!(!sample.contains(SINK_KEY), "{mode}: the key was readable in the environment");
        }
        if mode == "json" {
            // The held key is known to the masking and reached the provider.
            let body = api.bodies.lock().unwrap()[0].to_string();
            assert!(body.contains("key is [redacted]") && !body.contains(SINK_KEY), "{body}");
            assert!(!(stdout(&out) + &stderr(&out)).contains(SINK_KEY));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_partial_or_malformed_handover_stops_the_run_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    let good = format!("ANTHROPIC_API_KEY={SINK_KEY}\0");
    for (why, bytes) in [
        ("unterminated final entry", format!("ANTHROPIC_API_KEY={SINK_KEY}")),
        ("valid then unterminated", format!("{good}ANTHROPIC_BASE_URL=http://127.0.0.1:9")),
        ("not NAME=value", "novalue\0".to_owned()),
    ] {
        let (out, _) = run_with_descriptor(dir.path(), bytes.as_bytes(), &["-p", "go"], &[]);
        assert_eq!(out.status.code(), Some(1), "{why}: {}", stderr(&out));
        assert!(stderr(&out).contains("ADER_CREDENTIALS_FD: "), "{why}: {}", stderr(&out));
        assert!(!stderr(&out).contains(SINK_KEY), "{why}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_short_credential_of_any_provider_is_refused_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![]);
    // Inactive provider, short value: the prompt would have it masked, and so would the session log.
    let out =
        with_mock(dir.path(), &api).env("OPENAI_API_KEY", "assistant").args(["-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("OPENAI_API_KEY must be at least 16 bytes") && err.contains("unset"), "{err}");
    assert!(!err.contains("assistant"), "{err}");
    assert!(api.bodies.lock().unwrap().is_empty());
    // The same through the descriptor.
    let (out, _) = run_with_descriptor(dir.path(), b"OPENAI_API_KEY=assistant\0", &["-p", "go"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("OPENAI_API_KEY must be at least 16 bytes"), "{}", stderr(&out));
}

fn audit_records(dir: &Path) -> Vec<Value> {
    let text = fs::read_to_string(dir.join(".ader/audit.jsonl")).unwrap();
    text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn events_come_in_completion_order_and_seq_is_the_invocation_order() {
    let dir = tempfile::tempdir().unwrap();
    let home = global("[allow]\nexec = [\"sleep\"]\n");
    let code = "await Promise.all([tools.exec({cmd: 'sleep', args: ['0.18']}), api('fs.read')]); return 'ok'";
    let api = mock(vec![script_reply(code, 120), text_reply("done", 150)]);
    let out = with_mock(dir.path(), &api)
        .env("ADER_CONFIG_HOME", home.path())
        .args(["--mode", "json", "-p", "go"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = events(&out);
    let calls: Vec<&Value> = all.iter().filter(|e| e["type"] == "host_call").collect();
    // Which of the two finishes first is up to the scheduler; what is fixed is the number each got
    // (the order the script made them in) and that events and audit lines agree on it.
    let seq_of = |function: &str| {
        calls.iter().find(|c| c["function"] == function).and_then(|c| c["seq"].as_u64()).unwrap()
    };
    assert_eq!((seq_of("exec"), seq_of("@api")), (1, 2), "{calls:?}");
    let audit = audit_records(dir.path());
    let events_seq: Vec<_> = calls.iter().map(|c| c["seq"].clone()).collect();
    assert_eq!(audit.iter().map(|l| l["seq"].clone()).collect::<Vec<_>>(), events_seq);
}

/// `seq` is the script's call order, not the order calls reach the host: 200 times, the call made first
/// is numbered first, however the workers are scheduled.
#[test]
fn seq_follows_the_order_the_script_made_its_calls() {
    let dir = tempfile::tempdir().unwrap();
    // 400 calls take seconds, and minutes on a loaded machine: the budget is not what is tested.
    let home = global("[allow]\nexec = [\"sleep\"]\n[budget]\nscript_s = 300\n");
    let code = "for (let i = 0; i < 200; i++) { \
         await Promise.all([tools.exec({cmd: 'sleep', args: ['0']}), api('fs.read')]); } return 'ok'";
    let api = mock(vec![script_reply(code, 120), text_reply("done", 150)]);
    let out = with_mock(dir.path(), &api)
        .env("ADER_CONFIG_HOME", home.path())
        .args(["--mode", "json", "-p", "go"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = events(&out);
    let end = all.iter().find(|e| e["type"] == "script_end").unwrap();
    assert_eq!(end["ok"].as_bool(), Some(true), "the script did not finish: {end}");
    let mut by_seq: Vec<(u64, String)> = all
        .iter()
        .filter(|e| e["type"] == "host_call")
        .map(|e| (e["seq"].as_u64().unwrap(), e["function"].as_str().unwrap().to_owned()))
        .collect();
    by_seq.sort();
    assert_eq!(by_seq.len(), 400);
    for (i, pair) in by_seq.chunks(2).enumerate() {
        let expected = [(2 * i as u64 + 1, "exec"), (2 * i as u64 + 2, "@api")];
        assert_eq!([(pair[0].0, pair[0].1.as_str()), (pair[1].0, pair[1].1.as_str())], expected);
    }
}

/// Eight batches of 256 parallel reads: the n-th event is the n-th audit record.
const PROBE: &str = "for (let b = 0; b < 8; b++) { \
    await Promise.all(Array.from({length: 256}, () => tools.fs.read({path: 'a.txt'}))); } return 'ok'";

fn assert_streams_agree(calls: &[&Value], audit: &[Value]) {
    assert_eq!((calls.len(), audit.len()), (2048, 2048));
    let mismatches = calls.iter().zip(audit).filter(|(c, a)| c["seq"] != a["seq"]).count();
    assert_eq!(mismatches, 0, "events and audit records differ in position");
    let mut seqs: Vec<u64> = audit.iter().map(|a| a["seq"].as_u64().unwrap()).collect();
    seqs.sort_unstable();
    assert_eq!(seqs, (1..=2048).collect::<Vec<u64>>());
}

#[test]
fn json_events_and_audit_records_agree_in_position_under_parallel_calls() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "x").unwrap();
    let api = mock(vec![script_reply(PROBE, 120), text_reply("done", 150)]);
    let out = with_mock(dir.path(), &api).args(["--mode", "json", "-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = events(&out);
    let calls: Vec<&Value> = all.iter().filter(|e| e["type"] == "host_call").collect();
    assert_streams_agree(&calls, &audit_records(dir.path()));
}

#[test]
fn rpc_events_and_audit_records_agree_in_position_under_parallel_calls() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "x").unwrap();
    let api = mock(vec![script_reply(PROBE, 120), text_reply("done", 150)]);
    let mut rpc = Rpc::start(dir.path(), &api);
    rpc.send(r#"{"id":"p1","type":"prompt","message":"go"}"#);
    rpc.until("task_end", |v| v["type"] == "task_end");
    let calls: Vec<&Value> = rpc.seen.iter().filter(|v| v["type"] == "host_call").collect();
    assert_streams_agree(&calls, &audit_records(dir.path()));
    rpc.send(r#"{"id":"bye","type":"shutdown"}"#);
    rpc.response("bye");
    rpc.finish();
}

#[test]
fn calls_refused_for_a_full_queue_are_numbered_and_reported_like_any_refused_call() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..1100 {
        fs::write(dir.path().join(format!("f{i}")), "x").unwrap();
    }
    // Calls made while 1,024 wait for an answer are refused; which ones depends on how fast answers arrive.
    let code = "const ps = []; for (let i = 0; i < 1100; i++) { \
         ps.push(tools.fs.read({path: 'f' + i}).catch(() => null)); } \
         await Promise.all(ps); return ps.length";
    let api = mock(vec![script_reply(code, 120), text_reply("done", 150)]);
    let out = with_mock(dir.path(), &api).args(["--mode", "json", "-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = events(&out);
    let calls: Vec<&Value> = all.iter().filter(|e| e["type"] == "host_call").collect();
    let have: std::collections::BTreeSet<u64> = calls.iter().map(|c| c["seq"].as_u64().unwrap()).collect();
    let missing: Vec<u64> = (1..=1100).filter(|s| !have.contains(s)).collect();
    assert_eq!(
        calls.len(),
        1100,
        "missing seqs {:?}..{:?} ({}); {}",
        missing.first(),
        missing.last(),
        missing.len(),
        stderr(&out)
    );
    // The i-th call of the script is numbered i + 1, whether it ran or was refused.
    let mut refused = Vec::new();
    for c in &calls {
        let seq = c["seq"].as_u64().unwrap();
        match c["args"]["path"].as_str() {
            Some(path) => assert_eq!(path, format!("f{}", seq - 1)),
            None => refused.push(seq),
        }
    }
    assert!(!refused.is_empty() && refused.iter().all(|s| *s > 1024), "{refused:?}");
    assert!(calls.iter().filter(|c| c["args"].is_null()).all(|c| c["outcome"] == "error"));
    let mut seqs: Vec<u64> = calls.iter().map(|c| c["seq"].as_u64().unwrap()).collect();
    seqs.sort_unstable();
    assert_eq!(seqs, (1..=1100).collect::<Vec<u64>>());
    let audit = audit_records(dir.path());
    assert_eq!(audit.len(), 1100);
    assert!(calls.iter().zip(&audit).all(|(c, a)| c["seq"] == a["seq"] && c["function"] == a["function"]));
}

#[test]
fn past_the_event_cap_one_events_truncated_names_the_last_seq_sent() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "x").unwrap();
    let code = "for (let b = 0; b < 11; b++) { \
         await Promise.all(Array.from({length: 1000}, () => tools.fs.read({path: 'a.txt'}))); } return 'ok'";
    let api = mock(vec![script_reply(code, 120), text_reply("done", 150)]);
    let out = with_mock(dir.path(), &api).args(["--mode", "json", "-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let all = events(&out);
    let kinds = types(&all);
    let calls: Vec<&Value> = all.iter().filter(|e| e["type"] == "host_call").collect();
    assert_eq!(calls.len(), 10_000);
    let truncated: Vec<&Value> = all.iter().filter(|e| e["type"] == "events_truncated").collect();
    assert_eq!(truncated.len(), 1, "{kinds:?}");
    assert_eq!((truncated[0]["script"].as_u64(), &truncated[0]["last_seq"]), (Some(1), &calls[9999]["seq"]));
    let at = |kind: &str| kinds.iter().rposition(|k| *k == kind).unwrap();
    assert!(at("host_call") < at("events_truncated") && at("events_truncated") < at("host_calls_dropped"));
    // The audit log has room for all of them; position matches up to the cap and `seq` beyond it.
    let audit = audit_records(dir.path());
    assert_eq!(audit.len(), 11_000);
    assert!(calls.iter().zip(&audit).all(|(c, a)| c["seq"] == a["seq"]));
}

#[test]
fn a_relative_config_home_is_refused() {
    // A relative path could name a directory inside the project, which the project controls.
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("cfg")).unwrap();
    let out =
        ader(dir.path()).env("ADER_CONFIG_HOME", "cfg").args(["--mode", "json", "-p", "t"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("ADER_CONFIG_HOME") && stderr(&out).contains("absolute"),
        "{}",
        stderr(&out)
    );
    assert_eq!(events(&out)[0]["exit_code"], 2);
}

#[test]
fn a_dot_dot_after_a_component_the_kernel_cannot_traverse_exits_two_naming_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    fs::create_dir(root.join("store")).unwrap();
    fs::write(root.join("regular"), "").unwrap();
    fs::create_dir(root.join("locked")).unwrap();
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    std::os::unix::fs::symlink("regular/../store", root.join("via_file")).unwrap();
    std::os::unix::fs::symlink("locked/../store", root.join("via_locked")).unwrap();
    let cases = [
        (root.join("via_file"), "regular"),
        (root.join("via_locked"), "locked"),
        (root.join("regular/../store"), "regular"),
        (root.join("locked/../store"), "locked"),
    ];
    let outs: Vec<_> = cases
        .iter()
        .map(|(home, _)| {
            let text = ader(dir.path()).env("ADER_CONFIG_HOME", home).args(["-p", "t"]).output().unwrap();
            let json = ader(dir.path())
                .env("ADER_CONFIG_HOME", home)
                .args(["--mode", "json", "-p", "t"])
                .output()
                .unwrap();
            (text, json)
        })
        .collect();
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    for ((home, name), (text, json)) in cases.iter().zip(outs) {
        for out in [&text, &json] {
            assert_eq!(out.status.code(), Some(2), "{}: {}", home.display(), stderr(out));
        }
        let wanted = root.join(name).display().to_string();
        assert!(stderr(&text).contains(&wanted), "{}: {}", home.display(), stderr(&text));
        assert_eq!(events(&json)[0]["type"], "error");
        assert!(events(&json)[0].to_string().contains(&wanted), "{}", home.display());
    }
}

#[test]
fn a_global_path_with_a_plainly_absent_component_before_dot_dot_runs() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    fs::create_dir(home.join("store")).unwrap();
    let api = mock(vec![text_reply("hi", 10)]);
    let path = home.join("missing/../store");
    let ok = with_mock(dir.path(), &api).env("ADER_CONFIG_HOME", &path).args(["-p", "t"]).output().unwrap();
    assert_eq!(ok.status.code(), Some(0), "{}", stderr(&ok));
    assert!(!stderr(&ok).contains("set up the tools"), "{}", stderr(&ok));
}

/// What a program started by `tools.exec` can see of the handover, with and without the sandbox:
/// no credential, no `ADER_CREDENTIALS_FD`, and nothing readable on the inherited descriptors (a
/// pipe the handover already drained). Each descriptor is read without blocking: the test process can
/// inherit unrelated pipes whose writer stays open (a CI runner's), and a blocking `cat` on one of them
/// would wait until the script's time limit.
#[cfg(target_os = "linux")]
#[test]
fn a_program_started_by_exec_sees_nothing_of_the_descriptor_handover() {
    let code = "const r = await tools.exec({ cmd: 'sh', args: ['-c', \
        'env; for f in /proc/self/fd/*; do case $f in */0|*/1|*/2) ;; *) dd if=$f iflag=nonblock bs=65536 count=16 2>/dev/null;; esac; done; echo END'] }); \
        return r.stdout + r.stderr";
    for (backend, sandbox) in [("off", "[sandbox]\nbackend = \"off\"\n"), ("auto", "")] {
        let dir = tempfile::tempdir().unwrap();
        let home = global(&format!("[allow]\nexec = [\"sh\"]\n{sandbox}"));
        let api = mock(vec![script_reply(code, 50), text_reply("done", 50)]);
        let entries = format!("ANTHROPIC_API_KEY={SINK_KEY}\0ANTHROPIC_BASE_URL={}\0", api.url);
        let envs = [("ADER_CONFIG_HOME", home.path().to_str().unwrap())];
        let (out, _) = run_with_descriptor(dir.path(), entries.as_bytes(), &["-p", "go"], &envs);
        assert_eq!(out.status.code(), Some(0), "{backend}: {}", stderr(&out));
        let result = api.bodies.lock().unwrap()[1]["messages"][2]["content"][0]["content"].to_string();
        assert!(result.contains("END"), "{backend}: the program did not run: {result}");
        assert!(!result.contains(SINK_KEY) && !result.contains("ANTHROPIC"), "{backend}: {result}");
        assert!(!result.contains("ADER_CREDENTIALS_FD"), "{backend}: {result}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_descriptor_that_can_be_read_again_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![]);
    let entries = format!("ANTHROPIC_API_KEY={SINK_KEY}\0ANTHROPIC_BASE_URL={}\0", api.url);
    let (out, _) = run_with_handover(dir.path(), "handover.file", entries.as_bytes(), &["-p", "go"], &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("ADER_CREDENTIALS_FD: ") && err.contains("pipe"), "{err}");
    assert!(!err.contains(SINK_KEY));
    assert!(api.bodies.lock().unwrap().is_empty());
}

/// A named FIFO opened by path: reopening it through /proc/self/fd/N waits for a writer that never comes,
/// so it is refused by its kind (only an anonymous pipe is accepted), before anything is read.
#[cfg(target_os = "linux")]
#[test]
fn a_named_fifo_is_refused_and_does_not_hang() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![]);
    let entries = format!("ANTHROPIC_API_KEY={SINK_KEY}\0ANTHROPIC_BASE_URL={}\0", api.url);
    fs::write(dir.path().join("entries"), entries).unwrap();
    let script = r#"mkfifo named; { cat entries > named; } & exec 3<named; ADER_CREDENTIALS_FD=3 exec "$@""#;
    let mut child = Command::new("bash")
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .args(["-c", script, "bash", env!("CARGO_BIN_EXE_ader"), "-p", "go"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        thread::sleep(std::time::Duration::from_millis(50));
    };
    let mut err = String::new();
    child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    let status = status.expect("ader hung on a named FIFO");
    assert_eq!(status.code(), Some(1), "{err}");
    assert!(err.contains("ADER_CREDENTIALS_FD: ") && err.contains("anonymous pipe"), "{err}");
    assert!(!err.contains(SINK_KEY));
    assert!(api.bodies.lock().unwrap().is_empty());
}

/// The informational commands never read the handover: with a pipe whose writer stays open (no EOF for
/// thirty seconds) they still answer at once.
#[cfg(target_os = "linux")]
#[test]
fn informational_commands_do_not_wait_for_the_handover() {
    for flag in ["--version", "--help", "--cache-report"] {
        let mut child = Command::new("bash")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .args([
                "-c",
                r#"exec 3< <(sleep 30); ADER_CREDENTIALS_FD=3 exec "$@""#,
                "bash",
                env!("CARGO_BIN_EXE_ader"),
                flag,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            thread::sleep(std::time::Duration::from_millis(50));
        };
        assert_eq!(status.expect(flag).code(), Some(0), "{flag}");
    }
}

/// The cache report does not read the handover, so it cannot mask what is in it and must not quote the folder.
#[test]
fn the_cache_report_does_not_quote_the_folder_it_was_given() {
    let typed = "sk-ant-typed-as-a-folder";
    let out =
        Command::new(env!("CARGO_BIN_EXE_ader")).args(["--cache-report", "-C", typed]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stderr(&out), "ader: the project folder does not exist\n");
    assert!(out.stdout.is_empty());
}

/// A handover that is refused leaves the redactor without the credential it carried, so an argument
/// error must not quote the command line at all: the same bytes given as an invalid value, an unknown
/// flag or a stray positional never reach stdout or stderr, and the exit code stays 2.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_handover_never_lets_a_usage_error_quote_its_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let long = "sk-dummy-usage-0123456789";
    let short = "sk-short-12345";
    let forms: [(&str, String, &str); 6] = [
        ("an unterminated entry", format!("ANTHROPIC_API_KEY={long}"), long),
        ("a name twice", format!("ANTHROPIC_API_KEY={long}\0ANTHROPIC_API_KEY={long}\0"), long),
        ("a foreign name", format!("LD_PRELOAD={long}\0"), long),
        ("a foreign name that is the credential", format!("{long}=1\0"), long),
        ("a key under 16 bytes", format!("ANTHROPIC_API_KEY={short}\0"), short),
        (
            "a protocol word as the key",
            "ANTHROPIC_API_KEY=invalid_request_error\0".to_owned(),
            "invalid_request_error",
        ),
    ];
    for (why, bytes, secret) in forms {
        let unknown = format!("--{secret}");
        let with_value = format!("--{secret}={secret}");
        let half_a_model = format!("{secret}/");
        let arg_sets: [(i32, Vec<&str>); 6] = [
            (2, vec!["--mode", secret, "-p", "go"]),
            (2, vec![&unknown, secret, "-p", "go"]),
            (2, vec![&with_value, "-p", "go"]),
            (2, vec!["-p", "go", secret]),
            (2, vec!["--model", &half_a_model, "-p", "go"]),
            // Well formed, a role name: the refused handover itself ends the run.
            (1, vec!["--model", secret, "-p", "go"]),
        ];
        for (code, args) in &arg_sets {
            let (out, _) = run_with_descriptor(dir.path(), bytes.as_bytes(), args, &[]);
            assert_eq!(out.status.code(), Some(*code), "{why} {args:?}: {}", stderr(&out));
            let all = format!("{}{}", stderr(&out), String::from_utf8_lossy(&out.stdout));
            assert!(!all.contains(secret), "{why} {args:?}: {all}");
        }
    }
}

/// A key that equals a replayed type is refused at start like the other protocol words.
#[cfg(target_os = "linux")]
#[test]
fn a_credential_equal_to_a_replayed_reasoning_type_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    for word in ["redacted_thinking", "reasoning.encrypted"] {
        let entries = format!("OPENROUTER_API_KEY={word}\0");
        let (out, _) = run_with_descriptor(dir.path(), entries.as_bytes(), &["-p", "go"], &[]);
        assert_eq!(out.status.code(), Some(1), "{word}: {}", stderr(&out));
        assert!(stderr(&out).contains("OPENROUTER_API_KEY"), "{word}: {}", stderr(&out));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_ambiguous_or_foreign_handover_ends_the_run_and_an_empty_one_is_no_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let key = format!("ANTHROPIC_API_KEY={SINK_KEY}\0");
    for (why, bytes) in [
        ("a name twice", format!("{key}{key}")),
        ("a name outside the allowlist", format!("{key}PATH=/tmp\0")),
        ("a name outside the allowlist, LD_PRELOAD", format!("{key}LD_PRELOAD=/x\0")),
    ] {
        let (out, _) = run_with_descriptor(dir.path(), bytes.as_bytes(), &["-p", "go"], &[]);
        assert_eq!(out.status.code(), Some(1), "{why}: {}", stderr(&out));
        assert!(stderr(&out).contains("ADER_CREDENTIALS_FD: "), "{why}: {}", stderr(&out));
        assert!(!stderr(&out).contains(SINK_KEY), "{why}");
    }
    let (out, _) = run_with_descriptor(dir.path(), b"", &["-p", "go"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("ANTHROPIC_API_KEY"), "no credentials: {}", stderr(&out));
    assert!(!stderr(&out).contains("ADER_CREDENTIALS_FD: "), "{}", stderr(&out));
}

#[test]
fn a_credential_equal_to_a_protocol_word_is_refused_and_a_short_heuristic_secret_is_not_masked() {
    let dir = tempfile::tempdir().unwrap();
    for word in ["reasoning_details", "invalid_request_error"] {
        let api = mock(vec![]);
        let out =
            with_mock(dir.path(), &api).env("OPENAI_API_KEY", word).args(["-p", "go"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{word}");
        assert!(
            stderr(&out).contains("OPENAI_API_KEY") && stderr(&out).contains("structure"),
            "{}",
            stderr(&out)
        );
        assert!(!stderr(&out).contains(word));
        assert!(api.bodies.lock().unwrap().is_empty());
    }
    // DEMO_TOKEN looks like a secret but is shorter than a credential can be: it is left alone.
    let api = mock(vec![text_reply("tell demo-abc123", 10)]);
    let out = with_mock(dir.path(), &api)
        .env("DEMO_TOKEN", "demo-abc123")
        .args(["-p", "say demo-abc123"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("demo-abc123"), "{}", stdout(&out));
    assert!(api.bodies.lock().unwrap()[0].to_string().contains("say demo-abc123"));
}

#[test]
fn an_rpc_error_code_keeps_its_name_when_a_secret_looks_like_it() {
    let dir = tempfile::tempdir().unwrap();
    let api = mock(vec![]);
    let mut cmd = with_mock(dir.path(), &api);
    cmd.env("DEMO_TOKEN", "invalid_request").args(["--mode", "rpc", "--no-session"]);
    let mut rpc = Rpc::spawn(cmd);
    rpc.send(r#"{"id":"p1","type":"prompt","message":"   "}"#);
    let reply = rpc.response("p1");
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(reply["code"], "invalid_request", "{reply}");
}

/// A project whose code graph defines `value` in each of `files`, written after the sources.
fn code_project(dir: &Path, files: &[(&str, String)]) {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for (file, text) in files {
        fs::write(dir.join(file), text).unwrap();
        let id = format!("s_{file}");
        nodes.push(
            json!({ "id": format!("f_{file}"), "label": file, "source_file": file, "source_location": "L1" }),
        );
        nodes.push(json!({ "id": id, "label": "value", "source_file": file, "source_location": "L1" }));
        edges.push(json!({ "source": format!("f_{file}"), "target": id, "relation": "defines",
            "source_file": file, "source_location": "L1" }));
    }
    let graph = dir.join(".planning/codebase/graph.json");
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::write(&graph, json!({ "nodes": nodes, "edges": edges }).to_string()).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    fs::File::options().write(true).open(&graph).unwrap().set_modified(later).unwrap();
}

/// The `exports` of `tools.code.exports` as the binary's script sees them.
fn code_exports(dir: &Path) -> Value {
    let code = "const r = await tools.code.exports({}); \
                await tools.fs.write({ path: 'out.json', content: JSON.stringify(r) }); return 'ok'";
    let api = mock(vec![script_reply(code, 120), text_reply("done", 150)]);
    let out = with_mock(dir, &api).args(["-p", "list the exports"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    serde_json::from_str(&fs::read_to_string(dir.join("out.json")).unwrap()).unwrap()
}

#[test]
fn code_exports_run_the_parser_in_a_worker_of_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    code_project(dir.path(), &[("a.ts", "export const value = 1\n".into())]);
    let result = code_exports(dir.path());
    assert_eq!(result["exports"][0]["symbol"], "a.ts:value", "{result}");
    assert_eq!(result["exports"][0]["status"], "unreferenced", "{result}");
}

#[test]
fn a_file_no_stack_can_parse_is_a_parse_error_and_the_binary_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let levels = 1_300_000;
    // Each `[` has a `)` in a string beside it, so the bytes show no nesting at all.
    let deep = format!("export const x = {}1{}\n", "[\")\",".repeat(levels), "]".repeat(levels));
    code_project(dir.path(), &[("a.ts", "export const value = 1\n".into()), ("deep.ts", deep)]);
    let result = code_exports(dir.path());
    assert_eq!(result["uncertain"][0]["file"], "deep.ts", "{result}");
    assert_eq!(result["uncertain"][0]["reasons"], json!(["parse_error"]), "{result}");
    let a = result["exports"].as_array().unwrap().iter().find(|e| e["symbol"] == "a.ts:value").unwrap();
    assert_eq!(a["status"], "unreferenced", "{result}");
}

/// `a.ts` exports `value`; `b.ts` imports it as a namespace, as the graph records, and ends with a comment of
/// `parens` open parentheses (more than 512 are more nesting than is read).
fn namespace_user_project(dir: &Path, parens: usize) {
    let b = format!(
        "import * as ns from \"./a\"; console.log(Object.values(ns)[0]);\n// {}\n",
        "(".repeat(parens)
    );
    fs::write(dir.join("a.ts"), "export const value = 42;\n").unwrap();
    fs::write(dir.join("b.ts"), b).unwrap();
    let graph = json!({
        "nodes": [
            { "id": "f_a", "label": "a.ts", "source_file": "a.ts", "source_location": "L1" },
            { "id": "f_b", "label": "b.ts", "source_file": "b.ts", "source_location": "L1" },
            { "id": "s_a", "label": "value", "source_file": "a.ts", "source_location": "L1" }
        ],
        "edges": [
            { "source": "f_a", "target": "s_a", "relation": "defines", "source_file": "a.ts", "source_location": "L1" },
            { "source": "f_b", "target": "f_a", "relation": "imports_from", "source_file": "b.ts", "source_location": "L1" }
        ]
    });
    let path = dir.join(".planning/codebase/graph.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, graph.to_string()).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
}

#[test]
fn an_importer_that_could_not_be_read_leaves_what_it_imports_uncertain() {
    for (parens, reason) in [(512, "namespace_import"), (513, "importer_unparsed")] {
        let dir = tempfile::tempdir().unwrap();
        namespace_user_project(dir.path(), parens);
        let result = code_exports(dir.path());
        let a = result["exports"].as_array().unwrap().iter().find(|e| e["symbol"] == "a.ts:value").unwrap();
        assert_eq!(a["status"], "uncertain", "{parens}: {result}");
        assert_eq!(a["reason"], reason, "{parens}: {result}");
    }
}
