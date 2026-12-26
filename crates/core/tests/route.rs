//! A role's chain in the agent loop, and the cost log: scripted providers, the real engine and tool host. No network.

use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ader_config::{Config, SandboxBackend};
use ader_core::{Agent, Conversation, Event, Exit, Report, Task};
use ader_engine::QuickJs;
use ader_hooks::Redactor;
use ader_llm::{
    Attempt, Billing, Chain, ChainModel, LlmError, Message, Provider, Request, Response, StopReason,
    StreamEvent, ToolUse, Usage, UsageKnown,
};
use serde_json::{json, Value};
use tempfile::TempDir;

/// What a scripted model does with one call.
enum Reply {
    Answer(Response),
    Fail(LlmError),
    /// Sends the request once per entry; all but the last fail with this error and are sent again.
    Retry(Vec<LlmError>, Box<Reply>),
    /// Sets the cancel flag and then fails like this.
    CancelAnd(LlmError),
}

#[derive(Clone, Default)]
struct Script {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Script {
    fn requests(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }
}

struct Scripted {
    script: Script,
    cancel: Arc<AtomicBool>,
}

impl Provider for Scripted {
    fn send(
        &self,
        req: &Request,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent<'_>),
    ) -> Result<Response, LlmError> {
        self.send_reporting(req, cancel, on_event, &mut |_| {})
    }

    fn send_reporting(
        &self,
        req: &Request,
        _cancel: &AtomicBool,
        _on_event: &mut dyn FnMut(StreamEvent<'_>),
        on_attempt: &mut dyn FnMut(Attempt),
    ) -> Result<Response, LlmError> {
        self.script.seen.lock().unwrap().push(req.clone());
        let mut reply = self.script.replies.lock().unwrap().pop_front().expect("a reply for every call");
        let mut earlier = Vec::new();
        if let Reply::Retry(failures, last) = reply {
            for e in failures {
                on_attempt(Attempt::Sent { answer_began: false });
                let (outcome, billing) = (e.code(), e.billing());
                on_attempt(Attempt::Failed { outcome, billing, wait: Duration::ZERO, next: 2, of: 3 });
                earlier.extend(e.billing());
            }
            reply = *last;
        }
        on_attempt(Attempt::Sent { answer_began: false });
        match reply {
            Reply::Answer(mut r) => {
                r.earlier_attempts = earlier;
                Ok(r)
            }
            Reply::Fail(e) => Err(e.with_earlier(earlier)),
            Reply::CancelAnd(e) => {
                self.cancel.store(true, Ordering::SeqCst);
                Err(e)
            }
            Reply::Retry(..) => unreachable!("not nested"),
        }
    }

    /// A millionth of a dollar per token.
    fn price(&self, _model: &str, usage: &Usage) -> Option<f64> {
        Some((usage.input + usage.output) as f64 / 1e6)
    }
}

struct Run {
    report: Report,
    events: Vec<Event>,
    dir: Arc<TempDir>,
}

impl Run {
    fn costs(&self) -> Vec<Value> {
        costs(self.dir.path())
    }

    fn session(&self) -> Vec<Value> {
        lines(self.report.session_path.as_ref().unwrap())
    }

    fn outcomes(&self) -> Vec<String> {
        self.costs().iter().map(|l| format!("{}: {}", text(l, "model"), text(l, "outcome"))).collect()
    }

    /// `from > to (reason)` of every fallback event.
    fn fallbacks(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::ModelFallback(f) => Some(format!("{} > {} ({})", f.from, f.to, f.reason)),
                _ => None,
            })
            .collect()
    }

    fn error(&self) -> &str {
        self.report.error.as_deref().unwrap_or_default()
    }
}

fn text<'a>(line: &'a Value, key: &str) -> &'a str {
    line[key].as_str().unwrap_or_default()
}

fn lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn costs(project: &Path) -> Vec<Value> {
    lines(&project.join(".ader/costs.jsonl"))
}

struct Setup {
    models: Vec<(&'static str, Result<Script, LlmError>)>,
    config: Config,
    dir: TempDir,
    session: bool,
    redactor: Redactor,
}

/// A role `implement` with these models, each with the replies it gives.
fn chain(models: Vec<(&'static str, Vec<Reply>)>) -> (Setup, Vec<Script>) {
    let scripts: Vec<Script> = models.iter().map(|_| Script::default()).collect();
    let mut named = Vec::new();
    for ((name, replies), script) in models.into_iter().zip(&scripts) {
        script.replies.lock().unwrap().extend(replies);
        named.push((name, Ok(script.clone())));
    }
    let mut config = Config::default();
    config.sandbox.backend = SandboxBackend::Off;
    let dir = tempfile::tempdir().unwrap();
    (Setup { models: named, config, dir, session: true, redactor: Redactor::default() }, scripts)
}

impl Setup {
    fn run(self) -> Run {
        self.converse(&["SECRET-PROMPT"]).remove(0)
    }

    /// Runs `prompts` in one conversation.
    fn converse(self, prompts: &[&str]) -> Vec<Run> {
        let Self { models, mut config, dir, session, redactor } = self;
        let dir = Arc::new(dir);
        let cancel = Arc::new(AtomicBool::new(false));
        config.model.use_ = models[0].0.to_owned();
        let models = models.into_iter().map(|(name, script)| ChainModel {
            name: name.to_owned(),
            client: script
                .map(|script| Box::new(Scripted { script, cancel: cancel.clone() }) as Box<dyn Provider>),
        });
        let chain = Chain::new("implement", models.collect()).unwrap();
        let agent = Agent::with_chain(chain, Box::new(QuickJs)).with_redactor(redactor);
        let mut conversation = Conversation::new();
        let run = |prompt: &&str| {
            let task = Task { prompt, project_root: dir.path(), config: &config, session };
            let mut events = Vec::new();
            let report = agent.run_in(&mut conversation, &task, &cancel, &mut |e| events.push(e));
            Run { report, events, dir: dir.clone() }
        };
        prompts.iter().map(run).collect()
    }
}

fn tokens(input: u64, output: u64) -> Usage {
    Usage { input, output, cache_read: 0, cache_write: 0 }
}

fn answer(blocks: Value, stop: StopReason, usage: Usage) -> Reply {
    let blocks = blocks.as_array().unwrap().clone();
    let of = |kind: &str| blocks.iter().filter(move |b| b["type"] == kind).cloned().collect::<Vec<Value>>();
    let calls = of("tool_use").into_iter().map(|b| ToolUse {
        id: text(&b, "id").to_owned(),
        name: text(&b, "name").to_owned(),
        input: b["input"].clone(),
        invalid: None,
    });
    Reply::Answer(Response {
        id: "msg".into(),
        model: "m".into(),
        text: of("text").iter().map(|b| text(b, "text")).collect(),
        tool_uses: calls.collect(),
        blocks,
        stop_reason: stop,
        usage,
        known: UsageKnown::ALL,
        reported_cost_usd: None,
        total_tokens: None,
        cache_write_5m: 0,
        earlier_attempts: Vec::new(),
    })
}

fn call(id: &str, code: &str) -> Value {
    json!({"type": "tool_use", "id": id, "name": "codemode", "input": {"code": code}})
}

fn script(id: &str, code: &str) -> Reply {
    answer(json!([call(id, code)]), StopReason::ToolUse, tokens(100, 10))
}

fn done(words: &str) -> Reply {
    answer(json!([{"type": "text", "text": words}]), StopReason::EndTurn, tokens(100, 10))
}

fn overloaded() -> LlmError {
    LlmError::Overloaded { status: 529 }
}

fn billed(e: LlmError, billing: Billing) -> LlmError {
    LlmError::Billed { error: Box::new(e), billing }
}

fn unknown_bill() -> Billing {
    Billing {
        usage: Usage::default(),
        known: UsageKnown::NONE,
        reported_cost_usd: None,
        total_tokens: None,
        cache_write_5m: 0,
    }
}

const WRITE: &str = "const f = await tools.fs.read({ path: 'n' }); \
                     await tools.fs.write({ path: 'n', content: f + 'x' }); return 'done'";

#[test]
fn a_provider_error_hands_the_turn_to_the_next_model() {
    for (error, reason) in [
        (overloaded(), "overloaded"),
        (LlmError::Network("refused".into()), "unreachable"),
        (LlmError::RateLimited { retry_after: None, message: "m".into() }, "rate_limited"),
        (LlmError::Api { status: 404, kind: "k".into(), message: "no such model".into() }, "not_found"),
        (LlmError::Api { status: 502, kind: "k".into(), message: "bad gateway".into() }, "server_error"),
    ] {
        let (setup, scripts) =
            chain(vec![("anthropic/a", vec![Reply::Fail(error)]), ("openai/b/c", vec![done("hi")])]);
        let run = setup.run();
        assert_eq!((run.report.exit, run.report.final_text.as_str()), (Exit::Ok, "hi"), "{reason}");
        assert_eq!(run.fallbacks(), [format!("anthropic/a > openai/b/c ({reason})")]);
        // The same request, under the next model's own id.
        let (first, second) = (scripts[0].requests().remove(0), scripts[1].requests().remove(0));
        assert_eq!((first.model.as_str(), second.model.as_str()), ("a", "b/c"));
        assert_eq!(first.messages, second.messages);
        assert_eq!(run.outcomes(), [format!("a: {reason}"), "b/c: ok".to_owned()]);
    }
}

#[test]
fn nothing_but_a_provider_that_cannot_answer_moves_the_chain() {
    let refusal = || answer(json!([]), StopReason::Refusal, tokens(100, 1));
    for (reply, exit, needle) in [
        (refusal(), Exit::Error, "refused"),
        (Reply::Fail(LlmError::Auth("bad key".into())), Exit::Error, "authentication"),
        (Reply::Fail(LlmError::InvalidRequest("bad".into())), Exit::Error, "invalid request"),
        (Reply::Fail(LlmError::SpendLimitReached("cap".into())), Exit::Error, "spend limit"),
        (Reply::Fail(LlmError::ToolInput("cut".into())), Exit::Error, "max_tokens"),
        (Reply::Fail(LlmError::Stream("cut".into())), Exit::Error, "stream error"),
        (Reply::Fail(LlmError::Cancelled), Exit::Cancelled, "cancelled"),
        (Reply::CancelAnd(overloaded()), Exit::Cancelled, "cancelled"),
    ] {
        let (setup, scripts) = chain(vec![("anthropic/a", vec![reply]), ("openai/b", vec![done("no")])]);
        let run = setup.run();
        assert_eq!(run.report.exit, exit, "{needle}: {:?}", run.report);
        assert!(run.error().contains(needle), "{needle}: {}", run.error());
        assert_eq!(scripts[1].requests().len(), 0, "{needle}");
        assert!(run.fallbacks().is_empty(), "{needle}: {:?}", run.fallbacks());
        assert_eq!(run.costs().len(), 1, "{needle}: one call, one line");
    }
}

#[test]
fn an_error_in_ader_moves_nothing() {
    let (mut setup, scripts) = chain(vec![("anthropic/a", vec![]), ("openai/b", vec![])]);
    // The history cannot be sent: a signed block holds a credential.
    let key = "sk-in-a-signed-block-01";
    setup.redactor = Redactor::new([key.to_owned()]);
    scripts[0].replies.lock().unwrap().push_back(answer(
        json!([{"type": "thinking", "thinking": key, "signature": "s"}, call("t1", "return 1")]),
        StopReason::ToolUse,
        tokens(10, 1),
    ));
    let run = setup.run();
    assert_eq!((run.report.exit, scripts[1].requests().len()), (Exit::Error, 0), "{:?}", run.report);
}

#[test]
fn a_turn_whose_tools_ran_is_not_replayed_and_the_chain_does_not_go_back() {
    let (setup, scripts) = chain(vec![
        ("anthropic/a", vec![script("t1", WRITE), Reply::Fail(overloaded())]),
        ("openai/b", vec![script("t2", WRITE), done("finished")]),
    ]);
    fs::write(setup.dir.path().join("n"), "").unwrap();
    let run = setup.run();
    assert_eq!(run.report.exit, Exit::Ok, "{:?}", run.report);
    // Two scripts, one write each.
    assert_eq!(
        (run.report.scripts, fs::read_to_string(run.dir.path().join("n")).unwrap().as_str()),
        (2, "xx")
    );
    // The next model gets the first turn and its result, and stays for the turns after it.
    let taken = &scripts[1].requests()[0].messages;
    assert_eq!(taken.len(), 3);
    assert!(matches!(&taken[1], Message::Assistant { blocks } if blocks[0]["id"] == "t1"));
    assert!(matches!(&taken[2], Message::ToolResult { tool_use_id, .. } if tool_use_id == "t1"));
    assert_eq!((scripts[0].requests().len(), scripts[1].requests().len()), (2, 2));
    // A later task starts at the front again; within one, who answered is in every record.
    let answered: Vec<(&str, u32)> = run.report.models.iter().map(|m| (m.model.as_str(), m.turns)).collect();
    assert_eq!(answered, [("anthropic/a", 1), ("openai/b", 2)]);
    let turns: Vec<String> = run
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Turn { turn, provider, model, .. } => Some(format!("{turn} {provider} {model}")),
            _ => None,
        })
        .collect();
    assert_eq!(turns, ["1 anthropic a", "2 openai b", "3 openai b"]);
    let session = run.session();
    let logged: Vec<&str> =
        session.iter().filter(|l| l["type"] == "assistant").map(|l| text(l, "model")).collect();
    assert_eq!(logged, ["a", "b", "b"]);
    let fallback = session.iter().find(|l| l["type"] == "model_fallback").unwrap();
    assert_eq!(
        (&fallback["turn"], text(fallback, "from"), text(fallback, "to"), text(fallback, "reason")),
        (&json!(2), "anthropic/a", "openai/b", "overloaded")
    );
    let summary = session.last().unwrap();
    assert_eq!((&summary["role"], &summary["fallbacks"]), (&json!("implement"), &json!(1)));
    assert_eq!(summary["models"][1], json!({"model": "openai/b", "turns": 2}));
}

fn signed_turn() -> Reply {
    let thinking = json!({"type": "thinking", "thinking": "hm", "signature": "sig"});
    answer(json!([thinking, call("t1", "return 1")]), StopReason::ToolUse, tokens(100, 10))
}

#[test]
fn signed_thinking_stops_the_chain_at_another_provider_with_a_clear_error() {
    let (setup, scripts) = chain(vec![
        ("anthropic/a", vec![signed_turn(), Reply::Fail(overloaded())]),
        ("openai/b", vec![done("no")]),
    ]);
    let run = setup.run();
    assert_eq!((run.report.exit, scripts[1].requests().len()), (Exit::Error, 0));
    for part in ["API overloaded", "role `implement`", "openai/b", "`thinking` block"] {
        assert!(run.error().contains(part), "{part} missing in: {}", run.error());
    }
}

#[test]
fn a_call_id_that_masking_makes_unusable_elsewhere_does_not_cross_providers() {
    // The id is fine as the model wrote it; what goes out is `[redacted]`, which Anthropic refuses.
    const ID: &str = "sk-model-credential-0123";
    let (mut setup, scripts) = chain(vec![
        ("openai/a", vec![script(ID, "return 1"), Reply::Fail(overloaded())]),
        ("anthropic/b", vec![done("no")]),
    ]);
    setup.redactor = Redactor::with_credentials([], [ID.to_owned()]);
    let run = setup.run();
    assert_eq!((run.report.exit, scripts[1].requests().len()), (Exit::Error, 0), "{:?}", run.report);
    assert!(run.error().contains("a tool call id that other providers do not accept"), "{}", run.error());
}

#[test]
fn a_model_that_cannot_take_the_history_is_passed_over_for_one_that_can() {
    let (setup, scripts) = chain(vec![
        ("anthropic/a", vec![signed_turn(), Reply::Fail(overloaded())]),
        ("openai/b", vec![done("no")]),
        ("anthropic/c", vec![done("yes")]),
    ]);
    let run = setup.run();
    assert_eq!((run.report.exit, run.report.final_text.as_str()), (Exit::Ok, "yes"), "{:?}", run.report);
    assert_eq!(scripts[1].requests().len(), 0);
    // The thinking goes back exactly as it came.
    let Message::Assistant { blocks } = &scripts[2].requests()[0].messages[1] else { panic!("the turn") };
    assert_eq!(blocks[0], json!({"type": "thinking", "thinking": "hm", "signature": "sig"}));
    let Event::ModelFallback(f) = run.events.iter().find(|e| matches!(e, Event::ModelFallback(_))).unwrap()
    else {
        unreachable!()
    };
    assert_eq!((f.skipped[0].model.as_str(), f.skipped[0].reason), ("openai/b", "not_replayable"));
}

/// An answer with a block that only its own model can take back.
fn reasoned(words: &str) -> Reply {
    let reasoning = json!({"type": "reasoning_details", "details": [{"data": "opaque"}]});
    answer(json!([reasoning, {"type": "text", "text": words}]), StopReason::EndTurn, tokens(100, 10))
}

#[test]
fn a_prompt_starts_at_the_front_again_while_the_conversation_is_plain() {
    let (setup, scripts) = chain(vec![
        ("anthropic/a", vec![Reply::Fail(overloaded()), Reply::Fail(overloaded()), done("a3")]),
        ("openrouter/b", vec![done("b1"), done("b2")]),
    ]);
    let runs = setup.converse(&["one", "two", "three"]);
    let answers: Vec<&str> = runs.iter().map(|r| r.report.final_text.as_str()).collect();
    assert_eq!(answers, ["b1", "b2", "a3"]);
    assert_eq!(scripts[0].requests()[2].messages.len(), 5);
    // The failed request to `a` does not cost `b` its cache breakpoint at the end of its last request.
    let cached: Vec<usize> = scripts[1].requests()[1]
        .messages
        .iter()
        .enumerate()
        .filter(|(_, m)| matches!(m, Message::User { cache: true, .. }))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(cached, [0, 2]);
}

#[test]
fn a_prompt_goes_to_the_model_that_can_take_the_conversation_back() {
    let (setup, scripts) = chain(vec![
        ("anthropic/a", vec![Reply::Fail(overloaded())]),
        ("openai/b", vec![Reply::Fail(overloaded())]),
        ("openrouter/c", vec![reasoned("c1"), reasoned("c2"), Reply::Fail(overloaded())]),
        // Of the first model's provider, but the conversation is not.
        ("anthropic/d", vec![done("no")]),
    ]);
    let runs = setup.converse(&["one", "two", "three"]);
    assert_eq!(runs[1].report.final_text, "c2", "{:?}", runs[1].report);
    assert_eq!(runs[1].fallbacks(), ["anthropic/a > openrouter/c (not_replayable)"]);
    let passed = &runs[1].report.fallbacks[0];
    assert!(passed.error.contains("`reasoning_details` block"), "{passed:?}");
    assert_eq!((passed.skipped[0].model.as_str(), passed.skipped[0].reason), ("openai/b", "not_replayable"));
    // Nobody was asked who could not have answered, so there is no cost line for them either.
    let asked: Vec<usize> = scripts.iter().map(|s| s.requests().len()).collect();
    assert_eq!(asked, [1, 1, 3, 0]);
    assert_eq!(costs(runs[1].dir.path()).len(), 5);
    let error = runs[2].error();
    assert!(error.contains("anthropic/d: the conversation holds a `reasoning_details` block"), "{error}");
}

#[test]
fn a_model_without_a_key_is_passed_over_and_said_so_without_a_cost_line() {
    let missing = || Err(LlmError::NotConfigured("no credentials: set X_KEY".into()));
    let (mut setup, scripts) =
        chain(vec![("openai/c", vec![Reply::Fail(overloaded())]), ("openai/e", vec![done("hi")])]);
    setup.models.insert(1, ("openrouter/d", missing()));
    setup.models.insert(0, ("anthropic/a", missing()));
    let run = setup.run();
    assert_eq!(run.report.exit, Exit::Ok, "{:?}", run.report);
    assert_eq!(
        run.fallbacks(),
        ["anthropic/a > openai/c (not_configured)", "openai/c > openai/e (overloaded)"]
    );
    assert_eq!(run.outcomes(), ["c: overloaded", "e: ok"]);
    assert_eq!((scripts[0].requests().len(), scripts[1].requests().len()), (1, 1));
    assert_eq!(run.report.fallbacks[1].skipped[0].model, "openrouter/d");
}

#[test]
fn a_chain_that_is_used_up_ends_with_the_last_error() {
    let (setup, _) = chain(vec![
        ("anthropic/a", vec![Reply::Fail(overloaded())]),
        ("openai/b", vec![Reply::Fail(LlmError::Network("refused".into()))]),
    ]);
    let run = setup.run();
    assert_eq!((run.report.exit, run.report.turns), (Exit::Error, 0));
    assert!(
        run.error().contains("network error: refused") && run.error().contains("openai/b"),
        "{}",
        run.error()
    );
    assert_eq!(run.outcomes(), ["a: overloaded", "b: unreachable"]);
}

#[test]
fn what_a_failed_model_billed_counts_for_the_budget_and_the_totals() {
    let costly = || Reply::Fail(billed(overloaded(), Billing::anthropic(tokens(700, 50))));
    let (mut setup, scripts) = chain(vec![("anthropic/a", vec![costly()]), ("openai/b", vec![done("hi")])]);
    setup.config.budget.tokens = 1000;
    let run = setup.run();
    assert_eq!(run.report.exit, Exit::Ok, "{:?}", run.report);
    assert_eq!(scripts[1].requests()[0].token_allowance, Some(250));
    assert_eq!((run.report.usage.input, run.report.usage.output), (800, 60));
    assert!((run.report.cost_usd.unwrap() - 860e-6).abs() < 1e-12, "{:?}", run.report.cost_usd);
    let costs = run.costs();
    assert_eq!((&costs[0]["cost_usd"], &costs[0]["billed_tokens"]), (&json!(750e-6), &json!(750)));

    // At the limit and above it nothing more is asked.
    for tokens_budget in [750, 700] {
        let (mut setup, scripts) =
            chain(vec![("anthropic/a", vec![costly()]), ("openai/b", vec![done("no")])]);
        setup.config.budget.tokens = tokens_budget;
        let run = setup.run();
        assert_eq!(run.report.exit, Exit::BudgetExceeded, "{tokens_budget}: {}", run.error());
        let used_up = Event::BudgetExceeded { rule: "budget.tokens", used: 750, limit: tokens_budget };
        assert!(run.events.contains(&used_up), "{tokens_budget}: {:?}", run.events);
        let summary = run.session().pop().unwrap();
        assert_eq!(summary["budget_rule"], "budget.tokens", "{summary}");
        assert_eq!(scripts[1].requests().len(), 0, "{tokens_budget}");
    }
}

#[test]
fn an_unknown_bill_is_reported_unknown_and_ends_the_chain() {
    let (setup, scripts) = chain(vec![
        ("anthropic/a", vec![Reply::Fail(billed(overloaded(), unknown_bill()))]),
        ("openai/b", vec![done("no")]),
    ]);
    let run = setup.run();
    assert_eq!((run.report.exit, scripts[1].requests().len()), (Exit::Error, 0));
    assert!(run.error().contains("no token counts"), "{}", run.error());
    assert_eq!((run.report.cost_usd, run.report.usage_known), (None, UsageKnown::NONE));
    let line = &run.costs()[0];
    for key in ["cost_usd", "billed_tokens", "cache_hit_rate"] {
        assert!(line[key].is_null(), "{key}: {line}");
    }
    assert_eq!(
        line["usage"],
        json!({"input": null, "output": null, "cache_read": null, "cache_write": null})
    );
}

#[test]
fn every_request_has_one_cost_line_with_its_turn_attempt_and_price() {
    let retried = Reply::Retry(
        vec![
            LlmError::RateLimited { retry_after: None, message: "m".into() },
            billed(overloaded(), Billing::anthropic(tokens(30, 0))),
        ],
        Box::new(Reply::Fail(overloaded())),
    );
    let cached = Usage { input: 25, output: 5, cache_read: 75, cache_write: 0 };
    let (setup, _) = chain(vec![
        ("anthropic/a", vec![script("t1", "return 1"), retried]),
        (
            "openai/b",
            vec![answer(json!([{"type": "text", "text": "SECRET-ANSWER"}]), StopReason::EndTurn, cached)],
        ),
    ]);
    let run = setup.run();
    let costs = run.costs();
    let shape: Vec<String> = costs
        .iter()
        .map(|l| {
            format!(
                "{} {}.{} {} {}",
                text(l, "model"),
                l["turn"],
                l["attempt"],
                text(l, "outcome"),
                l["billed_tokens"]
            )
        })
        .collect();
    assert_eq!(
        shape,
        ["a 1.1 ok 110", "a 2.1 rate_limited 0", "a 2.2 overloaded 30", "a 2.3 overloaded 0", "b 2.4 ok 105"]
    );
    let last = costs.last().unwrap();
    assert_eq!(
        (&last["cache_hit_rate"], text(last, "provider"), text(last, "role")),
        (&json!(0.75), "openai", "implement")
    );
    // The lines add up to the task's total, belong to its session log and carry its prefix.
    let sum: f64 = costs.iter().map(|l| l["cost_usd"].as_f64().unwrap()).sum();
    assert!((sum - run.report.cost_usd.unwrap()).abs() < 1e-12);
    let session = run.session();
    let run_id = run.report.session_path.as_ref().unwrap().file_stem().unwrap().to_str().unwrap();
    for line in &costs {
        assert_eq!((text(line, "run"), &line["prefix_hash"]), (run_id, &session[0]["prefix_hash"]));
    }
    let raw = fs::read_to_string(run.dir.path().join(".ader/costs.jsonl")).unwrap();
    assert!(!raw.contains("SECRET"), "{raw}");
}

#[test]
fn without_a_session_there_is_no_cost_log() {
    let (mut setup, _) = chain(vec![("anthropic/a", vec![script("t1", "return 1"), done("hi")])]);
    setup.session = false;
    let run = setup.run();
    assert_eq!(run.report.exit, Exit::Ok);
    assert!(!run.dir.path().join(".ader/costs.jsonl").exists());
}

fn warnings(run: &Run) -> Vec<&str> {
    run.events
        .iter()
        .filter_map(|e| if let Event::SessionError(m) = e { Some(m.as_str()) } else { None })
        .collect()
}

#[test]
fn a_cost_log_that_is_no_plain_file_is_left_alone_and_reported_once() {
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim");
    fs::write(&victim, "before").unwrap();
    for planted in ["link", "dangling", "directory", "fifo"] {
        let (setup, _) = chain(vec![("anthropic/a", vec![script("t1", "return 1"), done("hi")])]);
        let state = setup.dir.path().join(".ader");
        fs::create_dir(&state).unwrap();
        let log = state.join("costs.jsonl");
        match planted {
            "link" => symlink(&victim, &log).unwrap(),
            "dangling" => symlink(outside.path().join("new"), &log).unwrap(),
            "directory" => fs::create_dir(&log).unwrap(),
            _ => assert!(std::process::Command::new("mkfifo").arg(&log).status().unwrap().success()),
        }
        let run = setup.run();
        assert_eq!((run.report.exit, run.report.turns), (Exit::Ok, 2), "{planted}");
        let said = warnings(&run);
        assert!(
            said.len() == 1 && said[0].contains("costs.jsonl is not a regular file"),
            "{planted}: {said:?}"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "before", "{planted}");
        assert!(!outside.path().join("new").exists(), "{planted}");
    }
}

#[test]
fn a_credential_in_a_model_id_reaches_no_record() {
    const KEY: &str = "sk-model-credential-0123";
    let (mut setup, _) = chain(vec![
        ("openai/sk-model-credential-0123", vec![Reply::Fail(overloaded())]),
        ("openai/b", vec![done("hi")]),
    ]);
    setup.redactor = Redactor::with_credentials([], [KEY.to_owned()]);
    let run = setup.run();
    let files = format!("{:?} {:?} {:?} {:?}", run.costs(), run.session(), run.events, run.report);
    assert!(!files.contains(KEY) && files.contains("[redacted]"), "{files}");
}
