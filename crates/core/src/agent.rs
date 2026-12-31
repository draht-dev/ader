//! The agent loop: send, run the scripts the model asks for, send the results back.
//!
//! The history is append-only. Dynamic information (violations, budget notes) only ever
//! enters at its end, inside tool results, so the cached prefix stays valid.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{
    render, Engine, ErrorKind, Limits, Outcome, SpillMask, SpillMaskFactory, Store, DEFAULT_CONCURRENT_CALLS,
    DEFAULT_MAX_PENDING_REPLY_BYTES, DEFAULT_MAX_REPLY_BYTES,
};
use ader_hooks::{
    env_credentials, env_secrets, now_rfc3339, state_dir, BudgetState, BudgetUse, HostCall, Redactor,
    StreamMasker, TokenBudget,
};
use ader_llm::{
    Attempt, Billing, CacheTtl, Chain, LlmError, Message, Provider, Request, Response, StopReason,
    StreamEvent, SystemBlock, Tool, ToolUse, Usage, UsageKnown,
};
use ader_mcp::Servers;
use ader_tools::{SanitizedCatalog, Source, ToolCatalog, ToolHost, ToolProvider};
use serde_json::{json, Value};

use crate::cache::{CacheMiss, Sending};
use crate::conversation::Conversation;
use crate::cost_log::{CostLog, Prompt, Requests};
use crate::project::ProjectContext;
use crate::prompt::{Prefix, TOOL_NAME};
use crate::route::{Fallback, ModelTurns, Route};
use crate::session::{run_id, Session};
use crate::task_budget::{Hints, TaskClock, TASK_MIN, TOKENS};

const SCRIPT_MEMORY_BYTES: usize = 256 * 1024 * 1024;
const SCRIPT_OUTPUT_BYTES: usize = 40 * 1024;
/// What all scripts of one task may write to spill files together (the figure the exec spill
/// files in `ader-tools` use).
const SPILL_ALLOWANCE: u64 = 256 * 1024 * 1024;
/// Consecutive `pause_turn` responses that are sent back before the task is given up.
const MAX_PAUSE_RESENDS: u32 = 5;
/// A wait before another attempt that is no longer than this is not reported.
const SILENT_WAIT: Duration = Duration::from_secs(1);
const EXPECTED_INPUT: &str = "call it with {\"code\": \"<JavaScript>\"}.";

pub struct Task<'a> {
    pub prompt: &'a str,
    pub project_root: &'a Path,
    pub config: &'a Config,
    /// Write a session log under `<project_root>/.ader/sessions/` and the cost log.
    pub session: bool,
}

/// Progress of a run, for the front end.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// First event of a run: the model and the limits it runs under.
    TaskStarted {
        /// The role that names the models, if one does; `provider` and `model` are its first.
        role: Option<String>,
        provider: String,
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
        /// Who answered.
        provider: String,
        model: String,
        usage: Usage,
        /// Which fields of `usage` the provider reported; the others are 0 there but unknown.
        usage_known: UsageKnown,
        cache_hit_rate: Option<f64>,
        /// The request read less from the cache than the one before it had left there.
        cache_miss: Option<CacheMiss>,
        cost_usd: Option<f64>,
    },
    /// A model gave no answer and the next one of the role takes over the turn.
    ModelFallback(Fallback),
    /// A request failed and is sent again to the same model after a wait of more than one second.
    Retry {
        turn: u32,
        /// `provider/model-id`.
        model: String,
        /// [`LlmError::code`] of the failure.
        reason: &'static str,
        wait: Duration,
        /// The attempt that comes next, from 2, and how many there are at most.
        attempt: u32,
        attempts: u32,
    },
    /// A budget of the whole task is used up and the task ends.
    BudgetExceeded {
        /// `budget.tokens` (counted in tokens) or `budget.task_min` (in whole minutes).
        rule: &'static str,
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
    /// Cancelled because the terminal is gone.
    HungUp = 129,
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
            Self::HungUp | Self::Cancelled => "cancelled",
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
    /// Which fields of `usage` every response reported; the others are 0 there but unknown.
    pub usage_known: UsageKnown,
    /// `None` when neither the provider's price table nor the provider itself gave a price.
    pub cost_usd: Option<f64>,
    pub scripts: u32,
    pub scripts_failed: u32,
    /// cache_read / (cache_read + cache_write + input) over the whole task.
    pub cache_hit_rate: Option<f64>,
    pub session_path: Option<PathBuf>,
    pub error: Option<String>,
    /// The role that named the models, if one did.
    pub role: Option<String>,
    /// The models that answered, in order, and why one took over from another.
    pub models: Vec<ModelTurns>,
    pub fallbacks: Vec<Fallback>,
}

enum Models {
    /// The model `model.use` names.
    One(Box<dyn Provider>),
    /// The models of a role.
    Chain(Chain),
}

pub struct Agent {
    models: Models,
    engine: Box<dyn Engine>,
    redactor: Redactor,
    spill_allowance: u64,
    catalog: Arc<ToolCatalog>,
    providers: Vec<(Source, Arc<dyn ToolProvider>)>,
    project: ProjectContext,
    own_sessions: bool,
    hangup: Arc<AtomicBool>,
    /// The user was told that programs run under Landlock in place of bubblewrap: once per agent, not per task.
    fallback_told: AtomicBool,
    mcp: Servers,
}

struct Stats {
    turns: u32,
    usage: Usage,
    /// What every response so far reported.
    known: UsageKnown,
    /// Provider calls that were billed: every response, and every failed call that reported usage.
    calls: u32,
    /// Sum of the costs of the calls whose cost is known; each call is priced on its own.
    cost: f64,
    /// Billed calls with no known cost: the total is unknown while there is one.
    cost_unknown_calls: u32,
    /// Tokens counted against `budget.tokens`.
    billed_tokens: u64,
    /// Billed calls whose token count the provider did not give at all.
    unmetered_calls: u32,
    scripts: u32,
    scripts_failed: u32,
    audit_warned: bool,
    /// The user knows that `.ader` cannot be used.
    no_state_dir: bool,
    /// The budget that ended the task.
    exceeded: Option<&'static str>,
}

impl Stats {
    fn new() -> Self {
        Self {
            turns: 0,
            usage: Usage::default(),
            known: UsageKnown::ALL,
            calls: 0,
            cost: 0.0,
            cost_unknown_calls: 0,
            billed_tokens: 0,
            unmetered_calls: 0,
            scripts: 0,
            scripts_failed: 0,
            audit_warned: false,
            no_state_dir: false,
            exceeded: None,
        }
    }

    /// Reports the budget that ends the task.
    fn exceed(&mut self, on_event: &mut dyn FnMut(Event), rule: &'static str, used: u64, limit: u64) {
        self.exceeded = Some(rule);
        on_event(Event::BudgetExceeded { rule, used, limit });
    }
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

/// Why a task stops when opaque content holds a credential.
const OPAQUE_SECRET: &str = "a signed or provider-opaque block of the conversation (thinking, reasoning, extra content) holds a configured credential: it can be \
    sent neither unchanged (it would expose it) nor masked (its signature would fail), so \
    the task stops";

impl Agent {
    /// Redacts the values of secret-looking environment variables, in tool output and in the
    /// session log.
    pub fn new(provider: Box<dyn Provider>, engine: Box<dyn Engine>) -> Self {
        Self::with_models(Models::One(provider), engine)
    }

    /// [`Agent::new`] for the models of a role: the chain decides who answers, and `model.use` of the
    /// configuration has to be its first model.
    pub fn with_chain(chain: Chain, engine: Box<dyn Engine>) -> Self {
        Self::with_models(Models::Chain(chain), engine)
    }

    /// The role whose models this agent uses, if it has one.
    pub fn role(&self) -> Option<&str> {
        match &self.models {
            Models::One(_) => None,
            Models::Chain(chain) => Some(chain.role()),
        }
    }

    fn with_models(models: Models, engine: Box<dyn Engine>) -> Self {
        Self {
            models,
            engine,
            redactor: Redactor::with_credentials(env_secrets(), env_credentials()),
            spill_allowance: SPILL_ALLOWANCE,
            catalog: ToolCatalog::builtin(),
            providers: Vec::new(),
            project: ProjectContext::default(),
            own_sessions: false,
            hangup: Arc::default(),
            fallback_told: AtomicBool::new(false),
            mcp: Servers::default(),
        }
    }

    /// See [`ToolHost::with_own_sessions`]: only for an executable whose `main` calls
    /// `ader_sandbox::dispatch`.
    #[must_use]
    pub fn with_own_sessions(mut self) -> Self {
        self.own_sessions = true;
        self
    }

    /// `hangup`: set before the cancel flag of a task when the reason is a lost terminal.
    #[must_use]
    pub fn with_hangup(mut self, hangup: Arc<AtomicBool>) -> Self {
        self.hangup = hangup;
        self
    }

    /// Puts the project's instructions and skills in the prompt prefix. They are read once, by the
    /// caller, so the prefix stays the same for every task of this agent.
    #[must_use]
    pub fn with_project(mut self, project: ProjectContext) -> Self {
        self.project = project;
        self
    }

    /// Gives every task the tools of these MCP servers and masks the secrets they are configured with.
    #[must_use]
    pub fn with_mcp(mut self, servers: Servers) -> Self {
        self.redactor = self.redactor.plus(servers.secrets());
        self.mcp = servers;
        self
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
        self.redactor = redactor.plus(self.mcp.secrets());
        self
    }

    /// Replaces the bytes all scripts of one task may write to spill files together.
    pub fn with_spill_allowance(mut self, bytes: u64) -> Self {
        self.spill_allowance = bytes;
        self
    }

    // A citation's readable fields can be masked. Only its encrypted index must survive replay unchanged.
    fn citation_indices(block: &Value) -> impl Iterator<Item = &Value> {
        block
            .get("citations")
            .filter(|_| block["type"] == "text")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|citation| citation.get("encrypted_index"))
    }

    /// Whether a block that the provider sent opaque (thinking, reasoning, extra content, also on a call) holds a
    /// configured credential.
    fn opaque_secret(&self, blocks: &[Value]) -> bool {
        let holds = |v: &Value| {
            let mut masked = v.clone();
            self.redactor.redact_value(&mut masked);
            masked != *v
        };
        blocks.iter().any(|block| {
            let kind = block.get("type").and_then(Value::as_str);
            matches!(
                kind,
                Some(
                    "thinking"
                        | "redacted_thinking"
                        | "reasoning_content"
                        | "reasoning"
                        | "compaction"
                        | "reasoning_details"
                        | "extra_content"
                )
            ) && holds(block)
                || (kind == Some("tool_use") && block.get("extra_content").is_some_and(holds))
                || Self::citation_indices(block).any(holds)
        })
    }

    /// The request sink: `request` with every credential masked in every string it carries and in
    /// every object key: the model id, the system text, the tool (its schema keys too), the effort,
    /// the whole conversation. The ids that pair a call with its result are masked the same way, so
    /// they stay equal. Anything not masked here would be sent as it is.
    ///
    /// `Err` when a signed thinking block holds a configured secret: its text and signature must reach the
    /// provider unchanged (a masked block fails the signature check, on this turn and on every later one),
    /// so the request cannot be sent at all.
    fn mask_request(&self, request: &Request) -> Result<Request, String> {
        let mask = |text: &str| self.redactor.redact_str(text).into_owned();
        let value = |v: &Value| {
            let mut v = v.clone();
            self.redactor.redact_value(&mut v);
            v
        };
        // Two ids that differ only inside a secret would mask to one text, and the provider could no
        // longer pair a result with its call: each distinct id keeps its own outbound id, the same one
        // wherever it appears (the map is rebuilt from the whole history, so a request is a byte
        // prefix of the next).
        let mut aliases: HashMap<String, String> = HashMap::new();
        let mut taken: HashSet<String> = HashSet::new();
        let mut alias = |id: &str| -> String {
            if let Some(known) = aliases.get(id) {
                return known.clone();
            }
            let base = mask(id);
            let mut out = base.clone();
            let mut n = 2;
            while taken.contains(&out) {
                out = format!("{base}-{n}");
                n += 1;
            }
            taken.insert(out.clone());
            aliases.insert(id.to_owned(), out.clone());
            out
        };
        let mut signed_secret = false;
        let messages = request
            .messages
            .iter()
            .map(|message| match message {
                Message::User { text, cache } => Message::User { text: mask(text), cache: *cache },
                Message::Assistant { blocks } => Message::Assistant {
                    blocks: blocks
                        .iter()
                        .map(|block| {
                            let kind = block.get("type").and_then(Value::as_str);
                            // The fields of a signed block are what the signature covers.
                            if matches!(
                                kind,
                                Some(
                                    "thinking"
                                        | "redacted_thinking"
                                        | "reasoning_content"
                                        | "reasoning"
                                        | "compaction"
                                        | "reasoning_details"
                                        | "extra_content"
                                )
                            ) {
                                signed_secret |= value(block) != *block;
                                return block.clone();
                            }
                            signed_secret |=
                                Self::citation_indices(block).any(|index| value(index) != *index);
                            let mut masked = value(block);
                            if kind == Some("tool_use") {
                                // A provider's opaque companion of a call (a signature) goes back verbatim.
                                if let Some(extra) = block.get("extra_content") {
                                    signed_secret |= value(extra) != *extra;
                                    masked["extra_content"] = extra.clone();
                                }
                                if let Some(id) = block.get("id").and_then(Value::as_str) {
                                    masked["id"] = Value::String(alias(id));
                                }
                            }
                            masked
                        })
                        .collect(),
                },
                Message::ToolResult { tool_use_id, content, is_error, cache } => Message::ToolResult {
                    tool_use_id: alias(tool_use_id),
                    content: mask(content),
                    is_error: *is_error,
                    cache: *cache,
                },
            })
            .collect();
        if signed_secret {
            return Err(OPAQUE_SECRET.to_owned());
        }
        Ok(Request {
            model: mask(&request.model),
            system: request
                .system
                .iter()
                .map(|b| SystemBlock { text: mask(&b.text), cache: b.cache })
                .collect(),
            tool: Tool {
                name: mask(&request.tool.name),
                description: mask(&request.tool.description),
                input_schema: value(&request.tool.input_schema),
            },
            messages,
            effort: request.effort.as_deref().map(mask),
            ..request.clone()
        })
    }

    /// `event` with every configured credential replaced. Text deltas are masked on their way in
    /// (a key can span deltas), so they pass unchanged.
    fn mask_event(&self, event: Event) -> Event {
        let mask = |text: String| self.redactor.redact_str(&text).into_owned();
        match event {
            Event::TaskStarted { role, provider, model, effort, max_tokens, token_budget, script_s } => {
                Event::TaskStarted {
                    role: role.map(mask),
                    provider: mask(provider),
                    model: mask(model),
                    effort: effort.map(mask),
                    max_tokens,
                    token_budget,
                    script_s,
                }
            }
            Event::Turn {
                turn,
                provider,
                model,
                usage,
                usage_known,
                cache_hit_rate,
                cache_miss,
                cost_usd,
            } => Event::Turn {
                turn,
                provider: mask(provider),
                model: mask(model),
                usage,
                usage_known,
                cache_hit_rate,
                cache_miss,
                cost_usd,
            },
            Event::ModelFallback(fallback) => Event::ModelFallback(fallback.masked(&mask)),
            Event::Retry { turn, model, reason, wait, attempt, attempts } => {
                Event::Retry { turn, model: mask(model), reason, wait, attempt, attempts }
            }
            Event::ScriptFinished { index, ok, duration, error } => {
                Event::ScriptFinished { index, ok, duration, error: error.map(mask) }
            }
            Event::HostCall { index, mut call } => {
                call.function = mask(call.function);
                call.violation = call.violation.map(mask);
                call.rule = call.rule.map(mask);
                self.redactor.redact_value(&mut call.args);
                Event::HostCall { index, call }
            }
            Event::SessionError(message) => Event::SessionError(mask(message)),
            other => other,
        }
    }

    /// Books one billed call and returns its cost. The task's cost is the sum of the calls' own
    /// costs, because price tiers (Haiku's 100K-token prompt tier) apply to a call, not to a total.
    fn account(&self, stats: &mut Stats, route: &Route, b: &Billing) -> Option<f64> {
        let cost = route.call_cost(b);
        stats.calls += 1;
        add(&mut stats.usage, &b.usage);
        stats.known = stats.known.and(b.known);
        match cost {
            Some(c) => stats.cost += c,
            None => stats.cost_unknown_calls += 1,
        }
        match b.budget_tokens() {
            Some(n) => stats.billed_tokens = stats.billed_tokens.saturating_add(n),
            None => stats.unmetered_calls += 1,
        }
        cost
    }

    /// Books one billed call that failed. Returns its `failed_call` log line and whether it used
    /// up the token budget.
    fn book_failed(
        &self,
        stats: &mut Stats,
        route: &Route,
        budget: &TokenBudget,
        billed: &Billing,
        error: &str,
    ) -> (Value, bool) {
        let cost = self.account(stats, route, billed);
        let counted = billed.budget_tokens();
        let over = counted.is_some_and(|n| budget.add(n) == BudgetState::Exceeded);
        let line = json!({
            "type": "failed_call",
            "time": now_rfc3339(),
            "provider": route.provider(),
            "model": route.model_id(),
            "error": error,
            "usage": usage_json(&billed.usage, billed.known),
            "total_tokens": billed.total_tokens,
            "billed_tokens": counted,
            "cost_usd": cost,
        });
        (line, over)
    }

    /// Runs the task to its end. Every failure ends up in the [`Report`]; nothing panics on
    /// provider or script behaviour.
    pub fn run(&self, task: &Task, cancel: &AtomicBool, emit: &mut dyn FnMut(Event)) -> Report {
        self.run_in(&mut Conversation::new(), task, cancel, emit)
    }

    /// Like [`Agent::run`], as the next prompt of `conversation`: the model sees what came before. Budgets
    /// and limits are those of one task. However the task ends, the conversation can go on.
    pub fn run_in(
        &self,
        conversation: &mut Conversation,
        task: &Task,
        cancel: &AtomicBool,
        emit: &mut dyn FnMut(Event),
    ) -> Report {
        let started = Instant::now();
        // One rule for everything that leaves the agent: no configured credential, in any event.
        let mut masked = |event: Event| emit(self.mask_event(event));
        let on_event: &mut dyn FnMut(Event) = &mut masked;
        // What the model and the audit log see of the tools is cleaned of secrets before the prefix is
        // rendered and hashed; a tool name that contains one is refused, not shown.
        // A task that was cancelled before it started skips that work and the catalog's checks:
        // it sends no request, so the built-in prefix only fills the session header.
        let (catalog, catalog_error) = if cancel.load(Ordering::Relaxed) {
            (SanitizedCatalog::builtin(), None)
        } else {
            let catalog = self.catalog.for_config(task.config).and_then(|c| self.mcp.name_in(&c));
            match catalog.and_then(|c| c.sanitized(&self.redactor)) {
                Ok(catalog) => (Arc::new(catalog), None),
                Err(e) => (SanitizedCatalog::builtin(), Some(e.to_string())),
            }
        };
        let project = self.project.prompt_section();
        let prefix = Prefix::with_project(task.config, &catalog, &self.redactor.redact_str(&project));
        let mut route = match &self.models {
            Models::One(provider) => Route::single(&task.config.model.use_, &**provider),
            Models::Chain(chain) => {
                Route::of_chain(chain, &task.config.model.use_, conversation.author.clone())
            }
        };
        on_event(Event::TaskStarted {
            role: route.role().map(str::to_owned),
            provider: route.provider().to_owned(),
            model: route.model_id().to_owned(),
            effort: task.config.model.effort.clone(),
            max_tokens: task.config.model.max_tokens,
            token_budget: task.config.budget.tokens,
            script_s: task.config.budget.script_s,
        });
        if let Models::Chain(chain) = &self.models {
            for warning in chain.warnings() {
                on_event(Event::SessionError(warning.clone()));
            }
        }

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
            Err(e) => on_event(Event::SessionError(format!(
                "cannot use `.ader` in the project folder, so {}output that is too long is cut and not kept: {e}",
                if task.session { "no session log and no cost log is written, and " } else { "" }
            ))),
        }
        let mut costs = CostLog::disabled();
        if task.session && state.is_ok() {
            let named =
                session.path().and_then(Path::file_stem).map(|name| name.to_string_lossy().into_owned());
            match CostLog::create(task.project_root, named.unwrap_or_else(run_id), self.redactor.clone()) {
                Ok(created) => costs = created,
                Err(e) => on_event(Event::SessionError(format!("cannot create the cost log: {e}"))),
            }
        }
        log(
            &mut session,
            on_event,
            json!({
                "type": "session",
                "time": now_rfc3339(),
                "ader_version": env!("CARGO_PKG_VERSION"),
                "role": route.role(),
                "models": route.names(),
                "provider": route.provider(),
                "model": route.model_id(),
                "effort": task.config.model.effort,
                "engine": self.engine.name(),
                "prefix_hash": prefix.hash,
                "config": {
                    "max_tokens": task.config.model.max_tokens,
                    "cache_ttl": task.config.model.cache_ttl,
                    "max_file_kb": task.config.budget.max_file_kb,
                    "script_s": task.config.budget.script_s,
                    "tokens": task.config.budget.tokens,
                    "declaration_tokens": task.config.budget.declaration_tokens,
                    "read_mb": task.config.budget.read_mb,
                    "write_mb": task.config.budget.write_mb,
                    "exec_max": task.config.budget.exec_max,
                    "task_min": task.config.budget.task_time.map(|t| t.as_secs() / 60),
                    "deny": task.config.hooks.deny.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    "hint": task.config.hooks.hint,
                },
            }),
        );

        if let Some(line) = conversation.continues() {
            log(&mut session, on_event, line);
        }

        let mut stats = Stats::new();
        stats.no_state_dir = state.is_err();
        let clock = TaskClock::new(started, task.config.budget.task_time);
        let finish = match catalog_error {
            Some(e) => Finish::error(String::new(), format!("cannot use the tool catalog: {e}")),
            None => self.drive(
                conversation,
                task,
                &prefix,
                &catalog,
                &mut route,
                &mut costs,
                cancel,
                &clock,
                on_event,
                &mut session,
                &mut stats,
            ),
        };
        conversation.settle(finish.exit, session.path());
        conversation.author = route.author().map(str::to_owned);

        let finish = Finish {
            exit: match finish.exit {
                Exit::Cancelled if self.hangup.load(Ordering::SeqCst) => Exit::HungUp,
                exit => exit,
            },
            final_text: self.redactor.redact_str(&finish.final_text).into_owned(),
            error: finish.error.map(|e| self.redactor.redact_str(&e).into_owned()),
        };
        let cost = (stats.cost_unknown_calls == 0).then_some(stats.cost);
        let hit_rate = cache_hit_rate(&stats.usage, stats.known);
        let used = stats.billed_tokens;
        let mask = |text: String| self.redactor.redact_str(&text).into_owned();
        let answered: Vec<Value> =
            route.answered().iter().map(|m| json!({"model": m.model, "turns": m.turns})).collect();
        log(
            &mut session,
            on_event,
            json!({
                "type": "summary",
                "exit": finish.exit.name(),
                "exit_code": finish.exit.code(),
                "error": finish.error,
                "turns": stats.turns,
                "usage": usage_json(&stats.usage, stats.known),
                "cost_usd": cost,
                "cost_known": cost.is_some(),
                "calls": stats.calls,
                "cost_unknown_calls": stats.cost_unknown_calls,
                "unmetered_calls": stats.unmetered_calls,
                "tokens_used": used,
                "budget_exceeded": used > task.config.budget.tokens || stats.exceeded.is_some(),
                "budget_rule": stats.exceeded,
                "scripts": stats.scripts,
                "scripts_failed": stats.scripts_failed,
                "cache_hit_rate": hit_rate,
                "role": route.role(),
                "models": answered,
                "fallbacks": route.fallbacks().len(),
                "wall_s": started.elapsed().as_secs_f64(),
            }),
        );
        Report {
            exit: finish.exit,
            final_text: finish.final_text,
            turns: stats.turns,
            usage: stats.usage,
            usage_known: stats.known,
            cost_usd: cost,
            scripts: stats.scripts,
            scripts_failed: stats.scripts_failed,
            cache_hit_rate: hit_rate,
            session_path: session.path().map(Path::to_path_buf),
            error: finish.error,
            role: route.role().map(|role| mask(role.to_owned())),
            models: route.answered().iter().map(|m| m.masked(&mask)).collect(),
            fallbacks: route.fallbacks().iter().map(|f| f.clone().masked(&mask)).collect(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drive(
        &self,
        conversation: &mut Conversation,
        task: &Task,
        prefix: &Prefix,
        catalog: &Arc<SanitizedCatalog>,
        route: &mut Route<'_>,
        costs: &mut CostLog,
        cancel: &AtomicBool,
        clock: &TaskClock,
        on_event: &mut dyn FnMut(Event),
        session: &mut Session,
        stats: &mut Stats,
    ) -> Finish {
        let config = task.config;
        let host = match ToolHost::new(task.project_root.to_path_buf(), config, self.redactor.clone()) {
            Ok(host) => {
                let host = host.with_seen_files(conversation.seen.clone());
                let host = if self.own_sessions { host.with_own_sessions() } else { host };
                let host = match host.with_catalog(catalog.clone()) {
                    Ok(host) => host,
                    Err(e) => {
                        return Finish::error(String::new(), format!("cannot use the tool catalog: {e}"))
                    }
                };
                let host =
                    self.providers.iter().fold(host, |h, (s, p)| h.with_provider(s.clone(), p.clone()));
                if stats.no_state_dir {
                    host.spills().refusal_is_told();
                }
                Arc::new(self.mcp.attach(host))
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
            spill_mask: {
                let redactor = self.redactor.clone();
                Some(SpillMaskFactory::new(move || Box::new(SpillMasker(StreamMasker::new(&redactor)))))
            },
            concurrent_calls: DEFAULT_CONCURRENT_CALLS,
            max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
            max_pending_reply_bytes: DEFAULT_MAX_PENDING_REPLY_BYTES,
        };
        let cache_ttl = CacheTtl::parse(&config.model.cache_ttl).unwrap_or_default();
        let budget = TokenBudget::new(config.budget.tokens);
        let mut pauses = 0u32;

        // The history keeps what happened; what leaves is masked at the sinks (the request below, the
        // session log, the events), so that one value is masked the same way wherever it is written.
        let prompt = conversation.begin(task.prompt);
        let Conversation { history, previous_last, cached, store, .. } = conversation;
        log(session, on_event, json!({"type": "user", "time": now_rfc3339(), "text": prompt}));
        let mut hints = Hints::default();
        let mut last_text = String::new();

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Finish::cancelled();
            }
            if clock.expired() {
                return out_of_time(clock, stats, 0, &last_text, on_event);
            }
            let request = Request {
                model: route.model_id().to_owned(),
                system: prefix.system.clone(),
                tool: prefix.tool.clone(),
                messages: with_cache_flags(history, *previous_last),
                max_tokens: config.model.max_tokens,
                effort: config.model.effort.clone(),
                cache_ttl,
                // What the budget still allows, so the provider stops retrying billed attempts at it.
                token_allowance: Some(budget.limit().saturating_sub(budget.used())),
            };

            // A key can arrive split over several deltas: the masker holds back the end of the text.
            let mut masker = StreamMasker::new(&self.redactor);
            let outbound = match self.mask_request(&request) {
                Ok(outbound) => outbound,
                Err(message) => return Finish::error(String::new(), message),
            };
            let turn = stats.turns + 1;
            match route.pass_over(turn, &outbound.messages) {
                Ok(None) => {}
                Ok(Some(fallback)) => {
                    note_fallback(fallback, session, on_event);
                    continue;
                }
                Err(why) => return Finish::error(String::new(), why),
            }
            let before = previous_last.replace(history.len() - 1);
            let mut sending = Sending::new(&outbound.messages, cached.as_ref());
            let mut streamed = String::new();
            let mut requests = Requests::default();
            // The text and the retries of one call both go to `on_event`, one at a time.
            let events = RefCell::new(&mut *on_event);
            let mut on_stream = |event: StreamEvent<'_>| {
                if let StreamEvent::TextDelta(text) = event {
                    let safe = masker.push(text);
                    if !safe.is_empty() {
                        streamed.push_str(&safe);
                        (events.borrow_mut())(Event::TextDelta(safe));
                    }
                }
            };
            let model = route.name();
            let mut on_attempt = |a: Attempt| {
                requests.note(a);
                if let Attempt::Failed { outcome: reason, wait, next: attempt, of: attempts, .. } = a {
                    sending.again_after(wait);
                    if wait > SILENT_WAIT {
                        let model = model.to_owned();
                        (events.borrow_mut())(Event::Retry { turn, model, reason, wait, attempt, attempts });
                    }
                }
            };
            let sent = match route.client() {
                Ok(client) => clock.watch(cancel, |stop| {
                    client.send_reporting(&outbound, stop, &mut on_stream, &mut on_attempt)
                }),
                Err(e) => Ok(Err(e.clone())),
            };
            let sent = match sent {
                Ok(sent) => sent,
                Err(e) => {
                    return Finish::error(last_text, format!("cannot watch the task's time limit: {e}"))
                }
            };
            let answer_began = requests.answer_began;
            let cache_miss = sent
                .as_ref()
                .ok()
                .and_then(|r| sending.answered(cached, route.name(), &prefix.hash, cache_ttl, r));
            let prompt = Prompt { prefix_hash: &prefix.hash, ttl: cache_ttl, miss: cache_miss };
            if let Err(problem) = costs.record(route, turn, &prompt, requests.finish(&sent)) {
                on_event(Event::SessionError(problem));
            }
            let tail = masker.finish();
            if !tail.is_empty() {
                streamed.push_str(&tail);
                on_event(Event::TextDelta(tail));
            }
            let response = match sent {
                Ok(response) => response,
                Err(e) => {
                    // The API bills what it streamed before failing.
                    // The failure is the reason the task stopped (exit 1), so crossing the budget
                    // here raises no `BudgetExceeded` event; the error text carries it as a note.
                    let mut over_budget = false;
                    let failure = e.to_string();
                    for billed in e.billings() {
                        let (line, over) = self.book_failed(stats, route, &budget, &billed, &failure);
                        log(session, on_event, line);
                        over_budget |= over;
                    }
                    // A retryable failure that used up the budget was one attempt of several: the
                    // budget, not the error, is why the task stops.
                    if over_budget && e.is_retryable() {
                        stats.exceed(on_event, TOKENS, budget.used(), budget.limit());
                        return Finish {
                            exit: Exit::BudgetExceeded,
                            final_text: format!(
                                "The token budget of {} tokens was used up by failed attempts ({} tokens used), so the task was stopped.",
                                budget.limit(),
                                budget.used()
                            ),
                            error: Some(format!("token budget of {} tokens used up ({failure})", budget.limit())),
                        };
                    }
                    // No other model is asked once the task is over.
                    if route.role().is_some() {
                        if cancel.load(Ordering::SeqCst) {
                            return Finish::cancelled();
                        }
                        if clock.expired() {
                            let text = if streamed.is_empty() { &last_text } else { &streamed };
                            return out_of_time(clock, stats, 0, text, on_event);
                        }
                    }
                    let stay = match route.fall_back(turn, &e, answer_began, &outbound.messages, &budget) {
                        Ok(fallback) => {
                            note_fallback(fallback, session, on_event);
                            // The failed request left nothing in the next model's cache.
                            *previous_last = before;
                            continue;
                        }
                        Err(stay) => stay,
                    };
                    let mut finish = match e.kind() {
                        LlmError::Cancelled if !cancel.load(Ordering::Relaxed) && clock.expired() => {
                            let text = if streamed.is_empty() { &last_text } else { &streamed };
                            return out_of_time(clock, stats, 0, text, on_event);
                        }
                        LlmError::Cancelled => return Finish::cancelled(),
                        LlmError::ToolInput(detail) => {
                            let (at, way) =
                                cut_off(route, config.model.max_tokens, "ask for smaller scripts");
                            let message = format!("the model's script was cut off at {at}; {way} ({detail})");
                            Finish::error(String::new(), message)
                        }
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
                    } else if let (Some(note), Some(message)) = (stay.note(), finish.error.as_mut()) {
                        message.push_str(&format!(" ({}: {note})", route.name()));
                    }
                    return finish;
                }
            };

            // A retried attempt whose tokens were not reported is a call the budget cannot count either.
            let mut earlier_unmetered = false;
            for earlier in &response.earlier_attempts {
                earlier_unmetered |= earlier.budget_tokens().is_none();
                let (line, _) = self.book_failed(
                    stats,
                    route,
                    &budget,
                    earlier,
                    "an earlier attempt of this call failed and was retried",
                );
                log(session, on_event, line);
            }
            stats.turns += 1;
            route.note_turn();
            let billing = response.billing();
            let cost = self.account(stats, route, &billing);
            let hit_rate = cache_hit_rate(&response.usage, response.known);
            on_event(Event::Turn {
                turn: stats.turns,
                provider: route.provider().to_owned(),
                model: route.model_id().to_owned(),
                usage: response.usage,
                usage_known: response.known,
                cache_hit_rate: hit_rate,
                cache_miss,
                cost_usd: cost,
            });
            history.push(Message::Assistant { blocks: response.blocks.clone() });
            log(
                session,
                on_event,
                json!({
                    "type": "assistant",
                    "time": now_rfc3339(),
                    "provider": route.provider(),
                    "model": route.model_id(),
                    "blocks": response.blocks,
                    "stop_reason": stop_reason_name(&response.stop_reason),
                    "usage": usage_json(&response.usage, response.known),
                    "total_tokens": response.total_tokens,
                    "billed_tokens": billing.budget_tokens(),
                    "cost_usd": cost,
                    "prefix_hash": prefix.hash,
                    "cache_hit_rate": hit_rate,
                    "cache_miss": cache_miss.map(|miss| miss.fields()),
                }),
            );

            // Opaque content goes back verbatim on the next request, so a configured credential in it could be neither
            // sent nor masked. It is found when the response arrives: nothing of the turn runs, and a final answer
            // is no success.
            if self.opaque_secret(&response.blocks) {
                // Kept, it would stop every later request of the conversation too.
                history.pop();
                return Finish::error(String::new(), OPAQUE_SECRET.to_owned());
            }

            // A final answer needs no further call, so crossing the budget with it is no failure.
            let final_answer = response.stop_reason == StopReason::EndTurn && response.tool_uses.is_empty();
            // A call whose tokens the provider did not report cannot be counted, so `budget.tokens` could
            // not stop the task. It fails closed: nothing more runs. The measurements stay null.
            let unknown_usage = |budget: &TokenBudget| Finish {
                exit: Exit::BudgetExceeded,
                final_text: budget_text(budget, stats, &response, false),
                error: Some(format!(
                    "token usage is unknown: the provider reported no token counts for a call, so the \
                     token budget of {} tokens cannot be enforced; stopped before running anything more",
                    budget.limit()
                )),
            };
            let Some(counted) = billing.budget_tokens() else {
                if final_answer {
                    return Finish::ok(response.text);
                }
                return unknown_usage(&budget);
            };
            let exceeded = budget.add(counted) == BudgetState::Exceeded;
            if earlier_unmetered {
                if final_answer {
                    return Finish::ok(response.text);
                }
                return unknown_usage(&budget);
            }
            if exceeded && !final_answer {
                stats.exceed(on_event, TOKENS, budget.used(), budget.limit());
                return Finish {
                    exit: Exit::BudgetExceeded,
                    final_text: budget_text(&budget, stats, &response, true),
                    error: Some(format!("token budget of {} tokens used up", budget.limit())),
                };
            }

            // Only a turn that ended in tool_use (or in a plain stop, which Chat Completions servers end tool turns
            // with) runs its calls: a turn that ended in an error, a pause or an unknown reason runs nothing.
            if matches!(response.stop_reason, StopReason::ToolUse | StopReason::EndTurn)
                && !response.tool_uses.is_empty()
            {
                pauses = 0;
                // A turn runs all its calls or none: one that the tool cannot take (arguments that fail its schema,
                // another tool's name) may be what the others depend on, so they do not run either.
                let schema = &prefix.tool.input_schema;
                let sibling_refused = response.tool_uses.iter().any(|t| refusal_of(t, schema).is_some());
                for (done, tool_use) in response.tool_uses.iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        return Finish::cancelled();
                    }
                    if clock.expired() {
                        let not_run = response.tool_uses.len() - done;
                        return out_of_time(clock, stats, not_run, &response.text, on_event);
                    }
                    let mut result = self.run_tool_use(
                        tool_use,
                        schema,
                        sibling_refused,
                        task,
                        &host,
                        &mut limits,
                        store,
                        stats,
                        cancel,
                        clock,
                        on_event,
                    );
                    for warning in host.take_notices().into_iter().chain(host.take_git_warning()) {
                        on_event(Event::SessionError(warning));
                    }
                    if let Some(warning) = host.sandbox_fallback() {
                        if !self.fallback_told.swap(true, Ordering::SeqCst) {
                            on_event(Event::SessionError(warning));
                        }
                    }
                    let tokens = BudgetUse { rule: TOKENS, used: budget.used(), limit: budget.limit() };
                    result.content.push_str(&hints.due(tokens, host.budget_usage(), clock));
                    // The log is opened on the first call, so this is the earliest point to know.
                    if !stats.audit_warned {
                        if let Some(reason) = host.audit_error() {
                            stats.audit_warned = true;
                            on_event(Event::SessionError(format!(
                                "the audit log is off for this run: {reason}"
                            )));
                        }
                    }
                    if let Some(warning) = host.take_audit_warning() {
                        on_event(Event::SessionError(warning));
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
                    history.push(Message::ToolResult {
                        tool_use_id: tool_use.id.clone(),
                        content: result.content,
                        is_error: result.is_error,
                        cache: false,
                    });
                    if result.cancelled {
                        return Finish::cancelled();
                    }
                }
                last_text = response.text;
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
                    let (at, way) = cut_off(route, config.model.max_tokens, "ask for less at once");
                    // Thinking counts too, so the limit can be reached before the first word.
                    let message = if response.text.trim().is_empty() {
                        format!("the model used up {at} before it wrote an answer; {way}")
                    } else {
                        format!("the model's answer was cut off at {at}; {way}")
                    };
                    return Finish::error(response.text, message);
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
                StopReason::Other(other) if other == "model_context_window_exceeded" => {
                    return Finish::error(
                        response.text,
                        "the conversation fills the model's context window, so its answer was cut off",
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
        schema: &Value,
        sibling_refused: bool,
        task: &Task,
        host: &Arc<ToolHost>,
        limits: &mut Limits,
        store: &mut Store,
        stats: &mut Stats,
        cancel: &AtomicBool,
        clock: &TaskClock,
        on_event: &mut dyn FnMut(Event),
    ) -> ToolRun {
        stats.scripts += 1;
        let index = stats.scripts;
        on_event(Event::ScriptStarted { index });

        let code = tool_use.input.get("code").and_then(Value::as_str);
        let rejection = refusal_of(tool_use, schema).or_else(|| {
            sibling_refused.then(|| {
                format!("Not run: another call in this turn was refused, and a turn runs all its calls or none. {EXPECTED_INPUT}")
            })
        });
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
        limits.time = clock.script_time(Duration::from_secs(task.config.budget.script_s));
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
        if !clock.name_limit(&mut outcome) {
            name_time_limit(&mut outcome, task.config.budget.script_s);
        }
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
            content: render(&outcome),
            is_error: !outcome.ok,
            duration: Some(outcome.duration),
            cancelled: outcome.error.as_ref().is_some_and(|e| e.kind == ErrorKind::Cancelled),
        }
    }
}

/// Why the tool cannot take this call: arguments that are not one valid object, another tool's name, or an input that
/// fails the schema the tool was advertised with (an object with exactly the allowed properties, the required ones
/// present, each of its type).
fn refusal_of(tool_use: &ToolUse, schema: &Value) -> Option<String> {
    if let Some(reason) = &tool_use.invalid {
        Some(format!("{reason}\n{EXPECTED_INPUT}"))
    } else if tool_use.name != TOOL_NAME {
        Some(format!("Unknown tool `{}`. The only tool is `{TOOL_NAME}`; {EXPECTED_INPUT}", tool_use.name))
    } else {
        schema_violation(schema, &tool_use.input)
            .map(|why| format!("Invalid input for `{TOOL_NAME}`: {why}. {EXPECTED_INPUT}"))
    }
}

/// What of `value` the schema does not allow, for the keywords the tool's schema uses: `type`, `properties`,
/// `required` and `additionalProperties` (`false`).
fn schema_violation(schema: &Value, value: &Value) -> Option<String> {
    let declared = |ty: &str| match ty {
        "object" => value.is_object(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "null" => value.is_null(),
        _ => true,
    };
    match schema.get("type") {
        Some(Value::String(ty)) if !declared(ty) => return Some(format!("expected a {ty}")),
        Some(Value::Array(types)) if !types.iter().filter_map(Value::as_str).any(declared) => {
            return Some("the value is of another type than the schema allows".to_owned())
        }
        _ => {}
    }
    let (Some(object), Some(properties)) =
        (value.as_object(), schema.get("properties").and_then(Value::as_object))
    else {
        return None;
    };
    let type_of = |name: &str| properties.get(name).and_then(|p| p.get("type")).and_then(Value::as_str);
    for name in
        schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
    {
        if !object.contains_key(name) {
            return Some(match type_of(name) {
                Some(ty) => format!("expected a {ty} field `{name}`"),
                None => format!("the field `{name}` is missing"),
            });
        }
    }
    for (name, field) in object {
        match properties.get(name) {
            Some(sub) => {
                if let Some(why) = schema_violation(sub, field) {
                    return Some(match type_of(name) {
                        Some(ty) if sub.get("type").is_some() => format!("expected a {ty} field `{name}`"),
                        _ => format!("the field `{name}`: {why}"),
                    });
                }
            }
            None if schema.get("additionalProperties") == Some(&Value::Bool(false)) => {
                return Some(format!("the field `{name}` is not allowed"));
            }
            None => {}
        }
    }
    None
}

struct ToolRun {
    content: String,
    is_error: bool,
    duration: Option<Duration>,
    /// The script was stopped by the cancel flag.
    cancelled: bool,
}

/// The engine reports a timeout as a plain error, with the rule only if it is the script's own limit; the model should
/// see it as the violation of that or of `budget.script_s` it is, with a way out.
fn name_time_limit(outcome: &mut Outcome, script_s: u64) {
    let Some(error) = outcome.error.as_mut().filter(|e| e.kind == ErrorKind::Timeout) else { return };
    error.fields.insert("kind".into(), json!("budget"));
    let hint = if error.fields.contains_key("rule") {
        format!(
            "The script set this limit itself, with `timeout_ms` in its @options line. Set a longer one or none; a \
             script may run at most {script_s} s."
        )
    } else {
        error.fields.insert("rule".into(), json!("budget.script_s"));
        error.fields.insert("limit".into(), json!(script_s));
        format!(
            "A script may run at most {script_s} s. Split the work into several scripts, or handle fewer \
             items per script; keep state between scripts with store()/load()."
        )
    };
    error.fields.insert("hint".into(), hint.into());
}

/// `2 turns`, but `1 turn`.
fn count(n: impl Into<u64>, what: &str) -> String {
    let n = n.into();
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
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

fn budget_text(budget: &TokenBudget, stats: &Stats, last: &Response, metered: bool) -> String {
    let mut text = if metered {
        format!(
            "The token budget of {} tokens was used up after {} ({} tokens used), so the task was stopped.",
            budget.limit(),
            count(stats.turns, "turn"),
            budget.used()
        )
    } else {
        format!(
            "The provider reported no token counts for the last call, so the token budget of {} tokens could not be enforced and the task was stopped after {}.",
            budget.limit(),
            count(stats.turns, "turn")
        )
    };
    add_state(&mut text, stats, last.tool_uses.len(), &last.text);
    text
}

fn note_fallback(fallback: Fallback, session: &mut Session, on_event: &mut dyn FnMut(Event)) {
    let mut line = json!({"type": "model_fallback", "time": now_rfc3339()});
    if let (Some(line), Value::Object(fields)) = (line.as_object_mut(), fallback.fields()) {
        line.extend(fields);
    }
    log(session, on_event, line);
    on_event(Event::ModelFallback(fallback));
}

/// Where the model was cut off, as a message says it, and what the user can do. `less`: how to ask for less.
fn cut_off(route: &Route, wanted: u32, less: &str) -> (String, String) {
    match route.lower_limit(wanted) {
        Some(most) => (format!("{most} tokens, the most this model writes in one answer"), less.to_owned()),
        None => (
            format!("model.max_tokens ({wanted})"),
            format!("raise it in ader.toml, use a lower --effort or {less}"),
        ),
    }
}

/// `budget.task_min` is used up: ends the task like the token budget does.
fn out_of_time(
    clock: &TaskClock,
    stats: &mut Stats,
    not_run: usize,
    last_text: &str,
    on_event: &mut dyn FnMut(Event),
) -> Finish {
    let (used, limit) = clock.minutes();
    stats.exceed(on_event, TASK_MIN, used, limit);
    let mut text = format!(
        "The time budget of {limit} min was used up after {}, so the task was stopped.",
        count(stats.turns, "turn")
    );
    add_state(&mut text, stats, not_run, last_text);
    Finish {
        exit: Exit::BudgetExceeded,
        final_text: text,
        error: Some(format!("time budget of {limit} min used up ({TASK_MIN})")),
    }
}

/// What a task that a budget stopped leaves behind, and the last the model said.
fn add_state(text: &mut String, stats: &Stats, not_run: usize, last_text: &str) {
    if stats.scripts == 0 {
        text.push_str(" No script had run yet, so the project is unchanged.");
    } else {
        text.push_str(&format!(
            " {} ran ({} failed); what they changed was not rolled back.",
            count(stats.scripts, "script"),
            stats.scripts_failed
        ));
    }
    if not_run > 0 {
        let were = if not_run == 1 { "was" } else { "were" };
        let scripts = count(not_run as u64, "script");
        text.push_str(&format!(" {scripts} the model asked for last {were} not run."));
    }
    text.push_str(" The work is probably unfinished; check the project before relying on it.");
    if !last_text.is_empty() {
        text.push_str("\n\nLast text from the model:\n");
        text.push_str(last_text);
    }
}

fn add(total: &mut Usage, more: &Usage) {
    total.input = total.input.saturating_add(more.input);
    total.output = total.output.saturating_add(more.output);
    total.cache_read = total.cache_read.saturating_add(more.cache_read);
    total.cache_write = total.cache_write.saturating_add(more.cache_write);
}

pub(crate) fn cache_hit_rate(usage: &Usage, known: UsageKnown) -> Option<f64> {
    if !known.input || !known.cache_read {
        return None;
    }
    let total = usage.cache_read.saturating_add(usage.cache_write).saturating_add(usage.input);
    (total > 0).then(|| usage.cache_read as f64 / total as f64)
}

/// A field the provider did not report is null, not 0.
pub(crate) fn usage_json(usage: &Usage, known: UsageKnown) -> Value {
    let field = |known: bool, n: u64| if known { json!(n) } else { Value::Null };
    json!({
        "input": field(known.input, usage.input),
        "output": field(known.output, usage.output),
        "cache_read": field(known.cache_read, usage.cache_read),
        "cache_write": field(known.cache_write, usage.cache_write),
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

/// The engine's spill file, masked as it is written (a key can straddle two pieces).
struct SpillMasker(StreamMasker);

impl SpillMask for SpillMasker {
    fn push(&mut self, text: &str) -> String {
        self.0.push(text)
    }

    fn finish(&mut self) -> String {
        self.0.finish()
    }
}

fn log(session: &mut Session, on_event: &mut dyn FnMut(Event), line: Value) {
    if let Err(e) = session.write(line) {
        on_event(Event::SessionError(format!("cannot write the session log: {e}")));
    }
}
