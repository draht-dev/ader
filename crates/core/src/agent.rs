//! The agent loop: send, run the scripts the model asks for, send the results back.
//!
//! The history is append-only. Dynamic information (violations, budget notes) only ever
//! enters at its end, inside tool results, so the cached prefix stays valid.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{
    render, Engine, ErrorKind, Limits, Outcome, Store, DEFAULT_CONCURRENT_CALLS,
    DEFAULT_MAX_PENDING_REPLY_BYTES, DEFAULT_MAX_REPLY_BYTES,
};
use ader_hooks::{env_secrets, now_rfc3339, state_dir, BudgetState, HostCall, Redactor, TokenBudget};
use ader_llm::{
    cost_usd, LlmError, Message, Provider, Request, Response, StopReason, StreamEvent, ToolUse, Usage,
};
use ader_tools::{SanitizedCatalog, Source, ToolCatalog, ToolHost, ToolProvider};
use serde_json::{json, Value};

use crate::prompt::{Prefix, TOOL_NAME};
use crate::session::Session;

const SCRIPT_MEMORY_BYTES: usize = 256 * 1024 * 1024;
const SCRIPT_OUTPUT_BYTES: usize = 40 * 1024;
/// What all scripts of one task may write to spill files together (the figure the exec spill
/// files in `ader-tools` use).
const SPILL_ALLOWANCE: u64 = 256 * 1024 * 1024;
/// Consecutive `pause_turn` responses that are sent back before the task is given up.
const MAX_PAUSE_RESENDS: u32 = 5;
const EXPECTED_INPUT: &str = "call it with {\"code\": \"<JavaScript>\"}.";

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
    /// First event of a run: the model and the limits it runs under.
    TaskStarted {
        model: String,
        effort: Option<String>,
        max_tokens: u32,
        token_budget: u64,
        script_s: u64,
    },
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
    /// A host call a script made, reported when the script ends and before its
    /// `ScriptFinished`. Arguments are redacted like the audit log's.
    HostCall {
        /// The script that made the call.
        index: u32,
        call: HostCall,
    },
    /// The reporting of a script's host calls stopped at the cap: calls that finished after the
    /// last one reported (its `seq` is `last_seq`) are not reported, though they are enforced and
    /// audited. Events are in completion order, so `last_seq` is a place in the stream, not a
    /// bound on the invocation numbers that were reported.
    EventsTruncated {
        index: u32,
        last_seq: serde_json::Value,
    },
    /// Host calls of a script that were not reported because there were too many.
    HostCallsDropped {
        index: u32,
        count: u64,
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

    /// Stable name of the exit, as in the session log and the event stream.
    pub fn name(self) -> &'static str {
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
    spill_allowance: u64,
    catalog: Arc<ToolCatalog>,
    providers: Vec<(Source, Arc<dyn ToolProvider>)>,
}

#[derive(Default)]
struct Stats {
    turns: u32,
    usage: Usage,
    scripts: u32,
    scripts_failed: u32,
    audit_warned: bool,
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
        Self {
            provider,
            engine,
            redactor: Redactor::new(env_secrets()),
            spill_allowance: SPILL_ALLOWANCE,
            catalog: ToolCatalog::builtin(),
            providers: Vec::new(),
        }
    }

    /// The tools of this agent's tasks. One catalog renders the prompt prefix and decides what
    /// scripts can call, so register extra namespaces (MCP, code graph) here.
    #[must_use]
    pub fn with_catalog(mut self, catalog: Arc<ToolCatalog>) -> Self {
        self.catalog = catalog;
        self
    }

    /// Runs the catalog's tools of `source` that are not built in.
    #[must_use]
    pub fn with_provider(mut self, source: Source, provider: Arc<dyn ToolProvider>) -> Self {
        self.providers.push((source, provider));
        self
    }

    /// Adds `tools.code.*` when the project has a code graph (see `ader_tools::code_available`); without
    /// one the catalog, and so the prompt prefix, is the built-in one, byte for byte.
    pub fn with_code_graph(self, project_root: &Path, config: &Config) -> Result<Self, String> {
        self.with_code_provider(project_root, config, |provider| provider)
    }

    /// [`Self::with_code_graph`] that parses in this process instead of in a worker started from the ader
    /// binary. For tests that are not that binary; a file that overflows the stack ends the process.
    pub fn with_code_graph_parsing_in_process(
        self,
        project_root: &Path,
        config: &Config,
    ) -> Result<Self, String> {
        self.with_code_provider(project_root, config, ader_tools::CodeProvider::parsing_in_process)
    }

    fn with_code_provider(
        self,
        project_root: &Path,
        config: &Config,
        configure: fn(ader_tools::CodeProvider) -> ader_tools::CodeProvider,
    ) -> Result<Self, String> {
        if !ader_tools::code_available(project_root, config) {
            return Ok(self);
        }
        let catalog = ader_tools::catalog_with_code(project_root, config).map_err(|e| e.to_string())?;
        let provider = configure(
            ader_tools::CodeProvider::new(project_root, config)
                .map_err(|e| format!("cannot use `{}` as the project: {e}", project_root.display()))?,
        );
        Ok(self.with_catalog(catalog).with_provider(Source::Code, Arc::new(provider)))
    }

    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Replaces the bytes all scripts of one task may write to spill files together.
    pub fn with_spill_allowance(mut self, bytes: u64) -> Self {
        self.spill_allowance = bytes;
        self
    }

    /// Runs the task to its end. Every failure ends up in the [`Report`]; nothing panics on
    /// provider or script behaviour.
    pub fn run(&self, task: &Task, cancel: &AtomicBool, on_event: &mut dyn FnMut(Event)) -> Report {
        let started = Instant::now();
        // What the model and the audit log see of the tools is cleaned of secrets before the prefix is
        // rendered and hashed; a tool name that contains one is refused, not shown.
        // A task that was cancelled before it started skips that work and the catalog's checks:
        // it sends no request, so the built-in prefix only fills the session header.
        let (catalog, catalog_error) = if cancel.load(Ordering::Relaxed) {
            (SanitizedCatalog::builtin(), None)
        } else {
            match self.catalog.sanitized(&self.redactor) {
                Ok(catalog) => (Arc::new(catalog), None),
                Err(e) => (SanitizedCatalog::builtin(), Some(e.to_string())),
            }
        };
        let prefix = Prefix::with_catalog(task.config, &catalog);
        let model = model_id(&task.config.model.use_).to_owned();
        on_event(Event::TaskStarted {
            model: model.clone(),
            effort: task.config.model.effort.clone(),
            max_tokens: task.config.model.max_tokens,
            token_budget: task.config.budget.tokens,
            script_s: task.config.budget.script_s,
        });

        // Everything ader keeps in the project goes through `state_dir`, which refuses a
        // symlinked `.ader` and adds the `.gitignore`. Without it nothing is written there.
        let state = state_dir(task.project_root);
        let mut session = Session::disabled(self.redactor.clone());
        match &state {
            Ok(dir) if task.session => match Session::create(dir, self.redactor.clone()) {
                Ok(created) => session = created,
                Err(e) => on_event(Event::SessionError(format!("cannot create the session log: {e}"))),
            },
            Ok(_) => {}
            Err(e) if task.session => on_event(Event::SessionError(format!(
                "cannot use the state directory, so no session log is written: {e}"
            ))),
            Err(_) => {}
        }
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
                    "declaration_tokens": task.config.budget.declaration_tokens,
                    "hint": task.config.hooks.hint,
                },
            }),
        );

        let mut stats = Stats::default();
        let finish = match catalog_error {
            Some(e) => Finish::error(String::new(), format!("cannot use the tool catalog: {e}")),
            None => self.drive(task, &prefix, &catalog, &model, cancel, on_event, &mut session, &mut stats),
        };

        let cost = cost_usd(&model, &stats.usage);
        let hit_rate = cache_hit_rate(&stats.usage);
        let used = tokens(&stats.usage);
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
                "cost_known": cost.is_some(),
                "tokens_used": used,
                "budget_exceeded": used > task.config.budget.tokens,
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
        catalog: &Arc<SanitizedCatalog>,
        model: &str,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event),
        session: &mut Session,
        stats: &mut Stats,
    ) -> Finish {
        let config = task.config;
        let host = match ToolHost::new(task.project_root.to_path_buf(), config, self.redactor.clone()) {
            Ok(host) => {
                let host = match host.with_catalog(catalog.clone()) {
                    Ok(host) => host,
                    Err(e) => {
                        return Finish::error(String::new(), format!("cannot use the tool catalog: {e}"))
                    }
                };
                Arc::new(self.providers.iter().fold(host, |h, (s, p)| h.with_provider(s.clone(), p.clone())))
            }
            Err(e) => {
                return Finish::error(
                    String::new(),
                    format!("cannot set up the tools in `{}`: {e}", task.project_root.display()),
                )
            }
        };
        if let Some(warning) = host.sandbox_warning() {
            on_event(Event::SessionError(warning));
        }
        let mut limits = Limits {
            memory_bytes: SCRIPT_MEMORY_BYTES,
            time: Duration::from_secs(config.budget.script_s),
            output_bytes: SCRIPT_OUTPUT_BYTES,
            // Set before each script, once the task's directory has been checked.
            spill_dir: PathBuf::new(),
            spill_dir_fd: None,
            // What is left of the task's allowance; every run subtracts what it wrote.
            spill_bytes: self.spill_allowance,
            concurrent_calls: DEFAULT_CONCURRENT_CALLS,
            max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
            max_pending_reply_bytes: DEFAULT_MAX_PENDING_REPLY_BYTES,
        };
        let budget = TokenBudget::new(config.budget.tokens);
        let mut store = Store::new();
        let mut pauses = 0u32;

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
                Err(e) => {
                    // The API bills what it streamed before failing.
                    // The failure is the reason the task stopped (exit 1), so crossing the budget
                    // here raises no `BudgetExceeded` event; the error text carries it as a note.
                    let over_budget = e.usage().is_some_and(|billed| {
                        add(&mut stats.usage, billed);
                        budget.add(tokens(billed)) == BudgetState::Exceeded
                    });
                    let mut finish = match e.kind() {
                        LlmError::Cancelled => return Finish::cancelled(),
                        LlmError::ToolInput(detail) => Finish::error(
                            String::new(),
                            format!(
                                "the model's script was cut off at model.max_tokens ({}); raise \
                                 model.max_tokens in ader.toml or ask for smaller scripts ({detail})",
                                config.model.max_tokens
                            ),
                        ),
                        LlmError::SpendLimitReached(detail) => Finish::error(
                            String::new(),
                            format!(
                                "the provider's spend limit was reached ({detail}); requests fail \
                                 until the limit is raised or access resumes"
                            ),
                        ),
                        _ => Finish::error(String::new(), e.to_string()),
                    };
                    if let (true, Some(message)) = (over_budget, finish.error.as_mut()) {
                        message.push_str(&format!(
                            " (the tokens billed for the failed call also used up the token budget of {}: {} used)",
                            budget.limit(),
                            budget.used()
                        ));
                    }
                    return finish;
                }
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

            // A final answer needs no further call, so crossing the budget with it is no failure.
            let final_answer = response.stop_reason == StopReason::EndTurn && response.tool_uses.is_empty();
            if budget.add(tokens(&response.usage)) == BudgetState::Exceeded && !final_answer {
                on_event(Event::BudgetExceeded { used: budget.used(), limit: budget.limit() });
                return Finish {
                    exit: Exit::BudgetExceeded,
                    final_text: budget_text(&budget, stats, &response),
                    error: Some(format!("token budget of {} tokens used up", budget.limit())),
                };
            }

            if response.stop_reason != StopReason::Refusal && !response.tool_uses.is_empty() {
                pauses = 0;
                for tool_use in &response.tool_uses {
                    if cancel.load(Ordering::Relaxed) {
                        return Finish::cancelled();
                    }
                    let result = self.run_tool_use(
                        tool_use,
                        task,
                        &host,
                        &mut limits,
                        &mut store,
                        stats,
                        cancel,
                        on_event,
                    );
                    // The log is opened on the first call, so this is the earliest point to know.
                    if !stats.audit_warned {
                        if let Some(reason) = host.audit_error() {
                            stats.audit_warned = true;
                            on_event(Event::SessionError(format!(
                                "the audit log is off for this run: {reason}"
                            )));
                        }
                    }
                    log(
                        session,
                        on_event,
                        json!({
                            "type": "tool_result",
                            "time": now_rfc3339(),
                            "tool_use_id": tool_use.id,
                            "content": result.content,
                            "is_error": result.is_error,
                            "duration_s": result.duration.map(|d| d.as_secs_f64()),
                        }),
                    );
                    if result.cancelled {
                        return Finish::cancelled();
                    }
                    history.push(Message::ToolResult {
                        tool_use_id: tool_use.id.clone(),
                        content: result.content,
                        is_error: result.is_error,
                        cache: false,
                    });
                }
                continue;
            }

            match &response.stop_reason {
                StopReason::EndTurn => return Finish::ok(response.text),
                StopReason::PauseTurn => {
                    pauses += 1;
                    if pauses > MAX_PAUSE_RESENDS {
                        return Finish::error(
                            response.text,
                            format!(
                                "the model paused its turn {pauses} times in a row without finishing \
                                 (stop reason: pause_turn); stopped after {MAX_PAUSE_RESENDS} resends"
                            ),
                        );
                    }
                }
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

    /// Runs one tool use. A malformed one (invalid input, wrong tool, no `code`) is answered
    /// with an error result and counts as a failed script, so the stats show the wasted turn.
    #[allow(clippy::too_many_arguments)]
    fn run_tool_use(
        &self,
        tool_use: &ToolUse,
        task: &Task,
        host: &Arc<ToolHost>,
        limits: &mut Limits,
        store: &mut Store,
        stats: &mut Stats,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event),
    ) -> ToolRun {
        stats.scripts += 1;
        let index = stats.scripts;
        on_event(Event::ScriptStarted { index });

        let code = tool_use.input.get("code").and_then(Value::as_str);
        let rejection = if let Some(reason) = &tool_use.invalid {
            Some(format!("{reason}\n{EXPECTED_INPUT}"))
        } else if tool_use.name != TOOL_NAME {
            Some(format!(
                "Unknown tool `{}`. The only tool is `{TOOL_NAME}`; {EXPECTED_INPUT}",
                tool_use.name
            ))
        } else if code.is_none() {
            Some(format!("Invalid input for `{TOOL_NAME}`: expected a string field `code`. {EXPECTED_INPUT}"))
        } else {
            None
        };
        let (Some(code), None) = (code, &rejection) else {
            let content = self.redactor.redact_str(&rejection.unwrap_or_default()).into_owned();
            stats.scripts_failed += 1;
            on_event(Event::ScriptFinished {
                index,
                ok: false,
                duration: Duration::ZERO,
                error: Some(content.lines().next().unwrap_or_default().to_owned()),
            });
            return ToolRun { content, is_error: true, duration: None, cancelled: false };
        };

        // The name and the descriptor from one look: output is written through the descriptor
        // or not at all, never into a directory made by name. The refusal is reported at cleanup.
        match host.spills().target() {
            Ok((dir, fd)) => {
                limits.spill_dir = dir;
                limits.spill_dir_fd = Some(fd);
            }
            // The task can continue; truncated output will be reported as not kept.
            Err(_) => {
                limits.spill_bytes = 0;
                limits.spill_dir_fd = None;
            }
        }
        let mut outcome = self.engine.run(code, host.clone(), limits, store, cancel);
        // The engine counts what it wrote; the file itself could have been changed by the script.
        if let Some(cut) = &mut outcome.truncated {
            limits.spill_bytes = limits.spill_bytes.saturating_sub(cut.written_bytes);
            cut.full_output = cut.full_output.as_deref().and_then(|path| host.spills().relative_path(path));
        }
        let (calls, dropped) = host.take_calls();
        let last_seq = calls.last().map(|c| c.seq.clone());
        for call in calls {
            on_event(Event::HostCall { index, call });
        }
        if dropped > 0 {
            on_event(Event::EventsTruncated { index, last_seq: last_seq.unwrap_or(serde_json::Value::Null) });
            on_event(Event::HostCallsDropped { index, count: dropped });
        }
        name_time_limit(&mut outcome, task.config.budget.script_s);
        if !outcome.ok {
            stats.scripts_failed += 1;
        }
        // The script's own output is not redacted by the host calls; the model, the session log
        // and the front end must not get a secret a script printed.
        // Redact before taking the first line: a secret that spans lines must not be cut into pieces
        // that no longer match.
        let error_line = first_line(&self.redactor.redact_str(&error_text(&outcome)));
        on_event(Event::ScriptFinished {
            index,
            ok: outcome.ok,
            duration: outcome.duration,
            error: (!outcome.ok).then_some(error_line),
        });
        ToolRun {
            content: self.redactor.redact_str(&render(&outcome)).into_owned(),
            is_error: !outcome.ok,
            duration: Some(outcome.duration),
            cancelled: outcome.error.as_ref().is_some_and(|e| e.kind == ErrorKind::Cancelled),
        }
    }
}

struct ToolRun {
    content: String,
    is_error: bool,
    duration: Option<Duration>,
    /// The script was stopped by the cancel flag.
    cancelled: bool,
}

fn tokens(usage: &Usage) -> u64 {
    usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write)
        .saturating_add(usage.output)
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

fn error_text(outcome: &Outcome) -> String {
    match &outcome.error {
        Some(e) => format!("{}: {}", e.name, e.message),
        None => "script failed".to_owned(),
    }
}

fn first_line(text: &str) -> String {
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
    total.input = total.input.saturating_add(more.input);
    total.output = total.output.saturating_add(more.output);
    total.cache_read = total.cache_read.saturating_add(more.cache_read);
    total.cache_write = total.cache_write.saturating_add(more.cache_write);
}

fn cache_hit_rate(usage: &Usage) -> Option<f64> {
    let total = usage.cache_read.saturating_add(usage.cache_write).saturating_add(usage.input);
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
