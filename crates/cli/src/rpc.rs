//! `--mode rpc`: JSONL commands on stdin, responses and events on stdout. Documented in
//! docs/events.md.

use std::io::{self, BufRead};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use ader_config::Config;
use ader_core::{Agent, Task};
use serde_json::{json, Value};

use crate::events::{self, write_line};

/// How often a signal is looked for while waiting for input.
const POLL: Duration = Duration::from_millis(100);
/// Longest command line in bytes, line end excluded. A longer one is discarded through its LF
/// and answered once with `line_too_long`; ader never holds more than this of one line.
pub const MAX_LINE_BYTES: usize = 1 << 20;
/// Commands read ahead of the one being handled. When the queue is full the reader waits, so
/// the rest stays in the pipe and the sender is held back.
const QUEUE: usize = 16;
/// Longest request id in bytes. Ids are echoed in responses, and the ones of `abort` and
/// `shutdown` are kept until the task ends, so their size must be bounded.
pub const MAX_ID_BYTES: usize = 1024;
/// `abort` and `shutdown` requests waiting for an answer. At this many ader stops reading
/// commands (they stay in the pipe) until the task ends and answers them.
const MAX_DEFERRED: usize = 64;

enum Msg {
    /// One line from stdin, without its line end.
    Line(Vec<u8>),
    TooLong,
    Eof,
}

struct Running {
    /// Request id of the `prompt`, copied into every event of the task.
    id: Option<Value>,
    cancel: Arc<AtomicBool>,
}

/// Shared with the task thread, which ends the task under this lock before it writes
/// `task_end`: a client that has read `task_end` finds the process idle.
#[derive(Default)]
struct State {
    running: Option<Running>,
    tasks_run: u64,
    /// `abort` requests that wait for the task to end before they are answered.
    abort_ids: Vec<Option<Value>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the process must do once the running task has ended.
#[derive(Default)]
struct Stopping {
    /// The `shutdown` requests; each is answered just before the process exits.
    shutdown: Vec<Option<Value>>,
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
    let (tx, rx) = mpsc::sync_channel(QUEUE);
    // Complete lines the reader has handed over or is about to hand over; counted before the
    // send, so that a shutdown can tell which commands were already received.
    let read = Arc::new(AtomicU64::new(0));
    let counter = read.clone();
    // Not scoped: it blocks on stdin, which may never close, so it is left to die with the process.
    thread::spawn(move || read_commands(&tx, &counter));
    let mut received = 0u64;
    // Set once the process is leaving: the number of lines to take in before it does.
    let mut drain_until: Option<u64> = None;

    let state = Mutex::new(State::default());
    let mut stopping = Stopping::default();
    let mut signalled = false;

    thread::scope(|scope| loop {
        if !signalled && settings.signalled.load(Ordering::Relaxed) {
            signalled = true;
            if let Some(task) = &lock(&state).running {
                task.cancel.store(true, Ordering::Relaxed);
            }
        }
        let (idle, deferred) = {
            let st = lock(&state);
            (st.running.is_none(), st.abort_ids.len() + stopping.shutdown.len())
        };
        // Leaving: first answer what was already received (a `shutdown` that came just behind
        // another must not be lost), but not what arrives from now on.
        if idle && drain_until.is_none() && (signalled || stopping.eof || !stopping.shutdown.is_empty()) {
            drain_until = Some(read.load(Ordering::SeqCst));
        }
        let next = match drain_until {
            Some(target) if received >= target => break,
            Some(_) => match rx.try_recv() {
                Ok(msg) => Some(msg),
                Err(TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(1));
                    None
                }
                Err(TryRecvError::Disconnected) => break,
            },
            None if deferred >= MAX_DEFERRED => {
                thread::sleep(POLL);
                None
            }
            None => recv(&rx),
        };
        if matches!(next, Some(Msg::Line(_) | Msg::TooLong)) {
            received += 1;
        }
        let bytes = match next {
            Some(Msg::Line(bytes)) => bytes,
            Some(Msg::TooLong) => {
                let error = format!("the line is longer than {MAX_LINE_BYTES} bytes; it was dropped");
                write_line(&failure(None, "parse", "line_too_long", &error));
                continue;
            }
            Some(Msg::Eof) => {
                stopping.eof = true;
                continue;
            }
            None => continue,
        };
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
                if !stopping.shutdown.is_empty() || signalled {
                    write_line(&failure(id, "prompt", "shutting_down", "ader is shutting down"));
                    continue;
                }
                let cancel = Arc::new(AtomicBool::new(false));
                {
                    let mut st = lock(&state);
                    if st.running.is_some() {
                        let error = "a task is already running; abort it or wait for its task_end";
                        write_line(&failure(id, "prompt", "busy", error));
                        continue;
                    }
                    st.running = Some(Running { id: command.id.clone(), cancel: cancel.clone() });
                }
                write_line(&ok(id, "prompt", json!({"disposition": "started"})));
                let (prompt, id, state) = (message.to_owned(), command.id.clone(), &state);
                scope.spawn(move || run_task(settings, state, &prompt, id, &cancel));
            }
            "abort" => {
                let mut st = lock(&state);
                match &st.running {
                    Some(task) => {
                        task.cancel.store(true, Ordering::Relaxed);
                        st.abort_ids.push(command.id.clone());
                    }
                    None => {
                        drop(st);
                        write_line(&ok(id, "abort", json!({"aborted": false})));
                    }
                }
            }
            "get_state" => {
                let (streaming, prompt_id, tasks_run) = {
                    let st = lock(&state);
                    (st.running.is_some(), st.running.as_ref().and_then(|r| r.id.clone()), st.tasks_run)
                };
                write_line(&ok(
                    id,
                    "get_state",
                    json!({
                        "model": settings.config.model.use_,
                        "effort": settings.config.model.effort,
                        "isStreaming": streaming,
                        "promptId": prompt_id,
                        "tasksRun": tasks_run,
                        "projectRoot": settings.root.to_string_lossy(),
                    }),
                ));
            }
            "shutdown" => {
                if let Some(task) = &lock(&state).running {
                    task.cancel.store(true, Ordering::Relaxed);
                }
                stopping.shutdown.push(command.id.clone());
            }
            other => {
                let error =
                    format!("unsupported command `{other}`; supported: prompt, abort, get_state, shutdown");
                write_line(&failure(id, other, "unsupported", &error));
            }
        }
    });

    for id in stopping.shutdown {
        write_line(&ok(id.as_ref(), "shutdown", json!({})));
    }
    if signalled {
        let code = if settings.hangup.load(Ordering::Relaxed) { 129 } else { 130 };
        return ExitCode::from(code);
    }
    ExitCode::SUCCESS
}

/// The next message, or `None` after the poll interval. A reader that is gone counts as EOF.
fn recv(rx: &Receiver<Msg>) -> Option<Msg> {
    match rx.recv_timeout(POLL) {
        Ok(msg) => Some(msg),
        Err(RecvTimeoutError::Timeout) => None,
        Err(RecvTimeoutError::Disconnected) => Some(Msg::Eof),
    }
}

/// Runs one task on its own thread. Whatever happens, the process ends up idle and the client
/// gets a `task_end`.
fn run_task(
    settings: &Settings<'_>,
    state: &Mutex<State>,
    prompt: &str,
    id: Option<Value>,
    cancel: &AtomicBool,
) {
    let task =
        Task { prompt, project_root: settings.root, config: settings.config, session: settings.session };
    let mut ended = false;
    let tag = |record: &mut Value| {
        if let (Some(id), Some(map)) = (&id, record.as_object_mut()) {
            map.insert("id".into(), id.clone());
        }
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        events::run(settings.agent, &task, cancel, &mut |_| {}, &mut |mut record| {
            tag(&mut record);
            if record["type"] == "task_end" {
                ended = true;
                end_task(state, &record);
            } else {
                write_line(&record);
            }
        })
    }));
    if outcome.is_err() {
        let mut error = events::error("the task failed unexpectedly (internal error)", 1);
        tag(&mut error);
        write_line(&error);
        if !ended {
            // What the task did is unknown: the counters are zero.
            let mut end = events::line(
                "task_end",
                json!({
                    "exit": "error",
                    "exit_code": 1,
                    "turns": 0,
                    "scripts": 0,
                    "scripts_failed": 0,
                    "usage": {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0},
                    "cost_usd": null,
                    "cache_hit_rate": null,
                    "session": null,
                    "error": "internal error",
                }),
            );
            tag(&mut end);
            end_task(state, &end);
        }
    }
}

/// Marks the process idle, then publishes `task_end`, then answers the `abort` requests that
/// waited for it. They are told whether the task really ended cancelled: an abort that came
/// too late to change the outcome gets `aborted: false`.
fn end_task(state: &Mutex<State>, task_end: &Value) {
    let waiting = {
        let mut st = lock(state);
        st.running = None;
        st.tasks_run += 1;
        std::mem::take(&mut st.abort_ids)
    };
    write_line(task_end);
    let cancelled = task_end["exit"] == "cancelled";
    for id in waiting {
        write_line(&ok(id.as_ref(), "abort", json!({"aborted": cancelled})));
    }
}

/// Splits stdin on LF only (not on Unicode line separators, which may appear in JSON strings),
/// strips a CR before it and skips blank lines. A line over [`MAX_LINE_BYTES`] (CR and LF not
/// counted) is dropped without being buffered.
///
/// Every complete line of a buffer is split out and counted at once, before the first is sent,
/// so `read` covers all lines that have left the pipe. Sending can wait for the receiver; what
/// waits is at most one buffer's worth of lines.
fn read_commands(tx: &SyncSender<Msg>, read: &AtomicU64) {
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    let mut too_long = false;
    let mut ready: Vec<Msg> = Vec::new();
    while let Ok(chunk) = input.fill_buf() {
        let size = chunk.len();
        if size == 0 {
            // An unterminated last line still counts.
            if !line.is_empty() || too_long {
                ready.extend(finish(&mut line, &mut too_long));
            }
            read.fetch_add(ready.len() as u64, Ordering::SeqCst);
            for msg in ready {
                if tx.send(msg).is_err() {
                    return;
                }
            }
            break;
        }
        let mut rest = chunk;
        while !rest.is_empty() {
            let end = rest.iter().position(|b| *b == b'\n');
            let part = &rest[..end.unwrap_or(rest.len())];
            if !too_long {
                // One byte of slack for a CR that is not part of the payload.
                if line.len() + part.len() > MAX_LINE_BYTES + 1 {
                    too_long = true;
                    line = Vec::new();
                } else {
                    line.extend_from_slice(part);
                }
            }
            match end {
                Some(i) => {
                    ready.extend(finish(&mut line, &mut too_long));
                    rest = &rest[i + 1..];
                }
                None => rest = &[],
            }
        }
        input.consume(size);
        read.fetch_add(ready.len() as u64, Ordering::SeqCst);
        for msg in ready.drain(..) {
            if tx.send(msg).is_err() {
                return;
            }
        }
    }
    let _ = tx.send(Msg::Eof);
}

/// The message for a finished line, if any: blank lines vanish. Resets the line state.
fn finish(line: &mut Vec<u8>, too_long: &mut bool) -> Option<Msg> {
    let mut bytes = std::mem::take(line);
    if bytes.ends_with(b"\r") {
        bytes.pop();
    }
    if std::mem::take(too_long) || bytes.len() > MAX_LINE_BYTES {
        Some(Msg::TooLong)
    } else if bytes.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        Some(Msg::Line(bytes))
    }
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
        None => None,
        Some(id @ Value::String(text)) if text.len() <= MAX_ID_BYTES => Some(id.clone()),
        Some(Value::String(_)) => {
            return Err(format!("Failed to parse command: `id` is longer than {MAX_ID_BYTES} bytes"))
        }
        Some(_) => return Err("Failed to parse command: `id` must be a string when present".into()),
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
