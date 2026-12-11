//! The agent loop: send, run the scripts the model asks for, send the results back.
//!
//! The history is append-only. Dynamic information (violations, budget notes) only ever
//! enters at its end, inside tool results, so the cached prefix stays valid.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{render, Engine, ErrorKind, Limits, Outcome, Store};
use ader_hooks::{env_secrets, now_rfc3339, BudgetState, Redactor, TokenBudget};
use ader_llm::{
    cost_usd, LlmError, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage,
};
use ader_tools::ToolHost;
use serde_json::{json, Value};

use crate::prompt::{Prefix, TOOL_NAME};
use crate::session::Session;

const SCRIPT_MEMORY_BYTES: usize = 256 * 1024 * 1024;
const SCRIPT_OUTPUT_BYTES: usize = 40 * 1024;

pub struct Task<'a> {
    pub prompt: &'a str,
    pub project_root: &'a Path,
    pub config: &'a Config,
    /// Write a session log under `<project_root>/.ader/sessions/`.
    pub session: bool,
}

/// Progress of a run, for the front end.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    TextDelta(String),
    /// `index` counts the scripts of the task from 1.
    ScriptStarted {
        index: u32,
    },
    ScriptFinished {
        index: u32,
        ok: bool,
        duration: Duration,
        error: Option<String>,
    },
    /// One model response was received.
    Turn {
        turn: u32,
        usage: Usage,
        cache_hit_rate: Option<f64>,
        cost_usd: Option<f64>,
    },
    BudgetExceeded {
        used: u64,
        limit: u64,
    },
    /// The session log could not be written; reported once, the task goes on.
    SessionError(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Exit {
    Ok = 0,
    Error = 1,
    BudgetExceeded = 3,
    Cancelled = 130,
}

impl Exit {
    pub fn code(self) -> i32 {
        self as i32
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::BudgetExceeded => "budget_exceeded",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub exit: Exit,
    pub final_text: String,
    pub turns: u32,
    /// Sum over all responses.
    pub usage: Usage,
    /// `None` when the model has no known price.
    pub cost_usd: Option<f64>,
    pub scripts: u32,
    pub scripts_failed: u32,
    /// cache_read / (cache_read + cache_write + input) over the whole task.
    pub cache_hit_rate: Option<f64>,
    pub session_path: Option<PathBuf>,
    pub error: Option<String>,
}

pub struct Agent {
    provider: Box<dyn Provider>,
    engine: Box<dyn Engine>,
    redactor: Redactor,
}

#[derive(Default)]
struct Stats {
    turns: u32,
    usage: Usage,
    scripts: u32,
    scripts_failed: u32,
}

struct Finish {
    exit: Exit,
    final_text: String,
    error: Option<String>,
}

impl Finish {
    fn ok(text: String) -> Self {
        Self { exit: Exit::Ok, final_text: text, error: None }
    }

    fn error(text: String, message: impl Into<String>) -> Self {
        Self { exit: Exit::Error, final_text: text, error: Some(message.into()) }
    }

    fn cancelled() -> Self {
        Self { exit: Exit::Cancelled, final_text: String::new(), error: Some("cancelled".into()) }
    }
}

impl Agent {
    /// Redacts the values of secret-looking environment variables, in tool output and in the
    /// session log.
    pub fn new(provider: Box<dyn Provider>, engine: Box<dyn Engine>) -> Self {
        Self { provider, engine, redactor: Redactor::new(env_secrets()) }
    }

    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Runs the task to its end. Every failure ends up in the [`Report`]; nothing panics on
    /// provider or script behaviour.
    pub fn run(&self, task: &Task, cancel: &AtomicBool, on_event: &mut dyn FnMut(Event)) -> Report {
        let started = Instant::now();
        let prefix = Prefix::new(task.config);
        let model = model_id(&task.config.model.use_).to_owned();

        let mut session = if task.session {
            Session::create(task.project_root, self.redactor.clone()).unwrap_or_else(|e| {
                on_event(Event::SessionError(format!("cannot create the session log: {e}")));
                Session::disabled(self.redactor.clone())
            })
        } else {
            Session::disabled(self.redactor.clone())
        };
        log(
            &mut session,
            on_event,
            json!({
                "type": "session",
                "time": now_rfc3339(),
                "ader_version": env!("CARGO_PKG_VERSION"),
                "model": model,
                "effort": task.config.model.effort,
                "engine": self.engine.name(),
                "prefix_hash": prefix.hash,
                "config": {
                    "max_tokens": task.config.model.max_tokens,
                    "max_file_kb": task.config.budget.max_file_kb,
                    "script_s": task.config.budget.script_s,
                    "tokens": task.config.budget.tokens,
                    "hint": task.config.hooks.hint,
                },
            }),
        );

        let mut stats = Stats::default();
        let finish = self.drive(task, &prefix, &model, cancel, on_event, &mut session, &mut stats);

        let cost = cost_usd(&model, &stats.usage);
        let hit_rate = cache_hit_rate(&stats.usage);
        log(
            &mut session,
            on_event,
            json!({
                "type": "summary",
                "exit": finish.exit.name(),
                "exit_code": finish.exit.code(),
                "error": finish.error,
                "turns": stats.turns,
                "usage": usage_json(&stats.usage),
                "cost_usd": cost,
                "scripts": stats.scripts,
                "scripts_failed": stats.scripts_failed,
                "cache_hit_rate": hit_rate,
                "wall_s": started.elapsed().as_secs_f64(),
            }),
        );
        Report {
            exit: finish.exit,
            final_text: finish.final_text,
            turns: stats.turns,
            usage: stats.usage,
            cost_usd: cost,
            scripts: stats.scripts,
            scripts_failed: stats.scripts_failed,
            cache_hit_rate: hit_rate,
            session_path: session.path().map(Path::to_path_buf),
            error: finish.error,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drive(
        &self,
        task: &Task,
        prefix: &Prefix,
        model: &str,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event),
        session: &mut Session,
        stats: &mut Stats,
    ) -> Finish {
        let config = task.config;
        let host = match ToolHost::new(task.project_root.to_path_buf(), config, self.redactor.clone()) {
            Ok(host) => Arc::new(host),
            Err(e) => {
                return Finish::error(
                    String::new(),
                    format!("cannot use `{}` as the project: {e}", task.project_root.display()),
                )
            }
        };
        let limits = Limits {
            memory_bytes: SCRIPT_MEMORY_BYTES,
            time: Duration::from_secs(config.budget.script_s),
            output_bytes: SCRIPT_OUTPUT_BYTES,
        };
        let budget = TokenBudget::new(config.budget.tokens);
        let mut store = Store::new();

        let mut history = vec![Message::User { text: task.prompt.to_owned(), cache: false }];
        log(session, on_event, json!({"type": "user", "time": now_rfc3339(), "text": task.prompt}));
        let mut previous_last: Option<usize> = None;

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Finish::cancelled();
            }
            let request = Request {
                model: model.to_owned(),
                system: prefix.system.clone(),
                tool: prefix.tool.clone(),
                messages: with_cache_flags(&history, previous_last),
                max_tokens: config.model.max_tokens,
                effort: config.model.effort.clone(),
            };
            previous_last = Some(history.len() - 1);

            let sent = self.provider.send(&request, cancel, &mut |event| {
                if let StreamEvent::TextDelta(text) = event {
                    on_event(Event::TextDelta(text.to_owned()));
                }
            });
            let response = match sent {
                Ok(response) => response,
                Err(LlmError::Cancelled) => return Finish::cancelled(),
                Err(LlmError::ToolInput(detail)) => {
                    return Finish::error(
                        String::new(),
                        format!(
                            "the model's script was cut off at model.max_tokens ({}); raise \
                             model.max_tokens in ader.toml or ask for smaller scripts ({detail})",
                            config.model.max_tokens
                        ),
                    )
                }
                Err(e) => return Finish::error(String::new(), e.to_string()),
            };

            stats.turns += 1;
            add(&mut stats.usage, &response.usage);
            let hit_rate = cache_hit_rate(&response.usage);
            let cost = cost_usd(model, &response.usage);
            on_event(Event::Turn {
                turn: stats.turns,
                usage: response.usage,
                cache_hit_rate: hit_rate,
                cost_usd: cost,
            });
            history.push(Message::Assistant { blocks: response.blocks.clone() });
            log(
                session,
                on_event,
                json!({
                    "type": "assistant",
                    "time": now_rfc3339(),
                    "blocks": response.blocks,
                    "stop_reason": stop_reason_name(&response.stop_reason),
                    "usage": usage_json(&response.usage),
                    "cost_usd": cost,
                    "prefix_hash": prefix.hash,
                    "cache_hit_rate": hit_rate,
                }),
            );

            let u = &response.usage;
            if budget.add(u.input + u.cache_read + u.cache_write + u.output) == BudgetState::Exceeded {
                on_event(Event::BudgetExceeded { used: budget.used(), limit: budget.limit() });
                return Finish {
                    exit: Exit::BudgetExceeded,
                    final_text: budget_text(&budget, stats, &response),
                    error: Some(format!("token budget of {} tokens used up", budget.limit())),
                };
            }

            if response.stop_reason != StopReason::Refusal && !response.tool_uses.is_empty() {
                for tool_use in &response.tool_uses {
                    if cancel.load(Ordering::Relaxed) {
                        return Finish::cancelled();
                    }
                    let (content, is_error, duration) = self
                        .run_tool_use(tool_use, &host, &limits, &mut store, config, stats, cancel, on_event);
                    log(
                        session,
                        on_event,
                        json!({
                            "type": "tool_result",
                            "time": now_rfc3339(),
                            "tool_use_id": tool_use.id,
                            "content": content,
                            "is_error": is_error,
                            "duration_s": duration.map(|d| d.as_secs_f64()),
                        }),
                    );
                    history.push(Message::ToolResult {
                        tool_use_id: tool_use.id.clone(),
                        content,
                        is_error,
                        cache: false,
                    });
                }
                continue;
            }

            match &response.stop_reason {
                StopReason::EndTurn => return Finish::ok(response.text),
                StopReason::PauseTurn => {}
                StopReason::MaxTokens => {
                    return Finish::error(
                        response.text,
                        format!(
                            "the model's response was cut off at model.max_tokens ({}) without a \
                             script; the text is partial",
                            config.model.max_tokens
                        ),
                    )
                }
                StopReason::Refusal => {
                    return Finish::error(
                        response.text,
                        "the model refused to continue (stop reason: refusal)",
                    )
                }
                StopReason::ToolUse => {
                    return Finish::error(
                        response.text,
                        "the model stopped for a tool call but sent none (stop reason: tool_use)",
                    )
                }
                StopReason::Other(other) => {
                    return Finish::error(response.text, format!("unexpected stop reason `{other}`"))
                }
            }
        }
    }

    /// Returns the tool result content, whether it is an error, and the script's duration.
    #[allow(clippy::too_many_arguments)]
    fn run_tool_use(
        &self,
        tool_use: &ToolUse,
        host: &Arc<ToolHost>,
        limits: &Limits,
        store: &mut Store,
        config: &Config,
        stats: &mut Stats,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event),
    ) -> (String, bool, Option<Duration>) {
        if tool_use.name != TOOL_NAME {
            return (
                format!(
                    "Unknown tool `{}`. The only tool is `{TOOL_NAME}`; call it with {{\"code\": \"<JavaScript>\"}}.",
                    tool_use.name
                ),
                true,
                None,
            );
        }
        let Some(code) = tool_use.input.get("code").and_then(Value::as_str) else {
            return (
                format!("Invalid input for `{TOOL_NAME}`: expected an object with a string field `code`, as in {{\"code\": \"<JavaScript>\"}}."),
                true,
                None,
            );
        };

        stats.scripts += 1;
        let index = stats.scripts;
        on_event(Event::ScriptStarted { index });
        let mut outcome = self.engine.run(code, host.clone(), limits, store, cancel);
        name_time_limit(&mut outcome, config.budget.script_s);
        if !outcome.ok {
            stats.scripts_failed += 1;
        }
        on_event(Event::ScriptFinished {
            index,
            ok: outcome.ok,
            duration: outcome.duration,
            error: (!outcome.ok).then(|| first_error_line(&outcome)),
        });
        (render(&outcome), !outcome.ok, Some(outcome.duration))
    }
}

/// The engine reports a timeout as a plain error; the model should see it as the violation
/// of `budget.script_s` it is, with a way out.
fn name_time_limit(outcome: &mut Outcome, script_s: u64) {
    let Some(error) = outcome.error.as_mut().filter(|e| e.kind == ErrorKind::Timeout) else { return };
    error.fields.insert("kind".into(), json!("budget"));
    error.fields.insert("rule".into(), json!("budget.script_s"));
    error.fields.insert("limit".into(), json!(script_s));
    error.fields.insert(
        "hint".into(),
        json!(format!(
            "A script may run at most {script_s} s. Split the work into several scripts, or handle fewer \
             items per script; keep state between scripts with store()/load()."
        )),
    );
}

fn first_error_line(outcome: &Outcome) -> String {
    let text = match &outcome.error {
        Some(e) => format!("{}: {}", e.name, e.message),
        None => "script failed".to_owned(),
    };
    text.lines().next().unwrap_or_default().to_owned()
}

/// `provider/model` to the bare model id.
fn model_id(use_: &str) -> &str {
    use_.split_once('/').map_or(use_, |(_, model)| model)
}

/// A copy of `history` with this request's cache flags: on the last message, and on the last
/// message of the previous request, so a long tool loop stays within the cache's look-back
/// window. Only user-side messages can carry a flag; an assistant message at the end (a
/// resent `pause_turn`) moves the flag to the message before it.
fn with_cache_flags(history: &[Message], previous_last: Option<usize>) -> Vec<Message> {
    let mut messages = history.to_vec();
    let last = messages.len().checked_sub(1);
    for index in [last, previous_last].into_iter().flatten() {
        if let Some(i) = (0..=index).rev().find(|&i| !matches!(messages[i], Message::Assistant { .. })) {
            match &mut messages[i] {
                Message::User { cache, .. } | Message::ToolResult { cache, .. } => *cache = true,
                Message::Assistant { .. } => {}
            }
        }
    }
    messages
}

fn budget_text(budget: &TokenBudget, stats: &Stats, last: &Response) -> String {
    let mut text = format!(
        "The token budget of {} tokens was used up after {} turns ({} tokens used), so the task was stopped.",
        budget.limit(),
        stats.turns,
        budget.used()
    );
    if stats.scripts == 0 {
        text.push_str(" No script had run yet, so the project is unchanged.");
    } else {
        text.push_str(&format!(
            " {} scripts ran ({} failed); what they changed was not rolled back.",
            stats.scripts, stats.scripts_failed
        ));
    }
    if !last.tool_uses.is_empty() {
        text.push_str(&format!(" {} script(s) the model asked for last were not run.", last.tool_uses.len()));
    }
    text.push_str(" The work is probably unfinished; check the project before relying on it.");
    if !last.text.is_empty() {
        text.push_str("\n\nLast text from the model:\n");
        text.push_str(&last.text);
    }
    text
}

fn add(total: &mut Usage, more: &Usage) {
    total.input += more.input;
    total.output += more.output;
    total.cache_read += more.cache_read;
    total.cache_write += more.cache_write;
}

fn cache_hit_rate(usage: &Usage) -> Option<f64> {
    let total = usage.cache_read + usage.cache_write + usage.input;
    (total > 0).then(|| usage.cache_read as f64 / total as f64)
}

fn usage_json(usage: &Usage) -> Value {
    json!({
        "input": usage.input,
        "output": usage.output,
        "cache_read": usage.cache_read,
        "cache_write": usage.cache_write,
    })
}

fn stop_reason_name(reason: &StopReason) -> String {
    match reason {
        StopReason::EndTurn => "end_turn".into(),
        StopReason::ToolUse => "tool_use".into(),
        StopReason::MaxTokens => "max_tokens".into(),
        StopReason::Refusal => "refusal".into(),
        StopReason::PauseTurn => "pause_turn".into(),
        StopReason::Other(other) => other.clone(),
    }
}

fn log(session: &mut Session, on_event: &mut dyn FnMut(Event), line: Value) {
    if let Err(e) = session.write(line) {
        on_event(Event::SessionError(format!("cannot write the session log: {e}")));
    }
}
