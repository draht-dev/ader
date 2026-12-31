//! The OpenAI-compatible provider against a canned HTTP server on localhost. No network.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ader_llm::{
    CacheTtl, LlmError, Message, OpenAi, OpenAiFlavor, Provider, Request, Response, StopReason, StreamEvent,
    SystemBlock, Tool, Usage, UsageKnown,
};
use serde_json::{json, Value};

const KEY: &str = "sk-SECRET-openai-key-123";

struct Recorded {
    headers: HashMap<String, String>,
    body: Value,
    raw: Vec<u8>,
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    chunks: Vec<Vec<u8>>,
    stall: Duration,
}

impl Reply {
    fn sse(chunks: Vec<Vec<u8>>) -> Self {
        Reply {
            status: 200,
            headers: vec![("content-type", "text/event-stream".into())],
            chunks,
            stall: Duration::ZERO,
        }
    }
    fn error(status: u16, body: Value) -> Self {
        Reply {
            status,
            headers: vec![("content-type", "application/json".into())],
            chunks: vec![body.to_string().into_bytes()],
            stall: Duration::ZERO,
        }
    }
    fn with_header(mut self, k: &'static str, v: &str) -> Self {
        self.headers.push((k, v.into()));
        self
    }
}

struct Mock {
    url: String,
    seen: Arc<Mutex<Vec<Recorded>>>,
    /// Ends the server thread when the mock is dropped: a test that starts hundreds of mocks must not leave a thread
    /// blocked in `accept` behind each of them.
    stop: Arc<AtomicBool>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The next connection, or `None` once the mock was dropped (or the listener failed).
fn accept_until(listener: &TcpListener, stop: &AtomicBool) -> Option<TcpStream> {
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        match listener.accept() {
            Ok((conn, _)) => {
                conn.set_nonblocking(false).ok()?;
                return Some(conn);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
            Err(_) => return None,
        }
    }
}

impl Mock {
    fn start(replies: Vec<Reply>) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            for reply in replies {
                let Some(mut conn) = accept_until(&listener, &stop2) else { return };
                if let Some(rec) = read_request(&mut conn) {
                    seen2.lock().unwrap().push(rec);
                }
                let _ = write_reply(&mut conn, &reply);
            }
            // Surplus attempts are recorded and dropped without a reply.
            while let Some(mut conn) = accept_until(&listener, &stop2) {
                if let Some(rec) = read_request(&mut conn) {
                    seen2.lock().unwrap().push(rec);
                }
            }
        });
        Mock { url, seen, stop }
    }

    fn client(&self) -> OpenAi {
        OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, self.url.clone(), Some(KEY.into()))
            .with_retry_backoff(Duration::from_millis(5))
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn nth(&self, n: usize) -> (HashMap<String, String>, Value, Vec<u8>) {
        let seen = self.seen.lock().unwrap();
        (seen[n].headers.clone(), seen[n].body.clone(), seen[n].raw.clone())
    }
}

fn read_request(conn: &mut TcpStream) -> Option<Recorded> {
    let mut data = Vec::new();
    let mut byte = [0u8; 1];
    while !data.ends_with(b"\r\n\r\n") {
        if conn.read(&mut byte).ok()? == 0 {
            break;
        }
        data.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&data).into_owned();
    let headers: HashMap<String, String> = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_owned()))
        .collect();
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; len];
    conn.read_exact(&mut body).ok()?;
    Some(Recorded { headers, body: serde_json::from_slice(&body).ok()?, raw: body })
}

fn write_reply(conn: &mut TcpStream, r: &Reply) -> std::io::Result<()> {
    conn.set_nodelay(true)?;
    let mut head = format!("HTTP/1.1 {} X\r\nconnection: close\r\n", r.status);
    for (k, v) in &r.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    conn.write_all(head.as_bytes())?;
    for c in &r.chunks {
        conn.write_all(c)?;
        conn.flush()?;
        thread::sleep(Duration::from_millis(2));
    }
    thread::sleep(r.stall);
    Ok(())
}

fn data(events: &[Value]) -> Vec<u8> {
    events.iter().map(|e| format!("data: {e}\n\n")).collect::<String>().into_bytes()
}

fn done() -> Vec<u8> {
    b"data: [DONE]\n\n".to_vec()
}

fn chunk(delta: Value, finish: Option<&str>) -> Value {
    json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "gpt-4o-mini-2024-07-18",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

fn usage_chunk(usage: Value) -> Value {
    json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "gpt-4o-mini-2024-07-18",
        "choices": [], "usage": usage})
}

fn text_stream(parts: &[&str]) -> Vec<Value> {
    let mut ev = vec![chunk(json!({"role": "assistant", "content": ""}), None)];
    for p in parts {
        ev.push(chunk(json!({"content": p}), None));
    }
    ev.push(chunk(json!({}), Some("stop")));
    ev.push(usage_chunk(json!({
        "prompt_tokens": 2006, "completion_tokens": 7, "total_tokens": 2013,
        "prompt_tokens_details": {"cached_tokens": 1920}})));
    ev
}

fn call_fragment(index: u64, id: Option<&str>, name: Option<&str>, args: &str) -> Value {
    let mut call = json!({"index": index, "function": {"arguments": args}});
    if let Some(id) = id {
        call["id"] = json!(id);
        call["type"] = json!("function");
    }
    if let Some(name) = name {
        call["function"]["name"] = json!(name);
    }
    json!({"tool_calls": [call]})
}

fn request() -> Request {
    Request {
        model: "gpt-4o-mini".into(),
        system: vec![],
        tool: Tool {
            name: "codemode".into(),
            description: "Run code".into(),
            input_schema: json!({"type": "object", "properties": {"code": {"type": "string"}}}),
        },
        messages: vec![Message::User { text: "hi".into(), cache: false }],
        max_tokens: 1024,
        effort: None,
        cache_ttl: CacheTtl::default(),
        token_allowance: None,
    }
}

fn run(client: &OpenAi, req: &Request) -> (Result<Response, LlmError>, Vec<String>) {
    let cancel = AtomicBool::new(false);
    let mut events = Vec::new();
    let r = client.send(req, &cancel, &mut |e| {
        events.push(match e {
            StreamEvent::TextDelta(t) => format!("text:{t}"),
            StreamEvent::ToolUseStart { name } => format!("start:{name}"),
            StreamEvent::ToolInputDelta(d) => format!("input:{d}"),
        })
    });
    (r, events)
}

#[test]
fn streams_text_and_reads_the_terminal_usage_chunk() {
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["Hel", "lo"])), done()])]);
    let (r, events) = run(&mock.client(), &request());
    let r = r.unwrap();
    assert_eq!(r.text, "Hello");
    assert_eq!(r.stop_reason, StopReason::EndTurn);
    assert_eq!(r.id, "chatcmpl-1");
    assert_eq!(r.blocks, vec![json!({"type": "text", "text": "Hello"})]);
    assert_eq!(events, ["text:Hel", "text:lo"]);
    // prompt_tokens includes the cached part: no double counting.
    assert_eq!(r.usage, Usage { input: 86, output: 7, cache_read: 1920, cache_write: 0 });
    assert_eq!(r.known, UsageKnown { input: true, output: true, cache_read: true, cache_write: false });
    assert_eq!(r.reported_cost_usd, None);
}

#[test]
fn credentials_and_headers_on_the_wire() {
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
    run(&mock.client(), &request()).0.unwrap();
    let (headers, body, _) = mock.nth(0);
    assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    assert_eq!(headers["accept"], "text/event-stream");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(body["model"], "gpt-4o-mini");
}

#[test]
fn no_key_sends_no_authorization_header() {
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
    let client = OpenAi::new_without_proxy(OpenAiFlavor::Compatible, mock.url.clone(), None);
    run(&client, &request()).0.unwrap();
    assert!(!mock.nth(0).0.contains_key("authorization"));
}

#[test]
fn the_key_is_never_printed() {
    let client = OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, "http://x/v1".into(), Some(KEY.into()));
    assert!(!format!("{client:?}").contains("SECRET"));
}

#[test]
fn request_body_has_exactly_one_function_tool_named_codemode() {
    let mut req = request();
    req.system = vec![
        SystemBlock { text: "stable".into(), cache: true },
        SystemBlock { text: "volatile".into(), cache: true },
    ];
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
    run(&mock.client(), &req).0.unwrap();
    let (_, body, _) = mock.nth(0);
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(
        tools[0],
        json!({"type": "function", "function": {
            "name": "codemode", "description": "Run code",
            "parameters": {"type": "object", "properties": {"code": {"type": "string"}}}}})
    );
    // One system message first; no cache breakpoints of any kind.
    assert_eq!(body["messages"][0], json!({"role": "system", "content": "stable\n\nvolatile"}));
    assert_eq!(body["messages"][1], json!({"role": "user", "content": "hi"}));
    assert!(!body.to_string().contains("cache_control"));
    assert_eq!(body["max_completion_tokens"], 1024);
    assert!(body.get("tool_choice").is_none());
}

#[test]
fn tool_call_fragments_split_across_chunks_are_assembled() {
    let args = json!({"code": "return 'a\\nb'"}).to_string();
    let (a, b) = args.split_at(7);
    let (b, c) = b.split_at(9);
    let ev = vec![
        chunk(json!({"role": "assistant", "content": null}), None),
        chunk(call_fragment(0, Some("call_abc"), Some("codemode"), ""), None),
        chunk(call_fragment(0, None, None, a), None),
        chunk(call_fragment(0, None, None, b), None),
        chunk(call_fragment(0, None, None, c), None),
        chunk(json!({}), Some("tool_calls")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    // The bytes are cut inside events and inside the JSON of a fragment, too.
    let bytes: Vec<u8> = data(&ev).into_iter().chain(done()).collect();
    let chunks = bytes.chunks(13).map(<[u8]>::to_vec).collect();
    let mock = Mock::start(vec![Reply::sse(chunks)]);
    let (r, events) = run(&mock.client(), &request());
    let r = r.unwrap();
    assert_eq!(r.stop_reason, StopReason::ToolUse);
    assert_eq!(r.tool_uses.len(), 1);
    let t = &r.tool_uses[0];
    assert_eq!((t.id.as_str(), t.name.as_str()), ("call_abc", "codemode"));
    assert_eq!(t.input, json!({"code": "return 'a\\nb'"}));
    assert_eq!(t.invalid, None);
    assert_eq!(
        r.blocks,
        vec![
            json!({"type": "tool_use", "id": "call_abc", "name": "codemode", "input": {"code": "return 'a\\nb'"}})
        ]
    );
    assert_eq!(events[0], "start:codemode");
    let streamed: String = events[1..].iter().map(|e| e.strip_prefix("input:").unwrap()).collect();
    assert_eq!(streamed, args);
}

#[test]
fn multiple_tool_calls_keep_ids_and_order() {
    let ev = vec![
        chunk(json!({"content": "two scripts"}), None),
        chunk(call_fragment(0, Some("call_a"), Some("codemode"), "{\"code\":"), None),
        chunk(call_fragment(1, Some("call_b"), Some("codemode"), "{\"code\":"), None),
        // Fragments of the two calls interleave; the index tells them apart.
        chunk(call_fragment(1, None, None, "\"return 2\"}"), None),
        chunk(call_fragment(0, None, None, "\"return 1\"}"), None),
        chunk(json!({}), Some("tool_calls")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev), done()])]);
    let r = run(&mock.client(), &request()).0.unwrap();
    let got: Vec<_> =
        r.tool_uses.iter().map(|t| (t.id.as_str(), t.input["code"].as_str().unwrap())).collect();
    assert_eq!(got, [("call_a", "return 1"), ("call_b", "return 2")]);
    assert_eq!(r.text, "two scripts");
    assert_eq!(r.blocks.len(), 3);
}

#[test]
fn malformed_arguments_become_an_invalid_tool_use() {
    let ev = vec![
        chunk(call_fragment(0, Some("call_1"), Some("codemode"), "{\"code\": \"return 1"), None),
        chunk(json!({}), Some("tool_calls")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev), done()])]);
    let r = run(&mock.client(), &request()).0.unwrap();
    let t = &r.tool_uses[0];
    assert_eq!(t.input, json!({}));
    let why = t.invalid.as_deref().unwrap();
    assert!(why.contains("not valid JSON") && why.contains("raw input: {\"code\": \"return 1"), "{why}");
    // The replayable block carries a valid placeholder.
    assert_eq!(r.blocks[0]["input"], json!({}));

    let ev = vec![
        chunk(call_fragment(0, Some("call_1"), Some("codemode"), "[1]"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev), done()])]);
    let r = run(&mock.client(), &request()).0.unwrap();
    assert!(r.tool_uses[0].invalid.as_deref().unwrap().contains("not a JSON object"));
}

#[test]
fn empty_arguments_are_an_empty_object() {
    let ev = vec![
        chunk(call_fragment(0, Some("call_1"), Some("codemode"), ""), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev), done()])]);
    let r = run(&mock.client(), &request()).0.unwrap();
    // Empty text is no JSON object: it fails the strict parse like any other arguments that are not one.
    assert_eq!(r.tool_uses[0].input, json!({}));
    assert!(r.tool_uses[0].invalid.as_deref().unwrap().contains("not valid JSON"));
}

#[test]
fn missing_usage_is_unknown() {
    let ev = vec![chunk(json!({"content": "x"}), None), chunk(json!({}), Some("stop"))];
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev), done()])]);
    let r = run(&mock.client(), &request()).0.unwrap();
    assert_eq!(r.known, UsageKnown::NONE);
    assert_eq!(r.usage, Usage::default());
    assert_eq!(r.reported_cost_usd, None);
}

#[test]
fn openrouter_usage_with_cache_write_and_cost() {
    let mut ev = text_stream(&["x"]);
    *ev.last_mut().unwrap() = usage_chunk(json!({
        "prompt_tokens": 1500, "completion_tokens": 40, "cost": 0.000215,
        "prompt_tokens_details": {"cached_tokens": 1000, "cache_write_tokens": 400}}));
    // OpenRouter also sends comment lines while it routes.
    let mut body = b": OPENROUTER PROCESSING\n\n".to_vec();
    body.extend(data(&ev));
    body.extend(done());
    let mock = Mock::start(vec![Reply::sse(vec![body])]);
    let client = OpenAi::new_without_proxy(OpenAiFlavor::OpenRouter, mock.url.clone(), Some(KEY.into()));
    let r = run(&client, &request()).0.unwrap();
    assert_eq!(r.usage, Usage { input: 100, output: 40, cache_read: 1000, cache_write: 400 });
    assert_eq!(r.known, UsageKnown::ALL);
    assert_eq!(r.reported_cost_usd, Some(0.000215));
}

#[test]
fn finish_reasons_map_to_stop_reasons() {
    for (finish, want) in [
        ("stop", StopReason::EndTurn),
        ("length", StopReason::MaxTokens),
        ("content_filter", StopReason::Refusal),
        ("weird", StopReason::Other("<unrecognized>".into())),
    ] {
        let ev = vec![chunk(json!({"content": "x"}), None), chunk(json!({}), Some(finish))];
        let mock = Mock::start(vec![Reply::sse(vec![data(&ev), done()])]);
        assert_eq!(run(&mock.client(), &request()).0.unwrap().stop_reason, want, "{finish}");
    }
}

#[test]
fn a_cut_off_tool_call_is_an_error_and_a_refusal_drops_it() {
    let ev = vec![
        chunk(call_fragment(0, Some("call_1"), Some("codemode"), "{\"code\":\"x\"}"), None),
        chunk(json!({}), Some("length")),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev), done()])]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::ToolInput(_)), "{e:?}");

    let ev = vec![
        chunk(call_fragment(0, Some("call_1"), Some("codemode"), "{\"code\":"), None),
        chunk(json!({}), Some("content_filter")),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev), done()])]);
    let r = run(&mock.client(), &request()).0.unwrap();
    assert_eq!(r.stop_reason, StopReason::Refusal);
    assert!(r.tool_uses.is_empty() && r.blocks.is_empty());
}

#[test]
fn a_stream_without_done_is_fine_after_finish_reason() {
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["ok"]))])]);
    assert_eq!(run(&mock.client(), &request()).0.unwrap().text, "ok");
}

#[test]
fn disconnect_mid_stream_is_a_stream_error() {
    let ev = vec![chunk(json!({"content": "par"}), None)];
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev)])]);
    let (r, events) = run(&mock.client(), &request());
    let e = r.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("before finish_reason")), "{e:?}");
    assert_eq!(events, ["text:par"]);
    // Output was delivered, so there is no retry.
    assert_eq!(mock.requests(), 1);
}

#[test]
fn a_connection_cut_inside_an_event_is_a_stream_error() {
    let mut bytes = data(&text_stream(&["abc"]));
    // Cut in the middle of the second event.
    bytes.truncate(bytes.iter().position(|&b| b == b'\n').unwrap() + 40);
    let mock = Mock::start(vec![Reply::sse(vec![bytes])]);
    assert!(matches!(run(&mock.client(), &request()).0.unwrap_err().kind(), LlmError::Stream(_)));
}

#[test]
fn invalid_json_in_an_event_is_a_stream_error() {
    let mock = Mock::start(vec![Reply::sse(vec![b"data: {not json\n\n".to_vec()])]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("malformed stream chunk")), "{e:?}");
}

#[test]
fn done_without_finish_reason_is_a_stream_error() {
    let ev = vec![chunk(json!({"content": "x"}), None)];
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev), done()])]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("without finish_reason")), "{e:?}");
}

#[test]
fn an_error_after_usage_carries_the_usage() {
    let mut ev = text_stream(&["x"]);
    ev.push(json!({"error": {"message": "upstream died", "code": "server_error"}}));
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev)])]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("upstream died")), "{e:?}");
    assert_eq!(e.usage(), Some(&Usage { input: 86, output: 7, cache_read: 1920, cache_write: 0 }));
}

#[test]
fn http_errors_are_typed() {
    let cases = [
        (
            401,
            json!({"error": {"message": "bad key", "type": "invalid_request_error", "code": "invalid_api_key"}}),
        ),
        (403, json!({"error": {"message": "no", "code": 403}})),
        (400, json!({"error": {"message": "bad", "type": "invalid_request_error"}})),
        (422, json!({"error": {"message": "bad"}})),
        (404, json!({"error": {"message": "no such model", "code": "model_not_found"}})),
        (
            429,
            json!({"error": {"message": "quota", "type": "insufficient_quota", "code": "insufficient_quota"}}),
        ),
        (402, json!({"error": {"message": "credits", "code": 402}})),
    ];
    let got: Vec<LlmError> = cases
        .into_iter()
        .map(|(status, body)| {
            let mock = Mock::start(vec![Reply::error(status, body)]);
            let e = run(&mock.client(), &request()).0.unwrap_err();
            assert_eq!(mock.requests(), 1, "status {status} must not be retried");
            e
        })
        .collect();
    assert!(matches!(&got[0], LlmError::Auth(m) if m.starts_with("bad key")));
    assert!(matches!(&got[1], LlmError::Auth(m) if m.starts_with("no")));
    assert_eq!(got[2], LlmError::InvalidRequest("bad".into()));
    assert_eq!(got[3], LlmError::InvalidRequest("bad".into()));
    let said = "no such model; check `--model`, or `use` under [model] in ader.toml";
    assert!(matches!(&got[4], LlmError::Api { status: 404, message, .. } if message == said));
    assert_eq!(got[5], LlmError::SpendLimitReached("quota".into()));
    assert_eq!(got[6], LlmError::SpendLimitReached("credits".into()));
    assert!(!format!("{:?}", got[0]).contains(KEY));
}

#[test]
fn a_non_json_error_body_is_quoted() {
    let replies = (0..3)
        .map(|_| {
            body_reply(502, "text/html", b"<html>bad gateway</html>".to_vec()).with_header("retry-after", "0")
        })
        .collect();
    let mock = Mock::start(replies);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert!(
        matches!(e.kind(), LlmError::Api { status: 502, message, .. } if message.contains("bad gateway")),
        "{e:?}"
    );
    // A gateway's page carries no usage report: a known zero, quoted, and retried as before.
    assert_eq!((mock.requests(), e.billing()), (3, None));
}

fn body_reply(status: u16, content_type: &str, body: Vec<u8>) -> Reply {
    Reply {
        status,
        headers: vec![("content-type", content_type.into())],
        chunks: vec![body],
        stall: Duration::ZERO,
    }
}

#[test]
fn json_is_read_strictly_by_its_type_or_its_first_byte_and_text_is_text() {
    let json = b"{\"error\":{\"message\":\"busy\"},\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":1}}"
        .to_vec();
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(&json);
    let cases: Vec<(&str, &str, Vec<u8>, bool)> = vec![
        ("BOM and JSON, a JSON type", "application/json", bom.clone(), true),
        ("BOM and JSON, a +json type", "application/problem+json; charset=utf-8", bom.clone(), true),
        ("BOM and JSON, no type", "text/plain", bom.clone(), true),
        ("text with a JSON type", "application/json", b"upstream connect error".to_vec(), true),
        ("an array with no type", "text/plain", b"[1]".to_vec(), true),
        ("a member twice", "application/json", b"{\"a\":1,\"a\":2}".to_vec(), true),
        ("the same JSON without a BOM keeps its usage", "application/json", json.clone(), false),
        ("HTML", "text/html", b"<html>503</html>".to_vec(), false),
        ("text", "text/plain", b"upstream connect error".to_vec(), false),
    ];
    for (what, ty, body, unknown) in cases {
        let mock = Mock::start(
            (0..3).map(|_| body_reply(503, ty, body.clone()).with_header("retry-after", "0")).collect(),
        );
        let e = run(&mock.client(), &request()).0.unwrap_err();
        if unknown {
            assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{what}: {e:?}");
            assert_eq!(mock.requests(), 1, "{what}");
        } else if what.contains("keeps its usage") {
            assert_eq!(e.billing().expect("billed").budget_tokens(), Some(10), "{what}: {e:?}");
        } else {
            assert_eq!((mock.requests(), e.billing()), (3, None), "{what}: {e:?}");
        }
    }
}

#[test]
fn rate_limit_is_retried_honouring_retry_after() {
    let mock = Mock::start(vec![
        Reply::error(
            429,
            json!({"error": {"message": "slow down", "type": "requests", "code": "rate_limit_exceeded"}}),
        )
        .with_header("retry-after", "1"),
        Reply::sse(vec![data(&text_stream(&["done"])), done()]),
    ]);
    let started = std::time::Instant::now();
    let r = run(&mock.client(), &request()).0.unwrap();
    assert_eq!(r.text, "done");
    assert_eq!(mock.requests(), 2);
    // The 5 ms test backoff would be far shorter; the header must have been honoured.
    assert!(started.elapsed() >= Duration::from_secs(1));
    // Both attempts carried the same body.
    assert_eq!(mock.nth(0).2, mock.nth(1).2);
}

#[test]
fn rate_limit_gives_up_after_two_retries() {
    let replies = (0..3)
        .map(|_| Reply::error(429, json!({"error": {"message": "no"}})).with_header("retry-after", "0"))
        .collect();
    let mock = Mock::start(replies);
    let r = run(&mock.client(), &request()).0;
    let message = "no (3 attempts)".to_owned();
    assert_eq!(r, Err(LlmError::RateLimited { retry_after: Some(Duration::ZERO), message }));
    assert_eq!(mock.requests(), 3);
}

#[test]
fn server_errors_and_overload_are_retried() {
    for status in [500, 502, 503] {
        let mock = Mock::start(vec![
            Reply::error(status, json!({"error": {"message": "oops"}})).with_header("retry-after", "0"),
            Reply::sse(vec![data(&text_stream(&["ok"])), done()]),
        ]);
        assert_eq!(run(&mock.client(), &request()).0.unwrap().text, "ok", "status {status}");
        assert_eq!(mock.requests(), 2);
    }
    let replies = (0..3).map(|_| Reply::error(503, json!({"error": {"message": "busy"}}))).collect();
    let mock = Mock::start(replies);
    assert_eq!(run(&mock.client(), &request()).0, Err(LlmError::Overloaded { status: 503 }));
    assert_eq!(mock.requests(), 3);
}

#[test]
fn huge_retry_after_does_not_panic_and_is_clamped() {
    let mock = Mock::start(vec![
        Reply::error(429, json!({"error": {"message": "x"}})).with_header("retry-after", "1e300")
    ]);
    // Cancelled while it waits, long before the clamped 60 s are over.
    let cancel = AtomicBool::new(false);
    let r = thread::scope(|s| {
        s.spawn(|| {
            thread::sleep(Duration::from_millis(200));
            cancel.store(true, Ordering::Relaxed);
        });
        mock.client().send(&request(), &cancel, &mut |_| {})
    });
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
    assert_eq!(mock.requests(), 1);
}

#[test]
fn an_error_event_before_any_output_is_classified_and_retried() {
    let mock = Mock::start(vec![
        Reply::sse(vec![data(&[json!({"error": {"message": "busy", "code": 503}})])]),
        Reply::sse(vec![data(&text_stream(&["ok"])), done()]),
    ]);
    assert_eq!(run(&mock.client(), &request()).0.unwrap().text, "ok");
    assert_eq!(mock.requests(), 2);
}

fn cancel_after_300ms(client: &OpenAi) -> (Result<Response, LlmError>, Duration) {
    let cancel = AtomicBool::new(false);
    let set_at = Mutex::new(None);
    let r = thread::scope(|s| {
        s.spawn(|| {
            thread::sleep(Duration::from_millis(300));
            *set_at.lock().unwrap() = Some(std::time::Instant::now());
            cancel.store(true, Ordering::Relaxed);
        });
        client.send(&request(), &cancel, &mut |_| {})
    });
    let latency = set_at.lock().unwrap().unwrap().elapsed();
    (r, latency)
}

#[test]
fn cancel_is_seen_while_the_server_stalls_after_the_headers() {
    let mut reply = Reply::sse(vec![]);
    reply.stall = Duration::from_secs(5);
    let mock = Mock::start(vec![reply]);
    let (r, latency) = cancel_after_300ms(&mock.client());
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
    assert!(latency < Duration::from_millis(250), "returned {latency:?} after the flag was set");
}

#[test]
fn cancel_is_seen_while_the_server_never_answers() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok((conn, _)) = listener.accept() {
            held.push(conn);
        }
    });
    let client = OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, url, Some(KEY.into()));
    let (r, latency) = cancel_after_300ms(&client);
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
    assert!(latency < Duration::from_millis(250), "returned {latency:?} after the flag was set");
}

#[test]
fn cancel_is_seen_during_the_retry_backoff() {
    let mock = Mock::start(vec![
        Reply::error(503, json!({"error": {"message": "busy"}})).with_header("retry-after", "30")
    ]);
    let (r, latency) = cancel_after_300ms(&mock.client());
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
    assert!(latency < Duration::from_millis(250), "returned {latency:?} after the flag was set");
    assert_eq!(mock.requests(), 1);
}

#[test]
fn cancelled_before_sending_makes_no_request() {
    let mock = Mock::start(vec![]);
    let cancel = AtomicBool::new(true);
    let r = mock.client().send(&request(), &cancel, &mut |_| {});
    assert_eq!(r.unwrap_err(), LlmError::Cancelled);
    assert_eq!(mock.requests(), 0);
}

#[test]
fn cancellation_between_events() {
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["a", "b", "c"])), done()])]);
    let cancel = AtomicBool::new(false);
    let r = mock.client().send(&request(), &cancel, &mut |_| cancel.store(true, Ordering::Relaxed));
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
}

/// A conversation as the agent loop keeps it: the model asked for a script twice.
fn history(turns: usize) -> Vec<Message> {
    let mut m = vec![Message::User { text: "fix it".into(), cache: false }];
    for i in 0..turns {
        m.push(Message::Assistant {
            blocks: vec![
                json!({"type": "text", "text": "running"}),
                json!({"type": "tool_use", "id": format!("call_{i}"), "name": "codemode",
                    "input": {"code": format!("return {i}")}}),
            ],
        });
        m.push(Message::ToolResult {
            tool_use_id: format!("call_{i}"),
            content: format!("result {i}"),
            is_error: i == 0,
            cache: false,
        });
    }
    m
}

#[test]
fn history_is_replayed_as_tool_calls_and_tool_messages() {
    let mut req = request();
    req.system = vec![SystemBlock { text: "sys".into(), cache: true }];
    req.messages = history(1);
    req.messages.push(Message::Assistant {
        blocks: vec![json!({"type": "thinking", "thinking": "hm", "signature": "s"})],
    });
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
    run(&mock.client(), &req).0.unwrap();
    let (_, body, _) = mock.nth(0);
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "fix it"},
            {"role": "assistant", "content": "running", "tool_calls": [
                {"id": "call_0", "type": "function",
                 "function": {"name": "codemode", "arguments": "{\"code\":\"return 0\"}"}}]},
            {"role": "tool", "tool_call_id": "call_0", "content": "result 0"},
            {"role": "assistant", "content": ""},
        ])
    );
    // A tool call without text has null content, as the API itself sends it.
    let msg = ader_llm_assistant(&[json!({"type": "tool_use", "id": "c", "name": "codemode", "input": {}})]);
    assert_eq!(msg["messages"][1]["content"], Value::Null);
}

/// The body for a lone assistant history entry.
fn ader_llm_assistant(blocks: &[Value]) -> Value {
    let mut req = request();
    req.messages = vec![
        Message::User { text: "u".into(), cache: false },
        Message::Assistant { blocks: blocks.to_vec() },
    ];
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
    run(&mock.client(), &req).0.unwrap();
    mock.nth(0).1
}

#[test]
fn each_request_starts_with_the_bytes_of_the_one_before() {
    let mut req = request();
    req.system = vec![
        SystemBlock { text: "block one".into(), cache: true },
        SystemBlock { text: "block two".into(), cache: true },
    ];
    let mock = Mock::start((0..3).map(|_| Reply::sse(vec![data(&text_stream(&["x"])), done()])).collect());
    // The agent loop only appends. The cache flags it moves around must not change a byte.
    for (turns, flag) in [(1, false), (2, true), (3, false)] {
        req.messages = history(turns);
        if let Some(Message::ToolResult { cache, .. }) = req.messages.last_mut() {
            *cache = flag;
        }
        run(&mock.client(), &req).0.unwrap();
    }
    let raw: Vec<String> = (0..3).map(|i| String::from_utf8(mock.nth(i).2).unwrap()).collect();
    for pair in raw.windows(2) {
        // `messages` is the last key: everything before the closing `]}` is shared.
        let shared = pair[0].strip_suffix("]}").unwrap();
        assert!(pair[1].starts_with(shared), "the next request does not start with the previous one");
        assert!(pair[1].len() > pair[0].len());
    }
    // System and tool come before the history in the bytes, too.
    let first = &raw[0];
    let (sys, tools, msgs) = (
        first.find("block one").unwrap(),
        first.find("\"tools\"").unwrap(),
        first.find("\"fix it\"").unwrap(),
    );
    assert!(tools < sys && sys < msgs);
}

#[test]
fn the_same_history_always_gives_the_same_bytes() {
    let mut req = request();
    req.messages = history(4);
    let mock = Mock::start((0..2).map(|_| Reply::sse(vec![data(&text_stream(&["x"])), done()])).collect());
    run(&mock.client(), &req).0.unwrap();
    run(&mock.client(), &req).0.unwrap();
    assert_eq!(mock.nth(0).2, mock.nth(1).2);
}

#[test]
fn reasoning_effort_goes_where_the_api_supports_it() {
    let mut req = request();
    req.model = "o3".into();
    req.effort = Some("low".into());
    for (flavor, check) in [
        (OpenAiFlavor::OpenAi, "reasoning_effort"),
        (OpenAiFlavor::OpenRouter, "reasoning"),
        (OpenAiFlavor::Compatible, ""),
    ] {
        let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
        let client = OpenAi::new_without_proxy(flavor, mock.url.clone(), None);
        run(&client, &req).0.unwrap();
        let body = mock.nth(0).1;
        match check {
            "reasoning_effort" => assert_eq!(body["reasoning_effort"], "low"),
            "reasoning" => assert_eq!(body["reasoning"], json!({"effort": "low"})),
            _ => assert!(body.get("reasoning").is_none() && body.get("reasoning_effort").is_none()),
        }
    }
}

fn one_stream(events: Vec<Value>) -> Mock {
    Mock::start(vec![Reply::sse(vec![data(&events), done()])])
}

#[test]
fn unindexed_object_valued_calls_without_ids_are_separate_calls() {
    // Ollama-style: each call whole in one fragment, no `index`, no id.
    let whole = |code: &str| {
        chunk(json!({"tool_calls": [{"function": {"name": "codemode", "arguments": {"code": code}}}]}), None)
    };
    let mock = one_stream(vec![whole("1"), whole("2"), chunk(json!({}), Some("stop"))]);
    let r = run(&mock.client(), &request()).0.unwrap();
    let codes: Vec<_> = r.tool_uses.iter().map(|t| t.input["code"].clone()).collect();
    assert_eq!(codes, [json!("1"), json!("2")]);
    assert!(r.tool_uses.iter().all(|t| t.invalid.is_none()));
    assert_ne!(r.tool_uses[0].id, r.tool_uses[1].id);
}

#[test]
fn unindexed_fragments_interleaved_by_id_are_matched_by_id() {
    // No index; every fragment repeats its call's id: a, b, a, b.
    let frag = |id: &str, args: &str| {
        chunk(json!({"tool_calls": [{"id": id, "function": {"name": "codemode", "arguments": args}}]}), None)
    };
    let mock = one_stream(vec![
        frag("a", "{\"code\":"),
        frag("b", "{\"code\":"),
        frag("a", "\"one\"}"),
        frag("b", "\"two\"}"),
        chunk(json!({}), Some("tool_calls")),
    ]);
    let r = run(&mock.client(), &request()).0.unwrap();
    let got: Vec<_> = r.tool_uses.iter().map(|t| (t.id.as_str(), t.input["code"].as_str())).collect();
    assert_eq!(got, [("a", Some("one")), ("b", Some("two"))]);
    assert!(r.tool_uses.iter().all(|t| t.invalid.is_none()));
}

#[test]
fn a_named_fragment_after_a_complete_call_opens_a_new_one_without_index_or_id() {
    let named = |args: &str| {
        chunk(json!({"tool_calls": [{"function": {"name": "codemode", "arguments": args}}]}), None)
    };
    let mock = one_stream(vec![
        named("{\"code\":\"1\"}"),
        named("{\"code\":\"2\"}"),
        chunk(json!({}), Some("stop")),
    ]);
    let r = run(&mock.client(), &request()).0.unwrap();
    assert_eq!(r.tool_uses.len(), 2);
    assert!(r.tool_uses.iter().all(|t| t.invalid.is_none()));
}

#[test]
fn made_up_ids_are_unique_across_the_turns_of_a_conversation() {
    let whole = || {
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"name": "codemode", "arguments": "{}"}}]}),
            None,
        )
    };
    let mock = Mock::start(
        (0..2)
            .map(|_| Reply::sse(vec![data(&[whole(), chunk(json!({}), Some("tool_calls"))]), done()]))
            .collect(),
    );
    let client = mock.client();
    let first = run(&client, &request()).0.unwrap();
    let second = run(&client, &request()).0.unwrap();
    assert!(first.tool_uses[0].id.starts_with("call_ader_"));
    assert_ne!(first.tool_uses[0].id, second.tool_uses[0].id);
}

#[test]
fn a_failed_turn_never_yields_tool_calls() {
    let call = || chunk(call_fragment(0, Some("c1"), Some("codemode"), "{\"code\":\"1\"}"), None);
    // finish_reason "error" without a top-level error object.
    let mock = one_stream(vec![call(), chunk(json!({}), Some("error"))]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("finish_reason `error`")), "{e:?}");
    // A later chunk changing length into stop.
    let mock = one_stream(vec![call(), chunk(json!({}), Some("length")), chunk(json!({}), Some("stop"))]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("conflicting finish_reason")), "{e:?}");
    // An unknown reason in a turn with calls is not success either; without calls it is only reported.
    let mock = one_stream(vec![call(), chunk(json!({}), Some("weird"))]);
    assert!(matches!(run(&mock.client(), &request()).0.unwrap_err().kind(), LlmError::Stream(_)));
    // The same reason twice is fine.
    let mock =
        one_stream(vec![call(), chunk(json!({}), Some("tool_calls")), chunk(json!({}), Some("tool_calls"))]);
    assert_eq!(run(&mock.client(), &request()).0.unwrap().tool_uses.len(), 1);
}

#[test]
fn a_delta_refusal_is_a_refusal_not_an_empty_success() {
    let mock = one_stream(vec![
        chunk(json!({"refusal": "I can't "}), None),
        chunk(json!({"refusal": "help with that."}), None),
        chunk(json!({}), Some("stop")),
    ]);
    let (r, events) = run(&mock.client(), &request());
    let r = r.unwrap();
    assert_eq!(r.stop_reason, StopReason::Refusal);
    assert_eq!(r.text, "I can't help with that.");
    assert_eq!(events, ["text:I can't ", "text:help with that."]);
    assert!(r.tool_uses.is_empty());
}

#[test]
fn opaque_reasoning_details_are_collected_in_order() {
    let mock = one_stream(vec![
        chunk(
            json!({"reasoning_details": [{"type": "reasoning.text", "text": "Let me ", "index": 0}]}),
            None,
        ),
        chunk(
            json!({"reasoning_details": [
                {"type": "reasoning.text", "text": "think.", "signature": "sig", "index": 0},
                {"type": "reasoning.encrypted", "data": "ENC", "index": 1}]}),
            None,
        ),
        chunk(json!({"content": "ok"}), None),
        chunk(json!({}), Some("stop")),
    ]);
    let r = run(&mock.client(), &request()).0.unwrap();
    assert_eq!(
        r.blocks[0],
        json!({"type": "reasoning_details", "details": [
            {"type": "reasoning.text", "text": "Let me think.", "signature": "sig", "index": 0},
            {"type": "reasoning.encrypted", "data": "ENC", "index": 1}]})
    );
    // And they go back on the assistant message of the next request.
    let mut req = request();
    req.messages.push(Message::Assistant { blocks: r.blocks.clone() });
    req.messages.push(Message::User { text: "go on".into(), cache: false });
    let mock = one_stream(text_stream(&["x"]));
    let client = OpenAi::new_without_proxy(OpenAiFlavor::OpenRouter, mock.url.clone(), None);
    run(&client, &req).0.unwrap();
    let sent = &mock.nth(0).1["messages"][1];
    assert_eq!(sent["reasoning_details"][0]["text"], "Let me think.");
    assert_eq!(sent["reasoning_details"][1]["data"], "ENC");
}

#[test]
fn a_total_without_parts_is_kept_for_the_budget() {
    let ev = vec![
        chunk(json!({"content": "x"}), None),
        chunk(json!({}), Some("stop")),
        usage_chunk(json!({"total_tokens": 321})),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!(r.known, UsageKnown::NONE);
    assert_eq!(r.total_tokens, Some(321));
    assert_eq!(r.billing().budget_tokens(), Some(321));
}

#[test]
fn a_failed_call_carries_what_it_billed() {
    let mut ev = text_stream(&["x"]);
    *ev.last_mut().unwrap() = usage_chunk(json!({
        "prompt_tokens": 100, "completion_tokens": 9, "cost": 0.5,
        "prompt_tokens_details": {"cached_tokens": 60}}));
    ev.push(json!({"error": {"message": "died"}}));
    let e = run(&ending_in(ev).client(), &request()).0.unwrap_err();
    let b = e.billing().unwrap();
    assert_eq!(b.usage, Usage { input: 40, output: 9, cache_read: 60, cache_write: 0 });
    assert_eq!(b.reported_cost_usd, Some(0.5));
    assert_eq!(b.known, UsageKnown { input: true, output: true, cache_read: true, cache_write: false });
}

const SECRET: &str = "sk-SECRET-never-print-0123456789";

fn assert_no_secret(e: &LlmError) {
    let text = format!("{e} | {e:?}");
    assert!(!text.contains("SECRET-never-print"), "{text}");
    assert!(!text.contains("0123456789"), "{text}");
}

#[test]
fn credentials_echoed_by_the_server_are_redacted_from_every_error() {
    // The key as the environment held it: with surrounding whitespace.
    let spaced = format!("  {SECRET}\n");
    for status in [401, 400, 404, 429, 500] {
        let body = json!({"error": {"message": format!("bad header Authorization: Bearer {SECRET}"),
            "type": format!("t-{SECRET}"), "code": "invalid_api_key"}});
        let mock = Mock::start(
            (0..3).map(|_| Reply::error(status, body.clone()).with_header("retry-after", "0")).collect(),
        );
        let client = OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, mock.url.clone(), Some(spaced.clone()))
            .with_retry_backoff(Duration::from_millis(1));
        let e = run(&client, &request()).0.unwrap_err();
        assert_no_secret(&e);
        assert!(
            format!("{e}").contains("[redacted]")
                || matches!(e, LlmError::RateLimited { .. } | LlmError::Overloaded { status: 529 }),
            "{status}: {e}"
        );
    }
    // A non-JSON body.
    let mut reply = Reply::error(401, json!(null));
    reply.chunks = vec![format!("Authorization: Bearer {SECRET}").into_bytes()];
    let mock = Mock::start(vec![reply]);
    let client = OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, mock.url.clone(), Some(spaced.clone()));
    assert_no_secret(&run(&client, &request()).0.unwrap_err());
    // An error event inside the stream, after output and before.
    for lead in [true, false] {
        let mut ev = if lead { vec![chunk(json!({"content": "hi"}), None)] } else { vec![] };
        ev.push(json!({"error": {"message": format!("key {SECRET} is invalid"), "code": 500}}));
        let replies = (0..3).map(|_| Reply::sse(vec![data(&ev)])).collect();
        let mock = Mock::start(replies);
        let client = OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, mock.url.clone(), Some(spaced.clone()))
            .with_retry_backoff(Duration::from_millis(1));
        assert_no_secret(&run(&client, &request()).0.unwrap_err());
    }
    // Debug of the client.
    let client =
        OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, "http://127.0.0.1:1/v1".into(), Some(spaced));
    assert!(!format!("{client:?}").contains("SECRET"));
}

#[test]
fn the_path_of_the_address_is_redacted_and_ordinary_words_are_not() {
    for (path, said, shown) in [
        (
            "/team42",
            "Too busy on POST /team42/chat/completions",
            "Too busy on POST [redacted]/chat/completions",
        ),
        ("/proxy/abcdefghijklmnopqrst/v1", "No route abcdefghijklmnopqrst", "No route [redacted]"),
        ("/9f3a77c1/anthropic/", "anthropic does not know 9f3a77c1", "anthropic does not know [redacted]"),
        ("/anthropic", "anthropic: no POST /anthropic/x", "anthropic: no POST [redacted]/x"),
        ("/api/v1", "No route POST /api/v1/x", "No route POST /api/v1/x"),
    ] {
        let mock = Mock::start(vec![Reply::error(400, json!({"error": {"message": said}}))]);
        let base = mock.url.trim_end_matches("/v1").to_owned() + path;
        let client = OpenAi::new_without_proxy(OpenAiFlavor::Compatible, base, None);
        let e = run(&client, &request()).0.unwrap_err();
        assert_eq!(e, LlmError::InvalidRequest(shown.into()), "{path}");
    }
}

/// Without a word about a model a 404 is about the address, and another `--model` is no help.
#[test]
fn only_a_404_about_a_model_names_the_option_that_chooses_it() {
    for (model, said, advised) in [
        ("gpt-x", "This model is not available", true),
        ("gpt-x", "Requested Model not found", true),
        ("gpt-x", "No endpoints found for a/gpt-x.", true),
        ("gpt-x", "No endpoints found for gpt-x-mini", false),
        ("m", "No endpoint matches your request: /v1/models", false),
    ] {
        let mock = Mock::start(vec![Reply::error(404, json!({"error": {"message": said}}))]);
        let e = run(&mock.client(), &Request { model: model.into(), ..request() }).0.unwrap_err();
        assert_eq!(e.to_string().contains("check `--model`"), advised, "{e}");
    }
}

fn billed_overload() -> Reply {
    Reply::sse(vec![data(&[
        usage_chunk(json!({"prompt_tokens": 1000, "completion_tokens": 110, "cost": 0.75})),
        json!({"error": {"message": "overloaded", "code": 503}}),
    ])])
}

#[test]
fn a_retried_attempt_that_was_billed_is_reported_with_the_success() {
    let mock = Mock::start(vec![billed_overload(), Reply::sse(vec![data(&text_stream(&["ok"]))])]);
    let r = run(&mock.client(), &request()).0.unwrap();
    assert_eq!(mock.requests(), 2);
    assert_eq!(r.earlier_attempts.len(), 1);
    let b = &r.earlier_attempts[0];
    assert_eq!(b.usage.input + b.usage.output, 1110);
    assert_eq!(b.reported_cost_usd, Some(0.75));
}

#[test]
fn every_billed_attempt_of_a_failing_call_is_reported() {
    let mock = Mock::start(vec![billed_overload(), billed_overload(), billed_overload()]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert_eq!(mock.requests(), 3);
    let all = e.billings();
    assert_eq!(all.len(), 3, "{e}");
    assert!(all.iter().all(|b| b.reported_cost_usd == Some(0.75)));
}

#[test]
fn billed_attempts_stop_the_retries_at_the_token_allowance() {
    let mock = Mock::start(vec![billed_overload(), billed_overload(), billed_overload()]);
    let mut req = request();
    req.token_allowance = Some(1000);
    let e = run(&mock.client(), &req).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e}");
    assert_eq!(e.billings().len(), 1);
}

#[test]
fn a_chunk_with_error_and_usage_keeps_the_usage() {
    let mut chunk = usage_chunk(json!({"prompt_tokens": 1000, "completion_tokens": 110, "cost": 0.75}));
    chunk["error"] = json!({"message": "died", "code": 400});
    let e = run(&ending_in(vec![chunk]).client(), &request()).0.unwrap_err();
    let b = e.billing().expect("billed");
    assert_eq!(b.usage.input + b.usage.output, 1110);
    assert_eq!(b.reported_cost_usd, Some(0.75));
}

#[test]
fn an_http_error_body_with_usage_keeps_the_usage() {
    let body = json!({"error": {"message": "bad"}, "usage": {"prompt_tokens": 5, "completion_tokens": 1}});
    let mock = Mock::start(vec![Reply::error(400, body)]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert_eq!(e.billing().expect("billed").usage.input, 5);
}

#[test]
fn a_plaintext_error_body_is_redacted_before_it_is_cut() {
    // The key starts a few characters before the 500 character limit.
    let body = format!("{}{SECRET} tail", "x".repeat(495));
    let mock = Mock::start(vec![Reply {
        status: 400,
        headers: vec![("content-type", "text/plain".into())],
        chunks: vec![body.into_bytes()],
        stall: Duration::ZERO,
    }]);
    let client = OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, mock.url.clone(), Some(SECRET.into()));
    let e = run(&client, &request()).0.unwrap_err();
    let text = format!("{e} | {e:?}");
    assert!(!text.contains("sk-SEC") && !text.contains("SECRET-never"), "{text}");
}

#[test]
fn an_unknown_finish_reason_is_never_echoed() {
    let leak = format!("stop-{SECRET}");
    for with_calls in [false, true] {
        let mut ev = vec![];
        if with_calls {
            ev.push(chunk(call_fragment(0, Some("c1"), Some("codemode"), "{}"), None));
        }
        ev.push(chunk(json!({}), Some(&leak)));
        let client =
            OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, one_stream(ev).url.clone(), Some(SECRET.into()));
        match run(&client, &request()).0 {
            Err(e) => assert_no_secret(&e),
            Ok(r) => assert_eq!(r.stop_reason, StopReason::Other("<unrecognized>".into())),
        }
    }
}

#[test]
fn a_name_only_fragment_and_its_object_arguments_are_one_call() {
    let ev = vec![
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"function": {"name": "codemode"}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"function": {"arguments": {"code": "1"}}}]}}]}),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!(r.tool_uses.len(), 1);
    assert_eq!(r.tool_uses[0].input, json!({"code": "1"}));
}

#[test]
fn a_made_up_id_never_repeats_one_in_the_conversation() {
    let ev = vec![
        fragment_of(Some("call_ader_1"), Some("codemode"), "{}"),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"function": {"name": "codemode", "arguments": {}}}]}}]}),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!(r.tool_uses.len(), 2);
    assert_ne!(r.tool_uses[0].id, r.tool_uses[1].id);

    // An id of an earlier turn counts too.
    let mut req = request();
    req.messages.push(Message::Assistant {
        blocks: vec![json!({"type": "tool_use", "id": "call_ader_1", "name": "codemode", "input": {}})],
    });
    let ev = vec![
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"function": {"name": "codemode", "arguments": {}}}]}}]}),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(ev).client(), &req).0.unwrap();
    assert_ne!(r.tool_uses[0].id, "call_ader_1");
}

fn client_with_key(mock: &Mock, key: &str) -> OpenAi {
    OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, mock.url.clone(), Some(key.into()))
        .with_retry_backoff(Duration::from_millis(1))
}

#[test]
fn an_unknown_finish_reason_is_always_the_placeholder_even_when_it_is_the_key() {
    // Lowercase letters and a hyphen: it looks like a plain word, and it is the configured key.
    let key = "review-secret-0123";
    for reason in [key, "weird-reason", "fine"] {
        let ev = vec![chunk(json!({"content": "x"}), None), chunk(json!({}), Some(reason))];
        let r = run(&client_with_key(&one_stream(ev), key), &request()).0.unwrap();
        assert_eq!(r.stop_reason, StopReason::Other("<unrecognized>".into()), "{reason}");
    }
    // In a turn with tool calls, and in the message about conflicting reasons.
    let calls =
        vec![chunk(call_fragment(0, Some("c1"), Some("codemode"), "{}"), None), chunk(json!({}), Some(key))];
    let e = run(&client_with_key(&one_stream(calls), key), &request()).0.unwrap_err();
    assert!(!format!("{e} | {e:?}").contains(key), "{e}");
    let conflict = vec![chunk(json!({}), Some("stop")), chunk(json!({}), Some(key))];
    let e = run(&client_with_key(&one_stream(conflict), key), &request()).0.unwrap_err();
    assert!(!format!("{e} | {e:?}").contains(key), "{e}");
    let conflict = vec![chunk(json!({}), Some(key)), chunk(json!({}), Some("stop"))];
    let e = run(&client_with_key(&one_stream(conflict), key), &request()).0.unwrap_err();
    assert!(!format!("{e} | {e:?}").contains(key), "{e}");
}

#[test]
fn a_short_key_is_refused_by_the_constructor_before_any_request() {
    for key in ["abcxyz", " abcdefghijklmno\n", "type"] {
        let mock = Mock::start(vec![Reply::error(401, json!({"error": {"message": "no"}}))]);
        let e = run(&client_with_key(&mock, key), &request()).0.unwrap_err();
        assert!(matches!(e, LlmError::Setup(_)), "{e:?}");
        assert!(e.to_string().contains("at least 16 bytes"), "{e}");
        assert!(!format!("{e} | {e:?}").contains(key.trim()), "{e}");
        assert_eq!(mock.requests(), 0, "{key:?}");
    }
    // A blank key is no key: allowed for a local server.
    let mock = Mock::start(vec![Reply::error(401, json!({"error": {"message": "no"}}))]);
    let blank = OpenAi::new_without_proxy(OpenAiFlavor::Compatible, mock.url.clone(), Some("  ".into()));
    assert!(!matches!(run(&blank, &request()).0.unwrap_err(), LlmError::Setup(_)));
}

#[test]
fn debug_prints_only_scheme_host_and_port() {
    for url in ["http://127.0.0.1:8080/v1/path-secret-1", "https://host.example/tok-secret-2/v1?k=secret-3"] {
        let client = OpenAi::new_without_proxy(OpenAiFlavor::Compatible, url.into(), None);
        let text = format!("{client:?}");
        assert!(!text.contains("secret"), "{text}");
        assert!(text.contains("://127.0.0.1:8080\"") || text.contains("://host.example\""), "{text}");
    }
}

#[test]
fn usage_fields_are_merged_across_chunks() {
    // Tokens first, then a chunk that only knows the cost, in an error and in a success.
    let tokens = usage_chunk(json!({"prompt_tokens": 100, "completion_tokens": 5,
        "prompt_tokens_details": {"cached_tokens": 40}}));
    let mut cost_error = usage_chunk(json!({"cost": 0.25}));
    cost_error["error"] = json!({"message": "died", "code": 400});
    let e = run(&ending_in(vec![tokens.clone(), cost_error]).client(), &request()).0.unwrap_err();
    let b = e.billing().expect("billed");
    assert_eq!(b.budget_tokens(), Some(105), "{b:?}");
    assert_eq!(b.reported_cost_usd, Some(0.25));
    assert_eq!(b.usage.cache_read, 40);

    let ev = vec![
        chunk(json!({"content": "x"}), None),
        chunk(json!({}), Some("stop")),
        tokens,
        usage_chunk(json!({"cost": 0.25})),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!(r.billing().budget_tokens(), Some(105));
    assert_eq!(r.reported_cost_usd, Some(0.25));
    assert_eq!(r.usage.cache_read, 40);
}

#[test]
fn a_stream_that_breaks_after_output_and_before_usage_is_billed_with_unknown_amounts() {
    let ev = vec![chunk(json!({"content": "partial"}), None)];
    let e = run(&Mock::start(vec![Reply::sse(vec![data(&ev)])]).client(), &request()).0.unwrap_err();
    let b = e.billing().expect("an interrupted call that produced output was billed");
    assert_eq!(b.known, UsageKnown::NONE);
    assert_eq!(b.budget_tokens(), None);
    assert_eq!(b.reported_cost_usd, None);
}

#[test]
fn an_index_that_arrives_after_the_id_is_refused() {
    let first = chunk(
        json!({"tool_calls": [{"id": "c1", "function": {"name": "codemode", "arguments": "{\"code\":"}}]}),
        None,
    );
    let second =
        chunk(json!({"tool_calls": [{"id": "c1", "index": 0, "function": {"arguments": "\"x\"}"}}]}), None);
    let e = refused(vec![first, second, chunk(json!({}), Some("tool_calls"))]);
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("cannot be placed")), "{e:?}");
}

#[test]
fn one_index_with_two_different_ids_is_refused_not_joined() {
    let ev = vec![
        chunk(call_fragment(0, Some("a"), Some("codemode"), "{\"code\":"), None),
        chunk(call_fragment(0, Some("b"), None, "\"x\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let e = run(&one_stream(ev).client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("identity")), "{e:?}");
}

#[test]
fn two_calls_with_the_same_provider_id_are_refused() {
    let ev = vec![
        chunk(call_fragment(0, Some("c1"), Some("codemode"), "{\"code\":\"1\"}"), None),
        chunk(call_fragment(1, Some("c1"), Some("codemode"), "{\"code\":\"2\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let e = run(&one_stream(ev).client(), &request()).0.unwrap_err();
    // One id for two indexes: rule 3 of the assembly.
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("conflicting tool call identity")), "{e:?}");
    // Distinct supplied ids and a made-up one next to them stay fine.
    let ev = vec![
        chunk(call_fragment(0, Some("c1"), Some("codemode"), "{}"), None),
        chunk(call_fragment(1, Some("c2"), Some("codemode"), "{}"), None),
        chunk(call_fragment(2, None, Some("codemode"), "{}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    let ids: std::collections::HashSet<_> = r.tool_uses.iter().map(|t| t.id.clone()).collect();
    assert_eq!(ids.len(), 3);
}

#[test]
fn a_legacy_function_call_turn_is_an_error_not_a_tool_turn_without_a_call() {
    let legacy = chunk(json!({"function_call": {"name": "codemode", "arguments": "{}"}}), None);
    let e = run(&one_stream(vec![legacy, chunk(json!({}), Some("function_call"))]).client(), &request())
        .0
        .unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("function_call")), "{e:?}");
    // The finish reason alone, with no call received, is no tool turn either.
    let e =
        run(&one_stream(vec![chunk(json!({}), Some("function_call"))]).client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("function_call")), "{e:?}");
}

#[test]
fn cancelling_after_output_books_an_unknown_bill_and_before_output_none() {
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["a", "b", "c"])), done()])]);
    let cancel = AtomicBool::new(false);
    let e =
        mock.client().send(&request(), &cancel, &mut |_| cancel.store(true, Ordering::Relaxed)).unwrap_err();
    assert_eq!(e.kind(), &LlmError::Cancelled);
    let billings = e.billings();
    assert_eq!(billings.len(), 1, "{e:?}");
    assert_eq!(billings[0].known, UsageKnown::NONE);
    assert_eq!(billings[0].budget_tokens(), None);
}

#[test]
fn cancelling_once_the_answer_began_books_an_unknown_bill_even_before_any_output() {
    let mut reply = Reply::sse(vec![]);
    reply.stall = Duration::from_secs(5);
    let mock = Mock::start(vec![reply]);
    let e = cancel_after_300ms(&mock.client()).0.unwrap_err();
    assert_eq!(e.kind(), &LlmError::Cancelled);
    // The request was sent and answered with 200: nothing received is no proof that nothing was billed.
    assert_eq!(e.billings().len(), 1, "{e:?}");
    assert_eq!(e.billings()[0].budget_tokens(), None);
}

#[test]
fn a_total_below_the_known_parts_never_counts_less_than_the_parts() {
    for usage in [
        json!({"prompt_tokens": 100, "total_tokens": 50}),
        json!({"prompt_tokens": 100, "total_tokens": 0}),
        json!({"completion_tokens": 100, "total_tokens": 50}),
    ] {
        // A billed 503 with a contradictory total: the 75-token allowance is used up by the first attempt.
        let replies = (0..3)
            .map(|_| {
                Reply::error(503, json!({"error": {"message": "busy"}, "usage": usage.clone()}))
                    .with_header("retry-after", "0")
            })
            .collect();
        let mock = Mock::start(replies);
        let mut req = request();
        req.token_allowance = Some(75);
        let e = run(&mock.client(), &req).0.unwrap_err();
        assert_eq!(mock.requests(), 1, "{usage}: {e:?}");
        assert!(e.billing().unwrap().budget_tokens() >= Some(100), "{usage}: {e:?}");
        // A finished call counts the same.
        let stream = vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage.clone())];
        let r = run(&one_stream(stream).client(), &request()).0.unwrap();
        assert!(r.billing().budget_tokens() >= Some(100), "{usage}: {:?}", r.billing());
    }
}

#[test]
fn a_legacy_function_call_keeps_the_bill_of_the_turn() {
    let legacy = chunk(json!({"function_call": {"name": "codemode", "arguments": "{}"}}), None);
    let usage = usage_chunk(
        json!({"prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130, "cost": 0.00055}),
    );
    // The error does not cut the stream short of its usage chunk, whichever order they come in.
    for events in [
        vec![legacy.clone(), chunk(json!({}), Some("function_call")), usage.clone()],
        vec![legacy.clone(), usage.clone(), chunk(json!({}), Some("function_call"))],
    ] {
        let e = run(&one_stream(events).client(), &request()).0.unwrap_err();
        assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("function_call")), "{e:?}");
        let b = e.billing().expect("billed");
        assert_eq!((b.budget_tokens(), b.reported_cost_usd), (Some(130), Some(0.00055)), "{e:?}");
    }
    // No usage chunk at all: the output was billed in an unknown amount.
    let e = run(&one_stream(vec![legacy, chunk(json!({}), Some("function_call"))]).client(), &request())
        .0
        .unwrap_err();
    let b = e.billing().expect("an unknown bill");
    assert_eq!((b.known, b.budget_tokens()), (UsageKnown::NONE, None), "{e:?}");
}

fn fragment_of(id: Option<&str>, name: Option<&str>, args: &str) -> Value {
    let mut call = json!({"function": {"arguments": args}});
    if let Some(id) = id {
        call["id"] = json!(id);
    }
    if let Some(name) = name {
        call["function"]["name"] = json!(name);
    }
    chunk(json!({"tool_calls": [call]}), None)
}

#[test]
fn a_repeated_complete_call_makes_the_whole_turn_an_error() {
    let events = vec![
        fragment_of(Some("a"), Some("codemode"), "{\"code\":\"1\"}"),
        fragment_of(Some("a"), Some("codemode"), "{\"code\":\"2\"}"),
        fragment_of(Some("c"), Some("codemode"), "{\"code\":\"3\"}"),
        chunk(json!({}), Some("tool_calls")),
    ];
    // A second payload for a whole call is text that is not one object: every call of the turn answers with an error.
    nothing_runs(run(&one_stream(events).client(), &request()).0, "a repeated complete call");
    // The id repeated in every fragment of one call, in pieces and after the end, is no duplicate.
    let events = vec![
        fragment_of(Some("a"), Some("codemode"), "{\"code\":"),
        fragment_of(Some("b"), Some("codemode"), "{\"code\":"),
        fragment_of(Some("a"), Some("codemode"), "\"one\"}"),
        fragment_of(Some("a"), None, ""),
        fragment_of(Some("a"), None, " "),
        fragment_of(Some("b"), Some("codemode"), "\"two\"}"),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(events).client(), &request()).0.unwrap();
    let got: Vec<_> = r.tool_uses.iter().map(|t| (t.id.as_str(), t.input["code"].as_str())).collect();
    assert_eq!(got, [("a", Some("one")), ("b", Some("two"))]);
}

#[test]
fn an_index_that_follows_the_id_is_refused_and_indexed_calls_interleave() {
    let events = vec![
        fragment_of(Some("a"), Some("codemode"), ""),
        chunk(call_fragment(0, None, None, "{\"code\":\"1\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    assert!(matches!(refused(events).kind(), LlmError::Stream(m) if m.contains("cannot be placed")));
    // Control: indexed calls interleaved, with and without the id repeated.
    let events = vec![
        chunk(call_fragment(0, Some("a"), Some("codemode"), "{\"code\":"), None),
        chunk(call_fragment(1, Some("b"), Some("codemode"), "{\"code\":"), None),
        chunk(call_fragment(0, None, None, "\"one\"}"), None),
        chunk(call_fragment(1, Some("b"), None, "\"two\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(events).client(), &request()).0.unwrap();
    let got: Vec<_> = r.tool_uses.iter().map(|t| (t.id.as_str(), t.input["code"].as_str())).collect();
    assert_eq!(got, [("a", Some("one")), ("b", Some("two"))]);
}

#[test]
fn a_blank_key_is_no_key() {
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["ok"])), done()])]);
    let client = OpenAi::new_without_proxy(OpenAiFlavor::Compatible, mock.url.clone(), Some(" \n".into()));
    run(&client, &request()).0.unwrap();
    let (headers, ..) = mock.nth(0);
    assert!(!headers.contains_key("authorization"), "{headers:?}");
}

#[test]
fn provider_error_text_loses_overlapping_credential_matches_whole() {
    // Two occurrences share their first and last three bytes; replacing the first alone would
    // leave the second one without its start, a fragment of the key no later pass recognises.
    let key = "xyz0123456789012xyz";
    let echoed = format!("bad {key}{}", &key[3..]);
    let body = json!({"error": {"message": echoed, "type": "invalid_request_error"}});
    let mock = Mock::start(vec![Reply::error(400, body)]);
    let client = OpenAi::new_without_proxy(OpenAiFlavor::Compatible, mock.url.clone(), Some(key.into()));
    let e = run(&client, &request()).0.unwrap_err().to_string();
    assert!(!e.contains("0123456789012"), "{e}");
}

/// Two configured credentials that share their last and first three bytes. Both are in the
/// handover (the process's configured set); the client holds the first.
const ACTIVE: &str = "sk-active-0123456789ABC";
const OTHER: &str = "ABC-second-key-zyxwvutsrq";

#[test]
fn overlapping_configured_credentials_are_masked_whole_in_http_and_sse_errors() {
    let bytes = format!("OPENROUTER_API_KEY={OTHER}\0");
    // Held once per process; another test may have installed it already.
    let _ = ader_credentials::install(ader_credentials::Handover::parse(bytes.as_bytes()).unwrap());
    let echoed = format!("bad credential {}{}", ACTIVE, &OTHER[3..]);
    let check = |e: LlmError| {
        let text = format!("{e} | {e:?}");
        assert!(!text.contains("second-key") && !text.contains("zyxwvutsrq"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
    };
    let client =
        |mock: &Mock| OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, mock.url.clone(), Some(ACTIVE.into()));
    let mock = Mock::start(vec![Reply::error(400, json!({"error": {"message": echoed}}))]);
    check(run(&client(&mock), &request()).0.unwrap_err());
    let mock = ending_in(vec![json!({"error": {"message": echoed, "code": 400}})]);
    check(run(&client(&mock), &request()).0.unwrap_err());
}

#[test]
fn a_duplicate_call_error_still_reads_and_books_the_usage_that_follows() {
    let dup = |i: &str| fragment_of(Some("a"), Some("codemode"), &format!("{{\"code\":\"{i}\"}}"));
    let events = vec![
        usage_chunk(
            json!({"prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60, "cost": 0.0001}),
        ),
        dup("1"),
        dup("2"),
        chunk(json!({}), Some("length")),
        usage_chunk(
            json!({"prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130, "cost": 0.00055}),
        ),
    ];
    let e = run(&one_stream(events).client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::ToolInput(_)), "{e:?}");
    let b = e.billing().expect("billed");
    assert_eq!((b.budget_tokens(), b.reported_cost_usd), (Some(130), Some(0.00055)), "{e:?}");
}

#[test]
fn a_call_that_is_complete_never_takes_a_second_payload_whatever_its_index() {
    let whole = |code: &str| format!("{{\"code\":\"{code}\"}}");
    let tail = [call_fragment(1, Some("c"), Some("codemode"), &whole("3")), json!({})];
    let cases = [
        // The same id and the same index, twice.
        vec![
            call_fragment(0, Some("a"), Some("codemode"), &whole("1")),
            call_fragment(0, Some("a"), Some("codemode"), &whole("2")),
        ],
        // The index arrives only with the second payload.
        vec![
            fragment_delta(Some("a"), Some("codemode"), &whole("1")),
            call_fragment(0, Some("a"), Some("codemode"), &whole("2")),
        ],
        // The index alone, after an indexed complete call.
        vec![
            call_fragment(0, Some("a"), Some("codemode"), &whole("1")),
            call_fragment(0, None, None, &whole("2")),
        ],
    ];
    for deltas in cases {
        let mut events: Vec<Value> = deltas.into_iter().map(|d| chunk(d, None)).collect();
        events.push(chunk(tail[0].clone(), None));
        events.push(chunk(json!({}), Some("tool_calls")));
        nothing_runs(run(&one_stream(events).client(), &request()).0, "a second payload");
    }
}

/// A stream whose last event is the one that ends it (an `error` event): no `[DONE]` after it.
fn ending_in(events: Vec<Value>) -> Mock {
    Mock::start(vec![Reply::sse(vec![data(&events)])])
}

/// The turn ran nothing: it failed, or every call of it came back as an error result.
fn nothing_runs(r: Result<Response, LlmError>, what: &str) {
    match r {
        Err(_) => {}
        Ok(r) => assert!(
            !r.tool_uses.is_empty() && r.tool_uses.iter().all(|t| t.invalid.is_some()),
            "{what}: {r:?}"
        ),
    }
}

fn refused(events: Vec<Value>) -> LlmError {
    run(&one_stream(events).client(), &request()).0.unwrap_err()
}

fn fragment_delta(id: Option<&str>, name: Option<&str>, args: &str) -> Value {
    let mut call = json!({"function": {"arguments": args}});
    if let Some(id) = id {
        call["id"] = json!(id);
    }
    if let Some(name) = name {
        call["function"]["name"] = json!(name);
    }
    json!({"tool_calls": [call]})
}

#[test]
fn an_index_that_arrives_late_never_binds_to_an_earlier_id_only_call() {
    // Some fragments with an index and some without: no late pairing, the turn is refused.
    for name in ["codemode", "other"] {
        let events = vec![
            fragment_of(Some("a"), Some("codemode"), ""),
            chunk(call_fragment(0, None, Some(name), "{\"code\":\"1\"}"), None),
            chunk(json!({}), Some("tool_calls")),
        ];
        let e = refused(events);
        assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("cannot be placed")), "{e:?}");
    }
}

#[test]
fn indexed_and_id_only_calls_in_one_turn_are_refused_so_nothing_runs() {
    let events = vec![
        fragment_of(Some("a"), Some("codemode"), "{\"code\":\"1\"}"),
        chunk(call_fragment(1, None, None, "{\"code\":"), None),
        chunk(call_fragment(1, Some("b"), Some("codemode"), "\"2\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let e = refused(events);
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("cannot be placed")), "{e:?}");
}

#[test]
fn a_finish_reason_alone_is_output_that_was_billed_in_an_unknown_amount() {
    // Only a finish reason, then the stream breaks before the usage.
    let mut bytes = data(&[chunk(json!({"role": "assistant"}), Some("length"))]);
    bytes.extend_from_slice(b"data: {not json\n\n");
    let reply = Reply::sse(vec![bytes]);
    let mock = Mock::start(vec![reply, Reply::sse(vec![data(&text_stream(&["again"])), done()])]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    let b = e.billing().expect("an unknown bill");
    assert_eq!((b.known, b.budget_tokens()), (UsageKnown::NONE, None), "{e:?}");
    // It was not tried again: the second reply is never asked for.
    assert_eq!(mock.requests(), 1, "{e:?}");
    // The finish reason `function_call` with no delta and no usage books the same.
    let e =
        run(&one_stream(vec![chunk(json!({}), Some("function_call"))]).client(), &request()).0.unwrap_err();
    assert_eq!(e.billings().len(), 1, "{e:?}");
    // A retryable overload after the finish reason is a failed call, not a call to repeat.
    let events =
        vec![chunk(json!({}), Some("tool_calls")), json!({"error": {"message": "overloaded", "code": 503}})];
    let mock = Mock::start(vec![
        Reply::sse(vec![data(&events)]),
        Reply::sse(vec![
            data(&[
                fragment_of(Some("a"), Some("codemode"), "{\"code\":\"1\"}"),
                chunk(json!({}), Some("tool_calls")),
            ]),
            done(),
        ]),
    ]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e:?}");
    assert_eq!(e.billings().len(), 1, "{e:?}");
}

const HEURISTIC: &str = "ABC-review-secret-qwertyuiop";
const SUPERSEDED: &str = "ABC-superseded-env-asdfghjkl";
const STANDALONE: &str = "standalone-heuristic-value-01";

/// The configured set: a handover value (installed once), an environment credential that the
/// handover supersedes (same name), and secret-looking variables nobody configured as credentials.
fn configure_everything() {
    let bytes = format!("OPENROUTER_API_KEY={OTHER}\0");
    let _ = ader_credentials::install(ader_credentials::Handover::parse(bytes.as_bytes()).unwrap());
    std::env::set_var("OPENROUTER_API_KEY", SUPERSEDED);
    std::env::set_var("REVIEW_TOKEN_R8", HEURISTIC);
    std::env::set_var("REVIEW_SECRET_R8", STANDALONE);
}

#[test]
fn heuristic_and_superseded_secrets_are_masked_in_provider_errors_even_at_the_cut() {
    configure_everything();
    let client =
        |mock: &Mock| OpenAi::new_without_proxy(OpenAiFlavor::OpenAi, mock.url.clone(), Some(ACTIVE.into()));
    let leaked = |e: &LlmError| {
        let text = format!("{e} | {e:?}");
        ["review-secret", "qwertyuiop", "superseded", "asdfghjkl", "standalone-heur", "second-key"]
            .into_iter()
            .find(|w| text.contains(w))
            .map(|w| format!("{w}: {text}"))
    };
    for other in [HEURISTIC, SUPERSEDED] {
        let echoed = format!("bad credential {}{}", ACTIVE, &other[3..]);
        let mock = Mock::start(vec![Reply::error(400, json!({"error": {"message": echoed}}))]);
        let e = run(&client(&mock), &request()).0.unwrap_err();
        assert_eq!(leaked(&e), None);
        let mock = one_stream(vec![json!({"error": {"message": echoed, "code": 400}})]);
        let e = run(&client(&mock), &request()).0.unwrap_err();
        assert_eq!(leaked(&e), None);
    }
    // A plain body cut at 500 characters in the middle of a secret keeps no prefix of it.
    let mut reply = Reply::error(400, json!(null));
    reply.chunks = vec![format!("{}{STANDALONE} tail", "x".repeat(500 - 15)).into_bytes()];
    let mock = Mock::start(vec![reply]);
    let e = run(&client(&mock), &request()).0.unwrap_err();
    assert_eq!(leaked(&e), None);
}

fn codes(r: &Response) -> Vec<Option<&str>> {
    r.tool_uses.iter().map(|t| t.input["code"].as_str()).collect()
}

#[test]
fn a_tool_call_after_the_finish_reason_fails_the_turn_and_the_usage_is_still_booked() {
    let usage = usage_chunk(json!({"prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130}));
    let events = vec![
        fragment_of(Some("a"), Some("codemode"), "{\"code\":\"42\"}"),
        chunk(json!({}), Some("stop")),
        fragment_of(Some("c"), Some("codemode"), "{\"code\":\"44\"}"),
        usage,
    ];
    let e = run(&one_stream(events).client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(_)), "{e:?}");
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(130), "{e:?}");
}

#[test]
fn an_unfinished_call_and_the_named_prefix_of_another_stay_two_calls_when_all_are_indexed() {
    let events = vec![
        chunk(call_fragment(0, Some("a"), Some("codemode"), "{\"code\":"), None),
        chunk(call_fragment(1, None, Some("codemode"), "{\"code\":"), None),
        chunk(call_fragment(0, None, None, "\"42\"}"), None),
        chunk(call_fragment(1, Some("b"), None, "\"43\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(events).client(), &request()).0.unwrap();
    assert_eq!(codes(&r), [Some("42"), Some("43")]);
    assert_eq!(r.tool_uses.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
}

#[test]
fn an_empty_continuation_of_a_complete_call_is_no_second_call_and_a_mixed_one_is_refused() {
    // All indexed, the id repeated or not: one call.
    for continuation in
        [chunk(call_fragment(0, None, None, ""), None), chunk(call_fragment(0, Some("a"), None, ""), None)]
    {
        let events = vec![
            chunk(call_fragment(0, Some("a"), Some("codemode"), "{\"code\":\"42\"}"), None),
            continuation,
            chunk(json!({}), Some("tool_calls")),
        ];
        let r = run(&one_stream(events).client(), &request()).0.unwrap();
        assert_eq!(codes(&r), [Some("42")]);
    }
    // An id-only call followed by an indexed continuation: refused.
    let events = vec![
        fragment_of(Some("a"), Some("codemode"), "{\"code\":\"42\"}"),
        chunk(call_fragment(0, None, None, ""), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    assert!(matches!(refused(events).kind(), LlmError::Stream(m) if m.contains("cannot be placed")));
}

#[test]
fn a_conflicting_finish_reason_still_reads_the_usage_that_follows() {
    let events = vec![
        chunk(json!({"content": "x"}), Some("length")),
        chunk(json!({}), Some("stop")),
        usage_chunk(json!({"prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130})),
    ];
    let e = run(&one_stream(events).client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("finish_reason")), "{e:?}");
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(130), "{e:?}");
}

#[test]
fn a_retryable_error_in_the_event_of_the_finish_reason_is_not_retried() {
    let mut event = chunk(json!({}), Some("tool_calls"));
    event["error"] = json!({"message": "overloaded", "code": 503});
    let mock = Mock::start(vec![
        Reply::sse(vec![data(&[event])]),
        Reply::sse(vec![data(&text_stream(&["again"])), done()]),
    ]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e:?}");
    assert_eq!(e.billings().len(), 1, "{e:?}");
}

#[test]
fn reasoning_output_before_a_disconnect_is_one_unknown_bill() {
    let disconnect = |partial| Mock::start(vec![Reply::sse(vec![data(&[partial])])]);
    for delta in [
        json!({"reasoning_content": "thinking"}),
        json!({"reasoning": "thinking"}),
        json!({"reasoning_details": [{"type": "reasoning.text", "text": "t"}]}),
    ] {
        let mut partial = chunk(delta.clone(), None);
        for usage in [Value::Null, json!({"prompt_tokens": 10, "completion_tokens": 1})] {
            // Even a reported interim count cannot settle a bill before the terminator.
            partial["usage"] = usage;
            let e = run(&disconnect(partial.clone()).client(), &request()).0.unwrap_err();
            let b = e.billing().unwrap_or_else(|| panic!("no bill for {delta}: {e:?}"));
            assert_eq!((b.known, b.budget_tokens()), (UsageKnown::NONE, None), "{delta}");
        }
    }
    // A role-only chunk is no output, but a stream that reported no usage at all billed an unknown amount.
    let e = run(&disconnect(chunk(json!({"role": "assistant"}), None)).client(), &request()).0.unwrap_err();
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
}

#[test]
fn a_later_total_counts_at_least_as_much_as_the_earlier_parts_and_never_less_than_an_earlier_total() {
    let chunks = |usages: &[Value]| {
        let mut ev = vec![chunk(json!({"content": "x"}), Some("stop"))];
        ev.extend(usages.iter().cloned().map(usage_chunk));
        ev
    };
    for (usages, want) in [
        (vec![json!({"prompt_tokens": 100, "completion_tokens": 20}), json!({"total_tokens": 180})], 180),
        (vec![json!({"total_tokens": 180}), json!({"total_tokens": 100})], 180),
        (vec![json!({"prompt_tokens": 100, "completion_tokens": 20}), json!({"total_tokens": 90})], 120),
    ] {
        let r = run(&one_stream(chunks(&usages)).client(), &request()).0.unwrap();
        assert_eq!(r.billing().budget_tokens(), Some(want), "{usages:?}");
        // The same on a call that failed after its usage: the retry gate sees it.
        let mut ev = vec![chunk(json!({}), None)];
        ev.extend(usages.iter().cloned().map(usage_chunk));
        ev.push(json!({"error": {"message": "overloaded", "code": 503}}));
        let mock =
            Mock::start(vec![Reply::sse(vec![data(&ev)]), Reply::sse(vec![data(&text_stream(&["ok"]))])]);
        let mut req = request();
        req.token_allowance = Some(150);
        let result = run(&mock.client(), &req).0;
        assert_eq!(mock.requests(), usize::from(want < 150) + 1, "{usages:?} {result:?}");
    }
}

#[test]
fn an_error_body_cut_at_the_capture_limit_is_an_unknown_bill_and_is_not_retried() {
    // A diagnostic far over the limit, with the usage after it: the capture cannot tell.
    let big = |n: usize, usage: &str| {
        let mut r = Reply::error(503, json!(null));
        r.chunks = vec![format!("{{\"error\": {{\"message\": \"{}\"}}{usage}}}", "x".repeat(n)).into_bytes()];
        r.with_header("retry-after", "0")
    };
    let usage = ", \"usage\": {\"prompt_tokens\": 200}";
    let mock = Mock::start(vec![big(70_000, usage), big(70_000, usage), big(70_000, usage)]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e:?}");
    let b = e.billing().expect("an unknown bill");
    assert_eq!(b.budget_tokens(), None, "{e:?}");
    // What was cut is not shown.
    assert!(!format!("{e}").contains("xxxxxxxx"), "{e}");
    // A complete body without usage is an ordinary 503: it is retried.
    let mock = Mock::start(vec![big(10, ""), big(10, ""), big(10, "")]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert_eq!(mock.requests(), 3, "{e:?}");
}

/// A turn that ends in a tool call with the given usage chunks, and the same stream cut by an overload
/// error: what each one books, against an allowance of 150 tokens. (What the tool turn books: the tokens
/// it counts, or None when its bill is unknown; whether it failed; how many requests the cut stream made.)
fn usage_in_both_variants(usages: &[Value]) -> (Option<u64>, bool, usize) {
    let mut ev =
        vec![chunk(call_fragment(0, Some("a"), Some("codemode"), "{\"code\":\"42\"}"), Some("tool_calls"))];
    ev.extend(usages.iter().cloned().map(usage_chunk));
    let (booked, failed) = match run(&one_stream(ev).client(), &request()).0 {
        Ok(r) => (r.billing().budget_tokens(), false),
        Err(e) => (e.billing().and_then(|b| b.budget_tokens()), true),
    };
    let mut ev = vec![chunk(json!({}), None)];
    ev.extend(usages.iter().cloned().map(usage_chunk));
    ev.push(json!({"error": {"message": "overloaded", "code": 503}}));
    let mock = Mock::start(vec![Reply::sse(vec![data(&ev)]), Reply::sse(vec![data(&text_stream(&["ok"]))])]);
    let mut req = request();
    req.token_allowance = Some(150);
    let _ = run(&mock.client(), &req);
    (booked, failed, mock.requests())
}

#[test]
fn a_usage_with_an_invalid_count_is_an_unknown_bill_in_either_order() {
    let parts = json!({"prompt_tokens": 70, "completion_tokens": 50});
    let with_total = |total: Value| {
        let mut p = parts.clone();
        p["total_tokens"] = total;
        p
    };
    for bad in [json!(220.5), json!("220"), json!(-1), json!(true), json!({}), json!([])] {
        for usages in [
            vec![json!({"total_tokens": 220}), with_total(bad.clone())],
            vec![with_total(bad.clone()), json!({"total_tokens": 220})],
        ] {
            // Never a lower known number: the tool turn fails with no bill, and the cut stream is not retried.
            assert_eq!(usage_in_both_variants(&usages), (None, true, 1), "{usages:?}");
        }
    }
    // Well-formed sequences keep the larger figure of each count.
    let usages = vec![json!({"total_tokens": 220}), parts.clone()];
    assert_eq!(usage_in_both_variants(&usages), (Some(220), false, 1));
}

#[test]
fn two_entries_for_one_choice_in_a_chunk_fail_the_turn_and_run_nothing() {
    let call = |id: &str, code: &str| json!({"index": 0, "id": id, "function": {"name": "codemode", "arguments": code}});
    let entry =
        |delta: Value, finish: Option<&str>| json!({"index": 0, "delta": delta, "finish_reason": finish});
    let usage = usage_chunk(json!({"prompt_tokens": 200, "completion_tokens": 20}));
    for choices in [
        // Contradictory complete calls.
        vec![
            entry(json!({"tool_calls": [call("a", "{\"code\":\"42\"}")]}), None),
            entry(json!({"tool_calls": [call("c", "{\"code\":\"44\"}")]}), Some("tool_calls")),
        ],
        // The finish_reason, then a call in the second entry.
        vec![
            entry(json!({}), Some("stop")),
            entry(json!({"tool_calls": [call("c", "{\"code\":\"44\"}")]}), None),
        ],
    ] {
        let first = json!({"id": "chatcmpl-1", "choices": choices});
        let r = run(&one_stream(vec![first, usage.clone()]).client(), &request()).0;
        let e = r.expect_err("the turn must fail, not run a call");
        assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{e:?}");
    }
}

#[test]
fn two_complete_objects_in_one_call_are_refused_whatever_serde_can_hold() {
    let deep = format!("{}{}", "[".repeat(400), "]".repeat(400));
    for first in ["{\"x\":1e999999}".to_owned(), deep, "{\"x\":123456789012345678901234567890e5}".to_owned()]
    {
        let ev = vec![
            chunk(call_fragment(0, Some("a"), Some("codemode"), &first), None),
            chunk(call_fragment(0, None, None, "{\"code\":\"43\"}"), None),
            chunk(call_fragment(1, Some("c"), Some("codemode"), "{\"code\":\"44\"}"), Some("tool_calls")),
        ];
        nothing_runs(run(&one_stream(ev).client(), &request()).0, &first);
    }
}

#[test]
fn a_malformed_tool_calls_beside_a_finish_and_an_overload_error_is_not_retried() {
    for finish in [Some("stop"), None] {
        let mut bad = chunk(json!({"tool_calls": {"index": 0}}), finish);
        bad["error"] = json!({"message": "overloaded", "code": 503});
        let mock =
            Mock::start(vec![Reply::sse(vec![data(&[bad])]), Reply::sse(vec![data(&text_stream(&["ok"]))])]);
        let r = run(&mock.client(), &request()).0;
        assert!(r.is_err());
        assert_eq!(mock.requests(), 1, "a retry could run the call twice (finish {finish:?})");
    }
}

#[test]
fn a_plain_text_error_body_of_exactly_the_capture_limit_is_whole() {
    let body = |n: usize| body_reply(503, "text/plain", vec![b'x'; n]).with_header("retry-after", "0");
    // 65,536 bytes then the end: a complete body of text, an ordinary 503 that is retried.
    let mock = Mock::start(vec![body(65_536), body(65_536), body(65_536)]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert_eq!((mock.requests(), e.billing()), (3, None), "{e:?}");
    // One byte more is not captured whole: an unknown bill, not retried, and the status is shown.
    let mock = Mock::start(vec![body(65_537), body(65_537), body(65_537)]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e:?}");
    assert!(format!("{e}").contains("HTTP 503"), "{e}");
}

#[test]
fn overload_and_rate_limit_diagnostics_keep_their_status() {
    assert_eq!(LlmError::Overloaded { status: 503 }.to_string(), "API overloaded (HTTP 503)");
    let limited = LlmError::RateLimited { retry_after: None, message: "slow down".into() };
    assert!(limited.to_string().contains("HTTP 429"));
}

#[test]
fn a_scalar_before_an_object_is_two_values_and_the_other_call_does_not_run() {
    for first in ["true ", "null", "123", "\"x\""] {
        let events = vec![
            chunk(call_fragment(0, Some("a"), Some("codemode"), first), None),
            chunk(call_fragment(0, None, None, "{\"code\":\"return 42\"}"), None),
            chunk(
                call_fragment(1, Some("c"), Some("codemode"), "{\"code\":\"return 44\"}"),
                Some("tool_calls"),
            ),
        ];
        nothing_runs(run(&one_stream(events).client(), &request()).0, first);
    }
}

#[test]
fn keyless_pieces_keep_a_space_between_them() {
    let piece = |name: Option<&str>, args: &str| {
        let mut f = json!({"function": {"arguments": args}});
        if let Some(n) = name {
            f["function"]["name"] = json!(n);
        }
        chunk(json!({"tool_calls": [f]}), None)
    };
    let events = vec![
        piece(Some("codemode"), "{\"code\":\"return 'a"),
        piece(None, " "),
        piece(None, "b'\"}"),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(events).client(), &request()).0.unwrap();
    assert_eq!(codes(&r), [Some("return 'a b'")]);
}

#[test]
fn a_cost_that_is_not_a_cost_is_an_unknown_bill() {
    for bad in [json!({}), json!("0.01"), json!(-0.5), json!([])] {
        let ev = vec![
            chunk(call_fragment(0, Some("a"), Some("codemode"), "{}"), Some("tool_calls")),
            usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5, "cost": 0.31})),
            usage_chunk(json!({"cost": bad})),
        ];
        let e = refused(ev);
        assert_eq!(e.billing().expect("billed").budget_tokens(), None, "{bad} {e:?}");
    }
    // Well-formed costs: the larger one counts.
    let ev = vec![
        chunk(call_fragment(0, Some("a"), Some("codemode"), "{}"), Some("tool_calls")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5, "cost": 0.31})),
        usage_chunk(json!({"cost": 0.01})),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!(r.reported_cost_usd, Some(0.31));
}

#[test]
fn usage_inside_the_error_counts_beside_the_outer_usage_on_http_and_stream_errors() {
    let nested = json!({"prompt_tokens": 200, "completion_tokens": 20});
    let outer = json!({"prompt_tokens": 1, "completion_tokens": 1});
    let mut req = request();
    req.token_allowance = Some(150);
    for body in [
        json!({"error": {"message": "busy", "usage": nested}, "usage": outer}),
        json!({"error": {"message": "busy", "usage": nested}}),
    ] {
        let mut reply = Reply::error(503, json!(null));
        reply.chunks = vec![body.to_string().into_bytes()];
        let mock = Mock::start(vec![reply, Reply::sse(vec![data(&text_stream(&["ok"]))])]);
        let e = run(&mock.client(), &req).0.unwrap_err();
        assert_eq!(mock.requests(), 1, "{body} {e:?}");
        assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{body} {e:?}");
    }
    // In the stream.
    for event in [
        json!({"error": {"message": "busy", "code": 503, "usage": nested}, "usage": outer}),
        json!({"error": {"message": "busy", "code": 503, "usage": nested}}),
    ] {
        let mock = Mock::start(vec![
            Reply::sse(vec![data(std::slice::from_ref(&event))]),
            Reply::sse(vec![data(&text_stream(&["ok"]))]),
        ]);
        let e = run(&mock.client(), &req).0.unwrap_err();
        assert_eq!(mock.requests(), 1, "{event} {e:?}");
        assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{event} {e:?}");
    }
}

#[test]
fn a_malformed_delta_is_an_unknown_bill_never_the_usage_seen_so_far() {
    let interim = usage_chunk(json!({"prompt_tokens": 2, "completion_tokens": 1}));
    let last = usage_chunk(json!({"prompt_tokens": 200, "completion_tokens": 20}));
    let other_choice = |bad: Value| {
        json!({"id": "x", "choices": [
            {"index": 1, "delta": {"content": "other"}, "finish_reason": null},
            {"index": 0, "delta": bad, "finish_reason": "stop"}]})
    };
    for bad_event in [
        chunk(json!({"tool_calls": {}}), Some("stop")),
        chunk(json!({"tool_calls": "x"}), Some("stop")),
        other_choice(json!({"tool_calls": {}})),
        json!({"id": "x", "choices": {}}),
        chunk(json!({"content": 5}), None),
        chunk(
            json!({"tool_calls": [{"index": "0", "function": {"name": "codemode", "arguments": "{}"}}]}),
            None,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": 7, "function": {"name": "codemode", "arguments": "{}"}}]}),
            None,
        ),
        chunk(json!({"tool_calls": [{"index": 0, "function": "codemode"}]}), None),
        chunk(json!({"tool_calls": [{"index": 0, "function": {"name": "codemode", "arguments": 5}}]}), None),
    ] {
        let events = vec![interim.clone(), bad_event.clone(), last.clone()];
        let e = refused(events);
        assert_eq!(e.billing().expect("billed").budget_tokens(), None, "{bad_event} {e:?}");
    }
}

// Rule M: anything malformed makes the bill unknown, never a lower number.

fn raw_stream(chunks: Vec<Vec<u8>>) -> Mock {
    Mock::start(vec![Reply::sse(chunks)])
}

fn unknown_bill(mock: &Mock) -> LlmError {
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert_eq!(e.billing().expect("billed").budget_tokens(), None, "{e:?}");
    e
}

#[test]
fn a_member_given_twice_in_an_event_is_an_unknown_bill() {
    let good = data(&[usage_chunk(json!({"prompt_tokens": 2, "completion_tokens": 1}))]);
    let dup =
        b"data: {\"id\":\"a\",\"id\":\"b\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"}}]}\n\n"
            .to_vec();
    let dup_usage =
        b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"prompt_tokens\":9}}\n\n".to_vec();
    for bad in [dup, dup_usage] {
        unknown_bill(&raw_stream(vec![good.clone(), bad, done()]));
    }
}

#[test]
fn bytes_that_are_not_utf8_in_an_event_are_an_unknown_bill() {
    let good = data(&[usage_chunk(json!({"prompt_tokens": 2, "completion_tokens": 1}))]);
    let mut bad = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a".to_vec();
    bad.push(0xff);
    bad.extend_from_slice(b"b\"}}]}\n\n");
    unknown_bill(&raw_stream(vec![good, bad, done()]));
}

#[test]
fn an_unfinished_last_event_is_an_unknown_bill_even_after_a_usage_was_seen() {
    let usage = data(&[usage_chunk(json!({"prompt_tokens": 2, "completion_tokens": 1}))]);
    let stop = data(&[chunk(json!({}), Some("stop"))]);
    // The final event lacks its blank line: it may have been the one that carried the real count.
    let cut = b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2000,\"completion_tokens\":900}}".to_vec();
    unknown_bill(&raw_stream(vec![usage.clone(), stop.clone(), cut]));
    // Even without any usage seen before.
    unknown_bill(&raw_stream(vec![stop, b"data: {\"choices\":[],\"usa".to_vec()]));
}

#[test]
fn a_number_out_of_range_anywhere_in_an_event_is_an_unknown_bill() {
    let good = data(&[usage_chunk(json!({"prompt_tokens": 2, "completion_tokens": 1}))]);
    let bad = b"data: {\"id\":\"x\",\"created\":1e9999,\"choices\":[]}\n\n".to_vec();
    unknown_bill(&raw_stream(vec![good, bad, done()]));
}

#[test]
fn a_http_error_body_that_is_not_strict_json_is_an_unknown_bill_and_not_retried() {
    for body in [
        "{\"error\":{\"message\":\"x\"},\"error\":{\"message\":\"y\"}}",
        "{\"error\":{\"message\":\"x\"},\"usage\":{\"prompt_tokens\":-3}}",
        "{\"error\":{\"message\":\"x\"},\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":\"1\"}}",
    ] {
        let mock = Mock::start(vec![Reply {
            status: 500,
            headers: vec![("content-type", "application/json".into())],
            chunks: vec![body.as_bytes().to_vec()],
            stall: Duration::ZERO,
        }]);
        let e = run(&mock.client(), &request()).0.unwrap_err();
        assert_eq!(e.billing().expect("billed").budget_tokens(), None, "{body} {e:?}");
        assert_eq!(mock.requests(), 1, "{body}");
    }
}

#[test]
fn two_spellings_of_one_count_that_disagree_are_an_unknown_bill() {
    for usage in [
        json!({"prompt_tokens": 100, "completion_tokens": 1, "prompt_cache_hit_tokens": 40,
            "prompt_tokens_details": {"cached_tokens": 50}}),
        json!({"prompt_tokens": 100, "completion_tokens": 1,
            "prompt_tokens_details": {"cache_write": 5, "cache_write_tokens": 6}}),
        json!({"prompt_tokens": 100, "completion_tokens": 1, "prompt_tokens_details": 7}),
    ] {
        let events = vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage.clone())];
        let e = refused(events);
        assert_eq!(e.billing().expect("billed").budget_tokens(), None, "{usage} {e:?}");
    }
    // The same value spelled twice is fine.
    let ok = usage_chunk(json!({"prompt_tokens": 100, "completion_tokens": 1, "prompt_cache_hit_tokens": 40,
        "prompt_tokens_details": {"cached_tokens": 40}}));
    let events = vec![chunk(json!({"content": "x"}), Some("stop")), ok];
    assert!(run(&one_stream(events).client(), &request()).0.is_ok());
}

// Rule T: a turn runs all its tools or none.

#[test]
fn one_call_with_arguments_that_are_not_strict_json_stops_every_call_of_the_turn() {
    for bad in ["{\"code\":\"a\",\"code\":\"b\"}", "{\"code\":1e9999}", "{\"code\":[1,{\"k\":1,\"k\":2}]}"] {
        let ev = vec![
            chunk(call_fragment(0, Some("call_1"), Some("codemode"), "{\"code\":\"return 1\"}"), None),
            chunk(call_fragment(1, Some("call_2"), Some("codemode"), bad), None),
            chunk(json!({}), Some("tool_calls")),
        ];
        let r = run(&one_stream(ev).client(), &request()).0.unwrap();
        assert_eq!(r.tool_uses.len(), 2, "{bad}");
        assert!(r.tool_uses.iter().all(|t| t.invalid.is_some()), "{bad} {:?}", r.tool_uses);
        assert!(r.tool_uses[0].invalid.as_deref().unwrap().contains("not run"), "{bad}");
    }
    // A well-formed single call still runs.
    let ev = vec![
        chunk(call_fragment(0, Some("call_1"), Some("codemode"), "{\"code\":\"return 1\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!(r.tool_uses[0].invalid, None);
}

#[test]
fn identity_fields_of_the_wrong_type_make_the_turn_malformed() {
    let bad_fragments = [
        json!({"index": 0, "id": 7, "function": {"name": "codemode", "arguments": "{}"}}),
        json!({"index": 1.5, "function": {"name": "codemode", "arguments": "{}"}}),
        json!({"index": 0, "function": "codemode"}),
    ];
    for f in bad_fragments {
        let e = refused(vec![
            chunk(json!({"tool_calls": [f.clone()]}), None),
            chunk(json!({}), Some("tool_calls")),
        ]);
        assert_eq!(e.billing().map(|b| b.budget_tokens()), Some(None), "{f} {e:?}");
    }
    // Two `arguments` members of one function object are a member given twice.
    let raw = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"codemode\",\"arguments\":\"{}\",\"arguments\":\"{}\"}}]}}]}\n\n".to_vec();
    unknown_bill(&raw_stream(vec![raw, done()]));
}

#[test]
fn an_id_only_call_is_open_so_a_keyless_fragment_cannot_pick_between_calls() {
    let ev = vec![
        chunk(fragment_delta(Some("a"), Some("codemode"), "{\"code\":\"return 4"), None),
        chunk(fragment_delta(Some("b"), None, ""), None),
        chunk(fragment_delta(None, None, "2\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let e = refused(ev);
    assert!(
        matches!(e.kind(), LlmError::Stream(m) if m.contains("same id or index") || m.contains("cannot be placed")),
        "{e:?}"
    );
}

#[test]
fn an_id_only_fragment_then_its_keyless_named_arguments_is_one_call_when_one_call_is_open() {
    let ev = vec![
        chunk(fragment_delta(Some("a"), None, ""), None),
        chunk(fragment_delta(None, Some("codemode"), "{\"code\":\"return 1\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!(r.tool_uses.len(), 1);
    assert_eq!((r.tool_uses[0].id.as_str(), r.tool_uses[0].invalid.clone()), ("a", None));
}

// Rule P: what real providers add.

#[test]
fn groq_usage_in_x_groq_is_read() {
    let ev = vec![
        chunk(json!({"content": "x"}), Some("stop")),
        json!({"id": "chatcmpl-1", "choices": [], "x_groq": {"usage": {"prompt_tokens": 300, "completion_tokens": 20}}}),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!((r.usage.input, r.usage.output, r.known.input, r.known.output), (300, 20, true, true));
}

#[test]
fn reasoning_content_and_extra_content_are_kept_and_replayed_verbatim() {
    let sig = json!({"google": {"thought_signature": "sig-abc"}});
    let call_sig = json!({"google": {"thought_signature": "call-sig"}});
    let ev = vec![
        chunk(json!({"reasoning_content": "think "}), None),
        chunk(json!({"reasoning_content": "hard", "extra_content": sig.clone()}), None),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "codemode", "arguments": "{\"code\":\"return 1\"}"},
                "extra_content": call_sig.clone()}]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert!(r.blocks.contains(&json!({"type": "reasoning_content", "text": "think hard"})), "{:?}", r.blocks);
    assert!(r.blocks.contains(&json!({"type": "extra_content", "value": sig})), "{:?}", r.blocks);
    let call = r.blocks.iter().find(|b| b["type"] == "tool_use").unwrap();
    assert_eq!(call["extra_content"], call_sig);

    let mut req = request();
    req.messages.push(Message::Assistant { blocks: r.blocks.clone() });
    req.messages.push(Message::ToolResult {
        tool_use_id: "c1".into(),
        content: "1".into(),
        is_error: false,
        cache: false,
    });
    let mock = Mock::start((0..2).map(|_| Reply::sse(vec![data(&text_stream(&["x"])), done()])).collect());
    run(&mock.client(), &req).0.unwrap();
    run(&mock.client(), &req).0.unwrap();
    let (_, body, raw) = mock.nth(0);
    let assistant = &body["messages"][1];
    assert_eq!(assistant["reasoning_content"], "think hard");
    assert_eq!(assistant["extra_content"], sig);
    assert_eq!(assistant["tool_calls"][0]["extra_content"], call_sig);
    assert_eq!(raw, mock.nth(1).2);
}

// Rule C and the OpenAI items of round 13.

fn finished_with_usage() -> Vec<Value> {
    text_stream(&["x"])
}

#[test]
fn an_envelope_that_is_no_object_a_bom_or_a_cut_line_is_an_unknown_bill() {
    let good = data(&finished_with_usage());
    let mut bad_line = b"event: ".to_vec();
    bad_line.push(0xff);
    bad_line.extend_from_slice(b"\n\n");
    for tail in [b"data: [1]\n\n".to_vec(), b"data: 5\n\n".to_vec(), b"dat".to_vec(), bad_line] {
        unknown_bill(&raw_stream(vec![good.clone(), tail]));
    }
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(&good);
    unknown_bill(&raw_stream(vec![bom, done()]));
}

#[test]
fn nothing_may_follow_done_or_an_error_event_and_a_cut_body_is_unknown() {
    let good = data(&finished_with_usage());
    // After [DONE].
    unknown_bill(&raw_stream(vec![good.clone(), done(), data(&[chunk(json!({}), None)])]));
    unknown_bill(&raw_stream(vec![good.clone(), done(), done()]));
    // After an error event, [DONE] included.
    let err = json!({"error": {"message": "x", "code": 400}, "usage": {"prompt_tokens": 5, "completion_tokens": 1}});
    unknown_bill(&raw_stream(vec![
        data(std::slice::from_ref(&err)),
        data(&[chunk(json!({}), None)]),
        done(),
    ]));
    unknown_bill(&raw_stream(vec![data(std::slice::from_ref(&err)), done(), done()]));
    // OpenRouter ends a mid-stream error with [DONE]: that is a clean end, and the usage of the error is the bill.
    let e =
        run(&raw_stream(vec![data(std::slice::from_ref(&err)), done()]).client(), &request()).0.unwrap_err();
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(6), "{e:?}");
    // An error event that is the last event is the end of the stream, and what it reported is the bill.
    let e = run(&raw_stream(vec![data(&[err])]).client(), &request()).0.unwrap_err();
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(6), "{e:?}");
    // The body is shorter than its Content-Length: a transport error after the finish and the usage.
    let body = good.clone();
    let reply = Reply::sse(vec![body.clone()]).with_header("content-length", &(body.len() + 500).to_string());
    unknown_bill(&Mock::start(vec![reply]));
    // No [DONE] after a finish and a clean end of the body is still a clean stream.
    assert!(run(&raw_stream(vec![good]).client(), &request()).0.is_ok());
}

#[test]
fn spellings_of_one_count_that_disagree_across_usage_places_are_an_unknown_bill() {
    let outer =
        json!({"prompt_tokens": 100, "completion_tokens": 1, "prompt_tokens_details": {"cached_tokens": 50}});
    let other = json!({"prompt_tokens": 100, "completion_tokens": 1, "prompt_cache_hit_tokens": 40});
    let mut ev = vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(outer.clone())];
    ev[1]["error"] = json!({"message": "m", "usage": other.clone()});
    let e = refused(ev);
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
    let mut ev = vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(outer.clone())];
    ev.push(usage_chunk(other.clone()));
    let e = refused_ok_stream(ev);
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
    // In an HTTP error body.
    let body = json!({"error": {"message": "m", "usage": other}, "usage": outer});
    let mock = Mock::start(vec![Reply::error(400, body)]);
    let e = run(&mock.client(), &request()).0.unwrap_err();
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
}

fn refused_ok_stream(events: Vec<Value>) -> LlmError {
    run(&one_stream(events).client(), &request()).0.unwrap_err()
}

#[test]
fn a_conflict_reads_to_the_end_and_a_cut_stream_with_a_conflict_is_unknown() {
    let dup = |c: &str| call_fragment(0, Some("a"), Some("codemode"), &format!("{{\"code\":\"{c}\"}}"));
    let mut ev = vec![
        chunk(dup("1"), None),
        chunk(
            json!({"tool_calls": [{"index": 1, "function": {"name": "x", "arguments": "{}"}, "extra_content": {"a": 1}}]}),
            None,
        ),
        chunk(json!({"tool_calls": [{"index": 1, "extra_content": {"a": 2}}]}), None),
        chunk(json!({}), Some("tool_calls")),
        usage_chunk(json!({"prompt_tokens": 100, "completion_tokens": 20})),
    ];
    let e = refused(ev.clone());
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(120), "{e:?}");
    ev.truncate(3);
    let e = refused(ev);
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
}

#[test]
fn only_function_calls_are_calls() {
    for ty in ["custom", "mcp", "x"] {
        let f = json!({"tool_calls": [{"index": 0, "id": "a", "type": ty, "function": {"name": "codemode", "arguments": "{}"}}]});
        let e = refused(vec![chunk(f, None), chunk(json!({}), Some("tool_calls"))]);
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{ty} {e:?}");
    }
    let f = json!({"tool_calls": [{"index": 0, "id": "a", "type": "function", "function": {"name": "codemode", "arguments": "{\"code\":\"1\"}"}}]});
    let r = run(&one_stream(vec![chunk(f, None), chunk(json!({}), Some("tool_calls"))]).client(), &request())
        .0
        .unwrap();
    assert_eq!(r.tool_uses[0].invalid, None);
}

#[test]
fn two_objects_back_to_back_with_trailing_space_answer_every_call_with_an_error() {
    let ev = vec![
        chunk(call_fragment(0, Some("a"), Some("codemode"), "{}{} "), None),
        chunk(call_fragment(1, Some("b"), Some("codemode"), "{\"code\":\"1\"}"), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!(r.tool_uses.len(), 2);
    assert!(r.tool_uses.iter().all(|t| t.invalid.is_some()), "{:?}", r.tool_uses);
}

#[test]
fn an_empty_reasoning_content_is_kept_and_sent_back() {
    let ev = vec![
        chunk(json!({"reasoning_content": ""}), None),
        chunk(json!({"content": "x"}), Some("stop")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert!(r.blocks.contains(&json!({"type": "reasoning_content", "text": ""})), "{:?}", r.blocks);
    let mut req = request();
    req.messages.push(Message::Assistant { blocks: r.blocks });
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
    run(&mock.client(), &req).0.unwrap();
    assert_eq!(mock.nth(0).1["messages"][1]["reasoning_content"], "");
}

#[test]
fn extra_content_from_several_fragments_keeps_the_value_and_an_extra_only_fragment() {
    let sig = json!({"google": {"thought_signature": "s"}});
    // An empty object never replaces a value; the signature on its own unindexed fragment belongs to the call.
    let ev = vec![
        chunk(
            json!({"tool_calls": [{"id": "a", "function": {"name": "codemode", "arguments": "{\"code\":"}, "extra_content": {}}]}),
            None,
        ),
        chunk(json!({"tool_calls": [{"extra_content": sig.clone()}]}), None),
        chunk(json!({"tool_calls": [{"extra_content": {}}]}), None),
        chunk(json!({"tool_calls": [{"function": {"arguments": "\"1\"}"}}]}), None),
        chunk(json!({"extra_content": sig.clone()}), None),
        chunk(json!({"extra_content": {}}), None),
        chunk(json!({}), Some("tool_calls")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    let call = r.blocks.iter().find(|b| b["type"] == "tool_use").unwrap();
    assert_eq!(call["extra_content"], sig);
    assert!(r.blocks.contains(&json!({"type": "extra_content", "value": sig})), "{:?}", r.blocks);
    // Two different values for the message are an ambiguity, read to the end.
    let ev = vec![
        chunk(json!({"extra_content": {"a": 1}}), None),
        chunk(json!({"extra_content": {"a": 2}}), Some("stop")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let e = refused(ev);
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(15), "{e:?}");
}

#[test]
fn the_turn_ends_within_the_bound_when_the_server_holds_the_connection_after_done_or_an_error() {
    let mut reply = Reply::sse(vec![data(&finished_with_usage()), done()]);
    reply.stall = Duration::from_secs(20);
    let mock = Mock::start(vec![reply]);
    let started = std::time::Instant::now();
    let r = run(&mock.client(), &request()).0.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "waited {:?}", started.elapsed());
    assert_eq!(r.text, "x");
    // The same after an error event that is the last event, and after one followed by [DONE].
    let err = json!({"error": {"message": "x", "code": 400}, "usage": {"prompt_tokens": 5, "completion_tokens": 1}});
    for tail in [vec![], vec![done()]] {
        let mut chunks = vec![data(std::slice::from_ref(&err))];
        chunks.extend(tail);
        let mut reply = Reply::sse(chunks);
        reply.stall = Duration::from_secs(20);
        let mock = Mock::start(vec![reply]);
        let started = std::time::Instant::now();
        let e = run(&mock.client(), &request()).0.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "waited {:?}", started.elapsed());
        assert_eq!(e.billing().expect("billed").budget_tokens(), Some(6), "{e:?}");
    }
}

#[test]
fn a_byte_after_done_that_arrives_within_the_bound_is_an_unknown_bill() {
    let mut late = Reply::sse(vec![
        data(&finished_with_usage()),
        done(),
        data(&[chunk(json!({"content": "late"}), None)]),
    ]);
    late.stall = Duration::from_millis(100);
    unknown_bill(&Mock::start(vec![late]));
    // Whitespace is nothing.
    let mut quiet = Reply::sse(vec![data(&finished_with_usage()), done(), b"\n\n  \n".to_vec()]);
    quiet.stall = Duration::from_millis(100);
    assert!(run(&Mock::start(vec![quiet]).client(), &request()).0.is_ok());
}

// Round 14.

#[test]
fn an_indexed_call_with_no_name_is_never_dropped_even_when_empty() {
    let ev = vec![
        chunk(call_fragment(0, Some("a"), Some("codemode"), "{\"code\":\"1\"}"), None),
        chunk(json!({"tool_calls": [{"index": 1, "type": "function", "function": {"arguments": ""}}]}), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let e = refused(ev);
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("never got a name")), "{e:?}");
}

#[test]
fn counts_that_contradict_their_totals_are_an_unknown_bill() {
    for usage in [
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_cache_hit_tokens": 80, "prompt_cache_miss_tokens": 40}),
        json!({"prompt_tokens": 100, "completion_tokens": 5, "completion_tokens_details": {"reasoning_tokens": 9}}),
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 101}}),
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 50}}),
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"audio_tokens": 500}}),
    ] {
        let e = refused(vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage.clone())]);
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{usage} {e:?}");
    }
    // DeepSeek documents prompt = hit + miss: that is fine.
    let ok = usage_chunk(
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_cache_hit_tokens": 60, "prompt_cache_miss_tokens": 40}),
    );
    assert!(run(&one_stream(vec![chunk(json!({"content": "x"}), Some("stop")), ok]).client(), &request())
        .0
        .is_ok());
}

#[test]
fn a_usage_in_a_choice_joins_the_maximum() {
    let mut last = chunk(json!({"content": "x"}), Some("stop"));
    last["choices"][0]["usage"] = json!({"prompt_tokens": 300, "completion_tokens": 40});
    let ev = vec![last, usage_chunk(json!({"prompt_tokens": 200, "completion_tokens": 10}))];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!((r.usage.input, r.usage.output), (300, 40));
}

#[test]
fn an_answer_that_is_no_stream_is_an_unknown_bill() {
    let json_body = br#"{"id":"x","choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":9,"completion_tokens":1}}"#;
    for body in [
        json_body.to_vec(),
        [json_body.as_slice(), b"\n"].concat(),
        Vec::new(),
        b"data: ".to_vec(),
        b"data: {\"id\"".to_vec(),
    ] {
        unknown_bill(&raw_stream(vec![body]));
    }
    // A role-only chunk and then the end of the body, or a cut inside the first event.
    unknown_bill(&raw_stream(vec![data(&[chunk(json!({"role": "assistant", "content": ""}), None)])]));
    // A cancel after the role-only chunk.
    let mut reply = Reply::sse(vec![data(&[chunk(json!({"role": "assistant", "content": ""}), None)])]);
    reply.stall = Duration::from_secs(5);
    let e = cancel_after_300ms(&Mock::start(vec![reply]).client()).0.unwrap_err();
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
}

/// What a caller sees of a turn, for comparing runs.
fn outcome(r: Result<Response, LlmError>) -> String {
    match r {
        Ok(r) => format!("ok {:?} {:?} {}", r.text, r.billing().budget_tokens(), r.tool_uses.len()),
        Err(e) => format!("err {:?} {:?}", e.kind(), e.billing().map(|b| b.budget_tokens())),
    }
}

/// Every cut of a stream into two reads gives the outcome of the whole stream.
fn assert_every_cut_gives_one_outcome(name: &str, whole: &[u8]) {
    let want = outcome(run(&Mock::start(vec![Reply::sse(vec![whole.to_vec()])]).client(), &request()).0);
    let cuts: Vec<usize> = (1..whole.len()).collect();
    thread::scope(|s| {
        for part in cuts.chunks(cuts.len().div_ceil(4).max(1)) {
            let want = &want;
            s.spawn(move || {
                for &cut in part {
                    let reply = Reply::sse(vec![whole[..cut].to_vec(), whole[cut..].to_vec()]);
                    let got = outcome(run(&Mock::start(vec![reply]).client(), &request()).0);
                    assert_eq!(&got, want, "{name}, cut at {cut} of {}", whole.len());
                }
            });
        }
    });
}

#[test]
fn the_end_of_a_stream_is_the_same_wherever_the_reads_are_cut() {
    let text = |t: &str| chunk(json!({"content": t}), Some("stop"));
    let usage = || usage_chunk(json!({"prompt_tokens": 5, "completion_tokens": 1}));
    let err = json!({"error": {"message": "x", "code": 400}, "usage": {"prompt_tokens": 5, "completion_tokens": 1}});
    let join = |parts: Vec<Vec<u8>>| parts.concat();
    let fixtures: Vec<(&str, Vec<u8>)> = vec![
        ("text, usage, DONE", join(vec![data(&[text("é😀"), usage()]), done()])),
        ("no DONE", join(vec![data(&[text("x"), usage()])])),
        (
            "keep-alives and blank lines",
            join(vec![
                b": keep-alive\n\n".to_vec(),
                data(&[text("x"), usage()]),
                done(),
                b": keep-alive\n\n\n\n".to_vec(),
            ]),
        ),
        ("an event after DONE", join(vec![data(&[text("x"), usage()]), done(), data(&[usage()])])),
        ("a second DONE", join(vec![data(&[text("x"), usage()]), done(), done()])),
        ("an error event", join(vec![data(std::slice::from_ref(&err))])),
        ("an error event and DONE", join(vec![data(std::slice::from_ref(&err)), done()])),
        (
            "an error event, then another event",
            join(vec![data(std::slice::from_ref(&err)), data(&[usage()])]),
        ),
        (
            "an error event, DONE, a comment",
            join(vec![data(std::slice::from_ref(&err)), done(), b": x\n\n".to_vec()]),
        ),
    ];
    for (name, bytes) in fixtures {
        assert_every_cut_gives_one_outcome(name, &bytes);
    }
}

// Round 15.

#[test]
fn an_http_error_reads_the_usage_of_a_choice_like_the_stream_does() {
    let body = json!({"error": {"message": "slow down", "type": "rate_limit_error"},
        "usage": {"prompt_tokens": 5, "completion_tokens": 2},
        "choices": [{"index": 0, "usage": {"prompt_tokens": 200, "completion_tokens": 5, "cost": 0.5}}]});
    let mock =
        Mock::start(vec![Reply::error(429, body), Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
    let r = run(&mock.client(), &request()).0.unwrap();
    assert_eq!(mock.requests(), 2);
    assert_eq!(r.earlier_attempts.len(), 1);
    let b = &r.earlier_attempts[0];
    assert_eq!((b.budget_tokens(), b.reported_cost_usd), (Some(205), Some(0.5)), "{b:?}");
    // A usage in a choice that is not valid is an unknown bill there, too.
    let body =
        json!({"error": {"message": "x"}, "choices": [{"index": 0, "usage": {"prompt_tokens": "many"}}]});
    let e = run(&Mock::start(vec![Reply::error(400, body)]).client(), &request()).0.unwrap_err();
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
}

#[test]
fn a_chunk_of_another_completion_is_an_unknown_bill() {
    let with_id = |id: &str, delta: Value, finish: Option<&str>| {
        let mut c = chunk(delta, finish);
        c["id"] = json!(id);
        c
    };
    let call = |args: &str| call_fragment(0, Some("c"), Some("codemode"), args);
    let ev = vec![
        with_id("chatA", call("{\"code\":\"return 4"), None),
        with_id("chatB", json!({"tool_calls": [{"index": 0, "function": {"arguments": "1\"}"}}]}), None),
        with_id("chatB", json!({}), Some("tool_calls")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let e = run(&one_stream(ev).client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("id")), "{e:?}");
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
    // The same id throughout, and chunks that carry none, are one completion.
    let mut anonymous = chunk(json!({}), Some("stop"));
    anonymous.as_object_mut().unwrap().remove("id");
    let ev = vec![
        chunk(json!({"content": "x"}), None),
        anonymous,
        usage_chunk(json!({"prompt_tokens": 1, "completion_tokens": 1})),
    ];
    assert!(run(&one_stream(ev).client(), &request()).0.is_ok());
}

#[test]
fn contradictions_are_checked_after_the_missing_parts_are_derived() {
    for usage in [
        json!({"total_tokens": 7, "prompt_tokens": 5, "completion_tokens_details": {"reasoning_tokens": 200}}),
        json!({"total_tokens": 7, "completion_tokens": 2, "prompt_cache_miss_tokens": 200}),
        json!({"total_tokens": 7, "completion_tokens_details": {"reasoning_tokens": 200}}),
        // Hit plus miss, with the hits in the details.
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 60}, "prompt_cache_miss_tokens": 50}),
        json!({"total_tokens": 105, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 60}, "prompt_cache_miss_tokens": 50}),
    ] {
        let e = refused(vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage.clone())]);
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{usage} {e:?}");
    }
    // What is consistent stays a bill.
    for usage in [
        json!({"total_tokens": 7, "prompt_tokens": 5, "completion_tokens_details": {"reasoning_tokens": 2}}),
        json!({"total_tokens": 105, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 60}, "prompt_cache_miss_tokens": 40}),
    ] {
        let ev = vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage.clone())];
        assert!(run(&one_stream(ev).client(), &request()).0.is_ok(), "{usage}");
    }
}

#[test]
fn a_stream_that_reported_no_usage_is_an_unknown_bill_not_a_known_zero() {
    unknown_bill(&raw_stream(vec![done()]));
    unknown_bill(&raw_stream(vec![
        data(&[chunk(json!({"role": "assistant", "content": ""}), None)]),
        done(),
    ]));
    // A finished turn without a usage succeeds, and its bill is unknown, too.
    let r =
        run(&one_stream(vec![chunk(json!({"content": "x"}), Some("stop"))]).client(), &request()).0.unwrap();
    assert_eq!(r.billing().budget_tokens(), None);
}

#[test]
fn reasoning_details_merge_the_way_draht_merges_them() {
    let details = |ev: Vec<Value>| {
        let mut chunks: Vec<Value> =
            ev.into_iter().map(|d| chunk(json!({"reasoning_details": [d]}), None)).collect();
        chunks.push(chunk(json!({"content": "ok"}), Some("stop")));
        let r = run(&one_stream(chunks).client(), &request()).0.unwrap();
        r.blocks[0]["details"].clone()
    };
    // Summary, encrypted, summary at one index: three entries in the order received.
    let a = json!({"type": "reasoning.summary", "summary": "A", "index": 0});
    let e = json!({"type": "reasoning.encrypted", "id": "call_1", "data": "ENC"});
    let b = json!({"type": "reasoning.summary", "summary": "B", "index": 0});
    assert_eq!(details(vec![a.clone(), e.clone(), b.clone()]), json!([a, e, b]));
    // Consecutive deltas of one entry merge; the first signature stays and a missing format is filled in.
    let got = details(vec![
        json!({"type": "reasoning.text", "text": "The", "index": 0}),
        json!({"type": "reasoning.text", "text": " user wants the time.", "signature": "sha256:one", "format": "f", "index": 0}),
        json!({"type": "reasoning.text", "text": null, "signature": "sha256:two", "index": 0}),
        json!({"type": "reasoning.summary", "summary": "Looked", "index": 0}),
        json!({"type": "reasoning.summary", "summary": " up time.", "format": "f", "index": 0}),
        e.clone(),
        b.clone(),
    ]);
    assert_eq!(
        got,
        json!([
            {"type": "reasoning.text", "text": "The user wants the time.", "signature": "sha256:one", "format": "f", "index": 0},
            {"type": "reasoning.summary", "summary": "Looked up time.", "format": "f", "index": 0},
            e, b
        ])
    );
    // A different index is another entry, and the same index after another entry is one, too.
    let got = details(vec![
        json!({"type": "reasoning.text", "text": "x", "index": 0}),
        json!({"type": "reasoning.text", "text": "y", "index": 1}),
        json!({"type": "reasoning.text", "text": "z", "index": 0}),
    ]);
    assert_eq!(got.as_array().unwrap().len(), 3, "{got}");
    // A signature that comes with `text: null` never takes the earlier text away (a credential in it must still
    // be there, for the task to stop on it).
    let secret = "sk-PLACEHOLDER-credential-0123456789";
    let got = details(vec![
        json!({"type": "reasoning.text", "text": format!("my key is {secret}"), "index": 0}),
        json!({"type": "reasoning.text", "text": null, "signature": "sha256:late", "index": 0}),
    ]);
    assert_eq!(
        got,
        json!([{"type": "reasoning.text", "text": format!("my key is {secret}"), "signature": "sha256:late", "index": 0}])
    );
}

#[test]
fn cancel_while_an_error_body_is_read_is_an_unknown_bill() {
    let body =
        json!({"error": {"message": "slow down"}, "usage": {"prompt_tokens": 200, "completion_tokens": 5}});
    let mut reply = Reply::error(429, body);
    // The body is whole, but the connection is held: nothing says that it has ended.
    reply.stall = Duration::from_secs(5);
    let (r, latency) = cancel_after_300ms(&Mock::start(vec![reply]).client());
    let e = r.unwrap_err();
    assert_eq!(e.kind(), &LlmError::Cancelled);
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
    assert!(latency < Duration::from_millis(250), "returned {latency:?} after the flag was set");
}

/// A comment line of exactly `n` bytes, its line break included.
fn pad(n: usize) -> Vec<u8> {
    let mut line = b": ".to_vec();
    line.resize(n - 1, b'x');
    line.push(b'\n');
    line
}

/// One fixture of the bound after the end of a stream: the bytes up to and including the terminal event, comments of
/// the given sizes, and a last piece.
struct TailCase {
    name: &'static str,
    head: Vec<u8>,
    pads: Vec<usize>,
    last: Vec<u8>,
    /// What every way of reading must give.
    outcome: fn(&str) -> bool,
}

impl TailCase {
    fn writes(&self) -> Vec<Vec<u8>> {
        let mut w = vec![self.head.clone()];
        w.extend(self.pads.iter().map(|n| pad(*n)));
        w.push(self.last.clone());
        w.retain(|p| !p.is_empty());
        w
    }

    /// Cuts around the end of the terminal event, the end of the comments and the limit.
    fn cuts(&self, whole: &[u8]) -> Vec<usize> {
        let comments: usize = self.pads.iter().sum();
        let marks = [self.head.len(), self.head.len() + 65536, self.head.len() + comments, whole.len()];
        let mut cuts: Vec<usize> = marks.iter().flat_map(|m| m.saturating_sub(24)..m + 24).collect();
        cuts.extend((1..whole.len()).step_by(4999));
        cuts.retain(|c| *c > 0 && *c < whole.len());
        cuts.sort_unstable();
        cuts.dedup();
        cuts
    }
}

fn check_tail_case(case: &TailCase) {
    let writes = case.writes();
    let whole = writes.concat();
    let want = outcome(run(&Mock::start(vec![Reply::sse(vec![whole.clone()])]).client(), &request()).0);
    assert!((case.outcome)(&want), "{}: {want}", case.name);
    // Each comment in a write of its own.
    let got = outcome(run(&Mock::start(vec![Reply::sse(writes)]).client(), &request()).0);
    assert_eq!(got, want, "{}, one write per comment", case.name);
    let cuts = case.cuts(&whole);
    thread::scope(|s| {
        for part in cuts.chunks(cuts.len().div_ceil(4).max(1)) {
            let (want, whole) = (&want, &whole);
            s.spawn(move || {
                for &cut in part {
                    let reply = Reply::sse(vec![whole[..cut].to_vec(), whole[cut..].to_vec()]);
                    let got = outcome(run(&Mock::start(vec![reply]).client(), &request()).0);
                    assert_eq!(&got, want, "{}, cut at {cut} of {}", case.name, whole.len());
                }
            });
        }
    });
}

fn is_ok(o: &str) -> bool {
    o.starts_with("ok ")
}

fn is_unknown_bill(o: &str) -> bool {
    o.starts_with("err ") && o.ends_with("Some(None)")
}

fn is_bill_of_6(o: &str) -> bool {
    o.starts_with("err ") && o.ends_with("Some(Some(6))")
}

#[test]
fn the_tail_after_the_end_of_a_stream_is_counted_from_the_terminal_event_not_from_the_reads() {
    let usage_event = || data(&[usage_chunk(json!({"prompt_tokens": 5, "completion_tokens": 1}))]);
    let finished = || [data(&text_stream(&["x"])), done()].concat();
    let err = json!({"error": {"message": "x", "code": 400}, "usage": {"prompt_tokens": 5, "completion_tokens": 1}});
    let after_error = || [data(std::slice::from_ref(&err)), done()].concat();
    let seven = [8189; 7].to_vec();
    let with_last = |n: usize| [seven.clone(), vec![n]].concat();
    let cases = vec![
        // Eight comments of 8,189 bytes, then a usage event that begins 24 bytes before the limit: it is read, and cut.
        TailCase {
            name: "DONE, 8 x 8189, usage",
            head: finished(),
            pads: vec![8189; 8],
            last: usage_event(),
            outcome: is_unknown_bill,
        },
        // The same event begins at the limit: never looked at.
        TailCase {
            name: "DONE, comments to the limit, usage",
            head: finished(),
            pads: with_last(8213),
            last: usage_event(),
            outcome: is_ok,
        },
        // One byte short of that: its first byte is in the bound, and the event is cut.
        TailCase {
            name: "DONE, one byte before the limit",
            head: finished(),
            pads: with_last(8212),
            last: usage_event(),
            outcome: is_unknown_bill,
        },
        // A stream that ends inside a comment exactly at the limit, and one that ends right after a whole one.
        TailCase {
            name: "DONE, ends inside a comment at the limit",
            head: finished(),
            pads: vec![],
            last: pad(65537)[..65536].to_vec(),
            outcome: is_unknown_bill,
        },
        TailCase {
            name: "DONE, ends with a comment at the limit",
            head: finished(),
            pads: vec![],
            last: pad(65536),
            outcome: is_ok,
        },
        // After an error event and DONE (OpenRouter), the bound runs from the error event.
        TailCase {
            name: "error, DONE, 8 x 8189, usage",
            head: after_error(),
            pads: vec![8189; 8],
            last: usage_event(),
            outcome: is_unknown_bill,
        },
        TailCase {
            name: "error, DONE, comments to the limit, usage",
            head: after_error(),
            pads: with_last(8199),
            last: usage_event(),
            outcome: is_bill_of_6,
        },
        TailCase {
            name: "error, comments to the limit, usage",
            head: data(std::slice::from_ref(&err)),
            pads: with_last(8213),
            last: usage_event(),
            outcome: is_bill_of_6,
        },
    ];
    for case in &cases {
        check_tail_case(case);
    }
}

/// A comment of `len` bytes, whole stream around it.
fn long_comment_stream(len: usize) -> Vec<u8> {
    let mut line = b": ".to_vec();
    line.resize(len, b'x');
    line.push(b'\n');
    [line, data(&text_stream(&["x"])), done()].concat()
}

#[test]
fn a_line_is_judged_by_its_own_size_not_by_what_a_read_brought() {
    // 16,777,215 bytes of comment, a line break and a normal stream: aligned in one write, and in odd pieces.
    let ok = long_comment_stream(16_777_215);
    let aligned = outcome(run(&Mock::start(vec![Reply::sse(vec![ok.clone()])]).client(), &request()).0);
    assert!(is_ok(&aligned), "{aligned}");
    let pieces = ok.chunks(1_000_003).map(<[u8]>::to_vec).collect();
    let odd = outcome(run(&Mock::start(vec![Reply::sse(pieces)]).client(), &request()).0);
    assert_eq!(odd, aligned);
    // One byte more is a line that is too long, however it arrives.
    let long = long_comment_stream(16_777_217);
    let pieces = long.chunks(1_000_003).map(<[u8]>::to_vec).collect();
    let e = run(&Mock::start(vec![Reply::sse(pieces)]).client(), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("too large")), "{e:?}");
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
}

// Round 16.

/// Azure OpenAI's asynchronous content-filter chunks: an empty `id`, no delta, only annotations.
fn azure_stream(middle: Vec<Value>, finish: Option<&str>, usage: Value) -> Vec<Value> {
    let annotation = |finish: Option<&str>, filtered: bool| {
        json!({"id": "", "object": "", "created": 0, "model": "", "choices": [{
            "index": 0, "finish_reason": finish,
            "content_filter_offsets": {"check_offset": 44, "start_offset": 44, "end_offset": 198},
            "content_filter_results": {"hate": {"filtered": filtered, "severity": if filtered { "high" } else { "safe" }}}}]})
    };
    let mut ev = vec![
        json!({"id": "", "object": "", "created": 0, "model": "", "choices": [], "prompt_filter_results": [
            {"prompt_index": 0, "content_filter_results": {"hate": {"filtered": false, "severity": "safe"}}}]}),
        chunk(json!({"role": "assistant"}), None),
    ];
    ev.extend(middle);
    ev.push(annotation(None, finish == Some("content_filter")));
    if finish == Some("content_filter") {
        ev.push(annotation(finish, true));
    } else {
        ev.push(chunk(json!({}), finish));
    }
    ev.push(usage_chunk(usage));
    ev
}

#[test]
fn azure_content_filter_chunks_with_an_empty_id_are_metadata() {
    let usage = json!({"prompt_tokens": 5, "completion_tokens": 1});
    // Microsoft's passing example: the annotations come between normal chunks.
    let ev = azure_stream(vec![chunk(json!({"content": "Hello"}), None)], Some("stop"), usage.clone());
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!(
        (r.text.as_str(), r.stop_reason.clone(), r.billing().budget_tokens()),
        ("Hello", StopReason::EndTurn, Some(6))
    );
    assert_eq!(r.id, "chatcmpl-1");
    // And the blocked one: the filter ends the turn.
    let ev =
        azure_stream(vec![chunk(json!({"content": "Hel"}), None)], Some("content_filter"), usage.clone());
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!((r.stop_reason.clone(), r.billing().budget_tokens()), (StopReason::Refusal, Some(6)));
    // A chunk with an empty id that carries content or a call is another completion's.
    for delta in [
        json!({"content": "x"}),
        json!({"tool_calls": [{"index": 0, "id": "c", "function": {"name": "codemode"}}]}),
    ] {
        let mut stray = chunk(delta.clone(), None);
        stray["id"] = json!("");
        let ev = vec![
            chunk(json!({"content": "Hello"}), None),
            stray,
            chunk(json!({}), Some("stop")),
            usage_chunk(usage.clone()),
        ];
        let e = refused(ev);
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{delta}: {e:?}");
    }
}

#[test]
fn a_completion_id_that_is_no_string_is_malformed() {
    for id in [json!(1), json!(null), json!(true), json!({"a": 1}), json!(["x"])] {
        let mut c = chunk(json!({"content": "x"}), Some("stop"));
        c["id"] = id.clone();
        let e = refused(vec![c, usage_chunk(json!({"prompt_tokens": 1, "completion_tokens": 1}))]);
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{id}: {e:?}");
    }
    // Numeric ids that differ never combine two completions.
    let mut a = chunk(json!({"content": "return 4"}), None);
    a["id"] = json!(1);
    let mut b = chunk(json!({"content": "1"}), Some("stop"));
    b["id"] = json!(2);
    let e = refused(vec![a, b]);
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
}

#[test]
fn eos_is_the_end_of_a_turn_like_stop() {
    let usage = usage_chunk(json!({"prompt_tokens": 5, "completion_tokens": 1}));
    let r = run(
        &one_stream(vec![chunk(json!({"content": "x"}), Some("eos")), usage.clone()]).client(),
        &request(),
    )
    .0
    .unwrap();
    assert_eq!(r.stop_reason, StopReason::EndTurn);
    // `stop` and `eos` in one stream are not a conflict.
    let ev = vec![chunk(json!({"content": "x"}), Some("stop")), chunk(json!({}), Some("eos")), usage.clone()];
    assert!(run(&one_stream(ev).client(), &request()).0.is_ok());
    // A call that comes with it runs, as with `stop`.
    let ev =
        vec![chunk(call_fragment(0, Some("a"), Some("codemode"), "{\"code\":\"1\"}"), Some("eos")), usage];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert_eq!((r.tool_uses.len(), r.stop_reason), (1, StopReason::EndTurn));
}

fn reported_cost(usage: Value) -> Option<f64> {
    let ev = vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage)];
    run(&one_stream(ev).client(), &request()).0.unwrap().reported_cost_usd
}

#[test]
fn an_openrouter_byok_call_costs_the_fee_plus_the_upstream_cost_as_draht_computes_it() {
    let base = |extra: Value| {
        let mut u = json!({"prompt_tokens": 5, "completion_tokens": 1});
        u.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        u
    };
    let details = |up: Value| json!({"upstream_inference_cost": up, "upstream_inference_prompt_cost": 0.6, "upstream_inference_completions_cost": 0.3});
    // draht's fixtures.
    assert_eq!(
        reported_cost(base(json!({"cost": 0, "is_byok": false, "cost_details": details(json!(0))}))),
        Some(0.0)
    );
    assert_eq!(
        reported_cost(base(json!({"cost": 0.1, "is_byok": true, "cost_details": details(json!(0.9))}))),
        Some(1.0)
    );
    let c = reported_cost(base(json!({"cost": 0.1, "is_byok": true, "cost_details": details(json!(null))})))
        .unwrap();
    assert!((c - 1.0).abs() < 1e-9, "{c}");
    // The fee can be 0: the call is the upstream cost.
    assert_eq!(
        reported_cost(base(json!({"cost": 0, "is_byok": true, "cost_details": details(json!(0.9))}))),
        Some(0.9)
    );
    // Accounting that cannot be completed is no cost, not the fee alone.
    assert_eq!(reported_cost(base(json!({"cost": 0.1, "is_byok": true, "cost_details": null}))), None);
    assert_eq!(reported_cost(base(json!({"cost": 0.1, "is_byok": true}))), None);
    assert_eq!(
        reported_cost(base(
            json!({"cost": 0.1, "is_byok": true, "cost_details": {"upstream_inference_cost": null}})
        )),
        None
    );
    // A call that is not BYOK, and a server that names no `is_byok`, charge the `cost`.
    assert_eq!(reported_cost(base(json!({"cost": 0.5, "is_byok": false}))), Some(0.5));
    assert_eq!(reported_cost(base(json!({"cost": 0.75}))), Some(0.75));
    // The pieces in separate chunks and in an HTTP error body count alike.
    let ev = vec![
        chunk(json!({"content": "x"}), Some("stop")),
        usage_chunk(json!({"prompt_tokens": 5, "completion_tokens": 1, "cost": 0.1, "is_byok": true})),
        usage_chunk(json!({"cost_details": details(json!(0.9))})),
    ];
    assert_eq!(run(&one_stream(ev).client(), &request()).0.unwrap().reported_cost_usd, Some(1.0));
    let body = json!({"error": {"message": "x", "code": 503}, "usage": base(json!({"cost": 0, "is_byok": true, "cost_details": details(json!(0.9))}))});
    let mock =
        Mock::start(vec![Reply::error(503, body), Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
    let r = run(&mock.client(), &request()).0.unwrap();
    assert_eq!(r.earlier_attempts[0].reported_cost_usd, Some(0.9));
}

#[test]
fn prompt_and_completion_details_together_never_exceed_the_total() {
    let bad = [
        json!({"total_tokens": 100, "prompt_tokens_details": {"cached_tokens": 80}, "completion_tokens_details": {"reasoning_tokens": 80}}),
        json!({"total_tokens": 150, "prompt_tokens": 100, "completion_tokens": 100, "prompt_tokens_details": {"cached_tokens": 90}, "completion_tokens_details": {"reasoning_tokens": 90}}),
    ];
    for usage in bad {
        // One chunk.
        let e = refused(vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage.clone())]);
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "sse {usage} {e:?}");
        // The two sides in chunks of their own.
        let (mut prompt, mut completion) = (usage.clone(), usage.clone());
        prompt.as_object_mut().unwrap().remove("completion_tokens_details");
        completion
            .as_object_mut()
            .unwrap()
            .retain(|k, _| k == "completion_tokens_details" || k == "total_tokens");
        let e = refused(vec![
            chunk(json!({"content": "x"}), Some("stop")),
            usage_chunk(prompt),
            usage_chunk(completion),
        ]);
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "split {usage} {e:?}");
        // An HTTP error body.
        let e = run(
            &Mock::start(vec![Reply::error(400, json!({"error": {"message": "x"}, "usage": usage.clone()}))])
                .client(),
            &request(),
        )
        .0
        .unwrap_err();
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "http {usage} {e:?}");
    }
    // What fits stays a bill.
    let ok = json!({"total_tokens": 100, "prompt_tokens": 90, "completion_tokens": 10, "prompt_tokens_details": {"cached_tokens": 80, "audio_tokens": 10}, "completion_tokens_details": {"reasoning_tokens": 10}});
    assert!(run(
        &one_stream(vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(ok)]).client(),
        &request()
    )
    .0
    .is_ok());
}

#[test]
fn a_signature_only_reasoning_text_is_normalised_to_empty_text() {
    let one = |d: Value| {
        let ev = vec![
            chunk(json!({"reasoning_details": [d]}), None),
            chunk(json!({"content": "ok"}), Some("stop")),
        ];
        run(&one_stream(ev).client(), &request()).0.unwrap().blocks[0]["details"].clone()
    };
    let want = json!([{"type": "reasoning.text", "text": "", "signature": "sha256:s", "format": "anthropic-claude-v1", "index": 0}]);
    assert_eq!(
        one(
            json!({"type": "reasoning.text", "text": null, "signature": "sha256:s", "format": "anthropic-claude-v1", "index": 0})
        ),
        want
    );
    assert_eq!(
        one(
            json!({"type": "reasoning.text", "signature": "sha256:s", "format": "anthropic-claude-v1", "index": 0})
        ),
        want
    );
}

// Round 17.

fn books(usage: Value) -> Option<u64> {
    let ev = vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage)];
    run(&one_stream(ev).client(), &request()).0.ok().map(|r| r.billing().budget_tokens().unwrap())
}

#[test]
fn details_that_overlap_are_each_bounded_by_their_own_side_and_never_summed() {
    // LiteLLM's published shape: text and cached tokens overlap (BerriAI/litellm#14849).
    let litellm = json!({"prompt_tokens": 262960, "completion_tokens": 1744, "total_tokens": 264704,
        "prompt_tokens_details": {"text_tokens": 262960, "cached_tokens": 257955}});
    assert_eq!(books(litellm), Some(264_704));
    // A cached prompt with audio in it (Azure caches input_audio).
    let audio = json!({"prompt_tokens": 1280, "completion_tokens": 20, "total_tokens": 1300,
        "prompt_tokens_details": {"cached_tokens": 1024, "audio_tokens": 800}});
    assert_eq!(books(audio), Some(1300));
    // Cached tokens beside cache writes, as OpenRouter reports them.
    let written = json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 50}});
    assert!(books(written).is_none());
    // A detail above its own side, and prompt and completion details that cannot both be true, are unknown.
    for usage in [
        json!({"total_tokens": 100, "prompt_tokens_details": {"cached_tokens": 80}, "completion_tokens_details": {"reasoning_tokens": 80}}),
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"audio_tokens": 500}}),
        json!({"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110, "prompt_tokens_details": {"cached_tokens": 90}, "completion_tokens_details": {"reasoning_tokens": 20}}),
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_cache_hit_tokens": 70, "prompt_cache_miss_tokens": 40}),
    ] {
        let e = refused(vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage.clone())]);
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{usage} {e:?}");
    }
}

#[test]
fn every_detail_count_is_validated_like_any_other_count() {
    for bad in [json!(100.5), json!("500"), json!(-1), json!(true), json!([1])] {
        for details in ["prompt_tokens_details", "completion_tokens_details"] {
            for key in ["audio_tokens", "text_tokens", "image_tokens", "accepted_prediction_tokens"] {
                let usage =
                    json!({"prompt_tokens": 1000, "completion_tokens": 1000, details: {key: bad.clone()}});
                let e =
                    refused(vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(usage.clone())]);
                assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{usage} {e:?}");
            }
        }
    }
}

#[test]
fn an_empty_completion_id_is_an_identity_like_any_other() {
    let with_id = |id: &str, delta: Value, finish: Option<&str>| {
        let mut c = chunk(delta, finish);
        c["id"] = json!(id);
        c
    };
    let call = |args: &str| call_fragment(0, Some("c"), Some("codemode"), args);
    let ev = vec![
        with_id("", call("{\"code\":\"return 4"), None),
        with_id("B", json!({"tool_calls": [{"index": 0, "function": {"arguments": "2\"}"}}]}), None),
        with_id("B", json!({}), Some("tool_calls")),
        {
            let mut u = usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5}));
            u["id"] = json!("B");
            u
        },
    ];
    let e = refused(ev);
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
    // One empty id throughout is one completion, and a content-free annotation with another id is not content.
    let ev = vec![
        with_id("", json!({"content": "a"}), None),
        with_id("", json!({"content": "b"}), Some("stop")),
        {
            let mut u = usage_chunk(json!({"prompt_tokens": 1, "completion_tokens": 1}));
            u["id"] = json!("");
            u
        },
    ];
    assert_eq!(run(&one_stream(ev).client(), &request()).0.unwrap().text, "ab");
}

#[test]
fn byok_accounting_is_completed_across_chunks_and_places_in_either_order() {
    let a = json!({"prompt_tokens": 5, "completion_tokens": 1, "cost": 0, "is_byok": true, "cost_details": {"upstream_inference_cost": 0}});
    let b = json!({"cost_details": {"upstream_inference_cost": null, "upstream_inference_prompt_cost": 0.6, "upstream_inference_completions_cost": 0.3}});
    for pair in [[a.clone(), b.clone()], [b.clone(), a.clone()]] {
        let ev = vec![
            chunk(json!({"content": "x"}), Some("stop")),
            usage_chunk(pair[0].clone()),
            usage_chunk(pair[1].clone()),
        ];
        let c = run(&one_stream(ev).client(), &request()).0.unwrap().reported_cost_usd.unwrap();
        assert!((c - 0.9).abs() < 1e-9, "{c}");
    }
    // The larger of the total and the sum of its parts, in one object, too.
    let both = json!({"prompt_tokens": 5, "completion_tokens": 1, "cost": 0.1, "is_byok": true, "cost_details": {"upstream_inference_cost": 0.2, "upstream_inference_prompt_cost": 0.6, "upstream_inference_completions_cost": 0.3}});
    let ev = vec![chunk(json!({"content": "x"}), Some("stop")), usage_chunk(both)];
    let c = run(&one_stream(ev).client(), &request()).0.unwrap().reported_cost_usd.unwrap();
    assert!((c - 1.0).abs() < 1e-9, "{c}");
    // An HTTP error body: the outer usage and the one inside the error.
    for (outer, inner) in [(a.clone(), b.clone()), (b, a)] {
        let body = json!({"error": {"message": "x", "code": 503, "usage": inner}, "usage": outer});
        let mock =
            Mock::start(vec![Reply::error(503, body), Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
        let r = run(&mock.client(), &request()).0.unwrap();
        let c = r.earlier_attempts[0].reported_cost_usd.unwrap();
        assert!((c - 0.9).abs() < 1e-9, "{c}");
    }
}

// Round 18.

/// Whether a call with these events (an answer, then the usage objects) ends with a bill nobody knows: a failed
/// call that carries no figure, or an answer whose figures are not known.
fn bill_is_unknown(usages: Vec<Value>) -> bool {
    let mut ev = vec![chunk(json!({"content": "x"}), Some("stop"))];
    ev.extend(usages.into_iter().map(usage_chunk));
    match run(&one_stream(ev).client(), &request()).0 {
        Ok(r) => r.billing().budget_tokens().is_none() && r.reported_cost_usd.is_none(),
        Err(e) => e.billing().is_some_and(|b| b.budget_tokens().is_none()),
    }
}

#[test]
fn only_recognised_counts_are_validated_and_what_else_a_server_sends_is_ignored() {
    // Qwen's cache report (https://www.alibabacloud.com/help/en/model-studio/partial-mode): a string beside the counts.
    let qwen = json!({"prompt_tokens": 60, "completion_tokens": 7, "total_tokens": 67,
        "prompt_tokens_details": {"cached_tokens": 30, "cache_type": "implicit"}});
    assert_eq!(books(qwen), Some(67));
    // Whatever type an unrecognised field has, and wherever it is.
    let other = json!({"prompt_tokens": 60, "completion_tokens": 7, "total_tokens": 67,
        "service_tier": "flex", "weird_tokens": -5, "nested": {"fraction": 1.5, "list": [1, "a"]},
        "prompt_tokens_details": {"cached_tokens": 30, "unknown_count": 1e9, "unknown_object": {"a": 1}},
        "completion_tokens_details": {"mystery": "x", "reasoning_tokens": 2}});
    assert_eq!(books(other), Some(67));
    // A recognised count that is no whole number is malformed at any level of nesting.
    for usage in [
        json!({"prompt_tokens": 60, "completion_tokens": 7, "extras": {"audio_tokens": "9"}}),
        json!({"prompt_tokens": 60, "completion_tokens": 7, "extras": [{"image_tokens": 1.5}]}),
        json!({"prompt_tokens": 60, "completion_tokens": 7, "prompt_tokens_details": {"deep": {"text_tokens": -1}}}),
        json!({"prompt_tokens": 60, "completion_tokens": 7, "completion_tokens_details": {"rejected_prediction_tokens": null, "accepted_prediction_tokens": "1"}}),
    ] {
        assert!(bill_is_unknown(vec![usage.clone()]), "{usage}");
    }
}

#[test]
fn an_object_in_a_count_field_is_malformed_and_never_hides_behind_a_valid_number() {
    let base = json!({"prompt_tokens": 60, "completion_tokens": 7});
    let hidden = |key: &str, details: &str, value: Value| {
        let mut u = base.clone();
        u[details] = json!({ key: value });
        u
    };
    for (details, key) in [
        ("prompt_tokens_details", "cached_tokens"),
        ("prompt_tokens_details", "audio_tokens"),
        ("completion_tokens_details", "reasoning_tokens"),
    ] {
        let object = hidden(key, details, json!({"a": 1}));
        let number = hidden(key, details, json!(3));
        // Alone, before a valid number, after it, and in the one chunk with another place that holds a number.
        assert!(bill_is_unknown(vec![object.clone()]), "{object}");
        assert!(bill_is_unknown(vec![object.clone(), number.clone()]), "{object} then {number}");
        assert!(bill_is_unknown(vec![number.clone(), object.clone()]), "{number} then {object}");
        let e = Mock::start(vec![Reply::error(
            400,
            json!({"error": {"message": "x", "usage": object}, "usage": number}),
        )]);
        let e = run(&e.client(), &request()).0.unwrap_err();
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "http {e:?}");
    }
    for object in [
        json!({"prompt_tokens": {"a": 1}, "completion_tokens": 7}),
        json!({"prompt_tokens": 60, "completion_tokens": {}}),
        json!({"prompt_tokens": 60, "completion_tokens": 7, "prompt_cache_hit_tokens": {"a": 1}}),
    ] {
        assert!(bill_is_unknown(vec![base.clone(), object.clone()]), "{object}");
    }
}

#[test]
fn only_the_documented_disjoint_groups_are_summed() {
    for usage in [
        // Cache hit, miss and reasoning: the first two fill the prompt, reasoning is a part of the completion.
        json!({"total_tokens": 100, "prompt_cache_hit_tokens": 55, "prompt_cache_miss_tokens": 45, "completion_tokens_details": {"reasoning_tokens": 45}}),
        // Predictions accepted and rejected are disjoint parts of the completion.
        json!({"prompt_tokens": 10, "completion_tokens": 5, "completion_tokens_details": {"accepted_prediction_tokens": 5, "rejected_prediction_tokens": 3}}),
        // Read, write and miss of one prompt.
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 50}}),
        json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_cache_hit_tokens": 60, "prompt_cache_miss_tokens": 30, "prompt_tokens_details": {"cache_write_tokens": 20}}),
        // The prompt group beside the largest completion detail, and the other way round.
        json!({"total_tokens": 100, "prompt_tokens_details": {"cached_tokens": 50, "cache_write_tokens": 30}, "completion_tokens_details": {"reasoning_tokens": 30}}),
        json!({"total_tokens": 100, "prompt_tokens_details": {"cached_tokens": 30}, "completion_tokens_details": {"accepted_prediction_tokens": 40, "rejected_prediction_tokens": 40}}),
    ] {
        assert!(bill_is_unknown(vec![usage.clone()]), "{usage}");
        // The same split over two chunks, and over the outer usage and the one inside an error body.
        let (mut first, mut second) = (usage.clone(), usage.clone());
        let keys: Vec<String> = usage.as_object().unwrap().keys().cloned().collect();
        let half = keys.len() / 2;
        first.as_object_mut().unwrap().retain(|k, _| keys[..half].contains(k));
        second.as_object_mut().unwrap().retain(|k, _| keys[half..].contains(k));
        assert!(bill_is_unknown(vec![first, second]), "split {usage}");
    }
    // What is not summed stays a bill: modalities overlap each other and the cache.
    for (usage, tokens) in [
        (
            json!({"prompt_tokens": 1280, "completion_tokens": 20, "total_tokens": 1300, "prompt_tokens_details": {"cached_tokens": 1024, "audio_tokens": 800}}),
            1300,
        ),
        (
            json!({"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110, "prompt_tokens_details": {"text_tokens": 100, "image_tokens": 60, "audio_tokens": 60, "cached_tokens": 40}, "completion_tokens_details": {"text_tokens": 10, "audio_tokens": 10, "reasoning_tokens": 10}}),
            110,
        ),
        (
            json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_cache_hit_tokens": 60, "prompt_cache_miss_tokens": 40}),
            105,
        ),
        (
            json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 40}}),
            105,
        ),
        (
            json!({"prompt_tokens": 10, "completion_tokens": 5, "completion_tokens_details": {"accepted_prediction_tokens": 3, "rejected_prediction_tokens": 2}}),
            15,
        ),
        (
            json!({"prompt_tokens": 262960, "completion_tokens": 1744, "total_tokens": 264704, "prompt_tokens_details": {"text_tokens": 262960, "cached_tokens": 257955}}),
            264_704,
        ),
    ] {
        assert_eq!(books(usage.clone()), Some(tokens), "{usage}");
    }
}

#[test]
fn a_byok_charge_that_is_only_partly_known_is_an_unknown_bill() {
    let call = json!({"prompt_tokens": 5, "completion_tokens": 1, "cost": 0.1, "is_byok": true});
    let with = |details: Value| {
        let mut u = call.clone();
        u["cost_details"] = details;
        u
    };
    let prompt = json!({"upstream_inference_prompt_cost": 0.6});
    let parts = json!({"upstream_inference_prompt_cost": 0.6, "upstream_inference_completions_cost": 0.3});
    let unknown = [
        with(json!({"upstream_inference_cost": 0})),
        with(json!({"upstream_inference_cost": null})),
        with(json!({"upstream_inference_cost": 0, "upstream_inference_prompt_cost": 0.6})),
        with(json!({"upstream_inference_cost": null, "upstream_inference_completions_cost": 0.3})),
        with(prompt.clone()),
    ];
    for usage in unknown {
        assert!(bill_is_unknown(vec![usage.clone()]), "{usage}");
        // A 503 whose body shows it billed an unknown amount: it is not retried for free.
        let body = json!({"error": {"message": "x", "code": 503}, "usage": usage});
        let mock =
            Mock::start(vec![Reply::error(503, body), Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
        let e = run(&mock.client(), &request()).0.unwrap_err();
        let billed = e.billing().expect("billed");
        assert!(billed.reported_cost_usd.is_none() && billed.budget_tokens().is_none(), "{usage} {e:?}");
        assert_eq!(mock.requests(), 1, "{usage}");
    }
    // A positive total stands alone; both parts stand alone; a total and the sum of the parts disagree: the larger.
    let cost = |details: Value| reported_cost(with(details)).map(|c| (c * 1e6).round() / 1e6);
    assert_eq!(cost(json!({"upstream_inference_cost": 0.9})), Some(1.0));
    assert_eq!(cost(parts.clone()), Some(1.0));
    assert_eq!(
        cost(
            json!({"upstream_inference_cost": 0, "upstream_inference_prompt_cost": 0.6, "upstream_inference_completions_cost": 0.3})
        ),
        Some(1.0)
    );
    assert_eq!(
        cost(
            json!({"upstream_inference_cost": 2.0, "upstream_inference_prompt_cost": 0.6, "upstream_inference_completions_cost": 0.3})
        ),
        Some(2.1)
    );
    // The pieces in chunks of their own, in either order, once the accounting is complete.
    let (a, b) = (with(json!({"upstream_inference_cost": 0})), json!({"cost_details": parts}));
    for pair in [vec![a.clone(), b.clone()], vec![b.clone(), a.clone()]] {
        assert!(!bill_is_unknown(pair), "complete");
    }
    // ... and a body in which the accounting is never completed.
    assert!(bill_is_unknown(vec![a, json!({"cost_details": prompt})]));
}

#[test]
fn deferred_tools_tokens_are_a_floor_for_the_total_and_validated_like_any_count() {
    let usage = |deferred: Value| json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15, "deferred_tools_details": {"total_tokens": deferred}});
    assert_eq!(books(usage(json!(400))), Some(400));
    assert_eq!(books(usage(json!(3))), Some(15));
    for bad in [json!(1.5), json!("9"), json!(-1), json!({"a": 1})] {
        assert!(bill_is_unknown(vec![usage(bad.clone())]), "{bad}");
    }
}

// Round 19.

#[test]
fn review_vllm_reasoning_is_assembled_and_replayed_under_its_own_name() {
    // vLLM renamed `reasoning_content` to `reasoning` and documents sending it back with the tool calls.
    let ev = vec![
        chunk(json!({"reasoning": "think "}), None),
        chunk(json!({"reasoning": "hard"}), None),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "codemode", "arguments": "{\"code\":\"return 1\"}"}}]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert!(r.blocks.contains(&json!({"type": "reasoning", "text": "think hard"})), "{:?}", r.blocks);
    let replay = |blocks: Vec<Value>| {
        let mut req = request();
        req.messages.push(Message::Assistant { blocks });
        req.messages.push(Message::ToolResult {
            tool_use_id: "c1".into(),
            content: "1".into(),
            is_error: false,
            cache: false,
        });
        let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
        run(&mock.client(), &req).0.unwrap();
        mock.nth(0).1["messages"][1].clone()
    };
    let assistant = replay(r.blocks.clone());
    assert_eq!(assistant["reasoning"], "think hard");
    assert!(assistant.get("reasoning_content").is_none(), "{assistant}");
    // One stream with both fields: each goes back under its own name, never merged.
    let ev = vec![
        chunk(json!({"reasoning": "a", "reasoning_content": "b"}), None),
        chunk(json!({"reasoning": "c", "reasoning_content": "d", "content": "x"}), Some("stop")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let both = run(&one_stream(ev).client(), &request()).0.unwrap();
    let assistant = replay(both.blocks);
    assert_eq!(
        (assistant["reasoning"].as_str(), assistant["reasoning_content"].as_str()),
        (Some("ac"), Some("bd"))
    );
    // OpenRouter's reasoning text is a summary of its `reasoning_details`, which are what it wants back.
    let ev = vec![
        chunk(
            json!({"reasoning": "summary", "reasoning_details": [{"type": "reasoning.text", "text": "t", "index": 0}]}),
            None,
        ),
        chunk(json!({"content": "x"}), Some("stop")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let routed = run(&one_stream(ev).client(), &request()).0.unwrap();
    let assistant = replay(routed.blocks);
    assert!(
        assistant.get("reasoning").is_none() && assistant.get("reasoning_details").is_some(),
        "{assistant}"
    );
}

#[test]
fn a_credential_split_across_reasoning_chunks_is_whole_in_the_assembled_block() {
    let ev = vec![
        chunk(json!({"reasoning": "my key is sk-dummy-split"}), None),
        chunk(json!({"reasoning": "-key-0123456789"}), None),
        chunk(json!({"content": "x"}), Some("stop")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert!(
        r.blocks.contains(&json!({"type": "reasoning", "text": "my key is sk-dummy-split-key-0123456789"})),
        "{:?}",
        r.blocks
    );
}

// Round 20.

#[test]
fn reasoning_beside_reasoning_details_is_assembled_for_the_credential_scan_but_not_replayed() {
    let ev = vec![
        chunk(
            json!({"reasoning": "my key is sk-dummy-split", "reasoning_details": [{"type": "reasoning.text", "text": "t", "index": 0}]}),
            None,
        ),
        chunk(json!({"reasoning": "-key-0123456789"}), None),
        chunk(json!({"content": "x"}), Some("stop")),
        usage_chunk(json!({"prompt_tokens": 10, "completion_tokens": 5})),
    ];
    let r = run(&one_stream(ev).client(), &request()).0.unwrap();
    assert!(
        r.blocks.contains(&json!({"type": "reasoning", "text": "my key is sk-dummy-split-key-0123456789"})),
        "{:?}",
        r.blocks
    );
    let mut req = request();
    req.messages.push(Message::Assistant { blocks: r.blocks });
    let mock = Mock::start(vec![Reply::sse(vec![data(&text_stream(&["x"])), done()])]);
    run(&mock.client(), &req).0.unwrap();
    let assistant = &mock.nth(0).1["messages"][1];
    assert!(
        assistant.get("reasoning").is_none() && assistant.get("reasoning_details").is_some(),
        "{assistant}"
    );
}

#[path = "openai/followups.rs"]
mod followups;
