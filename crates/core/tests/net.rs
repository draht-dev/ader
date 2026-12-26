//! `net.fetch` in a whole task: declared to the model exactly when the configuration lists a host, and
//! then callable from its scripts.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;

use ader_config::{Config, NetRule};
use ader_core::{Agent, Prefix, Task};
use ader_engine::QuickJs;
use ader_llm::{
    LlmError, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage, UsageKnown,
};
use serde_json::json;

/// Runs one script, then ends the task.
struct OneScript {
    code: String,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Provider for OneScript {
    fn send(
        &self,
        request: &Request,
        _: &AtomicBool,
        _: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        let mut seen = self.seen.lock().unwrap();
        seen.push(request.clone());
        let input = json!({ "code": self.code });
        let (blocks, tool_uses, stop_reason) = if seen.len() == 1 {
            let block = json!({"type": "tool_use", "id": "t", "name": "codemode", "input": input});
            let call = ToolUse { id: "t".into(), name: "codemode".into(), input, invalid: None };
            (vec![block], vec![call], StopReason::ToolUse)
        } else {
            (vec![json!({"type": "text", "text": "done"})], Vec::new(), StopReason::EndTurn)
        };
        Ok(Response {
            id: "msg".into(),
            model: "claude-haiku-5-5".into(),
            blocks,
            text: String::new(),
            tool_uses,
            stop_reason,
            usage: Usage { input: 1, output: 1, cache_read: 0, cache_write: 0 },
            known: UsageKnown::ALL,
            reported_cost_usd: None,
            total_tokens: None,
            cache_write_5m: 0,
            earlier_attempts: Vec::new(),
        })
    }
}

/// The requests of a task whose only script is `code`.
fn run(config: &Config, code: &str) -> Vec<Request> {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = OneScript { code: code.to_owned(), seen: Arc::clone(&seen) };
    let task = Task { prompt: "go", project_root: dir.path(), config, session: false };
    Agent::new(Box::new(provider), Box::new(QuickJs)).run(&task, &AtomicBool::new(false), &mut |_| {});
    let seen = seen.lock().unwrap().clone();
    seen
}

fn with_hosts(rules: &[&str]) -> Config {
    let mut config = Config::default();
    config.allow.net = rules.iter().map(|r| NetRule::parse(r).unwrap()).collect();
    config
}

fn last_result(requests: &[Request]) -> &str {
    match requests.last().unwrap().messages.last().unwrap() {
        Message::ToolResult { content, .. } => content,
        other => panic!("no tool result: {other:?}"),
    }
}

#[test]
fn a_script_fetches_from_a_listed_host() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = server.local_addr().unwrap().to_string();
    thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        let _ = stream.read(&mut [0u8; 4096]).unwrap();
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nfrom host").unwrap();
    });
    let code = format!("return (await tools.net.fetch({{ url: \"http://{at}/\" }})).body");
    let config = with_hosts(&[&at]);
    let requests = run(&config, &code);
    assert!(last_result(&requests).contains("from host"), "{}", last_result(&requests));
    // What the model was told is what `Prefix` says for this configuration, in every turn.
    let prefix = Prefix::new(&config);
    assert!(requests.iter().all(|r| r.system == prefix.system && r.tool == prefix.tool));
    assert!(prefix.system[0].text.contains("fetch"), "{}", prefix.system[0].text);
}

#[test]
fn the_prefix_offers_net_fetch_only_with_listed_hosts() {
    let closed = Prefix::new(&Config::default());
    assert!(!closed.system.iter().any(|b| b.text.contains("fetch")));
    let requests = run(&Config::default(), "return typeof tools.net");
    assert!(last_result(&requests).contains("undefined"), "{}", last_result(&requests));
    // The same hosts in another order and spelling are the same prefix.
    let a = Prefix::new(&with_hosts(&["docs.rs", "*.crates.io"]));
    assert_eq!(a.hash, Prefix::new(&with_hosts(&["*.CRATES.io.", "docs.rs"])).hash);
    assert_ne!(a.hash, closed.hash);
}
