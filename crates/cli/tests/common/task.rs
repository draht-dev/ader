//! One task of the real binary against a local mock of the provider.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;

use serde_json::{json, Value};

/// Runs one task in json mode. The model asks for each script in turn, then ends.
pub fn run(dir: &Path, global: &Path, scripts: &[&str], tweak: impl FnOnce(&mut Command)) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mut replies: Vec<String> = scripts.iter().map(|code| reply(Some(code))).collect();
    replies.push(reply(None));
    thread::spawn(move || {
        for reply in replies {
            let Ok((mut conn, _)) = listener.accept() else { return };
            read_request(&mut conn);
            let _ = conn.write_all(reply.as_bytes());
        }
    });
    let mut command = Command::new(super::HELPER);
    command
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("ADER_CONFIG_HOME", global)
        .env("ANTHROPIC_BASE_URL", url)
        .env("ANTHROPIC_API_KEY", "sk-test-key-123456")
        .args(["--mode", "json", "-p", "go"]);
    tweak(&mut command);
    command.output().unwrap()
}

fn read_request(conn: &mut impl Read) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).unwrap_or(0) == 1 {
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_lowercase();
    let length = head.lines().find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok());
    conn.read_exact(&mut vec![0u8; length.unwrap_or(0)]).unwrap();
}

/// A response that runs `code`, or the final answer.
fn reply(code: Option<&str>) -> String {
    let (block, delta, stop) = match code {
        Some(code) => (
            json!({"type": "tool_use", "id": "t", "name": "codemode", "input": {}}),
            json!({"type": "input_json_delta", "partial_json": json!({ "code": code }).to_string()}),
            "tool_use",
        ),
        None => (
            json!({"type": "text", "text": ""}),
            json!({"type": "text_delta", "text": "finished"}),
            "end_turn",
        ),
    };
    let events = [
        json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant",
            "model": "claude-haiku-5-5", "content": [], "usage": {"input_tokens": 100, "output_tokens": 1,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": block}),
        json!({"type": "content_block_delta", "index": 0, "delta": delta}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 20}}),
        json!({"type": "message_stop"}),
    ];
    let body: String =
        events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect();
    format!("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: text/event-stream\r\n\r\n{body}")
}

pub fn events(out: &Output, kind: &str) -> Vec<Value> {
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|e| e["type"] == kind).collect()
}
