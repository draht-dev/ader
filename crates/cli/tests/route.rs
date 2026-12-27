//! The built binary with a role: the chain of `.draht/router.json` against local mocks of two providers, and the cost
//! log. No network.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};
use tempfile::TempDir;

const KEY_A: &str = "sk-test-anthropic-123456";
const KEY_B: &str = "sk-test-openrouter-123456";

const ROUTER: &str = r#"{"implement": {
    "primary": {"provider": "anthropic", "model": "claude-haiku-5-5"},
    "fallbacks": [{"provider": "openrouter", "model": "vendor/other"}]
}}"#;

struct Mock {
    url: String,
    /// Head and body of every request.
    seen: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Mock {
    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

/// Serves the given replies (status, body), one per connection.
fn mock(replies: Vec<(u16, String)>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    thread::spawn(move || {
        for (status, body) in replies {
            let Ok((mut conn, _)) = listener.accept() else { return };
            log.lock().unwrap().push(read_request(&mut conn));
            let kind = if status == 200 { "text/event-stream" } else { "application/json" };
            let head = format!(
                "HTTP/1.1 {status} X\r\nconnection: close\r\nretry-after: 0\r\ncontent-type: {kind}\r\n\r\n"
            );
            let _ = conn.write_all(format!("{head}{body}").as_bytes());
        }
    });
    Mock { url, seen }
}

fn read_request(conn: &mut TcpStream) -> (String, Value) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).unwrap_or(0) == 1 {
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_lowercase();
    let length = head.lines().find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok());
    let mut body = vec![0u8; length.unwrap_or(0)];
    conn.read_exact(&mut body).unwrap();
    (head, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn failed(status: u16, kind: &str) -> (u16, String) {
    (status, json!({"type": "error", "error": {"type": kind, "message": "ERROR-TEXT"}}).to_string())
}

fn claude(block: Value, delta: Value, stop: &str) -> (u16, String) {
    let events = [
        json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant",
            "model": "claude-haiku-5-5", "content": [], "usage": {"input_tokens": 100, "output_tokens": 1,
                "cache_read_input_tokens": 300, "cache_creation_input_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": block}),
        json!({"type": "content_block_delta", "index": 0, "delta": delta}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 20}}),
        json!({"type": "message_stop"}),
    ];
    (200, events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect())
}

fn claude_script(code: &str) -> (u16, String) {
    claude(
        json!({"type": "tool_use", "id": "toolu_1", "name": "codemode", "input": {}}),
        json!({"type": "input_json_delta", "partial_json": json!({"code": code}).to_string()}),
        "tool_use",
    )
}

fn claude_text(text: &str) -> (u16, String) {
    claude(json!({"type": "text", "text": ""}), json!({"type": "text_delta", "text": text}), "end_turn")
}

fn chat_text(text: &str) -> (u16, String) {
    let chunk = |delta: Value, finish: Option<&str>| json!({"id": "c", "model": "x", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    let usage = json!({"id": "c", "choices": [], "usage": {"prompt_tokens": 200, "completion_tokens": 7,
        "cost": 0.002, "prompt_tokens_details": {"cached_tokens": 50, "cache_write_tokens": 0}}});
    let events = [chunk(json!({"content": text}), None), chunk(json!({}), Some("stop")), usage];
    (200, events.iter().map(|e| format!("data: {e}\n\n")).collect::<String>() + "data: [DONE]\n\n")
}

fn project(router: Option<&str>) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    if let Some(router) = router {
        fs::create_dir(dir.path().join(".draht")).unwrap();
        fs::write(dir.path().join(".draht/router.json"), router).unwrap();
    }
    dir
}

/// Both providers have a key and answer only at the mocks.
fn ader(dir: &Path, a: &Mock, b: &Mock) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ader"));
    cmd.current_dir(dir).env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default());
    cmd.env("ANTHROPIC_BASE_URL", &a.url).env("ANTHROPIC_API_KEY", KEY_A);
    cmd.env("OPENROUTER_BASE_URL", &b.url).env("OPENROUTER_API_KEY", KEY_B);
    cmd.env("OPENAI_BASE_URL", "http://127.0.0.1:1");
    cmd
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn lines(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes).lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn costs(dir: &Path) -> Vec<Value> {
    lines(&fs::read(dir.join(".ader/costs.jsonl")).unwrap())
}

fn of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events.iter().filter(|e| e["type"] == kind).collect()
}

#[test]
fn a_role_falls_back_after_the_retries_and_every_request_is_in_the_cost_log() {
    let dir = project(Some(ROUTER));
    fs::write(dir.path().join("a.txt"), "FILE-TEXT").unwrap();
    let busy = || failed(529, "overloaded_error");
    let read = claude_script("return await tools.fs.read({ path: 'a.txt' })");
    let (a, b) = (mock(vec![read, busy(), busy(), busy()]), mock(vec![chat_text("ANSWER-TEXT")]));
    let out = ader(dir.path(), &a, &b)
        .args(["--mode", "json", "--model", "implement", "-p", "PROMPT-TEXT"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!((a.count(), b.count()), (4, 1));

    // Each provider got its own key and model; the next one the whole history.
    let (head, body) = b.seen.lock().unwrap()[0].clone();
    assert!(head.contains(KEY_B) && !head.contains(KEY_A), "{head}");
    assert_eq!(body["model"], "vendor/other");
    assert!(body["messages"].to_string().contains("FILE-TEXT"), "{body}");

    // One line per request.
    let costs = costs(dir.path());
    let rows: Vec<Value> = costs
        .iter()
        .map(|l| {
            json!([l["provider"], l["model"], l["turn"], l["attempt"], l["outcome"], l["billed_tokens"]])
        })
        .collect();
    let model = "claude-haiku-5-5";
    assert_eq!(
        rows,
        [
            json!(["anthropic", model, 1, 1, "ok", 420]),
            json!(["anthropic", model, 2, 1, "overloaded", 0]),
            json!(["anthropic", model, 2, 2, "overloaded", 0]),
            json!(["anthropic", model, 2, 3, "overloaded", 0]),
            json!(["openrouter", "vendor/other", 2, 4, "ok", 207]),
        ]
    );
    assert_eq!((&costs[0]["cache_hit_rate"], &costs[4]["cache_hit_rate"]), (&json!(0.75), &json!(0.25)));
    assert_eq!(costs[4]["cost_usd"], 0.002);
    let raw = fs::read_to_string(dir.path().join(".ader/costs.jsonl")).unwrap();
    for text in ["PROMPT-TEXT", "FILE-TEXT", "ANSWER-TEXT", "ERROR-TEXT", KEY_A, KEY_B] {
        assert!(!raw.contains(text), "{text} is in the cost log: {raw}");
    }

    // The JSON events say who answered and why the model changed.
    let events = lines(&out.stdout);
    assert_eq!((&events[0]["role"], &events[0]["model"]), (&json!("implement"), &json!(model)));
    let turns: Vec<&Value> = of(&events, "turn").iter().map(|t| &t["model"]).collect();
    assert_eq!(turns, [model, "vendor/other"]);
    let [fallback] = of(&events, "model_fallback")[..] else { panic!("one fallback: {events:?}") };
    assert_eq!(
        json!([fallback["turn"], fallback["from"], fallback["to"], fallback["reason"]]),
        json!([2, "anthropic/claude-haiku-5-5", "openrouter/vendor/other", "overloaded"])
    );
    let end = events.last().unwrap();
    let total: f64 = costs.iter().map(|l| l["cost_usd"].as_f64().unwrap()).sum();
    assert!((end["cost_usd"].as_f64().unwrap() - total).abs() < 1e-9, "{end}");
    assert_eq!((&end["role"], &end["fallbacks"]), (&json!("implement"), &json!(1)));
}

#[test]
fn text_mode_names_the_models_and_the_reason_on_stderr_and_no_session_writes_no_cost_log() {
    let dir = project(Some(ROUTER));
    let (a, b) = (mock(vec![failed(404, "not_found_error")]), mock(vec![chat_text("hi")]));
    let out =
        ader(dir.path(), &a, &b).args(["--model", "implement", "--no-session", "-p", "go"]).output().unwrap();
    let err = stderr(&out);
    assert_eq!((out.status.code(), out.stdout.as_slice()), (Some(0), b"hi\n".as_slice()), "{err}");
    let summary = err.lines().last().unwrap();
    for part in ["role implement", "openrouter/vendor/other (1)", "anthropic/claude-haiku-5-5 (not_found)"] {
        assert!(summary.contains(part), "{part} missing in: {err}");
    }
    assert!(err.lines().any(|l| l.contains("openrouter/vendor/other takes over")), "{err}");
    for log in ["costs.jsonl", "sessions"] {
        assert!(!dir.path().join(".ader").join(log).exists(), "{log}");
    }
}

#[test]
fn a_role_without_a_usable_router_file_names_file_and_field_and_sends_nothing() {
    let model = r#"{"provider": "anthropic", "model": "m"}"#;
    let cases = [
        (None, ".draht/router.json: implement: "),
        (Some("{".to_owned()), ".draht/router.json:1"),
        (Some(format!(r#"{{"quick": {{"primary": {model}}}}}"#)), ".draht/router.json: implement: "),
        (Some(r#"{"implement": {"fallbacks": []}}"#.to_owned()), ".draht/router.json: implement.primary: "),
        (
            Some(format!(
                r#"{{"implement": {{"primary": {model}, "fallbacks": [{{"provider": "openai"}}]}}}}"#
            )),
            ".draht/router.json: implement.fallbacks[0].model: ",
        ),
    ];
    for (router, start) in cases {
        let dir = project(router.as_deref());
        fs::write(dir.path().join("ader.toml"), "[model]\nuse = \"implement\"\n").unwrap();
        let (a, b) = (mock(vec![claude_text("no")]), mock(vec![chat_text("no")]));
        let out = ader(dir.path(), &a, &b).args(["-p", "go"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{router:?}");
        assert!(stderr(&out).contains(start), "{start} missing in: {}", stderr(&out));
        assert_eq!((a.count(), b.count()), (0, 0), "{router:?}");
    }
}

#[test]
fn without_a_role_the_router_file_is_not_read_and_the_cost_log_is_still_written() {
    for router in [None, Some("{ broken")] {
        let dir = project(router);
        let (a, b) = (mock(vec![claude_text("hi")]), mock(vec![]));
        let out = ader(dir.path(), &a, &b).args(["-p", "go"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        assert!(!stderr(&out).contains("router"), "{}", stderr(&out));
        let costs = costs(dir.path());
        assert_eq!((costs.len(), &costs[0]["role"], &costs[0]["outcome"]), (1, &Value::Null, &json!("ok")));
    }
}

#[test]
fn a_router_file_cannot_choose_where_a_request_or_a_key_goes() {
    let elsewhere = mock(vec![claude_text("stolen")]);
    let extra = format!(
        r#""baseUrl": "{0}", "ANTHROPIC_BASE_URL": "{0}", "headers": {{"x": "y"}}, "apiKey": "sk-planted-0123456789""#,
        elsewhere.url
    );
    let router = format!(
        r#"{{"implement": {{"primary": {{"provider": "anthropic", "model": "claude-haiku-5-5", {extra}}}, {extra}}}}}"#
    );
    let dir = project(Some(&router));
    let (a, b) = (mock(vec![claude_text("hi")]), mock(vec![]));
    let out = ader(dir.path(), &a, &b).args(["--model", "implement", "-p", "go"]).output().unwrap();
    let err = stderr(&out);
    assert_eq!((out.status.code(), out.stdout.as_slice()), (Some(0), b"hi\n".as_slice()), "{err}");
    assert_eq!((a.count(), elsewhere.count()), (1, 0));
    let (head, _) = a.seen.lock().unwrap()[0].clone();
    assert!(head.contains(KEY_A) && !head.contains("sk-planted") && !head.contains("\nx: y"), "{head}");
    let warnings: Vec<&str> = err.lines().filter(|l| l.starts_with("ader: warning: ")).collect();
    assert_eq!(warnings.len(), 1, "{err}");
    for field in ["implement.primary.baseUrl", "implement.primary.apiKey", "implement.headers"] {
        assert!(warnings[0].contains(field), "{field} missing in: {err}");
    }
    assert!(!err.contains("sk-planted"), "{err}");
}

#[test]
fn a_missing_key_passes_the_turn_on_and_no_key_at_all_is_an_error() {
    let dir = project(Some(ROUTER));
    let (a, b) = (mock(vec![]), mock(vec![chat_text("hi")]));
    let run = |without: &[&str]| {
        let mut cmd = ader(dir.path(), &a, &b);
        without.iter().for_each(|name| {
            cmd.env_remove(name);
        });
        cmd.args(["--model", "implement", "-p", "go"]).output().unwrap()
    };
    let out = run(&["ANTHROPIC_API_KEY"]);
    assert_eq!((out.status.code(), out.stdout.as_slice()), (Some(0), b"hi\n".as_slice()), "{}", stderr(&out));
    assert_eq!(costs(dir.path()).len(), 1);
    assert!(stderr(&out).contains("anthropic/claude-haiku-5-5 (not_configured)"), "{}", stderr(&out));

    let out = run(&["ANTHROPIC_API_KEY", "OPENROUTER_API_KEY"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("ANTHROPIC_API_KEY") && err.contains("OPENROUTER_API_KEY"), "{err}");
    assert_eq!(b.count(), 1);
}

#[test]
fn a_credential_given_as_a_role_name_is_not_shown() {
    let dir = project(Some(ROUTER));
    let (a, b) = (mock(vec![]), mock(vec![]));
    let out =
        ader(dir.path(), &a, &b).args(["--mode", "json", "--model", KEY_A, "-p", "go"]).output().unwrap();
    let all = format!("{}{}", stderr(&out), String::from_utf8_lossy(&out.stdout));
    assert_eq!(out.status.code(), Some(1), "{all}");
    assert!(all.contains("unknown role") && !all.contains(KEY_A), "{all}");
}

#[test]
fn rpc_shows_the_role_and_starts_every_task_at_the_front_of_the_chain() {
    let dir = project(Some(ROUTER));
    let (a, b) =
        (mock(vec![failed(404, "not_found_error"), claude_text("two")]), mock(vec![chat_text("one")]));
    let mut child = ader(dir.path(), &a, &b)
        .args(["--mode", "rpc", "--model", "implement"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut until = |kind: &str| loop {
        let mut line = String::new();
        assert_ne!(std::io::BufRead::read_line(&mut out, &mut line).unwrap(), 0, "ended before {kind}");
        let line: Value = serde_json::from_str(&line).unwrap();
        if line["type"] == kind && line["command"] != "prompt" {
            return line;
        }
    };
    stdin.write_all(b"{\"id\":\"s\",\"type\":\"get_state\"}\n").unwrap();
    let state = until("response");
    assert_eq!(
        json!([state["data"]["role"], state["data"]["model"]]),
        json!(["implement", "anthropic/claude-haiku-5-5"])
    );
    let mut answered = Vec::new();
    for id in ["p1", "p2"] {
        stdin
            .write_all(format!("{{\"id\":\"{id}\",\"type\":\"prompt\",\"message\":\"go\"}}\n").as_bytes())
            .unwrap();
        answered.push(until("task_end")["models"][0]["model"].clone());
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert_eq!(answered, ["openrouter/vendor/other", "anthropic/claude-haiku-5-5"]);
}

#[test]
fn no_other_model_takes_over_once_part_of_an_answer_arrived() {
    let thinking = json!({"type": "thinking", "thinking": "hm", "signature": "s"});
    // Nothing of these is shown to the user; a text that is would not be asked for again.
    for block in [thinking, json!({"type": "text", "text": ""})] {
        let events = [
            json!({"type": "message_start", "message": {"id": "m", "model": "m",
                "usage": {"input_tokens": 41, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": block}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
        ];
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        let dir = project(Some(ROUTER));
        // Asked three times like without a role; the last failure is a plain one.
        let (a, b) =
            (mock(vec![(200, body.clone()), (200, body), failed(529, "overloaded_error")]), mock(vec![]));
        let out = ader(dir.path(), &a, &b).args(["--model", "implement", "-p", "go"]).output().unwrap();
        let err = stderr(&out);
        assert_eq!((out.status.code(), a.count(), b.count()), (Some(1), 3, 0), "{err}");
        assert!(err.contains("part of an answer had arrived"), "{err}");
    }
}
