//! `.ader/costs.jsonl`: one line per request to a model, failed ones included (docs/router.md). Counts, prices and
//! names only: no prompt, no answer, no error text. Best effort like the session log: a failure is reported once and
//! the task goes on.

use std::io;
use std::path::Path;

use ader_hooks::{now_rfc3339, Redactor, StateLog};
use ader_llm::{Attempt, Billing, CacheTtl, LlmError, Response, Usage};
use serde_json::{json, Value};

use crate::agent::{cache_hit_rate, usage_json};
use crate::cache::CacheMiss;
use crate::route::Route;

pub(crate) const FILE_NAME: &str = "costs.jsonl";
/// Schema version, in every line as `"v"`.
const VERSION: u32 = 1;
/// At most this many bytes are appended per run.
const MAX_RUN_BYTES: u64 = 1 << 20;
/// Room kept for the closing `log_full` line.
const FULL_LINE_RESERVE: u64 = 256;

/// A request that has ended.
pub(crate) struct Ended {
    time: String,
    outcome: &'static str,
    /// `None`: the provider reported no bill for a request it did not answer. It counts as nothing billed, as it
    /// does in the task's totals.
    billing: Option<Billing>,
}

/// The requests of one model call, as the provider reports them.
#[derive(Default)]
pub(crate) struct Requests {
    ended: Vec<Ended>,
    open: bool,
    /// Content of an answer arrived for one of them.
    pub(crate) answer_began: bool,
}

impl Requests {
    pub(crate) fn note(&mut self, attempt: Attempt) {
        match attempt {
            Attempt::Sent { answer_began } => {
                self.open = true;
                self.answer_began |= answer_began;
            }
            Attempt::Failed { outcome, billing, .. } => self.end(outcome, billing),
        }
    }

    /// The result of the call is the outcome of the request that is still open.
    pub(crate) fn finish(mut self, result: &Result<Response, LlmError>) -> Vec<Ended> {
        if self.open {
            match result {
                Ok(response) => self.end("ok", Some(response.billing())),
                Err(e) => self.end(e.code(), e.billing()),
            }
        }
        self.ended
    }

    fn end(&mut self, outcome: &'static str, billing: Option<Billing>) {
        self.open = false;
        self.ended.push(Ended { time: now_rfc3339(), outcome, billing });
    }
}

/// What is the same for all requests of one model call.
pub(crate) struct Prompt<'a> {
    pub(crate) prefix_hash: &'a str,
    pub(crate) ttl: CacheTtl,
    /// Of the request that was answered.
    pub(crate) miss: Option<CacheMiss>,
}

pub(crate) struct CostLog {
    /// `None` when off: no session, or a failure that was reported.
    log: Option<StateLog>,
    run: String,
    redactor: Redactor,
    limit: u64,
    written: u64,
    /// The turn of the last line and how many requests were made for it.
    turn: u32,
    attempts: u32,
}

impl CostLog {
    pub(crate) fn disabled() -> Self {
        Self {
            log: None,
            run: String::new(),
            redactor: Redactor::default(),
            limit: 0,
            written: 0,
            turn: 0,
            attempts: 0,
        }
    }

    /// `run` is the id of the run, the name of its session log. The file is made with the first line.
    pub(crate) fn create(project_root: &Path, run: String, redactor: Redactor) -> io::Result<Self> {
        let log = Some(StateLog::new(project_root, FILE_NAME)?);
        Ok(Self { log, run, redactor, limit: MAX_RUN_BYTES, ..Self::disabled() })
    }

    /// Writes a line for each of `requests`, made to the current model of `route` for `turn`. The error is what to
    /// tell the user. A permission warning leaves the log on, so report it after writing the whole batch.
    pub(crate) fn record(
        &mut self,
        route: &Route,
        turn: u32,
        prompt: &Prompt,
        requests: Vec<Ended>,
    ) -> Result<(), String> {
        for request in requests {
            if self.turn != turn {
                (self.turn, self.attempts) = (turn, 0);
            }
            self.attempts += 1;
            let nothing = Billing::anthropic(Usage::default());
            let billing = request.billing.as_ref().unwrap_or(&nothing);
            let cost = if request.billing.is_some() { route.call_cost(billing) } else { Some(0.0) };
            self.write(json!({
                "v": VERSION,
                "type": "call",
                "time": request.time,
                "run": self.run,
                "role": route.role(),
                "provider": route.provider(),
                "model": route.model_id(),
                "turn": turn,
                "attempt": self.attempts,
                "outcome": request.outcome,
                "usage": usage_json(&billing.usage, billing.known),
                "billed_tokens": billing.budget_tokens(),
                "cost_usd": cost,
                "prefix_hash": prompt.prefix_hash,
                "cache_hit_rate": cache_hit_rate(&billing.usage, billing.known),
                "cache_ttl": prompt.ttl.name(),
                "cache_miss": prompt.miss.filter(|_| request.outcome == "ok").map(|miss| miss.fields()),
            }))?;
        }
        if let Some(warning) = self.log.as_ref().and_then(StateLog::take_permissions_warning) {
            return Err(warning);
        }
        Ok(())
    }

    fn write(&mut self, mut line: Value) -> Result<(), String> {
        let Some(log) = &self.log else { return Ok(()) };
        self.redactor.redact_value(&mut line);
        let text = format!("{line}\n");
        let bytes = text.len() as u64;
        let full = self.written + bytes + FULL_LINE_RESERVE > self.limit;
        let text = if full {
            let closing = json!({
                "v": VERSION,
                "type": "log_full",
                "time": now_rfc3339(),
                "run": self.run,
                "limit_bytes": self.limit,
            });
            format!("{closing}\n")
        } else {
            text
        };
        let mut problem = match log.append(text.as_bytes()) {
            Err(e) => format!("cannot write the cost log, so this run's further calls are not in it: {e}"),
            Ok(()) if full => format!(
                "the cost log is full: a run writes at most {} bytes, so its later calls are not in it",
                self.limit
            ),
            Ok(()) => {
                self.written += bytes;
                return Ok(());
            }
        };
        if let Some(warning) = log.take_permissions_warning() {
            problem = format!("{warning} {problem}");
        }
        self.log = None;
        Err(problem)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use ader_llm::{Provider, Request, StreamEvent};

    use super::*;

    struct Silent;

    impl Provider for Silent {
        fn send(
            &self,
            _: &Request,
            _: &AtomicBool,
            _: &mut dyn FnMut(StreamEvent<'_>),
        ) -> Result<Response, LlmError> {
            Err(LlmError::Cancelled)
        }
    }

    const PROMPT: Prompt = Prompt { prefix_hash: "hash", ttl: CacheTtl::FiveMinutes, miss: None };

    fn call() -> Vec<Ended> {
        let mut requests = Requests::default();
        requests.note(Attempt::Sent { answer_began: false });
        requests.finish(&Err(LlmError::Network("down".into())))
    }

    #[test]
    fn a_run_stops_at_its_limit_with_a_closing_line_and_says_so_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = CostLog::create(dir.path(), "r1".into(), Redactor::default()).unwrap();
        log.limit = 2000;
        let route = Route::single("anthropic/m", &Silent);
        let problems: Vec<String> =
            (1..20).filter_map(|turn| log.record(&route, turn, &PROMPT, call()).err()).collect();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("2000 bytes"), "{problems:?}");
        let text = fs::read_to_string(dir.path().join(".ader/costs.jsonl")).unwrap();
        assert!(text.len() <= 2000, "{}", text.len());
        let types: Vec<Value> =
            text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["type"].clone()).collect();
        assert!(types.len() > 2 && types.iter().rev().skip(1).all(|t| t == "call"), "{types:?}");
        assert_eq!(types.last().unwrap(), "log_full");
        // The bound is per run: another run appends behind it.
        let mut next = CostLog::create(dir.path(), "r2".into(), Redactor::default()).unwrap();
        assert_eq!(next.record(&route, 1, &PROMPT, call()), Ok(()));
        let text = fs::read_to_string(dir.path().join(".ader/costs.jsonl")).unwrap();
        assert!(text.lines().last().unwrap().contains("\"run\":\"r2\""), "{text}");
    }
}
