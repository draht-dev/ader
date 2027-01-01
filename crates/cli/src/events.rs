//! The JSONL event stream of `--mode json` and `--mode rpc`, schema version 2.
//! Documented in docs/events.md; every change to a line here changes that document.

use std::sync::atomic::AtomicBool;

use ader_core::{Agent, Conversation, Event, Report, Task};
use ader_hooks::now_rfc3339;
use ader_llm::{Usage, UsageKnown};
use serde_json::{json, Value};

use crate::route;
use crate::sink;

/// Schema version, in every line as `"v"`. It changes only for incompatible changes; new
/// event types and new fields do not count, so readers must ignore what they do not know.
pub const VERSION: u32 = 2;

/// One event as a JSON object.
pub fn line(kind: &str, fields: Value) -> Value {
    let mut object = json!({"v": VERSION, "type": kind, "time": now_rfc3339()});
    if let (Some(target), Value::Object(extra)) = (object.as_object_mut(), fields) {
        target.extend(extra);
    }
    object
}

/// An error that ended the process or a request before any task ran.
pub fn error(message: &str, exit_code: i32) -> Value {
    line("error", json!({"message": message, "exit_code": exit_code}))
}

/// Writes one record to stdout, masked, through the sink.
pub fn write_line(record: &Value) {
    sink::json_line(record);
}

/// Runs `task` and hands every event to `emit`, ending with `final_answer`, `error` (when the
/// task failed) and `task_end`. The task goes on with `conversation`. `observe` sees the agent's events
/// first, for human output.
pub fn run(
    agent: &Agent,
    conversation: &mut Conversation,
    task: &Task,
    cancel: &AtomicBool,
    observe: &mut dyn FnMut(&Event),
    emit: &mut dyn FnMut(Value),
) -> Report {
    let report = agent.run_in(conversation, task, cancel, &mut |event| {
        observe(&event);
        emit(of_event(&event));
    });
    if !report.final_text.trim().is_empty() {
        emit(line("final_answer", json!({"text": report.final_text.trim_end()})));
    }
    if let Some(message) = &report.error {
        emit(line("error", json!({"message": message, "exit_code": report.exit.code()})));
    }
    emit(task_end(&report));
    report
}

fn of_event(event: &Event) -> Value {
    match event {
        Event::TaskStarted { role, provider, model, effort, max_tokens, token_budget, script_s } => line(
            "task_start",
            json!({
                "ader_version": env!("CARGO_PKG_VERSION"),
                "role": role,
                "provider": provider,
                "model": model,
                "effort": effort,
                "max_tokens": max_tokens,
                "budget": {"tokens": token_budget, "script_s": script_s},
            }),
        ),
        Event::TextDelta(text) => line("text_delta", json!({"text": text})),
        Event::Turn { turn, provider, model, usage, usage_known, cache_hit_rate, cache_miss, cost_usd } => {
            line(
                "turn",
                json!({
                    "turn": turn,
                    "provider": provider,
                    "model": model,
                    "usage": usage_json(usage, *usage_known),
                    "cache_hit_rate": cache_hit_rate,
                    "cache_miss": cache_miss.map(|miss| miss.fields()),
                    "cost_usd": cost_usd,
                }),
            )
        }
        Event::ScriptStarted { index } => line("script_start", json!({"index": index})),
        Event::HostCall { index, call } => line(
            "host_call",
            json!({
                "script": index,
                "seq": call.seq,
                "function": call.function,
                "args": call.args,
                "outcome": call.outcome,
                "violation": call.violation,
                "rule": call.rule,
                "duration_ms": call.duration_ms,
            }),
        ),
        Event::EventsTruncated { index, last_seq } => {
            line("events_truncated", json!({"script": index, "last_seq": last_seq}))
        }
        Event::HostCallsDropped { index, count } => {
            line("host_calls_dropped", json!({"script": index, "count": count}))
        }
        Event::ScriptFinished { index, ok, duration, error } => line(
            "script_end",
            json!({
                "index": index,
                "ok": ok,
                "duration_ms": u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
                "error": error,
            }),
        ),
        Event::ModelFallback(fallback) => line("model_fallback", fallback.fields()),
        Event::Retry { turn, model, reason, wait, attempt, attempts } => line(
            "retry",
            json!({
                "turn": turn,
                "model": model,
                "reason": reason,
                "wait_ms": u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
                "attempt": attempt,
                "attempts": attempts,
            }),
        ),
        Event::BudgetExceeded { rule, used, limit } => {
            line("budget_exceeded", json!({"rule": rule, "used": used, "limit": limit}))
        }
        Event::SessionError(message) => line("warning", json!({"message": message})),
    }
}

fn task_end(report: &Report) -> Value {
    line(
        "task_end",
        json!({
            "exit": report.exit.name(),
            "exit_code": report.exit.code(),
            "turns": report.turns,
            "scripts": report.scripts,
            "scripts_failed": report.scripts_failed,
            "usage": usage_json(&report.usage, report.usage_known),
            "cost_usd": report.cost_usd,
            "cache_hit_rate": report.cache_hit_rate,
            // Lossy for a path that is not UTF-8: a JSON string cannot hold those bytes.
            "session": report.session_path.as_deref().map(|p| p.to_string_lossy()),
            "error": report.error,
            "role": report.role,
            "models": route::models_json(&report.models),
            "fallbacks": report.fallbacks.len(),
        }),
    )
}

/// A field the provider did not report is null, not 0 (as in the session log).
pub(crate) fn usage_json(usage: &Usage, known: UsageKnown) -> Value {
    let field = |known: bool, n: u64| if known { json!(n) } else { Value::Null };
    json!({
        "input": field(known.input, usage.input),
        "output": field(known.output, usage.output),
        "cache_read": field(known.cache_read, usage.cache_read),
        "cache_write": field(known.cache_write, usage.cache_write),
    })
}
