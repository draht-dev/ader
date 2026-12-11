//! End-to-end tests against a canned HTTP server on localhost. No network, no real API.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ader_llm::{
    cost_usd, Anthropic, Auth, LlmError, Message, Provider, Request, StopReason, StreamEvent, SystemBlock,
    Tool, Usage,
};
use serde_json::{json, Value};

const KEY: &str = "sk-ant-SECRET-key-123";
const TOKEN: &str = "oauth-SECRET-token-456";

struct Recorded {
    headers: HashMap<String, String>,
    body: Value,
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    chunks: Vec<Vec<u8>>,
}

impl Reply {
    fn sse(chunks: Vec<Vec<u8>>) -> Self {
        Reply { status: 200, headers: vec![("content-type", "text/event-stream".into())], chunks }
    }
    fn error(status: u16, kind: &str, message: &str) -> Self {
        let body = json!({"type": "error", "error": {"type": kind, "message": message}});
        Reply {
            status,
            headers: vec![("content-type", "application/json".into())],
            chunks: vec![body.to_string().into_bytes()],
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
}

impl Mock {
    /// Serves one reply per connection, in order, then stops listening.
    fn start(replies: Vec<Reply>) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        thread::spawn(move || {
            for reply in replies {
                let Ok((mut conn, _)) = listener.accept() else {
                    return;
                };
                let rec = read_request(&mut conn);
                seen2.lock().unwrap().push(rec);
                let _ = write_reply(&mut conn, &reply);
            }
        });
        Mock { url, seen }
    }

    fn client(&self, auth: Auth) -> Anthropic {
        Anthropic::new(self.url.clone(), auth).with_retry_backoff(Duration::from_millis(5))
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
    let mut data = Vec::new();
    let mut byte = [0u8; 1];
    while !data.ends_with(b"\r\n\r\n") {
        if conn.read(&mut byte).unwrap() == 0 {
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
    conn.read_exact(&mut body).unwrap();
    Recorded { headers, body: serde_json::from_slice(&body).unwrap() }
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
    Ok(())
}

fn sse(events: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for e in events {
        let name = e["type"].as_str().unwrap();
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
fn invalid_tool_json_is_an_error() {
    let mock = Mock::start(vec![Reply::sse(vec![sse(&tool_stream(
        &["{\"code\": \"unterminated"],
        "tool_use",
        true,
    ))])]);
    let r = run(&mock.client(api_key()), &request()).0;
    assert!(matches!(r, Err(LlmError::ToolInput(_))), "{r:?}");
}

#[test]
fn max_tokens_with_open_tool_input_is_an_error() {
    let mock =
        Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&["{\"code\": \"abc"], "max_tokens", false))])]);
    let r = run(&mock.client(api_key()), &request()).0;
    assert!(matches!(r, Err(LlmError::ToolInput(_))), "{r:?}");
}

#[test]
fn max_tokens_after_a_closed_tool_block_is_still_an_error() {
    // A truncated input can happen to be valid JSON; the turn must not run its tool.
    let mock =
        Mock::start(vec![Reply::sse(vec![sse(&tool_stream(&["{\"code\": \"1\"}"], "max_tokens", true))])]);
    let r = run(&mock.client(api_key()), &request()).0;
    assert!(matches!(r, Err(LlmError::ToolInput(_))), "{r:?}");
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
    assert_eq!(r, Err(LlmError::Auth("invalid x-api-key".into())));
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
    assert_eq!(r, Err(LlmError::RateLimited { retry_after: Some(Duration::ZERO) }));
    assert_eq!(mock.requests(), 3);
}

#[test]
fn overloaded_is_retried_then_reported() {
    let replies = (0..3).map(|_| Reply::error(529, "overloaded_error", "Overloaded")).collect();
    let mock = Mock::start(replies);
    let r = run(&mock.client(api_key()), &request()).0;
    assert_eq!(r, Err(LlmError::Overloaded));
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
    assert_eq!(
        r,
        Err(LlmError::Api { status: 404, kind: "not_found_error".into(), message: "model: nope".into() })
    );
}

#[test]
fn connection_refused_is_a_network_error_after_retries() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let client = Anthropic::new(format!("http://127.0.0.1:{port}"), api_key())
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
    assert_eq!(r, Err(LlmError::Stream("overloaded_error: Overloaded".into())));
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
    assert!(matches!(r, Err(LlmError::Stream(_))), "{r:?}");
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
    assert_eq!(r, Err(LlmError::Cancelled));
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
    let client = Anthropic::new("http://127.0.0.1:1".into(), api_key());
    let bearer = Anthropic::new("http://127.0.0.1:1".into(), Auth::BearerToken(TOKEN.into()));
    let mut out = vec![
        format!("{client:?}"),
        format!("{bearer:?}"),
        format!("{:?}", api_key()),
        format!("{:?}", Auth::BearerToken(TOKEN.into())),
    ];
    // Errors from real failing calls, including ones that echo the server's message.
    let mock = Mock::start(vec![Reply::error(401, "authentication_error", "invalid x-api-key")]);
    out.push(format!("{:?}", run(&mock.client(api_key()), &request()).0));
    let dead =
        Anthropic::new("http://127.0.0.1:1".into(), api_key()).with_retry_backoff(Duration::from_millis(1));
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
    // haiku: 0.10 + 0.50 + read 0.01 (0.1x input) + write 0.125
    assert!(close(cost_usd("claude-haiku-5-5", &u), 0.735));
    // sonnet: 2 + 10 + read 0.10 + write 2.5
    assert!(close(cost_usd("claude-sonnet-5-5", &u), 14.6));
    // opus: 4 + 20 + read 0.20 + write 5
    assert!(close(cost_usd("claude-opus-5-5", &u), 29.2));
    assert!(close(
        cost_usd("claude-sonnet-5-5", &Usage { input: 500, output: 100, ..Usage::default() }),
        0.002
    ));
    assert_eq!(cost_usd("claude-unknown", &u), None);
    assert_eq!(cost_usd("claude-haiku-5-5-20260101", &u), None);
}
