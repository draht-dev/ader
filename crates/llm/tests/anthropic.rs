//! End-to-end tests against a canned HTTP server on localhost. No network, no real API.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ader_llm::{
    cost_usd, Anthropic, Auth, CacheTtl, LlmError, Message, Provider, Request, StopReason, StreamEvent,
    SystemBlock, Tool, Usage,
};
use serde_json::{json, Value};

const KEY: &str = "sk-ant-SECRET-key-123";
const TOKEN: &str = "oauth-SECRET-token-456";

struct Recorded {
    headers: HashMap<String, String>,
    body: Value,
    /// The request body exactly as it went over the wire.
    raw: Vec<u8>,
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    chunks: Vec<Vec<u8>>,
    /// Keep the connection open this long after the last chunk.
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
    fn error(status: u16, kind: &str, message: &str) -> Self {
        let body = json!({"type": "error", "error": {"type": kind, "message": message}});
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
    /// Serves one reply per connection, in order. Further connections are recorded (so a
    /// surplus attempt shows up in `requests()`) and dropped without a reply.
    fn start(replies: Vec<Reply>) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            for reply in replies {
                let Some(mut conn) = accept_until(&listener, &stop2) else { return };
                let rec = read_request(&mut conn);
                seen2.lock().unwrap().push(rec);
                let _ = write_reply(&mut conn, &reply);
            }
            while let Some(mut conn) = accept_until(&listener, &stop2) {
                if let Some(rec) = try_read_request(&mut conn) {
                    seen2.lock().unwrap().push(rec);
                }
            }
        });
        Mock { url, seen, stop }
    }

    fn client(&self, auth: Auth) -> Anthropic {
        Anthropic::new_without_proxy(self.url.clone(), auth).with_retry_backoff(Duration::from_millis(5))
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn first(&self) -> (HashMap<String, String>, Value) {
        let seen = self.seen.lock().unwrap();
        (seen[0].headers.clone(), seen[0].body.clone())
    }
}

fn read_request(conn: &mut TcpStream) -> Recorded {
    try_read_request(conn).unwrap()
}

fn try_read_request(conn: &mut TcpStream) -> Option<Recorded> {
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

fn sse(events: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for e in events {
        // A fixture may have no type, or a type that is no string.
        let name = e["type"].as_str().unwrap_or("untyped");
        out.push_str(&format!("event: {name}\ndata: {e}\n\n"));
    }
    out.into_bytes()
}

fn message_start(usage: Value) -> Value {
    json!({"type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [], "usage": usage}})
}

fn text_stream(parts: &[&str]) -> Vec<Value> {
    let mut ev = vec![
        message_start(json!({"input_tokens": 10, "output_tokens": 1})),
        json!({"type": "ping"}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ];
    for p in parts {
        ev.push(json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": p}}));
    }
    ev.push(json!({"type": "content_block_stop", "index": 0}));
    ev.push(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
        "usage": {"output_tokens": 7}}));
    ev.push(json!({"type": "message_stop"}));
    ev
}

fn tool_stream(fragments: &[&str], stop_reason: &str, close_block: bool) -> Vec<Value> {
    let mut ev = vec![
        message_start(json!({"input_tokens": 5, "output_tokens": 1})),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block":
            {"type": "tool_use", "id": "toolu_1", "name": "codemode", "input": {}}}),
    ];
    for f in fragments {
        ev.push(json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": f}}));
    }
    if close_block {
        ev.push(json!({"type": "content_block_stop", "index": 1}));
    }
    ev.push(json!({"type": "message_delta", "delta": {"stop_reason": stop_reason},
        "usage": {"output_tokens": 20}}));
    ev.push(json!({"type": "message_stop"}));
    ev
}

fn request() -> Request {
    Request {
        model: "claude-haiku-5-5".into(),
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

fn run(client: &Anthropic, req: &Request) -> (Result<ader_llm::Response, LlmError>, Vec<String>) {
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

fn api_key() -> Auth {
    Auth::ApiKey(KEY.into())
}

#[test]
fn request_body_shape() {
    let thinking = json!({"type": "thinking", "thinking": "hmm \"quoted\" é", "signature": "EqQB/abc=="});
    let tool_use = json!({"type": "tool_use", "id": "toolu_9", "name": "codemode", "input": {"z": 1, "a": [1, 2.5, null]}});
    let mut req = request();
    req.system = vec![
        SystemBlock { text: "stable".into(), cache: true },
        SystemBlock { text: "volatile".into(), cache: false },
    ];
    req.messages = vec![
        Message::User { text: "go".into(), cache: false },
        Message::Assistant { blocks: vec![thinking.clone(), tool_use.clone()] },
        Message::ToolResult {
            tool_use_id: "toolu_9".into(),
            content: "out".into(),
            is_error: false,
            cache: false,
        },
        Message::ToolResult {
            tool_use_id: "toolu_10".into(),
            content: "boom".into(),
            is_error: true,
            cache: true,
        },
    ];
    let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    run(&mock.client(api_key()), &req).0.unwrap();
    let (_, body) = mock.first();

    assert_eq!(body["model"], "claude-haiku-5-5");
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_tokens"], 1024);
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["name"], "codemode");
    // Mock URL is not the real API, so no eager_input_streaming.
    assert!(body["tools"][0].get("eager_input_streaming").is_none());
    for absent in ["temperature", "top_p", "top_k", "thinking", "tool_choice", "output_config"] {
        assert!(body.get(absent).is_none(), "{absent} must not be sent");
    }
    // cache_control exactly on the flagged system block and the flagged tool result.
    assert_eq!(body["system"][0]["cache_control"], json!({"type": "ephemeral"}));
    assert!(body["system"][1].get("cache_control").is_none());
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3, "consecutive tool results share one user message");
    assert!(msgs[0]["content"][0].get("cache_control").is_none());
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["content"], json!([thinking, tool_use]));
    assert_eq!(msgs[2]["role"], "user");
    let results = msgs[2]["content"].as_array().unwrap();
    assert!(results[0].get("cache_control").is_none());
    assert!(results[0].get("is_error").is_none());
    assert_eq!(results[1]["is_error"], true);
    assert_eq!(results[1]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body.to_string().matches("cache_control").count(), 2);
}

#[test]
fn an_hour_of_cache_is_asked_for_on_every_breakpoint() {
    let mut req = request();
    req.system = vec![SystemBlock { text: "stable".into(), cache: true }];
    req.messages = vec![Message::User { text: "go".into(), cache: true }];
    let mut sent = Vec::new();
    for ttl in [CacheTtl::FiveMinutes, CacheTtl::OneHour] {
        req.cache_ttl = ttl;
        let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["x"]))])]);
        run(&mock.client(api_key()), &req).0.unwrap();
        let body = mock.first().1;
        let marks =
            [&body["system"][0], &body["messages"][0]["content"][0]].map(|b| b["cache_control"].clone());
        assert_eq!(marks[0], marks[1]);
        sent.push(marks[0].clone());
    }
    assert_eq!(sent, [json!({"type": "ephemeral"}), json!({"type": "ephemeral", "ttl": "1h"})]);
}

#[test]
fn effort_is_sent_only_when_set() {
    let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    let mut req = request();
    req.effort = Some("high".into());
    run(&mock.client(api_key()), &req).0.unwrap();
    assert_eq!(mock.first().1["output_config"], json!({"effort": "high"}));
}

#[test]
fn api_key_headers() {
    let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    run(&mock.client(api_key()), &request()).0.unwrap();
    let (h, _) = mock.first();
    assert_eq!(h["x-api-key"], KEY);
    assert!(!h.contains_key("authorization"));
    assert_eq!(h["anthropic-version"], "2026-10-21");
    assert_eq!(h["content-type"], "application/json");
}

#[test]
fn bearer_token_headers() {
    let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    run(&mock.client(Auth::BearerToken(TOKEN.into())), &request()).0.unwrap();
    let (h, _) = mock.first();
    assert_eq!(h["authorization"], format!("Bearer {TOKEN}"));
    assert!(!h.contains_key("x-api-key"));
    assert_eq!(h["anthropic-version"], "2026-10-21");
}

#[test]
fn streamed_text_response() {
    let chunks = vec![sse(&text_stream(&["Hel", "lo ", "wörld"]))];
    let mock = Mock::start(vec![Reply::sse(chunks)]);
    let (r, events) = run(&mock.client(api_key()), &request());
    let r = r.unwrap();
    assert_eq!(r.text, "Hello wörld");
    assert_eq!(r.id, "msg_1");
    assert_eq!(r.model, "claude-haiku-5-5");
    assert_eq!(r.stop_reason, StopReason::EndTurn);
    assert!(r.tool_uses.is_empty());
    assert_eq!(r.blocks, vec![json!({"type": "text", "text": "Hello wörld"})]);
    assert_eq!(events, ["text:Hel", "text:lo ", "text:wörld"]);
    // output_tokens: later value (message_delta) wins.
    assert_eq!(r.usage, Usage { input: 10, output: 7, cache_read: 0, cache_write: 0 });
}

#[test]
fn tool_call_with_input_split_mid_string() {
    let frags = ["", "{\"code\": \"con", "sole.log(\\\"a", "\\nb\\\")\", \"n\":", " 3}"];
    let mock = Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&frags, "tool_use", true))])]);
    let (r, events) = run(&mock.client(api_key()), &request());
    let r = r.unwrap();
    assert_eq!(r.stop_reason, StopReason::ToolUse);
    assert_eq!(r.text, "ok");
    assert_eq!(r.tool_uses.len(), 1);
    assert_eq!(r.tool_uses[0].id, "toolu_1");
    assert_eq!(r.tool_uses[0].name, "codemode");
    assert_eq!(r.tool_uses[0].input, json!({"code": "console.log(\"a\nb\")", "n": 3}));
    // The replayable block carries the assembled input.
    assert_eq!(r.blocks[1]["input"], r.tool_uses[0].input);
    assert_eq!(events[0], "text:ok");
    assert_eq!(events[1], "start:codemode");
    assert_eq!(events[2..].concat(), format!("input:{}", frags.join("input:")));
}

#[test]
fn tool_call_without_arguments_gets_empty_object() {
    let mock = Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&[""], "tool_use", true))])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.tool_uses[0].input, json!({}));
}

#[test]
fn sse_split_into_tiny_chunks() {
    let frags = ["{\"code\": \"é😀", "x\"}"];
    let bytes = sse(&tool_stream(&frags, "tool_use", true));
    let chunks: Vec<Vec<u8>> = bytes.chunks(3).map(<[u8]>::to_vec).collect();
    let mock = Mock::start(vec![Reply::sse(chunks)]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.tool_uses[0].input, json!({"code": "é😀x"}));
}

#[test]
fn unknown_events_and_deltas_are_ignored() {
    let mut ev = text_stream(&["a"]);
    ev.insert(2, json!({"type": "future_event", "x": 1}));
    ev.insert(4, json!({"type": "content_block_delta", "index": 0, "delta": {"type": "future_delta"}}));
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    assert_eq!(run(&mock.client(api_key()), &request()).0.unwrap().text, "a");
}

#[test]
fn thinking_block_is_assembled_and_replayable() {
    let ev = vec![
        message_start(json!({"input_tokens": 1, "output_tokens": 1})),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "let me "}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "think"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG=="}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "redacted_thinking", "data": "opaque"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        json!({"type": "message_stop"}),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)]), Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    let client = mock.client(api_key());
    let r = run(&client, &request()).0.unwrap();
    assert_eq!(
        r.blocks,
        vec![
            json!({"type": "thinking", "thinking": "let me think", "signature": "SIG=="}),
            json!({"type": "redacted_thinking", "data": "opaque"}),
        ]
    );
    // Replaying the response blocks sends them unchanged.
    let mut req = request();
    req.messages.push(Message::Assistant { blocks: r.blocks.clone() });
    run(&client, &req).0.unwrap();
    let sent = mock.seen.lock().unwrap()[1].body.clone();
    assert_eq!(sent["messages"][1]["content"], json!(r.blocks));
}

#[test]
fn usage_with_cache_tokens() {
    let ev = vec![
        message_start(json!({"input_tokens": 12, "output_tokens": 1,
            "cache_read_input_tokens": 300, "cache_creation_input_tokens": 40})),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 9}}),
        json!({"type": "message_stop"}),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.usage, Usage { input: 12, output: 9, cache_read: 300, cache_write: 40 });
}

#[test]
fn refusal_is_a_normal_response_without_tools() {
    let mut ev = tool_stream(&["{\"co"], "refusal", false);
    ev.retain(|e| e["type"] != "content_block_stop" || e["index"] != 1);
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    // A refusal can cut a tool input off mid-way: still a normal response, tool dropped.
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.stop_reason, StopReason::Refusal);
    assert!(r.tool_uses.is_empty());
    assert_eq!(r.blocks, vec![json!({"type": "text", "text": "ok"})]);

    let ev = vec![
        message_start(json!({"input_tokens": 1, "output_tokens": 1})),
        json!({"type": "message_delta", "delta": {"stop_reason": "refusal"}, "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.stop_reason, StopReason::Refusal);
    assert!(r.tool_uses.is_empty());
}

#[test]
fn refusal_after_a_closed_tool_use_drops_the_block() {
    // Tool block completed (content_block_stop seen), then the refusal arrives.
    let ev = tool_stream(&["{\"code\": \"1\"}"], "refusal", true);
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.stop_reason, StopReason::Refusal);
    assert!(r.tool_uses.is_empty());
    assert_eq!(r.blocks, vec![json!({"type": "text", "text": "ok"})]);
}

#[test]
fn invalid_tool_json_is_returned_marked_invalid() {
    let raw = "{\"code\": \"unterminated";
    let mock = Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&[raw], "tool_use", true))])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.stop_reason, StopReason::ToolUse);
    assert_eq!(r.tool_uses.len(), 1);
    let t = &r.tool_uses[0];
    assert_eq!((t.id.as_str(), t.name.as_str()), ("toolu_1", "codemode"));
    assert_eq!(t.input, json!({}));
    let reason = t.invalid.as_deref().unwrap();
    assert!(reason.contains("not valid JSON") && reason.contains(raw), "{reason}");
    // The replayable block is a valid tool_use with the placeholder input.
    assert_eq!(r.blocks[1]["input"], json!({}));
    assert_eq!(r.usage, Usage { input: 5, output: 20, cache_read: 0, cache_write: 0 });
}

#[test]
fn non_object_tool_input_is_returned_marked_invalid() {
    for raw in ["[1,2]", "\"str\"", "42", "null"] {
        let mock = Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&[raw], "tool_use", true))])]);
        let r = run(&mock.client(api_key()), &request()).0.unwrap();
        let t = &r.tool_uses[0];
        let reason = t.invalid.as_deref().unwrap_or_else(|| panic!("{raw} accepted"));
        assert!(reason.contains("not a JSON object") && reason.contains(raw), "{reason}");
        assert_eq!(t.input, json!({}));
        assert_eq!(r.blocks[1]["input"], json!({}));
    }
}

#[test]
fn valid_tool_input_is_not_marked_invalid() {
    let mock =
        Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&["{\"code\": \"1\"}"], "tool_use", true))])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.tool_uses[0].invalid, None);
}

#[test]
fn max_tokens_with_open_tool_input_is_an_error_with_usage() {
    let mock =
        Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&["{\"code\": \"abc"], "max_tokens", false))])]);
    let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::ToolInput(_)), "{e:?}");
    assert_eq!(e.usage(), Some(&Usage { input: 5, output: 20, cache_read: 0, cache_write: 0 }));
}

#[test]
fn max_tokens_after_a_closed_tool_block_is_still_an_error_with_usage() {
    // A truncated input can happen to be valid JSON; the turn must not run its tool.
    let mock =
        Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&["{\"code\": \"1\"}"], "max_tokens", true))])]);
    let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::ToolInput(_)), "{e:?}");
    assert_eq!(e.usage(), Some(&Usage { input: 5, output: 20, cache_read: 0, cache_write: 0 }));
}

#[test]
fn max_tokens_with_invalid_tool_input_stays_an_error() {
    let mock =
        Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&["{\"code\": \"ab"], "max_tokens", true))])]);
    let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::ToolInput(_)), "{e:?}");
    assert!(e.usage().is_some());
}

#[test]
fn max_tokens_without_tools_is_a_normal_response() {
    let mut ev = text_stream(&["cut"]);
    let n = ev.len();
    ev[n - 2]["delta"]["stop_reason"] = json!("max_tokens");
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.stop_reason, StopReason::MaxTokens);
    assert_eq!(r.text, "cut");
}

#[test]
fn unauthorized_is_not_retried() {
    let mock = Mock::start(vec![Reply::error(401, "authentication_error", "invalid x-api-key")]);
    let r = run(&mock.client(api_key()), &request()).0;
    assert_eq!(r, Err(LlmError::Auth("invalid x-api-key; check the key in ANTHROPIC_API_KEY".into())));
    assert_eq!(mock.requests(), 1);
}

#[test]
fn rate_limit_is_retried_honouring_retry_after() {
    let mock = Mock::start(vec![
        Reply::error(429, "rate_limit_error", "slow down").with_header("retry-after", "1"),
        Reply::sse(vec![sse(&text_stream(&["done"]))]),
    ]);
    let started = std::time::Instant::now();
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.text, "done");
    assert_eq!(mock.requests(), 2);
    // The 5ms test backoff would be far shorter; the header must have been honoured.
    assert!(started.elapsed() >= Duration::from_secs(1));
}

#[test]
fn rate_limit_gives_up_after_two_retries() {
    let replies =
        (0..3).map(|_| Reply::error(429, "rate_limit_error", "no").with_header("retry-after", "0")).collect();
    let mock = Mock::start(replies);
    let r = run(&mock.client(api_key()), &request()).0;
    let message = "no (3 attempts)".to_owned();
    assert_eq!(r, Err(LlmError::RateLimited { retry_after: Some(Duration::ZERO), message }));
    assert_eq!(mock.requests(), 3);
}

#[test]
fn overloaded_is_retried_then_reported() {
    let replies = (0..3).map(|_| Reply::error(529, "overloaded_error", "Overloaded")).collect();
    let mock = Mock::start(replies);
    let r = run(&mock.client(api_key()), &request()).0;
    assert_eq!(r, Err(LlmError::Overloaded { status: 529 }));
    assert_eq!(mock.requests(), 3);
}

#[test]
fn server_error_is_retried_then_succeeds() {
    let mock = Mock::start(vec![
        Reply::error(500, "api_error", "oops"),
        Reply::sse(vec![sse(&text_stream(&["fine"]))]),
    ]);
    assert_eq!(run(&mock.client(api_key()), &request()).0.unwrap().text, "fine");
    assert_eq!(mock.requests(), 2);
}

#[test]
fn bad_request_carries_the_api_message() {
    let msg = "max_tokens: must be greater than 0";
    let mock = Mock::start(vec![Reply::error(400, "invalid_request_error", msg)]);
    let r = run(&mock.client(api_key()), &request()).0;
    assert_eq!(r, Err(LlmError::InvalidRequest(msg.into())));
    assert_eq!(mock.requests(), 1);
}

#[test]
fn other_status_becomes_api_error() {
    let mock = Mock::start(vec![Reply::error(404, "not_found_error", "model: nope")]);
    let r = run(&mock.client(api_key()), &request()).0;
    let message = "model: nope; check `--model`, or `use` under [model] in ader.toml".into();
    assert_eq!(r, Err(LlmError::Api { status: 404, kind: "not_found_error".into(), message }));
}

#[test]
fn connection_refused_is_a_network_error_after_retries() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let client = Anthropic::new_without_proxy(format!("http://127.0.0.1:{port}"), api_key())
        .with_retry_backoff(Duration::from_millis(1));
    let r = run(&client, &request()).0;
    assert!(matches!(r, Err(LlmError::Network(_))), "{r:?}");
}

#[test]
fn error_event_mid_stream() {
    let mut ev = text_stream(&["par"]);
    ev.truncate(4);
    ev.push(json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}));
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    let (r, events) = run(&mock.client(api_key()), &request());
    let e = r.unwrap_err();
    assert_eq!(e.kind(), &LlmError::Stream("overloaded_error: Overloaded".into()));
    assert_eq!(e.usage(), Some(&Usage { input: 10, output: 1, cache_read: 0, cache_write: 0 }));
    assert_eq!(events, ["text:par"]);
    assert_eq!(mock.requests(), 1, "no retry once output was delivered");
}

#[test]
fn error_event_before_any_output_is_retried() {
    let first = vec![
        message_start(json!({"input_tokens": 1, "output_tokens": 1})),
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![sse(&first)]), Reply::sse(vec![sse(&text_stream(&["ok"]))])]);
    assert_eq!(run(&mock.client(api_key()), &request()).0.unwrap().text, "ok");
    assert_eq!(mock.requests(), 2);
}

#[test]
fn connection_closed_mid_stream() {
    let mut bytes = sse(&text_stream(&["abc", "def"]));
    // Cut in the middle of the second delta event.
    let cut = String::from_utf8_lossy(&bytes).find("def").unwrap();
    bytes.truncate(cut);
    let mock = Mock::start(vec![Reply::sse(vec![bytes])]);
    let (r, events) = run(&mock.client(api_key()), &request());
    assert!(matches!(r.as_ref().unwrap_err().kind(), LlmError::Stream(_)), "{r:?}");
    assert!(r.unwrap_err().usage().is_some());
    assert_eq!(events, ["text:abc"]);
    assert_eq!(mock.requests(), 1);
}

#[test]
fn cancellation_between_events() {
    let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["a", "b", "c"]))])]);
    let cancel = AtomicBool::new(false);
    let mut seen = Vec::new();
    let r = mock.client(api_key()).send(&request(), &cancel, &mut |e| {
        if let StreamEvent::TextDelta(t) = e {
            seen.push(t.to_owned());
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
    assert_eq!(seen, ["a"], "no event after the flag was set");
}

#[test]
fn cancelled_before_sending_makes_no_request() {
    let mock = Mock::start(vec![]);
    let cancel = AtomicBool::new(true);
    let r = mock.client(api_key()).send(&request(), &cancel, &mut |_| {});
    assert_eq!(r, Err(LlmError::Cancelled));
    assert_eq!(mock.requests(), 0);
}

#[test]
fn no_credential_in_debug_output() {
    let client = Anthropic::new_without_proxy("http://127.0.0.1:1".into(), api_key());
    let bearer = Anthropic::new_without_proxy("http://127.0.0.1:1".into(), Auth::BearerToken(TOKEN.into()));
    let mut out = vec![
        format!("{client:?}"),
        format!("{bearer:?}"),
        format!("{:?}", api_key()),
        format!("{:?}", Auth::BearerToken(TOKEN.into())),
    ];
    // Errors from real failing calls, including ones that echo the server's message.
    let mock = Mock::start(vec![Reply::error(401, "authentication_error", "invalid x-api-key")]);
    out.push(format!("{:?}", run(&mock.client(api_key()), &request()).0));
    let dead = Anthropic::new_without_proxy("http://127.0.0.1:1".into(), api_key())
        .with_retry_backoff(Duration::from_millis(1));
    let err = run(&dead, &request()).0.unwrap_err();
    out.push(format!("{err:?} {err}"));
    out.push(format!("{:?} {}", LlmError::MissingCredentials, LlmError::MissingCredentials));
    for s in out {
        assert!(!s.contains("SECRET"), "credential leaked: {s}");
    }
}

#[test]
fn cost_values() {
    let u = Usage { input: 1_000_000, output: 1_000_000, cache_read: 1_000_000, cache_write: 1_000_000 };
    let close = |a: Option<f64>, b: f64| (a.unwrap() - b).abs() < 1e-9;
    // haiku, 3M prompt tokens so the >100K tier: 0.50 + 2.50 + read 0.05 (0.1x input) + write 0.625
    assert!(close(cost_usd("claude-haiku-5-5", &u), 3.675));
    // input + output + read (0.1x input unless listed) + write (1.25x input)
    for (model, dollars) in [
        ("claude-haiku-4-5", 1.0 + 5.0 + 0.1 + 1.25),
        ("claude-sonnet-5-6", 2.0 + 10.0 + 0.1 + 2.5),
        ("claude-sonnet-5-5", 2.0 + 10.0 + 0.1 + 2.5),
        ("claude-sonnet-5", 2.0 + 10.0 + 0.2 + 2.5),
        ("claude-sonnet-4-6", 3.0 + 15.0 + 0.3 + 3.75),
        ("claude-opus-5-6", 4.0 + 20.0 + 0.2 + 5.0),
        ("claude-opus-5-5", 4.0 + 20.0 + 0.2 + 5.0),
        ("claude-opus-5", 5.0 + 25.0 + 0.5 + 6.25),
        ("claude-opus-4-8", 5.0 + 25.0 + 0.5 + 6.25),
        ("claude-opus-4-7", 5.0 + 25.0 + 0.5 + 6.25),
        ("claude-opus-4-6", 5.0 + 25.0 + 0.5 + 6.25),
        ("claude-fable-5-2", 8.0 + 40.0 + 0.2 + 10.0),
        ("claude-fable-5-1", 10.0 + 50.0 + 0.25 + 12.5),
        ("claude-fable-5", 10.0 + 50.0 + 1.0 + 12.5),
    ] {
        assert!(close(cost_usd(model, &u), dollars), "{model}");
    }
    assert!(close(
        cost_usd("claude-sonnet-5-5", &Usage { input: 500, output: 100, ..Usage::default() }),
        0.002
    ));
    assert_eq!(cost_usd("claude-unknown", &u), None);
    assert_eq!(cost_usd("claude-haiku-5-5-20260101", &u), None);
}

#[test]
fn cost_haiku_above_100k_prompt_tokens_uses_the_higher_tier() {
    let close = |a: Option<f64>, b: f64| (a.unwrap() - b).abs() < 1e-9;
    let at = |input, cache_read, cache_write| Usage { input, output: 1_000_000, cache_read, cache_write };
    // 100_000 prompt tokens exactly is still the low tier: 0.1 + 0.5.
    assert!(close(cost_usd("claude-haiku-5-5", &at(100_000, 0, 0)), 0.01 + 0.50));
    // 100_001 flips the whole call to $0.50 / $2.50.
    assert!(close(cost_usd("claude-haiku-5-5", &at(100_001, 0, 0)), 100_001.0 * 0.5e-6 + 2.50));
    // The prompt is input + cache read + cache write; read 0.1x, write 1.25x of the tier's input price.
    let u = at(10, 89_990, 10_000);
    assert!(close(
        cost_usd("claude-haiku-5-5", &u),
        10.0 * 0.1e-6 + 89_990.0 * 0.01e-6 + 10_000.0 * 0.125e-6 + 0.5
    ));
    let u = at(10, 89_990, 10_001);
    assert!(close(
        cost_usd("claude-haiku-5-5", &u),
        10.0 * 0.5e-6 + 89_990.0 * 0.05e-6 + 10_001.0 * 0.625e-6 + 2.5
    ));
    // Other models have a single tier.
    assert!(close(cost_usd("claude-sonnet-5-5", &at(200_000, 0, 0)), 0.4 + 10.0));
    // Sums of huge network-supplied counts must not overflow.
    let huge = Usage { input: u64::MAX, output: 0, cache_read: u64::MAX, cache_write: u64::MAX };
    assert!(cost_usd("claude-haiku-5-5", &huge).unwrap().is_finite());
}

#[test]
fn more_than_four_cache_breakpoints_is_rejected_locally() {
    let mock = Mock::start(vec![]);
    let mut req = request();
    req.system =
        vec![SystemBlock { text: "a".into(), cache: true }, SystemBlock { text: "b".into(), cache: true }];
    req.messages = vec![
        Message::User { text: "x".into(), cache: true },
        Message::ToolResult { tool_use_id: "t".into(), content: "c".into(), is_error: false, cache: true },
        Message::User { text: "y".into(), cache: true },
    ];
    let e = run(&mock.client(api_key()), &req).0.unwrap_err();
    assert!(matches!(&e, LlmError::InvalidRequest(m) if m.contains("cache breakpoints")), "{e:?}");
    assert_eq!(mock.requests(), 0);
    // Exactly four is fine.
    req.messages.pop();
    let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    run(&mock.client(api_key()), &req).0.unwrap();
}

#[test]
fn empty_user_text_is_rejected_locally() {
    for text in ["", "  \n\t"] {
        let mock = Mock::start(vec![]);
        let mut req = request();
        req.messages.push(Message::User { text: text.into(), cache: false });
        let e = run(&mock.client(api_key()), &req).0.unwrap_err();
        assert!(matches!(&e, LlmError::InvalidRequest(m) if m.contains("empty")), "{e:?}");
        assert_eq!(mock.requests(), 0);
    }
}

/// A 429 whose `retry-after` is far beyond `Duration`'s range used to panic.
#[test]
fn huge_retry_after_does_not_panic_and_is_clamped() {
    let mock =
        Mock::start(vec![Reply::error(429, "rate_limit_error", "slow").with_header("retry-after", "1e20")]);
    let client = mock.client(api_key());
    let cancel = AtomicBool::new(false);
    let r = thread::scope(|s| {
        s.spawn(|| {
            thread::sleep(Duration::from_millis(300));
            cancel.store(true, Ordering::Relaxed);
        });
        client.send(&request(), &cancel, &mut |_| {})
    });
    // Waiting out the (clamped) retry-after was interrupted by cancel, after one attempt.
    assert_eq!(r, Err(LlmError::Cancelled));
    assert_eq!(mock.requests(), 1);
}

#[test]
fn retry_after_is_honoured_on_529() {
    let mock = Mock::start(vec![
        Reply::error(529, "overloaded_error", "Overloaded").with_header("retry-after", "0.4"),
        Reply::sse(vec![sse(&text_stream(&["done"]))]),
    ]);
    let started = std::time::Instant::now();
    assert_eq!(run(&mock.client(api_key()), &request()).0.unwrap().text, "done");
    assert_eq!(mock.requests(), 2);
    assert!(started.elapsed() >= Duration::from_millis(400), "{:?}", started.elapsed());
}

#[test]
fn retry_after_is_honoured_on_5xx() {
    let mock = Mock::start(vec![
        Reply::error(503, "api_error", "unavailable").with_header("retry-after", "0.4"),
        Reply::sse(vec![sse(&text_stream(&["done"]))]),
    ]);
    let started = std::time::Instant::now();
    assert_eq!(run(&mock.client(api_key()), &request()).0.unwrap().text, "done");
    assert_eq!(mock.requests(), 2);
    assert!(started.elapsed() >= Duration::from_millis(400), "{:?}", started.elapsed());
}

#[test]
fn spend_limit_429_is_not_retried() {
    let body = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "cap reached",
        "details": {"error_code": "enforced_spend_limit_reached"}}});
    let mut reply = Reply::error(429, "rate_limit_error", "");
    reply.chunks = vec![body.to_string().into_bytes()];
    let mock = Mock::start(vec![reply.with_header("retry-after", "0")]);
    let r = run(&mock.client(api_key()), &request()).0;
    assert_eq!(r, Err(LlmError::SpendLimitReached("cap reached".into())));
    assert_eq!(mock.requests(), 1);
}

#[test]
fn cancel_is_seen_while_a_read_blocks() {
    let mut reply = Reply::sse(vec![sse(&[message_start(json!({"input_tokens": 4, "output_tokens": 1}))])]);
    reply.stall = Duration::from_secs(5);
    let mock = Mock::start(vec![reply]);
    let client = mock.client(api_key());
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
    let e = r.unwrap_err();
    assert_eq!(e.kind(), &LlmError::Cancelled);
    // The stream did not end: the usage that was still to come makes the bill unknown, whatever was seen.
    assert_eq!(e.billing().expect("billed").budget_tokens(), None);
    assert!(latency < Duration::from_millis(500), "returned {latency:?} after the flag was set");
}

fn stream_error_for(events: Vec<Value>) -> LlmError {
    let mock = Mock::start(vec![Reply::sse(vec![sse(&events)])]);
    run(&mock.client(api_key()), &request()).0.unwrap_err()
}

#[test]
fn second_block_start_while_a_tool_is_open_is_a_stream_error() {
    let tool = |i: u64, id: &str| {
        json!({"type": "content_block_start", "index": i, "content_block":
            {"type": "tool_use", "id": id, "name": "codemode", "input": {}}})
    };
    let e = stream_error_for(vec![
        message_start(json!({"input_tokens": 3, "output_tokens": 1})),
        tool(0, "toolu_a"),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"a\":1}"}}),
        tool(1, "toolu_b"),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ]);
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("block start")), "{e:?}");
    assert_eq!(e.billing().expect("billed").budget_tokens(), None);
}

#[test]
fn input_json_delta_for_another_index_is_a_stream_error() {
    let e = stream_error_for(vec![
        message_start(json!({"input_tokens": 3, "output_tokens": 1})),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_start", "index": 1, "content_block":
            {"type": "tool_use", "id": "toolu_a", "name": "codemode", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
    ]);
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("input_json_delta")), "{e:?}");
}

#[test]
fn input_json_delta_without_an_open_tool_is_a_stream_error() {
    let e = stream_error_for(vec![
        message_start(json!({"input_tokens": 3, "output_tokens": 1})),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
    ]);
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("input_json_delta")), "{e:?}");
}

#[test]
fn content_block_stop_for_an_unknown_index_is_a_stream_error() {
    let e = stream_error_for(vec![
        message_start(json!({"input_tokens": 3, "output_tokens": 1})),
        json!({"type": "content_block_stop", "index": 7}),
    ]);
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("unknown")), "{e:?}");
}

#[test]
fn sequential_tool_blocks_still_work() {
    let tool = |i: u64, id: &str, input: &str| {
        vec![
            json!({"type": "content_block_start", "index": i, "content_block":
                {"type": "tool_use", "id": id, "name": "codemode", "input": {}}}),
            json!({"type": "content_block_delta", "index": i, "delta": {"type": "input_json_delta", "partial_json": input}}),
            json!({"type": "content_block_stop", "index": i}),
        ]
    };
    let mut ev = vec![message_start(json!({"input_tokens": 3, "output_tokens": 1}))];
    ev.extend(tool(0, "toolu_a", "{\"a\":1}"));
    ev.extend(tool(1, "toolu_b", "{\"b\":2}"));
    ev.push(
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 2}}),
    );
    ev.push(json!({"type": "message_stop"}));
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    let inputs: Vec<_> = r.tool_uses.iter().map(|t| t.input.clone()).collect();
    assert_eq!(inputs, [json!({"a": 1}), json!({"b": 2})]);
}

#[test]
fn bare_cr_line_endings_are_accepted_end_to_end() {
    let bytes = String::from_utf8(sse(&text_stream(&["a", "b"]))).unwrap().replace('\n', "\r");
    let mock = Mock::start(vec![Reply::sse(vec![bytes.into_bytes()])]);
    assert_eq!(run(&mock.client(api_key()), &request()).0.unwrap().text, "ab");
}

#[test]
fn oversized_sse_line_is_a_stream_error() {
    // 17 MiB without a line break.
    let chunk = vec![b'x'; 1 << 20];
    let mut chunks = vec![sse(&[message_start(json!({"input_tokens": 2, "output_tokens": 1}))])];
    chunks.push(b"data: ".to_vec());
    chunks.extend((0..17).map(|_| chunk.clone()));
    let mock = Mock::start(vec![Reply::sse(chunks)]);
    let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("too large")), "{e:?}");
    // A line that cannot be read may have held the usage: the bill is unknown, not the 2 seen before it.
    assert_eq!(e.billing().expect("billed").budget_tokens(), None, "{e:?}");
}

#[test]
fn replay_keeps_signed_strings_and_tool_use_id_byte_for_byte() {
    let thinking = "hmm \"quoted\" é\\ \u{1F600} /slash";
    let signature = "EqQB/abc+def==";
    let ev = vec![
        message_start(json!({"input_tokens": 1, "output_tokens": 1})),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": thinking}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": signature}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block":
            {"type": "tool_use", "id": "toolu_01AbC-xyz", "name": "codemode", "input": {}}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"code\":\"1\"}"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 3}}),
        json!({"type": "message_stop"}),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)]), Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    let client = mock.client(api_key());
    let r = run(&client, &request()).0.unwrap();
    let mut req = request();
    req.messages.push(Message::Assistant { blocks: r.blocks.clone() });
    run(&client, &req).0.unwrap();

    let seen = mock.seen.lock().unwrap();
    let raw = String::from_utf8(seen[1].raw.clone()).unwrap();
    // The signed strings and the id must appear in the request bytes exactly as received.
    // Expected literals are written by hand, not produced by the serializer under test.
    let thinking_lit = r#""thinking":"hmm \"quoted\" é\\ 😀 /slash""#;
    assert!(raw.contains(thinking_lit), "{raw}");
    assert!(raw.contains(r#""signature":"EqQB/abc+def==""#), "{raw}");
    assert!(raw.contains(r#""id":"toolu_01AbC-xyz""#), "{raw}");
    // NOT byte-preserved: `tool_use.input` is parsed into a serde_json::Value and written
    // back with sorted keys and normalized numbers. The reference only requires thinking
    // blocks (signed) to come back unchanged, and tool input is plain JSON the API parses
    // itself. The normalization is deterministic, so the prefix stays byte-identical
    // across our own requests and prompt-cache hits are unaffected.
}

/// Runs `send` and sets the cancel flag after 300 ms; returns the result and how long the
/// call took to return after the flag was set.
fn cancel_after_300ms(client: &Anthropic) -> (Result<ader_llm::Response, LlmError>, Duration) {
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
fn cancel_is_seen_while_the_server_never_answers() {
    // Accepts and keeps the connection open without a byte of reply.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok((conn, _)) = listener.accept() {
            held.push(conn);
        }
    });
    let client = Anthropic::new_without_proxy(url, api_key());
    let (r, latency) = cancel_after_300ms(&client);
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
    assert!(latency < Duration::from_millis(250), "returned {latency:?} after the flag was set");
}

#[test]
fn cancel_is_seen_while_the_server_stalls_before_the_headers_end() {
    // A partial status line and header block, then silence.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok((mut conn, _)) = listener.accept() {
            let _ = conn.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-str");
            held.push(conn);
        }
    });
    let client = Anthropic::new_without_proxy(url, api_key());
    let (r, latency) = cancel_after_300ms(&client);
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
    assert!(latency < Duration::from_millis(250), "returned {latency:?} after the flag was set");
}

#[test]
fn cancel_is_seen_while_the_server_stalls_after_the_headers() {
    let mut reply = Reply::sse(vec![]);
    reply.stall = Duration::from_secs(5);
    let mock = Mock::start(vec![reply]);
    let (r, latency) = cancel_after_300ms(&mock.client(api_key()));
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
    assert!(latency < Duration::from_millis(250), "returned {latency:?} after the flag was set");
}

#[test]
fn cancel_is_seen_during_the_retry_backoff() {
    let mock =
        Mock::start(vec![Reply::error(529, "overloaded_error", "busy").with_header("retry-after", "30")]);
    let (r, latency) = cancel_after_300ms(&mock.client(api_key()));
    assert_eq!(r.unwrap_err().kind(), &LlmError::Cancelled);
    assert!(latency < Duration::from_millis(250), "returned {latency:?} after the flag was set");
    assert_eq!(mock.requests(), 1);
}

#[test]
fn cancel_while_an_error_body_is_read_is_cancelled_not_the_api_error() {
    let mut reply = Reply::error(400, "invalid_request_error", "bad");
    // Promise more body than is sent, then stall.
    reply.headers.push(("content-length", "100000".into()));
    reply.chunks = vec![b"{\"type\":\"error\",".to_vec()];
    reply.stall = Duration::from_secs(5);
    let mock = Mock::start(vec![reply]);
    let (r, latency) = cancel_after_300ms(&mock.client(api_key()));
    // The response was answered and its body, which may hold a usage, was cut short: the bill is unknown.
    let e = r.unwrap_err();
    assert_eq!(e.kind(), &LlmError::Cancelled);
    assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{e:?}");
    assert!(latency < Duration::from_millis(250), "returned {latency:?} after the flag was set");
}

#[test]
fn huge_token_counts_from_the_server_do_not_overflow() {
    let mut ev = text_stream(&["x"]);
    ev[0] = message_start(json!({"input_tokens": u64::MAX, "output_tokens": u64::MAX,
        "cache_read_input_tokens": u64::MAX, "cache_creation_input_tokens": u64::MAX}));
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    // The later `message_delta` replaces the output count; the rest stays as sent.
    assert_eq!(r.usage.input, u64::MAX);
    for model in ["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"] {
        let all = Usage { input: u64::MAX, output: u64::MAX, cache_read: u64::MAX, cache_write: u64::MAX };
        let cost = cost_usd(model, &all).unwrap();
        assert!(cost.is_finite() && cost > 0.0, "{model}: {cost}");
        assert!(cost_usd(model, &r.usage).unwrap().is_finite());
    }
}

#[test]
fn credentials_echoed_in_an_error_are_redacted() {
    for status in [400, 401, 500] {
        for (auth, secret) in
            [(Auth::ApiKey(format!(" {KEY} ")), KEY), (Auth::BearerToken(TOKEN.into()), TOKEN)]
        {
            let echoed = format!("invalid credential: {secret}");
            let replies = (0..3)
                .map(|_| {
                    Reply::error(status, "invalid_request_error", &echoed).with_header("retry-after", "0")
                })
                .collect();
            let mock = Mock::start(replies);
            let e = run(&mock.client(auth), &request()).0.unwrap_err();
            let text = format!("{e} | {e:?}");
            assert!(!text.contains("SECRET"), "{status}: {text}");
            assert!(text.contains("[redacted]"), "{status}: {text}");
        }
    }
}

fn billed_overload() -> Reply {
    let ev = vec![
        message_start(json!({"input_tokens": 1000, "output_tokens": 110})),
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ];
    Reply::sse(vec![sse(&ev)])
}

#[test]
fn a_retried_attempt_that_was_billed_is_reported_with_the_success() {
    let mock = Mock::start(vec![billed_overload(), Reply::sse(vec![sse(&text_stream(&["ok"]))])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.earlier_attempts.len(), 1);
    assert_eq!(r.earlier_attempts[0].usage.input, 1000);
    assert_eq!(r.earlier_attempts[0].usage.output, 110);
}

#[test]
fn every_billed_attempt_of_a_failing_call_is_reported() {
    let mock = Mock::start(vec![billed_overload(), billed_overload(), billed_overload()]);
    let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
    assert_eq!(mock.requests(), 3);
    assert_eq!(e.billings().len(), 3, "{e}");
}

#[test]
fn billed_attempts_stop_the_retries_at_the_token_allowance() {
    let mock = Mock::start(vec![billed_overload(), billed_overload(), billed_overload()]);
    let mut req = request();
    req.token_allowance = Some(1000);
    let e = run(&mock.client(api_key()), &req).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e}");
    assert_eq!(e.billings().len(), 1);
}

#[test]
fn a_plaintext_error_body_is_redacted_before_it_is_cut() {
    let body = format!("{}{KEY} tail", "x".repeat(495));
    let mock = Mock::start(vec![Reply {
        status: 400,
        headers: vec![("content-type", "text/plain".into())],
        chunks: vec![body.into_bytes()],
        stall: Duration::ZERO,
    }]);
    let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
    let text = format!("{e} | {e:?}");
    assert!(!text.contains("sk-ant") && !text.contains("SECRET"), "{text}");
}

#[test]
fn an_unknown_stop_reason_is_never_echoed() {
    let leak = format!("stop-{KEY}");
    let mut ev = text_stream(&["x"]);
    let at = ev.iter().position(|e| e["type"] == "message_delta").unwrap();
    ev[at]["delta"]["stop_reason"] = json!(leak);
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    let r = run(&mock.client(api_key()), &request()).0;
    let text = format!("{r:?}");
    assert!(!text.contains("SECRET"), "{text}");
}

#[test]
fn an_unknown_stop_reason_is_always_the_placeholder_even_when_it_is_the_key() {
    let key = "review-secret-0123";
    for reason in [key, "weird-reason"] {
        let mut ev = text_stream(&["x"]);
        let at = ev.iter().position(|e| e["type"] == "message_delta").unwrap();
        ev[at]["delta"]["stop_reason"] = json!(reason);
        let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
        let r = run(&mock.client(Auth::ApiKey(key.into())), &request()).0.unwrap();
        assert_eq!(r.stop_reason, StopReason::Other("<unrecognized>".into()), "{reason}");
    }
}

#[test]
fn a_short_key_is_refused_by_the_constructor_before_any_request() {
    for auth in [
        Auth::ApiKey("abcxyz".into()),
        Auth::BearerToken(" abcdefghijklmno\n".into()),
        Auth::ApiKey("type".into()),
    ] {
        let mock = Mock::start(vec![Reply::error(401, "authentication_error", "no")]);
        let e = run(&mock.client(auth), &request()).0.unwrap_err();
        assert!(matches!(e, LlmError::Setup(_)), "{e:?}");
        assert!(e.to_string().contains("at least 16 bytes"), "{e}");
        assert!(!format!("{e} | {e:?}").contains("abcxyz"), "{e}");
        assert_eq!(mock.requests(), 0);
    }
}

#[test]
fn debug_prints_only_scheme_host_and_port() {
    for url in ["http://127.0.0.1:8080/path-secret-1", "https://host.example/tok-secret-2?k=secret-3"] {
        let text = format!("{:?}", Anthropic::new_without_proxy(url.into(), api_key()));
        assert!(!text.contains("secret"), "{text}");
        assert!(text.contains("://127.0.0.1:8080\"") || text.contains("://host.example\""), "{text}");
    }
}

fn billed_error_reply(status: u16, usage: Value, nest: bool) -> Reply {
    let mut body = json!({"type": "error", "error": {"type": "api_error", "message": "busy"}});
    if nest {
        body["error"]["usage"] = usage;
    } else {
        body["usage"] = usage;
    }
    Reply {
        status,
        headers: vec![("content-type", "application/json".into())],
        chunks: vec![body.to_string().into_bytes()],
        stall: Duration::ZERO,
    }
}

#[test]
fn usage_in_an_http_error_body_is_booked_and_counts_against_the_allowance() {
    for nest in [false, true] {
        let usage = json!({"input_tokens": 200, "output_tokens": 20});
        let mock = Mock::start((0..3).map(|_| billed_error_reply(503, usage.clone(), nest)).collect());
        let mut req = request();
        req.token_allowance = Some(150);
        let e = run(&mock.client(api_key()), &req).0.unwrap_err();
        assert_eq!(mock.requests(), 1, "nest={nest}: {e}");
        let all = e.billings();
        assert_eq!(all.len(), 1, "{e}");
        assert_eq!(all[0].budget_tokens(), Some(220));
    }
}

#[test]
fn usage_in_a_stream_error_event_is_booked_and_counts_against_the_allowance() {
    for nest in [false, true] {
        let mut event =
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});
        let usage = json!({"input_tokens": 200, "output_tokens": 20});
        if nest {
            event["error"]["usage"] = usage;
        } else {
            event["usage"] = usage;
        }
        let mock = Mock::start((0..3).map(|_| Reply::sse(vec![sse(&[event.clone()])])).collect());
        let mut req = request();
        req.token_allowance = Some(150);
        let e = run(&mock.client(api_key()), &req).0.unwrap_err();
        assert_eq!(mock.requests(), 1, "nest={nest}: {e}");
        assert_eq!(e.billings().iter().map(|b| b.budget_tokens()).collect::<Vec<_>>(), [Some(220)]);
    }
}

#[test]
fn a_response_without_usage_is_unmetered() {
    let mut ev = tool_stream(&["{\"code\": \"1\"}"], "tool_use", true);
    ev[0]["message"].as_object_mut().unwrap().remove("usage");
    for e in &mut ev {
        if e["type"] == "message_delta" {
            e.as_object_mut().unwrap().remove("usage");
        }
    }
    let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.tool_uses.len(), 1);
    assert_eq!(r.billing().budget_tokens(), None);
}

#[test]
fn a_response_with_only_part_of_the_usage_is_unmetered() {
    let mut ev = text_stream(&["x"]);
    ev[0] = message_start(json!({"output_tokens": 1}));
    for e in &mut ev {
        if e["type"] == "message_delta" {
            e.as_object_mut().unwrap().remove("usage");
        }
    }
    let r = run(&Mock::start(vec![Reply::sse(vec![sse(&ev)])]).client(api_key()), &request()).0.unwrap();
    assert_eq!(r.billing().budget_tokens(), None);
}

/// message_start usage, which of (cache_read, cache_write) it reports, and their values.
type CacheCase = (Value, (bool, bool), (u64, u64));

fn cache_cases() -> Vec<CacheCase> {
    vec![
        (json!({"input_tokens": 10, "output_tokens": 1}), (false, false), (0, 0)),
        (
            json!({"input_tokens": 10, "output_tokens": 1, "cache_creation_input_tokens": 12}),
            (false, true),
            (0, 12),
        ),
        (
            json!({"input_tokens": 10, "output_tokens": 1, "cache_read_input_tokens": 9}),
            (true, false),
            (9, 0),
        ),
        (
            json!({"input_tokens": 10, "output_tokens": 1,
                "cache_read_input_tokens": 8, "cache_creation_input_tokens": 0}),
            (true, true),
            (8, 0),
        ),
    ]
}

#[test]
fn a_cache_count_the_server_did_not_send_is_unknown_in_the_response() {
    for (start, (read, write), (read_n, write_n)) in cache_cases() {
        let mut ev = text_stream(&["ok"]);
        ev[0] = message_start(start.clone());
        let mock = Mock::start(vec![Reply::sse(vec![sse(&ev)])]);
        let r = run(&mock.client(api_key()), &request()).0.unwrap();
        assert_eq!((r.known.input, r.known.output), (true, true), "{start}");
        assert_eq!((r.known.cache_read, r.known.cache_write), (read, write), "{start}");
        assert_eq!((r.usage.cache_read, r.usage.cache_write), (read_n, write_n), "{start}");
    }
}

#[test]
fn a_cache_count_the_server_did_not_send_is_unknown_in_a_billed_failure() {
    for (start, (read, write), _) in cache_cases() {
        // An error event after the start, and an error body with usage: both bill what was reported.
        let events = vec![
            message_start(start.clone()),
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
        ];
        let body = json!({"type": "error", "error": {"type": "api_error", "message": "x"}, "usage": start});
        for kind in 0..2 {
            let replies = (0..3)
                .map(|_| match kind {
                    0 => Reply::sse(vec![sse(&events)]),
                    _ => Reply {
                        status: 529,
                        headers: vec![("content-type", "application/json".into())],
                        chunks: vec![body.to_string().into_bytes()],
                        stall: Duration::ZERO,
                    },
                })
                .collect();
            let mock = Mock::start(replies);
            let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
            let known = e.billing().unwrap().known;
            assert_eq!((known.cache_read, known.cache_write), (read, write), "{start}: {e}");
        }
    }
}

#[test]
fn a_null_top_level_usage_does_not_hide_the_usage_nested_in_the_error() {
    // HTTP error body and SSE error event, each with `"usage": null` beside a valid `error.usage`.
    let usage = json!({"input_tokens": 200, "output_tokens": 20});
    let mut body =
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}, "usage": null});
    body["error"]["usage"] = usage.clone();
    let replies = (0..3)
        .map(|_| Reply {
            status: 529,
            headers: vec![("content-type", "application/json".into())],
            chunks: vec![body.to_string().into_bytes()],
            stall: Duration::ZERO,
        })
        .collect();
    let mock = Mock::start(replies);
    let mut req = request();
    req.token_allowance = Some(150);
    let e = run(&mock.client(api_key()), &req).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e}");
    assert_eq!(e.billings().iter().map(|b| b.budget_tokens()).collect::<Vec<_>>(), [Some(220)]);

    let mock = Mock::start((0..3).map(|_| Reply::sse(vec![sse(&[body.clone()])])).collect());
    let e = run(&mock.client(api_key()), &req).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e}");
    assert_eq!(e.billings().iter().map(|b| b.budget_tokens()).collect::<Vec<_>>(), [Some(220)]);
}

/// Two configured credentials that share their last and first three bytes. Both are in the
/// handover (the process's configured set); the client holds the first.
const ACTIVE: &str = "sk-active-0123456789ABC";
const OTHER: &str = "ABC-second-key-zyxwvutsrq";

fn install_other_credential() {
    let bytes = format!("OPENROUTER_API_KEY={OTHER}\0");
    // Held once per process; another test may have installed it already.
    let _ = ader_credentials::install(ader_credentials::Handover::parse(bytes.as_bytes()).unwrap());
}

#[test]
fn overlapping_configured_credentials_are_masked_whole_in_http_and_sse_errors() {
    install_other_credential();
    let echoed = format!("bad credential {}{}", ACTIVE, &OTHER[3..]);
    let check = |e: LlmError| {
        let text = format!("{e} | {e:?}");
        assert!(!text.contains("second-key") && !text.contains("zyxwvutsrq"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
    };
    let mock = Mock::start(vec![Reply::error(400, "invalid_request_error", &echoed)]);
    check(run(&mock.client(Auth::ApiKey(ACTIVE.into())), &request()).0.unwrap_err());
    let events = vec![
        message_start(json!({"input_tokens": 1, "output_tokens": 1})),
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": echoed}}),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![sse(&events)])]);
    check(run(&mock.client(Auth::ApiKey(ACTIVE.into())), &request()).0.unwrap_err());
}

#[test]
fn a_cache_count_the_server_omits_is_priced_as_no_cache_tokens_and_stays_unknown() {
    let delta =
        |usage: Value| json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": usage});
    let cases = [
        // (message_start usage, message_delta usage, cache_read known, cache_write known, cache_read, cache_write)
        (json!({"input_tokens": 100, "output_tokens": 1}), json!({"output_tokens": 7}), false, false, 0, 0),
        (
            json!({"input_tokens": 100, "output_tokens": 1, "cache_read_input_tokens": 40,
                "cache_creation_input_tokens": 10}),
            json!({"output_tokens": 7}),
            true,
            true,
            40,
            10,
        ),
        (
            json!({"input_tokens": 100, "output_tokens": 1}),
            json!({"output_tokens": 7, "cache_read_input_tokens": 40, "cache_creation_input_tokens": 10}),
            true,
            true,
            40,
            10,
        ),
        (
            json!({"input_tokens": 100, "output_tokens": 1, "cache_read_input_tokens": 40}),
            json!({"output_tokens": 7, "cache_creation_input_tokens": 10}),
            true,
            true,
            40,
            10,
        ),
        (
            json!({"input_tokens": 100, "output_tokens": 1, "cache_read_input_tokens": 0,
                "cache_creation_input_tokens": 0}),
            json!({"output_tokens": 7}),
            true,
            true,
            0,
            0,
        ),
    ];
    for (start, end, read_known, write_known, read, write) in cases {
        let events = vec![message_start(start.clone()), delta(end.clone()), json!({"type": "message_stop"})];
        let mock = Mock::start(vec![Reply::sse(vec![sse(&events)])]);
        let client = mock.client(api_key());
        let r = run(&client, &request()).0.unwrap();
        let what = format!("{start} {end}");
        assert_eq!((r.known.cache_read, r.known.cache_write), (read_known, write_known), "{what}");
        assert_eq!((r.usage.cache_read, r.usage.cache_write), (read, write), "{what}");
        // The count itself stays unknown, but the price does not depend on it: it is a bound the
        // convention gives (an absent cache field means no cache tokens were billed).
        assert!(r.known.covers(client.price_inputs()), "{what}: {:?}", r.known);
        assert!(client.price("claude-haiku-5-5", &r.usage).is_some(), "{what}");
    }
}

const HEURISTIC: &str = "ABC-review-secret-qwertyuiop";
const SUPERSEDED: &str = "ABC-superseded-env-asdfghjkl";
const STANDALONE: &str = "standalone-heuristic-value-01";

#[test]
fn heuristic_and_superseded_secrets_are_masked_in_provider_errors_even_at_the_cut() {
    install_other_credential();
    std::env::set_var("OPENROUTER_API_KEY", SUPERSEDED);
    std::env::set_var("REVIEW_TOKEN_R8", HEURISTIC);
    std::env::set_var("REVIEW_SECRET_R8", STANDALONE);
    let leaked = |e: &LlmError| {
        let text = format!("{e} | {e:?}");
        ["review-secret", "qwertyuiop", "superseded", "asdfghjkl", "standalone-heur", "second-key"]
            .into_iter()
            .find(|w| text.contains(w))
            .map(|w| format!("{w}: {text}"))
    };
    for other in [HEURISTIC, SUPERSEDED] {
        let echoed = format!("bad credential {}{}", ACTIVE, &other[3..]);
        let mock = Mock::start(vec![Reply::error(400, "invalid_request_error", &echoed)]);
        let e = run(&mock.client(Auth::ApiKey(ACTIVE.into())), &request()).0.unwrap_err();
        assert_eq!(leaked(&e), None);
        let events = vec![
            message_start(json!({"input_tokens": 1, "output_tokens": 1})),
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": echoed}}),
        ];
        let mock = Mock::start(vec![Reply::sse(vec![sse(&events)])]);
        let e = run(&mock.client(Auth::ApiKey(ACTIVE.into())), &request()).0.unwrap_err();
        assert_eq!(leaked(&e), None);
    }
    let mut reply = Reply::error(400, "invalid_request_error", "");
    reply.chunks = vec![format!("{}{STANDALONE} tail", "x".repeat(500 - 15)).into_bytes()];
    let mock = Mock::start(vec![reply]);
    let e = run(&mock.client(Auth::ApiKey(ACTIVE.into())), &request()).0.unwrap_err();
    assert_eq!(leaked(&e), None);
}

#[test]
fn an_empty_top_level_usage_falls_back_to_the_usage_nested_in_the_error() {
    let nested = json!({"input_tokens": 200, "output_tokens": 20});
    let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy", "usage": nested},
        "usage": {}});
    let mut reply = Reply::error(529, "overloaded_error", "busy");
    reply.chunks = vec![body.to_string().into_bytes()];
    let mock = Mock::start(vec![reply]);
    let mut req = request();
    req.token_allowance = Some(150);
    let e = run(&mock.client(api_key()), &req).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e:?}");
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{e:?}");
    // The same event in a stream.
    let events = vec![
        message_start(json!({})),
        json!({"type": "error", "error": {"type": "api_error", "message": "x", "usage": nested}, "usage": {}}),
    ];
    let mock = Mock::start(vec![Reply::sse(vec![sse(&events)])]);
    let e = run(&mock.client(api_key()), &req).0.unwrap_err();
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{e:?}");
}

#[test]
fn a_later_smaller_count_never_lowers_what_was_billed() {
    // 200 input + 20 output, then an event that reports 0 input and the same 20 output.
    let events = |tail: Vec<Value>| {
        let mut ev = vec![
            message_start(json!({"input_tokens": 200, "output_tokens": 1})),
            json!({"type": "message_delta", "delta": {}, "usage": {"input_tokens": 0, "output_tokens": 20}}),
        ];
        ev.extend(tail);
        ev
    };
    // The tool variant: a finished turn.
    let mut done = events(vec![]);
    done[1] = json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
        "usage": {"input_tokens": 0, "output_tokens": 20}});
    done.push(json!({"type": "message_stop"}));
    let mock = Mock::start(vec![Reply::sse(vec![sse(&done)])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.billing().budget_tokens(), Some(220));
    // The retry variant: the same usage, then an overload; 220 is more than the 150 left.
    let cut =
        events(vec![json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}})]);
    let mock = Mock::start(vec![Reply::sse(vec![sse(&cut)]), Reply::sse(vec![sse(&text_stream(&["ok"]))])]);
    let mut req = request();
    req.token_allowance = Some(150);
    let e = run(&mock.client(api_key()), &req).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e:?}");
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{e:?}");
}

#[test]
fn a_top_level_usage_with_no_count_ader_reads_falls_back_to_the_nested_one() {
    let nested = json!({"input_tokens": 200, "output_tokens": 20});
    {
        let top = json!({"service_tier": 3});
        let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy", "usage": nested},
            "usage": top});
        let mut reply = Reply::error(529, "overloaded_error", "busy");
        reply.chunks = vec![body.to_string().into_bytes()];
        let mock = Mock::start(vec![reply]);
        let mut req = request();
        req.token_allowance = Some(150);
        let e = run(&mock.client(api_key()), &req).0.unwrap_err();
        assert_eq!(mock.requests(), 1, "{top} {e:?}");
        assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{top} {e:?}");
        // The same event in a stream.
        let events = vec![
            message_start(json!({})),
            json!({"type": "error", "error": {"type": "api_error", "message": "x", "usage": nested}, "usage": top}),
        ];
        let mock = Mock::start(vec![Reply::sse(vec![sse(&events)])]);
        let e = run(&mock.client(api_key()), &req).0.unwrap_err();
        assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{top} {e:?}");
    }
}

#[test]
fn usage_inside_the_error_counts_beside_the_outer_usage() {
    let nested = json!({"input_tokens": 200, "output_tokens": 20});
    let outer = json!({"input_tokens": 1, "output_tokens": 1});
    let mut req = request();
    req.token_allowance = Some(150);
    let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy", "usage": nested},
        "usage": outer});
    let mut reply = Reply::error(529, "overloaded_error", "busy");
    reply.chunks = vec![body.to_string().into_bytes()];
    let mock = Mock::start(vec![reply, Reply::sse(vec![sse(&text_stream(&["ok"]))])]);
    let e = run(&mock.client(api_key()), &req).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e:?}");
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{e:?}");
    // In the stream.
    let events = vec![
        message_start(json!({})),
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "x", "usage": nested}, "usage": outer}),
    ];
    let mock =
        Mock::start(vec![Reply::sse(vec![sse(&events)]), Reply::sse(vec![sse(&text_stream(&["ok"]))])]);
    let e = run(&mock.client(api_key()), &req).0.unwrap_err();
    assert_eq!(mock.requests(), 1, "{e:?}");
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(220), "{e:?}");
}

#[test]
fn a_usage_with_a_count_that_is_not_a_whole_number_is_an_unknown_bill_not_a_lower_one() {
    let nested = json!({"input_tokens": 200, "output_tokens": 20});
    let mut req = request();
    req.token_allowance = Some(150);
    for top in
        [json!({"input_tokens": "x"}), json!({"output_tokens": 1.5}), json!({"input_tokens": -1}), json!([])]
    {
        let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy", "usage": nested},
            "usage": top});
        let mut reply = Reply::error(529, "overloaded_error", "busy");
        reply.chunks = vec![body.to_string().into_bytes()];
        let mock = Mock::start(vec![reply, Reply::sse(vec![sse(&text_stream(&["ok"]))])]);
        let e = run(&mock.client(api_key()), &req).0.unwrap_err();
        assert_eq!(mock.requests(), 1, "{top} {e:?}");
        assert_eq!(e.billing().expect("billed").budget_tokens(), None, "{top} {e:?}");
        // In a stream.
        let ev = vec![message_start(json!({})), json!({"type": "message_delta", "delta": {}, "usage": top})];
        let mock =
            Mock::start(vec![Reply::sse(vec![sse(&ev)]), Reply::sse(vec![sse(&text_stream(&["ok"]))])]);
        let e = run(&mock.client(api_key()), &req).0.unwrap_err();
        assert_eq!(mock.requests(), 1, "{top} {e:?}");
        assert_eq!(e.billing().expect("billed").budget_tokens(), None, "{top} {e:?}");
    }
}

// Rules M and T for the Anthropic stream.

fn tool_start(index: u64, id: &str, input: Value) -> Value {
    json!({"type": "content_block_start", "index": index, "content_block":
        {"type": "tool_use", "id": id, "name": "codemode", "input": input}})
}

fn input_delta(index: u64, text: &str) -> Value {
    json!({"type": "content_block_delta", "index": index,
        "delta": {"type": "input_json_delta", "partial_json": text}})
}

fn stop_with(reason: &str, output: u64) -> [Value; 2] {
    [
        json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": output}}),
        json!({"type": "message_stop"}),
    ]
}

fn refused_stream(events: Vec<Value>) -> LlmError {
    run(&Mock::start(vec![Reply::sse(vec![sse(&events)])]).client(api_key()), &request()).0.unwrap_err()
}

#[test]
fn two_tool_use_blocks_with_one_id_or_input_given_twice_or_a_tool_after_the_stop_fail_the_turn() {
    let head = || vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
    let close = |i: u64| json!({"type": "content_block_stop", "index": i});
    let cases: Vec<(&str, Vec<Value>)> = vec![
        ("same id", {
            let mut ev = head();
            ev.extend([tool_start(0, "t", json!({})), input_delta(0, "{}"), close(0)]);
            ev.extend([tool_start(1, "t", json!({})), input_delta(1, "{}"), close(1)]);
            ev.extend(stop_with("tool_use", 9));
            ev
        }),
        ("start input and deltas", {
            let mut ev = head();
            ev.extend([
                tool_start(0, "t", json!({"code": "return 1"})),
                input_delta(0, "{\"code\":\"return 2\"}"),
                close(0),
            ]);
            ev.extend(stop_with("tool_use", 9));
            ev
        }),
        ("tool after max_tokens", {
            let mut ev = head();
            ev.push(json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 9}}));
            ev.extend([tool_start(0, "t", json!({})), input_delta(0, "{}"), close(0)]);
            ev.push(json!({"type": "message_stop"}));
            ev
        }),
        ("two different stop reasons", {
            let mut ev = head();
            ev.extend(stop_with("end_turn", 9));
            ev.insert(2, json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 9}}));
            ev
        }),
    ];
    for (what, ev) in cases {
        let e = refused_stream(ev);
        assert!(matches!(e.kind(), LlmError::Stream(_) | LlmError::ToolInput(_)), "{what}: {e:?}");
    }
}

#[test]
fn an_input_at_the_start_with_no_deltas_is_still_a_call() {
    let mut ev = vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
    ev.extend([
        tool_start(0, "t", json!({"code": "return 1"})),
        json!({"type": "content_block_stop", "index": 0}),
    ]);
    ev.extend(stop_with("tool_use", 9));
    let r = run(&Mock::start(vec![Reply::sse(vec![sse(&ev)])]).client(api_key()), &request()).0.unwrap();
    assert_eq!(r.tool_uses[0].input, json!({"code": "return 1"}));
}

#[test]
fn a_usage_in_message_start_and_message_stop_takes_part_in_the_maximum() {
    let ev = vec![
        message_start(json!({"input_tokens": 5, "output_tokens": 1})),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}}),
        json!({"type": "message_stop", "usage": {"input_tokens": 50, "output_tokens": 70}}),
    ];
    let r = run(&Mock::start(vec![Reply::sse(vec![sse(&ev)])]).client(api_key()), &request()).0.unwrap();
    assert_eq!((r.usage.input, r.usage.output), (50, 70));
}

#[test]
fn a_member_given_twice_or_an_unfinished_last_event_is_an_unknown_bill() {
    let good = sse(&[message_start(json!({"input_tokens": 5, "output_tokens": 1}))]);
    let dup = b"event: ping\ndata: {\"type\":\"ping\",\"type\":\"ping\"}\n\n".to_vec();
    let unfinished =
        b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":900}}"
            .to_vec();
    let mut utf = b"event: ping\ndata: {\"type\":\"ping\",\"x\":\"a".to_vec();
    utf.push(0xff);
    utf.extend_from_slice(b"\"}\n\n");
    let huge = b"event: ping\ndata: {\"type\":\"ping\",\"x\":1e9999}\n\n".to_vec();
    for bad in [dup, unfinished, utf, huge] {
        let mock = Mock::start(vec![Reply::sse(vec![good.clone(), bad.clone()])]);
        let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
        assert_eq!(
            e.billing().expect("billed").budget_tokens(),
            None,
            "{} {e:?}",
            String::from_utf8_lossy(&bad)
        );
    }
}

// Rule C and the Anthropic items of round 13.

fn unknown_bill_of(e: &LlmError) -> bool {
    e.billing().is_some_and(|b| b.budget_tokens().is_none())
}

fn full_tool_turn(input: &str) -> Vec<Value> {
    let mut ev = vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
    ev.extend([
        tool_start(0, "t", json!({})),
        input_delta(0, input),
        json!({"type": "content_block_stop", "index": 0}),
    ]);
    ev.extend(stop_with("tool_use", 9));
    ev
}

#[test]
fn the_turn_ends_at_message_stop_even_when_the_server_holds_the_connection() {
    let mut reply = Reply::sse(vec![sse(&text_stream(&["hi"]))]);
    reply.stall = Duration::from_secs(20);
    let mock = Mock::start(vec![reply]);
    let started = std::time::Instant::now();
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "waited {:?}", started.elapsed());
    assert_eq!(r.text, "hi");
}

#[test]
fn an_event_after_message_stop_within_the_bound_is_an_unknown_bill() {
    // A tool call and a different stop reason after the end of the message are not read as part of it: the
    // stream is not clean, and what the later events billed is not known.
    let mut ev = full_tool_turn("{\"code\":\"return 1\"}");
    ev.extend(stop_with("max_tokens", 99));
    ev.extend([tool_start(1, "late", json!({})), input_delta(1, "{}")]);
    let e = run(&Mock::start(vec![Reply::sse(vec![sse(&ev)])]).client(api_key()), &request()).0.unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
}

#[test]
fn one_bad_input_stops_every_call_of_the_turn() {
    for bad in ["{\"code\":\"a\",\"code\":\"b\"}", "{\"code\":\"a\"} {}", "[1]", "5", "{\"code\":1e9999}"] {
        let close = |i: u64| json!({"type": "content_block_stop", "index": i});
        let mut ev = vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
        ev.extend([tool_start(0, "a", json!({})), input_delta(0, "{\"code\":\"return 1\"}"), close(0)]);
        ev.extend([tool_start(1, "b", json!({})), input_delta(1, bad), close(1)]);
        ev.extend(stop_with("tool_use", 9));
        let r = run(&Mock::start(vec![Reply::sse(vec![sse(&ev)])]).client(api_key()), &request()).0.unwrap();
        assert_eq!(r.tool_uses.len(), 2, "{bad}");
        assert!(r.tool_uses.iter().all(|t| t.invalid.is_some()), "{bad} {:?}", r.tool_uses);
        assert!(r.tool_uses[0].invalid.as_deref().unwrap().contains("not run"), "{bad}");
    }
}

#[test]
fn tool_fields_of_the_wrong_type_or_a_block_index_that_overlaps_are_an_unknown_bill() {
    let head = message_start(json!({"input_tokens": 5, "output_tokens": 1}));
    let start_with =
        |block: Value| json!({"type": "content_block_start", "index": 0, "content_block": block});
    let cases: Vec<(&str, Vec<Value>)> = vec![
        (
            "id not a string",
            vec![
                head.clone(),
                start_with(json!({"type": "tool_use", "id": 7, "name": "codemode", "input": {}})),
            ],
        ),
        (
            "input not an object",
            vec![
                head.clone(),
                start_with(json!({"type": "tool_use", "id": "t", "name": "codemode", "input": [1]})),
            ],
        ),
        (
            "partial_json not a string",
            vec![
                head.clone(),
                tool_start(0, "t", json!({})),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": 5}}),
            ],
        ),
        (
            "index twice",
            vec![
                head.clone(),
                start_with(json!({"type": "text", "text": ""})),
                json!({"type": "content_block_stop", "index": 0}),
                start_with(json!({"type": "text", "text": ""})),
            ],
        ),
        (
            "index not an integer",
            vec![
                head.clone(),
                json!({"type": "content_block_start", "index": "0", "content_block": {"type": "text", "text": ""}}),
            ],
        ),
        (
            "index negative",
            vec![
                head.clone(),
                json!({"type": "content_block_start", "index": -1, "content_block": {"type": "text", "text": ""}}),
            ],
        ),
    ];
    for (what, ev) in cases {
        let mut ev = ev;
        ev.extend(stop_with("end_turn", 9));
        let e = refused_stream(ev);
        assert!(unknown_bill_of(&e), "{what}: {e:?}");
    }
}

#[test]
fn a_stream_is_clean_only_if_it_ends_with_its_terminal_event_and_the_end_of_the_body() {
    let usage = || vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
    // Cut off before message_stop, after all else: unknown, not what was seen.
    let mut ev = usage();
    ev.push(
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 9}}),
    );
    assert!(unknown_bill_of(&refused_stream(ev)));
    // An error event that is the last event is the end: its bill is what was reported.
    let mut ev = usage();
    ev.push(json!({"type": "error", "error": {"type": "invalid_request_error", "message": "x", "usage": {"input_tokens": 50, "output_tokens": 7}}}));
    let e = refused_stream(ev.clone());
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(57), "{e:?}");
    // Any event after it makes the bill unknown.
    ev.push(json!({"type": "ping"}));
    assert!(unknown_bill_of(&refused_stream(ev)));
    // A line cut inside a field name, a BOM, bytes that are not UTF-8 on another line, an envelope that is no object.
    let good = sse(&[message_start(json!({"input_tokens": 5, "output_tokens": 1}))]);
    let mut bad_line = b"event: ".to_vec();
    bad_line.push(0xff);
    bad_line.extend_from_slice(b"\n\n");
    for tail in [b"dat".to_vec(), bad_line, b"data: [1]\n\n".to_vec(), b"data: 5\n\n".to_vec()] {
        let mock = Mock::start(vec![Reply::sse(vec![good.clone(), tail.clone()])]);
        let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
        assert!(unknown_bill_of(&e), "{} {e:?}", String::from_utf8_lossy(&tail));
    }
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(&good);
    let e = run(&Mock::start(vec![Reply::sse(vec![bom])]).client(api_key()), &request()).0.unwrap_err();
    assert!(unknown_bill_of(&e), "{e:?}");
}

#[test]
fn a_transport_error_after_the_usage_is_an_unknown_bill() {
    // The body is shorter than its Content-Length: the connection ends in the middle of the message.
    let body = sse(&text_stream(&["x"])[..4]);
    let reply =
        Reply::sse(vec![body.clone()]).with_header("content-length", &(body.len() + 1000).to_string());
    let e = run(&Mock::start(vec![reply]).client(api_key()), &request()).0.unwrap_err();
    assert!(unknown_bill_of(&e), "{e:?}");
}

#[test]
fn a_conflict_is_reported_with_the_bill_read_to_message_stop_and_unknown_if_the_stream_is_cut() {
    let mut ev = vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
    ev.extend([
        tool_start(0, "t", json!({})),
        input_delta(0, "{}"),
        json!({"type": "content_block_stop", "index": 0}),
    ]);
    ev.extend([
        tool_start(1, "t", json!({})),
        input_delta(1, "{}"),
        json!({"type": "content_block_stop", "index": 1}),
    ]);
    ev.extend(stop_with("tool_use", 9));
    let e = refused_stream(ev.clone());
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("same id")), "{e:?}");
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(14), "{e:?}");
    ev.truncate(ev.len() - 1);
    assert!(unknown_bill_of(&refused_stream(ev)));
}

#[test]
fn an_error_body_is_json_by_its_type_or_first_byte_and_otherwise_text() {
    let json = br#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#.to_vec();
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(&json);
    for (ty, body, unknown) in [
        ("text/html", b"<html>502</html>".to_vec(), false),
        ("application/json", bom.clone(), true),
        ("text/plain", bom, true),
        ("application/json", b"upstream connect error".to_vec(), true),
    ] {
        let reply = || Reply {
            status: 502,
            headers: vec![("content-type", ty.into()), ("retry-after", "0".into())],
            chunks: vec![body.clone()],
            stall: Duration::ZERO,
        };
        let mock = Mock::start(vec![reply(), reply(), reply()]);
        let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
        if unknown {
            assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()), "{ty}: {e:?}");
            assert_eq!(mock.requests(), 1, "{ty}");
        } else {
            assert_eq!((mock.requests(), e.billing()), (3, None), "{ty}: {e:?}");
        }
    }
}

// Round 14.

fn block_stop(i: u64) -> Value {
    json!({"type": "content_block_stop", "index": i})
}

#[test]
fn a_blank_input_after_a_delta_is_not_an_empty_object_and_stops_the_other_calls() {
    for blank in ["", "  ", "\n"] {
        let mut ev = vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
        ev.extend([tool_start(0, "a", json!({})), input_delta(0, "{\"code\":\"return 1\"}"), block_stop(0)]);
        ev.extend([tool_start(1, "b", json!({})), input_delta(1, blank), block_stop(1)]);
        ev.extend(stop_with("tool_use", 9));
        let r = run(&Mock::start(vec![Reply::sse(vec![sse(&ev)])]).client(api_key()), &request()).0.unwrap();
        assert!(r.tool_uses.iter().all(|t| t.invalid.is_some()), "{blank:?} {:?}", r.tool_uses);
    }
    // No delta at all (an input given at the start, or none) is still an object.
    let mut ev = vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
    ev.extend([tool_start(0, "a", json!({})), block_stop(0)]);
    ev.extend(stop_with("tool_use", 9));
    let r = run(&Mock::start(vec![Reply::sse(vec![sse(&ev)])]).client(api_key()), &request()).0.unwrap();
    assert_eq!(r.tool_uses[0].invalid, None);
}

#[test]
fn tool_content_after_the_stop_reason_is_an_ambiguity_read_to_the_end() {
    let head = || vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
    let cases: Vec<(&str, Vec<Value>)> = vec![
        ("an input delta", {
            let mut ev = head();
            ev.push(tool_start(0, "a", json!({})));
            ev.push(input_delta(0, "{\"code\":\"1\"}"));
            ev.push(json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}));
            ev.push(input_delta(0, ""));
            ev.extend([block_stop(0), json!({"type": "message_stop"})]);
            ev
        }),
        ("a block stop of the tool", {
            let mut ev = head();
            ev.push(tool_start(0, "a", json!({})));
            ev.push(input_delta(0, "{\"code\":\"1\"}"));
            ev.push(json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}));
            ev.extend([block_stop(0), json!({"type": "message_stop"})]);
            ev
        }),
    ];
    for (what, ev) in cases {
        let e = refused_stream(ev);
        assert!(
            matches!(e.kind(), LlmError::Stream(m) if m.contains("after the end of the message")),
            "{what}: {e:?}"
        );
        assert_eq!(e.billing().expect("billed").budget_tokens(), Some(14), "{what}");
    }
}

#[test]
fn strict_fields_name_stop_reason_text_and_a_repeated_stop() {
    let head = || vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
    let good_call = || vec![tool_start(0, "a", json!({})), input_delta(0, "{\"code\":\"1\"}"), block_stop(0)];
    let cases: Vec<(&str, Vec<Value>)> = vec![
        ("a numeric tool name", {
            let mut ev = head();
            ev.extend(good_call());
            ev.push(json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "b", "name": 7, "input": {}}}));
            ev.extend(stop_with("tool_use", 9));
            ev
        }),
        ("a missing tool name", {
            let mut ev = head();
            ev.push(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "b", "input": {}}}));
            ev.extend(stop_with("tool_use", 9));
            ev
        }),
        ("a repeated block stop", {
            let mut ev = head();
            ev.extend(good_call());
            ev.push(block_stop(0));
            ev.extend(stop_with("tool_use", 9));
            ev
        }),
        ("a numeric stop reason", {
            let mut ev = head();
            ev.push(
                json!({"type": "message_delta", "delta": {"stop_reason": 5}, "usage": {"output_tokens": 9}}),
            );
            ev.push(json!({"type": "message_stop"}));
            ev
        }),
        ("a text delta that is not a string", {
            let mut ev = head();
            ev.push(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}));
            ev.push(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": 5}}));
            ev.extend(stop_with("end_turn", 9));
            ev
        }),
    ];
    for (what, ev) in cases {
        let e = refused_stream(ev);
        assert!(unknown_bill_of(&e), "{what}: {e:?}");
    }
}

#[test]
fn a_tool_in_a_turn_that_did_not_end_in_tool_use_is_refused() {
    for reason in ["end_turn", "error", "something_new", "pause_turn"] {
        let mut ev = vec![message_start(json!({"input_tokens": 5, "output_tokens": 1}))];
        ev.extend([tool_start(0, "a", json!({})), input_delta(0, "{\"code\":\"1\"}"), block_stop(0)]);
        ev.extend(stop_with(reason, 9));
        let e = refused_stream(ev);
        assert!(
            matches!(e.kind(), LlmError::Stream(m) if m.contains("did not end in tool_use")),
            "{reason}: {e:?}"
        );
    }
}

#[test]
fn usage_in_an_error_bodys_message_counts_and_a_json_type_with_no_body_is_unreadable() {
    let body = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "x"},
        "message": {"usage": {"input_tokens": 70, "output_tokens": 8}}});
    let mut reply = Reply::error(400, "invalid_request_error", "x");
    reply.chunks = vec![body.to_string().into_bytes()];
    let e = run(&Mock::start(vec![reply]).client(api_key()), &request()).0.unwrap_err();
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(78), "{e:?}");
    let reply = Reply {
        status: 400,
        headers: vec![("content-type", "application/json".into())],
        chunks: vec![],
        stall: Duration::ZERO,
    };
    let e = run(&Mock::start(vec![reply]).client(api_key()), &request()).0.unwrap_err();
    assert!(unknown_bill_of(&e), "{e:?}");
}

#[test]
fn the_turn_ends_within_the_bound_when_the_server_holds_the_connection_after_an_error_event() {
    let ev = vec![
        message_start(json!({"input_tokens": 5, "output_tokens": 1})),
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": "x"}}),
    ];
    let mut reply = Reply::sse(vec![sse(&ev)]);
    reply.stall = Duration::from_secs(20);
    let started = std::time::Instant::now();
    let e = run(&Mock::start(vec![reply]).client(api_key()), &request()).0.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5), "waited {:?}", started.elapsed());
    assert_eq!(e.billing().expect("billed").budget_tokens(), Some(6), "{e:?}");
}

#[test]
fn an_answer_that_is_no_stream_or_is_cut_early_is_an_unknown_bill() {
    for body in [
        br#"{"id":"x","content":[]}"#.to_vec(),
        b"{\"id\":\"x\"}\n".to_vec(),
        Vec::new(),
        b"event: mess".to_vec(),
    ] {
        let e = run(&Mock::start(vec![Reply::sse(vec![body])]).client(api_key()), &request()).0.unwrap_err();
        assert!(unknown_bill_of(&e), "{e:?}");
    }
}

fn outcome(r: Result<ader_llm::Response, LlmError>) -> String {
    match r {
        Ok(r) => format!("ok {:?} {:?} {}", r.text, r.usage, r.tool_uses.len()),
        Err(e) => format!("err {:?} {:?}", e.kind(), e.billing().map(|b| b.budget_tokens())),
    }
}

#[test]
fn the_end_of_a_stream_is_the_same_wherever_the_reads_are_cut() {
    let err = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "x", "usage": {"input_tokens": 5, "output_tokens": 1}}});
    let fixtures: Vec<(&str, Vec<u8>)> = vec![
        ("a text turn", sse(&text_stream(&["é😀"]))),
        (
            "a text turn with events after message_stop",
            [sse(&text_stream(&["x"])), sse(&[json!({"type": "ping"})])].concat(),
        ),
        (
            "an error event",
            sse(&[message_start(json!({"input_tokens": 5, "output_tokens": 1})), err.clone()]),
        ),
        (
            "an error event and another event",
            sse(&[
                message_start(json!({"input_tokens": 5, "output_tokens": 1})),
                err,
                json!({"type": "ping"}),
            ]),
        ),
    ];
    for (name, whole) in fixtures {
        let want =
            outcome(run(&Mock::start(vec![Reply::sse(vec![whole.clone()])]).client(api_key()), &request()).0);
        let cuts: Vec<usize> = (1..whole.len()).collect();
        thread::scope(|s| {
            for part in cuts.chunks(cuts.len().div_ceil(4).max(1)) {
                let (want, whole) = (&want, &whole);
                s.spawn(move || {
                    for &cut in part {
                        let reply = Reply::sse(vec![whole[..cut].to_vec(), whole[cut..].to_vec()]);
                        let got = outcome(run(&Mock::start(vec![reply]).client(api_key()), &request()).0);
                        assert_eq!(&got, want, "{name}, cut at {cut} of {}", whole.len());
                    }
                });
            }
        });
    }
}

// Round 15.

fn bill_is_unknown(e: &LlmError) -> bool {
    e.billing().is_some_and(|b| b.budget_tokens().is_none())
}

#[test]
fn a_second_message_start_is_malformed() {
    let mut ev = text_stream(&["x"]);
    ev.insert(1, message_start(json!({"input_tokens": 9, "output_tokens": 1})));
    let e = refused_stream(ev);
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("message_start")), "{e:?}");
    assert!(bill_is_unknown(&e), "{e:?}");
}

fn delta_event(index: u64, delta: Value) -> Value {
    json!({"type": "content_block_delta", "index": index, "delta": delta})
}

fn text_start(index: u64) -> Value {
    json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}})
}

#[test]
fn a_delta_that_cannot_be_placed_is_malformed_where_a_tool_could_be_meant() {
    let ms = || message_start(json!({"input_tokens": 5, "output_tokens": 1}));
    let call = |extra: Vec<Value>, open: bool| {
        let mut ev = vec![ms(), text_start(0), block_stop(0), tool_start(1, "t", json!({}))];
        ev.extend(extra);
        if !open {
            ev.extend([input_delta(1, "{\"code\":\"1\"}"), block_stop(1)]);
        }
        ev.extend(stop_with("tool_use", 9));
        ev
    };
    let bad: Vec<(&str, Vec<Value>)> = vec![
        ("no type, tool open", call(vec![delta_event(1, json!({"partial_json": "{}"}))], true)),
        ("non-string type, tool open", call(vec![delta_event(1, json!({"type": 5}))], true)),
        ("unknown type, tool open", call(vec![delta_event(1, json!({"type": "mystery_delta"}))], true)),
        (
            "unknown type, tool open, another block",
            call(vec![delta_event(0, json!({"type": "mystery_delta"}))], true),
        ),
        ("no type, tool open, another block", call(vec![delta_event(0, json!({}))], true)),
        (
            "text delta for the open tool",
            call(vec![delta_event(1, json!({"type": "text_delta", "text": "x"}))], true),
        ),
        (
            "text delta for the closed tool",
            call(vec![delta_event(1, json!({"type": "text_delta", "text": "x"}))], false),
        ),
        (
            "unknown delta for the closed tool",
            call(vec![delta_event(1, json!({"type": "mystery_delta"}))], false),
        ),
        ("no type, closed tool", call(vec![delta_event(1, json!({}))], false)),
        (
            "thinking delta for the closed tool",
            call(vec![delta_event(1, json!({"type": "thinking_delta", "thinking": "x"}))], false),
        ),
    ];
    for (name, ev) in bad {
        let e = refused_stream(ev);
        assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("malformed")), "{name}: {e:?}");
        assert!(bill_is_unknown(&e), "{name}: {e:?}");
    }
    // A delta of a type this client does not know, for a block that is no tool, with no tool open, is skipped (the
    // API adds delta types); one with no type or a type that is no string never is.
    let text_turn = |d: Value| {
        let mut ev = vec![ms(), text_start(0), delta_event(0, d), block_stop(0)];
        ev.extend(stop_with("end_turn", 9));
        ev
    };
    let ok = run(
        &Mock::start(vec![Reply::sse(vec![sse(&text_turn(
            json!({"type": "citations_delta", "citation": {}}),
        ))])])
        .client(api_key()),
        &request(),
    )
    .0;
    assert!(ok.is_ok(), "{ok:?}");
    for d in [json!({}), json!({"type": 7}), json!({"type": null})] {
        let e = refused_stream(text_turn(d.clone()));
        assert!(bill_is_unknown(&e), "{d}: {e:?}");
    }
}

#[test]
fn nested_cache_creation_counts_join_the_maximum_and_thinking_never_exceeds_the_output() {
    let stream = |start: Value, end: Value| {
        let mut ev = text_stream(&["x"]);
        ev[0] = message_start(start);
        let at = ev.len() - 2;
        ev[at]["usage"] = end;
        ev
    };
    let run_ok =
        |ev: Vec<Value>| run(&Mock::start(vec![Reply::sse(vec![sse(&ev)])]).client(api_key()), &request()).0;
    let nested = json!({"ephemeral_5m_input_tokens": 100, "ephemeral_1h_input_tokens": 50});
    // Only the nested counts: their sum is the cache write.
    let r = run_ok(stream(
        json!({"input_tokens": 10, "output_tokens": 1, "cache_creation": nested}),
        json!({"output_tokens": 7}),
    ))
    .unwrap();
    assert_eq!((r.usage.cache_write, r.known.cache_write), (150, true));
    // The flat count and the nested sum: the larger.
    for (flat, want) in [(120, 150), (400, 400)] {
        let r = run_ok(stream(
            json!({"input_tokens": 10, "output_tokens": 1, "cache_creation_input_tokens": flat, "cache_creation": nested}),
            json!({"output_tokens": 7}),
        ))
        .unwrap();
        assert_eq!(r.usage.cache_write, want, "flat {flat}");
    }
    // The nested counts of a later event count as well.
    let r = run_ok(stream(
        json!({"input_tokens": 10, "output_tokens": 1, "cache_creation_input_tokens": 20}),
        json!({"output_tokens": 7, "cache_creation": {"ephemeral_1h_input_tokens": 60}}),
    ))
    .unwrap();
    assert_eq!(r.usage.cache_write, 60);
    // Thinking tokens are part of the output: more of them than output is a contradiction.
    let r = run_ok(stream(
        json!({"input_tokens": 10, "output_tokens": 1}),
        json!({"output_tokens": 7, "output_tokens_details": {"thinking_tokens": 7}}),
    ));
    assert!(r.is_ok(), "{r:?}");
    let e = run_ok(stream(
        json!({"input_tokens": 10, "output_tokens": 1}),
        json!({"output_tokens": 7, "output_tokens_details": {"thinking_tokens": 9}}),
    ))
    .unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
    // A count that is no number is an unknown bill.
    let e = run_ok(stream(
        json!({"input_tokens": 10, "output_tokens": 1, "cache_creation": {"ephemeral_5m_input_tokens": "many"}}),
        json!({"output_tokens": 7}),
    ))
    .unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
}

#[test]
fn an_http_error_with_more_thinking_than_output_is_an_unknown_bill() {
    let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "x"},
        "usage": {"input_tokens": 5, "output_tokens": 2, "output_tokens_details": {"thinking_tokens": 9}}});
    let mut reply = Reply::error(529, "overloaded_error", "x");
    reply.chunks = vec![body.to_string().into_bytes()];
    let e = run(&Mock::start(vec![reply]).client(api_key()), &request()).0.unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
}

#[test]
fn a_text_block_whose_text_is_not_a_string_is_malformed() {
    for block in
        [json!({"type": "text", "text": 5}), json!({"type": "text", "text": null}), json!({"type": "text"})]
    {
        let mut ev = vec![
            message_start(json!({"input_tokens": 5, "output_tokens": 1})),
            json!({"type": "content_block_start", "index": 0, "content_block": block}),
            delta_event(0, json!({"type": "text_delta", "text": "lost"})),
            block_stop(0),
        ];
        ev.extend(stop_with("end_turn", 9));
        let e = refused_stream(ev);
        assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("malformed")), "{block}: {e:?}");
        assert!(bill_is_unknown(&e), "{block}: {e:?}");
    }
}

#[test]
fn a_stream_that_reported_no_usage_is_an_unknown_bill_not_a_known_zero() {
    for ev in [
        vec![json!({"type": "message_stop"})],
        vec![json!({"type": "ping"}), json!({"type": "message_stop"})],
    ] {
        let e = refused_stream(ev);
        assert!(bill_is_unknown(&e), "{e:?}");
    }
}

fn pad(n: usize) -> Vec<u8> {
    let mut line = b": ".to_vec();
    line.resize(n - 1, b'x');
    line.push(b'\n');
    line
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
fn the_tail_after_an_error_event_is_counted_from_the_event_not_from_the_reads() {
    let err = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "x", "usage": {"input_tokens": 5, "output_tokens": 1}}});
    let head = sse(&[message_start(json!({"input_tokens": 5, "output_tokens": 1})), err]);
    let ping = || sse(&[json!({"type": "ping"})]);
    let seven = [8189; 7].to_vec();
    // (name, comments, last piece, what every way of reading must give)
    type Case = (&'static str, Vec<usize>, Vec<u8>, fn(&str) -> bool);
    let cases: Vec<Case> = vec![
        ("8 x 8189, then an event", vec![8189; 8], ping(), is_unknown_bill),
        ("comments to the limit, then an event", [seven.clone(), vec![8213]].concat(), ping(), is_bill_of_6),
        ("one byte short of the limit", [seven.clone(), vec![8212]].concat(), ping(), is_unknown_bill),
        ("ends inside a comment at the limit", vec![], pad(65537)[..65536].to_vec(), is_unknown_bill),
        ("ends with a whole comment at the limit", vec![], pad(65536), is_bill_of_6),
    ];
    for (name, pads, last, want_kind) in cases {
        let mut writes = vec![head.clone()];
        writes.extend(pads.iter().map(|n| pad(*n)));
        writes.push(last);
        let whole = writes.concat();
        let want =
            outcome(run(&Mock::start(vec![Reply::sse(vec![whole.clone()])]).client(api_key()), &request()).0);
        assert!(want_kind(&want), "{name}: {want}");
        let got = outcome(run(&Mock::start(vec![Reply::sse(writes)]).client(api_key()), &request()).0);
        assert_eq!(got, want, "{name}, one write per comment");
        let comments: usize = pads.iter().sum();
        let marks = [head.len(), head.len() + 65536, head.len() + comments, whole.len()];
        let mut cuts: Vec<usize> = marks.iter().flat_map(|m| m.saturating_sub(24)..m + 24).collect();
        cuts.extend((1..whole.len()).step_by(4999));
        cuts.retain(|c| *c > 0 && *c < whole.len());
        cuts.sort_unstable();
        cuts.dedup();
        thread::scope(|s| {
            for part in cuts.chunks(cuts.len().div_ceil(4).max(1)) {
                let (want, whole) = (&want, &whole);
                s.spawn(move || {
                    for &cut in part {
                        let reply = Reply::sse(vec![whole[..cut].to_vec(), whole[cut..].to_vec()]);
                        let got = outcome(run(&Mock::start(vec![reply]).client(api_key()), &request()).0);
                        assert_eq!(&got, want, "{name}, cut at {cut} of {}", whole.len());
                    }
                });
            }
        });
    }
}

#[test]
fn a_line_is_judged_by_its_own_size_not_by_what_a_read_brought() {
    let stream = |len: usize| {
        let mut line = b": ".to_vec();
        line.resize(len, b'x');
        line.push(b'\n');
        [line, sse(&text_stream(&["x"]))].concat()
    };
    let ok = stream(16_777_215);
    let aligned =
        outcome(run(&Mock::start(vec![Reply::sse(vec![ok.clone()])]).client(api_key()), &request()).0);
    assert!(is_ok(&aligned), "{aligned}");
    let pieces = ok.chunks(1_000_003).map(<[u8]>::to_vec).collect();
    let odd = outcome(run(&Mock::start(vec![Reply::sse(pieces)]).client(api_key()), &request()).0);
    assert_eq!(odd, aligned);
    let pieces = stream(16_777_217).chunks(1_000_003).map(<[u8]>::to_vec).collect();
    let e = run(&Mock::start(vec![Reply::sse(pieces)]).client(api_key()), &request()).0.unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(m) if m.contains("too large")), "{e:?}");
    assert!(bill_is_unknown(&e), "{e:?}");
}

// Round 16.

fn usage_stream(start: Value, end: Value) -> Vec<Value> {
    let mut ev = text_stream(&["x"]);
    ev[0] = message_start(start);
    let at = ev.len() - 2;
    ev[at]["usage"] = end;
    ev
}

fn run_events(ev: Vec<Value>) -> Result<ader_llm::Response, LlmError> {
    run(&Mock::start(vec![Reply::sse(vec![sse(&ev)])]).client(api_key()), &request()).0
}

#[test]
fn every_event_has_a_string_type_and_an_unknown_one_is_skipped_only_while_no_tool_is_open() {
    let pieces = |middle: Value| {
        let mut ev = vec![
            message_start(json!({"input_tokens": 5, "output_tokens": 1})),
            tool_start(0, "t", json!({})),
        ];
        ev.extend([input_delta(0, "{\"code\":\"return 4"), middle, input_delta(0, "2\"}"), block_stop(0)]);
        ev.extend(stop_with("tool_use", 9));
        ev
    };
    let typeless = json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "9"}});
    for middle in [
        typeless,
        json!({"type": 5, "index": 0, "delta": {"type": "input_json_delta", "partial_json": "9"}}),
        json!({"type": null}),
        json!({"type": "mystery_event"}),
    ] {
        let e = run_events(pieces(middle.clone())).unwrap_err();
        assert!(bill_is_unknown(&e), "{middle}: {e:?}");
    }
    // With no tool open an event type the API may add later is skipped, and one with no type never is.
    let mut ev = text_stream(&["x"]);
    ev.insert(2, json!({"type": "mystery_event", "data": 1}));
    assert!(run_events(ev).is_ok());
    for bad in [json!({"data": 1}), json!({"type": 7}), json!({"type": null})] {
        let mut ev = text_stream(&["x"]);
        ev.insert(2, bad.clone());
        let e = run_events(ev).unwrap_err();
        assert!(bill_is_unknown(&e), "{bad}: {e:?}");
    }
}

#[test]
fn the_message_starts_the_stream_and_has_no_stop_reason_yet() {
    for first in [
        json!({"type": "ping"}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "message_stop"}),
    ] {
        let mut ev = text_stream(&["x"]);
        ev.insert(0, first.clone());
        let e = run_events(ev).unwrap_err();
        assert!(bill_is_unknown(&e), "{first}: {e:?}");
    }
    for reason in [json!("end_turn"), json!("tool_use"), json!(5)] {
        let mut ev = text_stream(&["x"]);
        ev[0]["message"]["stop_reason"] = reason.clone();
        let e = run_events(ev).unwrap_err();
        assert!(bill_is_unknown(&e), "{reason}: {e:?}");
    }
    let mut ev = text_stream(&["x"]);
    ev[0]["message"]["stop_reason"] = Value::Null;
    assert!(run_events(ev).is_ok());
    // An error before the message starts is still the API's answer, and a retry stays possible.
    let err = json!({"type": "error", "error": {"type": "overloaded_error", "message": "x"}});
    let mock = Mock::start(vec![
        Reply::sse(vec![sse(std::slice::from_ref(&err))]),
        Reply::sse(vec![sse(&text_stream(&["x"]))]),
    ]);
    assert!(run(&mock.client(api_key()), &request()).0.is_ok());
}

#[test]
fn cache_lifetimes_are_maxima_of_their_own_summed_and_then_joined_with_the_flat_count() {
    // 100 five-minute writes in one event and 80 one-hour writes in another: 180 of cache, 186 in all.
    let r = run_events(usage_stream(
        json!({"input_tokens": 5, "output_tokens": 1, "cache_creation": {"ephemeral_5m_input_tokens": 100}}),
        json!({"output_tokens": 1, "cache_creation": {"ephemeral_1h_input_tokens": 80}}),
    ))
    .unwrap();
    assert_eq!((r.usage.cache_write, r.billing().budget_tokens()), (180, Some(186)));
    // The same counts in `message.usage` and at the top level of an event: the larger of each lifetime.
    let mut ev = usage_stream(
        json!({"input_tokens": 5, "output_tokens": 1, "cache_creation": {"ephemeral_5m_input_tokens": 100, "ephemeral_1h_input_tokens": 10}}),
        json!({"output_tokens": 1, "cache_creation": {"ephemeral_5m_input_tokens": 60, "ephemeral_1h_input_tokens": 80}}),
    );
    let stop = ev.len() - 1;
    ev[stop]["usage"] = json!({"cache_creation": {"ephemeral_5m_input_tokens": 100}});
    assert_eq!(run_events(ev).unwrap().usage.cache_write, 180);
    // The flat count is a floor under the sum, never added to it.
    for (flat, want) in [(150, 180), (300, 300)] {
        let r = run_events(usage_stream(
            json!({"input_tokens": 5, "output_tokens": 1, "cache_creation_input_tokens": flat, "cache_creation": {"ephemeral_5m_input_tokens": 100}}),
            json!({"output_tokens": 1, "cache_creation": {"ephemeral_1h_input_tokens": 80}}),
        ))
        .unwrap();
        assert_eq!(r.usage.cache_write, want, "flat {flat}");
    }
}

#[test]
fn thinking_tokens_without_output_tokens_are_an_unknown_bill() {
    let e = run_events(usage_stream(
        json!({"input_tokens": 5}),
        json!({"output_tokens_details": {"thinking_tokens": 3}}),
    ))
    .unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
    let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "x"},
        "usage": {"output_tokens_details": {"thinking_tokens": 3}}});
    let mut reply = Reply::error(529, "overloaded_error", "x");
    reply.chunks = vec![body.to_string().into_bytes()];
    let e = run(&Mock::start(vec![reply]).client(api_key()), &request()).0.unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
}

#[test]
fn one_hour_cache_writes_cost_twice_the_input_price_and_an_unsplit_count_is_bounded_above() {
    let mock = Mock::start(vec![]);
    let client = mock.client(api_key());
    let price = |start: Value| {
        let r = run_events(usage_stream(start, json!({"output_tokens": 7}))).unwrap();
        client.price_billing("claude-haiku-5-5", &r.billing()).unwrap()
    };
    let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-12, "{a} against {b}");
    // Input 10 and output 7 cost 0.0000045 at Haiku 5.5's prices.
    close(
        price(
            json!({"input_tokens": 10, "output_tokens": 1, "cache_creation": {"ephemeral_1h_input_tokens": 1000}}),
        ),
        0.0002045,
    );
    close(
        price(
            json!({"input_tokens": 10, "output_tokens": 1, "cache_creation": {"ephemeral_5m_input_tokens": 1000}}),
        ),
        0.0001295,
    );
    close(
        price(
            json!({"input_tokens": 10, "output_tokens": 1, "cache_creation": {"ephemeral_5m_input_tokens": 600, "ephemeral_1h_input_tokens": 400}}),
        ),
        0.0001595,
    );
    // Only the flat count: the lifetime is not known, so the price is the upper bound (all at the 1-hour rate).
    close(
        price(json!({"input_tokens": 10, "output_tokens": 1, "cache_creation_input_tokens": 1000})),
        0.0002045,
    );
    // A flat count above the split: the rest is bounded the same way.
    close(
        price(
            json!({"input_tokens": 10, "output_tokens": 1, "cache_creation_input_tokens": 1000, "cache_creation": {"ephemeral_5m_input_tokens": 600}}),
        ),
        0.0001595,
    );
    // No cache writes: the plain price.
    close(price(json!({"input_tokens": 10, "output_tokens": 1})), 0.0000045);
}

// Round 17.

/// The events as an SSE body, each with the `event:` name given for it (the type of the event when none).
fn sse_named(events: &[(Option<&str>, Value)]) -> Vec<u8> {
    let mut out = String::new();
    for (name, e) in events {
        if let Some(name) = name.or_else(|| e["type"].as_str()) {
            out.push_str(&format!("event: {name}\n"));
        }
        out.push_str(&format!("data: {e}\n\n"));
    }
    out.into_bytes()
}

#[test]
fn the_event_name_must_be_the_type_of_the_event() {
    let mut ev =
        vec![message_start(json!({"input_tokens": 5, "output_tokens": 1})), tool_start(0, "t", json!({}))];
    ev.push(input_delta(0, "{\"code\":\"return 4"));
    let mid = input_delta(0, "2\"}");
    ev.extend([block_stop(0)]);
    ev.extend(stop_with("tool_use", 9));
    let named = |name: &str| {
        let mut all: Vec<(Option<&str>, Value)> = ev.iter().map(|e| (None, e.clone())).collect();
        all.insert(3, (Some(if name.is_empty() { "content_block_delta" } else { name }), mid.clone()));
        sse_named(&all)
    };
    // The same event under the name `content_block_delta` is the one it says it is.
    let r = run(&Mock::start(vec![Reply::sse(vec![named("")])]).client(api_key()), &request()).0.unwrap();
    assert_eq!(r.tool_uses[0].input, json!({"code": "return 42"}));
    // Under the name of another event it is two things at once: malformed.
    for other in ["ping", "message_delta", "mystery"] {
        let e = run(&Mock::start(vec![Reply::sse(vec![named(other)])]).client(api_key()), &request())
            .0
            .unwrap_err();
        assert!(bill_is_unknown(&e), "{other}: {e:?}");
    }
    // The type `ping` that carries an input delta, under the name of a delta (the repro).
    let ping =
        json!({"type": "ping", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "9"}});
    let mut all: Vec<(Option<&str>, Value)> = ev.iter().map(|e| (None, e.clone())).collect();
    all.insert(3, (Some("content_block_delta"), ping));
    let e = run(&Mock::start(vec![Reply::sse(vec![sse_named(&all)])]).client(api_key()), &request())
        .0
        .unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
    // A stream with no event: lines at all is read by the types.
    let mut body = Vec::new();
    for e in &text_stream(&["x"]) {
        body.extend_from_slice(format!("data: {e}\n\n").as_bytes());
    }
    assert!(run(&Mock::start(vec![Reply::sse(vec![body])]).client(api_key()), &request()).0.is_ok());
}

#[test]
fn after_message_stop_the_body_is_read_to_its_end_within_the_bound() {
    let whole = || sse(&text_stream(&["hi"]));
    // Any event, a usage event included, makes the bill unknown.
    for late in [
        json!({"type": "ping"}),
        json!({"type": "message_delta", "delta": {}, "usage": {"output_tokens": 999}}),
        json!({"type": "message_stop"}),
    ] {
        let body = [whole(), sse(std::slice::from_ref(&late))].concat();
        let e = run(&Mock::start(vec![Reply::sse(vec![body])]).client(api_key()), &request()).0.unwrap_err();
        assert!(bill_is_unknown(&e), "{late}: {e:?}");
    }
    // A line cut off at the end of the body, too.
    let body = [whole(), b"event: pi".to_vec()].concat();
    let e = run(&Mock::start(vec![Reply::sse(vec![body])]).client(api_key()), &request()).0.unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
    // Comments and blank lines are nothing.
    let body = [whole(), b": keep-alive\n\n\n".to_vec()].concat();
    assert!(run(&Mock::start(vec![Reply::sse(vec![body])]).client(api_key()), &request()).0.is_ok());
    // A body shorter than its Content-Length: the connection broke after the message, and what it still owed is unknown.
    let mut reply = Reply::sse(vec![whole()]);
    reply.headers.push(("content-length", "100000".into()));
    let e = run(&Mock::start(vec![reply]).client(api_key()), &request()).0.unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
    // Silence until the bound is a clean end.
    let mut reply = Reply::sse(vec![whole()]);
    reply.stall = Duration::from_secs(20);
    let started = std::time::Instant::now();
    assert!(run(&Mock::start(vec![reply]).client(api_key()), &request()).0.is_ok());
    assert!(started.elapsed() < Duration::from_secs(5), "waited {:?}", started.elapsed());
}

#[test]
fn a_cost_that_an_anthropic_compatible_router_reports_is_booked_like_draht_books_it() {
    let mock = Mock::start(vec![]);
    let client = mock.client(api_key());
    // draht's production-derived fixture (anthropic-sse-parsing.test.ts): 12 in, 5 out, cost 0.004.
    let r = run_events(usage_stream(
        json!({"input_tokens": 12, "output_tokens": 1}),
        json!({"output_tokens": 5, "cost": 0.004, "is_byok": false, "cost_details": {"upstream_inference_cost": 0.003}}),
    ))
    .unwrap();
    assert_eq!((r.usage.input, r.usage.output, r.reported_cost_usd), (12, 5, Some(0.004)));
    // The reported cost wins over a table price, and is the price of a model the table does not know.
    assert_eq!(client.price_billing("anthropic/claude-haiku-4.5", &r.billing()), Some(0.004));
    assert_eq!(client.price_billing("claude-haiku-5-5", &r.billing()), Some(0.004));
    // A call on the caller's own key: the fee and the upstream cost.
    let r = run_events(usage_stream(
        json!({"input_tokens": 12, "output_tokens": 1}),
        json!({"output_tokens": 5, "cost": 0.1, "is_byok": true, "cost_details": {"upstream_inference_cost": 0.9}}),
    ))
    .unwrap();
    assert_eq!(r.reported_cost_usd, Some(1.0));
    // The pieces in two events, in either order.
    for (a, b) in [
        (
            json!({"cost": 0, "is_byok": true, "cost_details": {"upstream_inference_cost": 0}}),
            json!({"cost_details": {"upstream_inference_prompt_cost": 0.6, "upstream_inference_completions_cost": 0.3}}),
        ),
        (
            json!({"cost_details": {"upstream_inference_prompt_cost": 0.6, "upstream_inference_completions_cost": 0.3}}),
            json!({"cost": 0, "is_byok": true, "cost_details": {"upstream_inference_cost": 0}}),
        ),
    ] {
        let mut ev =
            usage_stream(json!({"input_tokens": 12, "output_tokens": 1}), json!({"output_tokens": 5}));
        ev[0]["message"]["usage"].as_object_mut().unwrap().extend(a.as_object().unwrap().clone());
        let at = ev.len() - 2;
        ev[at]["usage"].as_object_mut().unwrap().extend(b.as_object().unwrap().clone());
        let c = run_events(ev).unwrap().reported_cost_usd.unwrap();
        assert!((c - 0.9).abs() < 1e-9, "{c}");
    }
    // A cost that is not a cost is an unknown bill.
    let e = run_events(usage_stream(
        json!({"input_tokens": 12, "output_tokens": 1}),
        json!({"output_tokens": 5, "cost": "free"}),
    ))
    .unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
    // An HTTP 503 whose usage is only a cost: booked, over the budget's reach, and not retried for free.
    let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "x"}, "usage": {"cost": 0.9}});
    let mut reply = Reply::error(503, "overloaded_error", "x");
    reply.chunks = vec![body.to_string().into_bytes()];
    let mock = Mock::start(vec![reply, Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
    let b = e.billing().expect("billed");
    assert_eq!((b.reported_cost_usd, b.budget_tokens()), (Some(0.9), None), "{e:?}");
    assert_eq!(mock.requests(), 1, "an attempt that billed $0.90 is not retried");
}

// Round 18.

#[test]
fn a_message_that_starts_with_content_is_malformed() {
    for content in [json!([{"type": "text", "text": "hi"}]), json!("hi"), json!({"a": 1})] {
        let mut ev = text_stream(&["x"]);
        ev[0]["message"]["content"] = content.clone();
        let e = run_events(ev).unwrap_err();
        assert!(bill_is_unknown(&e), "{content}: {e:?}");
    }
    for content in [json!([]), json!(null)] {
        let mut ev = text_stream(&["x"]);
        ev[0]["message"]["content"] = content;
        assert!(run_events(ev).is_ok());
    }
}

#[test]
fn the_iterations_of_a_compaction_are_summed_and_the_larger_of_that_and_the_top_level_is_billed() {
    // The documented example (compaction): the top level is the last iteration only.
    let ev = usage_stream(
        json!({"input_tokens": 45000, "output_tokens": 1}),
        json!({"input_tokens": 45000, "output_tokens": 1234, "iterations": [
            {"type": "compaction", "input_tokens": 180000, "output_tokens": 3500},
            {"type": "message", "input_tokens": 23000, "output_tokens": 1000}]}),
    );
    let r = run_events(ev).unwrap();
    assert_eq!((r.usage.input, r.usage.output, r.billing().budget_tokens()), (203_000, 4_500, Some(207_500)));
    // The cache counts of the iterations are summed too; a top level above the sum stays.
    let ev = usage_stream(
        json!({"input_tokens": 9, "output_tokens": 1}),
        json!({"input_tokens": 10, "output_tokens": 900, "cache_read_input_tokens": 70, "iterations": [
            {"input_tokens": 4, "output_tokens": 100, "cache_read_input_tokens": 30},
            {"input_tokens": 5, "output_tokens": 200, "cache_read_input_tokens": 60}]}),
    );
    let r = run_events(ev).unwrap();
    assert_eq!((r.usage.input, r.usage.output, r.usage.cache_read), (10, 900, 90));
    // Validated like any count; and `iterations` is a list of objects.
    for bad in [
        json!([{"input_tokens": 1.5}]),
        json!([{"output_tokens": "9"}]),
        json!([{"cache_creation": {"ephemeral_5m_input_tokens": -1}}]),
        json!([5]),
        json!({"input_tokens": 1}),
        json!("x"),
    ] {
        let ev = usage_stream(
            json!({"input_tokens": 12, "output_tokens": 1}),
            json!({"output_tokens": 5, "iterations": bad.clone()}),
        );
        let e = run_events(ev).unwrap_err();
        assert!(bill_is_unknown(&e), "{bad}: {e:?}");
    }
}

#[test]
fn only_recognised_counts_are_validated_on_anthropic_too() {
    // Fields the provider does not read are ignored, whatever their type.
    let ev = usage_stream(
        json!({"input_tokens": 12, "output_tokens": 1, "service_tier": "standard", "future": {"x": "y"}}),
        json!({"output_tokens": 5, "server_tool_use": {"web_search_requests": "many"}, "inference_geo": 7}),
    );
    assert_eq!(run_events(ev).unwrap().usage.output, 5);
    // A recognised count that is no number is malformed wherever it is.
    for bad in [
        json!({"deep": {"input_tokens": "3"}}),
        json!({"cache_creation": {"ephemeral_1h_input_tokens": {"a": 1}}}),
    ] {
        let ev = usage_stream(json!({"input_tokens": 12, "output_tokens": 1}), {
            let mut u = json!({"output_tokens": 5});
            u.as_object_mut().unwrap().extend(bad.as_object().unwrap().clone());
            u
        });
        let e = run_events(ev).unwrap_err();
        assert!(bill_is_unknown(&e), "{bad}: {e:?}");
    }
}

#[test]
fn a_byok_charge_that_is_partly_known_is_unknown_on_anthropic_and_never_priced_from_the_table() {
    let mock = Mock::start(vec![]);
    let client = mock.client(api_key());
    for details in [
        json!({"upstream_inference_cost": 0}),
        json!({"upstream_inference_cost": null, "upstream_inference_prompt_cost": 0.6}),
        json!({"upstream_inference_completions_cost": 0.3}),
    ] {
        let ev = usage_stream(
            json!({"input_tokens": 12, "output_tokens": 1}),
            json!({"output_tokens": 5, "cost": 0.1, "is_byok": true, "cost_details": details.clone()}),
        );
        let r = run_events(ev).unwrap();
        assert!(r.billing().budget_tokens().is_none() && r.reported_cost_usd.is_none(), "{details}: {r:?}");
        assert_eq!(r.known, ader_llm::UsageKnown::NONE, "{details}");
        // The table price of a Claude model is not a fallback: no count is known for it to price.
        assert!(!r.billing().known.input, "{details}");
        let _ = &client;
        // The same in an HTTP error body.
        let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "x"},
            "usage": {"cost": 0.1, "is_byok": true, "cost_details": details.clone()}});
        let mut reply = Reply::error(503, "overloaded_error", "x");
        reply.chunks = vec![body.to_string().into_bytes()];
        let mock = Mock::start(vec![reply, Reply::sse(vec![sse(&text_stream(&["x"]))])]);
        let e = run(&mock.client(api_key()), &request()).0.unwrap_err();
        assert!(bill_is_unknown(&e) && e.billing().unwrap().reported_cost_usd.is_none(), "{details}: {e:?}");
        assert_eq!(mock.requests(), 1);
    }
    // The pieces in two events complete it, either way round.
    let (a, b) = (
        json!({"cost": 0.1, "is_byok": true, "cost_details": {"upstream_inference_cost": 0}}),
        json!({"cost_details": {"upstream_inference_prompt_cost": 0.6, "upstream_inference_completions_cost": 0.3}}),
    );
    for (first, second) in [(a.clone(), b.clone()), (b, a)] {
        let mut ev =
            usage_stream(json!({"input_tokens": 12, "output_tokens": 1}), json!({"output_tokens": 5}));
        ev[0]["message"]["usage"].as_object_mut().unwrap().extend(first.as_object().unwrap().clone());
        let at = ev.len() - 2;
        ev[at]["usage"].as_object_mut().unwrap().extend(second.as_object().unwrap().clone());
        let c = run_events(ev).unwrap().reported_cost_usd.unwrap();
        assert!((c - 1.0).abs() < 1e-9, "{c}");
    }
}

#[test]
fn a_reported_cost_never_lowers_the_bill_below_the_table_price_on_anthropic() {
    let mock = Mock::start(vec![]);
    let client = mock.client(api_key());
    // 1,000,000 input tokens of Haiku 5.5 cost 0.10 USD.
    let call = |cost: f64| {
        run_events(usage_stream(
            json!({"input_tokens": 1_000_000, "output_tokens": 1}),
            json!({"output_tokens": 0, "cost": cost}),
        ))
        .unwrap()
    };
    let low = call(0.01);
    let table = client.price_billing("claude-haiku-5-5", &low.billing()).unwrap();
    assert!(table >= 0.10 - 1e-9, "{table}");
    assert_eq!(client.price_billing("claude-haiku-5-5", &call(5.0).billing()), Some(5.0));
}

#[test]
fn a_bare_data_line_after_message_stop_is_an_event() {
    let whole = || sse(&text_stream(&["x"]));
    for late in [&b"data\n\n"[..], b"data\r\n\r\n", b"data\n"] {
        let body = [whole(), late.to_vec()].concat();
        let e = run(&Mock::start(vec![Reply::sse(vec![body])]).client(api_key()), &request()).0.unwrap_err();
        assert!(bill_is_unknown(&e), "{late:?}: {e:?}");
    }
}

// Round 19.

#[test]
fn review_deferred_messages_total_is_a_floor_for_the_budget() {
    let ev = usage_stream(
        json!({"input_tokens": 1300, "output_tokens": 1}),
        json!({"input_tokens": 1300, "output_tokens": 60, "cost": 0.012,
            "deferred_tools_details": {"turns": 2, "prompt_tokens": 2300, "completion_tokens": 100, "total_tokens": 2400}}),
    );
    let r = run_events(ev).unwrap();
    assert_eq!((r.billing().budget_tokens(), r.total_tokens), (Some(2400), Some(2400)));
    // In an HTTP error body, too.
    let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "x"},
        "usage": {"input_tokens": 1300, "output_tokens": 60, "deferred_tools_details": {"total_tokens": 2400}}});
    let mut reply = Reply::error(503, "overloaded_error", "x");
    reply.chunks = vec![body.to_string().into_bytes()];
    let mock = Mock::start(vec![reply, Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    let r = run(&mock.client(api_key()), &request()).0.unwrap();
    assert_eq!(r.earlier_attempts[0].budget_tokens(), Some(2400), "{:?}", r.earlier_attempts);
    // Validated like any count.
    for bad in [json!(1.5), json!("9"), json!(-1), json!({"a": 1})] {
        let ev = usage_stream(
            json!({"input_tokens": 1300, "output_tokens": 1}),
            json!({"output_tokens": 60, "deferred_tools_details": {"total_tokens": bad.clone()}}),
        );
        let e = run_events(ev).unwrap_err();
        assert!(bill_is_unknown(&e), "{bad}: {e:?}");
    }
}

fn compaction_stream(delta: Value) -> Vec<Value> {
    let mut ev = usage_stream(
        json!({"input_tokens": 45000, "output_tokens": 1}),
        json!({"input_tokens": 45000, "output_tokens": 1234, "iterations": [
            {"type": "compaction", "input_tokens": 180000, "output_tokens": 3500},
            {"type": "message", "input_tokens": 23000, "output_tokens": 1000}]}),
    );
    // The text block of `text_stream` is shifted behind the compaction block.
    for e in ev.iter_mut() {
        if let Some(i) = e.get_mut("index") {
            *i = json!(i.as_u64().unwrap() + 1);
        }
    }
    ev.splice(
        1..1,
        [
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "compaction", "content": null}}),
            json!({"type": "content_block_delta", "index": 0, "delta": delta}),
            json!({"type": "content_block_stop", "index": 0}),
        ],
    );
    ev
}

#[test]
fn review_compaction_summary_is_assembled_and_replayed() {
    let r = run_events(compaction_stream(
        json!({"type": "compaction_delta", "content": "Summary", "encrypted_content": null}),
    ))
    .unwrap();
    assert_eq!(r.blocks[0]["type"], "compaction");
    assert_eq!(r.blocks[0]["content"], "Summary");
    assert_eq!(r.billing().budget_tokens(), Some(207_500));
    // It goes back with the next request as it was received, with the encrypted form when there is one.
    let r = run_events(compaction_stream(
        json!({"type": "compaction_delta", "content": "Summary", "encrypted_content": "AbC=="}),
    ))
    .unwrap();
    assert_eq!(
        r.blocks[0],
        json!({"type": "compaction", "content": "Summary", "encrypted_content": "AbC=="})
    );
    let mut req = request();
    req.messages.push(Message::Assistant { blocks: r.blocks.clone() });
    let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    run(&mock.client(api_key()), &req).0.unwrap();
    assert_eq!(mock.first().1["messages"][1]["content"][0]["content"], "Summary");
    // A delta that carries something this client cannot place is a visible failure, not a silent loss.
    let e = run_events(compaction_stream(json!({"type": "future_delta", "payload": "x"}))).unwrap_err();
    assert!(matches!(e.kind(), LlmError::Stream(_)) && bill_is_unknown(&e), "{e:?}");
    let e = run_events(compaction_stream(json!({"type": "compaction_delta", "content": 5}))).unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
}

// Round 20.

#[test]
fn a_gateways_reasoning_delta_is_thinking_text() {
    // cc-max-proxy 0.1.1 sends the text of a thinking block as `reasoning_delta`.
    let ev = vec![
        message_start(json!({"input_tokens": 12, "output_tokens": 1})),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "reasoning_delta", "text": "think "}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "reasoning_delta", "text": "hard"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Done."}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ];
    let r = run_events(ev).unwrap();
    assert_eq!((r.text.as_str(), r.billing().budget_tokens()), ("Done.", Some(17)));
    assert_eq!(r.blocks[0]["thinking"], "think hard");
    // Anywhere else it carries something this client cannot place.
    let mut ev = text_stream(&["x"]);
    ev.insert(
        3,
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "reasoning_delta", "text": "t"}}),
    );
    let e = run_events(ev).unwrap_err();
    assert!(bill_is_unknown(&e), "{e:?}");
}

#[path = "anthropic/followups.rs"]
mod followups;
