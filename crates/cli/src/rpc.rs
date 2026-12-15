//! `--mode rpc`: JSONL commands on stdin, responses and events on stdout. Documented in
//! docs/events.md.

use std::io::{self, BufRead};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ader_config::Config;
use ader_core::{Agent, Task};
use serde_json::{json, Value};

use crate::events::{self, write_line};

/// How often a signal is looked for while waiting for input.
const POLL: Duration = Duration::from_millis(100);

enum Msg {
    /// One line from stdin, without its line end.
    Line(Vec<u8>),
    Eof,
    /// The running task ended.
    Done,
}

struct Running {
    /// Request id of the `prompt`, copied into every event of the task.
    id: Option<Value>,
    cancel: Arc<AtomicBool>,
}

/// What the process must do once the running task has ended.
#[derive(Default)]
struct Stopping {
    /// `abort` requests that wait for the task to end before they are answered.
    abort_ids: Vec<Option<Value>>,
    /// The `shutdown` request, if one came; answered just before the process exits.
    shutdown: Option<Option<Value>>,
    eof: bool,
}

pub struct Settings<'a> {
    pub agent: &'a Agent,
    pub config: &'a Config,
    pub root: &'a Path,
    pub session: bool,
    /// Set by SIGINT, SIGTERM and SIGHUP: stop the task, then the process.
    pub signalled: &'a AtomicBool,
    pub hangup: &'a AtomicBool,
}

pub fn serve(settings: &Settings<'_>) -> ExitCode {
    let (tx, rx) = mpsc::channel();
    let reader = tx.clone();
    // Not scoped: it blocks on stdin, which may never close, so it is left to die with the process.
    thread::spawn(move || read_commands(&reader));

    let mut running: Option<Running> = None;
    let mut stopping = Stopping::default();
    let mut tasks_run = 0u64;
    let mut signalled = false;

    thread::scope(|scope| loop {
        if !signalled && settings.signalled.load(Ordering::Relaxed) {
            signalled = true;
            if let Some(task) = &running {
                task.cancel.store(true, Ordering::Relaxed);
            }
        }
        if running.is_none() && (signalled || stopping.eof || stopping.shutdown.is_some()) {
            break;
        }
        let msg = match rx.recv_timeout(POLL) {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => Msg::Eof,
        };
        match msg {
            Msg::Eof => stopping.eof = true,
            Msg::Done => {
                running = None;
                tasks_run += 1;
                for id in stopping.abort_ids.drain(..) {
                    write_line(&ok(id.as_ref(), "abort", json!({"aborted": true})));
                }
            }
            Msg::Line(bytes) => {
                let command = match parse(&bytes) {
                    Ok(command) => command,
                    Err(message) => {
                        write_line(&failure(None, "parse", "parse_error", &message));
                        continue;
                    }
                };
                let id = command.id.as_ref();
                match command.kind.as_str() {
                    "prompt" => {
                        let Some(message) = command.body.get("message").and_then(Value::as_str) else {
                            let error = "prompt needs a string field `message`";
                            write_line(&failure(id, "prompt", "invalid_request", error));
                            continue;
                        };
                        if message.trim().is_empty() {
                            write_line(&failure(id, "prompt", "invalid_request", "the task is empty"));
                            continue;
                        }
                        if stopping.shutdown.is_some() || signalled {
                            write_line(&failure(id, "prompt", "shutting_down", "ader is shutting down"));
                            continue;
                        }
                        if running.is_some() {
                            let error = "a task is already running; abort it or wait for its task_end";
                            write_line(&failure(id, "prompt", "busy", error));
                            continue;
                        }
                        let cancel = Arc::new(AtomicBool::new(false));
                        running = Some(Running { id: command.id.clone(), cancel: cancel.clone() });
                        write_line(&ok(id, "prompt", json!({"disposition": "started"})));
                        let done = tx.clone();
                        let (prompt, id) = (message.to_owned(), command.id.clone());
                        scope.spawn(move || {
                            let task = Task {
                                prompt: &prompt,
                                project_root: settings.root,
                                config: settings.config,
                                session: settings.session,
                            };
                            events::run(settings.agent, &task, &cancel, &mut |_| {}, &mut |mut record| {
                                if let (Some(id), Some(map)) = (&id, record.as_object_mut()) {
                                    map.insert("id".into(), id.clone());
                                }
                                write_line(&record);
                            });
                            let _ = done.send(Msg::Done);
                        });
                    }
                    "abort" => match &running {
                        Some(task) => {
                            task.cancel.store(true, Ordering::Relaxed);
                            stopping.abort_ids.push(command.id.clone());
                        }
                        None => write_line(&ok(id, "abort", json!({"aborted": false}))),
                    },
                    "get_state" => write_line(&ok(
                        id,
                        "get_state",
                        json!({
                            "model": settings.config.model.use_,
                            "effort": settings.config.model.effort,
                            "isStreaming": running.is_some(),
                            "promptId": running.as_ref().and_then(|r| r.id.clone()),
                            "tasksRun": tasks_run,
                            "projectRoot": settings.root,
                        }),
                    )),
                    "shutdown" => {
                        if let Some(task) = &running {
                            task.cancel.store(true, Ordering::Relaxed);
                        }
                        stopping.shutdown = Some(command.id.clone());
                    }
                    other => {
                        let error = format!(
                            "unsupported command `{other}`; supported: prompt, abort, get_state, shutdown"
                        );
                        write_line(&failure(id, other, "unsupported", &error));
                    }
                }
            }
        }
    });

    if let Some(id) = stopping.shutdown {
        write_line(&ok(id.as_ref(), "shutdown", json!({})));
    }
    if signalled {
        let code = if settings.hangup.load(Ordering::Relaxed) { 129 } else { 130 };
        return ExitCode::from(code);
    }
    ExitCode::SUCCESS
}

/// Splits stdin on LF only (not on Unicode line separators, which may appear in JSON strings)
/// and strips a CR before it.
fn read_commands(tx: &Sender<Msg>) {
    let mut input = io::stdin().lock();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match input.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    buf.pop();
                }
                if buf.ends_with(b"\r") {
                    buf.pop();
                }
                if buf.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                if tx.send(Msg::Line(buf.clone())).is_err() {
                    return;
                }
            }
        }
    }
    let _ = tx.send(Msg::Eof);
}

struct Command {
    id: Option<Value>,
    kind: String,
    body: Value,
}

fn parse(bytes: &[u8]) -> Result<Command, String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|e| format!("Failed to parse command: {e}"))?;
    let Some(kind) = value.get("type").and_then(Value::as_str) else {
        return Err("Failed to parse command: expected an object with a string field `type`".into());
    };
    let id = match value.get("id") {
        None | Some(Value::Null) => None,
        Some(id @ Value::String(_)) => Some(id.clone()),
        Some(_) => return Err("Failed to parse command: `id` must be a string".into()),
    };
    Ok(Command { id, kind: kind.to_owned(), body: value })
}

fn response(id: Option<&Value>, command: &str, rest: Value) -> Value {
    let mut record = json!({"v": events::VERSION, "type": "response", "command": command});
    if let (Some(map), Value::Object(rest)) = (record.as_object_mut(), rest) {
        if let Some(id) = id {
            map.insert("id".into(), id.clone());
        }
        map.extend(rest);
    }
    record
}

fn ok(id: Option<&Value>, command: &str, data: Value) -> Value {
    response(id, command, json!({"success": true, "data": data}))
}

fn failure(id: Option<&Value>, command: &str, code: &str, error: &str) -> Value {
    response(id, command, json!({"success": false, "error": error, "code": code}))
}
