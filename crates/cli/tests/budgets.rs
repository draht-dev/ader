//! Budgets and deny patterns of the real binary: the global file, the project file, the event
//! stream. The provider is a local mock.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;

use serde_json::{json, Value};

/// Runs one task in json mode. The model asks for each script in turn, then ends.
fn run(dir: &Path, global: &Path, scripts: &[&str]) -> Output {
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
    Command::new(env!("CARGO_BIN_EXE_ader"))
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("ADER_CONFIG_HOME", global)
        .env("ANTHROPIC_BASE_URL", url)
        .env("ANTHROPIC_API_KEY", "sk-test-key-123456")
        .args(["--mode", "json", "-p", "go"])
        .output()
        .unwrap()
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

fn events(out: &Output, kind: &str) -> Vec<Value> {
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|e| e["type"] == kind).collect()
}

fn project(config: &str) -> (tempfile::TempDir, tempfile::TempDir) {
    let (dir, global) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(dir.path().join("ader.toml"), config).unwrap();
    (dir, global)
}

/// A program can print what the sandbox prints when it cannot start one. It must not get its
/// start back for that.
#[test]
fn a_program_that_looks_like_a_failed_sandbox_still_counts() {
    common::each_backend(|backend| {
        let dir = tempfile::tempdir().unwrap();
        let h = common::host(dir.path(), backend, |c| c.budget.exec_max = 1);
        let first = common::sh(&h, "echo 'ader-sandbox: no such thing' >&2; exit 125");
        assert!(first["violation"].as_str().unwrap().contains("could not start"), "{first}");
        assert_eq!(common::sh(&h, "exit 0")["rule"], "budget.exec_max");
    });
}

#[test]
fn the_event_names_the_budget_that_ended_the_task() {
    let (dir, global) = project("[budget]\ntokens = 50\n");
    let out = run(dir.path(), global.path(), &["return 1"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let exceeded = events(&out, "budget_exceeded");
    assert_eq!(exceeded.len(), 1);
    assert_eq!(
        (&exceeded[0]["rule"], &exceeded[0]["used"], &exceeded[0]["limit"]),
        (&json!("budget.tokens"), &json!(120), &json!(50))
    );
}

#[test]
fn a_star_in_an_allowed_path_is_a_usage_error_in_both_files() {
    for key in ["read", "write"] {
        let text = format!("[allow]\n{key} = [\"**\"]\n");
        for in_project in [true, false] {
            let (dir, global) = project(if in_project { &text } else { "" });
            if !in_project {
                fs::write(global.path().join("ader.toml"), &text).unwrap();
            }
            let out = run(dir.path(), global.path(), &[]);
            assert_eq!(out.status.code(), Some(2), "{out:?}");
            let error = events(&out, "error");
            assert_eq!(error[0]["exit_code"], 2);
            let message = error[0]["message"].as_str().unwrap();
            assert!(message.contains(&format!("`allow.{key}` takes paths, not patterns")), "{message}");
        }
    }
}

#[test]
fn a_project_cannot_lift_what_the_global_file_denies() {
    let (dir, global) = project("[hooks]\ndeny = []\n");
    fs::write(global.path().join("ader.toml"), "[hooks]\ndeny = [\"**/.env*\"]\n[budget]\nwrite_mb = 1\n")
        .unwrap();
    fs::write(dir.path().join(".env"), "TOKEN=abc").unwrap();
    let write = "await tools.fs.write({ path: 'big', content: 'x'.repeat(700000) }); ";
    let out = run(
        dir.path(),
        global.path(),
        &["return await tools.fs.read({ path: './.env' })", &format!("{write}{write}")],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let calls: Vec<_> = events(&out, "host_call")
        .iter()
        .map(|e| (e["outcome"].clone(), e["violation"].clone(), e["rule"].clone()))
        .collect();
    assert_eq!(
        calls,
        [
            (json!("violation"), json!("deny"), json!("hooks.deny")),
            (json!("ok"), Value::Null, Value::Null),
            (json!("violation"), json!("budget"), json!("budget.write_mb")),
        ]
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("TOKEN=abc"));

    fs::write(dir.path().join("ader.toml"), "[budget]\nwrite_mb = 2\n").unwrap();
    let out = run(dir.path(), global.path(), &[]);
    assert_eq!(out.status.code(), Some(2));
    let error = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(error.starts_with("ader.toml:2: budget.write_mb: loosens the global rule"), "{error}");
}
