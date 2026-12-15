//! The built binary: argument handling, exit codes and end-to-end runs against a local mock
//! of the Anthropic API. No network.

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
fn usage_errors_exit_two_with_one_line_and_usage() {
    let dir = tempfile::tempdir().unwrap();
    let cases: [&[&str]; 5] =
        [&["--bogus"], &[], &["-p"], &["-p", "t", "extra"], &["-p", "t", "--effort", "wild"]];
    for args in cases {
        let out = ader(dir.path()).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = stderr(&out);
        assert!(err.starts_with("ader: "), "{err}");
        assert_eq!(err.lines().nth(1), Some("Usage: ader -p <task> [options]"), "{err}");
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
        "model": "claude-haiku-5-5", "content": [], "usage": {"input_tokens": input, "output_tokens": 1}}})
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
        ["2 turns", "1 scripts (0 failed)", "input 270", "output 27", "cache hit", "cost $", ".jsonl"]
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
    fs::write(dir.path().join("ader.toml"), "[allow]\nexec = [\"sh\"]\n").unwrap();
    let code =
        "const r = await tools.exec({ cmd: 'sh', args: ['-c', 'cat /proc/$PPID/environ 2>&1; echo end'] }); \
                return r.stdout + r.stderr";
    let api = mock(vec![script_reply(code, 50), text_reply("done", 50)]);
    let out =
        with_mock(dir.path(), &api).env("ADER_TEST_MARKER", MARKER).args(["-p", "task"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let bodies = api.bodies.lock().unwrap();
    let result = bodies[1]["messages"][2]["content"][0]["content"].to_string();
    assert!(result.contains("end"), "the script did not run: {result}");
    assert!(!result.contains(MARKER), "a child read ader's environment: {result}");
    assert!(result.contains("Permission denied"), "{result}");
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
fn start_endless_script(dir: &Path, api: &Mock) -> std::process::Child {
    let child = with_mock(dir, api)
        .args(["-p", "task"])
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
    let child = start_endless_script(dir.path(), &api);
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
    assert!(stderr(&out).contains("1 scripts (1 failed)"), "{}", stderr(&out));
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
