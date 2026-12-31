//! `Provider::send_reporting` names every request a call makes, against a local mock. No network.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ader_llm::{
    Anthropic, Attempt, Auth, CacheTtl, LlmError, Message, OpenAi, OpenAiFlavor, Provider, Request, Tool,
};
use serde_json::json;

const KEY: &str = "sk-test-key-123456";
/// A request that brought no content.
const SENT: Attempt = Attempt::Sent { answer_began: false };

/// Answers one request per reply (status, content type, body); returns the URL and the number of requests seen.
fn mock(replies: Vec<(u16, &'static str, String)>) -> (String, Arc<AtomicUsize>) {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(AtomicUsize::new(0));
    let count = seen.clone();
    thread::spawn(move || {
        for (status, kind, body) in replies {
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
            count.fetch_add(1, Ordering::SeqCst);
            let head = format!("HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-type: {kind}\r\n\r\n");
            let _ = conn.write_all(head.as_bytes()).and_then(|()| conn.write_all(body.as_bytes()));
        }
    });
    (url, seen)
}

fn failure(status: u16, usage: Option<(u64, u64)>) -> (u16, &'static str, String) {
    let mut body = json!({"error": {"type": "e", "message": "m"}});
    if let Some((input, output)) = usage {
        body["usage"] = json!({"input_tokens": input, "output_tokens": output,
                               "prompt_tokens": input, "completion_tokens": output});
    }
    (status, "application/json", body.to_string())
}

fn anthropic_answer() -> (u16, &'static str, String) {
    let events = [
        json!({"type": "message_start", "message": {"id": "m", "model": "x",
               "usage": {"input_tokens": 5, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "ok"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ];
    let body = events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()));
    (200, "text/event-stream", body.collect())
}

fn openai_answer() -> (u16, &'static str, String) {
    let body = [
        json!({"id": "c", "choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": null}]}),
        json!({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        json!({"id": "c", "choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 2}}),
    ];
    let body: String = body.iter().map(|e| format!("data: {e}\n\n")).collect();
    (200, "text/event-stream", body + "data: [DONE]\n\n")
}

fn request(text: &str) -> Request {
    Request {
        model: "m".into(),
        system: vec![],
        tool: Tool { name: "t".into(), description: "d".into(), input_schema: json!({"type": "object"}) },
        messages: vec![Message::User { text: text.into(), cache: false }],
        max_tokens: 10,
        effort: None,
        cache_ttl: CacheTtl::default(),
        token_allowance: None,
    }
}

/// The error code of the call (`None`: answered), what it reported, and how many requests the server saw.
fn run(
    openai: bool,
    replies: Vec<(u16, &'static str, String)>,
    text: &str,
    cancel_after_failures: usize,
) -> (Option<&'static str>, Vec<Attempt>, usize) {
    let (url, seen) = mock(replies);
    // A cancel is set while the client waits to send again: the pause has to outlast a poll of the flag.
    let pause = Duration::from_millis(if cancel_after_failures == usize::MAX { 1 } else { 200 });
    let client: Box<dyn Provider> = if openai {
        let client = OpenAi::new(OpenAiFlavor::Compatible, url, Some(KEY.into()));
        Box::new(client.with_retry_backoff(pause))
    } else {
        Box::new(Anthropic::new(url, Auth::ApiKey(KEY.into())).with_retry_backoff(pause))
    };
    let cancel = AtomicBool::new(false);
    let mut attempts = Vec::new();
    let mut failures = 0;
    let result = client.send_reporting(&request(text), &cancel, &mut |_| {}, &mut |attempt| {
        attempts.push(attempt);
        if matches!(attempt, Attempt::Failed { .. }) {
            failures += 1;
            cancel.store(failures == cancel_after_failures, Ordering::SeqCst);
        }
    });
    (result.err().as_ref().map(LlmError::code), attempts, seen.load(Ordering::SeqCst))
}

fn failed(attempt: &Attempt) -> Option<(&'static str, Option<u64>)> {
    match attempt {
        Attempt::Sent { .. } => None,
        Attempt::Failed { outcome, billing, .. } => Some((outcome, billing.and_then(|b| b.budget_tokens()))),
    }
}

#[test]
fn every_request_of_a_call_is_reported_with_what_it_billed() {
    for openai in [false, true] {
        let answer = if openai { openai_answer() } else { anthropic_answer() };
        let replies = vec![failure(429, None), failure(529, Some((30, 4))), answer];
        let (error, attempts, seen) = run(openai, replies, "hi", usize::MAX);
        assert_eq!((error, seen), (None, 3), "openai: {openai}");
        let shape: Vec<_> = attempts.iter().map(failed).collect();
        assert_eq!(
            shape,
            [None, Some(("rate_limited", None)), None, Some(("overloaded", Some(34))), None],
            "openai: {openai}"
        );
    }
}

#[test]
fn a_failure_that_ends_the_call_is_the_result_and_not_reported_twice() {
    let (error, attempts, seen) = run(false, vec![failure(404, None)], "hi", usize::MAX);
    assert_eq!((error, attempts, seen), (Some("not_found"), vec![SENT], 1));
    let (error, attempts, seen) = run(true, (0..3).map(|_| failure(503, None)).collect(), "hi", usize::MAX);
    let started = attempts.iter().filter(|a| **a == SENT).count();
    assert_eq!((error, started, attempts.len(), seen), (Some("overloaded"), 3, 5, 3));
}

#[test]
fn a_call_that_sends_nothing_more_leaves_no_request_open() {
    // Refused by the client itself: the text is blank.
    let (error, attempts, seen) = run(false, vec![], " ", usize::MAX);
    assert_eq!((error, attempts, seen), (Some("invalid_request"), vec![], 0));
    // Cancelled while it waits to send again: the one request made is the one reported as failed.
    let (error, attempts, seen) = run(false, vec![failure(529, None)], "hi", 1);
    assert_eq!((error, seen), (Some("cancelled"), 1));
    assert_eq!(attempts.iter().map(failed).collect::<Vec<_>>(), [None, Some(("overloaded", None))]);
}

/// Runs a call with `prompt` against a server that reads `until` it has seen enough and then sets the cancel flag,
/// answering nothing. Returns all it could read, the error and what was reported.
fn cancelled_when(
    scheme: &str,
    prompt: &str,
    until: impl Fn(&[u8]) -> bool + Sync,
) -> (Vec<u8>, LlmError, Vec<Attempt>) {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        Anthropic::new(format!("{scheme}://{}", listener.local_addr().unwrap()), Auth::ApiKey(KEY.into()));
    let (cancel, gave_up) = (AtomicBool::new(false), AtomicBool::new(false));
    let mut attempts = Vec::new();
    thread::scope(|s| {
        let server = s.spawn(|| {
            let (mut conn, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0; 4096];
            while got.is_empty() || !until(&got) {
                match conn.read(&mut buf).unwrap() {
                    0 => break,
                    n => got.extend_from_slice(&buf[..n]),
                }
            }
            cancel.store(true, Ordering::SeqCst);
            // The connection stays open until the client has given up, and nothing is read before that.
            while !gave_up.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            let _ = conn.set_read_timeout(Some(Duration::from_millis(300)));
            let _ = conn.read_to_end(&mut got);
            got
        });
        let e = client.send_reporting(&request(prompt), &cancel, &mut |_| {}, &mut |a| attempts.push(a));
        gave_up.store(true, Ordering::SeqCst);
        (server.join().unwrap(), e.unwrap_err(), attempts)
    })
}

#[test]
fn a_cancel_before_the_request_left_reports_none_and_bills_nothing() {
    // The connection is there, but the server never answers the TLS handshake, so nothing of the request can go out.
    let (got, e, attempts) = cancelled_when("https", "PROMPT", |_| true);
    assert!(!got.is_empty(), "the handshake began");
    assert_eq!((e, attempts), (LlmError::Cancelled, vec![]));
}

#[test]
fn a_cancel_after_the_request_left_keeps_it_with_an_unknown_bill() {
    let (got, e, attempts) = cancelled_when("http", "PROMPT", |got| got.ends_with(b"}"));
    assert!(String::from_utf8_lossy(&got).contains("PROMPT"), "the whole request arrived");
    assert_eq!((e.kind(), &attempts[..]), (&LlmError::Cancelled, &[SENT][..]));
    let billing = e.billing().expect("a bill nobody knows");
    assert_eq!((billing.budget_tokens(), billing.reported_cost_usd), (None, None));
}

#[test]
fn a_cancel_during_the_upload_stops_it_and_bills_nothing() {
    // More than the two sockets can hold while the server does not read.
    let prompt = "x".repeat(24 << 20);
    let (got, e, attempts) = cancelled_when("http", &prompt, |got| got.windows(4).any(|w| w == b"\r\n\r\n"));
    assert!(got.len() < prompt.len(), "{} bytes arrived", got.len());
    assert_eq!((e, attempts), (LlmError::Cancelled, vec![]), "a request without its end is none");
}

/// A stream that brings `events` and then an overload.
fn cut_short(openai: bool, events: &[serde_json::Value]) -> (u16, &'static str, String) {
    let start = json!({"type": "message_start", "message": {"id": "m", "model": "x",
        "usage": {"input_tokens": 5, "output_tokens": 1}}});
    let error =
        json!({"type": "error", "error": {"type": "overloaded_error", "code": 529, "message": "busy"}});
    let body: String = (!openai)
        .then_some(&start)
        .into_iter()
        .chain(events)
        .chain([&error])
        .map(|e| format!("data: {e}\n\n"))
        .collect();
    (200, "text/event-stream", body)
}

#[test]
fn content_that_arrived_before_an_overload_is_reported_and_the_retries_stay() {
    let block = |b: serde_json::Value| json!({"type": "content_block_start", "index": 0, "content_block": b});
    let stop = json!({"type": "content_block_stop", "index": 0});
    let thinking = json!({"type": "thinking", "thinking": "hm", "signature": "s"});
    let stopped = json!({"type": "message_delta", "delta": {"stop_reason": "refusal"}});
    for (events, answer_began) in [
        (vec![], false),
        (vec![json!({"type": "ping"})], false),
        (vec![block(thinking), stop.clone()], true),
        (vec![block(json!({"type": "text", "text": ""})), stop.clone()], true),
        (vec![stopped], true),
    ] {
        // No event told of the content, so the same model is asked again as before.
        let replies = (0..3).map(|_| cut_short(false, &events)).collect();
        let (error, attempts, seen) = run(false, replies, "hi", usize::MAX);
        assert_eq!((error, seen), (Some("overloaded"), 3), "{events:?}");
        let sent: Vec<_> = attempts.iter().filter(|a| matches!(a, Attempt::Sent { .. })).collect();
        assert_eq!(sent, vec![&Attempt::Sent { answer_began }; 3], "{events:?}");
    }
    // Text was seen, and a second answer would repeat it.
    let text = block(json!({"type": "text", "text": "begun"}));
    let (error, attempts, seen) = run(false, vec![cut_short(false, &[text, stop])], "hi", usize::MAX);
    assert_eq!(
        (error, attempts, seen),
        (Some("stream_error"), vec![Attempt::Sent { answer_began: true }], 1)
    );
    // The same with a provider of the other format: a signature, or a reasoning that is still empty.
    let delta = |delta: serde_json::Value| json!({"id": "c", "choices": [{"index": 0, "delta": delta}]});
    for (event, answer_began) in [
        (delta(json!({"role": "assistant"})), false),
        (delta(json!({"extra_content": {"google": {"thought_signature": "c2ln"}}})), true),
        (delta(json!({"reasoning_content": ""})), true),
    ] {
        let replies = (0..3).map(|_| cut_short(true, std::slice::from_ref(&event))).collect();
        let (error, attempts, seen) = run(true, replies, "hi", usize::MAX);
        assert_eq!((error, seen), (Some("overloaded"), 3), "{event}");
        let sent: Vec<_> = attempts.iter().filter(|a| matches!(a, Attempt::Sent { .. })).collect();
        assert_eq!(sent, vec![&Attempt::Sent { answer_began }; 3], "{event}");
    }
    let reasoning = delta(json!({"reasoning": "hm"}));
    let (error, attempts, _) = run(true, vec![cut_short(true, &[reasoning])], "hi", usize::MAX);
    assert_eq!((error, attempts), (Some("stream_error"), vec![Attempt::Sent { answer_began: true }]));
}
